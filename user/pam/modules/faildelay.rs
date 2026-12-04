//! `pam_faildelay.so`: a real failed-authentication delay.
//!
//! Linux-PAM's module sets `PAM_FAIL_DELAY`, and the library sleeps for that
//! many microseconds after a **failed** `pam_authenticate` before returning to
//! the application.  This native implementation does the same thing:
//!
//!   * `pam_faildelay` sets `PAM_FAIL_DELAY` (the standard `usec_t` value) to
//!     the `delay=` argument, `FAIL_DELAY` from `/disk/etc/login.defs` or
//!     `/etc/login.defs`, or nothing at all;
//!   * `libpam`'s `pam_authenticate` sleeps before returning a non-success
//!     status, exactly once per call.
//!
//! Bounds are deliberate: the delay is capped at 5 s so a hostile
//! `login.defs` cannot wedge a login path, and `PAM_FAIL_DELAY` is a `usec_t`
//! (unsigned long) rather than a signed count.
#![no_std]
#![no_main]

include!("../../userlib.rs");
#[path = "../types.rs"]
mod types;
include!("../module_common.rs");

use crate::types::*;

const MAX_DELAY_US: u64 = 5_000_000;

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

fn parse_u64(s: &[u8]) -> Option<u64> {
    if s.is_empty() {
        return None;
    }
    let mut v = 0u64;
    for &b in s {
        if !b.is_ascii_digit() {
            return None;
        }
        v = v.checked_mul(10)?.checked_add((b - b'0') as u64)?;
    }
    Some(v)
}

unsafe fn login_defs_delay() -> Option<u64> {
    let mut buf = [0u8; 8192];
    for path in [&b"/disk/etc/login.defs"[..], &b"/etc/login.defs"[..]] {
        let fd = open(path, O_RDONLY);
        if fd < 0 {
            continue;
        }
        let mut n = 0usize;
        while n < buf.len() {
            let r = read(fd as usize, &mut buf[n..]);
            if r <= 0 {
                break;
            }
            n += r as usize;
        }
        close(fd as usize);
        for line in buf[..n].split(|&c| c == b'\n') {
            let line = trim(line);
            if line.is_empty() || line[0] == b'#' {
                continue;
            }
            let mut f = line.split(|&c| c == b' ' || c == b'\t');
            if f.next().unwrap_or(b"") != b"FAIL_DELAY" {
                continue;
            }
            if let Some(v) = f.find(|s| !s.is_empty()).and_then(parse_u64) {
                return Some(v);
            }
        }
    }
    None
}

unsafe extern "C" fn setcred(
    pamh: *mut c_void,
    _flags: c_int,
    args: *mut *const c_char,
) -> c_int {
    // `delay=` is in seconds, matching Linux-PAM's pam_faildelay; login.defs
    // FAIL_DELAY is also seconds.
    let seconds = arg(args, b"delay")
        .and_then(parse_u64)
        .or_else(|| login_defs_delay())
        .unwrap_or(0);
    let mut usec = seconds.saturating_mul(1_000_000);
    if usec > MAX_DELAY_US {
        usec = MAX_DELAY_US;
    }
    let value: usize = usec as usize;
    let rc = pam_set_item(pamh, PAM_FAIL_DELAY, &value as *const usize as *const c_void);
    if rc != PAM_SUCCESS {
        return rc;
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
pub static FERRUM_PAM_MODULE_FAILDELAY: PamModule = PamModule {
    name: b"pam_faildelay\0".as_ptr() as *const c_char,
    authenticate: Some(setcred),
    setcred: Some(setcred),
    acct_mgmt: Some(ok),
    open_session: Some(ok),
    close_session: Some(ok),
    chauthtok: Some(ok),
};

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    0
}
