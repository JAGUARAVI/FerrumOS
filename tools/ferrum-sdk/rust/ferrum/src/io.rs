//! `print!`/`println!`/`eprintln!` and fd-level I/O.
//!
//! Output is unbuffered: every macro invocation is one or more `write`
//! syscalls.  That is deliberate for M1 — the console is a serial port and a
//! panic must not lose buffered bytes.

use core::fmt::{self, Write};

use crate::abi;

/// A `core::fmt::Write` sink over one native descriptor.
pub struct FdWriter(pub usize);

impl Write for FdWriter {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let mut rest = s.as_bytes();
        while !rest.is_empty() {
            let n = unsafe {
                abi::syscall3(abi::SYS_WRITE, self.0, rest.as_ptr() as usize, rest.len())
            };
            if n == abi::EINTR {
                continue;
            }
            if n <= 0 {
                return Err(fmt::Error);
            }
            rest = &rest[n as usize..];
        }
        Ok(())
    }
}

pub fn print_fmt(args: fmt::Arguments<'_>) {
    let _ = FdWriter(1).write_fmt(args);
}

pub fn eprint_fmt(args: fmt::Arguments<'_>) {
    let _ = FdWriter(2).write_fmt(args);
}

/// Write raw bytes to a descriptor, retrying on EINTR.
pub fn write_all(fd: usize, mut buf: &[u8]) -> Result<usize, isize> {
    let mut total = 0usize;
    while !buf.is_empty() {
        let n = unsafe { abi::syscall3(abi::SYS_WRITE, fd, buf.as_ptr() as usize, buf.len()) };
        if n == abi::EINTR {
            continue;
        }
        if n < 0 {
            return Err(n);
        }
        if n == 0 {
            break;
        }
        let n = n as usize;
        total += n;
        buf = &buf[n..];
    }
    Ok(total)
}

/// Read up to `buf.len()` bytes.  Returns the count (0 at end of file) or the
/// native error.
pub fn read(fd: usize, buf: &mut [u8]) -> Result<usize, isize> {
    let n = unsafe { abi::syscall3(abi::SYS_READ, fd, buf.as_mut_ptr() as usize, buf.len()) };
    if n < 0 {
        Err(n)
    } else {
        Ok(n as usize)
    }
}

pub fn write(fd: usize, buf: &[u8]) -> Result<usize, isize> {
    let n = unsafe { abi::syscall3(abi::SYS_WRITE, fd, buf.as_ptr() as usize, buf.len()) };
    if n < 0 {
        Err(n)
    } else {
        Ok(n as usize)
    }
}

#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => { $crate::io::print_fmt(format_args!($($arg)*)) };
}

#[macro_export]
macro_rules! println {
    () => { $crate::io::print_fmt(format_args!("\n")) };
    ($($arg:tt)*) => { $crate::io::print_fmt(format_args!("{}\n", format_args!($($arg)*))) };
}

#[macro_export]
macro_rules! eprint {
    ($($arg:tt)*) => { $crate::io::eprint_fmt(format_args!($($arg)*)) };
}

#[macro_export]
macro_rules! eprintln {
    () => { $crate::io::eprint_fmt(format_args!("\n")) };
    ($($arg:tt)*) => { $crate::io::eprint_fmt(format_args!("{}\n", format_args!($($arg)*))) };
}
