//! `pam_umask.so`: apply the account/session file-creation mask.
//!
//! The kernel native credential ABI has a real per-process umask
//! (`CRED_SET_UMASK`), so this module is not a policy report: it calls
//! `cred_set` and every file the session creates observes the new mask.  The
//! value comes from the `umask=` argument, then `UMASK=` in
//! `/disk/etc/login.defs` or `/etc/login.defs`, then the traditional `022`.
//! `USERGROUPS_ENAB yes` (or the `usergroups` argument) uses `002` when the
//! account has a private group, matching shadow-utils.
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

fn trim(mut s: &[u8]) -> &[u8] {    while !s.is_empty() && (s[0] == b' ' || s[0] == b'\t' || s[0] == b'\r') {
        s = &s[1..];
    }
    while !s.is_empty()
        && (s[s.len() - 1] == b' ' || s[s.len() - 1] == b'\t' || s[s.len() - 1] == b'\r')
    {
        s = &s[..s.len() - 1];
    }
    s
}

fn parse_octal(s: &[u8]) -> Option<u32> {
    let s = trim(s);
    if s.is_empty() {
        return None;
    }
    let mut v = 0u32;
    for &b in s {
        if !(b'0'..=b'7').contains(&b) {
            return None;
        }
        v = v.checked_mul(8)?.checked_add((b - b'0') as u32)?;
    }
    if v > 0o777 {
        return None;
    }
    Some(v)
}

/// Read `UMASK=` and `USERGROUPS_ENAB` from login.defs.  The writable seed
/// wins over the initrd copy; the first value seen in that file wins.
fn login_defs() -> (Option<u32>, bool) {
    let mut buf = [0u8; 8192];
    let mut umask = None;
    let mut usergroups = false;
    for path in [&b"/disk/etc/login.defs"[..], &b"/etc/login.defs"[..]] {
        let Some(n) = read_file(path, &mut buf) else {
            continue;
        };
        for line in buf[..n].split(|&c| c == b'\n') {
            let line = trim(line);
            if line.is_empty() || line[0] == b'#' {
                continue;
            }
            let mut f = line.split(|&c| c == b' ' || c == b'\t');
            let key = f.next().unwrap_or(b"");
            let value = f.find(|s| !s.is_empty()).unwrap_or(b"");
            if key == b"UMASK" && umask.is_none() {
                umask = parse_octal(value);
            } else if key == b"USERGROUPS_ENAB" {
                usergroups = eq(trim(value), b"yes");
            }
        }
    }
    (umask, usergroups)
}

fn private_group(user: &[u8]) -> bool {
    let mut buf = [0u8; 8192];
    let mut gid = None;
    'passwd: for path in [&b"/disk/etc/passwd"[..], &b"/etc/passwd"[..]] {
        let Some(n) = read_file(path, &mut buf) else {
            continue;
        };
        for line in buf[..n].split(|&c| c == b'\n') {
            let mut f = line.split(|&c| c == b':');
            if !eq(f.next().unwrap_or(b""), user) {
                continue;
            }
            let _ = f.next();
            gid = f.next().and_then(parse_u32);
            break 'passwd;
        }
    }
    let Some(gid) = gid else { return false };
    let mut gbuf = [0u8; 8192];
    for path in [&b"/disk/etc/group"[..], &b"/etc/group"[..]] {
        let Some(n) = read_file(path, &mut gbuf) else {
            continue;
        };
        for line in gbuf[..n].split(|&c| c == b'\n') {
            let mut f = line.split(|&c| c == b':');
            let name = f.next().unwrap_or(b"");
            let _ = f.next();
            let parsed = f.next().and_then(parse_u32);
            if parsed == Some(gid) {
                return eq(name, user);
            }
        }
    }
    false
}

unsafe extern "C" fn open_session(
    pamh: *mut c_void,
    _flags: c_int,
    args: *mut *const c_char,
) -> c_int {
    let Some(user) = user(pamh) else {
        return PAM_USER_UNKNOWN;
    };
    let (defs_mask, defs_user) = login_defs();
    let mut mask = arg(args, b"umask").and_then(parse_octal);
    let usergroups = has_arg(args, b"usergroups")
        || (!has_arg(args, b"no_usergroups") && (defs_user || private_group(user)));
    if mask.is_none() {
        mask = defs_mask;
    }
    let mask = mask.unwrap_or(if usergroups { 0o002 } else { 0o022 });
    let mut req = NativeCredV1::zeroed();
    req.flags = CRED_SET_UMASK;
    req.umask = mask;
    if cred_set(&req, 0) != 0 {
        return PAM_SESSION_ERR;
    }
    // Publish the same value for a session manager that needs to reconstruct
    // the process state in a child.
    let mut value = [b'0'; 4];
    value[0] = b'0';
    value[1] = b'0';
    value[2] = b'0';
    // mask is <= 0o777
    value[1] = b'0' + ((mask >> 6) & 7) as u8;
    value[2] = b'0' + ((mask >> 3) & 7) as u8;
    value[3] = b'0' + (mask & 7) as u8;
    let _ = putenv(pamh, b"PAM_UMASK", &value);
    let _ = putenv(
        pamh,
        b"PAM_UMASK_USERGROUPS",
        if usergroups { b"1" } else { b"0" },
    );
    if !has_arg(args, b"silent") {
        let mut msg = [0u8; 32];
        let mut n = 0usize;
        for &c in b"umask " {
            msg[n] = c;
            n += 1;
        }
        for &c in &value {
            msg[n] = c;
            n += 1;
        }
        let _ = pam_info(pamh, msg.as_ptr() as *const c_char);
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
pub static FERRUM_PAM_MODULE_UMASK: PamModule = PamModule {
    name: b"pam_umask\0".as_ptr() as *const c_char,
    authenticate: Some(ok),
    setcred: Some(ok),
    acct_mgmt: Some(ok),
    open_session: Some(open_session),
    close_session: Some(ok),
    chauthtok: Some(ok),
};

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    0
}
