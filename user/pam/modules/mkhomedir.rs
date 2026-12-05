//! `pam_mkhomedir.so`: create the account's home directory at session open.
//!
//! The account's home comes from `/disk/etc/passwd` (with `/etc/passwd` as the
//! read-only fallback), and the directory is created with `mkdir`, then
//! `chmod 0700`-style `umask`/`skel` handling and `chown` to the account's
//! uid/gid.  This is a **real** filesystem effect: a login that reaches this
//! module can write to its home afterwards, and `getpwuid`-style consumers see
//! the directory.
//!
//! Skeleton handling copies regular files from `skel=` (default
//! `/etc/skel`) one level deep, bounded to 16 files and 64 KiB each.  There is
//! no recursive tree, no symlink follow and no ACL copy — say so rather than
//! pretend distro parity.
//!
//! Arguments: `skel=PATH`, `umask=OCTAL` (default `0022`), `silent`,
//! `debug`.
#![no_std]
#![no_main]

include!("../../userlib.rs");
#[path = "../types.rs"]
mod types;
include!("../module_common.rs");

use crate::types::*;

const MAX_SKEL_FILES: usize = 16;
const MAX_SKEL_BYTES: usize = 64 * 1024;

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

unsafe fn skel_write(path: &[u8], data: &[u8], mode: u32) -> bool {
    let fd = open(path, O_WRONLY | O_CREAT | O_TRUNC);
    if fd < 0 {
        return false;
    }
    let mut off = 0usize;
    while off < data.len() {
        let w = write(fd as usize, &data[off..]);
        if w <= 0 {
            close(fd as usize);
            return false;
        }
        off += w as usize;
    }
    close(fd as usize);
    let _ = chmod(path, mode);
    true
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

unsafe fn account_home(user: &[u8], out: &mut [u8; 160]) -> Option<(usize, u32, u32)> {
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
            let _ = f.next(); // gecos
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

/// Copy one level of skeleton files.  Existing files are left alone.
unsafe fn copy_skel(
    skel: &[u8],
    home: &[u8],
    uid: u32,
    gid: u32,
    umask: u32,
) -> usize {
    let mut entries = [Dirent::zeroed(); MAX_SKEL_FILES];
    let n = readdir(skel, &mut entries);
    if n <= 0 {
        return 0;
    }
    let n = (n as usize).min(entries.len());
    let mut copied = 0usize;
    for e in &entries[..n] {
        // Skip the `.`/`..` entries only: an in-tree skeleton legitimately
        // ships dot-files such as `.profile`.
        if e.name[0] == 0 || e.kind == 2 {
            continue;
        }
        if e.name[0] == b'.' && (e.name[1] == 0 || (e.name[1] == b'.' && e.name[2] == 0)) {
            continue;
        }
        let mut name_len = 0usize;
        while name_len < 255 && e.name[name_len] != 0 {
            name_len += 1;
        }
        if name_len == 0 {
            continue;
        }
        let mut src = [0u8; 192];
        if skel.len() + 1 + name_len >= src.len() {
            continue;
        }
        src[..skel.len()].copy_from_slice(skel);
        src[skel.len()] = b'/';
        src[skel.len() + 1..skel.len() + 1 + name_len].copy_from_slice(&e.name[..name_len]);
        let se = skel.len() + 1 + name_len;
        let mut data = [0u8; MAX_SKEL_BYTES];
        let Some(dn) = read_file(&src[..se], &mut data) else {
            continue;
        };
        let mut dst = [0u8; 192];
        if home.len() + 1 + name_len >= dst.len() {
            continue;
        }
        dst[..home.len()].copy_from_slice(home);
        dst[home.len()] = b'/';
        dst[home.len() + 1..home.len() + 1 + name_len].copy_from_slice(&e.name[..name_len]);
        let de = home.len() + 1 + name_len;
        // An existing file is not overwritten: mkhomedir initializes a home,
        // it does not reset one.
        let probe = open(&dst[..de], O_RDONLY);
        if probe >= 0 {
            close(probe as usize);
            continue;
        }
        let mode = 0o666 & !umask;
        if skel_write(&dst[..de], &data[..dn], mode) {
            let _ = chown(&dst[..de], uid as i32, gid as i32);
            copied += 1;
        }
    }
    copied
}

unsafe extern "C" fn open_session(
    pamh: *mut c_void,
    _flags: c_int,
    args: *mut *const c_char,
) -> c_int {
    let Some(user) = user(pamh) else {
        return PAM_USER_UNKNOWN;
    };
    if user.iter().any(|&c| c == b'/' || c == 0) {
        return PAM_USER_UNKNOWN;
    }
    let mut home = [0u8; 160];
    let Some((hlen, uid, gid)) = account_home(user, &mut home) else {
        say_error(pamh, b"pam_mkhomedir: account has no home directory");
        return PAM_USER_UNKNOWN;
    };
    let home = &home[..hlen];
    if home == b"/" {
        return PAM_SUCCESS;
    }
    // Do not create a home for an unprivileged caller: the chown below would
    // fail and a partially-owned tree is worse than none.
    if getuid() != 0 {
        say_error(pamh, b"pam_mkhomedir: requires a privileged session");
        return PAM_IGNORE;
    }
    let umask = arg(args, b"umask").and_then(parse_octal).unwrap_or(0o022);
    // Linux-PAM's pam_mkhomedir also applies its `umask=` to the process, so
    // the files a session creates later observe the login policy.  Set the
    // kernel per-process umask through the native credential ABI (the same
    // path pam_umask uses), not just the modes below.
    {
        let mut req = NativeCredV1::zeroed();
        req.flags = CRED_SET_UMASK;
        req.umask = umask;
        let _ = cred_set(&req, 0);
    }
    let r = mkdir(home);
    let created = r >= 0;
    if r < 0 && r != -9 {
        say_error(pamh, b"pam_mkhomedir: cannot create home directory");
        return PAM_SESSION_ERR;
    }
    // mkdir inherits the process umask; the module's own `umask=` argument is
    // what a login policy expects, so set the final mode explicitly.
    let dir_mode = 0o777 & !umask;
    if chmod(home, dir_mode) < 0 {
        say_error(pamh, b"pam_mkhomedir: cannot set home directory mode");
        return PAM_SESSION_ERR;
    }
    if chown(home, uid as i32, gid as i32) < 0 {
        say_error(pamh, b"pam_mkhomedir: cannot set home directory owner");
        return PAM_SESSION_ERR;
    }
    let skel = arg(args, b"skel").unwrap_or(b"/etc/skel");
    // The writable FFS2 seed is the system's real root when the initrd copy is
    // not present, matching the rest of the auth stack (`/disk/etc` first).
    let mut copied = 0usize;
    if eq(skel, b"/etc/skel") {
        copied = copy_skel(b"/disk/etc/skel", home, uid, gid, umask);
        if copied == 0 {
            copied = copy_skel(skel, home, uid, gid, umask);
        }
    } else {
        copied = copy_skel(skel, home, uid, gid, umask);
    }
    let mut env = [0u8; 96];
    let mut o = 0usize;
    for &c in b"PAM_MKHOMEDIR=" {
        env[o] = c;
        o += 1;
    }
    env[o] = if created { b'1' } else { b'0' };
    o += 1;
    let _ = pam_putenv(pamh, env.as_ptr() as *const c_char);
    if copied > 0 {
        let mut msg = [0u8; 64];
        let mut m = 0usize;
        for &c in b"Created home directory" {
            msg[m] = c;
            m += 1;
        }
        msg[m] = 0;
        if !has_arg(args, b"silent") {
            let _ = pam_info(pamh, msg.as_ptr() as *const c_char);
        }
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
pub static FERRUM_PAM_MODULE_MKHOMEDIR: PamModule = PamModule {
    name: b"pam_mkhomedir\0".as_ptr() as *const c_char,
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
