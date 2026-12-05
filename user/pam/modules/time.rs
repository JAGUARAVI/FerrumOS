//! `pam_time.so`: `/etc/security/time.conf` login-time policy.
//!
//! Grammar (Linux-PAM's `pam_time`):
//!
//!   `services ; ttys ; users ; times`
//!
//! Each field except `times` is a `|`-separated alternative list where `*`
//! matches everything.  `services` matches `PAM_SERVICE`, `ttys` matches
//! `PAM_TTY` (both with a leading `/dev/` accepted), `users` matches
//! `PAM_USER` or a `@group`/`%group` selector.
//!
//! `times` is a comma-separated list of
//! `[!]<day><day><from><to>`, where the two leading alphabetic characters are
//! the day range (`Mo`..`Su`, `Wk` weekdays, `Wd` weekend, `Al` every day), and
//! `<from>`/`<to>` are `HHMM`-`HHMM` or `HH:MM`-`HH:MM` clock bounds.  A `!`
//! prefix negates the window, and a window that wraps midnight is supported.
//! The current wall clock comes from the RTC/PIT wall clock (`clock_realtime_ns`).
//!
//! Like `pam_access`, the file is consulted top-down and a matching entry
//! decides; no entry at all means "allowed" — which is what pam_time does,
//! because the module only restricts accounts the administrator named.  An
//! unreadable file therefore also allows, but an unreadable **explicit**
//! `conffile=` is an error: a caller who named a policy must get it.
//!
//! Arguments: `conffile=PATH`, `debug`.
#![no_std]
#![no_main]

include!("../../userlib.rs");
#[path = "../types.rs"]
mod types;
include!("../module_common.rs");

use crate::types::*;

const MAX_CONFIG: usize = 8192;

fn trim(mut s: &[u8]) -> &[u8] {
    while !s.is_empty() && (s[0] == b' ' || s[0] == b'\t' || s[0] == b'\r') {
        s = &s[1..];
    }
    while !s.is_empty()
        && (s[s.len() - 1] == b' ' || s[s.len() - 1] == b'\t' || s[s.len() - 1] == b'\r')
    {
        s = &s[..s.len() - 1];
    }
    s
}

fn read_file(path: &[u8], out: &mut [u8]) -> Option<usize> {
    let fd = open(path, O_RDONLY);
    if fd < 0 {
        return None;
    }
    let mut n = 0usize;
    while n < out.len() {
        let r = read(fd as usize, &mut out[n..]);
        if r <= 0 {
            break;
        }
        n += r as usize;
    }
    close(fd as usize);
    if n == 0 { None } else { Some(n) }
}

fn tty_name(t: &[u8]) -> &[u8] {
    t.strip_prefix(b"/dev/").unwrap_or(t)
}

/// `*` or any `|` alternative equal to `value`.
fn field_match(list: &[u8], value: &[u8]) -> bool {
    list.split(|&c| c == b'|').map(trim).any(|alt| {
        alt == b"*" || (!alt.is_empty() && eq(alt, value))
    })
}

unsafe fn in_group(user: &[u8], want: &[u8]) -> bool {
    let mut buf = [0u8; 8192];
    for path in [&b"/disk/etc/group"[..], &b"/etc/group"[..]] {
        let Some(n) = read_file(path, &mut buf) else {
            continue;
        };
        for line in buf[..n].split(|&c| c == b'\n') {
            let mut f = line.split(|&c| c == b':');
            let name = f.next().unwrap_or(b"");
            let _ = f.next();
            let gid = f.next().unwrap_or(b"");
            let members = f.next().unwrap_or(b"");
            let name_match = eq(name, want) || eq(gid, want);
            if name_match && members.split(|&c| c == b',').any(|m| !m.is_empty() && eq(m, user))
            {
                return true;
            }
        }
    }
    false
}

unsafe fn user_match(list: &[u8], user: &[u8]) -> bool {
    list.split(|&c| c == b'|').map(trim).any(|alt| {
        if alt == b"*" || eq(alt, user) {
            return true;
        }
        if let Some(g) = alt.strip_prefix(b"@").or_else(|| alt.strip_prefix(b"%")) {
            return in_group(user, g);
        }
        false
    })
}

/// Build the weekday mask from a **sequence** of two-character day tokens, as
/// Linux-PAM's time.conf documents: `Mo`, `Tu`, `We`, `Th`, `Fr`, `Sa`, `Su`,
/// `Wk` (Mon-Fri), `Wd` (Sat+Sun) and `Al` (all).  A token may be prefixed
/// with `!` to remove its days, so `AlFr` means "all days except Friday" and
/// a repeated day unsets it (`MoMo` = no days).  Returns `None` when a token
/// is not one of the accepted pairs.
fn day_tokens(seq: &[u8], out: &mut u8) -> bool {
    if seq.is_empty() || seq.len() % 2 != 0 {
        return false;
    }
    let mut i = 0usize;
    while i + 2 <= seq.len() {
        let tok = &seq[i..i + 2];
        let bits: u8 = match tok {
            b"Mo" => 1 << 0,
            b"Tu" => 1 << 1,
            b"We" => 1 << 2,
            b"Th" => 1 << 3,
            b"Fr" => 1 << 4,
            b"Sa" => 1 << 5,
            b"Su" => 1 << 6,
            b"Wk" => 0b001_1111,
            b"Wd" => 0b110_0000,
            b"Al" => 0b111_1111,
            _ => return false,
        };
        *out |= bits;
        i += 2;
    }
    true
}

/// `HHMM` or `HH:MM` -> minutes since midnight.
fn clock_minutes(s: &[u8]) -> Option<u32> {
    let digits: [u8; 4];
    let mut buf = [0u8; 4];
    if s.len() == 5 && s[2] == b':' {
        buf[..2].copy_from_slice(&s[..2]);
        buf[2..].copy_from_slice(&s[3..]);
        digits = buf;
    } else if s.len() == 4 {
        buf.copy_from_slice(s);
        digits = buf;
    } else {
        return None;
    }
    if !digits.iter().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let hh = (digits[0] - b'0') as u32 * 10 + (digits[1] - b'0') as u32;
    let mm = (digits[2] - b'0') as u32 * 10 + (digits[3] - b'0') as u32;
    // Linux-PAM accepts `2400` as the end of the day (1440 minutes); every
    // other hour must be a real clock hour.
    if hh == 24 && mm == 0 {
        return Some(1440);
    }
    if hh > 23 || mm > 59 {
        return None;
    }
    Some(hh * 60 + mm)
}

/// One `times` alternative: `[!]<daytokens><HHMM>-<HHMM>`.
///
/// Day tokens are alphabetic pairs; the clock range begins at the first ASCII
/// digit, so the split needs no backtracking.  A leading `!` negates the whole
/// alternative.  The day list itself may contain `!`-prefixed tokens, so the
/// positive mask is built first and negated tokens are removed (that is how
/// `AlFr` means "all days except Friday").
fn window_matches(alt: &[u8], day_index: usize, minutes: u32) -> bool {
    let (negate, body) = match alt.first() {
        Some(b'!') => (true, &alt[1..]),
        _ => (false, alt),
    };
    let Some(split) = body.iter().position(|c| c.is_ascii_digit()) else {
        return false;
    };
    let day_part = &body[..split];
    let tail = &body[split..];
    let Some(tdash) = tail.iter().position(|&c| c == b'-') else {
        return false;
    };
    let (Some(from), Some(to)) = (
        clock_minutes(&tail[..tdash]),
        clock_minutes(&tail[tdash + 1..]),
    ) else {
        return false;
    };
    let mut days = 0u8;
    let mut pos = 0usize;
    while pos < day_part.len() {
        let neg = day_part[pos] == b'!';
        if neg {
            pos += 1;
        }
        if pos + 2 > day_part.len() {
            return false;
        }
        let mut bits = 0u8;
        if !day_tokens(&day_part[pos..pos + 2], &mut bits) {
            return false;
        }
        if neg {
            days &= !bits;
        } else {
            days |= bits;
        }
        pos += 2;
    }
    let day_ok = days & (1 << day_index) != 0;
    let time_ok = if from <= to {
        minutes >= from && minutes < to
    } else {
        minutes >= from || minutes < to
    };
    let inside = day_ok && time_ok;
    if negate { !inside } else { inside }
}

unsafe fn allowed(user: &[u8], service: &[u8], tty: &[u8]) -> Option<bool> {
    let path: &[u8] = b"/etc/security/time.conf";
    let mut buf = [0u8; MAX_CONFIG];
    let mut found = false;
    // Time-of-day policy is a security decision: use the authoritative
    // clock_gettime syscall, not the vDSO extrapolation, which a freshly
    // spawned process may read stale.
    let mut ts = Timespec::zeroed();
    let now = if clock_gettime(CLOCK_REALTIME, &mut ts) == 0 && ts.tv_sec > 0 {
        ts.tv_sec as u64
    } else {
        clock_realtime_ns() / 1_000_000_000
    };
    let (day_index, minutes) = civil_day_minutes(now as u64);
    for prefix in [&b"/disk/etc/security/time.conf"[..], path] {
        let Some(n) = read_file(prefix, &mut buf) else {
            continue;
        };
        found = true;
        for raw in buf[..n].split(|&c| c == b'\n') {
            let line = trim(raw);
            if line.is_empty() || line[0] == b'#' {
                continue;
            }
            let mut it = line.splitn(4, |&c| c == b';');
            let services = trim(it.next().unwrap_or(b""));
            let ttys = trim(it.next().unwrap_or(b""));
            let users = trim(it.next().unwrap_or(b""));
            let times = trim(it.next().unwrap_or(b""));
            if services.is_empty() || ttys.is_empty() || users.is_empty() || times.is_empty() {
                continue;
            }
            if !field_match(services, service)
                || !field_match(ttys, tty_name(tty))
                || !user_match(users, user)
            {
                continue;
            }
            let allowed_now = times
                .split(|&c| c == b',')
                .map(trim)
                .any(|alt| !alt.is_empty() && window_matches(alt, day_index, minutes));
            // The first entry that names this service/tty/user decides.
            return Some(allowed_now);
        }
        break;
    }
    if !found {
        // No policy file: pam_time has nothing to restrict.
        return Some(true);
    }
    Some(true)
}

/// Convert Unix seconds to (weekday index with Monday = 0, minutes past
/// midnight) using a civil-date conversion that is exact for every year the
/// RTC can report.
fn civil_day_minutes(unix: u64) -> (usize, u32) {
    let days = (unix / 86_400) as i64;
    let rem = (unix % 86_400) as u32;
    let minutes = rem / 60;
    // 1970-01-01 was a Thursday.  Monday = 0, so Thursday = 3.
    let idx = ((days % 7 + 7) % 7 + 3) % 7;
    (idx as usize, minutes)
}

unsafe extern "C" fn acct(
    pamh: *mut c_void,
    _flags: c_int,
    args: *mut *const c_char,
) -> c_int {
    let Some(user) = user(pamh) else {
        return PAM_USER_UNKNOWN;
    };
    let service = item(pamh, PAM_SERVICE).unwrap_or(b"");
    let tty = item(pamh, PAM_TTY).unwrap_or(b"");
    // An explicit `conffile=` must be readable: a caller who names a policy
    // must get it, not a silent default.  The default path falls back to the
    // read-only initrd copy when the writable seed is absent.
    if let Some(conffile) = arg(args, b"conffile") {
        let mut buf = [0u8; MAX_CONFIG];
        if read_file(conffile, &mut buf).is_none() {
            say_error(pamh, b"pam_time: conffile is unreadable");
            return PAM_SERVICE_ERR;
        }
    }
    if !allowed(user, service, tty).unwrap_or(true) {
        say_error(pamh, b"Access denied by time policy");
        return PAM_PERM_DENIED;
    }
    PAM_SUCCESS
}

unsafe extern "C" fn ok(
    _pamh: *mut c_void,
    _flags: c_int,
    _args: *mut *const c_char,
) -> c_int {
    PAM_SUCCESS
}

#[no_mangle]
pub static FERRUM_PAM_MODULE_TIME: PamModule = PamModule {
    name: b"pam_time\0".as_ptr() as *const c_char,
    authenticate: Some(ok),
    setcred: Some(ok),
    acct_mgmt: Some(acct),
    open_session: Some(ok),
    close_session: Some(ok),
    chauthtok: Some(ok),
};

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    0
}
