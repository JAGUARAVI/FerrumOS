//! File and directory mutations for the kernel FFS2 write path.
//!
//! Ported from `ffs2/writer/src/ops.rs` (create/mkdir/unlink/rmdir/write/
//! truncate).  Operations take a parent inode + name instead of a path string,
//! because the VFS has already resolved the name and guarantees it does not
//! contain `/` or `..`.  Every mutating operation validates and preflights
//! before it changes the in-memory state; the caller commits one transaction.

use alloc::vec::Vec;

use ffs2_core::block::{read_block, write_block, Block, BlockDevice, BLOCK_SIZE};
use ffs2_core::crc::crc32c_seeded;
use ffs2_core::directory::{dir_hash, file_type_from_inode, DirEntry, DT_DIR, DT_LNK, DT_REG};
use ffs2_core::acl::{AclKind, PosixAcl};
use ffs2_core::extent::{Extent, EXTENT_UNWRITTEN};
use ffs2_core::inode::{Inode, MAX_INLINE, S_IFDIR, S_IFLNK, S_IFMT, S_IFREG};
use ffs2_core::key::MAX_NAME_LEN;
use ffs2_core::xattr as xa;

use super::state::{file_blocks, DirKey, Writer, XattrKey};
use super::{now_ns, WError, WResult, MAX_XATTRS};

const NAME_MAX: usize = MAX_NAME_LEN;

fn validate_name(name: &[u8]) -> WResult<()> {
    if name.is_empty() || name.len() > NAME_MAX {
        return Err(WError::Invalid);
    }
    if name == b"." || name == b".." {
        return Err(WError::Invalid);
    }
    if name.contains(&0) || name.contains(&b'/') {
        return Err(WError::Invalid);
    }
    if core::str::from_utf8(name).is_err() {
        return Err(WError::Invalid);
    }
    Ok(())
}

fn stamp(inode: &mut Inode, now: i64) {
    inode.mtime_ns = now;
    inode.ctime_ns = now;
}

fn drop_xattrs(w: &mut Writer, ino: u64) {
    let keys: Vec<XattrKey> = w
        .xattrs
        .range(XattrKey::new(ino, 0, &[])..)
        .take_while(|(k, _)| k.ino == ino)
        .map(|(k, _)| k.clone())
        .collect();
    for key in keys {
        w.xattrs.remove(&key);
        w.touch_xattr(key);
    }
}

fn new_inode(mode: u32, parent: u64, generation: u64, now: i64) -> Inode {
    new_inode_meta(mode, parent, generation, now, 0, 0)
}

fn new_inode_meta(
    mode: u32,
    parent: u64,
    generation: u64,
    now: i64,
    uid: u32,
    gid: u32,
) -> Inode {
    let mut inode = Inode::empty();
    inode.mode = mode;
    inode.uid = uid;
    inode.gid = gid;
    inode.nlink = 1;
    inode.generation = generation;
    inode.parent_ino = parent;
    inode.atime_ns = now;
    inode.mtime_ns = now;
    inode.ctime_ns = now;
    inode.btime_ns = now;
    inode
}

fn dir_inode(parent: u64, generation: u64, now: i64) -> Inode {
    dir_inode_meta(parent, generation, now, 0o755, 0, 0)
}

fn dir_inode_meta(
    parent: u64,
    generation: u64,
    now: i64,
    mode: u32,
    uid: u32,
    gid: u32,
) -> Inode {
    let mut inode = Inode::empty();
    inode.mode = S_IFDIR | (mode & 0o7777);
    inode.uid = uid;
    inode.gid = gid;
    inode.nlink = 2;
    inode.generation = generation;
    inode.parent_ino = parent;
    inode.atime_ns = now;
    inode.mtime_ns = now;
    inode.ctime_ns = now;
    inode.btime_ns = now;
    inode
}

fn inline_clear(inode: &mut Inode) {
    inode.inline_len = 0;
    inode.inline_data = [0u8; MAX_INLINE];
}

fn set_inline(inode: &mut Inode, data: &[u8]) -> WResult<()> {
    if data.len() > MAX_INLINE {
        return Err(WError::Invalid);
    }
    inode.inline_data = [0u8; MAX_INLINE];
    inode.inline_data[..data.len()].copy_from_slice(data);
    inode.inline_len = data.len() as u16;
    inode.size = data.len() as u64;
    inode.blocks = 0;
    Ok(())
}

impl Writer {
    fn hash_name(&self, name: &[u8]) -> u64 {
        dir_hash(self.seed(), &self.sb.uuid.0, name)
    }

    pub fn inode(&self, ino: u64) -> WResult<Inode> {
        self.inodes.get(&ino).copied().ok_or(WError::NotFound)
    }

    pub fn lookup_name(&self, parent: u64, name: &[u8]) -> WResult<Option<DirEntry>> {
        validate_name(name)?;
        Ok(self.lookup(parent, self.hash_name(name), name))
    }

    fn parent_dir(&self, parent: u64) -> WResult<()> {
        let inode = self.inodes.get(&parent).ok_or(WError::NotFound)?;
        if !inode.is_dir() {
            return Err(WError::NotDirectory);
        }
        Ok(())
    }

    pub fn create(&mut self, parent: u64, name: &[u8], mode: u32) -> WResult<u64> {
        self.create_meta(parent, name, mode, 0, 0)
    }

    pub fn create_meta(
        &mut self,
        parent: u64,
        name: &[u8],
        mode: u32,
        uid: u32,
        gid: u32,
    ) -> WResult<u64> {
        self.require_meta_space(64)?;
        if self.inodes.len() >= super::MAX_INODES || self.dirs.len() >= super::MAX_DIRENTS {
            return Err(WError::NoSpace);
        }
        validate_name(name)?;
        self.parent_dir(parent)?;
        let hash = self.hash_name(name);
        if self.lookup(parent, hash, name).is_some() {
            return Err(WError::Exists);
        }
        self.quota_check_inode(uid, gid)?;
        let ino = self.alloc_ino()?;
        let generation = self.commit_generation()?;
        let now = now_ns();
        let inode = new_inode_meta(S_IFREG | (mode & 0o7777), parent, generation, now, uid, gid);
        self.quota_charge_inode(uid, gid)?;
        self.inodes.insert(ino, inode);
        self.touch_inode(ino);
        let key = DirKey::new(parent, hash, name);
        self.dirs.insert(key.clone(), DirEntry::new(ino, DT_REG));
        self.touch_dir(key);
        if let Some(p) = self.inodes.get_mut(&parent) {
            stamp(p, now);
        }
        self.touch_inode(parent);
        Ok(ino)
    }

    pub fn mkdir(&mut self, parent: u64, name: &[u8]) -> WResult<u64> {
        self.mkdir_meta(parent, name, 0o755, 0, 0)
    }

    pub fn mkdir_meta(
        &mut self,
        parent: u64,
        name: &[u8],
        mode: u32,
        uid: u32,
        gid: u32,
    ) -> WResult<u64> {
        self.require_meta_space(64)?;
        if self.inodes.len() >= super::MAX_INODES || self.dirs.len() >= super::MAX_DIRENTS {
            return Err(WError::NoSpace);
        }
        validate_name(name)?;
        self.parent_dir(parent)?;
        let hash = self.hash_name(name);
        if self.lookup(parent, hash, name).is_some() {
            return Err(WError::Exists);
        }
        self.quota_check_inode(uid, gid)?;
        let ino = self.alloc_ino()?;
        let generation = self.commit_generation()?;
        let now = now_ns();
        self.quota_charge_inode(uid, gid)?;
        self.inodes
            .insert(ino, dir_inode_meta(parent, generation, now, mode, uid, gid));
        self.touch_inode(ino);
        let key = DirKey::new(parent, hash, name);
        self.dirs.insert(key.clone(), DirEntry::new(ino, DT_DIR));
        self.touch_dir(key);
        if let Some(p) = self.inodes.get_mut(&parent) {
            p.nlink = p.nlink.checked_add(1).ok_or(WError::Corrupt)?;
            stamp(p, now);
        }
        self.touch_inode(parent);
        Ok(ino)
    }

    /// Update the DAC metadata of an existing inode.  Only the permission
    /// bits are replaced; the file type and contents are untouched.
    pub fn set_meta(&mut self, ino: u64, mode: u32, uid: u32, gid: u32) -> WResult<()> {
        let now = now_ns();
        let inode = self.inodes.get_mut(&ino).ok_or(WError::NotFound)?;
        if !inode.is_dir() && !inode.is_file() && !inode.is_symlink() {
            return Err(WError::Unsupported);
        }
        inode.mode = (inode.mode & S_IFMT) | (mode & 0o7777);
        inode.uid = uid;
        inode.gid = gid;
        stamp(inode, now);
        self.touch_inode(ino);
        Ok(())
    }

    /// Read one xattr record and decode it to its payload.
    pub fn xattr_get(
        &self,
        ino: u64,
        namespace: u8,
        name: &[u8],
    ) -> WResult<Option<Vec<u8>>> {
        let key = XattrKey::new(ino, namespace, name);
        match self.xattrs.get(&key) {
            Some(record) => Ok(Some(
                xa::decode_record(self.seed(), record)?.to_vec(),
            )),
            None => Ok(None),
        }
    }

    /// Iterate all xattrs of `ino` in key order. The callback sees the bare
    /// stored name (without the Linux `namespace.` prefix) and the decoded
    /// value.
    pub fn xattr_list<F>(&self, ino: u64, f: &mut F) -> WResult<usize>
    where
        F: FnMut(u8, &[u8], &[u8]) -> WResult<()>,
    {
        let mut count = 0usize;
        for (key, record) in self.xattrs_for(ino) {
            let value = xa::decode_record(self.seed(), &record)?;
            f(key.namespace, &key.name, value)?;
            count += 1;
        }
        Ok(count)
    }

    fn apply_acl_mode(&mut self, ino: u64, value: &[u8]) -> WResult<()> {
        let acl = PosixAcl::decode(value)?;
        let now = now_ns();
        let inode = self.inodes.get_mut(&ino).ok_or(WError::NotFound)?;
        inode.mode =
            (inode.mode & S_IFMT) | (acl.mode_perm_bits() as u32) | (inode.mode & 0o7000);
        stamp(inode, now);
        self.touch_inode(ino);
        Ok(())
    }

    /// Set or replace one xattr. `flags` is the Linux XATTR_CREATE/REPLACE
    /// pair. ACL values are validated and the access ACL updates the inode
    /// mode permission class in the same COW transaction.
    pub fn xattr_set(
        &mut self,
        ino: u64,
        namespace: u8,
        name: &[u8],
        value: &[u8],
        flags: u32,
    ) -> WResult<()> {
        if flags & !(1 | 2) != 0 {
            return Err(WError::Invalid);
        }
        xa::validate_name(namespace, name).map_err(|_| WError::Invalid)?;
        xa::validate_value(value).map_err(|_| WError::Invalid)?;
        let inode = *self.inodes.get(&ino).ok_or(WError::NotFound)?;
        let kind = xa::acl_kind(namespace, name);
        if let Some(kind) = kind {
            PosixAcl::decode(value).map_err(|_| WError::Invalid)?;
            if kind == AclKind::Default && !inode.is_dir() {
                return Err(WError::Invalid);
            }
        }
        let key = XattrKey::new(ino, namespace, name);
        let exists = self.xattrs.contains_key(&key);
        if flags & 1 != 0 && exists {
            return Err(WError::Exists);
        }
        if flags & 2 != 0 && !exists {
            return Err(WError::NotFound);
        }
        if !exists && self.xattrs.len() >= MAX_XATTRS {
            return Err(WError::NoSpace);
        }
        self.require_meta_space(32)?;
        let mut record = [0u8; xa::XATTR_RECORD_MAX];
        let n = xa::encode_record(self.seed(), value, &mut record)
            .map_err(|_| WError::Invalid)?;
        self.xattrs.insert(key.clone(), record[..n].to_vec());
        self.touch_xattr(key);
        if kind == Some(AclKind::Access) {
            self.apply_acl_mode(ino, value)?;
        }
        let now = now_ns();
        if let Some(inode) = self.inodes.get_mut(&ino) {
            inode.ctime_ns = now;
        }
        self.touch_inode(ino);
        Ok(())
    }

    /// Remove one xattr. A missing name is `NotFound` (Linux ENODATA).
    pub fn xattr_remove(&mut self, ino: u64, namespace: u8, name: &[u8]) -> WResult<()> {
        xa::validate_name(namespace, name)?;
        if !self.inodes.contains_key(&ino) {
            return Err(WError::NotFound);
        }
        let key = XattrKey::new(ino, namespace, name);
        if self.xattrs.remove(&key).is_none() {
            return Err(WError::NotFound);
        }
        self.touch_xattr(key);
        let now = now_ns();
        if let Some(inode) = self.inodes.get_mut(&ino) {
            inode.ctime_ns = now;
        }
        self.touch_inode(ino);
        Ok(())
    }

    /// Update the POSIX timestamps of an existing inode.  `None` leaves that
    /// field unchanged; ctime always advances.  The caller commits the
    /// transaction, so a snapshot taken before this call retains the old
    /// metadata and a crash before publication leaves the old generation.
    pub fn set_times(
        &mut self,
        ino: u64,
        atime_ns: Option<i64>,
        mtime_ns: Option<i64>,
    ) -> WResult<()> {
        let now = now_ns();
        let inode = self.inodes.get_mut(&ino).ok_or(WError::NotFound)?;
        if !inode.is_dir() && !inode.is_file() && !inode.is_symlink() {
            return Err(WError::Unsupported);
        }
        if let Some(a) = atime_ns {
            inode.atime_ns = a.max(0);
        }
        if let Some(m) = mtime_ns {
            inode.mtime_ns = m.max(0);
        }
        inode.ctime_ns = now.max(0);
        self.touch_inode(ino);
        Ok(())
    }

    /// Create a symlink inode.  Short targets live in the format's inline
    /// area; longer ones are written to extents by the caller in the same COW
    /// transaction (`Fs2::symlink_entry`).
    pub fn symlink_meta(
        &mut self,
        parent: u64,
        name: &[u8],
        target: &[u8],
        mode: u32,
        uid: u32,
        gid: u32,
    ) -> WResult<u64> {
        self.require_meta_space(64)?;
        if self.inodes.len() >= super::MAX_INODES || self.dirs.len() >= super::MAX_DIRENTS {
            return Err(WError::NoSpace);
        }
        validate_name(name)?;
        self.parent_dir(parent)?;
        let hash = self.hash_name(name);
        if self.lookup(parent, hash, name).is_some() {
            return Err(WError::Exists);
        }
        let ino = self.alloc_ino()?;
        let generation = self.commit_generation()?;
        let now = now_ns();
        let mut inode = new_inode_meta(S_IFLNK | (mode & 0o7777), parent, generation, now, uid, gid);
        if target.len() <= MAX_INLINE {
            set_inline(&mut inode, target)?;
        } else {
            inode.size = target.len() as u64;
        }
        self.inodes.insert(ino, inode);
        self.touch_inode(ino);
        let key = DirKey::new(parent, hash, name);
        self.dirs.insert(key.clone(), DirEntry::new(ino, DT_LNK));
        self.touch_dir(key);
        if let Some(p) = self.inodes.get_mut(&parent) {
            stamp(p, now);
        }
        self.touch_inode(parent);
        Ok(ino)
    }

    /// Add a directory entry for an existing non-directory inode and raise its
    /// link count.  FFS2 stores `nlink` in the inode record and `fsck.ffs2`
    /// cross-checks it against the number of directory entries.
    pub fn link_meta(&mut self, parent: u64, name: &[u8], ino: u64) -> WResult<()> {
        self.require_meta_space(32)?;
        validate_name(name)?;
        self.parent_dir(parent)?;
        let inode = *self.inodes.get(&ino).ok_or(WError::NotFound)?;
        if inode.is_dir() {
            return Err(WError::IsDirectory);
        }
        let hash = self.hash_name(name);
        if self.lookup(parent, hash, name).is_some() {
            return Err(WError::Exists);
        }
        let kind = file_type_from_inode(&inode).ok_or(WError::Invalid)?;
        let now = now_ns();
        let key = DirKey::new(parent, hash, name);
        self.dirs.insert(key.clone(), DirEntry::new(ino, kind));
        self.touch_dir(key);
        if let Some(inode) = self.inodes.get_mut(&ino) {
            inode.nlink = inode.nlink.checked_add(1).ok_or(WError::Corrupt)?;
            stamp(inode, now);
        }
        self.touch_inode(ino);
        if let Some(p) = self.inodes.get_mut(&parent) {
            stamp(p, now);
        }
        self.touch_inode(parent);
        Ok(())
    }

    fn ensure_not_ancestor(&self, dir: u64, target_parent: u64) -> WResult<()> {
        let mut cur = target_parent;
        let mut guard = 0;
        while cur != 1 && guard < 1024 {
            if cur == dir {
                return Err(WError::Invalid);
            }
            let inode = self.inodes.get(&cur).ok_or(WError::NotFound)?;
            cur = inode.parent_ino;
            guard += 1;
        }
        Ok(())
    }

    /// Rename a file or directory within the same FFS2 mount.  This mirrors
    /// the tested host writer state machine: type checks, empty-directory
    /// replacement, parent link counts and parent_ino updates.
    pub fn rename(
        &mut self,
        src_parent: u64,
        src_name: &[u8],
        dst_parent: u64,
        dst_name: &[u8],
    ) -> WResult<()> {
        self.require_meta_space(96)?;
        validate_name(src_name)?;
        validate_name(dst_name)?;
        self.parent_dir(src_parent)?;
        self.parent_dir(dst_parent)?;
        let src_hash = self.hash_name(src_name);
        let src_key = DirKey::new(src_parent, src_hash, src_name);
        let src_ent = *self.dirs.get(&src_key).ok_or(WError::NotFound)?;
        let src_ino = src_ent.ino;
        if src_ino == 1 {
            return Err(WError::Invalid);
        }
        let dst_hash = self.hash_name(dst_name);
        let dst_key = DirKey::new(dst_parent, dst_hash, dst_name);
        let dst_ent = self.dirs.get(&dst_key).copied();
        if let Some(d) = dst_ent {
            if d.ino == src_ino {
                return Ok(());
            }
            if d.ino == 1 {
                return Err(WError::Invalid);
            }
        }
        let src_inode = self.inode(src_ino)?;
        if src_inode.is_dir() {
            self.ensure_not_ancestor(src_ino, dst_parent)?;
            if let Some(d) = dst_ent {
                let dst_inode = self.inode(d.ino)?;
                if !dst_inode.is_dir() {
                    return Err(WError::NotDirectory);
                }
                if self.has_dir_children(d.ino) {
                    return Err(WError::NotEmpty);
                }
            }
        } else if let Some(d) = dst_ent {
            let dst_inode = self.inode(d.ino)?;
            if dst_inode.is_dir() {
                return Err(WError::IsDirectory);
            }
        }

        // Replace the destination first (the VFS may already have removed a
        // non-directory destination before calling mount::rename).
        if let Some(d) = dst_ent {
            let dst_inode = self.inode(d.ino)?;
            if dst_inode.is_dir() {
                self.rmdir_key(dst_parent, dst_key.clone(), d.ino)?;
            } else {
                self.unlink_key(dst_parent, dst_key.clone(), d.ino)?;
            }
        }

        let now = now_ns();
        self.dirs.remove(&src_key);
        self.touch_dir(src_key);
        let kind = file_type_from_inode(&src_inode).ok_or(WError::Invalid)?;
        self.dirs
            .insert(dst_key.clone(), DirEntry::new(src_ino, kind));
        self.touch_dir(dst_key);

        if src_inode.is_dir() && src_parent != dst_parent {
            if let Some(p) = self.inodes.get_mut(&src_parent) {
                p.nlink = p.nlink.checked_sub(1).ok_or(WError::Corrupt)?;
                stamp(p, now);
            }
            self.touch_inode(src_parent);
            if let Some(p) = self.inodes.get_mut(&dst_parent) {
                p.nlink = p.nlink.checked_add(1).ok_or(WError::Corrupt)?;
                stamp(p, now);
            }
            self.touch_inode(dst_parent);
            if let Some(inode) = self.inodes.get_mut(&src_ino) {
                inode.parent_ino = dst_parent;
                stamp(inode, now);
            }
            self.touch_inode(src_ino);
        } else if !src_inode.is_dir() && src_parent != dst_parent {
            if let Some(inode) = self.inodes.get_mut(&src_ino) {
                if inode.parent_ino == src_parent {
                    inode.parent_ino = dst_parent;
                    stamp(inode, now);
                }
            }
            self.touch_inode(src_ino);
        }
        Ok(())
    }

    /// Remove `name` from `parent`: a regular file is unlinked, an empty
    /// directory is removed.  A non-empty directory returns `NotEmpty`.
    pub fn remove(&mut self, parent: u64, name: &[u8]) -> WResult<()> {
        validate_name(name)?;
        self.parent_dir(parent)?;
        let hash = self.hash_name(name);
        let key = DirKey::new(parent, hash, name);
        let ent = *self.dirs.get(&key).ok_or(WError::NotFound)?;
        let inode = *self.inodes.get(&ent.ino).ok_or(WError::NotFound)?;
        if inode.is_dir() {
            self.rmdir_key(parent, key, ent.ino)
        } else {
            self.unlink_key(parent, key, ent.ino)
        }
    }

    fn unlink_key(&mut self, parent: u64, key: DirKey, ino: u64) -> WResult<()> {
        let now = now_ns();
        self.dirs.remove(&key);
        self.touch_dir(key);
        let (nlink, was_parent) = {
            let inode = self.inodes.get_mut(&ino).ok_or(WError::NotFound)?;
            inode.nlink = inode.nlink.checked_sub(1).ok_or(WError::Corrupt)?;
            (inode.nlink, inode.parent_ino == parent)
        };
        self.touch_inode(ino);
        if nlink == 0 {
            let released = *self.inodes.get(&ino).ok_or(WError::Corrupt)?;
            self.free_all_extents(ino)?;
            let inode = self.inodes.get_mut(&ino).ok_or(WError::Corrupt)?;
            inline_clear(inode);
            drop_xattrs(self, ino);
            self.inodes.remove(&ino);
            self.release_ino(ino);
            self.quota_release_inode(&released);
        } else if was_parent {
            if let Some(next) = self.other_parent(ino, parent) {
                if let Some(inode) = self.inodes.get_mut(&ino) {
                    inode.parent_ino = next;
                    stamp(inode, now);
                }
                self.touch_inode(ino);
            }
        }
        if let Some(p) = self.inodes.get_mut(&parent) {
            stamp(p, now);
        }
        self.touch_inode(parent);
        Ok(())
    }

    fn rmdir_key(&mut self, parent: u64, key: DirKey, ino: u64) -> WResult<()> {
        if ino == 1 {
            return Err(WError::Invalid);
        }
        if self.has_dir_children(ino) {
            return Err(WError::NotEmpty);
        }
        let now = now_ns();
        self.dirs.remove(&key);
        self.touch_dir(key);
        drop_xattrs(self, ino);
        let released = *self.inodes.get(&ino).ok_or(WError::Corrupt)?;
        self.inodes.remove(&ino);
        self.touch_inode(ino);
        self.release_ino(ino);
        self.quota_release_inode(&released);
        if let Some(p) = self.inodes.get_mut(&parent) {
            p.nlink = p.nlink.checked_sub(1).ok_or(WError::Corrupt)?;
            stamp(p, now);
        }
        self.touch_inode(parent);
        Ok(())
    }

    fn other_parent(&self, ino: u64, exclude: u64) -> Option<u64> {
        self.dirs
            .iter()
            .find(|(k, e)| e.ino == ino && k.dir != exclude)
            .map(|(k, _)| k.dir)
    }

    fn extent_checksum(&self, physical: u64, length: u32) -> u32 {
        if length == 1 && self.checksums.contains_key(&physical) {
            self.checksums[&physical]
        } else {
            0
        }
    }

    fn insert_new_extent(
        &mut self,
        ino: u64,
        logical: u64,
        physical: u64,
        length: u32,
        flags: u16,
        single_crc: u32,
    ) -> WResult<()> {
        let mut start = logical;
        let mut phys = physical;
        let mut len = length;
        if start > 0 {
            if let Some((&(_, pstart), &prev)) =
                self.extents.range((ino, 0)..(ino, start)).next_back()
            {
                if pstart + prev.length as u64 == start
                    && prev.flags == flags
                    && prev.physical + prev.length as u64 == phys
                    && prev.length as u64 + len as u64 <= u32::MAX as u64
                {
                    start = pstart;
                    phys = prev.physical;
                    len += prev.length;
                    self.extents.remove(&(ino, pstart));
                    self.touch_extent(ino, pstart);
                }
            }
        }
        if let Some(next) = self.extents.get(&(ino, start + len as u64)).copied() {
            if next.flags == flags
                && phys + len as u64 == next.physical
                && len as u64 + next.length as u64 <= u32::MAX as u64
            {
                self.extents.remove(&(ino, start + len as u64));
                self.touch_extent(ino, start + len as u64);
                len += next.length;
            }
        }
        let checksum = if len == 1 {
            if flags & EXTENT_UNWRITTEN != 0 {
                0
            } else {
                single_crc
            }
        } else {
            0
        };
        if !self.extents.contains_key(&(ino, start)) && self.extents.len() >= super::MAX_EXTENTS {
            return Err(WError::NoSpace);
        }
        self.extents
            .insert((ino, start), Extent::new(phys, len, flags, checksum));
        self.touch_extent(ino, start);
        Ok(())
    }

    fn clear_range(&mut self, ino: u64, start: u64, end: u64) -> WResult<()> {
        if start >= end {
            return Ok(());
        }
        let mut overlapping: Vec<(u64, Extent)> = self
            .extents
            .range((ino, 0)..=(ino, u64::MAX))
            .filter(|(&(_, l), e)| l < end && l + e.length as u64 > start)
            .map(|(&(_, l), &e)| (l, e))
            .collect();
        overlapping.sort_unstable_by_key(|x| x.0);
        for (old_start, old) in overlapping {
            let old_end = old_start + old.length as u64;
            let ov_start = core::cmp::max(old_start, start);
            let ov_end = core::cmp::min(old_end, end);
            let ov_len = ov_end - ov_start;
            let first_phys = old.physical + (ov_start - old_start);
            for p in first_phys..first_phys + ov_len {
                self.free_data_block(p)?;
            }
            self.extents.remove(&(ino, old_start));
            self.touch_extent(ino, old_start);
            if old_start < ov_start {
                let len = (ov_start - old_start) as u32;
                let crc = self.extent_checksum(old.physical, len);
                self.extents
                    .insert((ino, old_start), Extent::new(old.physical, len, old.flags, crc));
                self.touch_extent(ino, old_start);
            }
            if ov_end < old_end {
                let len = (old_end - ov_end) as u32;
                let phys = old.physical + (ov_end - old_start);
                let crc = self.extent_checksum(phys, len);
                self.extents
                    .insert((ino, ov_end), Extent::new(phys, len, old.flags, crc));
                self.touch_extent(ino, ov_end);
            }
        }
        Ok(())
    }

    fn free_all_extents(&mut self, ino: u64) -> WResult<()> {
        let list = self.extents_for(ino);
        for (logical, ext) in list {
            self.extents.remove(&(ino, logical));
            self.touch_extent(ino, logical);
            for p in ext.physical..ext.physical + ext.length as u64 {
                self.free_data_block(p)?;
            }
        }
        Ok(())
    }

    fn recompute_blocks(&self, ino: u64) -> u64 {
        self.extents_for(ino)
            .iter()
            .map(|(_, e)| e.length as u64)
            .sum()
    }

    fn inline_capable(&self, ino: u64, inode: &Inode) -> bool {
        inode.inline_len > 0
            || (inode.size == 0 && inode.blocks == 0 && self.extents_for(ino).is_empty())
    }

    fn extent_span_at(&self, ino: u64, logical: u64) -> Option<(u64, Extent)> {
        let ((_, start), _) = self.extents.range((ino, 0)..=(ino, logical)).next_back()?;
        let start = *start;
        let ext = *self.extents.get(&(ino, start))?;
        if logical < start + ext.length as u64 {
            Some((start, ext))
        } else {
            None
        }
    }

    fn read_block_contents<D: BlockDevice>(
        &mut self,
        dev: &mut D,
        ino: u64,
        logical: u64,
    ) -> WResult<Block> {
        let mut block: Block = [0u8; BLOCK_SIZE];
        if let Some((start, ext)) = self.extent_span_at(ino, logical) {
            if ext.flags & EXTENT_UNWRITTEN == 0 {
                let physical = ext.physical + (logical - start);
                read_block(dev, physical, &mut block).map_err(|_| WError::Io)?;
                let stored = self.checksums.get(&physical).copied().ok_or(WError::Corrupt)?;
                if crc32c_seeded(self.seed(), &block) != stored {
                    return Err(WError::Corrupt);
                }
            }
        }
        Ok(block)
    }

    fn grow_inline_to_extent<D: BlockDevice>(&mut self, dev: &mut D, ino: u64) -> WResult<()> {
        let inode = self.inode(ino)?;
        if inode.inline_len == 0 {
            return Ok(());
        }
        let block_no = self.alloc_data_run(1)?;
        let mut block: Block = [0u8; BLOCK_SIZE];
        block[..inode.inline_len as usize]
            .copy_from_slice(&inode.inline_data[..inode.inline_len as usize]);
        write_block(dev, block_no, &block).map_err(|_| WError::Io)?;
        let crc = crc32c_seeded(self.seed(), &block);
        self.set_checksum(block_no, crc);
        self.insert_new_extent(ino, 0, block_no, 1, 0, crc)?;
        {
            let inode = self.inodes.get_mut(&ino).ok_or(WError::Corrupt)?;
            inline_clear(inode);
        }
        let blocks = self.recompute_blocks(ino);
        if let Some(inode) = self.inodes.get_mut(&ino) {
            inode.blocks = blocks;
        }
        self.touch_inode(ino);
        Ok(())
    }

    /// Allocate unwritten extents covering `[offset, offset+len)` and grow the
    /// file to at least the end of that range (mode 0).  Already-covered
    /// blocks are left alone, so this never overlaps an existing extent.  The
    /// inode `blocks` counter and the commit's free/refcount/checksum
    /// accounting treat unwritten extents exactly like any other allocation.
    pub fn fallocate<D: BlockDevice>(
        &mut self,
        _dev: &mut D,
        ino: u64,
        offset: u64,
        len: u64,
    ) -> WResult<()> {
        if len == 0 {
            return Ok(());
        }
        let end = offset.checked_add(len).ok_or(WError::Invalid)?;
        let inode = self.inode(ino)?;
        if inode.is_dir() {
            return Err(WError::IsDirectory);
        }
        if !inode.is_file() && !inode.is_symlink() {
            return Err(WError::Unsupported);
        }
        if inode.inline_len > 0 {
            // Promote inline content to an extent before adding unwritten
            // blocks; an inline inode cannot also carry extents.
            self.require_data_space(1)?;
            self.grow_inline_to_extent(_dev, ino)?;
        }
        let start_block = offset / BLOCK_SIZE as u64;
        let end_block = (end + BLOCK_SIZE as u64 - 1) / BLOCK_SIZE as u64;
        let mut holes: Vec<(u64, u64)> = Vec::new();
        let mut logical = start_block;
        while logical < end_block {
            if self.extent_at(ino, logical).is_some() {
                logical += 1;
                continue;
            }
            let run_start = logical;
            while logical < end_block && self.extent_at(ino, logical).is_none() {
                logical += 1;
            }
            holes.push((run_start, logical - run_start));
        }
        let need: u64 = holes.iter().map(|(_, n)| *n).sum();
        self.require_data_space(need)?;
        self.require_meta_space(96 + need / 64)?;
        if self.extents.len().saturating_add(holes.len()) > super::MAX_EXTENTS {
            return Err(WError::NoSpace);
        }
        self.quota_check_blocks(
            self.inode(ino)?.uid,
            self.inode(ino)?.gid,
            need,
        )?;
        let old_blocks = self.inode(ino)?.blocks;
        for (logical, n) in &holes {
            let mut got = false;
            for want in [*n, 1024, 256, 64, 16, 4, 1] {
                let want = want.min(*n);
                if want == 0 {
                    continue;
                }
                match self.alloc_data_run(want) {
                    Ok(run) => {
                        self.insert_new_extent(ino, *logical, run, want as u32, EXTENT_UNWRITTEN, 0)?;
                        got = true;
                        break;
                    }
                    Err(WError::NoSpace) => continue,
                    Err(e) => return Err(e),
                }
            }
            if !got {
                return Err(WError::NoSpace);
            }
        }
        let new_size = core::cmp::max(self.inode(ino)?.size, end);
        let blocks = self.recompute_blocks(ino);
        let now = now_ns();
        let inode = self.inodes.get_mut(&ino).ok_or(WError::Corrupt)?;
        inline_clear(inode);
        inode.size = new_size;
        inode.blocks = blocks;
        stamp(inode, now);
        self.touch_inode(ino);
        self.quota_adjust_blocks(ino, old_blocks)?;
        Ok(())
    }

    /// Punch a hole: free every block the file maps inside `[offset, end)` and
    /// drop the extents, so reads see zeroes and the space returns to the free
    /// tree.  The file size never changes (Linux PUNCH_HOLE|KEEP_SIZE).
    pub fn punch_hole<D: BlockDevice>(
        &mut self,
        _dev: &mut D,
        ino: u64,
        offset: u64,
        len: u64,
    ) -> WResult<()> {
        if len == 0 {
            return Ok(());
        }
        let end = offset.checked_add(len).ok_or(WError::Invalid)?;
        let inode = self.inode(ino)?;
        if inode.is_dir() {
            return Err(WError::IsDirectory);
        }
        if !inode.is_file() && !inode.is_symlink() {
            return Err(WError::Unsupported);
        }
        let size = inode.size;
        let end = core::cmp::min(end, size);
        if offset >= end {
            return Ok(());
        }
        if inode.inline_len > 0 {
            // Inline content has no block mapping: zero the bytes in place.
            let mut buf = inode.inline_data[..inode.inline_len as usize].to_vec();
            let from = (offset as usize).min(buf.len());
            let to = (end as usize).min(buf.len());
            buf[from..to].fill(0);
            let now = now_ns();
            let inode = self.inodes.get_mut(&ino).ok_or(WError::Corrupt)?;
            set_inline(inode, &buf)?;
            stamp(inode, now);
            self.touch_inode(ino);
            return Ok(());
        }
        let old_blocks = inode.blocks;
        let start_block = offset / BLOCK_SIZE as u64;
        let end_block = (end + BLOCK_SIZE as u64 - 1) / BLOCK_SIZE as u64;
        // A partial edge block must keep its surviving bytes: rewrite the two
        // edges as fresh written blocks, then drop whole interior blocks.  An
        // edge that the file does not map at all is already a sparse hole, so
        // punching it must not allocate a zero block: skip it.
        let mut edges: Vec<(u64, Block, u32)> = Vec::new();
        let mut first_whole = start_block;
        let mut last_whole = end_block;
        if offset % BLOCK_SIZE as u64 != 0 {
            if self.extent_span_at(ino, start_block).is_some() {
                let old = self.read_block_contents_from(_dev, ino, start_block)?;
                let mut block = old;
                let from = (offset % BLOCK_SIZE as u64) as usize;
                // `end` is clamped to the file size.  When the punch ends in
                // this same block, `to` must be the byte inside the block,
                // not the block end (a punch wholly inside one block would
                // otherwise zero the tail past the requested range).
                let to = if end <= (start_block + 1) * BLOCK_SIZE as u64 {
                    (end - start_block * BLOCK_SIZE as u64) as usize
                } else {
                    BLOCK_SIZE
                };
                block[from..to].fill(0);
                let crc = crc32c_seeded(self.seed(), &block);
                edges.push((start_block, block, crc));
            }
            first_whole = start_block + 1;
        }
        if end % BLOCK_SIZE as u64 != 0 && end_block > first_whole {
            let last = end_block - 1;
            if self.extent_span_at(ino, last).is_some() {
                let old = self.read_block_contents_from(_dev, ino, last)?;
                let mut block = old;
                let to = (end % BLOCK_SIZE as u64) as usize;
                block[..to].fill(0);
                let crc = crc32c_seeded(self.seed(), &block);
                edges.push((last, block, crc));
            }
            last_whole = last;
        }
        // Preflight the edge allocations so a partial punch cannot clear an
        // extent and then fail to rewrite the surviving bytes.
        self.require_data_space(edges.len() as u64)?;
        // Replace the edge blocks (allocating fresh written blocks) before the
        // interior range is cleared, so a partial punch is still COW-safe.
        for (logical, block, crc) in &edges {
            self.clear_range(ino, *logical, *logical + 1)?;
            let phys = self.alloc_data_run(1)?;
            write_block(_dev, phys, block).map_err(|_| WError::Io)?;
            self.set_checksum(phys, *crc);
            self.insert_new_extent(ino, *logical, phys, 1, 0, *crc)?;
        }
        if first_whole < last_whole {
            self.clear_range(ino, first_whole, last_whole)?;
        }
        let blocks = self.recompute_blocks(ino);
        let now = now_ns();
        let inode = self.inodes.get_mut(&ino).ok_or(WError::Corrupt)?;
        inode.blocks = blocks;
        stamp(inode, now);
        self.touch_inode(ino);
        self.quota_adjust_blocks(ino, old_blocks)?;
        Ok(())
    }

    /// Read one logical block from the writer's staging maps (unwritten
    /// extents read as zeros).  Unlike `read_block_contents`, an absent mapping
    /// is a zero block rather than an error.
    fn read_block_contents_from<D: BlockDevice>(
        &mut self,
        dev: &mut D,
        ino: u64,
        logical: u64,
    ) -> WResult<Block> {
        let mut block: Block = [0u8; BLOCK_SIZE];
        if let Some((start, ext)) = self.extent_span_at(ino, logical) {
            if ext.flags & EXTENT_UNWRITTEN == 0 {
                let physical = ext.physical + (logical - start);
                read_block(dev, physical, &mut block).map_err(|_| WError::Io)?;
                let stored = self
                    .checksums
                    .get(&physical)
                    .copied()
                    .ok_or(WError::Corrupt)?;
                if crc32c_seeded(self.seed(), &block) != stored {
                    return Err(WError::Corrupt);
                }
            }
        }
        Ok(block)
    }

    /// Reserve the data blocks of a swap file as one contiguous-by-extent
    /// allocation transaction.
    ///
    /// The file's extents are marked [`EXTENT_UNWRITTEN`]: generic reads see
    /// zeroes and never verify a per-block checksum, so the swap subsystem can
    /// overwrite the physical blocks in place without a filesystem COW
    /// transaction per page.  `blocks` includes logical block 0 (the swap
    /// header); the caller writes that header through the block layer after
    /// this commit.
    ///
    /// Idempotent: an existing file whose extents already cover exactly
    /// `0..blocks` and are all unwritten is accepted unchanged, which is what
    /// lets a swap file survive `swapoff`/`swapon`.  A file with any written
    /// extent is refused rather than silently converted, because converting it
    /// would discard real data.
    pub fn swap_prepare<D: BlockDevice>(
        &mut self,
        dev: &mut D,
        ino: u64,
        blocks: u64,
    ) -> WResult<()> {
        let _ = dev;
        if blocks < 2 {
            return Err(WError::Invalid);
        }
        let size = blocks
            .checked_mul(BLOCK_SIZE as u64)
            .ok_or(WError::Invalid)?;
        let inode = self.inode(ino)?;
        if !inode.is_file() {
            return Err(WError::Invalid);
        }
        if inode.size != 0 && inode.size != size {
            return Err(WError::Invalid);
        }
        let existing = self.extents_for(ino);
        if !existing.is_empty() {
            if inode.size != size {
                return Err(WError::Invalid);
            }
            let mut logical = 0u64;
            for (start, ext) in existing.iter() {
                if *start != logical || ext.flags & EXTENT_UNWRITTEN == 0 {
                    return Err(WError::Invalid);
                }
                logical = logical
                    .checked_add(ext.length as u64)
                    .ok_or(WError::Invalid)?;
            }
            if logical != blocks {
                return Err(WError::Invalid);
            }
            return Ok(());
        }
        self.require_data_space(blocks)?;
        self.require_meta_space(128 + blocks / 64)?;
        if self.extents.len().saturating_add(blocks as usize) > super::MAX_EXTENTS {
            return Err(WError::NoSpace);
        }
        let mut logical = 0u64;
        while logical < blocks {
            let remaining = blocks - logical;
            let mut got = false;
            // Prefer one large run, then shrink the request so a fragmented
            // volume still produces long extents instead of one block each.
            for want in [remaining, 1024, 256, 64, 16, 4, 1] {
                let want = want.min(remaining);
                if want == 0 {
                    continue;
                }
                match self.alloc_data_run(want) {
                    Ok(physical) => {
                        self.insert_new_extent(
                            ino,
                            logical,
                            physical,
                            want as u32,
                            EXTENT_UNWRITTEN,
                            0,
                        )?;
                        logical += want;
                        got = true;
                        break;
                    }
                    Err(WError::NoSpace) => continue,
                    Err(e) => return Err(e),
                }
            }
            if !got {
                return Err(WError::NoSpace);
            }
        }
        let now = now_ns();
        let inode = self.inodes.get_mut(&ino).ok_or(WError::Corrupt)?;
        inline_clear(inode);
        inode.size = size;
        inode.blocks = blocks;
        stamp(inode, now);
        self.touch_inode(ino);
        Ok(())
    }

    /// Write `data` at `offset`, preserving bytes outside the written range.
    pub fn write<D: BlockDevice>(
        &mut self,
        dev: &mut D,
        ino: u64,
        offset: u64,
        data: &[u8],
    ) -> WResult<()> {
        if data.is_empty() {
            return Ok(());
        }
        let end = offset.checked_add(data.len() as u64).ok_or(WError::Invalid)?;
        let inode = self.inode(ino)?;
        if !inode.is_file() && !inode.is_symlink() {
            return Err(if inode.is_dir() {
                WError::IsDirectory
            } else {
                WError::Unsupported
            });
        }
        let old_size = inode.size;
        let new_size = core::cmp::max(old_size, end);
        let start_block = offset / BLOCK_SIZE as u64;
        let end_block = (end + BLOCK_SIZE as u64 - 1) / BLOCK_SIZE as u64;

        if self.inline_capable(ino, &inode) && new_size <= MAX_INLINE as u64 {
            let mut buf = inode.inline_data[..inode.inline_len as usize].to_vec();
            if buf.len() < new_size as usize {
                buf.resize(new_size as usize, 0);
            }
            let start = offset as usize;
            buf[start..end as usize].copy_from_slice(data);
            let now = now_ns();
            let inode = self.inodes.get_mut(&ino).ok_or(WError::Corrupt)?;
            set_inline(inode, &buf)?;
            stamp(inode, now);
            self.touch_inode(ino);
            return Ok(());
        }

        if inode.inline_len > 0 {
            self.require_data_space(end_block - start_block + 1)?;
            self.grow_inline_to_extent(dev, ino)?;
        }

        let need = end_block - start_block;
        self.require_data_space(need)?;
        self.require_meta_space(96 + need / 64)?;
        if self.checksums.len().saturating_add(need as usize) > super::MAX_CHECKSUM_BLOCKS {
            return Err(WError::NoSpace);
        }

        // Read every partially covered old block before clearing the range.
        // A write can touch at most two partial edge blocks; a short aligned
        // write in the middle of one block is also partial and must preserve
        // the bytes around it.
        let mut partials: Vec<(u64, Block)> = Vec::new();
        for logical in start_block..end_block {
            let block_off = logical * BLOCK_SIZE as u64;
            let seg_start = core::cmp::max(offset, block_off);
            let seg_end = core::cmp::min(end, block_off + BLOCK_SIZE as u64);
            if seg_start != block_off || seg_end != block_off + BLOCK_SIZE as u64 {
                if partials.len() >= 2 {
                    return Err(WError::Corrupt);
                }
                let old = self.read_block_contents(dev, ino, logical)?;
                partials.push((logical, old));
            }
        }

        self.clear_range(ino, start_block, end_block)?;

        let mut physical: Vec<u64> = Vec::with_capacity(need as usize);
        match self.alloc_data_run(need) {
            Ok(run) => {
                for i in 0..need {
                    physical.push(run + i);
                }
            }
            Err(WError::NoSpace) => {
                for _ in 0..need {
                    physical.push(self.alloc_data_run(1)?);
                }
            }
            Err(e) => return Err(e),
        }

        let seed = self.seed();
        let mut crc_first = 0u32;
        let contiguous = physical.windows(2).all(|w| w[1] == w[0] + 1);

        // Interior blocks are fully covered by `data`; write them as one
        // device-level run so ATA PIO issues large transfers instead of one
        // command per 4 KiB block.  Edge blocks (at most two) still need the
        // old bytes to preserve the unwritten parts.
        let (first_full, last_full) = if contiguous {
            let first = if offset % BLOCK_SIZE as u64 == 0 {
                start_block
            } else {
                start_block + 1
            };
            let last = if end % BLOCK_SIZE as u64 == 0 {
                end_block
            } else {
                end_block - 1
            };
            (first, last)
        } else {
            (start_block, start_block)
        };

        for logical in start_block..end_block {
            if logical >= first_full && logical < last_full {
                continue;
            }
            let i = (logical - start_block) as usize;
            let block_off = logical * BLOCK_SIZE as u64;
            let seg_start = core::cmp::max(offset, block_off);
            let seg_end = core::cmp::min(end, block_off + BLOCK_SIZE as u64);
            let mut block: Block = [0u8; BLOCK_SIZE];
            if let Some((_, old)) = partials.iter().find(|(l, _)| *l == logical) {
                block = *old;
            }
            let local_start = (seg_start - block_off) as usize;
            let local_end = (seg_end - block_off) as usize;
            let src_start = (seg_start - offset) as usize;
            let src_end = (seg_end - offset) as usize;
            block[local_start..local_end].copy_from_slice(&data[src_start..src_end]);
            write_block(dev, physical[i], &block).map_err(|_| WError::Io)?;
            let crc = crc32c_seeded(seed, &block);
            self.set_checksum(physical[i], crc);
            if i == 0 {
                crc_first = crc;
            }
        }

        if first_full < last_full {
            let base = (first_full - start_block) as usize;
            let data_off = (first_full * BLOCK_SIZE as u64 - offset) as usize;
            let nblocks = (last_full - first_full) as usize;
            let nbytes = nblocks * BLOCK_SIZE;
            for j in 0..nblocks {
                let start = data_off + j * BLOCK_SIZE;
                let crc = crc32c_seeded(seed, &data[start..start + BLOCK_SIZE]);
                self.set_checksum(physical[base + j], crc);
                if base + j == 0 {
                    crc_first = crc;
                }
            }
            dev.write_block_range(physical[base], &data[data_off..data_off + nbytes])
                .map_err(|_| WError::Io)?;
        }
        let phys_start = physical[0];
        if contiguous {
            self.insert_new_extent(ino, start_block, phys_start, need as u32, 0, crc_first)?;
        } else {
            for (i, logical) in (start_block..end_block).enumerate() {
                let crc = self.checksums.get(&physical[i]).copied().unwrap_or(0);
                self.insert_new_extent(ino, logical, physical[i], 1, 0, crc)?;
            }
        }
        let now = now_ns();
        {
            let inode = self.inodes.get_mut(&ino).ok_or(WError::Corrupt)?;
            inode.size = new_size;
            inline_clear(inode);
            stamp(inode, now);
        }
        let blocks = self.recompute_blocks(ino);
        if let Some(inode) = self.inodes.get_mut(&ino) {
            inode.blocks = blocks;
        }
        self.touch_inode(ino);
        Ok(())
    }

    fn read_file_range<D: BlockDevice>(
        &mut self,
        dev: &mut D,
        ino: u64,
        offset: u64,
        len: u64,
    ) -> WResult<Vec<u8>> {
        let inode = self.inode(ino)?;
        if offset >= inode.size || len == 0 {
            return Ok(Vec::new());
        }
        let end = core::cmp::min(offset.saturating_add(len), inode.size);
        let mut out = alloc::vec![0u8; (end - offset) as usize];
        if inode.inline_len > 0 {
            let ilen = inode.inline_len as usize;
            let from = (offset as usize).min(ilen);
            let n = core::cmp::min(out.len(), ilen - from);
            out[..n].copy_from_slice(&inode.inline_data[from..from + n]);
            return Ok(out);
        }
        let extents = self.extents_for(ino);
        let mut block: Block = [0u8; BLOCK_SIZE];
        for (start, ext) in extents {
            let ext_end = start + ext.length as u64;
            let from = core::cmp::max(start, offset / BLOCK_SIZE as u64);
            let to = core::cmp::min(ext_end, (end + BLOCK_SIZE as u64 - 1) / BLOCK_SIZE as u64);
            if from >= to {
                continue;
            }
            for logical in from..to {
                let block_off = logical * BLOCK_SIZE as u64;
                let copy_start = core::cmp::max(block_off, offset);
                let copy_end = core::cmp::min(block_off + BLOCK_SIZE as u64, end);
                if copy_start >= copy_end {
                    continue;
                }
                let phys = ext.physical + (logical - start);
                if ext.flags & EXTENT_UNWRITTEN == 0 {
                    read_block(dev, phys, &mut block).map_err(|_| WError::Io)?;
                    let stored = self.checksums.get(&phys).copied().ok_or(WError::Corrupt)?;
                    if crc32c_seeded(self.seed(), &block) != stored {
                        return Err(WError::Corrupt);
                    }
                } else {
                    block = [0u8; BLOCK_SIZE];
                }
                let src = (copy_start - block_off) as usize;
                let dst = (copy_start - offset) as usize;
                let n = (copy_end - copy_start) as usize;
                out[dst..dst + n].copy_from_slice(&block[src..src + n]);
            }
        }
        Ok(out)
    }

    pub fn truncate<D: BlockDevice>(
        &mut self,
        dev: &mut D,
        ino: u64,
        new_size: u64,
    ) -> WResult<()> {
        let inode = self.inode(ino)?;
        if inode.is_dir() {
            return Err(WError::IsDirectory);
        }
        if !inode.is_file() && !inode.is_symlink() {
            return Err(WError::Unsupported);
        }
        let old_size = inode.size;
        if new_size == old_size {
            return Ok(());
        }
        let now = now_ns();
        if new_size < old_size {
            if new_size <= MAX_INLINE as u64 {
                let content: Vec<u8> = if new_size == 0 {
                    Vec::new()
                } else if inode.inline_len > 0 {
                    let n = core::cmp::min(new_size as usize, inode.inline_len as usize);
                    inode.inline_data[..n].to_vec()
                } else {
                    self.read_file_range(dev, ino, 0, new_size)?
                };
                self.free_all_extents(ino)?;
                let inode = self.inodes.get_mut(&ino).ok_or(WError::Corrupt)?;
                inline_clear(inode);
                inode.blocks = 0;
                inode.size = new_size;
                set_inline(inode, &content)?;
                stamp(inode, now);
                self.touch_inode(ino);
                return Ok(());
            }
            let keep_blocks = file_blocks(new_size);
            self.clear_range(ino, keep_blocks, u64::MAX / 2)?;
            let blocks = self.recompute_blocks(ino);
            let inode = self.inodes.get_mut(&ino).ok_or(WError::Corrupt)?;
            inline_clear(inode);
            inode.size = new_size;
            inode.blocks = blocks;
            stamp(inode, now);
            self.touch_inode(ino);
            return Ok(());
        }

        // Growing.
        self.require_meta_space(64)?;
        if self.inline_capable(ino, &inode) {
            if new_size <= MAX_INLINE as u64 {
                let mut buf = inode.inline_data[..inode.inline_len as usize].to_vec();
                buf.resize(new_size as usize, 0);
                let inode = self.inodes.get_mut(&ino).ok_or(WError::Corrupt)?;
                set_inline(inode, &buf)?;
                stamp(inode, now);
                self.touch_inode(ino);
                return Ok(());
            }
            if inode.inline_len > 0 {
                self.require_data_space(1)?;
                self.grow_inline_to_extent(dev, ino)?;
            }
        }
        let inode = self.inodes.get_mut(&ino).ok_or(WError::Corrupt)?;
        inode.size = new_size;
        stamp(inode, now);
        self.touch_inode(ino);
        Ok(())
    }

    /// Replace a file's contents (truncate then write) as one transaction.
    pub fn replace<D: BlockDevice>(
        &mut self,
        dev: &mut D,
        ino: u64,
        data: &[u8],
    ) -> WResult<()> {
        let inode = self.inode(ino)?;
        if inode.is_dir() {
            return Err(WError::IsDirectory);
        }
        if !inode.is_file() && !inode.is_symlink() {
            return Err(WError::Unsupported);
        }
        let now = now_ns();
        if data.len() <= MAX_INLINE {
            self.free_all_extents(ino)?;
            let inode = self.inodes.get_mut(&ino).ok_or(WError::Corrupt)?;
            inline_clear(inode);
            inode.blocks = 0;
            set_inline(inode, data)?;
            stamp(inode, now);
            self.touch_inode(ino);
            return Ok(());
        }
        self.truncate(dev, ino, 0)?;
        self.write(dev, ino, 0, data)
    }
}
