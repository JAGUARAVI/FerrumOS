//! Minimal Wayland wire format: 32-bit object id, u16 opcode, u16 size.
//!
//! No libwayland, no generated protocol code and no third-party crate.  The
//! encoder/decoder below only knows the primitive argument types that the
//! `wl_shm` core uses.  Every length is checked against the caller's bounded
//! buffers before bytes are read.
//!
//! This module is shared by the Linux-ABI and native-ABI compositor builds.
//! Raw descriptor I/O goes through `crate::sys`, which has one implementation
//! per ABI; no Linux syscall is reachable from the native binary.

#![allow(dead_code)]

use alloc::string::String;
use alloc::vec::Vec;
use core::ffi::c_int;

pub const MAX_MESSAGE: usize = 65532; // size field is u16, multiple of four
pub const MAX_STRING: usize = 4096;
pub const MAX_FDS: usize = 16;

pub const SCM_RIGHTS: c_int = 1;
const SOL_SOCKET: c_int = 1;

pub const MSG_NOSIGNAL: c_int = 0x4000;
pub const MSG_DONTWAIT: c_int = 0x40;
pub const MSG_CMSG_CLOEXEC: c_int = 0x4000_0000;

/// `struct iovec` (16 bytes).
#[repr(C)]
pub struct Iovec {
    pub base: usize,
    pub len: usize,
}

/// `struct msghdr` (56 bytes on x86_64).
#[repr(C)]
pub struct Msghdr {
    pub name: usize,
    pub namelen: u32,
    pub _pad: u32,
    pub iov: usize,
    pub iovlen: usize,
    pub control: usize,
    pub controllen: usize,
    pub flags: c_int,
    pub _pad2: u32,
}

const _: () = assert!(core::mem::size_of::<Msghdr>() == 56);

/// `struct cmsghdr` header (16 bytes before the fd array).
#[repr(C)]
struct Cmsghdr {
    cmsg_len: usize,
    cmsg_level: c_int,
    cmsg_type: c_int,
}

#[derive(Debug)]
pub struct ProtoError {
    pub object: u32,
    pub code: u32,
    pub message: String,
}

impl ProtoError {
    pub fn new(object: u32, code: u32, message: impl Into<String>) -> Self {
        ProtoError { object, code, message: message.into() }
    }
}

pub type PResult<T> = Result<T, ProtoError>;

/// Send one message, optionally with `SCM_RIGHTS` descriptors.
///
/// The caller keeps ownership of the descriptor numbers; the kernel duplicates
/// them into the peer's table on success.  Errors are raw ABI errno values.
pub fn send_msg(fd: c_int, data: &[u8], fds: &[i32]) -> Result<(), c_int> {
    if data.len() < 8 || data.len() > MAX_MESSAGE {
        return Err(crate::sys::EINVAL);
    }
    let mut iov = Iovec {
        base: data.as_ptr() as usize,
        len: data.len(),
    };
    #[repr(align(8))]
    struct Control([u8; 16 + 4 * MAX_FDS]);
    let mut cbuf = Control([0u8; 16 + 4 * MAX_FDS]);
    let (control, controllen) = if fds.is_empty() {
        (0usize, 0usize)
    } else {
        if fds.len() > MAX_FDS {
            return Err(crate::sys::EINVAL);
        }
        let blen = 16 + fds.len() * 4;
        unsafe {
            let h = cbuf.0.as_mut_ptr() as *mut Cmsghdr;
            (*h).cmsg_len = blen;
            (*h).cmsg_level = SOL_SOCKET;
            (*h).cmsg_type = SCM_RIGHTS;
            let p = cbuf.0.as_mut_ptr().add(16) as *mut i32;
            for (i, f) in fds.iter().enumerate() {
                *p.add(i) = *f;
            }
        }
        (cbuf.0.as_mut_ptr() as usize, blen)
    };
    let msg = Msghdr {
        name: 0,
        namelen: 0,
        _pad: 0,
        iov: &mut iov as *mut Iovec as usize,
        iovlen: 1,
        control,
        controllen,
        flags: 0,
        _pad2: 0,
    };
    let n = unsafe { crate::sys::sendmsg(fd, &msg, MSG_NOSIGNAL)? };
    if n == data.len() {
        Ok(())
    } else {
        Err(crate::sys::EIO)
    }
}

/// Non-blocking receive of one chunk plus any `SCM_RIGHTS` descriptors.
///
/// `Ok(None)` means EAGAIN; `Ok(Some((0, _)))` means EOF.  Descriptors are
/// returned even when the data chunk is empty (Wayland does not do that, but
/// the kernel allows it and the caller must close them).
pub fn recv_msg(fd: c_int, out: &mut [u8]) -> Result<Option<(usize, Vec<i32>)>, c_int> {
    let mut iov = Iovec {
        base: out.as_mut_ptr() as usize,
        len: out.len(),
    };
    #[repr(align(8))]
    struct Cbuf([u8; 256]);
    let mut cbuf = Cbuf([0u8; 256]);
    let mut msg = Msghdr {
        name: 0,
        namelen: 0,
        _pad: 0,
        iov: &mut iov as *mut Iovec as usize,
        iovlen: 1,
        control: cbuf.0.as_mut_ptr() as usize,
        controllen: cbuf.0.len(),
        flags: 0,
        _pad2: 0,
    };
    let n = match unsafe { crate::sys::recvmsg(fd, &mut msg, MSG_DONTWAIT | MSG_CMSG_CLOEXEC) } {
        Ok(n) => n,
        Err(e) if e == crate::sys::EAGAIN || e == crate::sys::EINTR => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut fds = Vec::new();
    if msg.controllen > 0 && msg.control != 0 {
        let base = msg.control as *const u8;
        let total = msg.controllen.min(cbuf.0.len());
        let mut off = 0usize;
        while off + 16 <= total && fds.len() <= MAX_FDS {
            let h = unsafe { &*(base.add(off) as *const Cmsghdr) };
            if h.cmsg_len < 16 || off + h.cmsg_len > total {
                break;
            }
            if h.cmsg_level == SOL_SOCKET && h.cmsg_type == SCM_RIGHTS {
                let nf = (h.cmsg_len - 16) / 4;
                for i in 0..nf {
                    if fds.len() >= MAX_FDS {
                        break;
                    }
                    let p = unsafe { base.add(off + 16 + i * 4) as *const i32 };
                    fds.push(unsafe { *p });
                }
            }
            off += (h.cmsg_len + 7) & !7;
        }
    }
    Ok(Some((n, fds)))
}

pub struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    pub fn new(object: u32, opcode: u16) -> Self {
        let mut w = Writer { buf: alloc::vec![0u8; 8] };
        w.buf[0..4].copy_from_slice(&object.to_le_bytes());
        w.buf[4..6].copy_from_slice(&opcode.to_le_bytes());
        w
    }

    pub fn u32(&mut self, v: u32) -> &mut Self {
        self.buf.extend_from_slice(&v.to_le_bytes());
        self
    }

    pub fn i32(&mut self, v: i32) -> &mut Self {
        self.buf.extend_from_slice(&v.to_le_bytes());
        self
    }

    /// Wayland `fixed` is signed 24.8.
    pub fn fixed(&mut self, v: i32) -> &mut Self {
        self.buf.extend_from_slice(&v.to_le_bytes());
        self
    }

    pub fn string(&mut self, s: &str) -> &mut Self {
        let len = s.as_bytes().len() + 1;
        self.u32(len as u32);
        self.buf.extend_from_slice(s.as_bytes());
        self.buf.push(0);
        while self.buf.len() % 4 != 0 {
            self.buf.push(0);
        }
        self
    }

    /// Encode a nullable Wayland string: `None` is wire length 0.
    pub fn opt_string(&mut self, s: Option<&str>) -> &mut Self {
        match s {
            Some(v) => self.string(v),
            None => {
                self.u32(0);
                self
            }
        }
    }

    pub fn array(&mut self, bytes: &[u8]) -> &mut Self {
        self.u32(bytes.len() as u32);
        self.buf.extend_from_slice(bytes);
        while self.buf.len() % 4 != 0 {
            self.buf.push(0);
        }
        self
    }

    pub fn finish(&mut self) -> (Vec<u8>, u16) {
        let size = self.buf.len();
        debug_assert!(size >= 8 && size <= u16::MAX as usize && size % 4 == 0);
        self.buf[6..8].copy_from_slice(&(size as u16).to_le_bytes());
        (core::mem::take(&mut self.buf), size as u16)
    }
}

pub struct Reader<'a> {
    data: &'a [u8],
    off: usize,
}

impl<'a> Reader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Reader { data, off: 0 }
    }

    pub fn u32(&mut self) -> PResult<u32> {
        let end = match self.off.checked_add(4) {
            Some(v) => v,
            None => return Err(ProtoError::new(0, 3, "truncated uint")),
        };
        if end > self.data.len() {
            return Err(ProtoError::new(0, 3, "truncated uint"));
        }
        let v = u32::from_le_bytes(self.data[self.off..end].try_into().unwrap());
        self.off = end;
        Ok(v)
    }

    pub fn i32(&mut self) -> PResult<i32> {
        Ok(self.u32()? as i32)
    }

    pub fn string(&mut self, object: u32) -> PResult<String> {
        match self.opt_string(object)? {
            Some(s) => Ok(s),
            None => Err(ProtoError::new(object, 3, "unexpected null string")),
        }
    }

    /// Decode a nullable Wayland string: wire length 0 is `None`.
    pub fn opt_string(&mut self, object: u32) -> PResult<Option<String>> {
        let len = self.u32()? as usize;
        if len == 0 {
            return Ok(None);
        }
        if len > MAX_STRING {
            return Err(ProtoError::new(object, 3, "invalid string length"));
        }
        let end = match self.off.checked_add(len) {
            Some(v) => v,
            None => return Err(ProtoError::new(object, 3, "invalid string length")),
        };
        if end > self.data.len() {
            return Err(ProtoError::new(object, 3, "invalid string length"));
        }
        let raw = &self.data[self.off..end];
        if raw[len - 1] != 0 {
            return Err(ProtoError::new(object, 3, "unterminated string"));
        }
        let s = core::str::from_utf8(&raw[..len - 1])
            .map_err(|_| ProtoError::new(object, 3, "string is not UTF-8"))?;
        self.off = match end.checked_add(((len + 3) & !3) - len) {
            Some(v) => v,
            None => return Err(ProtoError::new(object, 3, "truncated string padding")),
        };
        if self.off > self.data.len() {
            return Err(ProtoError::new(object, 3, "truncated string padding"));
        }
        Ok(Some(String::from(s)))
    }

    /// Read one Wayland array and return its bytes (padding excluded).
    pub fn array(&mut self, object: u32) -> PResult<&'a [u8]> {
        let len = self.u32()? as usize;
        if len > MAX_STRING {
            return Err(ProtoError::new(object, 3, "invalid array length"));
        }
        let end = match self.off.checked_add(len) {
            Some(v) => v,
            None => return Err(ProtoError::new(object, 3, "invalid array length")),
        };
        if end > self.data.len() {
            return Err(ProtoError::new(object, 3, "invalid array length"));
        }
        let raw = &self.data[self.off..end];
        self.off = match end.checked_add(((len + 3) & !3) - len) {
            Some(v) => v,
            None => return Err(ProtoError::new(object, 3, "truncated array padding")),
        };
        if self.off > self.data.len() {
            return Err(ProtoError::new(object, 3, "truncated array padding"));
        }
        Ok(raw)
    }

    pub fn skip_array(&mut self, object: u32) -> PResult<()> {
        self.array(object).map(|_| ())
    }

    pub fn done(&self) -> bool {
        self.off == self.data.len()
    }

    /// Bytes left after the fields decoded so far.  A handler that rejects a
    /// request should report these; "trailing data" without a length is
    /// undiagnosable when the client is a third-party toolkit.
    pub fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.off)
    }
}

pub fn fixed_from_int(v: i32) -> i32 {
    v.saturating_mul(256)
}
