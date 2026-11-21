//! Variable-length B-tree key encoding.
//!
//! Every key starts with `key_len: u16, key_type: u8, tree_id: u8`. `key_len`
//! includes the four-byte prefix. Integer fields are little-endian on disk.
//! Ordering is defined field-by-field numerically, *not* by raw byte compare,
//! so little-endian integers still sort naturally.

use core::cmp::Ordering;

use crate::error::{Error, Result};
use crate::le::{get_u16, get_u32, get_u64, put_u16, put_u32, put_u64};

pub const KEY_PREFIX: usize = 4;
pub const MAX_KEY_LEN: usize = 22 + 255;
pub const MAX_NAME_LEN: usize = 255;

/// xattr namespace ids stored in the key. The on-disk name is the part after
/// the Linux `namespace.` prefix; `system.posix_acl_access` is namespace
/// [`XATTR_NS_SYSTEM`] with name `posix_acl_access`.
pub const XATTR_NS_USER: u8 = 1;
pub const XATTR_NS_TRUSTED: u8 = 2;
pub const XATTR_NS_SYSTEM: u8 = 3;
pub const XATTR_NS_SECURITY: u8 = 4;
pub const XATTR_NS_MIN: u8 = XATTR_NS_USER;
pub const XATTR_NS_MAX: u8 = XATTR_NS_SECURITY;
pub const XATTR_NAME_MAX: usize = 255;
pub const XATTR_KEY_PREFIX: usize = 15;

pub const TREE_INODE: u8 = 1;
pub const TREE_EXTENT: u8 = 2;
pub const TREE_DIRECTORY: u8 = 3;
pub const TREE_XATTR: u8 = 4;
pub const TREE_FREE: u8 = 5;
pub const TREE_CHECKSUM: u8 = 6;
pub const TREE_REFCOUNT: u8 = 7;
pub const TREE_SNAPSHOT: u8 = 8;
pub const TREE_ORPHAN: u8 = 9;
pub const TREE_QUOTA: u8 = 10;
pub const TREE_ROOT: u8 = 11;

pub const REQUIRED_TREES: [u8; 6] = [
    TREE_INODE,
    TREE_EXTENT,
    TREE_DIRECTORY,
    TREE_FREE,
    TREE_CHECKSUM,
    TREE_REFCOUNT,
];

pub fn key_len(key: &[u8]) -> Option<usize> {
    if key.len() < KEY_PREFIX {
        return None;
    }
    let n = get_u16(key, 0) as usize;
    if n < KEY_PREFIX || n != key.len() {
        return None;
    }
    Some(n)
}

pub fn key_type(key: &[u8]) -> Option<u8> {
    key_len(key).map(|_| key[2])
}

pub fn key_tree_id(key: &[u8]) -> Option<u8> {
    key_len(key).map(|_| key[3])
}

fn init(out: &mut [u8], total: usize, tree_id: u8) -> Result<()> {
    if out.len() < total {
        return Err(Error::NoSpace);
    }
    put_u16(out, 0, total as u16);
    out[2] = tree_id;
    out[3] = tree_id;
    Ok(())
}

pub fn make_inode_key(ino: u64, out: &mut [u8]) -> Result<usize> {
    init(out, 12, TREE_INODE)?;
    put_u64(out, 4, ino);
    Ok(12)
}

pub fn make_extent_key(ino: u64, logical: u64, out: &mut [u8]) -> Result<usize> {
    init(out, 20, TREE_EXTENT)?;
    put_u64(out, 4, ino);
    put_u64(out, 12, logical);
    Ok(20)
}

pub fn make_directory_key(dir_ino: u64, hash: u64, name: &[u8], out: &mut [u8]) -> Result<usize> {
    if name.is_empty() || name.len() > MAX_NAME_LEN {
        return Err(Error::InvalidArgument("directory name length"));
    }
    let total = 22 + name.len();
    init(out, total, TREE_DIRECTORY)?;
    put_u64(out, 4, dir_ino);
    put_u64(out, 12, hash);
    put_u16(out, 20, name.len() as u16);
    out[22..total].copy_from_slice(name);
    Ok(total)
}

/// xattr key: `(ino u64, namespace u8, name_len u16, name)`. `name` excludes
/// the Linux namespace prefix. Names are non-empty byte strings without NUL.
pub fn make_xattr_key(ino: u64, namespace: u8, name: &[u8], out: &mut [u8]) -> Result<usize> {
    if namespace < XATTR_NS_MIN || namespace > XATTR_NS_MAX {
        return Err(Error::InvalidArgument("xattr namespace"));
    }
    if name.is_empty() || name.len() > XATTR_NAME_MAX {
        return Err(Error::InvalidArgument("xattr name length"));
    }
    if name.contains(&0) {
        return Err(Error::InvalidArgument("xattr name contains NUL"));
    }
    let total = XATTR_KEY_PREFIX + name.len();
    init(out, total, TREE_XATTR)?;
    put_u64(out, 4, ino);
    out[12] = namespace;
    put_u16(out, 13, name.len() as u16);
    out[XATTR_KEY_PREFIX..total].copy_from_slice(name);
    Ok(total)
}

/// Fixed key for the snapshot tree: `snapshot_id u64`.
pub fn make_snapshot_key(snapshot_id: u64, out: &mut [u8]) -> Result<usize> {
    if snapshot_id == 0 {
        return Err(Error::InvalidArgument("snapshot id 0"));
    }
    init(out, 12, TREE_SNAPSHOT)?;
    put_u64(out, 4, snapshot_id);
    Ok(12)
}

/// Fixed key for the orphan tree: `ino u64`.
pub fn make_orphan_key(ino: u64, out: &mut [u8]) -> Result<usize> {
    if ino == 0 {
        return Err(Error::InvalidArgument("orphan inode 0"));
    }
    init(out, 12, TREE_ORPHAN)?;
    put_u64(out, 4, ino);
    Ok(12)
}

/// Quota key: `(type u8, id u64)`. Type 0/1/2 is user/group/project.
pub fn make_quota_key(quota_type: u8, id: u64, out: &mut [u8]) -> Result<usize> {
    if quota_type > 2 {
        return Err(Error::InvalidArgument("quota type"));
    }
    init(out, 13, TREE_QUOTA)?;
    out[4] = quota_type;
    put_u64(out, 5, id);
    Ok(13)
}

pub fn make_free_key(group: u32, length: u32, start: u64, out: &mut [u8]) -> Result<usize> {
    init(out, 20, TREE_FREE)?;
    put_u32(out, 4, group);
    put_u32(out, 8, length);
    put_u64(out, 12, start);
    Ok(20)
}

pub fn make_checksum_key(
    physical: u64,
    count: u16,
    bitmap: u16,
    out: &mut [u8],
) -> Result<usize> {
    init(out, 16, TREE_CHECKSUM)?;
    put_u64(out, 4, physical);
    put_u16(out, 12, count);
    put_u16(out, 14, bitmap);
    Ok(16)
}

pub fn make_refcount_key(physical: u64, length: u32, out: &mut [u8]) -> Result<usize> {
    init(out, 16, TREE_REFCOUNT)?;
    put_u64(out, 4, physical);
    put_u32(out, 12, length);
    Ok(16)
}

pub fn make_root_key(tree_id: u8, out: &mut [u8]) -> Result<usize> {
    init(out, 5, TREE_ROOT)?;
    out[4] = tree_id;
    Ok(5)
}

pub fn decode_inode_key(key: &[u8]) -> Result<u64> {
    validate_key(TREE_INODE, key)?;
    Ok(get_u64(key, 4))
}

pub fn decode_extent_key(key: &[u8]) -> Result<(u64, u64)> {
    validate_key(TREE_EXTENT, key)?;
    Ok((get_u64(key, 4), get_u64(key, 12)))
}

pub fn decode_directory_key(key: &[u8]) -> Result<(u64, u64, &[u8])> {
    validate_key(TREE_DIRECTORY, key)?;
    let n = get_u16(key, 20) as usize;
    Ok((get_u64(key, 4), get_u64(key, 12), &key[22..22 + n]))
}

pub fn decode_xattr_key(key: &[u8]) -> Result<(u64, u8, &[u8])> {
    validate_key(TREE_XATTR, key)?;
    let n = get_u16(key, 13) as usize;
    Ok((get_u64(key, 4), key[12], &key[XATTR_KEY_PREFIX..XATTR_KEY_PREFIX + n]))
}

pub fn decode_snapshot_key(key: &[u8]) -> Result<u64> {
    validate_key(TREE_SNAPSHOT, key)?;
    Ok(get_u64(key, 4))
}

pub fn decode_orphan_key(key: &[u8]) -> Result<u64> {
    validate_key(TREE_ORPHAN, key)?;
    Ok(get_u64(key, 4))
}

pub fn decode_quota_key(key: &[u8]) -> Result<(u8, u64)> {
    validate_key(TREE_QUOTA, key)?;
    Ok((key[4], get_u64(key, 5)))
}

pub fn decode_free_key(key: &[u8]) -> Result<(u32, u32, u64)> {
    validate_key(TREE_FREE, key)?;
    Ok((get_u32(key, 4), get_u32(key, 8), get_u64(key, 12)))
}

pub fn decode_checksum_key(key: &[u8]) -> Result<(u64, u16, u16)> {
    validate_key(TREE_CHECKSUM, key)?;
    Ok((
        get_u64(key, 4),
        get_u16(key, 12),
        get_u16(key, 14),
    ))
}

pub fn decode_refcount_key(key: &[u8]) -> Result<(u64, u32)> {
    validate_key(TREE_REFCOUNT, key)?;
    Ok((get_u64(key, 4), get_u32(key, 12)))
}

pub fn decode_root_key(key: &[u8]) -> Result<u8> {
    validate_key(TREE_ROOT, key)?;
    Ok(key[4])
}

pub fn validate_key(tree_id: u8, key: &[u8]) -> Result<()> {
    let n = key_len(key).ok_or(Error::Corrupt("B-tree key length prefix"))?;
    if key[2] != tree_id || key[3] != tree_id {
        return Err(Error::Corrupt("B-tree key type does not match its tree"));
    }
    match tree_id {
        TREE_INODE => {
            if n != 12 {
                return Err(Error::Corrupt("inode-key length is not 12"));
            }
        }
        TREE_SNAPSHOT => {
            if n != 12 {
                return Err(Error::Corrupt("snapshot-key length is not 12"));
            }
            if get_u64(key, 4) == 0 {
                return Err(Error::Corrupt("snapshot key has id 0"));
            }
        }
        TREE_ORPHAN => {
            if n != 12 {
                return Err(Error::Corrupt("orphan-key length is not 12"));
            }
            if get_u64(key, 4) == 0 {
                return Err(Error::Corrupt("orphan key has inode 0"));
            }
        }
        TREE_EXTENT => {
            if n != 20 {
                return Err(Error::Corrupt("extent-key length is not 20"));
            }
        }
        TREE_DIRECTORY => {
            if n < 23 {
                return Err(Error::Corrupt("directory key has no name"));
            }
            let name_len = get_u16(key, 20) as usize;
            if name_len == 0 || name_len > MAX_NAME_LEN || n != 22 + name_len {
                return Err(Error::Corrupt("directory key name length"));
            }
            let name = &key[22..];
            if name == b"." || name == b".." {
                return Err(Error::Corrupt("dot entries must be synthesized, not stored"));
            }
            if name.contains(&0) || name.contains(&b'/') {
                return Err(Error::Corrupt("directory name contains NUL or slash"));
            }
            if core::str::from_utf8(name).is_err() {
                return Err(Error::Corrupt("directory name is not UTF-8"));
            }
        }
        TREE_XATTR => {
            if n < XATTR_KEY_PREFIX + 1 {
                return Err(Error::Corrupt("xattr key has no name"));
            }
            let namespace = key[12];
            if namespace < XATTR_NS_MIN || namespace > XATTR_NS_MAX {
                return Err(Error::Corrupt("xattr namespace id"));
            }
            let name_len = get_u16(key, 13) as usize;
            if name_len == 0 || name_len > XATTR_NAME_MAX || n != XATTR_KEY_PREFIX + name_len {
                return Err(Error::Corrupt("xattr key name length"));
            }
            if key[XATTR_KEY_PREFIX..n].contains(&0) {
                return Err(Error::Corrupt("xattr name contains NUL"));
            }
        }
        TREE_FREE => {
            if n != 20 {
                return Err(Error::Corrupt("free-key length is not 20"));
            }
            if get_u32(key, 8) == 0 {
                return Err(Error::Corrupt("free extent has zero length"));
            }
        }
        TREE_CHECKSUM => {
            if n != 16 {
                return Err(Error::Corrupt("checksum-key length is not 16"));
            }
            let count = get_u16(key, 12);
            let bitmap = get_u16(key, 14);
            if count == 0 || count > 16 || count != bitmap.count_ones() as u16 {
                return Err(Error::Corrupt("checksum key count/bitmap mismatch"));
            }
            if bitmap == 0 {
                return Err(Error::Corrupt("checksum key has an empty bitmap"));
            }
        }
        TREE_REFCOUNT => {
            if n != 16 {
                return Err(Error::Corrupt("refcount-key length is not 16"));
            }
            if get_u32(key, 12) == 0 {
                return Err(Error::Corrupt("refcount range has zero length"));
            }
        }
        TREE_QUOTA => {
            if n != 13 {
                return Err(Error::Corrupt("quota-key length is not 13"));
            }
            if key[4] > 2 {
                return Err(Error::Corrupt("quota-key type is out of range"));
            }
        }
        TREE_ROOT => {
            if n != 5 {
                return Err(Error::Corrupt("root-key length is not 5"));
            }
            if key[4] == 0 || key[4] > 10 {
                return Err(Error::Corrupt("root-key tree id is out of range"));
            }
        }
        _ => return Err(Error::Corrupt("unknown B-tree tree id")),
    }
    Ok(())
}

/// Canonical key order. Both keys must belong to `tree_id`; malformed input
/// falls back to raw ordering so the comparator stays total for error paths.
pub fn cmp_keys(tree_id: u8, a: &[u8], b: &[u8]) -> Ordering {
    if validate_key(tree_id, a).is_err() || validate_key(tree_id, b).is_err() {
        return a.cmp(b);
    }
    match tree_id {
        TREE_INODE | TREE_SNAPSHOT | TREE_ORPHAN => get_u64(a, 4).cmp(&get_u64(b, 4)),
        TREE_EXTENT => get_u64(a, 4)
            .cmp(&get_u64(b, 4))
            .then_with(|| get_u64(a, 12).cmp(&get_u64(b, 12))),
        TREE_DIRECTORY => get_u64(a, 4)
            .cmp(&get_u64(b, 4))
            .then_with(|| get_u64(a, 12).cmp(&get_u64(b, 12)))
            .then_with(|| a[22..].cmp(&b[22..])),
        TREE_XATTR => get_u64(a, 4)
            .cmp(&get_u64(b, 4))
            .then_with(|| a[12].cmp(&b[12]))
            .then_with(|| a[15..].cmp(&b[15..])),
        TREE_FREE => get_u32(a, 4)
            .cmp(&get_u32(b, 4))
            .then_with(|| get_u32(a, 8).cmp(&get_u32(b, 8)))
            .then_with(|| get_u64(a, 12).cmp(&get_u64(b, 12))),
        TREE_CHECKSUM => get_u64(a, 4)
            .cmp(&get_u64(b, 4))
            .then_with(|| get_u16(a, 12).cmp(&get_u16(b, 12)))
            .then_with(|| get_u16(a, 14).cmp(&get_u16(b, 14))),
        TREE_REFCOUNT => get_u64(a, 4)
            .cmp(&get_u64(b, 4))
            .then_with(|| get_u32(a, 12).cmp(&get_u32(b, 12))),
        TREE_QUOTA => a[4].cmp(&b[4]).then_with(|| get_u64(a, 5).cmp(&get_u64(b, 5))),
        TREE_ROOT => a[4].cmp(&b[4]),
        _ => a.cmp(b),
    }
}

pub fn tree_name(id: u8) -> &'static str {
    match id {
        TREE_INODE => "inode",
        TREE_EXTENT => "extent",
        TREE_DIRECTORY => "directory",
        TREE_XATTR => "xattr",
        TREE_FREE => "free",
        TREE_CHECKSUM => "checksum",
        TREE_REFCOUNT => "refcount",
        TREE_SNAPSHOT => "snapshot",
        TREE_ORPHAN => "orphan",
        TREE_QUOTA => "quota",
        TREE_ROOT => "root",
        _ => "unknown",
    }
}
