//! Write-path errors with POSIX-shaped names.

use core::fmt;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WriteError {
    NoSpace,
    NotFound,
    Exists,
    NotDirectory,
    IsDirectory,
    NotEmpty,
    Invalid(&'static str),
    Unsupported(&'static str),
    Corrupt(String),
    Io(String),
    TooDeep,
}

pub type WResult<T> = core::result::Result<T, WriteError>;

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WriteError::NoSpace => write!(f, "ENOSPC: no space left (metadata reserve)"),
            WriteError::NotFound => write!(f, "ENOENT: no such entry"),
            WriteError::Exists => write!(f, "EEXIST: entry already exists"),
            WriteError::NotDirectory => write!(f, "ENOTDIR: not a directory"),
            WriteError::IsDirectory => write!(f, "EISDIR: is a directory"),
            WriteError::NotEmpty => write!(f, "ENOTEMPTY: directory is not empty"),
            WriteError::Invalid(s) => write!(f, "EINVAL: {s}"),
            WriteError::Unsupported(s) => write!(f, "EOPNOTSUPP: {s}"),
            WriteError::Corrupt(s) => write!(f, "EIO: corrupt metadata: {s}"),
            WriteError::Io(s) => write!(f, "EIO: {s}"),
            WriteError::TooDeep => write!(f, "EOVERFLOW: B-tree depth exceeds the format limit"),
        }
    }
}

impl std::error::Error for WriteError {}

impl From<ffs2_core::Error> for WriteError {
    fn from(e: ffs2_core::Error) -> Self {
        match e {
            ffs2_core::Error::NoSpace => WriteError::NoSpace,
            ffs2_core::Error::NotFound => WriteError::NotFound,
            ffs2_core::Error::TreeTooDeep => WriteError::TooDeep,
            ffs2_core::Error::Io(e) => WriteError::Io(e.to_string()),
            other => WriteError::Corrupt(other.to_string()),
        }
    }
}

impl From<ffs2_core::IoError> for WriteError {
    fn from(e: ffs2_core::IoError) -> Self {
        WriteError::Io(e.to_string())
    }
}
