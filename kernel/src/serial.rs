//! COM1 serial driver. Used as the always-available early console and as a
//! second login channel (the test harness drives the OS through it).

use crate::io::{inb, outb};
use core::fmt::{self, Write};

const PORT: u16 = 0x3f8;

pub struct Serial;

impl Serial {
    pub fn init(&self) {
        unsafe {
            outb(PORT + 1, 0x00); // disable interrupts
            outb(PORT + 3, 0x80); // DLAB
            outb(PORT + 0, 0x01); // divisor 1 = 115200
            outb(PORT + 1, 0x00);
            outb(PORT + 3, 0x03); // 8N1
            outb(PORT + 2, 0xc7); // FIFO enable/clear
            outb(PORT + 4, 0x0b); // DTR, RTS, OUT2
        }
    }

    pub fn write_byte(&self, byte: u8) {
        unsafe {
            for _ in 0..100_000 {
                if inb(PORT + 5) & 0x20 != 0 {
                    break;
                }
            }
            outb(PORT, byte);
        }
    }

    pub fn read_byte(&self) -> Option<u8> {
        unsafe {
            if inb(PORT + 5) & 1 != 0 {
                Some(inb(PORT))
            } else {
                None
            }
        }
    }

    pub fn write_bytes(&self, bytes: &[u8]) {
        for &b in bytes {
            if b == b'\n' {
                self.write_byte(b'\r');
            }
            self.write_byte(b);
        }
    }
}

impl fmt::Write for Serial {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.write_bytes(s.as_bytes());
        Ok(())
    }
}

pub static SERIAL: Serial = Serial;

pub fn init() {
    SERIAL.init();
}

pub fn write_byte(b: u8) {
    SERIAL.write_byte(b);
}

pub fn write_bytes(bytes: &[u8]) {
    SERIAL.write_bytes(bytes);
}

pub fn write_str(s: &str) {
    SERIAL.write_bytes(s.as_bytes());
}

pub fn _print(args: fmt::Arguments) {
    // Early boot is single-threaded; the scheduler does not start until later.
    let mut s = Serial;
    let _ = s.write_fmt(args);
}

#[macro_export]
macro_rules! sprint {
    ($($arg:tt)*) => { $crate::serial::_print(format_args!($($arg)*)) };
}

#[macro_export]
macro_rules! sprintln {
    () => { $crate::serial::write_str("\n") };
    ($($arg:tt)*) => {{
        $crate::serial::_print(format_args!($($arg)*));
        $crate::serial::write_str("\n");
    }};
}
