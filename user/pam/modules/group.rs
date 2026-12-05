//! `pam_group.so`: grant supplementary groups from `/etc/security/group.conf`.
//!
//! Grammar (Linux-PAM's `pam_group`):
//!
//!   `services ; ttys ; users ; groups`
//!
//! Each of the first three fields is a `|`-separated alternative list where
//! `*` matches everything.  `services` matches `PAM_SERVICE`, `ttys` matches
//! `PAM_TTY` (a leading `/dev/` is accepted), `users` matches `PAM_USER` or an
//! `@group`/`%group` selector, and `groups` is a comma-separated list of group
//! names or numeric gids resolved through `/etc/group`.
//!
//! This is a **real** privilege grant, not a policy report: the module reads
//! the account's `/etc/group` membership, adds the configured group ids, and
//! writes the combined supplementary list with native `CRED_SET_GROUPS`.  A
//! session that calls it therefore really is in those groups — later
//! `open`/`chown`/device access observes them.  Unlike Linux-PAM this happens
//! during `pam_open_session` (FerrumOS sessions are opened by the privileged
//! session leader, and there is no `pam_setcred` group hook in this native
//! module ABI).
//!
//! Restrictions, stated rather than hidden:
//!   * the grant requires a privileged caller (`uid == 0`), because the
//!     kernel's `CRED_SET_GROUPS` rejects a non-root group change; an
//!     unprivileged caller gets `PAM_IGNORE` and a message instead of a
//!     fabricated group list;
//!   * the module never *removes* an existing group.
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
const MAX_GROUPS: usize = 16;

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

fn field_match(list: &[u8], value: &[u8]) -> bool {
    list.split(|&c| c == b'|')
        .map(trim)
        .any(|alt| alt == b"*" || (!alt.is_empty() && eq(alt, value)))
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
            if (eq(name, want) || eq(gid, want))
                && members
                    .split(|&c| c == b',')
                    .any(|m| !m.is_empty() && eq(m, user))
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

/// Resolve a group name or numeric gid through `/etc/group`.
unsafe fn group_gid(spec: &[u8]) -> Option<u32> {
    if let Some(n) = parse_u32(spec) {
        return Some(n);
    }
    let mut buf = [0u8; 8192];
    for path in [&b"/disk/etc/group"[..], &b"/etc/group"[..]] {
        let Some(n) = read_file(path, &mut buf) else {
            continue;
        };
        for line in buf[..n].split(|&c| c == b'\n') {
            let mut f = line.split(|&c| c == b':');
            let name = f.next().unwrap_or(b"");
            if !eq(name, spec) {
                continue;
            }
            let _ = f.next();
            return f.next().and_then(parse_u32);
        }
    }
    None
}

unsafe fn account_groups(user: &[u8], primary: u32, out: &mut [u32]) -> usize {
    let mut n = 0usize;
    out[n] = primary;
    n += 1;
    let mut buf = [0u8; 8192];
    for path in [&b"/disk/etc/group"[..], &b"/etc/group"[..]] {
        let Some(len) = read_file(path, &mut buf) else {
            continue;
        };
        for line in buf[..len].split(|&c| c == b'\n') {
            let mut f = line.split(|&c| c == b':');
            let _ = f.next();
            let _ = f.next();
            let gid = match f.next().and_then(parse_u32) {
                Some(g) => g,
                None => continue,
            };
            let members = f.next().unwrap_or(b"");
            if members.split(|&c| c == b',').any(|m| !m.is_empty() && eq(m, user))
                && !out[..n].contains(&gid)
                && n < out.len()
            {
                out[n] = gid;
                n += 1;
            }
        }
        break;
    }
    n
}

unsafe fn account_ids(user: &[u8]) -> Option<(u32, u32)> {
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
            return Some((uid, gid));
        }
    }
    None
}

unsafe extern "C" fn open_session(
    pamh: *mut c_void,
    _flags: c_int,
    args: *mut *const c_char,
) -> c_int {
    let Some(user) = user(pamh) else {
        return PAM_USER_UNKNOWN;
    };
    // Linux-PAM's pam_group is reached from either the session or the
    // credential phase, depending on the distribution's stack.  A marker in
    // the PAM environment makes a second phase idempotent.
    if getenv(pamh, b"PAM_GROUP_ADDED").is_some() {
        return PAM_SUCCESS;
    }
    let conffile = arg(args, b"conffile").unwrap_or(b"/etc/security/group.conf");
    let mut buf = [0u8; MAX_CONFIG];
    let conf = if eq(conffile, b"/etc/security/group.conf") {
        // The writable FFS2 seed takes precedence over the initrd copy.
        let mut seed = [0u8; MAX_CONFIG];
        if let Some(n) = read_file(b"/disk/etc/security/group.conf", &mut seed) {
            buf = seed;
            Some(n)
        } else {
            read_file(conffile, &mut buf)
        }
    } else {
        match read_file(conffile, &mut buf) {
            Some(n) => Some(n),
            None => {
                say_error(pamh, b"pam_group: conffile is unreadable");
                return PAM_SERVICE_ERR;
            }
        }
    };
    let Some(n) = conf else {
        // No group.conf: the module has nothing to grant.
        return PAM_IGNORE;
    };
    let service = item(pamh, PAM_SERVICE).unwrap_or(b"");
    let tty = item(pamh, PAM_TTY).unwrap_or(b"");
    let tty = tty.strip_prefix(b"/dev/").unwrap_or(tty);

    let mut grants = [0u32; MAX_GROUPS];
    let mut ng = 0usize;
    for raw in buf[..n].split(|&c| c == b'\n') {
        let line = trim(raw);
        if line.is_empty() || line[0] == b'#' {
            continue;
        }
        let mut it = line.splitn(4, |&c| c == b';');
        let services = trim(it.next().unwrap_or(b""));
        let ttys = trim(it.next().unwrap_or(b""));
        let users = trim(it.next().unwrap_or(b""));
        let groups = trim(it.next().unwrap_or(b""));
        if services.is_empty() || ttys.is_empty() || users.is_empty() || groups.is_empty() {
            continue;
        }
        if !field_match(services, service) || !field_match(ttys, tty) || !user_match(users, user)
        {
            continue;
        }
        for g in groups.split(|&c| c == b',').map(trim) {
            if g.is_empty() {
                continue;
            }
            let Some(gid) = group_gid(g) else {
                say_error(pamh, b"pam_group: unknown group in group.conf");
                return PAM_SERVICE_ERR;
            };
            if !grants[..ng].contains(&gid) && ng < grants.len() {
                grants[ng] = gid;
                ng += 1;
            }
        }
    }
    if ng == 0 {
        return PAM_IGNORE;
    }

    // A non-root caller cannot install supplementary groups; report that
    // honestly instead of publishing a group list the process does not have.
    if getuid() != 0 {
        say_error(pamh, b"pam_group: group grant requires a privileged session");
        return PAM_IGNORE;
    }
    let Some((_, primary)) = account_ids(user) else {
        return PAM_USER_UNKNOWN;
    };
    let mut all = [0u32; MAX_GROUPS];
    let mut count = account_groups(user, primary, &mut all);
    for &g in &grants[..ng] {
        if !all[..count].contains(&g) && count < all.len() {
            all[count] = g;
            count += 1;
        }
    }
    let mut req = NativeCredV1::zeroed();
    req.flags = CRED_SET_GROUPS;
    req.ngroups = count as u32;
    req.groups[..count].copy_from_slice(&all[..count]);
    if cred_set(&req, 0) != 0 {
        say_error(pamh, b"pam_group: kernel refused the group set");
        return PAM_SESSION_ERR;
    }
    let mut env = [0u8; 192];
    let mut o = 0usize;
    for &c in b"PAM_GROUP_ADDED=" {
        env[o] = c;
        o += 1;
    }
    for (i, &g) in grants[..ng].iter().enumerate() {
        if i > 0 {
            env[o] = b',';
            o += 1;
        }
        let mut tmp = [0u8; 12];
        let mut tn = 0usize;
        let mut v = g;
        if v == 0 {
            tmp[0] = b'0';
            tn = 1;
        } else {
            while v > 0 {
                tmp[tn] = b'0' + (v % 10) as u8;
                v /= 10;
                tn += 1;
            }
        }
        while tn > 0 {
            env[o] = tmp[tn - 1];
            o += 1;
            tn -= 1;
        }
    }
    let _ = pam_putenv(pamh, env.as_ptr() as *const c_char);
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
pub static FERRUM_PAM_MODULE_GROUP: PamModule = PamModule {
    name: b"pam_group\0".as_ptr() as *const c_char,
    authenticate: Some(ok),
    // pam_group is a credential/session module: granting during setcred is
    // the Linux-PAM shape, and open_session covers stacks that list it there.
    setcred: Some(open_session),
    acct_mgmt: Some(ok),
    open_session: Some(open_session),
    close_session: Some(ok),
    chauthtok: Some(ok),
};

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    0
}
