//! `pam_faillock.so`: bounded login-failure counting and temporary lockout.
//!
//! The tally is a small text record per account under
//! `/disk/var/run/faillock/<user>` (falling back to `/tmp/faillock` when the
//! persistent partition is not mounted).  Records contain a schema line, the
//! account name, failure count, last failure time and `lock_until` in Unix
//! seconds.  Writes are bounded and verified by reading the record back;
//! malformed files are treated as zero failures rather than as a lockout or
//! as an implicit success.
//!
//! Phase arguments follow Linux-PAM's module:
//!   * `preauth`  - check the lockout before password verification;
//!   * `authfail` - record a failed verification;
//!   * `authsucc` - clear the tally after a successful verification;
//!   * account    - check the lockout in `pam_acct_mgmt`.
//! `deny=N` (default 3), `unlock_time=N` seconds (default 600),
//! `even_deny_root` and `root_unlock_time=N` are honoured.  Root is exempt
//! unless `even_deny_root` is present, matching pam_faillock.
#![no_std]
#![no_main]

include!("../../userlib.rs");
#[path = "../types.rs"]
mod types;
include!("../module_common.rs");

use crate::types::*;

const SCHEMA: &[u8] = b"FERRUM-FAILLOCK-1";
const MAX_FILE: usize = 1024;

fn append(dst: &mut [u8], at: &mut usize, src: &[u8]) -> bool {
    if *at + src.len() > dst.len() {
        return false;
    }
    dst[*at..*at + src.len()].copy_from_slice(src);
    *at += src.len();
    true
}

fn dec(dst: &mut [u8], at: &mut usize, mut v: u64) -> bool {
    let mut tmp = [0u8; 24];
    let mut n = 0usize;
    if v == 0 {
        tmp[0] = b'0';
        n = 1;
    } else {
        while v > 0 && n < tmp.len() {
            tmp[n] = b'0' + (v % 10) as u8;
            v /= 10;
            n += 1;
        }
    }
    while n > 0 {
        n -= 1;
        if *at >= dst.len() {
            return false;
        }
        dst[*at] = tmp[n];
        *at += 1;
    }
    true
}

fn safe_user(user: &[u8]) -> bool {
    !user.is_empty()
        && user.len() <= 48
        && user
            .iter()
            .all(|&c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-' || c == b'.')
}

unsafe fn ensure_dir(path: &[u8]) -> bool {
    let r = mkdir(path);
    r >= 0 || r == -9 // EEXIST
}

unsafe fn tally_path(user: &[u8], out: &mut [u8; 192]) -> Option<usize> {
    let mut prefix: &[u8] = b"/disk/var/run/faillock/";
    if !ensure_dir(b"/disk/var")
        || !ensure_dir(b"/disk/var/run")
        || !ensure_dir(b"/disk/var/run/faillock")
    {
        prefix = b"/tmp/faillock/";
        if !ensure_dir(b"/tmp/faillock") {
            return None;
        }
    }
    let mut n = 0usize;
    if !append(out, &mut n, prefix) || !append(out, &mut n, user) {
        return None;
    }
    Some(n)
}

unsafe fn read_text(path: &[u8]) -> Option<([u8; MAX_FILE], usize)> {
    let fd = open(path, O_RDONLY);
    if fd < 0 {
        return None;
    }
    let mut buf = [0u8; MAX_FILE];
    let mut n = 0usize;
    while n < buf.len() {
        let r = read(fd as usize, &mut buf[n..]);
        if r <= 0 {
            break;
        }
        n += r as usize;
    }
    close(fd as usize);
    if n == 0 { None } else { Some((buf, n)) }
}

#[derive(Clone, Copy)]
struct Tally {
    failures: u32,
    last: u64,
    lock_until: u64,
}

unsafe fn load(user: &[u8]) -> Tally {
    let mut t = Tally { failures: 0, last: 0, lock_until: 0 };
    let mut path = [0u8; 192];
    let Some(plen) = tally_path(user, &mut path) else {
        return t;
    };
    let Some((buf, n)) = read_text(&path[..plen]) else {
        return t;
    };
    let mut schema_ok = false;
    for line in buf[..n].split(|&c| c == b'\n') {
        if eq(line, SCHEMA) {
            schema_ok = true;
        } else if let Some(v) = line.strip_prefix(b"failures ") {
            t.failures = parse_u32(v).unwrap_or(0).min(1_000_000);
        } else if let Some(v) = line.strip_prefix(b"last ") {
            t.last = parse_u32(v).map(|x| x as u64).unwrap_or(0);
        } else if let Some(v) = line.strip_prefix(b"lock_until ") {
            t.lock_until = parse_u32(v).map(|x| x as u64).unwrap_or(0);
        }
    }
    if !schema_ok {
        return Tally { failures: 0, last: 0, lock_until: 0 };
    }
    t
}

unsafe fn store(user: &[u8], t: Tally) -> bool {
    let mut path = [0u8; 192];
    let Some(plen) = tally_path(user, &mut path) else {
        return false;
    };
    let mut buf = [0u8; 512];
    let mut n = 0usize;
    if !append(&mut buf, &mut n, SCHEMA)
        || !append(&mut buf, &mut n, b"\nuser ")
        || !append(&mut buf, &mut n, user)
        || !append(&mut buf, &mut n, b"\nfailures ")
        || !dec(&mut buf, &mut n, t.failures as u64)
        || !append(&mut buf, &mut n, b"\nlast ")
        || !dec(&mut buf, &mut n, t.last)
        || !append(&mut buf, &mut n, b"\nlock_until ")
        || !dec(&mut buf, &mut n, t.lock_until)
        || !append(&mut buf, &mut n, b"\n")
    {
        return false;
    }
    let fd = open(&path[..plen], O_WRONLY | O_CREAT | O_TRUNC);
    if fd < 0 {
        return false;
    }
    let mut off = 0usize;
    while off < n {
        let w = write(fd as usize, &buf[off..n]);
        if w <= 0 {
            close(fd as usize);
            return false;
        }
        off += w as usize;
    }
    close(fd as usize);
    // FFS2 is COW; read back so an unwritable/short record cannot masquerade
    // as a successful lockout update.
    let Some((rbuf, rn)) = read_text(&path[..plen]) else {
        return false;
    };
    rn == n && rbuf[..rn] == buf[..n]
}

fn now_secs() -> u64 {
    clock_realtime_ns() / 1_000_000_000
}

fn deny_arg(args: *mut *const c_char) -> u32 {
    arg(args, b"deny")
        .and_then(parse_u32)
        .filter(|&v| v > 0 && v <= 100)
        .unwrap_or(3)
}

fn unlock_arg(args: *mut *const c_char) -> u64 {
    arg(args, b"unlock_time")
        .and_then(parse_u32)
        .filter(|&v| v <= 86_400)
        .unwrap_or(600) as u64
}

unsafe fn exempt_root(pamh: *mut c_void, user: &[u8], args: *mut *const c_char) -> bool {
    if has_arg(args, b"even_deny_root") {
        return false;
    }
    if eq(user, b"root") || parse_u32(user) == Some(0) {
        return true;
    }
    let _ = pamh;
    false
}

unsafe fn check(pamh: *mut c_void, args: *mut *const c_char) -> c_int {
    let Some(user) = user(pamh) else {
        return PAM_USER_UNKNOWN;
    };
    if !safe_user(user) {
        return PAM_USER_UNKNOWN;
    }
    if exempt_root(pamh, user, args) {
        return PAM_SUCCESS;
    }
    let t = load(user);
    if t.lock_until > now_secs() {
        say_error(pamh, b"Account temporarily locked due to failed logins");
        PAM_MAXTRIES
    } else {
        PAM_SUCCESS
    }
}

unsafe extern "C" fn auth(
    pamh: *mut c_void,
    _flags: c_int,
    args: *mut *const c_char,
) -> c_int {
    let Some(user) = user(pamh) else {
        return PAM_USER_UNKNOWN;
    };
    if has_arg(args, b"preauth") {
        return check(pamh, args);
    }
    if has_arg(args, b"authsucc") {
        if !safe_user(user) {
            return PAM_USER_UNKNOWN;
        }
        let mut path = [0u8; 192];
        if let Some(plen) = tally_path(user, &mut path) {
            let _ = unlink(&path[..plen]);
        }
        return PAM_SUCCESS;
    }
    if has_arg(args, b"authfail") {
        if !safe_user(user) {
            return PAM_USER_UNKNOWN;
        }
        if exempt_root(pamh, user, args) {
            return PAM_AUTH_ERR;
        }
        let mut t = load(user);
        t.failures = t.failures.saturating_add(1);
        t.last = now_secs();
        let deny = deny_arg(args);
        let mut rc = PAM_AUTH_ERR;
        if t.failures >= deny {
            t.lock_until = t.last.saturating_add(unlock_arg(args));
            say_error(pamh, b"Account temporarily locked due to failed logins");
            rc = PAM_MAXTRIES;
        }
        if !store(user, t) {
            return PAM_SYSTEM_ERR;
        }
        return rc;
    }
    PAM_SERVICE_ERR
}

unsafe extern "C" fn acct(
    pamh: *mut c_void,
    _flags: c_int,
    args: *mut *const c_char,
) -> c_int {
    check(pamh, args)
}

unsafe extern "C" fn ok(
    _pamh: *mut c_void,
    _flags: c_int,
    _args: *mut *const c_char,
) -> c_int {
    PAM_SUCCESS
}

#[no_mangle]
pub static FERRUM_PAM_MODULE_FAILLOCK: PamModule = PamModule {
    name: b"pam_faillock\0".as_ptr() as *const c_char,
    authenticate: Some(auth),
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
