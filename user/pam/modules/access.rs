//! `pam_access.so`: `/etc/security/access.conf` host/netgroup/tty policy.
//!
//! The parser follows Linux-PAM's `pam_access` grammar closely enough that a
//! real Debian/Ubuntu `access.conf` is meaningful here:
//!
//!   `permission : users : origins`
//!
//! `permission` is `+` (allow) or `-` (deny).  `users` and `origins` are
//! colon-separated `|`-alternatives; `ALL` matches everything; `EXCEPT` is
//! supported in the user list; `@group` and `%group` select accounts whose
//! primary or supplementary group matches `/etc/group`; a bare user name or
//! numeric uid matches directly.  Origins understand `ALL`, `LOCAL`, `tty`
//! (PAM_TTY), a bare host name, `.domain` suffixes, `host/prefix` CIDR for
//! IPv4, and `EXCEPT` inside an origin alternative list.
//!
//! Linux-PAM walks the file top-down and the **first fully matching line
//! decides**; when nothing matches the target is denied.  That fail-closed
//! default is what a login policy file must do, so this module reproduces it.
//! An unreadable file is likewise a denial, not permission.
//!
//! Arguments: `accessfile=PATH` (default `/etc/security/access.conf`),
//! `field=user|uid|gid|tty|rhost|ruser` (which PAM item holds the origin;
//! `rhost` is the default), `listsep=STR` (unused, accepted for
//! compatibility), `debug`.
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

fn starts(a: &[u8], b: &[u8]) -> bool {
    a.len() >= b.len() && &a[..b.len()] == b
}

fn split3(line: &[u8]) -> Option<(&[u8], &[u8], &[u8])> {
    let mut it = line.splitn(3, |&c| c == b':');
    let perm = trim(it.next()?);
    let users = trim(it.next()?);
    let origins = trim(it.next().unwrap_or(b""));
    Some((perm, users, origins))
}

/// `EXCEPT` handling shared by the user and origin lists: split on the first
/// `EXCEPT`, then match the positive list and reject anything the negative
/// list matches.  `pats` is a `|`-separated list.
fn match_with_except<F>(list: &[u8], mut matches: F) -> bool
where
    F: FnMut(&[u8]) -> bool,
{
    let (positive, negative) = match find_except(list) {
        Some((a, b)) => (a, Some(b)),
        None => (list, None),
    };
    let hit = positive
        .split(|&c| c == b'|')
        .map(trim)
        .any(|p| !p.is_empty() && matches(p));
    if !hit {
        return false;
    }
    if let Some(neg) = negative {
        if neg
            .split(|&c| c == b'|')
            .map(trim)
            .any(|p| !p.is_empty() && p != b"ALL" && matches(p))
        {
            return false;
        }
    }
    true
}

/// Locate a whole-word `EXCEPT` (Linux-PAM's token, not a substring).
fn find_except(list: &[u8]) -> Option<(&[u8], &[u8])> {
    let mut i = 0usize;
    while i + 6 <= list.len() {
        if &list[i..i + 6] == b"EXCEPT" {
            let before_ok = i == 0
                || list[i - 1] == b' '
                || list[i - 1] == b'\t'
                || list[i - 1] == b'|';
            let after_ok = i + 6 == list.len()
                || list[i + 6] == b' '
                || list[i + 6] == b'\t'
                || list[i + 6] == b'|';
            if before_ok && after_ok {
                return Some((trim(&list[..i]), trim(&list[i + 6..])));
            }
        }
        i += 1;
    }
    None
}

unsafe fn lookup_uid(user: &[u8]) -> Option<u32> {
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
            return f.next().and_then(parse_u32);
        }
    }
    None
}

/// Does `user` belong to group `want` (by name or numeric gid)?  The primary
/// gid from `/etc/passwd` and the member list in `/etc/group` both count,
/// which matches the `@group`/`%group` selectors of pam_access.
unsafe fn in_group(user: &[u8], want: &[u8]) -> bool {
    let uid_gid = lookup_uid(user);
    let mut is_name = false;
    let mut want_gid = None;
    if let Some(g) = parse_u32(want) {
        want_gid = Some(g);
    } else {
        is_name = true;
    }
    let mut buf = [0u8; 8192];
    for path in [&b"/disk/etc/group"[..], &b"/etc/group"[..]] {
        let Some(n) = read_file(path, &mut buf) else {
            continue;
        };
        for line in buf[..n].split(|&c| c == b'\n') {
            let mut f = line.split(|&c| c == b':');
            let name = f.next().unwrap_or(b"");
            let _ = f.next();
            let gid = f.next().and_then(parse_u32);
            let members = f.next().unwrap_or(b"");
            let name_match = is_name && eq(name, want);
            let gid_match = want_gid.is_some() && gid == want_gid;
            if !(name_match || gid_match) {
                continue;
            }
            if members.split(|&c| c == b',').any(|m| !m.is_empty() && eq(m, user)) {
                return true;
            }
        }
    }
    // A private group counts even without a member list entry.
    let Some(gid) = uid_gid else { return false };
    let mut gbuf = [0u8; 8192];
    for path in [&b"/disk/etc/group"[..], &b"/etc/group"[..]] {
        let Some(n) = read_file(path, &mut gbuf) else {
            continue;
        };
        for line in gbuf[..n].split(|&c| c == b'\n') {
            let mut f = line.split(|&c| c == b':');
            let name = f.next().unwrap_or(b"");
            let _ = f.next();
            let g = f.next().and_then(parse_u32);
            if g == Some(gid) && (eq(name, want) || want_gid == Some(gid)) {
                return true;
            }
        }
    }
    false
}

/// Parse a dotted IPv4 address.  Returns `None` for a host name.
fn ipv4(s: &[u8]) -> Option<u32> {
    let mut v = 0u32;
    let mut parts = 0;
    for part in s.split(|&c| c == b'.') {
        if part.is_empty() || part.len() > 3 {
            return None;
        }
        let mut n = 0u32;
        for &b in part {
            if !b.is_ascii_digit() {
                return None;
            }
            n = n * 10 + (b - b'0') as u32;
        }
        if n > 255 {
            return None;
        }
        v = (v << 8) | n;
        parts += 1;
    }
    if parts == 4 { Some(v) } else { None }
}

fn cidr_match(host: &[u8], spec: &[u8]) -> bool {
    let Some(slash) = spec.iter().position(|&c| c == b'/') else {
        return false;
    };
    let Some(net) = ipv4(&spec[..slash]) else {
        return false;
    };
    let Some(bits) = parse_u32(&spec[slash + 1..]) else {
        return false;
    };
    if bits > 32 {
        return false;
    }
    let Some(addr) = ipv4(host) else {
        return false;
    };
    let mask = if bits == 0 { 0 } else { u32::MAX << (32 - bits) };
    (addr & mask) == (net & mask)
}

/// Match one origin pattern against the PAM rhost and tty.
fn origin_matches(pattern: &[u8], rhost: &[u8], tty: &[u8], local: bool) -> bool {
    if pattern.is_empty() {
        return false;
    }
    if pattern == b"ALL" {
        return true;
    }
    if pattern == b"LOCAL" {
        // Linux-PAM treats an empty rhost (or "local"/"localhost") as LOCAL.
        return local;
    }
    if pattern == b"tty" {
        return !tty.is_empty();
    }
    if eq(pattern, tty) {
        return true;
    }
    if rhost.is_empty() {
        // With no remote host only `ALL`, `LOCAL` and the tty form can match.
        return false;
    }
    if pattern[0] == b'.' {
        // Domain suffix: `.example.com` matches `host.example.com` but not a
        // bare `example.com`.
        let suffix = &pattern[1..];
        return rhost.len() > suffix.len()
            && rhost[rhost.len() - suffix.len() - 1] == b'.'
            && &rhost[rhost.len() - suffix.len()..] == suffix;
    }
    if pattern.contains(&b'/') {
        return cidr_match(rhost, pattern);
    }
    eq(pattern, rhost)
}

fn local_host(rhost: &[u8]) -> bool {
    rhost.is_empty() || eq(rhost, b"local") || eq(rhost, b"localhost") || eq(rhost, b"127.0.0.1")
}

unsafe fn user_matches(pattern: &[u8], user: &[u8], uid: Option<u32>) -> bool {
    if pattern == b"ALL" {
        return true;
    }
    // Linux-PAM accepts both `@group` and `%group`.
    if let Some(g) = pattern.strip_prefix(b"@").or_else(|| pattern.strip_prefix(b"%")) {
        return in_group(user, g);
    }
    if eq(pattern, user) {
        return true;
    }
    if let Some(want) = parse_u32(pattern) {
        return uid == Some(want);
    }
    false
}

/// First matching line decides.  Returns `None` when the file is unreadable.
unsafe fn decide(
    path: &[u8],
    user: &[u8],
    rhost: &[u8],
    tty: &[u8],
) -> Option<bool> {
    let mut buf = [0u8; MAX_CONFIG];
    let n = read_file(path, &mut buf)?;
    let uid = lookup_uid(user);
    let local = local_host(rhost);
    for raw in buf[..n].split(|&c| c == b'\n') {
        let line = trim(raw);
        if line.is_empty() || line[0] == b'#' {
            continue;
        }
        let Some((perm, users, origins)) = split3(line) else {
            continue;
        };
        let allow = match perm {
            b"+" => true,
            b"-" => false,
            _ => continue,
        };
        let user_ok = match_with_except(users, |p| user_matches(p, user, uid));
        if !user_ok {
            continue;
        }
        let origin_ok = match_with_except(origins, |p| origin_matches(p, rhost, tty, local));
        if !origin_ok {
            continue;
        }
        return Some(allow);
    }
    // Nothing matched: pam_access denies.
    Some(false)
}

unsafe extern "C" fn acct(
    pamh: *mut c_void,
    _flags: c_int,
    args: *mut *const c_char,
) -> c_int {
    let Some(user) = user(pamh) else {
        return PAM_USER_UNKNOWN;
    };
    let path = arg(args, b"accessfile").unwrap_or(b"/etc/security/access.conf");
    let mut p = [0u8; 192];
    if path.is_empty() || path.len() >= p.len() {
        return PAM_SERVICE_ERR;
    }
    p[..path.len()].copy_from_slice(path);
    let plen = path.len();
    let rhost_item = arg(args, b"field");
    let (rhost, tty) = if rhost_item == Some(&b"tty"[..]) {
        (b"".as_slice(), item(pamh, PAM_TTY).unwrap_or(b""))
    } else if rhost_item == Some(&b"ruser"[..]) {
        (item(pamh, PAM_RUSER).unwrap_or(b""), item(pamh, PAM_TTY).unwrap_or(b""))
    } else {
        (item(pamh, PAM_RHOST).unwrap_or(b""), item(pamh, PAM_TTY).unwrap_or(b""))
    };
    // The writable FFS2 seed takes precedence over the read-only initrd copy,
    // matching the rest of the auth stack; an explicit `accessfile=` is used
    // exactly as given.
    let default_path = eq(path, b"/etc/security/access.conf");
    let mut verdict = None;
    if default_path {
        verdict = decide(b"/disk/etc/security/access.conf", user, rhost, tty);
    }
    if verdict.is_none() {
        verdict = decide(&p[..plen], user, rhost, tty);
    }
    match verdict {
        Some(true) => PAM_SUCCESS,
        Some(false) => {
            let mut msg = [0u8; 96];
            let mut o = 0usize;
            for &c in b"Access denied" {
                msg[o] = c;
                o += 1;
            }
            if !rhost.is_empty() && o + rhost.len() < msg.len() {
                msg[o] = b' ';
                o += 1;
                for &c in rhost.iter().take(msg.len() - o - 1) {
                    msg[o] = c;
                    o += 1;
                }
            }
            msg[o] = 0;
            let _ = pam_error(pamh, msg.as_ptr() as *const c_char);
            PAM_PERM_DENIED
        }
        None => {
            say_error(pamh, b"pam_access: access.conf is unreadable");
            PAM_PERM_DENIED
        }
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
pub static FERRUM_PAM_MODULE_ACCESS: PamModule = PamModule {
    name: b"pam_access\0".as_ptr() as *const c_char,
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
