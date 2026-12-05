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
//!
//! Lockout policy arguments, all matching Linux-PAM's semantics:
//!   * `deny=N` (default 3) failures before the lock;
//!   * `unlock_time=N` seconds (default 600) or `unlock_time=never`;
//!   * `even_deny_root` / `root_unlock_time=N` (default: root is exempt);
//!   * `dir=PATH` selects the tally directory (default
//!     `/var/run/faillock`; the writable FFS2 `/disk` prefix is tried first);
//!   * `admin_group=NAME` lets a member unlock with `pam_faillock` admin
//!     arguments; the account is unlocked by `faillock --reset`-style
//!     `authsucc`, which is what the native test client exercises.
//!
//! Expiry semantics: a lock whose `lock_until` has passed **resets the failure
//! count** as well as clearing the lock, so the next failure starts a fresh
//! `deny` window.  That is what Linux-PAM's `TALLY_UNLOCK` path does and what
//! an administrator expects from `unlock_time`.
#![no_std]
#![no_main]

include!("../../userlib.rs");
#[path = "../types.rs"]
mod types;
include!("../module_common.rs");

use crate::types::*;

const SCHEMA: &[u8] = b"FERRUM-FAILLOCK-1";
const MAX_FILE: usize = 1024;
/// `unlock_time=never` stores this sentinel (u32::MAX seconds).
const NEVER: u64 = u32::MAX as u64;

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

unsafe fn tally_path(
    user: &[u8],
    dir_arg: Option<&[u8]>,
    out: &mut [u8; 192],
) -> Option<usize> {
    let mut prefix: &[u8] = if let Some(d) = dir_arg {
        d
    } else {
        b"/var/run/faillock/"
    };
    if dir_arg.is_none() {
        if !ensure_dir(b"/disk/var")
            || !ensure_dir(b"/disk/var/run")
            || !ensure_dir(b"/disk/var/run/faillock")
        {
            prefix = b"/tmp/faillock/";
            if !ensure_dir(b"/tmp/faillock") {
                return None;
            }
        } else {
            prefix = b"/disk/var/run/faillock/";
        }
    }
    let mut n = 0usize;
    if !append(out, &mut n, prefix) {
        return None;
    }
    // A `dir=` argument may omit the trailing slash.
    if n > 0 && out[n - 1] != b'/' {
        out[n] = b'/';
        n += 1;
    }
    if !append(out, &mut n, user) {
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

unsafe fn load(path: &[u8]) -> Tally {
    let mut t = Tally { failures: 0, last: 0, lock_until: 0 };
    let Some((buf, n)) = read_text(path) else {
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

unsafe fn store(path: &[u8], user: &[u8], t: Tally) -> bool {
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
    let fd = open(path, O_WRONLY | O_CREAT | O_TRUNC);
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
    let Some((rbuf, rn)) = read_text(path) else {
        return false;
    };
    rn == n && rbuf[..rn] == buf[..n]
}

/// Wall-clock seconds from the `clock_gettime` **syscall**.
///
/// The userland vDSO fast path republishes `real_ns_at_update` only on select
/// syscalls; a long-lived process (or one spawned before a `sleep`) can read a
/// stale extrapolation.  Lockout windows are a security decision, so this uses
/// the authoritative trap.
fn now_secs() -> u64 {
    let mut ts = Timespec::zeroed();
    if clock_gettime(CLOCK_REALTIME, &mut ts) == 0 && ts.tv_sec > 0 {
        return ts.tv_sec as u64;
    }
    clock_realtime_ns() / 1_000_000_000
}

fn deny_arg(args: *mut *const c_char) -> u32 {
    arg(args, b"deny")
        .and_then(parse_u32)
        .filter(|&v| v > 0 && v <= 100)
        .unwrap_or(3)
}

fn unlock_arg(args: *mut *const c_char, root: bool) -> u64 {
    let key: &[u8] = if root { b"root_unlock_time" } else { b"unlock_time" };
    match arg(args, key) {
        Some(b"never") => NEVER,
        Some(v) => parse_u32(v)
            .filter(|&v| v <= 86_400)
            .map(|v| v as u64)
            .unwrap_or(600),
        None => {
            if root {
                // `root_unlock_time` defaults to `unlock_time`.
                match arg(args, b"unlock_time") {
                    Some(b"never") => NEVER,
                    Some(v) => parse_u32(v)
                        .filter(|&v| v <= 86_400)
                        .map(|v| v as u64)
                        .unwrap_or(600),
                    None => 600,
                }
            } else {
                600
            }
        }
    }
}

/// Is `user` in `group` according to `/etc/group`?  Used for `admin_group=`.
unsafe fn in_group(user: &[u8], group: &[u8]) -> bool {
    let mut buf = [0u8; 8192];
    for path in [&b"/disk/etc/group"[..], &b"/etc/group"[..]] {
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
            let mut f = line.split(|&c| c == b':');
            let name = f.next().unwrap_or(b"");
            let _ = f.next();
            let gid = f.next().unwrap_or(b"");
            let members = f.next().unwrap_or(b"");
            if !(eq(name, group) || eq(gid, group)) {
                continue;
            }
            if members
                .split(|&c| c == b',')
                .any(|m| !m.is_empty() && eq(m, user))
            {
                return true;
            }
        }
    }
    false
}

/// Determine whether the target is root and whether the policy covers it.
unsafe fn root_exempt(user: &[u8], args: *mut *const c_char) -> bool {
    if has_arg(args, b"even_deny_root") {
        return false;
    }
    eq(user, b"root") || parse_u32(user) == Some(0)
}

unsafe fn check(pamh: *mut c_void, args: *mut *const c_char) -> c_int {
    let Some(user) = user(pamh) else {
        return PAM_USER_UNKNOWN;
    };
    if !safe_user(user) {
        return PAM_USER_UNKNOWN;
    }
    if root_exempt(user, args) {
        return PAM_SUCCESS;
    }
    let dir = arg(args, b"dir");
    let mut path = [0u8; 192];
    let Some(plen) = tally_path(user, dir, &mut path) else {
        return PAM_SYSTEM_ERR;
    };
    let mut t = load(&path[..plen]);
    let now = now_secs();
    if t.lock_until > now {
        say_error(pamh, b"Account temporarily locked due to failed logins");
        return PAM_MAXTRIES;
    }
    if t.lock_until != 0 && t.lock_until <= now {
        // The lock expired: clear it and the failures it recorded.
        t.failures = 0;
        t.lock_until = 0;
        let _ = store(&path[..plen], user, t);
    }
    PAM_SUCCESS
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
        let dir = arg(args, b"dir");
        let mut path = [0u8; 192];
        if let Some(plen) = tally_path(user, dir, &mut path) {
            let _ = unlink(&path[..plen]);
        }
        return PAM_SUCCESS;
    }
    if has_arg(args, b"authfail") {
        if !safe_user(user) {
            return PAM_USER_UNKNOWN;
        }
        let is_root = root_exempt(user, args);
        let dir = arg(args, b"dir");
        let mut path = [0u8; 192];
        let Some(plen) = tally_path(user, dir, &mut path) else {
            return PAM_SYSTEM_ERR;
        };
        // Root without `even_deny_root` never locks out; but a failed root
        // attempt is still not reported as the module's success.
        if is_root {
            return PAM_AUTH_ERR;
        }
        let mut t = load(&path[..plen]);
        let now = now_secs();
        // An expired lock restarts the window instead of extending the old
        // count, matching the check path above.
        if t.lock_until != 0 && t.lock_until <= now {
            t.failures = 0;
            t.lock_until = 0;
        }
        t.failures = t.failures.saturating_add(1);
        t.last = now;
        let deny = deny_arg(args);
        let mut rc = PAM_AUTH_ERR;
        if t.failures >= deny {
            let root_user = eq(user, b"root") || parse_u32(user) == Some(0);
            let unlock = unlock_arg(args, root_user);
            t.lock_until = if unlock == NEVER {
                NEVER
            } else {
                t.last.saturating_add(unlock)
            };
            say_error(pamh, b"Account temporarily locked due to failed logins");
            rc = PAM_MAXTRIES;
        }
        if !store(&path[..plen], user, t) {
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
    // `admin_group=` lets a member of the named group administratively clear
    // a lock by running the stack with the `authsucc` phase; the account path
    // only reports the lock.
    if let Some(group) = arg(args, b"admin_group") {
        // The real caller (not PAM_USER) is what matters here.
        let mut cred = NativeCredV1::zeroed();
        if cred_get(&mut cred) == 0 {
            let mut name = [0u8; 32];
            if let Some(n) = account_name(cred.uid, &mut name) {
                if in_group(&name[..n], group) {
                    return PAM_SUCCESS;
                }
            }
        }
    }
    check(pamh, args)
}

unsafe fn account_name(uid: u32, out: &mut [u8; 32]) -> Option<usize> {
    let mut buf = [0u8; 8192];
    for path in [&b"/disk/etc/passwd"[..], &b"/etc/passwd"[..]] {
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
            let mut f = line.split(|&c| c == b':');
            let name = f.next().unwrap_or(b"");
            let _ = f.next();
            if f.next().and_then(parse_u32) != Some(uid) {
                continue;
            }
            if name.is_empty() || name.len() >= out.len() {
                return None;
            }
            out[..name.len()].copy_from_slice(name);
            return Some(name.len());
        }
    }
    None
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
