//! Process, time and system calls.

use alloc::vec::Vec;

use crate::abi;

pub fn pid() -> u32 {
    unsafe { abi::syscall0(abi::SYS_GETPID) as u32 }
}

pub fn ppid() -> u32 {
    unsafe { abi::syscall0(abi::SYS_GETPPID) as u32 }
}

/// Cooperative yield.
pub fn sched_yield() {
    unsafe {
        abi::syscall0(abi::SYS_YIELD);
    }
}

/// Sleep for at least `ms` milliseconds.
pub fn sleep_ms(ms: u64) {
    unsafe {
        abi::syscall1(abi::SYS_SLEEP, ms as usize);
    }
}

/// Monotonic uptime in milliseconds.
pub fn uptime_ms() -> u64 {
    unsafe { abi::syscall0(abi::SYS_UPTIME) as u64 }
}

/// Realtime or monotonic nanoseconds.  `clock` is
/// [`abi::CLOCK_REALTIME`] or [`abi::CLOCK_MONOTONIC`].
pub fn clock_ns(clock: usize) -> Result<i64, isize> {
    let mut ts = abi::Timespec { tv_sec: 0, tv_nsec: 0 };
    let r = unsafe {
        abi::syscall2(abi::SYS_CLOCK_GETTIME, clock, &mut ts as *mut _ as usize)
    };
    if r < 0 {
        Err(r)
    } else {
        Ok(ts.tv_sec * 1_000_000_000 + ts.tv_nsec)
    }
}

/// Wall-clock seconds since the Unix epoch.
pub fn realtime_secs() -> i64 {
    match clock_ns(abi::CLOCK_REALTIME) {
        Ok(ns) => ns / 1_000_000_000,
        Err(_) => 0,
    }
}

/// Fill `buf` from the kernel CSPRNG.
pub fn random(buf: &mut [u8]) -> Result<(), isize> {
    let r = unsafe { abi::syscall2(abi::SYS_RANDOM, buf.as_mut_ptr() as usize, buf.len()) };
    if r < 0 {
        Err(r)
    } else {
        Ok(())
    }
}

/// `uname`-ish identity string (`FerrumOS 0.1 x86_64`).
pub fn uname() -> alloc::string::String {
    let mut buf = [0u8; 64];
    let r = unsafe { abi::syscall2(abi::SYS_UNAME, buf.as_mut_ptr() as usize, buf.len()) };
    if r <= 0 {
        return alloc::string::String::new();
    }
    let n = r as usize;
    let trimmed = match buf[..n].iter().position(|&b| b == b'\n') {
        Some(i) => &buf[..i],
        None => &buf[..n],
    };
    core::str::from_utf8(trimmed)
        .map(alloc::string::String::from)
        .unwrap_or_default()
}

/// Spawn a native binary by path with no arguments.  Returns the child pid.
pub fn spawn(path: &str) -> Result<u32, isize> {
    let r = unsafe {
        abi::syscall3(
            abi::SYS_SPAWN,
            path.as_ptr() as usize,
            path.len(),
            usize::MAX,
        )
    };
    if r < 0 {
        Err(r)
    } else {
        Ok(r as u32)
    }
}

/// Wait for a child and return its exit code.
pub fn wait(pid: u32) -> Result<i32, isize> {
    let r = unsafe { abi::syscall1(abi::SYS_WAIT, pid as usize) };
    if r < 0 {
        Err(r)
    } else {
        Ok(r as i32)
    }
}

/// Send a signal (0..=64) or the native exit-code form.
pub fn kill(pid: u32, sig: i32) -> Result<(), isize> {
    let r = unsafe { abi::syscall2(abi::SYS_KILL, pid as usize, sig as usize) };
    if r < 0 {
        Err(r)
    } else {
        Ok(())
    }
}

/// Arguments this process was started with.
pub fn args() -> Vec<alloc::string::String> {
    let mut out = Vec::new();
    let argc = crate::ferrum_argc();
    let argv = crate::ferrum_argv();
    if argv.is_null() {
        return out;
    }
    for i in 0..argc {
        let p = unsafe { *argv.add(i) };
        if p.is_null() {
            break;
        }
        let mut n = 0usize;
        unsafe {
            while *p.add(n) != 0 && n < abi::EXEC_MAX_STRING_LEN {
                n += 1;
            }
            let bytes = core::slice::from_raw_parts(p, n);
            if let Ok(s) = core::str::from_utf8(bytes) {
                out.push(alloc::string::String::from(s));
            }
        }
    }
    out
}
