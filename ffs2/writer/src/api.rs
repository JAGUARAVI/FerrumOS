//! High-level writer handle used by the CLI and crash tests.

use std::vec::Vec;

use ffs2_core::block::BlockDevice;
use ffs2_core::host::FileDevice;
use ffs2_core::inode::Inode;
use ffs2_core::superblock::Superblock;

use crate::commit::{self, CommitStats};
use crate::error::{WResult, WriteError};
use crate::free_map::AllocPolicy;
use crate::ops::{self, StatFs};
use crate::ring;
use crate::state::{read_file, Model, State};

#[derive(Clone, Copy, Debug)]
pub struct OpenOptions {
    pub repair_ring: bool,
    pub policy: AllocPolicy,
}

impl Default for OpenOptions {
    fn default() -> Self {
        Self {
            repair_ring: false,
            policy: AllocPolicy::BestFit,
        }
    }
}

pub struct Writer<D: BlockDevice> {
    dev: D,
    state: State,
}

impl Writer<FileDevice> {
    pub fn open(path: impl AsRef<std::path::Path>, opts: OpenOptions) -> WResult<Writer<FileDevice>> {
        let dev = FileDevice::open_rw(path)
            .map_err(|e| WriteError::Io(format!("cannot open image: {e}")))?;
        Writer::open_on(dev, opts)
    }
}

impl<D: BlockDevice> Writer<D> {
    pub fn open_on(mut dev: D, opts: OpenOptions) -> WResult<Writer<D>> {
        if opts.repair_ring {
            ring::repair_ring(&mut dev)?;
        }
        let sb = ring::scan_strict(&mut dev)?;
        let state = State::load(&mut dev, opts.policy)?;
        if state.sb.sequence != sb.sequence || state.sb.generation != sb.generation {
            return Err(WriteError::Corrupt(
                "superblock selection changed while loading the volume".into(),
            ));
        }
        Ok(Writer { dev, state })
    }

    pub fn superblock(&self) -> &Superblock {
        &self.state.sb
    }

    pub fn state(&self) -> &State {
        &self.state
    }

    /// Mutable state for quota administration.  A caller that changes the
    /// quota map must call `commit()` afterwards; the quota tree is rebuilt
    /// from `dirty_quotas` like xattrs.
    pub fn state_mut(&mut self) -> &mut State {
        &mut self.state
    }

    pub fn device_mut(&mut self) -> &mut D {
        &mut self.dev
    }

    pub fn into_device(self) -> D {
        self.dev
    }

    pub fn create(&mut self, path: &str, mode: u32) -> WResult<u64> {
        ops::create(&mut self.state, path, mode)
    }

    pub fn mkdir(&mut self, path: &str) -> WResult<u64> {
        ops::mkdir(&mut self.state, path)
    }

    pub fn link(&mut self, src: &str, dst: &str) -> WResult<()> {
        ops::link(&mut self.state, src, dst)
    }

    pub fn reflink(&mut self, src: &str, dst: &str) -> WResult<u64> {
        ops::reflink(&mut self.state, src, dst)
    }

    pub fn write(&mut self, path: &str, offset: u64, data: &[u8]) -> WResult<()> {
        ops::write(&mut self.state, &mut self.dev, path, offset, data)
    }

    pub fn write_pattern(
        &mut self,
        path: &str,
        offset: u64,
        len: u64,
        seed: u8,
    ) -> WResult<()> {
        ops::write_pattern(&mut self.state, &mut self.dev, path, offset, len, seed)
    }

    pub fn truncate(&mut self, path: &str, size: u64) -> WResult<()> {
        ops::truncate(&mut self.state, &mut self.dev, path, size)
    }

    pub fn fallocate(&mut self, path: &str, offset: u64, len: u64) -> WResult<()> {
        ops::fallocate(&mut self.state, &mut self.dev, path, offset, len)
    }

    pub fn punch_hole(&mut self, path: &str, offset: u64, len: u64) -> WResult<()> {
        ops::punch_hole(&mut self.state, &mut self.dev, path, offset, len)
    }

    pub fn unlink(&mut self, path: &str) -> WResult<()> {
        ops::unlink(&mut self.state, path)
    }

    pub fn rmdir(&mut self, path: &str) -> WResult<()> {
        ops::rmdir(&mut self.state, path)
    }

    pub fn rename(&mut self, src: &str, dst: &str, replace: bool) -> WResult<()> {
        ops::rename(&mut self.state, src, dst, replace)
    }

    pub fn symlink(&mut self, target: &str, path: &str) -> WResult<u64> {
        ops::symlink(&mut self.state, target, path)
    }

    pub fn snapshot(&mut self, name: &str) -> WResult<()> {
        ops::snapshot(&mut self.state, name)
    }

    pub fn setxattr(
        &mut self,
        path: &str,
        name: &str,
        value: &[u8],
        flags: u32,
    ) -> WResult<()> {
        ops::setxattr(&mut self.state, path, name, value, flags)
    }

    pub fn removexattr(&mut self, path: &str, name: &str) -> WResult<()> {
        ops::removexattr(&mut self.state, path, name)
    }

    pub fn getxattr(&self, path: &str, name: &str) -> WResult<Option<Vec<u8>>> {
        ops::getxattr(&self.state, path, name)
    }

    pub fn listxattr(&self, path: &str) -> WResult<Vec<(String, Vec<u8>)>> {
        ops::listxattr(&self.state, path)
    }

    pub fn statfs(&self) -> StatFs {
        ops::statfs(&self.state)
    }

    pub fn commit(&mut self) -> WResult<CommitStats> {
        commit::commit(&mut self.dev, &mut self.state)
    }

    pub fn commit_force(&mut self) -> WResult<CommitStats> {
        // Rebuilding the refcount tree with no dirty item keys is a legal
        // transaction; the commit path already rebuilds derived trees.
        commit::commit_force(&mut self.dev, &mut self.state)
    }

    pub fn repair_refcounts(&mut self) -> WResult<(usize, CommitStats)> {
        let changed = self.state.rebuild_refcounts(&mut self.dev)?;
        let stats = commit::commit_force(&mut self.dev, &mut self.state)?;
        Ok((changed, stats))
    }

    pub fn read_file(&mut self, path: &str) -> WResult<Vec<u8>> {
        let ino = ops::resolve(&self.state, path)?;
        read_file(&self.state, &mut self.dev, ino)
    }

    pub fn model(&mut self) -> WResult<Model> {
        Model::from_state(&self.state, &mut self.dev)
    }

    pub fn inode(&self, path: &str) -> WResult<(u64, Inode)> {
        let ino = ops::resolve(&self.state, path)?;
        let inode = *self
            .state
            .inodes
            .get(&ino)
            .ok_or(WriteError::NotFound)?;
        Ok((ino, inode))
    }

    pub fn list_dir(&self, path: &str) -> WResult<Vec<(String, u64, u8, u64)>> {
        let ino = ops::resolve(&self.state, path)?;
        let inode = self
            .state
            .inodes
            .get(&ino)
            .ok_or(WriteError::NotFound)?;
        if !inode.is_dir() {
            return Err(WriteError::NotDirectory);
        }
        let mut out = Vec::new();
        for (key, ent) in self
            .state
            .dirs
            .iter()
            .filter(|(k, _)| k.dir == ino)
        {
            let name = core::str::from_utf8(&key.name)
                .map_err(|_| WriteError::Corrupt("non-UTF-8 name".into()))?
                .to_string();
            let target = self
                .state
                .inodes
                .get(&ent.ino)
                .ok_or(WriteError::NotFound)?;
            out.push((name, ent.ino, ent.file_type, target.size));
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }

    /// Verify every written data block against the checksum tree and every
    /// extent's single-block checksum field. Returns (blocks, bytes).
    pub fn verify(&mut self) -> WResult<(u64, u64)> {
        let mut blocks = 0u64;
        let mut bytes = 0u64;
        let extents: Vec<_> = self
            .state
            .extents
            .iter()
            .map(|(&k, &v)| (k, v))
            .collect();
        let seed = self.state.seed();
        let mut buf: ffs2_core::Block = [0u8; ffs2_core::BLOCK_SIZE];
        for ((ino, logical), ext) in extents {
            let inode = self
                .state
                .inodes
                .get(&ino)
                .ok_or(WriteError::Corrupt("extent for missing inode".into()))?;
            let nblocks = State::file_blocks(inode.size);
            if logical >= nblocks {
                return Err(WriteError::Corrupt(format!(
                    "extent beyond file size: ino {ino} logical {logical}"
                )));
            }
            for i in 0..ext.length as u64 {
                let p = ext.physical + i;
                if ext.flags & ffs2_core::extent::EXTENT_UNWRITTEN != 0 {
                    continue;
                }
                ffs2_core::block::read_block(&mut self.dev, p, &mut buf)?;
                let crc = ffs2_core::crc::crc32c_seeded(seed, &buf);
                match self.state.checksums.get(&p) {
                    Some(&stored) if stored == crc => {}
                    Some(&stored) => {
                        return Err(WriteError::Corrupt(format!(
                            "block {p}: checksum 0x{stored:08x} != computed 0x{crc:08x}"
                        )))
                    }
                    None => {
                        return Err(WriteError::Corrupt(format!(
                            "written block {p} has no checksum entry"
                        )))
                    }
                }
                if ext.length == 1 && ext.checksum != 0 && ext.checksum != crc {
                    return Err(WriteError::Corrupt(format!(
                        "extent ino {ino} logical {logical}: inline checksum mismatch"
                    )));
                }
                blocks += 1;
            }
            bytes += ext.length as u64 * ffs2_core::BLOCK_SIZE as u64;
        }
        Ok((blocks, bytes))
    }

    pub fn dir_key_count(&self, dir: u64) -> usize {
        self.state
            .dirs
            .keys()
            .filter(|k| k.dir == dir)
            .count()
    }

    pub fn dirty(&self) -> usize {
        self.state.dirty_count()
    }

    pub fn lookup_name(&self, dir: &str, name: &str) -> WResult<(u64, u8)> {
        let ino = ops::resolve(&self.state, dir)?;
        let hash = ffs2_core::directory::dir_hash(
            self.state.seed(),
            &self.state.sb.uuid.0,
            name.as_bytes(),
        );
        let ent = self
            .state
            .lookup(ino, hash, name.as_bytes())
            .ok_or(WriteError::NotFound)?;
        Ok((ent.ino, ent.file_type))
    }

    pub fn child_names(&self, dir_ino: u64) -> Vec<String> {
        self.state
            .dirs
            .iter()
            .filter(|(k, _)| k.dir == dir_ino)
            .map(|(k, _)| String::from_utf8_lossy(&k.name).into_owned())
            .collect()
    }
}
