//! `pam_limits.so`: parse `/etc/security/limits.conf` into the PAM session
//! environment.
//!
//! **Honest boundary:** the FerrumOS native ABI has no `setrlimit` syscall and
//! the scheduler does not track per-task RLIMIT values yet.  This module
//! performs the real config parsing, domain matching (`*`, exact user,
//! `@group`), value validation and `unlimited` handling, and publishes the
//! selected soft/hard values as `PAM_LIMITS_<ITEM>` / `PAM_LIMITS_<ITEM>_HARD`
//! for the session manager.  It does not claim kernel enforcement; the
//! `PAM_LIMITS_ENFORCE=0` entry states that explicitly.
#![no_std]
#![no_main]

include!("../../userlib.rs");
#[path = "../types.rs"]
mod types;
include!("../module_common.rs");

use crate::types::*;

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

fn valid_item(s: &[u8]) -> bool {
    matches!(
        s,
        b"core"
            | b"data"
            | b"fsize"
            | b"memlock"
            | b"nofile"
            | b"nproc"
            | b"rss"
            | b"stack"
            | b"cpu"
            | b"as"
            | b"maxlogins"
            | b"priority"
    )
}

fn valid_value(s: &[u8]) -> bool {
    if s == b"unlimited" || s == b"-1" {
        return true;
    }
    !s.is_empty() && s.iter().all(|c| c.is_ascii_digit())
}

fn in_group(user: &[u8], group: &[u8]) -> bool {
    let mut buf = [0u8; 4096];
    for path in [&b"/disk/etc/group"[..], &b"/etc/group"[..]] {
        let Some(n) = read_file(path, &mut buf) else {
            continue;
        };
        for line in buf[..n].split(|&c| c == b'\n') {
            let mut f = line.split(|&c| c == b':');
            let Some(name) = f.next() else { continue };
            if name != group {
                continue;
            }
            let _ = f.next();
            let _ = f.next();
            let members = f.next().unwrap_or(b"");
            if members
                .split(|&c| c == b',')
                .any(|m| !m.is_empty() && m == user)
            {
                return true;
            }
        }
    }
    false
}

unsafe extern "C" fn apply(pamh: *mut c_void, user: &[u8], path: &[u8]) -> c_int {
    let mut buf = [0u8; 8192];
    let Some(n) = read_file(path, &mut buf) else {
        return PAM_SUCCESS;
    };
    let _ = putenv(pamh, b"PAM_LIMITS_ENFORCE", b"0");
    let mut pos = 0usize;
    while pos < n {
        let end = buf[pos..n]
            .iter()
            .position(|&c| c == b'\n')
            .map(|i| pos + i)
            .unwrap_or(n);
        let line = trim(&buf[pos..end]);
        pos = if end < n { end + 1 } else { n };
        if line.is_empty() || line[0] == b'#' {
            continue;
        }
        let mut toks = [&[][..]; 8];
        let mut nt = 0usize;
        for t in line.split(|&c| c == b' ' || c == b'\t') {
            let t = trim(t);
            if !t.is_empty() && nt < toks.len() {
                toks[nt] = t;
                nt += 1;
            }
        }
        if nt < 4 {
            continue;
        }
        let domain = toks[0];
        let kind = toks[1];
        let item = toks[2];
        let value = toks[3];
        let matches = if domain == b"*" {
            true
        } else if let Some(g) = domain.strip_prefix(b"@") {
            in_group(user, g)
        } else {
            domain == user
        };
        if !matches || !valid_item(item) || !valid_value(value) {
            continue;
        }
        let mut key = [0u8; 64];
        let base = b"PAM_LIMITS_";
        key[..base.len()].copy_from_slice(base);
        let mut k = base.len();
        for &c in item {
            key[k] = c.to_ascii_uppercase();
            k += 1;
        }
        let hard = kind == b"hard" || kind == b"-";
        if hard {
            key[k..k + 5].copy_from_slice(b"_HARD");
            k += 5;
        }
        let _ = putenv(pamh, &key[..k], value);
    }
    PAM_SUCCESS
}

unsafe extern "C" fn open_session(
    pamh: *mut c_void,
    _flags: c_int,
    args: *mut *const c_char,
) -> c_int {
    let Some(user) = user(pamh) else {
        return PAM_USER_UNKNOWN;
    };
    let conf = arg(args, b"conf").unwrap_or(b"/etc/security/limits.conf");
    let mut path = [0u8; 128];
    if conf.len() < path.len() {
        path[..conf.len()].copy_from_slice(conf);
        let _ = apply(pamh, user, &path[..conf.len()]);
        if eq(conf, b"/etc/security/limits.conf") {
            let _ = apply(pamh, user, b"/disk/etc/security/limits.conf");
            // Linux-PAM reads `/etc/security/limits.d/*.conf` in lexical order
            // after the main file, so a drop-in can override a default.
            apply_limits_dir(pamh, user, b"/disk/etc/security/limits.d");
            apply_limits_dir(pamh, user, b"/etc/security/limits.d");
        }
    }
    PAM_SUCCESS
}

/// Read up to [`MAX_LIMITS_D_FILES`] `*.conf` files in lexical order.  The
/// directory itself is not followed recursively and symlinks are skipped.
unsafe fn apply_limits_dir(pamh: *mut c_void, user: &[u8], dir: &[u8]) {
    const MAX_LIMITS_D_FILES: usize = 12;
    let mut entries = [Dirent::zeroed(); MAX_LIMITS_D_FILES];
    let n = readdir(dir, &mut entries);
    if n <= 0 {
        return;
    }
    let n = (n as usize).min(entries.len());
    let mut names: [[u8; 256]; MAX_LIMITS_D_FILES] = [[0; 256]; MAX_LIMITS_D_FILES];
    let mut lens = [0usize; MAX_LIMITS_D_FILES];
    let mut count = 0usize;
    for e in &entries[..n] {
        if e.name[0] == 0 || e.name[0] == b'.' || e.kind == 2 {
            continue;
        }
        let mut len = 0usize;
        while len < 255 && e.name[len] != 0 {
            len += 1;
        }
        if len < 6 || &e.name[len - 5..len] != b".conf" || count >= lens.len() {
            continue;
        }
        let mut at = count;
        while at > 0 && names[at - 1][..lens[at - 1]] > e.name[..len] {
            names[at] = names[at - 1];
            lens[at] = lens[at - 1];
            at -= 1;
        }
        names[at] = e.name;
        lens[at] = len;
        count += 1;
    }
    for i in 0..count {
        let mut path = [0u8; 192];
        if dir.len() + 1 + lens[i] >= path.len() {
            continue;
        }
        path[..dir.len()].copy_from_slice(dir);
        path[dir.len()] = b'/';
        path[dir.len() + 1..dir.len() + 1 + lens[i]].copy_from_slice(&names[i][..lens[i]]);
        apply(pamh, user, &path[..dir.len() + 1 + lens[i]]);
    }
}

unsafe extern "C" fn ok(
    _pamh: *mut c_void,
    _flags: c_int,
    _args: *mut *const c_char,
) -> c_int {
    PAM_SUCCESS
}

#[no_mangle]
pub static FERRUM_PAM_MODULE_LIMITS: PamModule = PamModule {
    name: b"pam_limits\0".as_ptr() as *const c_char,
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
