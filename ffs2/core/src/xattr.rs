//! xattr keys, namespace mapping and value limits.
//!
//! Tree 4 key: `(ino u64, namespace u8, name_len u16, name)`. The stored name
//! excludes the Linux `namespace.` prefix; for example
//! `system.posix_acl_access` is namespace [`crate::key::XATTR_NS_SYSTEM`] and
//! name `posix_acl_access`. Names are non-empty byte strings without NUL.
//!
//! Values are arbitrary byte strings up to [`XATTR_VALUE_MAX`]. The limit is a
//! format/policy choice: a 4 KiB B-tree node cannot hold a 64 KiB Linux xattr,
//! so the write layer must return `ERANGE` above it. ACL values have their own
//! fixed encoding in [`crate::acl`].

use crate::acl::AclKind;
use crate::crc::crc32c_seeded;
use crate::error::{Error, Result};
use crate::key::{
    decode_xattr_key, make_xattr_key, XATTR_KEY_PREFIX, XATTR_NAME_MAX, XATTR_NS_MAX,
    XATTR_NS_MIN,
};
use crate::le::{get_u16, get_u32, put_u16, put_u32};

pub use crate::key::{
    XATTR_NS_SECURITY, XATTR_NS_SYSTEM, XATTR_NS_TRUSTED, XATTR_NS_USER,
};

pub const XATTR_VALUE_MAX: usize = 2048;
pub const XATTR_FULL_NAME_MAX: usize = 255;

/// On-disk xattr value record, format version 1.
///
/// The tree-4 value is not a bare byte string. It carries an explicit
/// format/version header so a future value layout can be distinguished and a
/// per-value CRC so a value remains self-checking when extracted from its
/// B-tree node:
///
/// ```text
/// offset 0  u32 magic   = 0x31584646 ("FFX1" little-endian)
/// offset 4  u16 version = 1
/// offset 6  u16 flags   = 0 (reserved; must be zero)
/// offset 8  u32 value_len
/// offset 12 u32 value_crc  seeded CRC32C of the value bytes
/// offset 16 value bytes
/// ```
///
/// The B-tree node CRC also covers the record; the inner CRC lets readers
/// validate a value without trusting an unrelated part of the node and gives
/// fsck a precise diagnosis.
pub const XATTR_VALUE_MAGIC: u32 = 0x3158_4646;
pub const XATTR_VALUE_VERSION: u16 = 1;
pub const XATTR_VALUE_HEADER_SIZE: usize = 16;
pub const XATTR_RECORD_MAX: usize = XATTR_VALUE_HEADER_SIZE + XATTR_VALUE_MAX;
pub const XATTR_FLAG_KNOWN: u16 = 0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct XattrRecordHeader {
    pub version: u16,
    pub flags: u16,
    pub value_len: u32,
    pub value_crc: u32,
}

/// Encode a value record into `out`. Returns the record length. `seed` is the
/// volume checksum seed.
pub fn encode_record(seed: u32, value: &[u8], out: &mut [u8]) -> Result<usize> {
    validate_value(value)?;
    let total = XATTR_VALUE_HEADER_SIZE + value.len();
    if out.len() < total {
        return Err(Error::NoSpace);
    }
    put_u32(out, 0, XATTR_VALUE_MAGIC);
    put_u16(out, 4, XATTR_VALUE_VERSION);
    put_u16(out, 6, 0);
    put_u32(out, 8, value.len() as u32);
    put_u32(out, 12, crc32c_seeded(seed, value));
    out[XATTR_VALUE_HEADER_SIZE..total].copy_from_slice(value);
    Ok(total)
}

/// Validate a record header and return the payload length. The payload is not
/// CRC-checked here; [`decode_record`] does that.
pub fn record_header(record: &[u8]) -> Result<XattrRecordHeader> {
    if record.len() < XATTR_VALUE_HEADER_SIZE {
        return Err(Error::Corrupt("xattr value is shorter than its header"));
    }
    let magic = get_u32(record, 0);
    if magic != XATTR_VALUE_MAGIC {
        return Err(Error::Corrupt("xattr value magic is not FFX1"));
    }
    let version = get_u16(record, 4);
    if version != XATTR_VALUE_VERSION {
        return Err(Error::Unsupported("xattr value format version"));
    }
    let flags = get_u16(record, 6);
    if flags & !XATTR_FLAG_KNOWN != 0 {
        return Err(Error::Unsupported("xattr value flags"));
    }
    let value_len = get_u32(record, 8) as usize;
    if value_len > XATTR_VALUE_MAX {
        return Err(Error::Corrupt("xattr value exceeds the format limit"));
    }
    if record.len() != XATTR_VALUE_HEADER_SIZE + value_len {
        return Err(Error::Corrupt("xattr value length does not match its header"));
    }
    Ok(XattrRecordHeader {
        version,
        flags,
        value_len: value_len as u32,
        value_crc: get_u32(record, 12),
    })
}

/// Validate a complete value record and return the payload. The caller's
/// `record` may be a B-tree leaf value; the returned slice borrows from it.
pub fn decode_record<'a>(seed: u32, record: &'a [u8]) -> Result<&'a [u8]> {
    let header = record_header(record)?;
    let value = &record[XATTR_VALUE_HEADER_SIZE..];
    let computed = crc32c_seeded(seed, value);
    if computed != header.value_crc {
        return Err(Error::BadCrc {
            what: "xattr value",
            stored: header.value_crc,
            computed,
        });
    }
    Ok(value)
}

/// Copy a decoded value into `out`, returning the full value length even when
/// `out` is shorter (Linux `getxattr(size=0)` probing). Nothing is copied when
/// `out` is empty.
pub fn decode_record_into(
    seed: u32,
    record: &[u8],
    out: &mut [u8],
) -> Result<usize> {
    let value = decode_record(seed, record)?;
    let n = value.len().min(out.len());
    out[..n].copy_from_slice(&value[..n]);
    Ok(value.len())
}

pub const XATTR_NAME_POSIX_ACL_ACCESS: &[u8] = b"posix_acl_access";
pub const XATTR_NAME_POSIX_ACL_DEFAULT: &[u8] = b"posix_acl_default";

pub const NAMESPACE_USER: &str = "user";
pub const NAMESPACE_TRUSTED: &str = "trusted";
pub const NAMESPACE_SYSTEM: &str = "system";
pub const NAMESPACE_SECURITY: &str = "security";

pub const fn namespace_prefix(namespace: u8) -> Option<&'static str> {
    match namespace {
        XATTR_NS_USER => Some(NAMESPACE_USER),
        XATTR_NS_TRUSTED => Some(NAMESPACE_TRUSTED),
        XATTR_NS_SYSTEM => Some(NAMESPACE_SYSTEM),
        XATTR_NS_SECURITY => Some(NAMESPACE_SECURITY),
        _ => None,
    }
}

pub fn namespace_from_prefix(prefix: &[u8]) -> Option<u8> {
    match prefix {
        b"user" => Some(XATTR_NS_USER),
        b"trusted" => Some(XATTR_NS_TRUSTED),
        b"system" => Some(XATTR_NS_SYSTEM),
        b"security" => Some(XATTR_NS_SECURITY),
        _ => None,
    }
}

pub fn validate_name(namespace: u8, name: &[u8]) -> Result<()> {
    if namespace < XATTR_NS_MIN || namespace > XATTR_NS_MAX {
        return Err(Error::InvalidArgument("xattr namespace"));
    }
    if name.is_empty() || name.len() > XATTR_NAME_MAX {
        return Err(Error::InvalidArgument("xattr name length"));
    }
    if name.contains(&0) {
        return Err(Error::InvalidArgument("xattr name contains NUL"));
    }
    Ok(())
}

pub fn validate_value(value: &[u8]) -> Result<()> {
    if value.len() > XATTR_VALUE_MAX {
        return Err(Error::InvalidArgument("xattr value exceeds 2048 bytes"));
    }
    Ok(())
}

/// Encode the B-tree key for one xattr.
pub fn make_key(ino: u64, namespace: u8, name: &[u8], out: &mut [u8]) -> Result<usize> {
    validate_name(namespace, name)?;
    make_xattr_key(ino, namespace, name, out)
}

pub fn decode_key(key: &[u8]) -> Result<(u64, u8, &[u8])> {
    decode_xattr_key(key)
}

/// Split a Linux-style `namespace.name` xattr name. The returned name is the
/// bare part stored in the key.
pub fn split_full_name(full: &[u8]) -> Result<(u8, &[u8])> {
    if full.len() > XATTR_FULL_NAME_MAX {
        return Err(Error::InvalidArgument("xattr full name exceeds 255 bytes"));
    }
    let dot = full
        .iter()
        .position(|&b| b == b'.')
        .ok_or(Error::InvalidArgument("xattr name has no namespace prefix"))?;
    let namespace = namespace_from_prefix(&full[..dot])
        .ok_or(Error::InvalidArgument("unknown xattr namespace"))?;
    let name = &full[dot + 1..];
    validate_name(namespace, name)?;
    Ok((namespace, name))
}

/// Render `namespace.name` into `out`, returning the byte length.
pub fn full_name(namespace: u8, name: &[u8], out: &mut [u8]) -> Result<usize> {
    validate_name(namespace, name)?;
    let prefix = namespace_prefix(namespace)
        .ok_or(Error::InvalidArgument("unknown xattr namespace"))?;
    let total = prefix.len() + 1 + name.len();
    if total > XATTR_FULL_NAME_MAX {
        return Err(Error::InvalidArgument("xattr full name exceeds 255 bytes"));
    }
    if out.len() < total {
        return Err(Error::NoSpace);
    }
    out[..prefix.len()].copy_from_slice(prefix.as_bytes());
    out[prefix.len()] = b'.';
    out[prefix.len() + 1..total].copy_from_slice(name);
    Ok(total)
}

/// ACL xattr identification. Only the two Linux `system.posix_acl_*` names are
/// recognized; any other xattr is opaque.
pub fn acl_kind(namespace: u8, name: &[u8]) -> Option<AclKind> {
    if namespace != XATTR_NS_SYSTEM {
        return None;
    }
    match name {
        XATTR_NAME_POSIX_ACL_ACCESS => Some(AclKind::Access),
        XATTR_NAME_POSIX_ACL_DEFAULT => Some(AclKind::Default),
        _ => None,
    }
}

pub fn acl_name(kind: AclKind) -> &'static [u8] {
    match kind {
        AclKind::Access => XATTR_NAME_POSIX_ACL_ACCESS,
        AclKind::Default => XATTR_NAME_POSIX_ACL_DEFAULT,
    }
}

pub fn make_acl_key(ino: u64, kind: AclKind, out: &mut [u8]) -> Result<usize> {
    make_xattr_key(ino, XATTR_NS_SYSTEM, acl_name(kind), out)
}

/// One decoded xattr item. Borrowed slices point into the caller's node/key
/// buffers; `value` is the decoded payload (the FFX1 header and inner CRC have
/// already been validated and stripped).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct XattrRef<'a> {
    pub ino: u64,
    pub namespace: u8,
    pub name: &'a [u8],
    pub value: &'a [u8],
}

impl<'a> XattrRef<'a> {
    pub fn is_acl(&self) -> Option<AclKind> {
        acl_kind(self.namespace, self.name)
    }

    pub fn full_name(&self, out: &mut [u8]) -> Result<usize> {
        full_name(self.namespace, self.name, out)
    }
}

/// Key prefix length helper for iterating by `(ino, namespace, name)`.
pub const KEY_PREFIX: usize = XATTR_KEY_PREFIX;
