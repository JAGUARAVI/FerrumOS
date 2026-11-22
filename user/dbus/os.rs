//! Small native syscall layer shared by the D-Bus broker, client and CLI.
//!
//! Everything here uses the native `int 0x80`/`syscall` ABI (`Task.abi == 0`)
//! through `userlib`: AF_UNIX stream sockets, SCM_RIGHTS, memfd, poll.

#![allow(dead_code)]

use alloc::vec::Vec;
use core::ffi::c_int;

use crate::wire::{self, MAX_FDS};

pub const EAGAIN: c_int = -6;
pub const EINTR: c_int = -7;
pub const EINVAL: c_int = -1;
pub const ENOENT: c_int = -3;

pub const POLLIN: i16 = 0x001;
pub const POLLOUT: i16 = 0x004;
pub const POLLERR: i16 = 0x008;
pub const POLLHUP: i16 = 0x010;
pub const POLLNVAL: i16 = 0x020;

pub const SOCK_STREAM: usize = 1;
pub const SOCK_NONBLOCK: usize = 0o4000;
pub const SOCK_CLOEXEC: usize = 0o2000000;

pub fn now_ms() -> u64 {
    crate::uptime()
}

pub fn close(fd: i32) {
    if fd >= 0 {
        let _ = crate::close(fd as usize);
    }
}

pub fn errno_name(e: i32) -> &'static str {
    match e {
        -1 => "EINVAL",
        -2 => "ENOMEM",
        -3 => "ENOENT",
        -4 => "EBADF",
        -5 => "EFAULT",
        -6 => "EAGAIN",
        -7 => "EINTR",
        -9 => "EEXIST",
        -11 => "EAGAIN(linux)",
        -13 => "EACCES",
        -19 => "ENODEV",
        -98 => "EADDRINUSE",
        -111 => "ECONNREFUSED",
        _ => "errno",
    }
}

/// Create a non-blocking AF_UNIX SOCK_STREAM descriptor.
pub fn stream_socket() -> Result<i32, i32> {
    let r = crate::socket(
        crate::AF_UNIX,
        SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC,
        0,
    );
    if r < 0 {
        Err(r as i32)
    } else {
        Ok(r as i32)
    }
}

fn sockaddr(path: &[u8]) -> ([u8; 110], usize) {
    let mut raw = [0u8; 110];
    raw[0..2].copy_from_slice(&(crate::AF_UNIX as u16).to_le_bytes());
    let n = path.len().min(107);
    raw[2..2 + n].copy_from_slice(&path[..n]);
    if n < 108 {
        // NUL terminator is already present in the zeroed array.
    }
    let len = 2 + n + 1;
    (raw, len)
}

pub fn bind_listen(path: &[u8], backlog: u32) -> Result<i32, i32> {
    let fd = stream_socket()?;
    let (sa, len) = sockaddr(path);
    let r = crate::bind(fd as usize, &sa[..len]);
    if r < 0 {
        close(fd);
        return Err(r as i32);
    }
    let r = crate::listen(fd as usize, backlog);
    if r < 0 {
        close(fd);
        return Err(r as i32);
    }
    Ok(fd)
}

pub fn connect(path: &[u8]) -> Result<i32, i32> {
    let fd = stream_socket()?;
    let (sa, len) = sockaddr(path);
    let r = crate::connect_unix(fd as usize, &sa[..len]);
    if r < 0 {
        close(fd);
        return Err(r as i32);
    }
    Ok(fd)
}

pub fn accept(fd: i32) -> Result<Option<i32>, i32> {
    let r = crate::accept(fd as usize, 0, 0);
    if r >= 0 {
        Ok(Some(r as i32))
    } else if r as i32 == EAGAIN || r as i32 == EINTR {
        Ok(None)
    } else {
        Err(r as i32)
    }
}

/// Poll one descriptor.  Returns the revents mask.
pub fn poll1(fd: i32, events: i16, timeout_ms: i64) -> Result<i16, i32> {
    let mut p = [crate::PollFd::new(fd, events)];
    let r = crate::poll(&mut p, timeout_ms);
    if r < 0 {
        Err(r as i32)
    } else {
        Ok(p[0].revents)
    }
}

/// One non-blocking `sendmsg`.  Returns bytes accepted (possibly 0) or errno.
pub fn send_once(fd: i32, data: &[u8], fds: &[i32]) -> Result<usize, i32> {
    if fds.len() > MAX_FDS {
        return Err(EINVAL);
    }
    let mut ctrl = [0u8; 16 + 4 * MAX_FDS];
    let mut ctrl_len = 0usize;
    if !fds.is_empty() {
        ctrl_len = 16 + 4 * fds.len();
        ctrl[0..8].copy_from_slice(&(ctrl_len as u64).to_le_bytes());
        ctrl[8..12].copy_from_slice(&1i32.to_le_bytes());
        ctrl[12..16].copy_from_slice(&1i32.to_le_bytes());
        for (i, f) in fds.iter().enumerate() {
            ctrl[16 + i * 4..20 + i * 4].copy_from_slice(&f.to_le_bytes());
        }
    }
    let mut iov = [crate::IoVec {
        base: data.as_ptr() as usize,
        len: data.len(),
    }];
    let mut hdr = crate::MsgHdr::zeroed();
    hdr.iov = iov.as_mut_ptr() as usize;
    hdr.iovlen = 1;
    hdr.control = ctrl.as_mut_ptr() as usize;
    hdr.controllen = ctrl_len;
    let r = crate::sendmsg(fd as usize, &mut hdr, crate::MSG_DONTWAIT);
    if r < 0 {
        Err(r as i32)
    } else {
        Ok(r as usize)
    }
}

pub fn send_all(fd: i32, data: &[u8], fds: &[i32], deadline_ms: u64) -> Result<(), i32> {
    if data.is_empty() && fds.is_empty() {
        return Ok(());
    }
    let mut off = 0usize;
    let mut sent_fds = false;
    while off < data.len() || (!sent_fds && !fds.is_empty()) {
        let chunk = &data[off..];
        let pass: &[i32] = if sent_fds { &[] } else { fds };
        let mut ctrl = [0u8; 16 + 4 * MAX_FDS];
        let mut ctrl_len = 0usize;
        if !pass.is_empty() {
            if pass.len() > MAX_FDS {
                return Err(EINVAL);
            }
            ctrl_len = 16 + 4 * pass.len();
            ctrl[0..8].copy_from_slice(&(ctrl_len as u64).to_le_bytes());
            ctrl[8..12].copy_from_slice(&1i32.to_le_bytes());
            ctrl[12..16].copy_from_slice(&1i32.to_le_bytes());
            for (i, f) in pass.iter().enumerate() {
                ctrl[16 + i * 4..20 + i * 4].copy_from_slice(&f.to_le_bytes());
            }
        }
        let mut iov = [crate::IoVec {
            base: chunk.as_ptr() as usize,
            len: chunk.len(),
        }];
        let mut hdr = crate::MsgHdr::zeroed();
        hdr.iov = iov.as_mut_ptr() as usize;
        hdr.iovlen = 1;
        hdr.control = ctrl.as_mut_ptr() as usize;
        hdr.controllen = ctrl_len;
        let r = crate::sendmsg(fd as usize, &mut hdr, crate::MSG_DONTWAIT);
        if r < 0 {
            let e = r as i32;
            if e == EAGAIN || e == EINTR {
                if now_ms() >= deadline_ms {
                    return Err(EAGAIN);
                }
                let _ = poll1(fd, POLLOUT, 100);
                continue;
            }
            return Err(e);
        }
        let n = r as usize;
        if n > chunk.len() {
            return Err(EINVAL);
        }
        if n == 0 {
            if chunk.is_empty() && !fds.is_empty() && !sent_fds {
                // A zero-length message that only carries descriptors.
                break;
            }
            return Err(EAGAIN);
        }
        off += n;
        if !pass.is_empty() {
            sent_fds = true;
        }
    }
    Ok(())
}

/// Receive one datagram/stream segment.  Returns data, descriptors and flags.
pub fn recv_segment(fd: i32, buf: &mut [u8]) -> Result<(usize, Vec<i32>, u32), i32> {    let mut ctrl = [0u8; 16 + 4 * MAX_FDS];
    let mut iov = [crate::IoVec {
        base: buf.as_mut_ptr() as usize,
        len: buf.len(),
    }];
    let mut hdr = crate::MsgHdr::zeroed();
    hdr.iov = iov.as_mut_ptr() as usize;
    hdr.iovlen = 1;
    hdr.control = ctrl.as_mut_ptr() as usize;
    hdr.controllen = ctrl.len();
    let r = crate::recvmsg(fd as usize, &mut hdr, crate::MSG_CMSG_CLOEXEC | crate::MSG_DONTWAIT);
    if r < 0 {
        return Err(r as i32);
    }
    let mut fds = Vec::new();
    let mut off = 0usize;
    let clen = hdr.controllen as usize;
    while off + 16 <= clen && off + 16 <= ctrl.len() {
        let cmsg_len = u64::from_le_bytes([
            ctrl[off],
            ctrl[off + 1],
            ctrl[off + 2],
            ctrl[off + 3],
            ctrl[off + 4],
            ctrl[off + 5],
            ctrl[off + 6],
            ctrl[off + 7],
        ]) as usize;
        if cmsg_len < 16 || off + cmsg_len > clen {
            break;
        }
        let level = i32::from_le_bytes([ctrl[off + 8], ctrl[off + 9], ctrl[off + 10], ctrl[off + 11]]);
        let typ = i32::from_le_bytes([ctrl[off + 12], ctrl[off + 13], ctrl[off + 14], ctrl[off + 15]]);
        if level == 1 && typ == 1 {
            let n = (cmsg_len - 16) / 4;
            for k in 0..n {
                if fds.len() >= MAX_FDS {
                    break;
                }
                let pos = off + 16 + k * 4;
                if pos + 4 > clen {
                    break;
                }
                let v = i32::from_le_bytes([ctrl[pos], ctrl[pos + 1], ctrl[pos + 2], ctrl[pos + 3]]);
                fds.push(v);
            }
        }
        off += (cmsg_len + 7) & !7;
    }
    Ok((r as usize, fds, hdr.flags))
}

pub fn write_all_fd(fd: i32, mut data: &[u8]) -> Result<(), i32> {
    while !data.is_empty() {
        let n = crate::write(fd as usize, data);
        if n < 0 {
            let e = n as i32;
            if e == EAGAIN || e == EINTR {
                let _ = poll1(fd, POLLOUT, 5000);
                continue;
            }
            return Err(e);
        }
        if n == 0 {
            return Err(EINVAL);
        }
        data = &data[n as usize..];
    }
    Ok(())
}

pub fn read_all_fd(fd: i32, out: &mut [u8]) -> Result<usize, i32> {
    let mut total = 0usize;
    while total < out.len() {
        let n = crate::read(fd as usize, &mut out[total..]);
        if n < 0 {
            let e = n as i32;
            if e == EAGAIN || e == EINTR {
                let _ = poll1(fd, POLLIN, 5000);
                continue;
            }
            return Err(e);
        }
        if n == 0 {
            break;
        }
        total += n as usize;
    }
    Ok(total)
}

pub fn memfd(name: &[u8], data: &[u8]) -> Result<i32, i32> {
    let r = crate::memfd_create(name, crate::MFD_CLOEXEC);
    if r < 0 {
        return Err(r as i32);
    }
    let fd = r as i32;
    if let Err(e) = write_all_fd(fd, data) {
        close(fd);
        return Err(e);
    }
    // SCM_RIGHTS transfers the open-file description, so rewind before the
    // descriptor is attached to a message; the receiver then reads from 0.
    let r = crate::lseek(fd as usize, 0, crate::SEEK_SET);
    if r < 0 {
        close(fd);
        return Err(r as i32);
    }
    Ok(fd)
}

pub fn memfd_token(token: &[u8]) -> Result<i32, i32> {
    memfd(b"ferrum-dbus", token)
}

pub fn read_token(fd: i32, max: usize) -> Result<Vec<u8>, i32> {
    if max > 4096 {
        return Err(EINVAL);
    }
    let mut out = alloc::vec![0u8; max];
    let n = read_all_fd(fd, &mut out)?;
    out.truncate(n);
    Ok(out)
}

pub fn hex_uid(uid: u32) -> alloc::string::String {
    let digits = b"0123456789abcdef";
    let mut raw = [0u8; 8];
    let mut n = 0usize;
    let mut v = uid;
    if v == 0 {
        raw[0] = b'0';
        n = 1;
    } else {
        while v > 0 {
            raw[n] = digits[(v & 0xf) as usize];
            v >>= 4;
            n += 1;
        }
    }
    let mut s = alloc::string::String::new();
    for i in 0..n {
        s.push(raw[n - 1 - i] as char);
    }
    s
}

pub fn parse_hex_u32(s: &[u8]) -> Option<u32> {
    if s.is_empty() || s.len() > 8 {
        return None;
    }
    let mut v: u32 = 0;
    for &b in s {
        let d = match b {
            b'0'..=b'9' => (b - b'0') as u32,
            b'a'..=b'f' => (b - b'a' + 10) as u32,
            b'A'..=b'F' => (b - b'A' + 10) as u32,
            _ => return None,
        };
        v = v.checked_mul(16)?.checked_add(d)?;
    }
    Some(v)
}

pub fn is_hex32(s: &str) -> bool {
    s.len() == 32 && s.as_bytes().iter().all(|b| b.is_ascii_hexdigit())
}

/// Minimal single-threaded line reader used by auth.  Returns `None` when no
/// complete line is available yet.
pub fn take_line(buf: &mut Vec<u8>) -> Option<Vec<u8>> {
    let mut end = None;
    for i in 0..buf.len() {
        if buf[i] == b'\n' {
            end = Some(i);
            break;
        }
    }
    let end = end?;
    let mut line: Vec<u8> = buf.drain(..=end).collect();
    if line.last() == Some(&b'\n') {
        line.pop();
    }
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    Some(line)
}

pub fn trim_ascii(b: &[u8]) -> &[u8] {
    let mut s = 0;
    let mut e = b.len();
    while s < e && (b[s] == b' ' || b[s] == b'\t') {
        s += 1;
    }
    while e > s && (b[e - 1] == b' ' || b[e - 1] == b'\t') {
        e -= 1;
    }
    &b[s..e]
}

#[allow(dead_code)]
pub fn control_len(n: usize) -> usize {
    wire::control_len(n)
}
