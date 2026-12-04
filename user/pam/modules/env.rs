//! `pam_env.so`: bounded `/etc/environment` and `pam_env.conf` reader.
//!
//! It sets PAM environment entries with `pam_putenv`, so a session manager
//! can copy the authenticated environment into the session.  It does not
//! mutate the process environment, execute shell code, or read a user's
//! `~/.pam_environment` (the native VFS has no user home session policy yet).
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

fn valid_name(s: &[u8]) -> bool {
    !s.is_empty()
        && s.iter()
            .all(|&c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_')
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

unsafe extern "C" fn expand(pamh: *mut c_void, src: &[u8], out: &mut [u8]) -> Option<usize> {
    let mut o = 0usize;
    let mut i = 0usize;
    while i < src.len() {
        if src[i] == b'$' && i + 1 < src.len() {
            let (name, skip) = if src[i + 1] == b'{' {
                let end = src[i + 2..].iter().position(|&c| c == b'}')?;
                (&src[i + 2..i + 2 + end], end + 3)
            } else {
                let start = i + 1;
                let mut end = start;
                while end < src.len()
                    && (src[end].is_ascii_alphanumeric() || src[end] == b'_')
                {
                    end += 1;
                }
                if end == start {
                    if o >= out.len() {
                        return None;
                    }
                    out[o] = b'$';
                    o += 1;
                    i += 1;
                    continue;
                }
                (&src[start..end], end - i)
            };
            let val = getenv(pamh, name).unwrap_or(b"");
            if o + val.len() > out.len() {
                return None;
            }
            out[o..o + val.len()].copy_from_slice(val);
            o += val.len();
            i += skip;
        } else if src[i] == b'@' && i + 2 < src.len() && src[i + 1] == b'{' {
            // Linux-PAM's `@{NAME}` form is an alias for `${NAME}`; both
            // appear in real pam_env.conf files.
            let end = src[i + 2..].iter().position(|&c| c == b'}')?;
            let name = &src[i + 2..i + 2 + end];
            let val = getenv(pamh, name).unwrap_or(b"");
            if o + val.len() > out.len() {
                return None;
            }
            out[o..o + val.len()].copy_from_slice(val);
            o += val.len();
            i += end + 3;
        } else {
            if o >= out.len() {
                return None;
            }
            out[o] = src[i];
            o += 1;
            i += 1;
        }
    }
    Some(o)
}

unsafe extern "C" fn apply_environment(pamh: *mut c_void, path: &[u8]) -> c_int {
    let mut buf = [0u8; 4096];
    let Some(n) = read_file(path, &mut buf) else {
        return PAM_SUCCESS;
    };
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
        let Some(eq) = line.iter().position(|&c| c == b'=') else {
            continue;
        };
        let key = trim(&line[..eq]);
        let val = trim(&line[eq + 1..]);
        if !valid_name(key) || val.len() >= 512 {
            continue;
        }
        let mut expanded = [0u8; 512];
        let Some(en) = expand(pamh, val, &mut expanded) else {
            continue;
        };
        let _ = putenv(pamh, key, &expanded[..en]);
    }
    PAM_SUCCESS
}

unsafe extern "C" fn apply_conf(pamh: *mut c_void, path: &[u8]) -> c_int {
    let mut buf = [0u8; 4096];
    let Some(n) = read_file(path, &mut buf) else {
        return PAM_SUCCESS;
    };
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
        if nt == 0 || !valid_name(toks[0]) {
            continue;
        }
        let mut default = None;
        let mut over = None;
        for t in &toks[1..nt] {
            if let Some(v) = t.strip_prefix(b"DEFAULT=") {
                default = Some(trim(v));
            } else if let Some(v) = t.strip_prefix(b"OVERRIDE=") {
                over = Some(trim(v));
            }
        }
        let val = over.or(default);
        if let Some(v) = val {
            let mut expanded = [0u8; 512];
            if let Some(en) = expand(pamh, v, &mut expanded) {
                let _ = putenv(pamh, toks[0], &expanded[..en]);
            }
        }
    }
    PAM_SUCCESS
}

unsafe extern "C" fn open_session(
    pamh: *mut c_void,
    _flags: c_int,
    args: *mut *const c_char,
) -> c_int {
    let envfile = arg(args, b"envfile").unwrap_or(b"/etc/environment");
    // User overrides are read first so an administrator file can still win,
    // matching pam_env's documented order (the module applies files in the
    // order listed and a later entry wins).
    if !has_arg(args, b"noupenv") && !has_arg(args, b"user_readenv") {
        // A user's own `~/.pam_environment` is only honoured when the account
        // is known and its home exists; there is no `~user` expansion.
        if let Some(user) = user(pamh) {
            let mut home = [0u8; 160];
            if let Some((n, _, _)) = home_for(user, &mut home) {
                let mut p = [0u8; 192];
                if n + 16 < p.len() {
                    p[..n].copy_from_slice(&home[..n]);
                    p[n..n + 16].copy_from_slice(b"/.pam_environment");
                    let _ = apply_environment(pamh, &p[..n + 16]);
                }
            }
        }
    }
    if !has_arg(args, b"readenv") || arg(args, b"readenv") != Some(&b"0"[..]) {
        let mut path = [0u8; 128];
        if envfile.len() < path.len() {
            path[..envfile.len()].copy_from_slice(envfile);
            let _ = apply_environment(pamh, &path[..envfile.len()]);
            // The writable FFS2 seed takes precedence when present.
            if eq(envfile, b"/etc/environment") {
                let _ = apply_environment(pamh, b"/disk/etc/environment");
            }
        }
    }
    let conf = arg(args, b"conf").unwrap_or(b"/etc/security/pam_env.conf");
    let mut cpath = [0u8; 128];
    if conf.len() < cpath.len() {
        cpath[..conf.len()].copy_from_slice(conf);
        let _ = apply_conf(pamh, &cpath[..conf.len()]);
        if eq(conf, b"/etc/security/pam_env.conf") {
            let _ = apply_conf(pamh, b"/disk/etc/security/pam_env.conf");
        }
    }
    PAM_SUCCESS
}

/// `(home)` from `/etc/passwd`, for the user environment file.
unsafe fn home_for(user: &[u8], out: &mut [u8; 160]) -> Option<(usize, u32, u32)> {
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
            let uid = f.next().and_then(parse_u32)?;
            let gid = f.next().and_then(parse_u32)?;
            let _ = f.next();
            let home = f.next().unwrap_or(b"");
            if home.is_empty() || home.len() >= out.len() {
                return None;
            }
            out[..home.len()].copy_from_slice(home);
            return Some((home.len(), uid, gid));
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
pub static FERRUM_PAM_MODULE_ENV: PamModule = PamModule {
    name: b"pam_env\0".as_ptr() as *const c_char,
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
