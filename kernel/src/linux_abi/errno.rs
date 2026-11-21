//! Linux x86_64 errno values and the result convention.
//!
//! A Linux system call returns a non-negative value on success and
//! `-errno` (a negative value in `[-4095, -1]`) on failure.  This module keeps
//! the two representations apart: handlers return `Result<i64, Errno>`, and
//! only the outermost dispatcher performs the negation.  That makes it
//! impossible to accidentally return a positive errno, which is the most
//! common ABI bug in a syscall shim.
//!
//! Values are identical to the asm-generic table used by x86_64 Linux.

#![allow(non_camel_case_types)]

/// Linux errno.  The discriminants are the positive user-visible values.
#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Errno {
    EPERM = 1,
    ENOENT = 2,
    ESRCH = 3,
    EINTR = 4,
    EIO = 5,
    ENXIO = 6,
    E2BIG = 7,
    ENOEXEC = 8,
    EBADF = 9,
    ECHILD = 10,
    EAGAIN = 11,
    ENOMEM = 12,
    EACCES = 13,
    EFAULT = 14,
    ENOTBLK = 15,
    EBUSY = 16,
    EEXIST = 17,
    EXDEV = 18,
    ENODEV = 19,
    ENOTDIR = 20,
    EISDIR = 21,
    EINVAL = 22,
    ENFILE = 23,
    EMFILE = 24,
    ENOTTY = 25,
    ETXTBSY = 26,
    EFBIG = 27,
    ENOSPC = 28,
    ESPIPE = 29,
    EROFS = 30,
    EMLINK = 31,
    EPIPE = 32,
    EDOM = 33,
    ERANGE = 34,
    EDEADLK = 35,
    ENAMETOOLONG = 36,
    ENOLCK = 37,
    ENOSYS = 38,
    ENOTEMPTY = 39,
    ELOOP = 40,
    ENOMSG = 42,
    EIDRM = 43,
    ECHRNG = 44,
    EL2NSYNC = 45,
    EL3HLT = 46,
    EL3RST = 47,
    ELNRNG = 48,
    EUNATCH = 49,
    ENOCSI = 50,
    EL2HLT = 51,
    EBADE = 52,
    EBADR = 53,
    EXFULL = 54,
    ENOANO = 55,
    EBADRQC = 56,
    EBADSLT = 57,
    EBFONT = 59,
    ENOSTR = 60,
    ENODATA = 61,
    ETIME = 62,
    ENOSR = 63,
    ENONET = 64,
    ENOPKG = 65,
    EREMOTE = 66,
    ENOLINK = 67,
    EADV = 68,
    ESRMNT = 69,
    ECOMM = 70,
    EPROTO = 71,
    EMULTIHOP = 72,
    EDOTDOT = 73,
    EBADMSG = 74,
    EOVERFLOW = 75,
    ENOTUNIQ = 76,
    EBADFD = 77,
    EREMCHG = 78,
    ELIBACC = 79,
    ELIBBAD = 80,
    ELIBSCN = 81,
    ELIBMAX = 82,
    ELIBEXEC = 83,
    EILSEQ = 84,
    ERESTART = 85,
    ESTRPIPE = 86,
    EUSERS = 87,
    ENOTSOCK = 88,
    EDESTADDRREQ = 89,
    EMSGSIZE = 90,
    EPROTOTYPE = 91,
    ENOPROTOOPT = 92,
    EPROTONOSUPPORT = 93,
    ESOCKTNOSUPPORT = 94,
    EOPNOTSUPP = 95,
    EPFNOSUPPORT = 96,
    EAFNOSUPPORT = 97,
    EADDRINUSE = 98,
    EADDRNOTAVAIL = 99,
    ENETDOWN = 100,
    ENETUNREACH = 101,
    ENETRESET = 102,
    ECONNABORTED = 103,
    ECONNRESET = 104,
    ENOBUFS = 105,
    EISCONN = 106,
    ENOTCONN = 107,
    ESHUTDOWN = 108,
    ETOOMANYREFS = 109,
    ETIMEDOUT = 110,
    ECONNREFUSED = 111,
    EHOSTDOWN = 112,
    EHOSTUNREACH = 113,
    EALREADY = 114,
    EINPROGRESS = 115,
    ESTALE = 116,
    EUCLEAN = 117,
    ENOTNAM = 118,
    ENAVAIL = 119,
    EISNAM = 120,
    EREMOTEIO = 121,
    EDQUOT = 122,
    ENOMEDIUM = 123,
    EMEDIUMTYPE = 124,
    ECANCELED = 125,
    ENOKEY = 126,
    EKEYEXPIRED = 127,
    EKEYREVOKED = 128,
    EKEYREJECTED = 129,
    EOWNERDEAD = 130,
    ENOTRECOVERABLE = 131,
    ERFKILL = 132,
    EHWPOISON = 133,
}

impl Errno {
    /// The positive kernel-internal code (`1..=133`).
    #[inline]
    pub const fn code(self) -> i32 {
        self as i32
    }

    /// The value a Linux userspace program observes in `rax`.
    #[inline]
    pub const fn as_i64(self) -> i64 {
        -(self as i64)
    }

    /// Convert a positive or negative integer to an `Errno`.
    ///
    /// Kernel helpers sometimes produce `-EINVAL` directly; accepting both
    /// spellings here keeps the boundary explicit.
    pub const fn from_i32(value: i32) -> Option<Self> {
        let code = if value < 0 {
            match value.checked_neg() {
                Some(v) => v,
                // i32::MIN has no positive counterpart; it is not an errno.
                None => return None,
            }
        } else {
            value
        };
        // 41 and 58 are the only holes in the Linux errno sequence.  A raw
        // transmute would create an invalid enum value for either.
        if code < 1 || code > 133 || code == 41 || code == 58 {
            return None;
        }
        Some(unsafe { core::mem::transmute::<i32, Errno>(code) })
    }
}

/// Linux's `IS_ERR_VALUE` window: values in `[-4095, -1]`.
pub const MAX_ERRNO: i64 = 4095;

#[inline]
pub const fn is_linux_error(value: i64) -> bool {
    value <= -1 && value >= -MAX_ERRNO
}

/// Convert a handler result to the exact value that goes into `rax`.
#[inline]
pub const fn to_rax(result: core::result::Result<i64, Errno>) -> i64 {
    match result {
        Ok(v) => v,
        Err(e) => e.as_i64(),
    }
}

pub type Result<T> = core::result::Result<T, Errno>;

/// Internal sentinel used by the dispatcher when a syscall number is outside
/// the table.  Linux returns `-ENOSYS`; the constant exists mainly for tests.
pub const ENOSYS_RAX: i64 = Errno::ENOSYS.as_i64();
