//! Error types shared by every FerrumFS2 host tool.
//!
//! The core is `no_std` and allocation-free, so errors carry static strings and
//! numeric context rather than formatted heap messages. Host tools add the
//! block/tree/path context when they print a failure.

use core::fmt;

/// A block-device failure. Host implementations fill `code` with `errno` when
/// they have one and `-1` otherwise.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IoError {
    pub op: &'static str,
    pub lba: u64,
    pub code: i32,
}

impl IoError {
    pub const fn new(op: &'static str, lba: u64, code: i32) -> Self {
        Self { op, lba, code }
    }
}

impl fmt::Display for IoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} failed at block {} (code {})", self.op, self.lba, self.code)
    }
}

/// A format or I/O error. `Corrupt` is deliberately coarse: callers that know
/// the block, tree, inode or path add precision around it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Io(IoError),
    BadMagic { what: &'static str },
    BadVersion(u32),
    UnsupportedIncompat(u64),
    BadCrc { what: &'static str, stored: u32, computed: u32 },
    OutOfRange { what: &'static str, value: u64, limit: u64 },
    Corrupt(&'static str),
    DuplicateKey,
    NotFound,
    NoSpace,
    InvalidArgument(&'static str),
    TreeTooDeep,
    Unsupported(&'static str),
    /// DAC/sticky/immutable policy denied an operation.
    PermissionDenied,
    /// A quota hard limit or an expired soft-limit grace period denied a charge.
    QuotaExceeded(&'static str),
    /// A metadata mutation was attempted on a read-only view.
    ReadOnly,
}

pub type Result<T> = core::result::Result<T, Error>;

impl From<IoError> for Error {
    fn from(e: IoError) -> Self {
        Error::Io(e)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "{e}"),
            Error::BadMagic { what } => write!(f, "bad magic in {what}"),
            Error::BadVersion(v) => write!(f, "unsupported on-disk version {v}"),
            Error::UnsupportedIncompat(bits) => {
                write!(f, "unsupported incompatible feature bits 0x{bits:016x}")
            }
            Error::BadCrc { what, stored, computed } => write!(
                f,
                "bad CRC in {what} (stored 0x{stored:08x}, computed 0x{computed:08x})"
            ),
            Error::OutOfRange { what, value, limit } => {
                write!(f, "{what} {value} is outside the allowed range 0..{limit}")
            }
            Error::Corrupt(what) => write!(f, "corrupt metadata: {what}"),
            Error::DuplicateKey => write!(f, "duplicate key"),
            Error::NotFound => write!(f, "not found"),
            Error::NoSpace => write!(f, "no space in container"),
            Error::InvalidArgument(what) => write!(f, "invalid argument: {what}"),
            Error::TreeTooDeep => write!(f, "tree depth exceeds the format limit"),
            Error::Unsupported(what) => write!(f, "unsupported: {what}"),
            Error::PermissionDenied => write!(f, "permission denied"),
            Error::QuotaExceeded(what) => write!(f, "quota exceeded: {what}"),
            Error::ReadOnly => write!(f, "read-only view"),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for Error {}
