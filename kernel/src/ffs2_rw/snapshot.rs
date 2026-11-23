//! Kernel FFS2 snapshot transactions.
//!
//! A snapshot is an O(1) capture of the live tree roots in a 320-byte record
//! stored in tree 8.  Creation never walks the filesystem; the only expensive
//! step is computing the exact set of blocks the captured roots reference so
//! the live COW path knows which blocks must stay allocated.
//!
//! Pinning is generation-safe without a per-block generation table: every
//! block reachable from a snapshot record (or from a snapshot record embedded
//! in an older snapshot's captured snapshot tree) is derived from the on-disk
//! records at mount.  The live writer refuses to free those blocks.  Deleting a
//! record performs a mark-and-sweep against the *remaining* snapshot graph, so
//! blocks only the deleted snapshot retained are returned to the free tree in
//! the same transaction that removes the record.  A crash before publication
//! leaves the old record and the old free tree authoritative.

use alloc::collections::BTreeSet;
use alloc::vec::Vec;

use ffs2_core::block::BlockDevice;
use ffs2_core::btree::TreeRoot;
use ffs2_core::key::{make_snapshot_key, REQUIRED_TREES, TREE_ROOT, TREE_SNAPSHOT, TREE_XATTR};
use ffs2_core::root::RootEntry;
use ffs2_core::snapshot::{
    collect_pins, SnapshotPins, SnapshotRecord, SnapshotRoots, SNAPSHOT_LABEL_MAX,
    SNAPSHOT_RECORD_SIZE, SNAPSHOT_ROOT_TREE_SLOT, SNAPSHOT_STATE_LIVE,
};

use super::state::Writer;
use super::tree::{self, Change};
use super::{WError, WResult};

fn validate_label(label: &[u8]) -> WResult<()> {
    if label.is_empty() || label.len() > SNAPSHOT_LABEL_MAX {
        return Err(WError::Invalid);
    }
    if label.contains(&0) || label.contains(&b'/') || label.contains(&b'@') {
        return Err(WError::Invalid);
    }
    core::str::from_utf8(label).map_err(|_| WError::Invalid)?;
    Ok(())
}

impl Writer {
    fn capture_roots(&self) -> WResult<SnapshotRoots> {
        let mut roots = SnapshotRoots::empty();
        for id in REQUIRED_TREES {
            let root = self.roots.get(id).ok_or(WError::Corrupt)?;
            roots
                .set(
                    id,
                    RootEntry {
                        root: root.block,
                        generation: root.generation,
                    },
                )
                .map_err(|_| WError::Corrupt)?;
        }
        if let Some(xattr) = self.roots.xattr {
            roots
                .set(
                    TREE_XATTR,
                    RootEntry {
                        root: xattr.block,
                        generation: xattr.generation,
                    },
                )
                .map_err(|_| WError::Corrupt)?;
        }
        if let Some(snapshot) = self.snapshot {
            roots
                .set(
                    TREE_SNAPSHOT,
                    RootEntry {
                        root: snapshot.block,
                        generation: snapshot.generation,
                    },
                )
                .map_err(|_| WError::Corrupt)?;
        }
        roots
            .set(
                SNAPSHOT_ROOT_TREE_SLOT as u8,
                RootEntry {
                    root: self.root.block,
                    generation: self.root.generation,
                },
            )
            .map_err(|_| WError::Corrupt)?;
        Ok(roots)
    }

    /// Blocks reachable from the current live roots.  This is read from the
    /// published roots, not from the potentially stale `tree_blocks` cache of
    /// the inode/extent/directory trees.
    fn live_blocks<D: BlockDevice>(&self, dev: &mut D) -> WResult<BTreeSet<u64>> {
        let mut set: BTreeSet<u64> = BTreeSet::new();
        let limit = self.backup_start();
        let mut roots: Vec<(u8, TreeRoot)> = Vec::new();
        roots.push((TREE_ROOT, self.root));
        for id in REQUIRED_TREES {
            if let Some(root) = self.roots.get(id) {
                roots.push((id, root));
            }
        }
        if let Some(root) = self.roots.xattr {
            roots.push((TREE_XATTR, root));
        }
        if let Some(root) = self.snapshot {
            roots.push((TREE_SNAPSHOT, root));
        }
        for (id, root) in roots {
            let mut blocks = Vec::new();
            tree::collect_node_blocks(
                dev,
                id,
                &root,
                self.sb.checksum_seed,
                limit,
                self.sb.generation,
                &mut blocks,
            )?;
            for b in blocks {
                set.insert(b);
            }
            if set.len() > super::MAX_REFCOUNT_BLOCKS {
                return Err(WError::Unsupported);
            }
        }
        for ext in self.extents.values() {
            for p in ext.physical..ext.physical + ext.length as u64 {
                set.insert(p);
                if set.len() > super::MAX_REFCOUNT_BLOCKS {
                    return Err(WError::Unsupported);
                }
            }
        }
        Ok(set)
    }

    fn apply_pins(&mut self, pins: SnapshotPins) {
        self.pinned.clear();
        self.pinned_data.clear();
        self.pinned_written.clear();
        for b in &pins.nodes {
            self.pinned.insert(*b);
        }
        for b in &pins.data {
            self.pinned.insert(*b);
            self.pinned_data.insert(*b);
        }
        for b in &pins.written_data {
            self.pinned_written.insert(*b);
        }
    }

    /// Free every allocated block outside `keep` into `pending_free`.  Data
    /// blocks also drop their checksum; metadata nodes keep their allocation
    /// reference until `refs` reaches zero.
    fn gc_except(&mut self, keep: &BTreeSet<u64>) -> WResult<u64> {
        let dead: Vec<u64> = self
            .refs
            .keys()
            .copied()
            .filter(|b| !keep.contains(b))
            .collect();
        let mut freed = 0u64;
        for block in dead {
            if self.checksums.contains_key(&block) {
                let before = self.refs.get(&block).copied().unwrap_or(0);
                if before > 1 {
                    return Err(WError::Corrupt);
                }
                self.free_data_block(block)?;
            } else {
                let before = self.refs.get(&block).copied().unwrap_or(0);
                if before > 1 {
                    return Err(WError::Corrupt);
                }
                self.free_meta(block)?;
            }
            freed = freed.saturating_add(1);
        }
        Ok(freed)
    }

    /// `ffs2snap create`: capture the current roots and pin every block they
    /// reference.  The record is inserted by the next commit.
    pub fn snapshot_create<D: BlockDevice>(
        &mut self,
        dev: &mut D,
        label: &[u8],
    ) -> WResult<SnapshotRecord> {
        validate_label(label)?;
        if self.snapshots.len() >= ffs2_core::snapshot::MAX_SNAPSHOT_RECORDS {
            return Err(WError::NoSpace);
        }
        if self.snapshots.values().any(|r| {
            r.label_len as usize == label.len() && &r.label[..label.len()] == label
        }) {
            return Err(WError::Exists);
        }
        let id = self
            .snapshots
            .keys()
            .next_back()
            .copied()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or(WError::NoSpace)?;
        let generation = self.commit_generation()?;
        let label_str = core::str::from_utf8(label).map_err(|_| WError::Invalid)?;
        let roots = self.capture_roots()?;
        let record = SnapshotRecord::capture(id, 0, generation, 1, label_str, roots)
            .map_err(|_| WError::Corrupt)?;
        // The record names the commit generation that will publish it, while
        // the captured roots are at the current generation.  Pin validation
        // must therefore accept roots up to the new generation.
        let mut pin_sb = self.sb;
        pin_sb.generation = generation;
        let pins = collect_pins(dev, &pin_sb, &[record])?;
        if pins.nodes.len() + pins.data.len() > super::MAX_REFCOUNT_BLOCKS {
            return Err(WError::Unsupported);
        }
        let pin_nodes: BTreeSet<u64> = pins.nodes.iter().copied().collect();
        if pins.data.iter().any(|b| pin_nodes.contains(b)) {
            return Err(WError::Corrupt);
        }
        for b in &pins.nodes {
            self.pinned.insert(*b);
        }
        for b in &pins.data {
            self.pinned.insert(*b);
            self.pinned_data.insert(*b);
        }
        for b in &pins.written_data {
            self.pinned_written.insert(*b);
        }
        if self.snapshots.insert(id, record).is_some() {
            return Err(WError::Corrupt);
        }
        self.dirty_snapshots.insert(id);
        Ok(record)
    }

    /// `ffs2snap delete`: remove the record and sweep blocks that only the
    /// deleted snapshot graph retained.  Blocks still pinned by another
    /// snapshot are kept.
    pub fn snapshot_delete<D: BlockDevice>(&mut self, dev: &mut D, label: &[u8]) -> WResult<u64> {
        validate_label(label)?;
        let id = self
            .snapshots
            .values()
            .find(|r| {
                r.label_len as usize == label.len() && &r.label[..label.len()] == label
            })
            .map(|r| r.id)
            .ok_or(WError::NotFound)?;
        let rec = self.snapshots.remove(&id).ok_or(WError::NotFound)?;
        if rec.state != SNAPSHOT_STATE_LIVE {
            return Err(WError::Unsupported);
        }
        self.dirty_snapshots.insert(id);
        let remaining: Vec<SnapshotRecord> = self.snapshots.values().copied().collect();
        let pins = collect_pins(dev, &self.sb, &remaining)?;
        self.apply_pins(pins);
        let mut keep = self.live_blocks(dev)?;
        for b in &self.pinned {
            keep.insert(*b);
        }
        let freed = self.gc_except(&keep)?;
        Ok(freed)
    }

    pub fn snapshot_changes(&self) -> WResult<Vec<Change>> {
        let mut out = Vec::new();
        for &id in &self.dirty_snapshots {
            let mut key = [0u8; ffs2_core::key::MAX_KEY_LEN];
            let n = make_snapshot_key(id, &mut key)?;
            match self.snapshots.get(&id) {
                Some(rec) => {
                    let mut value = [0u8; SNAPSHOT_RECORD_SIZE];
                    rec.encode(&mut value, self.seed())?;
                    out.push(Change::Put(key[..n].to_vec(), value.to_vec()));
                }
                None => out.push(Change::Del(key[..n].to_vec())),
            }
        }
        Ok(out)
    }
}
