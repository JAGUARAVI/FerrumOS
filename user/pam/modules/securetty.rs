//! `pam_securetty.so`: root may only log in on an administrator-listed TTY.
//!
//! The list is `/disk/etc/securetty` (writable FFS2 seed) with the read-only
//! initrd `/etc/securetty` as a fallback.  Blank lines and `#` comments are
//! ignored; a leading `/dev/` on either the list entry or `PAM_TTY` is
//! normalised away before comparison.  Non-root accounts are unaffected.
//!
//! With no readable securetty file, root is denied: an unreadable policy is
//! not permission to log in.  `nullok` permits an unset/empty `PAM_TTY`.
#![no_std]
#![no_main]

include!("../../userlib.rs");
#[path = "../types.rs"]
mod types;
include!("../module_common.rs");

use crate::types::*;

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

fn tty_name<'a>(tty: &'a [u8]) -> &'a [u8] {
    tty.strip_prefix(b"/dev/").unwrap_or(tty)
}

/// True when the target is uid 0, either by the conventional name or by a
/// `/etc/passwd` lookup.  This module runs before authentication, so it must
/// not trust the caller to name root "root".
unsafe fn target_is_root(_pamh: *mut c_void, user: &[u8]) -> bool {
    if eq(user, b"root") || eq(user, b"0") {
        return true;
    }
    if let Some(n) = parse_u32(user) {
        return n == 0;
    }
    let mut buf = [0u8; 8192];
    for path in [&b"/disk/etc/passwd"[..], &b"/etc/passwd"[..]] {
        let Some(n) = read_file(path, &mut buf) else {
            continue;
        };
        for line in buf[..n].split(|&c| c == b'\n') {
            let mut f = line.split(|&c| c == b':');
            if !eq(f.next().unwrap_or(b""), user) {
                continue;
            }
            let _ = f.next();
            let uid = f.next().and_then(parse_u32);
            return uid == Some(0);
        }
    }
    false
}

unsafe fn listed(tty: &[u8]) -> bool {
    let mut buf = [0u8; 8192];
    for path in [&b"/disk/etc/securetty"[..], &b"/etc/securetty"[..]] {
        let Some(n) = read_file(path, &mut buf) else {
            continue;
        };
        for line in buf[..n].split(|&c| c == b'\n') {
            let line = trim(line);
            if line.is_empty() || line[0] == b'#' {
                continue;
            }
            // Ignore trailing per-entry comments/arguments.
            let entry = line
                .split(|&c| c == b' ' || c == b'\t')
                .next()
                .unwrap_or(b"");
            if eq(tty_name(entry), tty) {
                return true;
            }
        }
        // A present-but-empty file is a valid policy that permits nothing.
        return false;
    }
    false
}

unsafe extern "C" fn auth(
    pamh: *mut c_void,
    _flags: c_int,
    args: *mut *const c_char,
) -> c_int {
    let Some(user) = user(pamh) else {
        return PAM_USER_UNKNOWN;
    };
    if !target_is_root(pamh, user) {
        return PAM_SUCCESS;
    }
    let tty = item(pamh, PAM_TTY).unwrap_or(b"");
    let tty = tty_name(tty);
    if tty.is_empty() {
        return if has_arg(args, b"nullok") {
            PAM_SUCCESS
        } else {
            say_error(pamh, b"root login requires a secure tty");
            PAM_AUTH_ERR
        };
    }
    if listed(tty) {
        PAM_SUCCESS
    } else {
        say_error(pamh, b"root login is not permitted on this tty");
        PAM_AUTH_ERR
    }
}

unsafe extern "C" fn acct(
    pamh: *mut c_void,
    flags: c_int,
    args: *mut *const c_char,
) -> c_int {
    auth(pamh, flags, args)
}

unsafe extern "C" fn ok(
    _pamh: *mut c_void,
    _flags: c_int,
    _args: *mut *const c_char,
) -> c_int {
    PAM_SUCCESS
}

#[no_mangle]
pub static FERRUM_PAM_MODULE_SECURETTY: PamModule = PamModule {
    name: b"pam_securetty\0".as_ptr() as *const c_char,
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
