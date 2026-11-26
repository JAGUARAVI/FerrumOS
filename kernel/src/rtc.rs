//! CMOS real-time clock.

use crate::io::{inb, outb};
use core::sync::atomic::{AtomicU64, Ordering};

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

/// Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant).
fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u32;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era as i64 * 146_097 + doe as i64 - 719_468
}

fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (
        (y + if m <= 2 { 1 } else { 0 }) as i32,
        m as u32,
        d as u32,
    )
}

impl DateTime {
    /// Convert a Unix second count to UTC calendar fields.
    pub fn from_unix(secs: u64) -> Self {
        let days = (secs / 86_400) as i64;
        let rem = (secs % 86_400) as u32;
        let (year, month, day) = civil_from_days(days);
        DateTime {
            year: year as u16,
            month: month as u8,
            day: day as u8,
            hour: (rem / 3_600) as u8,
            minute: ((rem % 3_600) / 60) as u8,
            second: (rem % 60) as u8,
            weekday: 0,
        }
    }

    /// Seconds since the Unix epoch, or `None` for an out-of-range date.
    pub fn unix(&self) -> Option<u64> {
        if self.month < 1 || self.month > 12 || self.day < 1 || self.day > 31 {
            return None;
        }
        if self.hour > 23 || self.minute > 59 || self.second > 59 {
            return None;
        }
        let days = days_from_civil(self.year as i32, self.month as u32, self.day as u32);
        let secs = days
            .checked_mul(86_400)?
            .checked_add(self.hour as i64 * 3_600 + self.minute as i64 * 60 + self.second as i64)?;
        if secs < 0 {
            None
        } else {
            Some(secs as u64)
        }
    }
}

// The RTC is read once and advanced with the PIT so a hot `clock_gettime`
// never performs a slow, possibly torn CMOS read.  A later NTP client can
// update the base through `set_unix`.
static BOOT_UNIX: AtomicU64 = AtomicU64::new(0);
static BOOT_MS: AtomicU64 = AtomicU64::new(0);

pub fn unix_seconds() -> u64 {
    unix_ms() / 1000
}

/// The wall-clock second the system booted at, for `/proc/stat`'s `btime`.
///
/// This must be a *fixed* value.  `emit_proc_stat` used to answer
/// `crate::rtc::unix_ms() / 1000`, which is the current time, so `btime`
/// advanced by one every second and any uptime calculation derived as
/// `now - btime` read zero forever.  Linux's `btime` is the boot instant.
/// If the RTC has not been read yet, read it now (which establishes the base)
/// and report that base.
pub fn boot_unix_seconds() -> u64 {
    if BOOT_UNIX.load(Ordering::Relaxed) == 0 {
        // Initialise the base the same way `unix_ms` does, then report it.
        let _ = unix_ms();
    }
    BOOT_UNIX.load(Ordering::Relaxed)
}

pub fn unix_ms() -> u64 {
    let base = BOOT_UNIX.load(Ordering::Relaxed);
    if base == 0 {
        let Some(t) = now() else { return 0 };
        let Some(sec) = t.unix() else { return 0 };
        BOOT_UNIX.store(sec, Ordering::Relaxed);
        BOOT_MS.store(crate::pit::uptime_ms(), Ordering::Relaxed);
        return sec.saturating_mul(1000);
    }
    let now = crate::pit::uptime_ms();
    let boot_ms = BOOT_MS.load(Ordering::Relaxed);
    base.saturating_mul(1000)
        .saturating_add(now.saturating_sub(boot_ms))
}

/// Set the wall clock (used by a future NTP client).  The current uptime
/// becomes the new base so the clock keeps advancing monotonically.
pub fn set_unix(seconds: u64) {
    BOOT_UNIX.store(seconds, Ordering::Relaxed);
    BOOT_MS.store(crate::pit::uptime_ms(), Ordering::Relaxed);
}

pub fn format(out: &mut [u8]) -> usize {
    let secs = unix_seconds();
    let t = if secs != 0 {
        DateTime::from_unix(secs)
    } else {
        let Some(raw) = now() else {
            let s = b"RTC unavailable\n";
            out[..s.len()].copy_from_slice(s);
            return s.len();
        };
        raw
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
