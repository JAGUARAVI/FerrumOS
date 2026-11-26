//! File and path operations over the native VFS calls.
//!
//! This is not `std::fs`: paths are `&str`, there is no `Path` abstraction, no
//! metadata caching, no iterator over recursive walks.  What exists is the
//! native VFS verbatim — read/write/stat/open/close/lseek/mkdir/unlink/rename
//! — with `io::Result`-style `Result<T, isize>` error values (the native
//! negative errno).

use alloc::string::String;
use alloc::vec::Vec;

use crate::abi;

/// A byte buffer read from a file.
pub type Bytes = Vec<u8>;

fn path_ptr(path: &str) -> (usize, usize) {
    (path.as_ptr() as usize, path.len())
}

pub fn open(path: &str, flags: usize) -> Result<usize, isize> {
    let (p, n) = path_ptr(path);
    let r = unsafe { abi::syscall3(abi::SYS_OPEN, p, n, flags) };
    if r < 0 {
        Err(r)
    } else {
        Ok(r as usize)
    }
}

pub fn close(fd: usize) -> Result<(), isize> {
    let r = unsafe { abi::syscall1(abi::SYS_CLOSE, fd) };
    if r < 0 {
        Err(r)
    } else {
        Ok(())
    }
}

pub fn lseek(fd: usize, offset: i64, whence: usize) -> Result<u64, isize> {
    let r = unsafe { abi::syscall3(abi::SYS_LSEEK, fd, offset as usize, whence) };
    if r < 0 {
        Err(r)
    } else {
        Ok(r as u64)
    }
}

pub fn fstat(fd: usize) -> Result<abi::FsStat, isize> {
    let mut st = abi::FsStat::zeroed();
    let r = unsafe { abi::syscall2(abi::SYS_FSTAT, fd, &mut st as *mut _ as usize) };
    if r < 0 {
        Err(r)
    } else {
        Ok(st)
    }
}

pub fn stat(path: &str) -> Result<abi::FsStat, isize> {
    let mut st = abi::FsStat::zeroed();
    let (p, n) = path_ptr(path);
    let r = unsafe { abi::syscall3(abi::SYS_STAT, p, n, &mut st as *mut _ as usize) };
    if r < 0 {
        Err(r)
    } else {
        Ok(st)
    }
}

/// Extended metadata (mode/uid/gid/nlink/times) via SYS_STAT_META.
pub fn stat_meta(path: &str) -> Result<abi::FsMeta, isize> {
    let mut meta = abi::FsMeta::zeroed();
    let (p, n) = path_ptr(path);
    let r = unsafe { abi::syscall3(abi::SYS_STAT_META, p, n, &mut meta as *mut _ as usize) };
    if r < 0 {
        Err(r)
    } else {
        Ok(meta)
    }
}

/// Read a whole file into memory.  Bounded by `limit` bytes (default 16 MiB,
/// the kernel's own image read bound) so a runaway file cannot exhaust the
/// heap.
pub fn read_file(path: &str) -> Result<Bytes, isize> {
    read_file_limit(path, 16 * 1024 * 1024)
}

pub fn read_file_limit(path: &str, limit: usize) -> Result<Bytes, isize> {
    let fd = open(path, abi::O_RDONLY)?;
    let st = match fstat(fd) {
        Ok(s) => s,
        Err(e) => {
            let _ = close(fd);
            return Err(e);
        }
    };
    let mut out: Vec<u8> = Vec::new();
    let cap = (st.size as usize).min(limit);
    if out.try_reserve_exact(cap).is_err() {
        let _ = close(fd);
        return Err(abi::ENOMEM);
    }
    let mut chunk = [0u8; 4096];
    loop {
        let n = match crate::io::read(fd, &mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                let _ = close(fd);
                return Err(e);
            }
        };
        if out.len() + n > limit {
            let _ = close(fd);
            return Err(abi::EINVAL);
        }
        out.extend_from_slice(&chunk[..n]);
    }
    let _ = close(fd);
    Ok(out)
}

/// Write `data` to `path`, creating/truncating it.
pub fn write_file(path: &str, data: &[u8]) -> Result<(), isize> {
    let fd = open(path, abi::O_WRONLY | abi::O_CREAT | abi::O_TRUNC)?;
    let r = crate::io::write_all(fd, data);
    let _ = close(fd);
    r.map(|_| ())
}

pub fn mkdir(path: &str) -> Result<(), isize> {
    let (p, n) = path_ptr(path);
    let r = unsafe { abi::syscall2(abi::SYS_MKDIR, p, n) };
    if r < 0 {
        Err(r)
    } else {
        Ok(())
    }
}

pub fn rmdir(path: &str) -> Result<(), isize> {
    let (p, n) = path_ptr(path);
    let r = unsafe { abi::syscall2(abi::SYS_RMDIR, p, n) };
    if r < 0 {
        Err(r)
    } else {
        Ok(())
    }
}

pub fn unlink(path: &str) -> Result<(), isize> {
    let (p, n) = path_ptr(path);
    let r = unsafe { abi::syscall2(abi::SYS_UNLINK, p, n) };
    if r < 0 {
        Err(r)
    } else {
        Ok(())
    }
}

pub fn rename(old: &str, new: &str) -> Result<(), isize> {
    let (op, on) = path_ptr(old);
    let (np, nn) = path_ptr(new);
    let r = unsafe { abi::syscall4(abi::SYS_RENAME, op, on, np, nn) };
    if r < 0 {
        Err(r)
    } else {
        Ok(())
    }
}

pub fn chmod(path: &str, mode: u32) -> Result<(), isize> {
    let (p, n) = path_ptr(path);
    let r = unsafe { abi::syscall3(abi::SYS_CHMOD, p, n, mode as usize) };
    if r < 0 {
        Err(r)
    } else {
        Ok(())
    }
}

/// List a directory.  The kernel fills at most 4096 entries per call and this
/// helper returns one 64-entry batch (there is no cursor in the native ABI, so
/// a directory larger than the batch is reported short; 64 covers the stock
/// `/bin`, which is what SDK programs list in practice).  A v2 `Dirent` is 272
/// bytes, so the batch is 17 KiB of the caller's stack.
pub fn read_dir(path: &str) -> Result<Vec<(String, bool, u64)>, isize> {
    let mut entries = [abi::Dirent::zeroed(); 64];
    let (p, n) = path_ptr(path);
    let r = unsafe {
        abi::syscall4(
            abi::SYS_READDIR,
            p,
            n,
            entries.as_mut_ptr() as usize,
            entries.len() | abi::READDIR_V2,
        )
    };
    if r < 0 {
        return Err(r);
    }
    let count = r as usize;
    let mut out = Vec::new();
    if out.try_reserve_exact(count).is_err() {
        return Err(abi::ENOMEM);
    }
    for e in &entries[..count] {
        let name = match core::str::from_utf8(e.name_bytes()) {
            Ok(s) => s,
            Err(_) => continue,
        };
        out.push((String::from(name), e.is_dir(), e.size));
    }
    Ok(out)
}
