// TLS/browser platform glue: kernel CSPRNG, wall clock and the local trust
// anchor option.  The TLS protocol itself is the vendored rustls stack in
// third_party/tls (pure Rust, no_std); this module never bypasses certificate
// verification.

use crate::fs;
use crate::util::trim;

static mut READY: bool = false;
static mut CA_BUF: [u8; 64 * 1024] = [0; 64 * 1024];

fn random_hook(buf: &mut [u8]) -> bool {
    let mut off = 0usize;
    while off < buf.len() {
        let n = crate::random(&mut buf[off..]);
        if n <= 0 {
            return false;
        }
        off += n as usize;
    }
    true
}

fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u32;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era as i64 * 146_097 + doe as i64 - 719_468
}

fn parse_two(s: &[u8], i: usize) -> Option<u32> {
    if i + 2 > s.len() {
        return None;
    }
    let a = s[i];
    let b = s[i + 1];
    if !a.is_ascii_digit() || !b.is_ascii_digit() {
        return None;
    }
    Some(((a - b'0') as u32) * 10 + (b - b'0') as u32)
}

/// Current UTC Unix seconds from the kernel RTC (`SYS_TIME` returns
/// ``YYYY-MM-DD HH:MM:SS``).  Returns 0 when the clock is unavailable; rustls
/// then fails closed instead of skipping validity checks.
pub fn unix_now() -> u64 {
    let mut buf = [0u8; 64];
    let n = crate::time(&mut buf);
    if n <= 0 {
        return 0;
    }
    let n = (n as usize).min(buf.len());
    let s = trim(&buf[..n]);
    if s.len() < 19 {
        return 0;
    }
    let year = match (parse_two(s, 0), parse_two(s, 2)) {
        (Some(a), Some(b)) => (a * 100 + b) as i32,
        _ => return 0,
    };
    let month = match parse_two(s, 5) {
        Some(v) => v,
        None => return 0,
    };
    let day = match parse_two(s, 8) {
        Some(v) => v,
        None => return 0,
    };
    let hour = match parse_two(s, 11) {
        Some(v) => v,
        None => return 0,
    };
    let minute = match parse_two(s, 14) {
        Some(v) => v,
        None => return 0,
    };
    let second = match parse_two(s, 17) {
        Some(v) => v,
        None => return 0,
    };
    if year < 1970 || month < 1 || month > 12 || day < 1 || day > 31 {
        return 0;
    }
    if hour > 23 || minute > 59 || second > 59 {
        return 0;
    }
    let days = days_from_civil(year, month, day);
    if days < 0 {
        return 0;
    }
    (days as u64) * 86_400 + (hour as u64) * 3_600 + (minute as u64) * 60 + second as u64
}

/// Install the platform hooks.  Must run after the heap is initialised and
/// before any HTTPS request.
pub fn init() -> bool {
    unsafe {
        if READY {
            return true;
        }
        ferrum_tls::set_rng(random_hook);
        ferrum_tls::set_time(unix_now());
        READY = true;
    }
    true
}

pub fn ready() -> bool {
    unsafe { READY }
}

/// Refresh the certificate-verification clock (CMOS/PIT or NTP can move it).
pub fn refresh_clock() {
    ferrum_tls::set_time(unix_now());
}

/// Load one DER trust anchor from the VFS.  This is an explicit local trust
/// store addition (e.g. a private or test CA), not a way to disable
/// verification: chain, hostname and validity checks still apply.
pub fn load_ca(path: &[u8]) -> bool {
    if path.is_empty() {
        return false;
    }
    unsafe {
        let buf = &mut *core::ptr::addr_of_mut!(CA_BUF);
        let n = fs::read_file(path, buf);
        if n <= 0 || n as usize > buf.len() {
            return false;
        }
        ferrum_tls::add_root_der(&buf[..n as usize])
    }
}

pub fn tls_error(e: ferrum_tls::TlsError) -> (u8, [u8; 200], usize) {
    let mut out = [0u8; 200];
    let msg = e.message();
    let n = msg.len().min(out.len() - 1);
    out[..n].copy_from_slice(&msg[..n]);
    (e.kind, out, n)
}
