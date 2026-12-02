//! Shared native `login`/`su`/`passwd` flow helpers.
//!
//! This file is included by the three programs after their `userlib.rs`
//! include, so it uses the freestanding native ABI only.  It deliberately has
//! no libc, PAM ABI or dynamic loading: `/etc/pam.d` is data for the bounded
//! in-tree evaluator, not a module loader.
//!
//! Storage: the initrd `/etc` is read-only, so account data comes from
//! `/disk/etc` first (the writable FFS2 seed) and falls back to the initrd
//! `/etc` for read-only lookups.  Password updates always target
//! `/disk/etc/shadow`; the native ABI has no `fsync`, so the tmp+rename is
//! atomic against crashes that leave the old name, but not power-loss durable.

use crate::auth::argon2;
use crate::auth::phc;
use crate::auth::shadow;
use crate::auth::shadow::LoginState;
use crate::auth::shadow::VerifyState;
use crate::*;

pub const SHADOW_PATH: &[u8] = b"/disk/etc/shadow";
pub const SHADOW_TMP: &[u8] = b"/disk/etc/shadow.tmp";
pub const PASSWD_PATHS: [&[u8]; 2] = [b"/disk/etc/passwd", b"/etc/passwd"];
pub const GROUP_PATHS: [&[u8]; 2] = [b"/disk/etc/group", b"/etc/group"];
pub const SHADOW_PATHS: [&[u8]; 2] = [b"/disk/etc/shadow", b"/etc/shadow"];
// `/etc/hostname` is the configured source read by /bin/hostname; the
// writable seed is only a fallback so every consumer agrees.
pub const HOSTNAME_PATHS: [&[u8]; 2] = [b"/etc/hostname", b"/disk/etc/hostname"];
pub const PROFILE_PATH: &[u8] = b"/etc/profile";
pub const MAX_ACCOUNT: usize = 64;

pub const AUDIT_LOGIN_OK: u32 = AUDIT_KIND_USER_BASE + 0x101;
pub const AUDIT_LOGIN_FAIL: u32 = AUDIT_KIND_USER_BASE + 0x102;
pub const AUDIT_SU_OK: u32 = AUDIT_KIND_USER_BASE + 0x103;
pub const AUDIT_SU_FAIL: u32 = AUDIT_KIND_USER_BASE + 0x104;
pub const AUDIT_PASSWD: u32 = AUDIT_KIND_USER_BASE + 0x105;

pub fn read_file(path: &[u8], out: &mut [u8]) -> Option<usize> {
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

pub fn read_first(paths: &[&[u8]], out: &mut [u8]) -> Option<usize> {
    for p in paths {
        if let Some(n) = read_file(p, out) {
            return Some(n);
        }
    }
    None
}

#[derive(Clone, Copy)]
pub struct Account {
    pub name: [u8; MAX_ACCOUNT],
    pub name_len: usize,
    pub uid: u32,
    pub gid: u32,
    pub home: [u8; MAX_ACCOUNT],
    pub home_len: usize,
    pub shell: [u8; MAX_ACCOUNT],
    pub shell_len: usize,
}

impl Account {
    pub const fn empty() -> Self {
        Account {
            name: [0; MAX_ACCOUNT],
            name_len: 0,
            uid: 0,
            gid: 0,
            home: [0; MAX_ACCOUNT],
            home_len: 0,
            shell: [0; MAX_ACCOUNT],
            shell_len: 0,
        }
    }

    pub fn name(&self) -> &[u8] {
        &self.name[..self.name_len]
    }
    pub fn home(&self) -> &[u8] {
        &self.home[..self.home_len]
    }
    pub fn shell(&self) -> &[u8] {
        &self.shell[..self.shell_len]
    }
}

fn parse_u32(field: &[u8]) -> Option<u32> {
    if field.is_empty() {
        return None;
    }
    let mut v = 0u32;
    for &b in field {
        if !b.is_ascii_digit() {
            return None;
        }
        v = v.saturating_mul(10).saturating_add((b - b'0') as u32);
    }
    Some(v)
}

fn copy_field(dst: &mut [u8; MAX_ACCOUNT], src: &[u8]) -> usize {
    let n = src.len().min(dst.len() - 1);
    dst[..n].copy_from_slice(&src[..n]);
    n
}

fn account_from_line(line: &[u8]) -> Option<Account> {
    let mut f = line.split(|&b| b == b':');
    let name = f.next()?;
    let _pass = f.next()?;
    let uid = parse_u32(f.next()?)?;
    let gid = parse_u32(f.next()?)?;
    let _gecos = f.next()?;
    let home = f.next().unwrap_or(b"/");
    let shell = f.next().unwrap_or(b"/bin/sh");
    if name.is_empty() || name.len() >= MAX_ACCOUNT {
        return None;
    }
    let mut a = Account::empty();
    a.name_len = copy_field(&mut a.name, name);
    a.uid = uid;
    a.gid = gid;
    a.home_len = copy_field(&mut a.home, home);
    a.shell_len = copy_field(&mut a.shell, shell);
    if a.home_len == 0 {
        a.home[0] = b'/';
        a.home_len = 1;
    }
    if a.shell_len == 0 {
        let sh = b"/bin/sh";
        a.shell[..sh.len()].copy_from_slice(sh);
        a.shell_len = sh.len();
    }
    Some(a)
}

pub fn lookup_account(name: &[u8]) -> Option<Account> {
    let mut buf = [0u8; 4096];
    let n = read_first(&PASSWD_PATHS, &mut buf)?;
    for line in buf[..n].split(|&b| b == b'\n') {
        if let Some(a) = account_from_line(line) {
            if a.name() == name {
                return Some(a);
            }
        }
    }
    None
}

pub fn lookup_account_by_uid(uid: u32) -> Option<Account> {
    let mut buf = [0u8; 4096];
    let n = read_first(&PASSWD_PATHS, &mut buf)?;
    for line in buf[..n].split(|&b| b == b'\n') {
        if let Some(a) = account_from_line(line) {
            if a.uid == uid {
                return Some(a);
            }
        }
    }
    None
}

/// Supplementary groups from `/etc/group`: the primary gid plus every group
/// that lists `name` as a member.  `/etc/gshadow` is not implemented.
pub fn group_gids(name: &[u8], primary: u32, out: &mut [u32]) -> usize {
    let mut n = 0usize;
    if n < out.len() {
        out[n] = primary;
        n += 1;
    }
    let mut buf = [0u8; 4096];
    let Some(bytes) = read_first(&GROUP_PATHS, &mut buf) else {
        return n;
    };
    for line in buf[..bytes].split(|&b| b == b'\n') {
        let mut f = line.split(|&b| b == b':');
        let _gname = match f.next() {
            Some(v) => v,
            None => continue,
        };
        if f.next().is_none() {
            continue;
        }
        let gid = match f.next().and_then(parse_u32) {
            Some(v) => v,
            None => continue,
        };
        let members = f.next().unwrap_or(b"");
        let member = members
            .split(|&b| b == b',')
            .any(|m| !m.is_empty() && m == name);
        if member && !out[..n].contains(&gid) && n < out.len() {
            out[n] = gid;
            n += 1;
        }
    }
    n
}

pub fn hostname(out: &mut [u8]) -> usize {
    let mut buf = [0u8; 128];
    if let Some(n) = read_first(&HOSTNAME_PATHS, &mut buf) {
        let line = buf[..n].split(|&b| b == b'\n').next().unwrap_or(b"");
        let mut s = 0usize;
        let mut e = line.len();
        while s < e && (line[s] == b' ' || line[s] == b'\t' || line[s] == b'\r') {
            s += 1;
        }
        while e > s && (line[e - 1] == b' ' || line[e - 1] == b'\t' || line[e - 1] == b'\r') {
            e -= 1;
        }
        if e > s {
            let n = (e - s).min(out.len());
            out[..n].copy_from_slice(&line[s..s + n]);
            return n;
        }
    }
    let fallback = b"ferrum";
    let n = fallback.len().min(out.len());
    out[..n].copy_from_slice(&fallback[..n]);
    n
}

/// Today's UTC day from the CMOS-backed realtime clock.
pub fn utc_day() -> u32 {
    let mut ts = Timespec::zeroed();
    if clock_gettime(CLOCK_REALTIME, &mut ts) != 0 || ts.tv_sec < 0 {
        return 1;
    }
    (ts.tv_sec as u64 / 86_400) as u32
}

fn load_shadow(buf: &mut [u8]) -> Option<usize> {
    read_first(&SHADOW_PATHS, buf)
}

/// Verify `password` for `name`.  Returns the `shadow` verification result;
/// the caller maps it to a diagnostic.  `work` is caller-provided Argon2
/// memory so the stack stays small.
pub fn verify_password(name: &[u8], password: &[u8], work: &mut [u64]) -> VerifyState {
    let mut buf = [0u8; 8192];
    let Some(n) = load_shadow(&mut buf) else {
        return VerifyState::InvalidHash;
    };
    let text = match core::str::from_utf8(&buf[..n]) {
        Ok(t) => t,
        Err(_) => return VerifyState::InvalidHash,
    };
    let mut entries: [shadow::Entry<'_>; 16] = [shadow::Entry::new("", ""); 16];
    let count = match shadow::parse_file(text.as_bytes(), &mut entries) {
        Ok(c) => c,
        Err(_) => return VerifyState::InvalidHash,
    };
    let Some(e) = shadow::find(&entries[..count], core::str::from_utf8(name).unwrap_or(""))
    else {
        return VerifyState::InvalidHash;
    };
    if shadow::login_state(e, utc_day()) != LoginState::Ok {
        return VerifyState::Locked;
    }
    shadow::verify_password(e, password, work)
}

pub fn verify_ok(state: VerifyState) -> bool {
    state == VerifyState::Ok
}

/// Prompt on `fd` (normally the controlling TTY / stdin) with echo disabled.
pub fn read_password(prompt: &[u8], out: &mut [u8]) -> usize {
    write_all(1, prompt);
    let mut t = Termios::zeroed();
    let have_term = ioctl_ptr(0, TCGETS, &mut t) == 0;
    if have_term {
        let mut saved = t;
        t.lflag &= !ECHO;
        let _ = ioctl_ptr(0, TCSETS, &mut t);
        let n = read_secret(out);
        let _ = ioctl_ptr(0, TCSETS, &mut saved);
        write_all(1, b"\n");
        n
    } else {
        let n = read_secret(out);
        write_all(1, b"\n");
        n
    }
}

pub fn read_line_plain(out: &mut [u8]) -> usize {
    let mut n = 0usize;
    loop {
        let mut b = [0u8; 1];
        let r = read(0, &mut b);
        if r <= 0 {
            break;
        }
        if b[0] == b'\n' || b[0] == b'\r' {
            break;
        }
        if b[0] == 0x7f || b[0] == 0x08 {
            n = n.saturating_sub(1);
            continue;
        }
        if n < out.len() {
            out[n] = b[0];
            n += 1;
        }
    }
    n
}

fn read_secret(out: &mut [u8]) -> usize {
    let mut n = 0usize;
    loop {
        let mut b = [0u8; 1];
        let r = read(0, &mut b);
        if r <= 0 {
            break;
        }
        if b[0] == b'\n' || b[0] == b'\r' {
            break;
        }
        if b[0] == 0x7f || b[0] == 0x08 {
            n = n.saturating_sub(1);
            continue;
        }
        if n < out.len() {
            out[n] = b[0];
            n += 1;
        }
    }
    n
}

/// Create the caller's authenticated session.  Called while the login process
/// is still root; the kernel re-identifies it after the Principal switch.
pub fn start_session(seat: u32) -> bool {
    let mut s = NativeSessionV1::zeroed();
    s.seat = seat;
    s.flags = SESSION_FLAG_INTERACTIVE;
    session_join(&mut s, 0) == 0
}

/// `login`: replace the boot Principal with a fresh login identity.  The
/// umask comes from the PAM session's `pam_umask` when the display manager
/// supplies it; 022 remains the login default.
pub fn switch_to_login(a: &Account, groups: &[u32]) -> isize {
    switch_to_login_umask(a, groups, 0o022)
}

pub fn switch_to_login_umask(a: &Account, groups: &[u32], umask: u32) -> isize {
    let mut req = NativeCredV1::zeroed();
    req.flags = CRED_SET_UID | CRED_SET_GID | CRED_SET_GROUPS | CRED_SET_UMASK
        | CRED_SET_PRINCIPAL;
    req.uid = a.uid;
    req.euid = a.uid;
    req.suid = a.uid;
    req.gid = a.gid;
    req.egid = a.gid;
    req.sgid = a.gid;
    req.umask = umask & 0o777;
    req.ngroups = groups.len().min(16) as u32;
    for (i, g) in groups.iter().take(16).enumerate() {
        req.groups[i] = *g;
    }
    req.principal_id = PRINCIPAL_NEW;
    cred_set(&req, 0)
}

/// `su`: change POSIX ids but keep the immutable login Principal (Linux
/// loginuid semantics).
pub fn switch_to_uid(a: &Account, groups: &[u32]) -> isize {
    let mut req = NativeCredV1::zeroed();
    req.flags = CRED_SET_UID | CRED_SET_GID | CRED_SET_GROUPS | CRED_SET_UMASK;
    req.uid = a.uid;
    req.euid = a.uid;
    req.suid = a.uid;
    req.gid = a.gid;
    req.egid = a.gid;
    req.sgid = a.gid;
    req.umask = 0o022;
    req.ngroups = groups.len().min(16) as u32;
    for (i, g) in groups.iter().take(16).enumerate() {
        req.groups[i] = *g;
    }
    cred_set(&req, 0)
}

pub fn audit_note(kind: u32, arg0: u32, arg1: u32) {
    let mut ev = NativeAuditEventV1::zeroed();
    ev.kind = kind;
    ev.arg0 = arg0;
    ev.arg1 = arg1;
    let _ = audit_append(&mut ev, 0);
}

pub fn hash_new_password(
    password: &[u8],
    work: &mut [u64],
    out: &mut [u8; phc::MAX_PHC_LEN],
) -> Option<usize> {
    let mut salt = [0u8; 16];
    // SYS_RANDOM returns the number of bytes written, not 0.
    if random(&mut salt) != salt.len() as isize {
        return None;
    }
    let params = phc::Params {
        m_kib: argon2::GUEST_M_KIB,
        t: argon2::GUEST_T,
        p: argon2::GUEST_P,
    };
    phc::hash_password(out, password, &salt, params, work).ok()
}

/// Rewrite one `/disk/etc/shadow` entry atomically (tmp + rename).  Existing
/// aging fields are preserved; `last_change` becomes today.  No fsync is
/// claimed: the native ABI has no such call and FFS2 COW is the crash backstop.
pub fn update_shadow(name: &[u8], new_hash: &[u8]) -> bool {
    let mut buf = [0u8; 8192];
    let Some(n) = read_file(SHADOW_PATH, &mut buf) else {
        return false;
    };
    let Ok(text) = core::str::from_utf8(&buf[..n]) else {
        return false;
    };
    let name = match core::str::from_utf8(name) {
        Ok(v) => v,
        Err(_) => return false,
    };
    let hash = match core::str::from_utf8(new_hash) {
        Ok(v) => v,
        Err(_) => return false,
    };
    let today = utc_day();
    let mut out = [0u8; 8192];
    let mut olen = 0usize;
    let mut replaced = false;
    let mut append = |dst: &mut [u8; 8192], n: &mut usize, bytes: &[u8]| -> bool {
        if *n + bytes.len() + 1 > dst.len() {
            return false;
        }
        dst[*n..*n + bytes.len()].copy_from_slice(bytes);
        *n += bytes.len();
        true
    };
    for line in text.split(|c| c == '\n') {
        if line.is_empty() {
            continue;
        }
        match shadow::parse_line(line) {
            Ok(e) if e.name == name => {
                let entry = shadow::Entry {
                    name: e.name,
                    hash,
                    last_change: Some(today),
                    min: e.min,
                    max: e.max,
                    warn: e.warn,
                    inactive: e.inactive,
                    expire: e.expire,
                };
                let mut tmp = [0u8; shadow::MAX_LINE];
                let Ok(m) = shadow::write_entry(&entry, &mut tmp) else {
                    return false;
                };
                if !append(&mut out, &mut olen, &tmp[..m]) {
                    return false;
                }
                out[olen] = b'\n';
                olen += 1;
                replaced = true;
            }
            _ => {
                if !append(&mut out, &mut olen, line.as_bytes()) {
                    return false;
                }
                out[olen] = b'\n';
                olen += 1;
            }
        }
    }
    if !replaced {
        return false;
    }
    let fd = open(SHADOW_TMP, O_WRONLY | O_CREAT | O_TRUNC);
    if fd < 0 {
        return false;
    }
    let mut off = 0usize;
    while off < olen {
        let w = write(fd as usize, &out[off..olen]);
        if w <= 0 {
            close(fd as usize);
            let _ = unlink(SHADOW_TMP);
            return false;
        }
        off += w as usize;
    }
    close(fd as usize);
    // Policy: 0600 root:root, no granting ACL.
    let _ = chmod(SHADOW_TMP, 0o600);
    let _ = chown(SHADOW_TMP, 0, 0);
    for b in out.iter_mut() {
        *b = 0;
    }
    if rename(SHADOW_TMP, SHADOW_PATH) != 0 {
        let _ = unlink(SHADOW_TMP);
        return false;
    }
    true
}

/// Construct the login/su environment.  Only values derived from the
/// authenticated account and configured hostname are used; inherited
/// USER/LOGNAME/HOME/SHELL/HOSTNAME are not trusted.
pub fn exec_shell(account: &Account, host: &[u8], argv0: &[u8]) -> ! {
    let mut user = [0u8; 96];
    let ul = account.name_len.min(user.len());
    user[..ul].copy_from_slice(account.name());

    let mut home = [0u8; 96];
    let hl = account.home_len.min(home.len());
    home[..hl].copy_from_slice(account.home());

    let mut shell = [0u8; 96];
    let sl = account.shell_len.min(shell.len());
    shell[..sl].copy_from_slice(account.shell());

    let mut envs = [[0u8; 160]; 7];
    let mut en = [0usize; 7];
    let fields: [&[u8]; 7] = [
        b"USER=", b"LOGNAME=", b"HOME=", b"SHELL=", b"HOSTNAME=",
        b"PATH=/bin:/disk/bin", b"ENV=/etc/profile",
    ];
    let values: [&[u8]; 4] = [&user[..ul], &home[..hl], &shell[..sl], host];
    for i in 0..7 {
        let mut n = 0usize;
        let prefix = fields[i];
        n += prefix.len();
        envs[i][..n].copy_from_slice(prefix);
        let value: &[u8] = match i {
            0 | 1 => values[0],
            2 => values[1],
            3 => values[2],
            4 => values[3],
            _ => b"",
        };
        let vn = value.len().min(envs[i].len() - n);
        envs[i][n..n + vn].copy_from_slice(&value[..vn]);
        en[i] = n + vn;
    }
    let mut envp = [ExecString { ptr: 0, len: 0 }; 7];
    for i in 0..7 {
        envp[i].ptr = envs[i].as_ptr() as usize;
        envp[i].len = en[i];
    }
    let mut arg0 = [0u8; 96];
    let an = argv0.len().min(arg0.len());
    arg0[..an].copy_from_slice(&argv0[..an]);
    // login/su create an interactive shell; without `-i` the native sh would
    // read stdin without a prompt.
    let argv = [
        ExecString {
            ptr: arg0.as_ptr() as usize,
            len: an,
        },
        ExecString {
            ptr: b"-i".as_ptr() as usize,
            len: 2,
        },
    ];
    let rc = exec(&shell[..sl], &argv, &envp);
    println!("auth: cannot execute shell: {}", Dec(rc as i64));
    exit(126);
}

pub fn auth_error(state: VerifyState) -> &'static str {
    match state {
        VerifyState::Ok => "ok",
        VerifyState::Wrong => "incorrect password",
        VerifyState::Locked => "account locked",
        VerifyState::Disabled => "account disabled",
        VerifyState::EmptyHash => "no password set",
        VerifyState::UnsupportedHash => "unsupported hash (argon2id only)",
        VerifyState::InvalidHash => "no valid shadow entry",
        VerifyState::WorkTooSmall => "hash cost exceeds work memory",
        VerifyState::HashError => "hash verification failed",
    }
}
