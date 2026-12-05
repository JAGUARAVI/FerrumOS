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
pub const ENOEXEC: c_int = -8;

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

/// Encode a uid the way the D-Bus `EXTERNAL` mechanism requires: the
/// hexadecimal form of the ASCII decimal representation ("0" -> "30").
pub fn hex_uid(uid: u32) -> alloc::string::String {
    let digits = b"0123456789abcdef";
    let mut dec = [0u8; 10];
    let mut n = 0usize;
    let mut v = uid;
    if v == 0 {
        dec[0] = b'0';
        n = 1;
    } else {
        while v > 0 {
            dec[n] = b'0' + (v % 10) as u8;
            v /= 10;
            n += 1;
        }
    }
    let mut s = alloc::string::String::new();
    for i in 0..n {
        let b = dec[n - 1 - i];
        s.push(digits[(b >> 4) as usize] as char);
        s.push(digits[(b & 0xf) as usize] as char);
    }
    s
}

/// Decode the `EXTERNAL` initial response: hex bytes that spell a decimal
/// uid.  This is not a hex integer ("30" is uid 0, not 48).
pub fn decode_external_uid(s: &[u8]) -> Option<u32> {
    if s.is_empty() || s.len() > 20 || s.len() % 2 != 0 {
        return None;
    }
    let mut v: u32 = 0;
    let mut digits = 0usize;
    let mut i = 0usize;
    while i < s.len() {
        let hi = hex_nibble(s[i])?;
        let lo = hex_nibble(s[i + 1])?;
        let b = (hi << 4) | lo;
        if !b.is_ascii_digit() {
            return None;
        }
        if digits == 10 {
            return None;
        }
        v = v.checked_mul(10)?.checked_add((b - b'0') as u32)?;
        digits += 1;
        i += 2;
    }
    if digits == 0 {
        None
    } else {
        Some(v)
    }
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub fn parse_hex_u32(s: &[u8]) -> Option<u32> {
    if s.is_empty() || s.len() > 8 {
        return None;
    }
    let mut v: u32 = 0;
    for &b in s {
        let d = hex_nibble(b)? as u32;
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

// ---- native peer credentials ---------------------------------------------

pub const SYS_PEERCRED: usize = 101;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct PeerCred {
    pub version: u32,
    pub size: u32,
    pub pid: u32,
    pub uid: u32,
    pub gid: u32,
    pub flags: u32,
    pub audit_id: u64,
    pub principal_id: u32,
    pub reserved: u32,
    pub reserved2: [u64; 3],
}

/// Kernel-reported identity of the process at the other end of a native
/// AF_UNIX stream.  Returns `None` when the descriptor is not a connected
/// socket or the kernel predates `SYS_PEERCRED`.
pub fn peercred(fd: i32) -> Option<PeerCred> {
    let mut out = PeerCred {
        version: 1,
        size: core::mem::size_of::<PeerCred>() as u32,
        ..PeerCred::default()
    };
    let r = unsafe {
        crate::syscall3(
            SYS_PEERCRED,
            fd as usize,
            &mut out as *mut PeerCred as usize,
            core::mem::size_of::<PeerCred>(),
        )
    };
    if r == 0 && out.version == 1 {
        Some(out)
    } else {
        None
    }
}

// ---- service activation ---------------------------------------------------

#[repr(C)]
struct SpawnString {
    ptr: u64,
    len: u64,
}

#[repr(C)]
struct SpawnReq {
    path_ptr: u64,
    path_len: u64,
    argv_ptr: u64,
    argc: u64,
    envp_ptr: u64,
    envc: u64,
    stdin_fd: i32,
    stdout_fd: i32,
    stderr_fd: i32,
    flags: u32,
}

const SYS_SPAWN_EX: usize = 55;

/// Spawn a native ELF with an explicit argv and environment.  This is the
/// same `SYS_SPAWN_EX` request the shell uses; stdio is inherited.  Returns
/// the child pid or a negative errno.
pub fn spawn_env(path: &str, argv: &[&str], env: &[&str]) -> Result<i32, i32> {
    if argv.len() > 64 || env.len() > 64 || path.is_empty() {
        return Err(EINVAL);
    }
    let argv_bytes: Vec<Vec<u8>> = argv.iter().map(|s| s.as_bytes().to_vec()).collect();
    let env_bytes: Vec<Vec<u8>> = env.iter().map(|s| s.as_bytes().to_vec()).collect();
    let mut av: Vec<SpawnString> = Vec::with_capacity(argv_bytes.len());
    for s in &argv_bytes {
        av.push(SpawnString {
            ptr: s.as_ptr() as u64,
            len: s.len() as u64,
        });
    }
    let mut ev: Vec<SpawnString> = Vec::with_capacity(env_bytes.len());
    for s in &env_bytes {
        ev.push(SpawnString {
            ptr: s.as_ptr() as u64,
            len: s.len() as u64,
        });
    }
    let req = SpawnReq {
        path_ptr: path.as_ptr() as u64,
        path_len: path.len() as u64,
        argv_ptr: av.as_ptr() as u64,
        argc: av.len() as u64,
        envp_ptr: ev.as_ptr() as u64,
        envc: ev.len() as u64,
        stdin_fd: -1,
        stdout_fd: -1,
        stderr_fd: -1,
        flags: 0,
    };
    let r = unsafe { crate::syscall1(SYS_SPAWN_EX, &req as *const SpawnReq as usize) };
    if r >= 0 {
        return Ok(r as i32);
    }
    let err = r as i32;
    // A non-native (Linux-ABI) image cannot be loaded by the native spawn
    // path.  A real desktop service is usually a dynamic glibc/GDBus
    // executable, so fall back to the kernel's Linux spawn when the native
    // loader rejects the file.  Only ENOEXEC/ENOENT trigger the fallback: a
    // genuine native spawn failure (ENOMEM, EINVAL) is reported unchanged.
    if err != ENOEXEC && err != ENOENT {
        return Err(err);
    }
    let mut av_exec: Vec<crate::ExecString> = Vec::with_capacity(argv.len());
    for a in argv {
        av_exec.push(crate::ExecString {
            ptr: a.as_bytes().as_ptr() as usize,
            len: a.len(),
        });
    }
    let mut ev_exec: Vec<crate::ExecString> = Vec::with_capacity(env.len());
    for e in env {
        ev_exec.push(crate::ExecString {
            ptr: e.as_bytes().as_ptr() as usize,
            len: e.len(),
        });
    }
    let lr = crate::spawn_linux(
        path.as_bytes(),
        &av_exec,
        &ev_exec,
        -1,
        -1,
        -1,
    );
    if lr < 0 {
        Err(err)
    } else {
        Ok(lr as i32)
    }
}

/// Read one bounded file from the native VFS.  `max` caps the result; a
/// larger file is an error rather than a silent truncation.
pub fn read_file(path: &[u8], max: usize) -> Result<Vec<u8>, i32> {
    let fd = crate::open(path, crate::O_RDONLY | crate::O_CLOEXEC);
    if fd < 0 {
        return Err(fd as i32);
    }
    let fd = fd as usize;
    let mut out: Vec<u8> = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = crate::read(fd, &mut buf);
        if n < 0 {
            let e = n as i32;
            let _ = crate::close(fd);
            return Err(e);
        }
        if n == 0 {
            break;
        }
        let n = n as usize;
        if out.len() + n > max {
            let _ = crate::close(fd);
            return Err(EINVAL);
        }
        out.extend_from_slice(&buf[..n]);
    }
    let _ = crate::close(fd);
    Ok(out)
}

/// List the regular-file names in a directory.  Missing directories yield an
/// empty list so optional activation directories need no special-casing.
pub fn list_files(path: &[u8], max: usize) -> Vec<Vec<u8>> {
    let mut ents = [crate::Dirent::zeroed(); 16];
    let n = crate::readdir(path, &mut ents);
    if n <= 0 {
        return Vec::new();
    }
    let n = (n as usize).min(ents.len());
    let mut out = Vec::new();
    for e in ents.iter().take(n) {
        let name = e.name_bytes();
        if name.is_empty() || name == b"." || name == b".." {
            continue;
        }
        if out.len() >= max {
            break;
        }
        out.push(name.to_vec());
    }
    out
}
