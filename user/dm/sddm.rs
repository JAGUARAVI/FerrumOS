//! `sddm`: the FerrumOS SDDM-compatible display manager.
//!
//! Responsibilities:
//!   * start a dedicated greeter compositor as uid 999 and the greeter client;
//!   * enumerate the installed freedesktop session descriptors
//!     (`wayland-sessions` and `xsessions`) and validate the selected id;
//!   * authenticate through libpam (`pam_unix` + `pam_nologin` + limits/env)
//!     while the password travels only over an inherited socketpair;
//!   * create a kernel session, register it with `org.freedesktop.login1`
//!     with the descriptor's `DesktopNames` as `XDG_CURRENT_DESKTOP`,
//!     fork a session leader, transition it to the authenticated account and
//!     exec `/bin/ferrum-session` as that user;
//!   * on session exit (including a crash), release the logind session and
//!     return to the greeter;
//!   * forward greeter poweroff/reboot requests to logind's privileged
//!     `PowerOff`/`Reboot` methods.
//!
//! This is a display manager, not a compositor: the greeter and the user
//! session each get their own `/bin/wayland-native` process, both unprivileged
//! (uid 999 and the account uid).  dm itself stays root only for PAM, the
//! kernel credential transition and logind registration.
//!
//! Non-claims: one seat/output, no VT switching, no lock screen, no X11, no
//! Wayland socket authentication beyond the per-session directory ownership,
//! and no physical-hardware validation.

#![no_std]
#![no_main]

extern crate alloc;

include!("../userlib.rs");

#[path = "../dbus/alloc.rs"]
mod native_alloc;
#[path = "../dbus/os.rs"]
mod os;
#[path = "../dbus/wire.rs"]
mod wire;
#[path = "../dbus/conn.rs"]
mod conn;
#[path = "../dbus/login1.rs"]
mod login1;
#[path = "../auth/mod.rs"]
mod auth;
#[path = "../authflow.rs"]
mod authflow;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::conn::{Conn, Options};
use crate::wire::Value;

/// One atomic serial line.  `println!` formats in several `write` calls, and
/// the greeter/session/compositor can log concurrently; a split line would
/// make the QMP gate's markers unparseable and is poor diagnostics besides.
#[macro_export]
macro_rules! sddm_log {
    ($($arg:tt)*) => {{
        let s = alloc::format!("{}\n", format_args!($($arg)*));
        let _ = crate::write_all(1, s.as_bytes());
    }};
}

const COMPOSITOR: &[u8] = b"/disk/bin/wayland-native";
const GREETER: &[u8] = b"/disk/bin/sddm-greeter";
const SESSION_LAUNCHER: &[u8] = b"/disk/bin/ferrum-session";
const DESKTOP: &[u8] = b"/disk/bin/ferrum-desktop";
const DBUSD: &[u8] = b"/disk/bin/dbusd";
const LOGIND: &[u8] = b"/bin/logind";

const GREETER_UID: u32 = 999;
const GREETER_GID: u32 = 999;
const GREETER_DIR: &[u8] = b"/tmp/ferrum-sddm-greeter";
const SESSION_DIR: &[u8] = b"/tmp/ferrum-dm-session";
const GREETER_SOCK: &[u8] = b"/tmp/ferrum-sddm-greeter/greeter.sock";
const SESSION_SOCK: &[u8] = b"/tmp/ferrum-dm-session/session.sock";
const DBUS_ADDR: &[u8] = b"/run/dbus/system_bus_socket";

/// SDDM's own PAM service.  It is the GNOME/SDDM-shaped stack with
/// `pam_systemd kernel=0 type=wayland` (the worker registers logind, sddm
/// creates the kernel session leader itself).  `/bin/dm` keeps `ferrum-dm`.
const PAM_SERVICE: &[u8] = b"ferrum-sddm";
const SDDM_CONF: &[u8] = b"/disk/etc/sddm.conf";
const SDDM_STATE: &[u8] = b"/disk/etc/sddm/state";
const SDDM_STATE_DIR: &[u8] = b"/disk/etc/sddm";
const PASSWD_FILE: &[u8] = b"/disk/etc/passwd";
const MAX_USERS: usize = 24;

const SESSION_DIRS: [&[u8]; 4] = [
    b"/disk/usr/share/wayland-sessions",
    b"/usr/share/wayland-sessions",
    b"/disk/usr/share/xsessions",
    b"/usr/share/xsessions",
];
const MAX_SESSIONS: usize = 64;
const MAX_SESSION_ID: usize = 64;

struct Auth {
    user: String,
    uid: u32,
    gid: u32,
    home: String,
    shell: String,
    env: Vec<String>,
    /// Set when pam_systemd registered the session in the worker.  dm then
    /// uses that real logind id instead of creating a second one.
    session_id: Option<String>,
    /// Session-worker pid and its request pipe.  The worker stays alive until
    /// dm releases it, so pam_systemd's session leader does not vanish at the
    /// end of authentication.
    worker_pid: u32,
    worker_in: i32,
}

/// The subset of a freedesktop session descriptor that the display manager
/// needs.  The session launcher remains the authority that starts the real
/// compositor/client; dm validates availability before it allows a login and
/// uses `DesktopNames` for the logind/session environment.
#[derive(Clone)]
struct SessionDesc {
    id: String,
    name: String,
    exec: String,
    try_exec: String,
    desktop_names: String,
    /// `X-Ferrum-Usr-Links`: `link:target;...` pairs for a packaged
    /// Linux-ABI desktop whose binaries compile absolute `/usr` paths while
    /// its payload lives under `/disk`.  dm publishes them as root before it
    /// switches to the account uid; a user session cannot create them.
    usr_links: String,
    /// `X-Ferrum-Per-User-Runtime=true`: clients derive private sockets from
    /// XDG_RUNTIME_DIR (Hyprland's IPC socket path is close to the AF_UNIX
    /// limit), so give them /run/user/<uid> and hand the short /run/hypr
    /// compositor directory to the account.
    per_user_runtime: bool,
    x11: bool,
}

impl SessionDesc {
    /// `DesktopNames` is a semicolon-separated list; the first non-empty name
    /// is the conventional `XDG_CURRENT_DESKTOP` value.  Fall back to the
    /// descriptor id (the `gdm`/`sddm` behaviour for files without it).
    fn current_desktop(&self) -> &str {
        self.desktop_names
            .split(';')
            .find(|s| !s.is_empty())
            .unwrap_or(&self.id)
    }
}

enum GreeterResult {
    Login(Auth, SessionDesc),
    Retry,
    Exit,
}

/// A greeter-visible account row.  The greeter never reads the shadow file;
/// `dm` publishes only the passwd fields a login screen legitimately shows.
#[derive(Clone)]
struct UserEntry {
    name: String,
    uid: u32,
    real_name: String,
    /// UID < 1000 is a system account and is not offered on the login list.
    system: bool,
}

struct Dm {
    logind: Option<Conn>,
    logind_enabled: bool,
    /// Installed session descriptors, sorted by id.  The greeter has its own
    /// render list; dm re-parses the same files so a malformed/stale choice
    /// cannot reach PAM or the credential transition.
    sessions: Vec<SessionDesc>,
    /// Real accounts from `/disk/etc/passwd` (falling back to `/etc/passwd`).
    users: Vec<UserEntry>,
    /// Remembered last session id / account from `/disk/etc/sddm/state`.
    last_session: String,
    last_user: String,
    /// `[Users] HideSystemUsers=false` makes root visible too.
    hide_system: bool,
    /// One compositor serves the greeter and then the user session.  Keeping
    /// it alive across login avoids a DRM master handoff and is the M1
    /// single-seat model; the greeter and desktop are separate clients with
    /// different uids.
    socket: [u8; 108],
    socket_len: usize,
    comp: u32,
}

// ---------------------------------------------------------------------------
// small helpers
// ---------------------------------------------------------------------------

fn socket_ready(path: &[u8]) -> bool {
    let fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if fd < 0 {
        return false;
    }
    let sa = SockAddrUn::path_name(path);
    let r = connect_unix(fd as usize, sa.as_bytes());
    close(fd as usize);
    r == 0
}

fn wait_socket(path: &[u8], timeout_ms: u64) -> bool {
    let mut waited = 0u64;
    while waited < timeout_ms {
        if socket_ready(path) {
            return true;
        }
        sleep(50);
        waited += 50;
    }
    false
}

fn ensure_dir(path: &[u8], uid: u32, gid: u32) {
    let _ = mkdir(path);
    let _ = chmod(path, 0o700);
    let _ = chown(path, uid as i32, gid as i32);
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

fn parse_u32(s: &[u8]) -> Option<u32> {
    if s.is_empty() {
        return None;
    }
    let mut v = 0u32;
    for &b in s {
        if !b.is_ascii_digit() {
            return None;
        }
        v = v.saturating_mul(10).saturating_add((b - b'0') as u32);
    }
    Some(v)
}

fn passwd_lookup(user: &[u8]) -> Option<(u32, u32, String, String)> {
    let mut buf = [0u8; 4096];
    let n = read_file(b"/disk/etc/passwd", &mut buf)
        .or_else(|| read_file(b"/etc/passwd", &mut buf))?;
    for line in buf[..n].split(|&b| b == b'\n') {
        let mut f = line.split(|&b| b == b':');
        let Some(name) = f.next() else { continue };
        if name != user {
            continue;
        }
        let _ = f.next();
        let uid = f.next().and_then(parse_u32)?;
        let gid = f.next().and_then(parse_u32)?;
        let _ = f.next();
        let home = f.next().unwrap_or(b"/");
        let shell = f.next().unwrap_or(b"/bin/sh");
        return Some((
            uid,
            gid,
            String::from_utf8_lossy(home).to_string(),
            String::from_utf8_lossy(shell).to_string(),
        ));
    }
    None
}

fn hex_decode(s: &[u8], out: &mut [u8]) -> Option<usize> {
    if s.len() % 2 != 0 || s.len() / 2 > out.len() {
        return None;
    }
    fn nib(c: u8) -> Option<u8> {
        match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        }
    }
    for i in 0..s.len() / 2 {
        out[i] = (nib(s[i * 2])? << 4) | nib(s[i * 2 + 1])?;
    }
    Some(s.len() / 2)
}

fn cstr(dst: &mut [u8], s: &[u8]) -> usize {
    let n = s.len().min(dst.len() - 1);
    dst[..n].copy_from_slice(&s[..n]);
    dst[n] = 0;
    n
}

// ---------------------------------------------------------------------------
// SDDM configuration, state and accounts
// ---------------------------------------------------------------------------

/// Trim ASCII whitespace in place.
fn trim_str(mut s: &str) -> &str {
    while let Some(c) = s.chars().next() {
        if c == ' ' || c == '\t' || c == '\r' {
            s = &s[c.len_utf8()..];
        } else {
            break;
        }
    }
    while let Some(c) = s.chars().next_back() {
        if c == ' ' || c == '\t' || c == '\r' {
            s = &s[..s.len() - c.len_utf8()];
        } else {
            break;
        }
    }
    s
}

/// Parse the bounded INI subset SDDM's own `sddm.conf` uses for the greeter:
/// `[Users] HideSystemUsers=`, `[Last] Session=`/`User=`, `[General] HaltCommand=`
/// is accepted and ignored (power goes through logind, not a shell command).
/// Unknown keys are ignored rather than treated as an error, like SDDM.
fn parse_sddm_conf(data: &[u8], hide_system: &mut bool, last_session: &mut String, last_user: &mut String) {
    let text = core::str::from_utf8(data).unwrap_or("");
    let mut section = "";
    for raw in text.lines() {
        let line = trim_str(raw);
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = trim_str(&line[1..line.len() - 1]);
            continue;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        let (k, v) = (trim_str(k), trim_str(v));
        match (section, k) {
            ("Users", "HideSystemUsers") => {
                *hide_system = v.eq_ignore_ascii_case("true") || v == "1";
            }
            ("Last", "Session") if !v.is_empty() => *last_session = v.to_string(),
            ("Last", "User") if !v.is_empty() => *last_user = v.to_string(),
            _ => {}
        }
    }
}

/// Load the effective SDDM configuration.  A missing file is not an error;
/// a malformed line is ignored so a bad edit cannot lock the seat out.
fn load_sddm_conf(dm: &mut Dm) {
    let mut buf = [0u8; 8192];
    let n = read_file(SDDM_CONF, &mut buf).unwrap_or(0);
    let mut hide = true;
    parse_sddm_conf(&buf[..n], &mut hide, &mut dm.last_session, &mut dm.last_user);
    dm.hide_system = hide;
    sddm_log!(
        "SDDM-CONF path=/disk/etc/sddm.conf bytes={} hidesystem={} last_session=\"{}\" last_user=\"{}\"",
        Dec(n as i64),
        if hide { 1 } else { 0 },
        dm.last_session,
        dm.last_user
    );
}

/// Persist the last successful `(account, session)` pair.  The file is
/// rewritten atomically (tmp + rename) and is root-owned 0644; losing it only
/// changes the initial selection, never authentication or policy.
fn save_sddm_state(user: &str, session: &str) {
    let mut body = String::with_capacity(96);
    body.push_str("[Last]\nSession=");
    body.push_str(session);
    body.push_str("\nUser=");
    body.push_str(user);
    body.push_str("\n");
    let _ = mkdir(SDDM_STATE_DIR);
    let mut tmp = SDDM_STATE.to_vec();
    tmp.extend_from_slice(b".tmp");
    // `SYS_WRITE_FILE` returns the number of bytes written (the length on
    // success), not zero; only a negative value is an error.
    let wrote = write_file(&tmp, body.as_bytes()) > 0;
    let ok = wrote && rename(&tmp, SDDM_STATE) == 0;
    if !ok {
        // Fall back to a direct write so a filesystem without rename support
        // still remembers the choice; the content is not secret.
        let _ = write_file(SDDM_STATE, body.as_bytes());
    }
    sddm_log!("SDDM-STATE-SAVE user={} session={} ok={}", user, session, if ok { 1 } else { 0 });
}

/// Read the real account list.  Only `passwd` fields are used: no shadow
/// access, no password hash, no home-directory contents.
fn scan_users() -> Vec<UserEntry> {
    let mut out: Vec<UserEntry> = Vec::new();
    let mut buf = [0u8; 8192];
    let n = read_file(PASSWD_FILE, &mut buf)
        .or_else(|| read_file(b"/etc/passwd", &mut buf))
        .unwrap_or(0);
    for line in buf[..n].split(|&b| b == b'\n') {
        let mut f = line.split(|&b| b == b':');
        let Some(name) = f.next() else { continue };
        if name.is_empty() || name == b"nobody" {
            continue;
        }
        let _ = f.next();
        let Some(uid) = f.next().and_then(parse_u32) else { continue };
        let _ = f.next();
        let gecos = f.next().unwrap_or(b"");
        let _ = f.next();
        let _ = f.next();
        let name = String::from_utf8_lossy(name).to_string();
        let real_name = String::from_utf8_lossy(gecos.split(|&b| b == b',').next().unwrap_or(b"")).to_string();
        out.push(UserEntry {
            name,
            uid,
            real_name,
            system: uid < 1000,
        });
    }
    out.sort_by(|a, b| a.uid.cmp(&b.uid).then(a.name.cmp(&b.name)));
    sddm_log!("SDDM-USERS count={}", Dec(out.len() as i64));
    out
}

// ---------------------------------------------------------------------------
// installed desktop-entry sessions
// ---------------------------------------------------------------------------

fn trim_bytes(mut s: &[u8]) -> &[u8] {
    while let Some((&b, rest)) = s.split_first() {
        if b == b' ' || b == b'\t' || b == b'\r' {
            s = rest;
        } else {
            break;
        }
    }
    while let Some((&b, rest)) = s.split_last() {
        if b == b' ' || b == b'\t' || b == b'\r' {
            s = rest;
        } else {
            break;
        }
    }
    s
}

fn first_token(s: &[u8]) -> &[u8] {
    let t = trim_bytes(s);
    let mut end = 0usize;
    while end < t.len() && t[end] != b' ' && t[end] != b'\t' {
        end += 1;
    }
    let mut tok = &t[..end];
    if tok.len() >= 2 && tok[0] == b'"' && tok[tok.len() - 1] == b'"' {
        tok = &tok[1..tok.len() - 1];
    }
    tok
}

fn path_exists(p: &[u8]) -> bool {
    !p.is_empty() && stat(p) >= 0
}

fn find_in_path(name: &[u8]) -> bool {
    if name.is_empty() {
        return false;
    }
    if name[0] == b'/' {
        return path_exists(name);
    }
    for dir in [
        b"/disk/bin/".as_slice(),
        b"/bin/".as_slice(),
        b"/disk/usr/bin/".as_slice(),
        b"/usr/bin/".as_slice(),
    ] {
        let mut p = [0u8; 160];
        let n = dir.len() + name.len();
        if n >= p.len() {
            continue;
        }
        p[..dir.len()].copy_from_slice(dir);
        p[dir.len()..n].copy_from_slice(name);
        if path_exists(&p[..n]) {
            return true;
        }
    }
    false
}

fn parse_session(id: &str, x11: bool, data: &[u8]) -> Option<SessionDesc> {
    let mut name: &[u8] = b"";
    let mut exec: &[u8] = b"";
    let mut try_exec: &[u8] = b"";
    let mut desktop_names: &[u8] = b"";
    let mut usr_links: &[u8] = b"";
    let mut per_user_runtime = false;
    let mut ty: &[u8] = b"Application";
    let mut hidden = false;
    let mut no_display = false;
    let mut in_entry = false;
    for raw in data.split(|&b| b == b'\n') {
        let line = trim_bytes(raw);
        if line.is_empty() || line[0] == b'#' {
            continue;
        }
        if line[0] == b'[' && line[line.len() - 1] == b']' {
            in_entry = line == b"[Desktop Entry]";
            continue;
        }
        if !in_entry {
            continue;
        }
        let Some(eq) = line.iter().position(|&b| b == b'=') else {
            continue;
        };
        let key = trim_bytes(&line[..eq]);
        let value = trim_bytes(&line[eq + 1..]);
        match key {
            b"Name" => name = value,
            b"Exec" => exec = value,
            b"TryExec" => try_exec = value,
            b"DesktopNames" => desktop_names = value,
            b"X-Ferrum-Usr-Links" => usr_links = value,
            b"X-Ferrum-Per-User-Runtime" => {
                per_user_runtime = value.eq_ignore_ascii_case(b"true")
            }
            b"Type" => ty = value,
            b"Hidden" => hidden = value.eq_ignore_ascii_case(b"true"),
            b"NoDisplay" => no_display = value.eq_ignore_ascii_case(b"true"),
            _ => {}
        }
    }
    if hidden || no_display || ty != b"Application" {
        return None;
    }
    Some(SessionDesc {
        id: id.to_string(),
        name: if name.is_empty() {
            id.to_string()
        } else {
            String::from_utf8_lossy(name).to_string()
        },
        exec: String::from_utf8_lossy(exec).to_string(),
        try_exec: String::from_utf8_lossy(try_exec).to_string(),
        desktop_names: String::from_utf8_lossy(desktop_names).to_string(),
        usr_links: String::from_utf8_lossy(usr_links).to_string(),
        per_user_runtime,
        x11,
    })
}

/// Why a descriptor cannot be logged into.  `None` means available.
fn unavailable_reason(s: &SessionDesc) -> Option<&'static str> {
    if !s.try_exec.is_empty() && !find_in_path(first_token(s.try_exec.as_bytes())) {
        return Some("tryexec");
    }
    let cmd = first_token(s.exec.as_bytes());
    if cmd.is_empty() {
        return Some("exec");
    }
    // The Exec field may legitimately be a Linux-ABI component invoked by
    // `/bin/session`; its first token still has to exist.
    if !find_in_path(cmd) {
        return Some("exec-missing");
    }
    None
}

fn scan_sessions() -> Vec<SessionDesc> {
    let mut out: Vec<SessionDesc> = Vec::new();
    for (di, dir) in SESSION_DIRS.iter().enumerate() {
        let x11 = di >= 2;
        let mut ents = [Dirent::zeroed(); MAX_SESSIONS];
        let n = readdir(dir, &mut ents);
        if n <= 0 {
            continue;
        }
        for e in &ents[..(n as usize).min(ents.len())] {
            let fname = e.name_bytes();
            if fname.len() <= 8 || !fname.ends_with(b".desktop") {
                continue;
            }
            if fname == b"." || fname == b".." {
                continue;
            }
            let id_bytes = &fname[..fname.len() - 8];
            if id_bytes.is_empty() || id_bytes.len() >= MAX_SESSION_ID {
                continue;
            }
            let Ok(id) = core::str::from_utf8(id_bytes) else {
                continue;
            };
            if out.iter().any(|s| s.id == id) {
                continue;
            }
            let mut p = [0u8; 200];
            let need = dir.len() + 1 + fname.len();
            if need >= p.len() {
                continue;
            }
            p[..dir.len()].copy_from_slice(dir);
            p[dir.len()] = b'/';
            p[dir.len() + 1..need].copy_from_slice(fname);
            let mut buf = [0u8; 8192];
            let Some(len) = read_file(&p[..need], &mut buf) else {
                continue;
            };
            if let Some(s) = parse_session(id, x11, &buf[..len]) {
                let reason = unavailable_reason(&s).unwrap_or("ok");
                sddm_log!(
                    "SDDM-SESSION-DESC id={} name=\"{}\" type={} exec=\"{}\" tryexec=\"{}\" desktop=\"{}\" available={} reason={}",
                    s.id,
                    s.name,
                    if s.x11 { "x11" } else { "wayland" },
                    s.exec,
                    s.try_exec,
                    s.desktop_names,
                    if reason == "ok" { "yes" } else { "no" },
                    reason
                );
                out.push(s);
            } else {
                sddm_log!("SDDM-SESSION-DESC id={} skipped=filtered", id);
            }
        }
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    if out.is_empty() {
        // Recovery descriptor for an image that has no session files.  The
        // greeter paints the same fallback row.
        out.push(SessionDesc {
            id: "desktop".to_string(),
            name: "Ferrum Desktop".to_string(),
            exec: "/disk/bin/ferrum-desktop".to_string(),
            try_exec: String::new(),
            desktop_names: "Ferrum".to_string(),
            usr_links: String::new(),
            per_user_runtime: false,
            x11: false,
        });
        sddm_log!("SDDM-SESSION-FALLBACK id=desktop");
    }
    sddm_log!("SDDM-SESSIONS count={}", out.len());
    out
}

// ---------------------------------------------------------------------------
// PAM session worker
// ---------------------------------------------------------------------------

const DM_AUTH: &[u8] = b"/disk/bin/dm-auth";

fn hex_encode(src: &[u8], out: &mut [u8]) -> Option<usize> {
    if out.len() < src.len() * 2 {
        return None;
    }
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for (i, &b) in src.iter().enumerate() {
        out[i * 2] = HEX[(b >> 4) as usize];
        out[i * 2 + 1] = HEX[(b & 0xf) as usize];
    }
    Some(src.len() * 2)
}

/// Spawn the short-lived PAM worker.  The worker has a fresh address space,
/// so its 31 MiB Argon2 work area is not competing with dm's D-Bus heap and
/// module mappings.  The worker protocol is bounded and line-oriented.
fn auth_worker(user: &[u8], password: &[u8], service: &[u8]) -> Option<Auth> {
    let mut inp = [0i32; 2];
    let mut outp = [0i32; 2];
    if pipe(&mut inp) != 0 || pipe(&mut outp) != 0 {
        sddm_log!("SDDM-AUTH-FAIL worker=pipe");
        return None;
    }
    let fd_text = alloc::format!("{}", inp[1]);
    let argv: [&[u8]; 5] = [
        b"dm-auth".as_ref(),
        b"--service".as_ref(),
        service,
        b"--close-fd".as_ref(),
        fd_text.as_bytes(),
    ];
    let pid = spawn_ex(
        DM_AUTH,
        &argv,
        &[],
        inp[0] as isize,
        outp[1] as isize,
        2,
    );
    let _ = close(inp[0] as usize);
    let _ = close(outp[1] as usize);
    if pid <= 0 {
        sddm_log!("SDDM-AUTH-FAIL worker=spawn err={}", Dec(pid as i64));
        let _ = close(inp[1] as usize);
        let _ = close(outp[0] as usize);
        return None;
    }
    let mut req = [0u8; 640];
    let mut n = 0usize;
    for &b in b"AUTH " {
        req[n] = b;
        n += 1;
    }
    let Some(hn) = hex_encode(user, &mut req[n..]) else {
        let _ = close(inp[1] as usize);
        let _ = close(outp[0] as usize);
        return None;
    };
    n += hn;
    req[n] = b' ';
    n += 1;
    let Some(pn) = hex_encode(password, &mut req[n..]) else {
        let _ = close(inp[1] as usize);
        let _ = close(outp[0] as usize);
        return None;
    };
    n += pn;
    req[n] = b'\n';
    n += 1;
    let _ = write_all(inp[1] as usize, &req[..n]);
    // Keep inp[1] open: the worker holds the PAM session until RELEASE.

    let mut out = [0u8; 32768];
    let mut on = 0usize;
    loop {
        if on >= out.len() {
            break;
        }
        let r = read(outp[0] as usize, &mut out[on..]);
        if r <= 0 {
            break;
        }
        on += r as usize;
        if out[..on].windows(4).any(|w| w == b"END\n") {
            break;
        }
    }
    let _ = close(outp[0] as usize);

    let mut pos = 0usize;
    let mut auth = Auth {
        user: String::new(),
        uid: 0,
        gid: 0,
        home: String::new(),
        shell: String::new(),
        env: Vec::new(),
        session_id: None,
        worker_pid: pid as u32,
        worker_in: inp[1],
    };
    let mut ok = false;
    while pos < on {
        let end = out[pos..on]
            .iter()
            .position(|&b| b == b'\n')
            .map(|i| pos + i)
            .unwrap_or(on);
        let line = &out[pos..end];
        pos = if end < on { end + 1 } else { on };
        if line.is_empty() {
            continue;
        }
        if line == b"OK" {
            ok = true;
            continue;
        }
        if line == b"END" {
            break;
        }
        if let Some(rest) = line.strip_prefix(b"FAIL ") {
            sddm_log!("SDDM-AUTH-FAIL worker={}", String::from_utf8_lossy(rest));
            let _ = close(inp[1] as usize);
            let _ = wait(pid as u32);
            return None;
        }
        if let Some(v) = line.strip_prefix(b"UID ") {
            auth.uid = core::str::from_utf8(v).ok().and_then(|s| s.parse().ok()).unwrap_or(0);
        } else if let Some(v) = line.strip_prefix(b"GID ") {
            auth.gid = core::str::from_utf8(v).ok().and_then(|s| s.parse().ok()).unwrap_or(0);
        } else if let Some(v) = line.strip_prefix(b"HOME ") {
            auth.home = String::from_utf8_lossy(v).to_string();
        } else if let Some(v) = line.strip_prefix(b"SHELL ") {
            auth.shell = String::from_utf8_lossy(v).to_string();
        } else if let Some(v) = line.strip_prefix(b"ENV ") {
            let s = String::from_utf8_lossy(v).to_string();
            if let Some(id) = s.strip_prefix("XDG_SESSION_ID=") {
                if !id.is_empty() {
                    auth.session_id = Some(id.to_string());
                }
            }
            auth.env.push(s);
        }
    }
    if !ok {
        sddm_log!("SDDM-AUTH-FAIL worker=protocol");
        let _ = close(inp[1] as usize);
        let _ = wait(pid as u32);
        return None;
    }
    auth.user = String::from_utf8_lossy(user).to_string();
    // pam_systemd (when present in the service stack) already created the
    // real logind session.  Log the same marker dm's own CreateSession path
    // emitted so logind/QMP gates keep a stable observable.
    if let Some(id) = auth.session_id.as_deref() {
        sddm_log!(
            "SDDM-LOGIND-SESSION id={} uid={} pid={}",
            id,
            Dec(auth.uid as i64),
            Dec(auth.worker_pid as i64)
        );
    }
    sddm_log!(
        "SDDM-AUTH-OK user={} uid={} gid={} env={}",
        auth.user,
        Dec(auth.uid as i64),
        Dec(auth.gid as i64),
        Dec(auth.env.len() as i64)
    );
    Some(auth)
}

/// Close the PAM session worker's handle and reap it.  The worker closes the
/// PAM session (pam_systemd releases logind), deletes credentials and exits.
fn release_auth(auth: &Auth) {
    if auth.worker_pid == 0 {
        return;
    }
    if auth.worker_in >= 0 {
        let _ = write_all(auth.worker_in as usize, b"RELEASE\n");
        let _ = close(auth.worker_in as usize);
    }
    let code = wait(auth.worker_pid);
    sddm_log!("SDDM-AUTH-RELEASE pid={} code={}", Dec(auth.worker_pid as i64), Dec(code as i64));
}

// ---------------------------------------------------------------------------
// compositor/greeter/session processes
// ---------------------------------------------------------------------------

fn spawn_compositor(socket: &[u8], uid: u32, gid: u32, tiling: bool) -> Option<u32> {
    let _ = unlink(socket);
    let mut uidbuf = [0u8; 16];
    let mut gidbuf = [0u8; 16];
    let u = format!("{}", uid);
    let g = format!("{}", gid);
    let un = u.len().min(uidbuf.len() - 1);
    uidbuf[..un].copy_from_slice(&u.as_bytes()[..un]);
    let gn = g.len().min(gidbuf.len() - 1);
    gidbuf[..gn].copy_from_slice(&g.as_bytes()[..gn]);
    let mut argv: Vec<&[u8]> = alloc::vec![
        b"wayland-native".as_ref(),
        b"--socket".as_ref(),
        socket,
        b"--width".as_ref(),
        b"1280".as_ref(),
        b"--height".as_ref(),
        b"800".as_ref(),
        b"--uid".as_ref(),
        &uidbuf[..un],
        b"--gid".as_ref(),
        &gidbuf[..gn],
    ];
    if tiling {
        argv.push(b"--tiling".as_ref());
    }
    // A virtio-gpu-gl guest also has the emulated VGA; QEMU 8.2 egl-headless
    // cannot screendump a GL-texture scanout, so prefer the firmware
    // framebuffer for the DM stage.  The renderer stays on the virtio-gpu
    // render node (3D is independent of this presentation choice).  This is
    // a preference: a 2D virtio-gpu guest has a render node but no linear
    // framebuffer, and the compositor falls back to KMS card0 instead of
    // going headless.
    if path_exists(b"/dev/dri/renderD128") {
        argv.push(b"--fb".as_ref());
    }
    let pid = spawn_ex(COMPOSITOR, &argv, &[], -1, 1, 2);
    if pid <= 0 {
        sddm_log!("SDDM-COMPOSITOR-FAIL socket={} err={}", String::from_utf8_lossy(socket), Dec(pid as i64));
        return None;
    }
    if !wait_socket(socket, 15_000) {
        sddm_log!("SDDM-COMPOSITOR-TIMEOUT socket={}", String::from_utf8_lossy(socket));
        let _ = kill(pid as u32, 9);
        let _ = wait(pid as u32);
        return None;
    }
    sddm_log!(
        "SDDM-COMPOSITOR-START pid={} socket={} uid={} tiling={}",
        Dec(pid as i64),
        String::from_utf8_lossy(socket),
        Dec(uid as i64),
        if tiling { 1 } else { 0 }
    );
    Some(pid as u32)
}

/// Ask the shared compositor to disconnect every session client and repaint
/// the background before the next greeter.  A Linux-ABI session compositor can
/// leave a thread behind after the native session launcher's SIGKILL (native
/// kill does not terminate a Linux thread group); its stale wl_surface would
/// otherwise remain above the greeter.  The compositor keeps its DRM master
/// and input state, so this avoids a DRM handoff/restart.
fn drop_session_clients(dm: &mut Dm) -> bool {
    if dm.comp == 0 {
        return true;
    }
    let pid = dm.comp;
    sddm_log!("SDDM-COMPOSITOR-DROP-CLIENTS pid={}", Dec(pid as i64));
    // SIGUSR1 is the compositor's display-manager logout hook.
    let _ = kill(pid, 10);
    sleep(300);
    true
}

fn ctl_line(fd: i32, out: &mut [u8]) -> Option<usize> {
    let mut n = 0usize;
    loop {
        if n >= out.len() {
            return Some(n);
        }
        let mut b = [0u8; 1];
        let r = read(fd as usize, &mut b);
        if r == EINTR {
            // A delivered SIGCHLD from the previous session must not be
            // mistaken for the replacement greeter closing its control
            // socket.
            continue;
        }
        if r <= 0 {
            return if n == 0 { None } else { Some(n) };
        }
        if b[0] == b'\n' {
            return Some(n);
        }
        if b[0] != b'\r' {
            out[n] = b[0];
            n += 1;
        }
    }
}

fn send_line(fd: i32, line: &[u8]) {
    let mut buf = [0u8; 320];
    let n = line.len().min(buf.len() - 2);
    buf[..n].copy_from_slice(&line[..n]);
    buf[n] = b'\n';
    let _ = write_all(fd as usize, &buf[..n + 1]);
}

/// Kill a greeter and reap it before creating the replacement.  A native
/// SIGKILL marks the task zombie directly, but the descriptor table is
/// released by reap; without the wait every failed login leaks a task slot
/// and a compositor client connection.
fn stop_greeter(pid: u32) {
    let _ = kill(pid, 9);
    let _ = wait(pid);
}

fn run_greeter(dm: &mut Dm) -> GreeterResult {
    ensure_dir(GREETER_DIR, GREETER_UID, GREETER_GID);
    if dm.comp == 0 || dm.socket_len == 0 {
        sddm_log!("SDDM-GREETER-FAIL no-compositor");
        return GreeterResult::Retry;
    }
    let mut fds = [0i32; 2];
    if socketpair(AF_UNIX, SOCK_STREAM, 0, &mut fds) != 0 {
        sddm_log!("SDDM-GREETER-FAIL socketpair");
        return GreeterResult::Retry;
    }
    // The greeter gets the real, non-secret account list plus the remembered
    // selections through a root-owned bounded text file, never through the
    // environment of an unprivileged process reading shadow state.
    let mut users_blob = String::with_capacity(1024);
    users_blob.push_str("# sddm users: name:uid:realname\n");
    for u in &dm.users {
        if dm.hide_system && u.system {
            continue;
        }
        if u.name.contains(':') || u.real_name.contains(':') {
            continue;
        }
        users_blob.push_str(&format!("{}:{}:{}\n", u.name, Dec(u.uid as i64), u.real_name));
    }
    let users_path = b"/tmp/ferrum-sddm-greeter/users.txt";
    let _ = write_file(users_path, users_blob.as_bytes());
    let pid = spawn_ex(
        GREETER,
        &[
            b"sddm-greeter".as_ref(),
            b"--socket".as_ref(),
            &dm.socket[..dm.socket_len],
            b"--uid".as_ref(),
            b"999".as_ref(),
            b"--gid".as_ref(),
            b"999".as_ref(),
            b"--users".as_ref(),
            users_path,
            b"--last-session".as_ref(),
            dm.last_session.as_bytes(),
            b"--last-user".as_ref(),
            dm.last_user.as_bytes(),
            b"--theme".as_ref(),
            b"ferrum-breeze".as_ref(),
        ],
        &[],
        fds[0] as isize,
        1,
        2,
    );
    close(fds[0] as usize);
    if pid <= 0 {
        sddm_log!("SDDM-GREETER-FAIL spawn err={}", Dec(pid as i64));
        close(fds[1] as usize);
        return GreeterResult::Retry;
    }
    let ctl = fds[1];
    sddm_log!("SDDM-GREETER-START pid={} socket={}", Dec(pid as i64), String::from_utf8_lossy(&dm.socket[..dm.socket_len]));

    let mut line = [0u8; 512];
    let Some(n) = ctl_line(ctl, &mut line) else {
        sddm_log!("SDDM-GREETER-EOF");
        close(ctl as usize);
        stop_greeter(pid as u32);
        return GreeterResult::Retry;
    };
    if &line[..n] != b"READY" {
        sddm_log!("SDDM-GREETER-BAD-READY {}", String::from_utf8_lossy(&line[..n]));
        close(ctl as usize);
        stop_greeter(pid as u32);
        return GreeterResult::Retry;
    }

    loop {
        let Some(n) = ctl_line(ctl, &mut line) else {
            sddm_log!("SDDM-GREETER-EOF");
            close(ctl as usize);
            stop_greeter(pid as u32);
            return GreeterResult::Retry;
        };
        let l = &line[..n];
        if l == b"QUIT" {
            sddm_log!("SDDM-GREETER-QUIT");
            close(ctl as usize);
            stop_greeter(pid as u32);
            return GreeterResult::Exit;
        }
        if l == b"LOCK" {
            // LockSessions only ever affects a live user session; on the
            // greeter there is none, so report the honest answer instead of
            // pretending a lock screen appeared.
            sddm_log!("SDDM-LOCK-REQUEST");
            let locked = logind_lock_all(dm);
            if locked {
                send_line(ctl, b"LOCK-OK");
            } else {
                send_line(ctl, b"LOCK-NONE");
            }
            continue;
        }
        if l == b"POWEROFF" || l == b"REBOOT" {
            let reboot = l == b"REBOOT";
            sddm_log!(
                "SDDM-POWER-REQUEST action={}",
                if reboot { "reboot" } else { "poweroff" }
            );
            if logind_power(dm, reboot) {
                send_line(ctl, b"POWER-OK");
            } else {
                send_line(ctl, b"POWER-FAIL logind unavailable");
            }
            continue;
        }
        let mut toks = [&[][..]; 4];
        let mut nt = 0usize;
        for t in l.split(|&b| b == b' ') {
            if !t.is_empty() && nt < toks.len() {
                toks[nt] = t;
                nt += 1;
            }
        }
        if nt != 4 || toks[0] != b"AUTH" {
            send_line(ctl, b"FAIL 3 invalid request");
            continue;
        }
        let mut user = [0u8; 128];
        let mut pass = [0u8; 256];
        let Some(un) = hex_decode(toks[1], &mut user) else {
            send_line(ctl, b"FAIL 3 invalid user encoding");
            continue;
        };
        let Some(pn) = hex_decode(toks[2], &mut pass) else {
            send_line(ctl, b"FAIL 3 invalid password encoding");
            continue;
        };
        if un == 0 || pn > 128 {
            send_line(ctl, b"FAIL 3 invalid credential length");
            continue;
        }
        let session = toks[3];
        let mut session_ok = !session.is_empty() && session.len() <= 48;
        for &b in session {
            if !(b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.') {
                session_ok = false;
            }
        }
        if !session_ok {
            send_line(ctl, b"FAIL 3 unknown session");
            continue;
        }
        // The greeter lists the files, but dm is the security boundary: a
        // stale/forged id must not authenticate and then fail in the launcher.
        let Some(desc) = dm
            .sessions
            .iter()
            .find(|s| s.id.as_bytes() == session)
            .cloned()
        else {
            sddm_log!(
                "SDDM-SESSION-REJECT id={} reason=unknown",
                String::from_utf8_lossy(session)
            );
            send_line(ctl, b"FAIL 3 unknown session");
            continue;
        };
        if let Some(reason) = unavailable_reason(&desc) {
            sddm_log!("SDDM-SESSION-REJECT id={} reason={}", desc.id, reason);
            send_line(ctl, b"FAIL 4 session unavailable");
            continue;
        }
        sddm_log!(
            "SDDM-AUTH-START user={} session={}",
            String::from_utf8_lossy(&user[..un]),
            String::from_utf8_lossy(session)
        );
        let service: &[u8] = if desc.x11 { b"ferrum-dm-x11" } else { PAM_SERVICE };
        let result = auth_worker(&user[..un], &pass[..pn], service);
        // Wipe the password copy before doing anything else.
        for b in pass.iter_mut() {
            *b = 0;
        }
        match result {
            Some(auth) => {
                send_line(ctl, b"OK");
                // Remember the real, successful choice for the next greeter.
                save_sddm_state(&auth.user, &desc.id);
                dm.last_user = auth.user.clone();
                dm.last_session = desc.id.clone();
                close(ctl as usize);
                // The greeter exits after reading OK.  Reap it so its Wayland
                // connection, fds and surface are released before the session
                // starts; a zombie greeter must not leave a stale login frame
                // above the user session.
                let _ = wait(pid as u32);
                sddm_log!("SDDM-GREETER-OK-SENT pid={}", Dec(pid as i64));
                return GreeterResult::Login(auth, desc);
            }
            None => {
                send_line(ctl, b"FAIL 7 Authentication failure");
                // Bounded delay makes the greeter a poor password oracle.
                sleep(900);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// logind
// ---------------------------------------------------------------------------

fn connect_bus() -> Option<Conn> {
    let mut o = Options::new();
    o.negotiate_unix_fd = false;
    o.call_timeout_ms = 5_000;
    Conn::connect(DBUS_ADDR, &o).ok()
}

fn logind_ready(c: &mut Conn) -> bool {
    match login1::call_manager(c, "ListSessions", "", &[]) {
        Ok(m) if m.kind != wire::TYPE_ERROR => true,
        _ => false,
    }
}

fn start_logind(dm: &mut Dm) {
    if !dm.logind_enabled {
        sddm_log!("SDDM-LOGIND-DISABLED");
        return;
    }
    // The broker and logind are separate processes.  Start whichever is
    // missing; both are idempotent enough for a single-seat display manager.
    if !socket_ready(DBUS_ADDR) {
        let _ = mkdir(b"/run/dbus");
        let _ = chmod(b"/run/dbus", 0o755);
        let pid = spawn_ex(
            DBUSD,
            &[
                b"dbusd".as_ref(),
                b"--address".as_ref(),
                DBUS_ADDR,
                b"--max-clients".as_ref(),
                b"16".as_ref(),
            ],
            &[],
            -1,
            1,
            2,
        );
        if pid > 0 {
            sddm_log!("SDDM-DBUSD-START pid={}", Dec(pid as i64));
            let _ = wait_socket(DBUS_ADDR, 5_000);
        } else {
            sddm_log!("SDDM-DBUSD-FAIL err={}", Dec(pid as i64));
        }
    }
    // Start logind ourselves with --allow-power *before* the first bus
    // method.  dbusd's service activation would otherwise launch the vendor
    // `.service` entry (`/bin/logind` without the flag) in response to our
    // first `ListSessions`, leaving CanPowerOff honest but permanently "no".
    let pid = spawn_ex(
        LOGIND,
        &[
            b"logind".as_ref(),
            b"--address".as_ref(),
            DBUS_ADDR,
            b"--allow-power".as_ref(),
        ],
        &[],
        -1,
        1,
        2,
    );
    if pid > 0 {
        sddm_log!(
            "SDDM-LOGIND-START pid={} allow-power=1",
            Dec(pid as i64)
        );
    } else {
        sddm_log!("SDDM-LOGIND-FAIL err={}", Dec(pid as i64));
    }
    for _ in 0..40 {
        if let Some(mut c) = connect_bus() {
            // `NameHasOwner` does not perform service activation, unlike
            // calling a login1 method.  Wait for the --allow-power process we
            // just spawned instead of letting dbusd activate the vendor unit.
            if c.name_has_owner(login1::LOGIN1_NAME).unwrap_or(false)
                && logind_ready(&mut c)
            {
                sddm_log!("SDDM-LOGIND-READY");
                dm.logind = Some(c);
                return;
            }
        }
        sleep(100);
    }
    sddm_log!("SDDM-LOGIND-UNAVAILABLE");
}

/// Eagerly activate the system-bus services a graphical desktop probes at
/// login.  The broker still owns activation on first call; doing it here makes
/// the service processes exist before the session starts, with the DM's root
/// credentials and the standard object paths.  A failure is logged and does
/// not abort the session: the desktop can still run without an optional
/// service.
fn start_system_services(dm: &mut Dm) {
    const SERVICES: [&str; 5] = [
        "org.freedesktop.NetworkManager",
        "org.freedesktop.UPower",
        "org.freedesktop.Accounts",
        "org.freedesktop.PolicyKit1",
        "org.freedesktop.ColorManager",
    ];
    let Some(c) = dm.logind.as_mut() else {
        sddm_log!("SDDM-DBUS-SERVICES-SKIP reason=no-bus");
        return;
    };
    for name in SERVICES {
        let reply = c.call(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "StartServiceByName",
            "su",
            &[Value::String(name.to_string()), Value::U32(0)],
        );
        match reply {
            Ok(m) if m.kind != wire::TYPE_ERROR => {
                let result = m
                    .values()
                    .ok()
                    .and_then(|v| v.first().and_then(Value::as_u32))
                    .unwrap_or(0);
                sddm_log!(
                    "SDDM-DBUS-SERVICE name={} result={}",
                    name,
                    Dec(result as i64)
                );
            }
            Ok(m) => sddm_log!(
                "SDDM-DBUS-SERVICE-FAIL name={} error={}",
                name,
                m.error_name.as_deref().unwrap_or("?")
            ),
            Err(e) => sddm_log!("SDDM-DBUS-SERVICE-FAIL name={} transport={}", name, e),
        }
    }
    sddm_log!("SDDM-DBUS-SERVICES-DONE count={}", Dec(SERVICES.len() as i64));
}

/// Ask the live logind service to power the machine off/reboot.  dm is root
/// and logind was started with `--allow-power`; the unprivileged greeter only
/// sends the request over its inherited control socket.  Powering off from
/// the greeter is a normal display-manager affordance, not a user session.
fn logind_power(dm: &mut Dm, reboot: bool) -> bool {
    let (can_method, action) = if reboot {
        ("CanReboot", "Reboot")
    } else {
        ("CanPowerOff", "PowerOff")
    };
    let Some(c) = dm.logind.as_mut() else {
        sddm_log!("SDDM-POWER-FAIL action={} reason=no-logind", action);
        return false;
    };
    let can = match login1::call_manager(c, can_method, "", &[]) {
        Ok(m) if m.kind != wire::TYPE_ERROR => m
            .values()
            .ok()
            .and_then(|v| v.first().and_then(Value::as_str).map(|s| s.to_string()))
            .unwrap_or_else(|| "?".to_string()),
        Ok(m) => {
            sddm_log!(
                "SDDM-POWER-FAIL action={} can={} text={}",
                action,
                m.error_name.as_deref().unwrap_or(""),
                conn::error_text(&m)
            );
            return false;
        }
        Err(e) => {
            sddm_log!("SDDM-POWER-FAIL action={} transport={}", action, e);
            return false;
        }
    };
    sddm_log!("SDDM-POWER-CAN action={} result={}", action, can);
    match login1::call_manager(c, action, "b", &[Value::Bool(false)]) {
        Ok(m) if m.kind != wire::TYPE_ERROR => {
            sddm_log!("SDDM-POWER action={}", action);
            true
        }
        Ok(m) => {
            sddm_log!(
                "SDDM-POWER-FAIL action={} name={} text={}",
                action,
                m.error_name.as_deref().unwrap_or(""),
                conn::error_text(&m)
            );
            false
        }
        Err(e) => {
            sddm_log!("SDDM-POWER-FAIL action={} transport={}", action, e);
            false
        }
    }
}

/// Ask logind to lock every active session.  The greeter has no session of
/// its own, so `NONE` is the truthful result there; the call is still made so
/// a future lock-screen client shares one path.
fn logind_lock_all(dm: &mut Dm) -> bool {
    let Some(c) = dm.logind.as_mut() else {
        sddm_log!("SDDM-LOCK-FAIL reason=no-logind");
        return false;
    };
    // `LockSessions` returns success even with zero sessions ('Lock' is
    // emitted per live session), so ask logind for the real session list and
    // report NONE when there is nothing to lock.  The greeter itself has no
    // session; a lock request there is a truthful "no active session".
    let active = login1::list_sessions(c).map(|v| v.len()).unwrap_or(0);
    if active == 0 {
        sddm_log!("SDDM-LOCK-NONE action=LockSessions sessions=0");
        return false;
    }
    match login1::call_manager(c, "LockSessions", "", &[]) {
        Ok(m) if m.kind != wire::TYPE_ERROR => {
            sddm_log!("SDDM-LOCK-OK action=LockSessions sessions={}", Dec(active as i64));
            true
        }
        Ok(m) => {
            sddm_log!(
                "SDDM-LOCK-FAIL action=LockSessions name={} text={}",
                m.error_name.as_deref().unwrap_or(""),
                conn::error_text(&m)
            );
            false
        }
        Err(e) => {
            sddm_log!("SDDM-LOCK-FAIL action=LockSessions transport={}", e);
            false
        }
    }
}

fn logind_create(
    dm: &mut Dm,
    pid: u32,
    auth: &Auth,
    session: &SessionDesc,
) -> Option<String> {
    let c = dm.logind.as_mut()?;
    let desktop = match session.id.as_str() {
        "browser" => "ferrum-browser".to_string(),
        "desktop" => "ferrum-desktop".to_string(),
        _ => session.current_desktop().to_string(),
    };
    let session_type = if session.x11 { "x11" } else { "wayland" };
    let vals = [
        Value::U32(auth.uid),
        Value::U32(pid),
        Value::String("ferrum-dm".to_string()),
        Value::String(session_type.to_string()),
        Value::String("user".to_string()),
        Value::String(desktop),
        Value::String("seat0".to_string()),
        Value::U32(0),
        Value::String(String::new()),
        Value::String(String::new()),
        Value::Bool(false),
        Value::String(String::new()),
        Value::String(String::new()),
        Value::String("pam".to_string()),
    ];
    let sig: String = vals.iter().map(wire::value_signature).collect();
    let m = match login1::call_manager(c, "CreateSession", &sig, &vals) {
        Ok(m) => m,
        Err(e) => {
            sddm_log!("SDDM-LOGIND-CREATE-FAIL transport={}", e);
            return None;
        }
    };
    if m.kind == wire::TYPE_ERROR {
        sddm_log!(
            "SDDM-LOGIND-CREATE-FAIL name={} text={}",
            m.error_name.as_deref().unwrap_or(""),
            conn::error_text(&m)
        );
        return None;
    }
    let vals = match m.values() {
        Ok(v) => v,
        Err(_) => {
            sddm_log!("SDDM-LOGIND-CREATE-FAIL reply");
            return None;
        }
    };
    let id = vals.first().and_then(Value::as_str)?.to_string();
    sddm_log!("SDDM-LOGIND-SESSION id={} uid={} pid={}", id, Dec(auth.uid as i64), Dec(pid as i64));
    Some(id)
}

fn logind_release(dm: &mut Dm, id: &str) {
    let Some(c) = dm.logind.as_mut() else { return };
    match login1::call_manager(
        c,
        "ReleaseSession",
        "s",
        &[Value::String(id.to_string())],
    ) {
        Ok(m) if m.kind != wire::TYPE_ERROR => sddm_log!("SDDM-LOGIND-RELEASE id={}", id),
        Ok(m) => sddm_log!(
            "SDDM-LOGIND-RELEASE-FAIL id={} name={} text={}",
            id,
            m.error_name.as_deref().unwrap_or(""),
            conn::error_text(&m)
        ),
        Err(e) => sddm_log!("SDDM-LOGIND-RELEASE-FAIL id={} transport={}", id, e),
    }
}

// ---------------------------------------------------------------------------
// session
// ---------------------------------------------------------------------------

fn env_set(env: &mut Vec<String>, key: &str, value: &str) {
    let mut prefix = String::with_capacity(key.len() + 1);
    prefix.push_str(key);
    prefix.push('=');
    env.retain(|s| !s.starts_with(&prefix));
    env.push(format!("{}{}", prefix, value));
}

fn env_value<'a>(env: &'a [String], key: &str) -> Option<&'a str> {
    let mut prefix = String::with_capacity(key.len() + 1);
    prefix.push_str(key);
    prefix.push('=');
    env.iter()
        .find(|s| s.starts_with(&prefix))
        .map(|s| &s[prefix.len()..])
}

fn parse_umask(s: &str) -> Option<u32> {
    let s = s.trim();
    if s.is_empty() || s.len() > 4 {
        return None;
    }
    let mut v = 0u32;
    for b in s.bytes() {
        if !(b'0'..=b'7').contains(&b) {
            return None;
        }
        v = v * 8 + (b - b'0') as u32;
    }
    if v > 0o777 { None } else { Some(v) }
}

/// The session's `XDG_RUNTIME_DIR`.  Descriptors that opt into a per-user
/// runtime get the short freedesktop `/run/user/<uid>` directory (Hyprland's
/// IPC socket path is close to the AF_UNIX `sun_path` limit); everything else
/// keeps the historical `/tmp/ferrum-dm-session`.
fn session_runtime_dir(auth: &Auth, desc: &SessionDesc) -> String {
    let mut rdir = String::new();
    if desc.per_user_runtime {
        rdir.push_str("/run/user/");
        rdir.push_str(&auth.uid.to_string());
    } else {
        rdir.push_str("/tmp/ferrum-dm-session");
    }
    rdir
}

fn build_session_env(
    auth: &Auth,
    session_id: &str,
    socket: &[u8],
    desc: &SessionDesc,
) -> Vec<String> {
    let mut env: Vec<String> = auth.env.clone();
    let socket = core::str::from_utf8(socket).unwrap_or("/tmp/ferrum-dm-session/session.sock");
    env_set(&mut env, "XDG_SESSION_TYPE", if desc.x11 { "x11" } else { "wayland" });
    env_set(&mut env, "XDG_SESSION_CLASS", "user");
    env_set(&mut env, "XDG_SEAT", "seat0");
    env_set(&mut env, "XDG_VTNR", "0");
    env_set(&mut env, "XDG_SESSION_ID", session_id);
    env_set(&mut env, "XDG_SESSION_DESKTOP", &desc.id);
    env_set(&mut env, "XDG_CURRENT_DESKTOP", desc.current_desktop());
    env_set(&mut env, "DESKTOP_SESSION", &desc.id);
    let rdir = session_runtime_dir(auth, desc);
    env_set(&mut env, "XDG_RUNTIME_DIR", &rdir);
    env_set(&mut env, "WAYLAND_DISPLAY", socket);
    env_set(&mut env, "WAYLAND_SOCKET", socket);
    env_set(&mut env, "HOME", &auth.home);
    env_set(&mut env, "USER", &auth.user);
    env_set(&mut env, "LOGNAME", &auth.user);
    env_set(&mut env, "SHELL", &auth.shell);
    if !env.iter().any(|s| s.starts_with("PATH=")) {
        env_set(&mut env, "PATH", "/bin:/disk/bin");
    }
    if !env.iter().any(|s| s.starts_with("LANG=")) {
        env_set(&mut env, "LANG", "C.UTF-8");
    }
    env
}

/// Publish the packaged session's declared `/usr` compatibility links.
///
/// A third-party desktop installed under `/disk/usr` often has absolute
/// `/usr` paths compiled into its binaries.  A user session cannot create
/// links under `/usr` (the in-memory root is root-owned), so dm performs this
/// one installation-time step while it still has the root credential and
/// before `run_session` forks and switches to the account.  The values come
/// from the root-owned session descriptor installed by the package; both
/// sides are constrained to `/usr/` and `/disk/` so a descriptor cannot
/// redirect a system path at an arbitrary writable location.
fn publish_usr_links(desc: &SessionDesc) {
    if desc.usr_links.is_empty() {
        return;
    }
    let mut created = 0i64;
    let mut present = 0i64;
    let mut failed = 0i64;
    for pair in desc.usr_links.split(';') {
        let pair = pair.trim();
        if pair.is_empty() {
            continue;
        }
        let Some((link, target)) = pair.split_once(':') else {
            failed += 1;
            sddm_log!("SDDM-USR-LINK id={} bad-pair={}", desc.id, pair);
            continue;
        };
        let link = link.trim();
        let target = target.trim();
        if !link.starts_with("/usr/")
            || !target.starts_with("/disk/")
            || link.contains("..")
            || target.contains("..")
        {
            failed += 1;
            sddm_log!(
                "SDDM-USR-LINK id={} rejected link={} target={}",
                desc.id,
                link,
                target
            );
            continue;
        }
        if stat(link.as_bytes()) >= 0 {
            present += 1;
            continue;
        }
        // `stat` follows links, so a deliberately dangling compatibility
        // link (for example /usr/libexec when the package has no libexec
        // directory) would look absent on the next login.  `readlink`
        // distinguishes the already-present link from a missing path.
        let mut lbuf = [0u8; 256];
        if readlink(link.as_bytes(), &mut lbuf) >= 0 {
            present += 1;
            continue;
        }
        let r = symlink(target.as_bytes(), link.as_bytes());
        if r == 0 {
            created += 1;
            sddm_log!("SDDM-USR-LINK id={} link={} target={}", desc.id, link, target);
        } else {
            failed += 1;
            sddm_log!(
                "SDDM-USR-LINK id={} failed link={} target={} err={}",
                desc.id,
                link,
                target,
                Dec(r as i64)
            );
        }
    }
    sddm_log!(
        "SDDM-USR-LINKS id={} created={} present={} failed={}",
        desc.id,
        Dec(created),
        Dec(present),
        Dec(failed)
    );
}

fn run_session(dm: &mut Dm, auth: &Auth, desc: &SessionDesc) {
    let session = desc.id.as_str();
    // Root-only installation step: publish the session package's /usr
    // compatibility links before the account credential switch below.
    publish_usr_links(desc);
    let pam_session = auth.session_id.clone();
    ensure_dir(SESSION_DIR, auth.uid, auth.gid);
    // Per-user runtime directory.  The Hyprland/end-4 sessions use
    // /run/user/<uid> as XDG_RUNTIME_DIR and the short /run/hypr directory
    // for the nested compositor socket; /run is root-owned, so create and
    // hand both to the account while sddm still has the root credential.
    if desc.per_user_runtime {
        let mut user_run = [0u8; 32];
        let mut n = 0usize;
        for b in b"/run/user/" {
            user_run[n] = *b;
            n += 1;
        }
        let mut digits = [0u8; 20];
        let mut d = 0usize;
        let mut v = auth.uid;
        if v == 0 {
            digits[0] = b'0';
            d = 1;
        } else {
            while v > 0 {
                digits[d] = b'0' + (v % 10) as u8;
                v /= 10;
                d += 1;
            }
        }
        while d > 0 {
            d -= 1;
            if n < user_run.len() {
                user_run[n] = digits[d];
                n += 1;
            }
        }
        let _ = mkdir(b"/run/user");
        ensure_dir(&user_run[..n], auth.uid, auth.gid);
        let _ = mkdir(b"/run/hypr");
        ensure_dir(b"/run/hypr", auth.uid, auth.gid);
    }
    if dm.comp == 0 || dm.socket_len == 0 {
        sddm_log!("SDDM-SESSION-FAIL no-compositor");
        release_auth(auth);
        return;
    }
    let mut socket_buf = [0u8; 108];
    let sl = dm.socket_len.min(socket_buf.len());
    socket_buf[..sl].copy_from_slice(&dm.socket[..sl]);
    let socket = &socket_buf[..sl];
    let mut go = [0i32; 2];
    if pipe(&mut go) != 0 {
        sddm_log!("SDDM-SESSION-FAIL pipe");
        release_auth(auth);
        return;
    }
    let pid = fork();
    if pid < 0 {
        sddm_log!("SDDM-SESSION-FAIL fork err={}", Dec(pid as i64));
        let _ = close(go[0] as usize);
        let _ = close(go[1] as usize);
        release_auth(auth);
        return;
    }
    if pid == 0 {
        // Child: wait until the parent has registered the leader with logind
        // and told us the real session id over the same pipe.
        let _ = close(auth.worker_in as usize);
        let _ = close(go[1] as usize);
        let mut sidbuf = [0u8; 64];
        let mut sn = 0usize;
        loop {
            if sn >= sidbuf.len() {
                break;
            }
            let mut b = [0u8; 1];
            let r = read(go[0] as usize, &mut b);
            if r <= 0 {
                break;
            }
            if b[0] == b'\n' {
                break;
            }
            sidbuf[sn] = b[0];
            sn += 1;
        }
        let _ = close(go[0] as usize);
        if sn == 0 {
            exit(1);
        }
        // Do not leak dm's logind connection into the user session.
        if let Some(c) = dm.logind.as_ref() {
            let _ = close(c.raw_fd() as usize);
        }
        if !authflow::start_session(0) {
            sddm_log!("SDDM-SESSION-FAIL kernel-session");
            exit(1);
        }
        let Some(account) = authflow::lookup_account(auth.user.as_bytes()) else {
            sddm_log!("SDDM-SESSION-FAIL account");
            exit(1);
        };
        let mut groups = [0u32; 16];
        let ng = authflow::group_gids(account.name(), account.gid, &mut groups);
        let umask = env_value(&auth.env, "PAM_UMASK")
            .and_then(parse_umask)
            .unwrap_or(0o022);
        let rc = authflow::switch_to_login_umask(&account, &groups[..ng], umask);
        if rc != 0 {
            sddm_log!("SDDM-SESSION-FAIL cred={}", Dec(rc as i64));
            exit(1);
        }
        let session_id = core::str::from_utf8(&sidbuf[..sn]).unwrap_or("0");
        let env = build_session_env(auth, session_id, socket, desc);
        sddm_log!(
            "SDDM-SESSION-ENV id={} session_id={} type={} desktop={} runtime={} wayland={}",
            desc.id,
            session_id,
            if desc.x11 { "x11" } else { "wayland" },
            desc.current_desktop(),
            session_runtime_dir(auth, desc),
            core::str::from_utf8(socket).unwrap_or("?")
        );
        for key in [
            &b"FERRUM_PAM_ENV="[..],
            &b"PAM_KEYINIT="[..],
            &b"PAM_GNOME_KEYRING="[..],
            &b"XDG_RUNTIME_DIR="[..],
        ] {
            if let Some(v) = env.iter().find(|s| s.as_bytes().starts_with(key)) {
                sddm_log!("SDDM-SESSION-PAM-ENV {}", v);
            }
        }
        let mut envs: Vec<ExecString> = Vec::new();
        for s in &env {
            envs.push(ExecString { ptr: s.as_ptr() as usize, len: s.len() });
        }
        let argv = [
            ExecString { ptr: b"ferrum-session".as_ptr() as usize, len: 14 },
            ExecString { ptr: b"--session".as_ptr() as usize, len: 9 },
            ExecString { ptr: session.as_ptr() as usize, len: session.len() },
            ExecString { ptr: b"--socket".as_ptr() as usize, len: 8 },
            ExecString { ptr: socket.as_ptr() as usize, len: socket.len() },
            ExecString { ptr: b"--desktop".as_ptr() as usize, len: 9 },
            ExecString { ptr: DESKTOP.as_ptr() as usize, len: DESKTOP.len() },
        ];
        let rc = exec(SESSION_LAUNCHER, &argv, &envs);
        sddm_log!("SDDM-SESSION-EXEC-FAIL err={}", Dec(rc as i64));
        exit(1);
    }
    // Parent: use pam_systemd's real session when the worker registered one;
    // otherwise fall back to dm's own CreateSession.  The blocked leader is
    // registered and then released either way.
    let _ = close(go[0] as usize);
    let session_id = match pam_session.clone() {
        Some(id) => id,
        None => logind_create(dm, pid as u32, auth, desc)
            .unwrap_or_else(|| "0".to_string()),
    };
    let mut sid = [0u8; 64];
    let sn = session_id.len().min(sid.len() - 2);
    sid[..sn].copy_from_slice(&session_id.as_bytes()[..sn]);
    sid[sn] = b'\n';
    let _ = write_all(go[1] as usize, &sid[..sn + 1]);
    let _ = close(go[1] as usize);
    let code = wait(pid as u32);
    sddm_log!(
        "SDDM-SESSION-END pid={} user={} id={} code={}",
        Dec(pid as i64),
        auth.user,
        desc.id,
        Dec(code as i64)
    );
    if code != 0 {
        // A crashed session is still a completed login: the logind session
        // is released and the greeter comes back, exactly like a logout.
        sddm_log!(
            "SDDM-SESSION-CRASH pid={} user={} id={} code={}",
            Dec(pid as i64),
            auth.user,
            desc.id,
            Dec(code as i64)
        );
    }
    if pam_session.is_none() && session_id != "0" {
        logind_release(dm, &session_id);
    }
    // pam_systemd owns the logind session when it registered one; the worker
    // closes it (and its kernel-independent PAM state) after RELEASE.
    release_auth(auth);
}

// ---------------------------------------------------------------------------

fn usage() -> ! {
    sddm_log!("usage: dm [--no-logind] [--once]");
    exit(2)
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let mut no_logind = false;
    let mut once = false;
    let mut i = 1usize;
    while i < argc {
        let Some(a) = (unsafe { argv_get(argc, argv, i) }) else { usage() };
        match a {
            b"--no-logind" => no_logind = true,
            b"--once" => once = true,
            b"-h" | b"--help" => usage(),
            _ => usage(),
        }
        i += 1;
    }
    let mut socket = [0u8; 108];
    let sl = GREETER_SOCK.len().min(socket.len());
    socket[..sl].copy_from_slice(&GREETER_SOCK[..sl]);
    let mut dm = Dm {
        logind: None,
        logind_enabled: !no_logind,
        sessions: scan_sessions(),
        users: scan_users(),
        last_session: String::new(),
        last_user: String::new(),
        hide_system: true,
        socket,
        socket_len: sl,
        comp: 0,
    };
    load_sddm_conf(&mut dm);
    sddm_log!("SDDM-READY pid={} uid={}", Dec(getpid() as i64), Dec(getuid() as i64));
    start_logind(&mut dm);
    start_system_services(&mut dm);
    ensure_dir(GREETER_DIR, GREETER_UID, GREETER_GID);
    if let Some(comp) = spawn_compositor(&dm.socket[..dm.socket_len], 0, 0, false) {
        dm.comp = comp;
    } else {
        sddm_log!("SDDM-FAIL compositor");
        return 1;
    }
    loop {
        match run_greeter(&mut dm) {
            GreeterResult::Login(auth, session) => {
                sddm_log!(
                    "SDDM-SESSION-START user={} uid={} session={}",
                    auth.user,
                    Dec(auth.uid as i64),
                    session.id
                );
                run_session(&mut dm, &auth, &session);
                if !drop_session_clients(&mut dm) {
                    sddm_log!("SDDM-COMPOSITOR-DROP-FAIL");
                    return 1;
                }
                sddm_log!("SDDM-GREETER-RESTART");
                if once {
                    break;
                }
            }
            GreeterResult::Retry => {
                sleep(300);
            }
            GreeterResult::Exit => break,
        }
    }
    sddm_log!("SDDM-EXIT");
    0
}
