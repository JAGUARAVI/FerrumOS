//! CMOS real-time clock.

use crate::io::{inb, outb};

fn read_cmos(reg: u8) -> u8 {
    unsafe {
        outb(0x70, reg);
        inb(0x71)
    }
}

fn bcd(v: u8) -> u8 {
    (v & 0x0f) + ((v >> 4) * 10)
}

#[derive(Clone, Copy)]
pub struct DateTime {
    pub year: u16,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
    pub weekday: u8,
}

pub fn now() -> Option<DateTime> {
    // Wait for the update-in-progress flag to clear.
    for _ in 0..1_000_000 {
        if read_cmos(0x0a) & 0x80 == 0 {
            break;
        }
    }
    let mut sec = read_cmos(0x00);
    let mut min = read_cmos(0x02);
    let mut hour = read_cmos(0x04);
    let mut day = read_cmos(0x07);
    let mut month = read_cmos(0x08);
    let mut year = read_cmos(0x09);
    let weekday = read_cmos(0x06);
    let reg_b = read_cmos(0x0b);
    if reg_b & 0x04 == 0 {
        sec = bcd(sec);
        min = bcd(min);
        hour = bcd(hour & 0x7f) | (hour & 0x80);
        day = bcd(day);
        month = bcd(month);
        year = bcd(year);
    }
    if reg_b & 0x02 == 0 && hour & 0x80 != 0 {
        hour = ((hour & 0x7f) + 12) % 24;
    }
    Some(DateTime {
        year: 2000 + year as u16,
        month,
        day,
        hour: hour & 0x7f,
        minute: min,
        second: sec,
        weekday,
    })
}

pub fn format(out: &mut [u8]) -> usize {
    let Some(t) = now() else {
        let s = b"RTC unavailable\n";
        out[..s.len()].copy_from_slice(s);
        return s.len();
    };
    let s = format_args!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}\n",
        t.year, t.month, t.day, t.hour, t.minute, t.second
    );
    let mut w = SliceWriter { buf: out, pos: 0 };
    use core::fmt::Write;
    let _ = w.write_fmt(s);
    w.pos
}

struct SliceWriter<'a> {
    buf: &'a mut [u8],
    pos: usize,
}

impl core::fmt::Write for SliceWriter<'_> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let n = s.len().min(self.buf.len() - self.pos);
        self.buf[self.pos..self.pos + n].copy_from_slice(&s.as_bytes()[..n]);
        self.pos += n;
        Ok(())
    }
}
