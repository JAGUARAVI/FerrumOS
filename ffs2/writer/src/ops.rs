//! POSIX-shaped host operations on the in-memory state.
//!
//! Every mutating operation validates first, then updates item maps and marks
//! dirty keys. Data extents are copy-on-write: a write never overwrites a block
//! reachable from the generation being replaced. Old data blocks lose a
//! refcount immediately (in memory) but are only recorded as free by the
//! commit that makes the new roots durable.
//!
//! Inline files (size <= 80) are converted to one data block when they grow
//! past the inline limit. Truncating back to <= 80 restores inline storage.

use std::vec::Vec;

use ffs2_core::block::{read_block, write_block, Block, BlockDevice, BLOCK_SIZE};
use ffs2_core::crc::crc32c_seeded;
use ffs2_core::directory::{
    dir_hash, file_type_from_inode, DirEntry, DT_DIR, DT_REG, DT_LNK,
};
use ffs2_core::acl::{AclKind, PosixAcl};
use ffs2_core::extent::{Extent, EXTENT_SHARED, EXTENT_UNWRITTEN};
use ffs2_core::inode::{
    Inode, MAX_INLINE, S_IFDIR, S_IFMT, S_IFREG, S_IFLNK,
};
use ffs2_core::xattr as xa;

use crate::error::{WResult, WriteError};
use crate::hash::fill_pattern;
use crate::state::{DirKey, State};

const NAME_MAX: usize = 255;

pub fn validate_name(name: &str) -> WResult<()> {
    if name.is_empty() || name.len() > NAME_MAX {
        return Err(WriteError::Invalid("directory name length"));
    }
    if name == "." || name == ".." {
        return Err(WriteError::Invalid("dot entries are synthesized"));
    }
    if name.contains('/') || name.contains('\0') {
        return Err(WriteError::Invalid("directory name contains '/' or NUL"));
    }
    if name.as_bytes().contains(&0) {
        return Err(WriteError::Invalid("directory name contains NUL"));
    }
    // The format requires UTF-8; Rust's &str is already valid UTF-8.
    Ok(())
}

fn hash_name(state: &State, name: &str) -> u64 {
    dir_hash(state.seed(), &state.sb.uuid.0, name.as_bytes())
}

fn drop_xattrs(state: &mut State, ino: u64) {
    let keys: Vec<_> = state
        .xattrs
        .range(crate::state::XattrKey::new(ino, 0, &[])..)
        .take_while(|(k, _)| k.ino == ino)
        .map(|(k, _)| k.clone())
        .collect();
    for key in keys {
        state.xattrs.remove(&key);
        state.touch_xattr(key);
    }
}

pub fn resolve(state: &State, path: &str) -> WResult<u64> {
    let mut ino = 1u64;
    for comp in path.split('/') {
        match comp {
            "" | "." => continue,
            ".." => {
                let inode = state.inodes.get(&ino).ok_or(WriteError::NotFound)?;
                ino = inode.parent_ino;
            }
            name => {
                validate_name(name)?;
                let inode = state.inodes.get(&ino).ok_or(WriteError::NotFound)?;
                if !inode.is_dir() {
                    return Err(WriteError::NotDirectory);
                }
                let hash = hash_name(state, name);
                let ent = state
                    .lookup(ino, hash, name.as_bytes())
                    .ok_or(WriteError::NotFound)?;
                ino = ent.ino;
            }
        }
    }
    Ok(ino)
}

pub fn resolve_parent<'a>(state: &State, path: &'a str) -> WResult<(u64, &'a str)> {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "/" {
        return Err(WriteError::Invalid("operation on the root directory"));
    }
    let (parent_path, name) = match trimmed.rfind('/') {
        Some(i) => (&trimmed[..i], &trimmed[i + 1..]),
        None => ("", trimmed),
    };
    validate_name(name)?;
    let parent = resolve(state, parent_path)?;
    let inode = state.inodes.get(&parent).ok_or(WriteError::NotFound)?;
    if !inode.is_dir() {
        return Err(WriteError::NotDirectory);
    }
    Ok((parent, name))
}

fn new_inode(mode: u32, parent: u64, generation: u64) -> Inode {
    let mut inode = Inode::empty();
    inode.mode = mode;
    inode.nlink = 1;
    inode.generation = generation;
    inode.parent_ino = parent;
    inode
}

fn dir_inode(parent: u64, generation: u64) -> Inode {
    let mut inode = Inode::empty();
    inode.mode = S_IFDIR | 0o755;
    inode.nlink = 2;
    inode.generation = generation;
    inode.parent_ino = parent;
    inode
}

fn inline_clear(inode: &mut Inode) {
    inode.inline_len = 0;
    inode.inline_data = [0u8; MAX_INLINE];
}

fn set_inline(inode: &mut Inode, data: &[u8]) -> WResult<()> {
    if data.len() > MAX_INLINE {
        return Err(WriteError::Invalid("inline data exceeds 80 bytes"));
    }
    inode.inline_data = [0u8; MAX_INLINE];
    inode.inline_data[..data.len()].copy_from_slice(data);
    inode.inline_len = data.len() as u16;
    inode.size = data.len() as u64;
    inode.blocks = 0;
    Ok(())
}

fn extent_checksum(state: &State, physical: u64, length: u32) -> u32 {
    if length == 1 {
        state.checksums.get(&physical).copied().unwrap_or(0)
    } else {
        0
    }
}

fn insert_new_extent(
    state: &mut State,
    ino: u64,
    logical: u64,
    physical: u64,
    length: u32,
    flags: u16,
    single_crc: u32,
) {
    let mut start = logical;
    let mut phys = physical;
    let mut len = length;
    // Merge with the preceding extent when logical and physical are contiguous.
    if start > 0 {
        if let Some((&(_, pstart), &prev)) = state
            .extents
            .range((ino, 0)..(ino, start))
            .next_back()
        {
            if pstart + prev.length as u64 == start
                && prev.flags == flags
                && prev.physical + prev.length as u64 == phys
                && prev.length as u64 + len as u64 <= u32::MAX as u64
            {
                start = pstart;
                phys = prev.physical;
                len += prev.length;
                state.extents.remove(&(ino, pstart));
                state.touch_extent(ino, pstart);
            }
        }
    }
    // Merge with the following extent.
    if let Some(next) = state.extents.get(&(ino, start + len as u64)).copied() {
        if next.flags == flags
            && phys + len as u64 == next.physical
            && len as u64 + next.length as u64 <= u32::MAX as u64
        {
            state.extents.remove(&(ino, start + len as u64));
            state.touch_extent(ino, start + len as u64);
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
    state
        .extents
        .insert((ino, start), Extent::new(phys, len, flags, checksum));
    state.touch_extent(ino, start);
}

/// Remove every extent contribution overlapping `[start, end)` logical blocks,
/// free the overlapping physical blocks, and keep unaffected prefix/suffix
/// pieces. The caller then inserts replacement extents.
fn clear_range(state: &mut State, ino: u64, start: u64, end: u64) -> WResult<()> {
    if start >= end {
        return Ok(());
    }
    let overlapping: Vec<(u64, Extent)> = state
        .extents
        .range((ino, 0)..=(ino, u64::MAX))
        .filter(|(&(_, l), e)| l < end && l + e.length as u64 > start)
        .map(|(&(_, l), &e)| (l, e))
        .collect();
    for (old_start, old) in overlapping {
        let old_end = old_start + old.length as u64;
        let ov_start = core::cmp::max(old_start, start);
        let ov_end = core::cmp::min(old_end, end);
        let ov_len = ov_end - ov_start;
        let first_phys = old.physical + (ov_start - old_start);
        for p in first_phys..first_phys + ov_len {
            state.free_data_block(p)?;
        }
        state.extents.remove(&(ino, old_start));
        state.touch_extent(ino, old_start);
        if old_start < ov_start {
            let len = (ov_start - old_start) as u32;
            let ext = Extent::new(
                old.physical,
                len,
                old.flags,
                extent_checksum(state, old.physical, len),
            );
            state.extents.insert((ino, old_start), ext);
            state.touch_extent(ino, old_start);
        }
        if ov_end < old_end {
            let len = (old_end - ov_end) as u32;
            let phys = old.physical + (ov_end - old_start);
            let ext = Extent::new(
                phys,
                len,
                old.flags,
                extent_checksum(state, phys, len),
            );
            state.extents.insert((ino, ov_end), ext);
            state.touch_extent(ino, ov_end);
        }
    }
    Ok(())
}

fn free_all_extents(state: &mut State, ino: u64) -> WResult<()> {
    let list = state.extents_for(ino);
    for (logical, ext) in list {
        state.extents.remove(&(ino, logical));
        state.touch_extent(ino, logical);
        for p in ext.physical..ext.physical + ext.length as u64 {
            state.free_data_block(p)?;
        }
    }
    Ok(())
}

fn recompute_blocks(state: &State, ino: u64) -> u64 {
    state.extents_for(ino).iter().map(|(_, e)| e.length as u64).sum()
}

/// True for an inode that can represent its bytes in the 80-byte inline area:
/// already-inline files and empty files with no extents.
fn inline_capable(state: &State, ino: u64, inode: &Inode) -> bool {
    inode.inline_len > 0
        || (inode.size == 0 && inode.blocks == 0 && state.extents_for(ino).is_empty())
}

/// Pick another directory that still has a link to a (multi-link) inode.
fn other_parent(state: &State, ino: u64, exclude: u64) -> Option<u64> {
    state
        .dirs
        .iter()
        .find(|(k, e)| e.ino == ino && k.dir != exclude)
        .map(|(k, _)| k.dir)
}

fn read_block_contents<D: BlockDevice>(
    state: &State,
    dev: &mut D,
    ino: u64,
    logical: u64,
) -> WResult<Block> {
    let mut block: Block = [0u8; BLOCK_SIZE];
    if let Some((start, ext)) = state.extent_span_at(ino, logical) {
        if ext.flags & EXTENT_UNWRITTEN == 0 {
            read_block(dev, ext.physical + (logical - start), &mut block)?;
        }
    }
    Ok(block)
}

fn grow_inline_to_extent<D: BlockDevice>(
    state: &mut State,
    dev: &mut D,
    ino: u64,
) -> WResult<()> {
    let inode = *state.inodes.get(&ino).ok_or(WriteError::NotFound)?;
    if inode.inline_len == 0 {
        return Ok(());
    }
    let block_no = state.alloc_data_run(1)?;
    let mut block: Block = [0u8; BLOCK_SIZE];
    block[..inode.inline_len as usize]
        .copy_from_slice(&inode.inline_data[..inode.inline_len as usize]);
    write_block(dev, block_no, &block)?;
    let crc = crc32c_seeded(state.seed(), &block);
    state.checksums.insert(block_no, crc);
    insert_new_extent(state, ino, 0, block_no, 1, 0, crc);
    {
        let inode = state.inodes.get_mut(&ino).unwrap();
        inline_clear(inode);
    }
    let blocks = recompute_blocks(state, ino);
    let inode = state.inodes.get_mut(&ino).unwrap();
    inode.blocks = blocks;
    state.touch_inode(ino);
    Ok(())
}

pub fn create(state: &mut State, path: &str, mode: u32) -> WResult<u64> {
    state.require_meta_space(64)?;
    let (parent, name) = resolve_parent(state, path)?;
    let hash = hash_name(state, name);
    if state.lookup(parent, hash, name.as_bytes()).is_some() {
        return Err(WriteError::Exists);
    }
    let ino = state.alloc_ino();
    let generation = state.commit_generation();
    let mut inode = new_inode(S_IFREG | (mode & 0o7777), parent, generation);
    inode.size = 0;
    state.inodes.insert(ino, inode);
    state.touch_inode(ino);
    state.dirs.insert(
        DirKey::new(parent, hash, name.as_bytes()),
        DirEntry::new(ino, DT_REG),
    );
    state.touch_dir(DirKey::new(parent, hash, name.as_bytes()));
    Ok(ino)
}

pub fn mkdir(state: &mut State, path: &str) -> WResult<u64> {
    state.require_meta_space(64)?;
    let (parent, name) = resolve_parent(state, path)?;
    let hash = hash_name(state, name);
    if state.lookup(parent, hash, name.as_bytes()).is_some() {
        return Err(WriteError::Exists);
    }
    let ino = state.alloc_ino();
    let generation = state.commit_generation();
    state.inodes.insert(ino, dir_inode(parent, generation));
    state.touch_inode(ino);
    state.dirs.insert(
        DirKey::new(parent, hash, name.as_bytes()),
        DirEntry::new(ino, DT_DIR),
    );
    state.touch_dir(DirKey::new(parent, hash, name.as_bytes()));
    let parent_inode = state.inodes.get_mut(&parent).unwrap();
    parent_inode.nlink += 1;
    state.touch_inode(parent);
    Ok(ino)
}

pub fn link(state: &mut State, src: &str, dst: &str) -> WResult<()> {
    state.require_meta_space(32)?;
    let src_ino = resolve(state, src)?;
    let inode = *state.inodes.get(&src_ino).ok_or(WriteError::NotFound)?;
    if inode.is_dir() {
        return Err(WriteError::IsDirectory);
    }
    let (parent, name) = resolve_parent(state, dst)?;
    let hash = hash_name(state, name);
    if state.lookup(parent, hash, name.as_bytes()).is_some() {
        return Err(WriteError::Exists);
    }
    let kind = file_type_from_inode(&inode).ok_or(WriteError::Invalid("file type"))?;
    state.dirs.insert(
        DirKey::new(parent, hash, name.as_bytes()),
        DirEntry::new(src_ino, kind),
    );
    state.touch_dir(DirKey::new(parent, hash, name.as_bytes()));
    let inode = state.inodes.get_mut(&src_ino).unwrap();
    inode.nlink += 1;
    state.touch_inode(src_ino);
    Ok(())
}

pub fn reflink(state: &mut State, src: &str, dst: &str) -> WResult<u64> {
    state.require_meta_space(128)?;
    let src_ino = resolve(state, src)?;
    let src_inode = *state.inodes.get(&src_ino).ok_or(WriteError::NotFound)?;
    if !src_inode.is_file() {
        return Err(WriteError::Invalid("reflink source must be a regular file"));
    }
    let (parent, name) = resolve_parent(state, dst)?;
    let hash = hash_name(state, name);
    if state.lookup(parent, hash, name.as_bytes()).is_some() {
        return Err(WriteError::Exists);
    }
    let ino = state.alloc_ino();
    let generation = state.commit_generation();
    let mut inode = src_inode;
    inode.nlink = 1;
    inode.parent_ino = parent;
    inode.generation = generation;
    state.inodes.insert(ino, inode);
    state.touch_inode(ino);
    for (logical, ext) in state.extents_for(src_ino) {
        let shared = Extent::new(ext.physical, ext.length, ext.flags | EXTENT_SHARED, ext.checksum);
        for p in ext.physical..ext.physical + ext.length as u64 {
            state.refs_inc(p)?;
        }
        state.extents.insert((ino, logical), shared);
        state.touch_extent(ino, logical);
    }
    state.dirs.insert(
        DirKey::new(parent, hash, name.as_bytes()),
        DirEntry::new(ino, DT_REG),
    );
    state.touch_dir(DirKey::new(parent, hash, name.as_bytes()));
    Ok(ino)
}

fn ensure_not_ancestor(state: &State, dir: u64, target_parent: u64) -> WResult<()> {
    let mut cur = target_parent;
    let mut guard = 0;
    while cur != 1 && guard < 1024 {
        if cur == dir {
            return Err(WriteError::Invalid("cannot move a directory into itself"));
        }
        let inode = state.inodes.get(&cur).ok_or(WriteError::NotFound)?;
        cur = inode.parent_ino;
        guard += 1;
    }
    Ok(())
}

pub fn rename(
    state: &mut State,
    src: &str,
    dst: &str,
    replace: bool,
) -> WResult<()> {
    state.require_meta_space(96)?;
    let src_ino = resolve(state, src)?;
    if src_ino == 1 {
        return Err(WriteError::Invalid("cannot rename the root directory"));
    }
    let (src_parent, src_name) = resolve_parent(state, src)?;
    let src_hash = hash_name(state, src_name);
    let src_key = DirKey::new(src_parent, src_hash, src_name.as_bytes());
    let _src_ent = state
        .dirs
        .get(&src_key)
        .copied()
        .ok_or(WriteError::NotFound)?;
    let (dst_parent, dst_name) = resolve_parent(state, dst)?;
    let dst_hash = hash_name(state, dst_name);
    let dst_key = DirKey::new(dst_parent, dst_hash, dst_name.as_bytes());
    let dst_ent = state.lookup(dst_parent, dst_hash, dst_name.as_bytes());
    if let Some(ent) = dst_ent {
        if ent.ino == src_ino {
            return Ok(());
        }
        if ent.ino == 1 {
            return Err(WriteError::Invalid("cannot replace the root directory"));
        }
        if !replace {
            return Err(WriteError::Exists);
        }
    }
    let src_inode = *state.inodes.get(&src_ino).ok_or(WriteError::NotFound)?;
    if src_inode.is_dir() {
        ensure_not_ancestor(state, src_ino, dst_parent)?;
        if let Some(ent) = dst_ent {
            let dst_inode = *state.inodes.get(&ent.ino).ok_or(WriteError::NotFound)?;
            if !dst_inode.is_dir() {
                return Err(WriteError::NotDirectory);
            }
            if state.has_dir_children(ent.ino) {
                return Err(WriteError::NotEmpty);
            }
        }
    } else if let Some(ent) = dst_ent {
        let dst_inode = *state.inodes.get(&ent.ino).ok_or(WriteError::NotFound)?;
        if dst_inode.is_dir() {
            return Err(WriteError::IsDirectory);
        }
    }

    // Replace destination (or reject an empty-directory type mismatch above).
    if let Some(ent) = dst_ent {
        state.dirs.remove(&dst_key);
        state.touch_dir(dst_key.clone());
        let dst_inode = *state.inodes.get(&ent.ino).ok_or(WriteError::NotFound)?;
        if dst_inode.is_dir() {
            let parent = state.inodes.get_mut(&dst_parent).unwrap();
            parent.nlink -= 1;
            state.touch_inode(dst_parent);
            drop_xattrs(state, ent.ino);
            state.inodes.remove(&ent.ino);
            state.touch_inode(ent.ino);
            state.release_ino(ent.ino);
        } else {
            let nlink = {
                let inode = state.inodes.get_mut(&ent.ino).unwrap();
                inode.nlink -= 1;
                inode.nlink
            };
            state.touch_inode(ent.ino);
            if nlink == 0 {
                free_all_extents(state, ent.ino)?;
                drop_xattrs(state, ent.ino);
                state.inodes.remove(&ent.ino);
                state.release_ino(ent.ino);
            }
        }
    }

    state.dirs.remove(&src_key);
    state.touch_dir(src_key);
    let kind = file_type_from_inode(&src_inode).ok_or(WriteError::Invalid("file type"))?;
    state.dirs.insert(
        dst_key.clone(),
        DirEntry::new(src_ino, kind),
    );
    state.touch_dir(dst_key);

    if src_inode.is_dir() && src_parent != dst_parent {
        let old_parent = state.inodes.get_mut(&src_parent).unwrap();
        old_parent.nlink -= 1;
        state.touch_inode(src_parent);
        let new_parent = state.inodes.get_mut(&dst_parent).unwrap();
        new_parent.nlink += 1;
        state.touch_inode(dst_parent);
        let inode = state.inodes.get_mut(&src_ino).unwrap();
        inode.parent_ino = dst_parent;
        state.touch_inode(src_ino);
    } else if !src_inode.is_dir() && src_parent != dst_parent {
        // A moved regular file/symlink must keep parent_ino pointing at one of
        // its containing directories (fsck checks this for hardlinks).
        let inode = state.inodes.get_mut(&src_ino).unwrap();
        if inode.parent_ino == src_parent {
            inode.parent_ino = dst_parent;
            state.touch_inode(src_ino);
        }
    }
    Ok(())
}

pub fn unlink(state: &mut State, path: &str) -> WResult<()> {
    let ino = resolve(state, path)?;
    if ino == 1 {
        return Err(WriteError::Invalid("cannot unlink the root directory"));
    }
    let inode = *state.inodes.get(&ino).ok_or(WriteError::NotFound)?;
    if inode.is_dir() {
        return Err(WriteError::IsDirectory);
    }
    let (parent, name) = resolve_parent(state, path)?;
    let hash = hash_name(state, name);
    let key = DirKey::new(parent, hash, name.as_bytes());
    if state.dirs.remove(&key).is_none() {
        return Err(WriteError::NotFound);
    }
    state.touch_dir(key);
    let (nlink, was_parent) = {
        let inode = state.inodes.get_mut(&ino).unwrap();
        inode.nlink -= 1;
        (inode.nlink, inode.parent_ino == parent)
    };
    state.touch_inode(ino);
    if nlink == 0 {
        free_all_extents(state, ino)?;
        drop_xattrs(state, ino);
        state.inodes.remove(&ino);
        state.release_ino(ino);
    } else if was_parent {
        if let Some(next) = other_parent(state, ino, parent) {
            let inode = state.inodes.get_mut(&ino).unwrap();
            inode.parent_ino = next;
            state.touch_inode(ino);
        }
    }
    Ok(())
}

pub fn rmdir(state: &mut State, path: &str) -> WResult<()> {
    let ino = resolve(state, path)?;
    if ino == 1 {
        return Err(WriteError::Invalid("cannot remove the root directory"));
    }
    let inode = *state.inodes.get(&ino).ok_or(WriteError::NotFound)?;
    if !inode.is_dir() {
        return Err(WriteError::NotDirectory);
    }
    if state.has_dir_children(ino) {
        return Err(WriteError::NotEmpty);
    }
    let (parent, name) = resolve_parent(state, path)?;
    let hash = hash_name(state, name);
    let key = DirKey::new(parent, hash, name.as_bytes());
    if state.dirs.remove(&key).is_none() {
        return Err(WriteError::NotFound);
    }
    state.touch_dir(key);
    drop_xattrs(state, ino);
    state.inodes.remove(&ino);
    state.touch_inode(ino);
    state.release_ino(ino);
    let parent_inode = state.inodes.get_mut(&parent).unwrap();
    parent_inode.nlink -= 1;
    state.touch_inode(parent);
    Ok(())
}

pub fn write<D: BlockDevice>(
    state: &mut State,
    dev: &mut D,
    path: &str,
    offset: u64,
    data: &[u8],
) -> WResult<()> {
    if data.is_empty() {
        return Ok(());
    }
    let end = offset
        .checked_add(data.len() as u64)
        .ok_or(WriteError::Invalid("write offset overflows"))?;
    let ino = resolve(state, path)?;
    let inode = *state.inodes.get(&ino).ok_or(WriteError::NotFound)?;
    if !inode.is_file() {
        return Err(WriteError::IsDirectory);
    }
    let old_size = inode.size;
    let new_size = core::cmp::max(old_size, end);
    let start_block = offset / BLOCK_SIZE as u64;
    let end_block = (end + BLOCK_SIZE as u64 - 1) / BLOCK_SIZE as u64;

    if inline_capable(state, ino, &inode) && new_size <= MAX_INLINE as u64 {
        let mut buf = inode.inline_data[..inode.inline_len as usize].to_vec();
        if buf.len() < new_size as usize {
            buf.resize(new_size as usize, 0);
        }
        let start = offset as usize;
        buf[start..end as usize].copy_from_slice(data);
        let inode = state.inodes.get_mut(&ino).unwrap();
        set_inline(inode, &buf)?;
        state.touch_inode(ino);
        return Ok(());
    }

    if inode.inline_len > 0 {
        // The conversion allocates block 0; the write range needs its own
        // blocks (which may be far above the inline prefix or reuse block 0).
        state.require_data_space(end_block - start_block + 1)?;
        grow_inline_to_extent(state, dev, ino)?;
    }

    let need = end_block - start_block;
    state.require_data_space(need)?;
    state.require_meta_space(96 + need / 64)?;

    // Read every partially covered old block before clearing the range.  A
    // short aligned write entirely inside one block is partial too, so the
    // old bytes around it must be preserved (not just mid-block edges).
    let mut partials: Vec<(u64, Block)> = Vec::new();
    for logical in start_block..end_block {
        let block_off = logical * BLOCK_SIZE as u64;
        let seg_start = core::cmp::max(offset, block_off);
        let seg_end = core::cmp::min(end, block_off + BLOCK_SIZE as u64);
        if seg_start != block_off || seg_end != block_off + BLOCK_SIZE as u64 {
            if partials.len() >= 2 {
                return Err(WriteError::Corrupt("more than two partial blocks".into()));
            }
            partials.push((logical, read_block_contents(state, dev, ino, logical)?));
        }
    }

    clear_range(state, ino, start_block, end_block)?;

    // Allocate the new physical range, preferring one contiguous run.
    let mut physical = Vec::with_capacity(need as usize);
    match state.alloc_data_run(need) {
        Ok(run) => physical.extend(run..run + need),
        Err(WriteError::NoSpace) => {
            for _ in 0..need {
                physical.push(state.alloc_data_run(1)?);
            }
        }
        Err(e) => return Err(e),
    }
    debug_assert_eq!(physical.len() as u64, need);

    let seed = state.seed();
    let mut crc_first = 0u32;
    for (i, logical) in (start_block..end_block).enumerate() {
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
        write_block(dev, physical[i], &block)?;
        let crc = crc32c_seeded(seed, &block);
        state.checksums.insert(physical[i], crc);
        if i == 0 {
            crc_first = crc;
        }
    }
    // One extent for the whole written range (merged with neighbours).
    let phys_start = physical[0];
    let contiguous = physical
        .windows(2)
        .all(|w| w[1] == w[0] + 1);
    if contiguous {
        insert_new_extent(state, ino, start_block, phys_start, need as u32, 0, crc_first);
    } else {
        for (i, logical) in (start_block..end_block).enumerate() {
            let crc = state.checksums.get(&physical[i]).copied().unwrap_or(0);
            insert_new_extent(state, ino, logical, physical[i], 1, 0, crc);
        }
    }
    {
        let inode = state.inodes.get_mut(&ino).unwrap();
        inode.size = new_size;
        inline_clear(inode);
    }
    let blocks = recompute_blocks(state, ino);
    let inode = state.inodes.get_mut(&ino).unwrap();
    inode.blocks = blocks;
    state.touch_inode(ino);
    Ok(())
}

/// Deterministic pattern write without materializing the whole buffer.
pub fn write_pattern<D: BlockDevice>(
    state: &mut State,
    dev: &mut D,
    path: &str,
    offset: u64,
    len: u64,
    seed_byte: u8,
) -> WResult<()> {
    if len == 0 {
        return Ok(());
    }
    // Preflight the whole command so a large pattern write fails with ENOSPC
    // before any chunk is accepted, not part-way through.
    let end = offset
        .checked_add(len)
        .ok_or(WriteError::Invalid("write offset overflows"))?;
    let ino = resolve(state, path)?;
    let inode = *state.inodes.get(&ino).ok_or(WriteError::NotFound)?;
    if !inode.is_file() {
        return Err(WriteError::IsDirectory);
    }
    let start_block = offset / BLOCK_SIZE as u64;
    let end_block = (end + BLOCK_SIZE as u64 - 1) / BLOCK_SIZE as u64;
    let mut need = end_block - start_block;
    if inode.inline_len > 0 {
        if end <= MAX_INLINE as u64 {
            need = 0;
        } else {
            need += 1; // keep the inline block while converting
        }
    } else if inline_capable(state, ino, &inode) && end <= MAX_INLINE as u64 {
        need = 0;
    }
    state.require_data_space(need)?;
    state.require_meta_space(96 + need / 64)?;

    const CHUNK: usize = 1 << 20;
    let mut done = 0u64;
    let mut buf = vec![0u8; CHUNK];
    while done < len {
        let n = core::cmp::min(CHUNK as u64, len - done) as usize;
        fill_pattern(&mut buf[..n], offset + done, seed_byte);
        write(state, dev, path, offset + done, &buf[..n])?;
        done += n as u64;
    }
    Ok(())
}

pub fn truncate<D: BlockDevice>(
    state: &mut State,
    dev: &mut D,
    path: &str,
    new_size: u64,
) -> WResult<()> {
    let ino = resolve(state, path)?;
    let inode = *state.inodes.get(&ino).ok_or(WriteError::NotFound)?;
    if inode.is_dir() {
        return Err(WriteError::IsDirectory);
    }
    let old_size = inode.size;
    if new_size == old_size {
        return Ok(());
    }
    if new_size < old_size {
        if new_size <= MAX_INLINE as u64 {
            let content: Vec<u8> = if new_size == 0 {
                Vec::new()
            } else if inode.inline_len > 0 {
                inode.inline_data[..core::cmp::min(new_size as usize, inode.inline_len as usize)]
                    .to_vec()
            } else {
                read_file_range(state, dev, ino, 0, new_size)?
            };
            free_all_extents(state, ino)?;
            let inode = state.inodes.get_mut(&ino).unwrap();
            inline_clear(inode);
            inode.blocks = 0;
            inode.size = new_size;
            set_inline(inode, &content)?;
            state.touch_inode(ino);
            return Ok(());
        }
        // Keep the extents that cover the retained prefix and free every block
        // at or beyond ceil(new_size / 4096). `clear_range` splits an extent
        // that crosses the new block boundary, so the retained data is intact
        // and the extent tree never covers beyond the new file size.
        let keep_blocks = (new_size + BLOCK_SIZE as u64 - 1) / BLOCK_SIZE as u64;
        clear_range(state, ino, keep_blocks, u64::MAX / 2)?;
        let inode = state.inodes.get_mut(&ino).unwrap();
        inline_clear(inode);
        inode.size = new_size;
        let blocks = recompute_blocks(state, ino);
        let inode = state.inodes.get_mut(&ino).unwrap();
        inode.blocks = blocks;
        state.touch_inode(ino);
        return Ok(());
    }

    // Growing.
    state.require_meta_space(64)?;
    if inline_capable(state, ino, &inode) {
        if new_size <= MAX_INLINE as u64 {
            let mut buf = inode.inline_data[..inode.inline_len as usize].to_vec();
            buf.resize(new_size as usize, 0);
            let inode = state.inodes.get_mut(&ino).unwrap();
            set_inline(inode, &buf)?;
            state.touch_inode(ino);
            return Ok(());
        }
        if inode.inline_len > 0 {
            state.require_data_space(1)?;
            grow_inline_to_extent(state, dev, ino)?;
        }
    }
    let inode = state.inodes.get_mut(&ino).unwrap();
    inode.size = new_size;
    state.touch_inode(ino);
    Ok(())
}

fn read_file_range<D: BlockDevice>(
    state: &State,
    dev: &mut D,
    ino: u64,
    offset: u64,
    len: u64,
) -> WResult<Vec<u8>> {
    let inode = state.inodes.get(&ino).ok_or(WriteError::NotFound)?;
    if offset >= inode.size || len == 0 {
        return Ok(Vec::new());
    }
    let end = core::cmp::min(offset.saturating_add(len), inode.size);
    let mut out = vec![0u8; (end - offset) as usize];
    if inode.inline_len > 0 {
        let ilen = inode.inline_len as usize;
        let from = (offset as usize).min(ilen);
        let n = core::cmp::min(out.len(), ilen - from);
        out[..n].copy_from_slice(&inode.inline_data[from..from + n]);
        return Ok(out);
    }
    let extents = state.extents_for(ino);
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
                read_block(dev, phys, &mut block)?;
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

pub fn fallocate<D: BlockDevice>(
    state: &mut State,
    dev: &mut D,
    path: &str,
    offset: u64,
    len: u64,
) -> WResult<()> {
    if len == 0 {
        return Ok(());
    }
    let end = offset
        .checked_add(len)
        .ok_or(WriteError::Invalid("fallocate range overflows"))?;
    let ino = resolve(state, path)?;
    let inode = *state.inodes.get(&ino).ok_or(WriteError::NotFound)?;
    if !inode.is_file() {
        return Err(WriteError::IsDirectory);
    }
    // An inline inode must not gain extents while keeping inline data.
    if inode.inline_len > 0 {
        state.require_data_space(1)?;
        grow_inline_to_extent(state, dev, ino)?;
    }
    let start_block = offset / BLOCK_SIZE as u64;
    let end_block = (end + BLOCK_SIZE as u64 - 1) / BLOCK_SIZE as u64;
    let mut holes = Vec::new();
    let mut logical = start_block;
    while logical < end_block {
        if state.extent_at(ino, logical).is_some() {
            logical += 1;
            continue;
        }
        let run_start = logical;
        while logical < end_block && state.extent_at(ino, logical).is_none() {
            logical += 1;
        }
        holes.push((run_start, logical - run_start));
    }
    let need: u64 = holes.iter().map(|(_, n)| *n).sum();
    state.require_data_space(need)?;
    state.require_meta_space(96 + need / 64)?;
    for (logical, n) in holes {
        let run = state.alloc_data_run(n)?;
        insert_new_extent(state, ino, logical, run, n as u32, EXTENT_UNWRITTEN, 0);
    }
    let new_size = {
        let inode = state.inodes.get(&ino).unwrap();
        core::cmp::max(inode.size, end)
    };
    let blocks = recompute_blocks(state, ino);
    let inode = state.inodes.get_mut(&ino).unwrap();
    inode.size = new_size;
    inode.blocks = blocks;
    state.touch_inode(ino);
    Ok(())
}

/// Punch a hole: release every data block the file maps inside
/// `[offset, offset+len)` and leave a sparse gap.  The file size never
/// changes.  Inline content is zeroed in place (it has no block mapping).
///
/// Edge blocks keep their surviving bytes: the two partially covered blocks
/// are rewritten as fresh written blocks before the whole interior range is
/// dropped, so a punch that starts or ends mid-block cannot corrupt data
/// around the hole.
pub fn punch_hole<D: BlockDevice>(
    state: &mut State,
    dev: &mut D,
    path: &str,
    offset: u64,
    len: u64,
) -> WResult<()> {
    if len == 0 {
        return Ok(());
    }
    let end = offset
        .checked_add(len)
        .ok_or(WriteError::Invalid("punch range overflows"))?;
    let ino = resolve(state, path)?;
    let inode = *state.inodes.get(&ino).ok_or(WriteError::NotFound)?;
    if !inode.is_file() {
        return Err(WriteError::IsDirectory);
    }
    let size = inode.size;
    let end = end.min(size);
    if offset >= end {
        return Ok(());
    }
    if inode.inline_len > 0 {
        let mut buf = inode.inline_data[..inode.inline_len as usize].to_vec();
        let from = (offset as usize).min(buf.len());
        let to = (end as usize).min(buf.len());
        buf[from..to].fill(0);
        set_inline(state.inodes.get_mut(&ino).ok_or(WriteError::NotFound)?, &buf)?;
        state.touch_inode(ino);
        return Ok(());
    }
    let seed = state.seed();
    let start_block = offset / BLOCK_SIZE as u64;
    let end_block = (end + BLOCK_SIZE as u64 - 1) / BLOCK_SIZE as u64;
    let mut first_whole = start_block;
    let mut last_whole = end_block;
    let mut edges: Vec<(u64, ffs2_core::Block, u32)> = Vec::new();
    // An edge the file does not map is already a sparse hole; punching it must
    // not allocate a zero block.
    if offset % BLOCK_SIZE as u64 != 0 {
        if state.extent_span_at(ino, start_block).is_some() {
            let mut block = read_block_contents(state, dev, ino, start_block)?;
            let from = (offset % BLOCK_SIZE as u64) as usize;
            // A punch wholly inside this block must stop at `end`, not at the
            // block boundary.
            let to = if end <= (start_block + 1) * BLOCK_SIZE as u64 {
                (end - start_block * BLOCK_SIZE as u64) as usize
            } else {
                BLOCK_SIZE
            };
            block[from..to].fill(0);
            let crc = ffs2_core::crc::crc32c_seeded(seed, &block);
            edges.push((start_block, block, crc));
        }
        first_whole = start_block + 1;
    }
    if end % BLOCK_SIZE as u64 != 0 && end_block > first_whole {
        let last = end_block - 1;
        if state.extent_span_at(ino, last).is_some() {
            let mut block = read_block_contents(state, dev, ino, last)?;
            let to = (end % BLOCK_SIZE as u64) as usize;
            block[..to].fill(0);
            let crc = ffs2_core::crc::crc32c_seeded(seed, &block);
            edges.push((last, block, crc));
        }
        last_whole = last;
    }
    state.require_data_space(edges.len() as u64)?;
    for (logical, block, crc) in &edges {
        clear_range(state, ino, *logical, *logical + 1)?;
        let phys = state.alloc_data_run(1)?;
        ffs2_core::block::write_block(dev, phys, block)?;
        state.checksums.insert(phys, *crc);
        insert_new_extent(state, ino, *logical, phys, 1, 0, *crc);
    }
    if first_whole < last_whole {
        clear_range(state, ino, first_whole, last_whole)?;
    }
    let blocks = recompute_blocks(state, ino);
    let inode = state.inodes.get_mut(&ino).ok_or(WriteError::NotFound)?;
    inode.blocks = blocks;
    state.touch_inode(ino);
    Ok(())
}

/// Create a symlink with an inline target (targets <= 80 bytes).
pub fn symlink(state: &mut State, target: &str, path: &str) -> WResult<u64> {
    if target.as_bytes().len() > MAX_INLINE {
        return Err(WriteError::Unsupported("symlink targets longer than 80 bytes"));
    }
    state.require_meta_space(64)?;
    let (parent, name) = resolve_parent(state, path)?;
    let hash = hash_name(state, name);
    if state.lookup(parent, hash, name.as_bytes()).is_some() {
        return Err(WriteError::Exists);
    }
    let ino = state.alloc_ino();
    let generation = state.commit_generation();
    let mut inode = new_inode(S_IFLNK | 0o777, parent, generation);
    set_inline(&mut inode, target.as_bytes())?;
    state.inodes.insert(ino, inode);
    state.touch_inode(ino);
    state.dirs.insert(
        DirKey::new(parent, hash, name.as_bytes()),
        DirEntry::new(ino, DT_LNK),
    );
    state.touch_dir(DirKey::new(parent, hash, name.as_bytes()));
    Ok(ino)
}

const MAX_XATTRS: usize = 65_536;
pub const XATTR_CREATE: u32 = 1;
pub const XATTR_REPLACE: u32 = 2;

fn xattr_record(state: &State, value: &[u8]) -> WResult<Vec<u8>> {
    xa::validate_value(value).map_err(|_| WriteError::Invalid("xattr value"))?;
    let mut record = [0u8; xa::XATTR_RECORD_MAX];
    let n = xa::encode_record(state.seed(), value, &mut record)
        .map_err(|_| WriteError::Invalid("xattr value"))?;
    Ok(record[..n].to_vec())
}

fn apply_acl_mode(state: &mut State, ino: u64, value: &[u8]) -> WResult<()> {
    let acl = PosixAcl::decode(value)?;
    let inode = state.inodes.get_mut(&ino).ok_or(WriteError::NotFound)?;
    inode.mode = (inode.mode & S_IFMT)
        | (acl.mode_perm_bits() as u32)
        | (inode.mode & 0o7000);
    state.touch_inode(ino);
    Ok(())
}

/// Set (or replace) one xattr by its Linux `namespace.name` spelling.
pub fn setxattr(
    state: &mut State,
    path: &str,
    full_name: &str,
    value: &[u8],
    flags: u32,
) -> WResult<()> {
    if flags & !(XATTR_CREATE | XATTR_REPLACE) != 0 {
        return Err(WriteError::Invalid("unknown xattr flags"));
    }
    let (namespace, name) = xa::split_full_name(full_name.as_bytes())?;
    let kind = xa::acl_kind(namespace, name);
    let ino = resolve(state, path)?;
    let inode = *state.inodes.get(&ino).ok_or(WriteError::NotFound)?;
    if kind == Some(AclKind::Default) && !inode.is_dir() {
        return Err(WriteError::Invalid("default ACL requires a directory"));
    }
    if let Some(kind) = kind {
        PosixAcl::decode(value)
            .map_err(|_| WriteError::Invalid("malformed POSIX ACL value"))?;
        if kind == AclKind::Default && !inode.is_dir() {
            return Err(WriteError::Invalid("default ACL requires a directory"));
        }
    }
    let key = crate::state::XattrKey::new(ino, namespace, name);
    let exists = state.xattrs.contains_key(&key);
    if flags & XATTR_CREATE != 0 && exists {
        return Err(WriteError::Exists);
    }
    if flags & XATTR_REPLACE != 0 && !exists {
        return Err(WriteError::NotFound);
    }
    if !exists && state.xattrs.len() >= MAX_XATTRS {
        return Err(WriteError::NoSpace);
    }
    let record = xattr_record(state, value)?;
    state.require_meta_space(32)?;
    state.xattrs.insert(key.clone(), record);
    state.touch_xattr(key);
    if kind == Some(AclKind::Access) {
        apply_acl_mode(state, ino, value)?;
    }
    state.touch_inode(ino);
    Ok(())
}

/// Remove one xattr. Missing names are `NotFound` (Linux ENODATA).
pub fn removexattr(state: &mut State, path: &str, full_name: &str) -> WResult<()> {
    let (namespace, name) = xa::split_full_name(full_name.as_bytes())?;
    let ino = resolve(state, path)?;
    let key = crate::state::XattrKey::new(ino, namespace, name);
    if state.xattrs.remove(&key).is_none() {
        return Err(WriteError::NotFound);
    }
    state.touch_xattr(key);
    state.touch_inode(ino);
    Ok(())
}

/// Decode one xattr value; `None` when the name is absent.
pub fn getxattr(state: &State, path: &str, full_name: &str) -> WResult<Option<Vec<u8>>> {
    let (namespace, name) = xa::split_full_name(full_name.as_bytes())?;
    let ino = resolve(state, path)?;
    let key = crate::state::XattrKey::new(ino, namespace, name);
    match state.xattrs.get(&key) {
        Some(record) => Ok(Some(xa::decode_record(state.seed(), record)?.to_vec())),
        None => Ok(None),
    }
}

/// All xattrs of one path, in `(full_name, value)` order.
pub fn listxattr(state: &State, path: &str) -> WResult<Vec<(String, Vec<u8>)>> {
    let ino = resolve(state, path)?;
    let mut out = Vec::new();
    for (key, record) in state.xattrs_for(ino) {
        let mut name = [0u8; xa::XATTR_FULL_NAME_MAX];
        let n = xa::full_name(key.namespace, &key.name, &mut name)?;
        let name = String::from_utf8(name[..n].to_vec())
            .map_err(|_| WriteError::Corrupt("xattr name is not UTF-8".into()))?;
        out.push((name, xa::decode_record(state.seed(), &record)?.to_vec()));
    }
    Ok(out)
}

/// Snapshot creation is format-reserved in this increment.
pub fn snapshot(_state: &mut State, _name: &str) -> WResult<()> {
    Err(WriteError::Unsupported(
        "snapshots are format-reserved (O(1) roots + generation pinning not enabled)",
    ))
}

pub fn statfs(state: &State) -> StatFs {
    StatFs {
        total_blocks: state.sb.total_blocks,
        free_blocks: state.live_free(),
        reserved_free: state.pending_free(),
        metadata_reserve: state.metadata_reserve,
        inodes: state.inodes.len() as u64,
        free_inodes: state.free_inodes.len() as u64,
    }
}

#[derive(Clone, Copy, Debug)]
pub struct StatFs {
    pub total_blocks: u64,
    pub free_blocks: u64,
    pub reserved_free: u64,
    pub metadata_reserve: u64,
    pub inodes: u64,
    pub free_inodes: u64,
}
