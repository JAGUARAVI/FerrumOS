//! Minimal Wayland wire format: 32-bit object id, u16 opcode, u16 size.
//!
//! No libwayland, no generated protocol code and no third-party crate.  The
//! encoder/decoder below only knows the primitive argument types that the
//! `wl_shm` core uses.  Every length is checked against the caller's bounded
//! buffers before bytes are read.

use std::os::raw::{c_int, c_void};

pub const MAX_MESSAGE: usize = 65532; // size field is u16, multiple of four
pub const MAX_STRING: usize = 4096;
pub const MAX_FDS: usize = 16;

pub const SCM_RIGHTS: c_int = 1;
const SOL_SOCKET: c_int = 1;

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

#[repr(C)]
struct Iovec {
    iov_base: *mut c_void,
    iov_len: usize,
}

#[repr(C)]
struct Msghdr {
    msg_name: *mut c_void,
    msg_namelen: u32,
    msg_iov: *mut Iovec,
    msg_iovlen: usize,
    msg_control: *mut c_void,
    msg_controllen: usize,
    msg_flags: c_int,
}

#[repr(C)]
struct Cmsghdr {
    cmsg_len: usize,
    cmsg_level: c_int,
    cmsg_type: c_int,
}

extern "C" {
    fn sendmsg(fd: c_int, msg: *const Msghdr, flags: c_int) -> isize;
    fn recvmsg(fd: c_int, msg: *mut Msghdr, flags: c_int) -> isize;
    fn __errno_location() -> *mut c_int;
}

const MSG_NOSIGNAL: c_int = 0x4000;
const MSG_DONTWAIT: c_int = 0x40;
const MSG_CMSG_CLOEXEC: c_int = 0x4000_0000;
const EINTR: c_int = 4;
const EAGAIN: c_int = 11;

fn errno() -> c_int {
    unsafe { *__errno_location() }
}

/// Send one message, optionally with `SCM_RIGHTS` descriptors.
///
/// The caller keeps ownership of the descriptor numbers; the kernel duplicates
/// them into the peer's table on success.
pub fn send_msg(fd: c_int, data: &[u8], fds: &[i32]) -> std::io::Result<()> {
    if data.len() < 8 || data.len() > MAX_MESSAGE {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "wayland message size",
        ));
    }
    let mut iov = Iovec {
        iov_base: data.as_ptr() as *mut c_void,
        iov_len: data.len(),
    };
    #[repr(align(8))]
    struct Control([u8; 16 + 4 * MAX_FDS]);
    let mut cbuf = Control([0u8; 16 + 4 * MAX_FDS]);
    let (control, controllen) = if fds.is_empty() {
        (std::ptr::null_mut(), 0usize)
    } else {
        if fds.len() > MAX_FDS {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "too many fds",
            ));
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
        (cbuf.0.as_mut_ptr() as *mut c_void, blen)
    };
    let msg = Msghdr {
        msg_name: std::ptr::null_mut(),
        msg_namelen: 0,
        msg_iov: &mut iov,
        msg_iovlen: 1,
        msg_control: control,
        msg_controllen: controllen,
        msg_flags: 0,
    };
    loop {
        let n = unsafe { sendmsg(fd, &msg, MSG_NOSIGNAL) };
        if n >= 0 {
            if n as usize == data.len() {
                return Ok(());
            }
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "short sendmsg",
            ));
        }
        let e = errno();
        if e == EINTR {
            continue;
        }
        return Err(std::io::Error::from_raw_os_error(e));
    }
}

/// Non-blocking receive of one chunk plus any `SCM_RIGHTS` descriptors.
///
/// `Ok(None)` means EAGAIN; `Ok(Some((0, _)))` means EOF.  Descriptors are
/// returned even when the data chunk is empty (Wayland does not do that, but
/// the kernel allows it and the caller must close them).
pub fn recv_msg(fd: c_int, out: &mut [u8]) -> Result<Option<(usize, Vec<i32>)>, c_int> {
    let mut iov = Iovec {
        iov_base: out.as_mut_ptr() as *mut c_void,
        iov_len: out.len(),
    };
    let mut cbuf = [0u8; 256];
    let mut msg = Msghdr {
        msg_name: std::ptr::null_mut(),
        msg_namelen: 0,
        msg_iov: &mut iov,
        msg_iovlen: 1,
        msg_control: cbuf.as_mut_ptr() as *mut c_void,
        msg_controllen: cbuf.len(),
        msg_flags: 0,
    };
    let n = unsafe {
        recvmsg(
            fd,
            &mut msg,
            MSG_DONTWAIT | MSG_CMSG_CLOEXEC,
        )
    };
    if n < 0 {
        let e = errno();
        if e == EAGAIN || e == EINTR {
            return Ok(None);
        }
        return Err(e);
    }
    let mut fds = Vec::new();
    if msg.msg_controllen > 0 && !msg.msg_control.is_null() {
        let base = msg.msg_control as *const u8;
        let total = msg.msg_controllen.min(cbuf.len());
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
    Ok(Some((n as usize, fds)))
}

pub struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    pub fn new(object: u32, opcode: u16) -> Self {
        let mut w = Writer { buf: vec![0u8; 8] };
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
        (std::mem::take(&mut self.buf), size as u16)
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
        if self.off + 4 > self.data.len() {
            return Err(ProtoError::new(0, 3, "truncated uint"));
        }
        let v = u32::from_le_bytes(self.data[self.off..self.off + 4].try_into().unwrap());
        self.off += 4;
        Ok(v)
    }

    pub fn i32(&mut self) -> PResult<i32> {
        Ok(self.u32()? as i32)
    }

    pub fn string(&mut self, object: u32) -> PResult<String> {
        let len = self.u32()? as usize;
        if len == 0 || len > MAX_STRING || self.off + len > self.data.len() {
            return Err(ProtoError::new(object, 3, "invalid string length"));
        }
        let raw = &self.data[self.off..self.off + len];
        if raw[len - 1] != 0 {
            return Err(ProtoError::new(object, 3, "unterminated string"));
        }
        let s = std::str::from_utf8(&raw[..len - 1])
            .map_err(|_| ProtoError::new(object, 3, "string is not UTF-8"))?;
        self.off += (len + 3) & !3;
        if self.off > self.data.len() {
            return Err(ProtoError::new(object, 3, "truncated string padding"));
        }
        Ok(s.to_string())
    }

    pub fn done(&self) -> bool {
        self.off == self.data.len()
    }
}

pub fn fixed_from_int(v: i32) -> i32 {
    v.saturating_mul(256)
}

