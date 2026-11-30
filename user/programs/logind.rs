//! `logind`: bounded native D-Bus `org.freedesktop.login1` M1.
//!
//! The service is a normal native ring-3 program (`int 0x80`/native ABI) on
//! the in-tree broker.  It owns real, bounded login-session records created
//! through `CreateSession` by live native tasks.  It does not talk to PAM, a
//! display manager, a VT switcher, systemd or polkit, and it deliberately does
//! not claim any of those integrations.
//!
//! M1 surface:
//!   * Manager: GetSession/GetSessionByPID/GetUser/GetUserByPID/GetSeat,
//!     ListSessions/ListUsers/ListSeats/ListInhibitors, CreateSession,
//!     ReleaseSession, ActivateSession, Lock/Unlock(Session/Sessions),
//!     KillSession (leader only), TerminateSession/User/Seat,
//!     CanPowerOff/Reboot/Suspend, PowerOff/Reboot (only with
//!     `--allow-power`), Suspend (honest refusal), Inhibit;
//!   * Session objects: Terminate, Activate, Lock, Unlock, SetLockedHint,
//!     Kill (leader only), real Lock/Unlock signals and properties;
//!   * Seat `seat0` and per-uid User objects derived from real sessions;
//!   * org.freedesktop.DBus.Properties Get/GetAll/Set and Introspectable/Peer;
//!   * Manager signals SessionNew/SessionRemoved/UserNew/UserRemoved and
//!     PrepareForShutdown, plus PropertiesChanged.
//!
//! SIGTERM/SIGINT unwind through the normal exit path so the bus connection
//! closes cleanly; the service does not track process trees or cgroups, so
//! Terminate/Kill act on session leaders only.
//!
//! Usage: logind [--address PATH] [--allow-power] [--verbose]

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

use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use crate::conn::{Conn, ConnError, Options};
use crate::wire::{Message, Value};

const DEFAULT_ADDRESS: &[u8] = b"/run/dbus/system_bus_socket";
const MAX_SESSIONS: usize = 8;
const MAX_INHIBITORS: usize = 8;
const MAX_NAME: usize = 64;
const MAX_TEXT: usize = 128;

const ERR_FAILED: &str = "org.freedesktop.DBus.Error.Failed";
const ERR_INVALID_ARGS: &str = "org.freedesktop.DBus.Error.InvalidArgs";
const ERR_UNKNOWN_METHOD: &str = "org.freedesktop.DBus.Error.UnknownMethod";
const ERR_UNKNOWN_INTERFACE: &str = "org.freedesktop.DBus.Error.UnknownInterface";
const ERR_UNKNOWN_OBJECT: &str = "org.freedesktop.DBus.Error.UnknownObject";
const ERR_UNKNOWN_PROPERTY: &str = "org.freedesktop.DBus.Error.UnknownProperty";
const ERR_PROPERTY_READ_ONLY: &str = "org.freedesktop.DBus.Error.PropertyReadOnly";
const ERR_ACCESS_DENIED: &str = "org.freedesktop.DBus.Error.AccessDenied";
const ERR_LIMITS: &str = "org.freedesktop.DBus.Error.LimitsExceeded";
const ERR_NO_SUCH_SESSION: &str = "org.freedesktop.login1.NoSuchSession";
const ERR_NO_SUCH_USER: &str = "org.freedesktop.login1.NoSuchUser";
const ERR_NO_SUCH_SEAT: &str = "org.freedesktop.login1.NoSuchSeat";
const ERR_NOT_SUPPORTED: &str = "org.freedesktop.login1.NotSupported";
const ERR_OPERATION_IN_PROGRESS: &str = "org.freedesktop.login1.OperationInProgress";

const SESSION_PREFIX: &str = "/org/freedesktop/login1/session/";
const USER_PREFIX: &str = "/org/freedesktop/login1/user/_";
const TASK_ZOMBIE: u8 = 5;

// A supervisor stop (SIGTERM) unwinds through the normal exit path so the
// bus connection is closed and the broker sees an ordinary disconnect.
static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_term(_sig: u64) {
    STOP_REQUESTED.store(true, Ordering::Relaxed);
}

struct Session {
    id: String,
    uid: u32,
    gid: u32,
    user: String,
    pid: u32,
    service: String,
    kind: String,
    class: String,
    desktop: String,
    seat: String,
    vtnr: u32,
    tty: String,
    display: String,
    remote: bool,
    remote_user: String,
    remote_host: String,
    _auth_type: String,
    created_usec: u64,
    created_mono_usec: u64,
    locked: bool,
}

struct Inhibitor {
    read_fd: i32,
    what: String,
    who: String,
    why: String,
    mode: String,
    uid: u32,
    pid: u32,
}

struct Svc {
    conn: Conn,
    sessions: Vec<Session>,
    inhibitors: Vec<Inhibitor>,
    next_session: u32,
    active: Option<String>,
    allow_power: bool,
    verbose: bool,
    exit: bool,
    last_reap_ms: u64,
    preparing_shutdown: bool,
}

fn arg_str(argc: usize, argv: *const *const u8, i: usize) -> Option<&'static [u8]> {
    unsafe { argv_get(argc, argv, i) }
}

fn usage() -> ! {
    println!("usage: logind [--address PATH] [--allow-power] [--verbose]");
    exit(2)
}

fn valid_text(s: &str, max: usize, allow_empty: bool) -> bool {
    if (!allow_empty && s.is_empty()) || s.len() > max {
        return false;
    }
    !s.as_bytes().iter().any(|b| *b < 0x20 || *b == 0x7f)
}

fn parse_decimal(s: &str) -> Option<u32> {
    if s.is_empty() {
        return None;
    }
    let mut v = 0u32;
    for b in s.as_bytes() {
        if !b.is_ascii_digit() {
            return None;
        }
        v = v.checked_mul(10)?.checked_add((b - b'0') as u32)?;
    }
    Some(v)
}

fn read_small(path: &[u8], max: usize) -> Option<Vec<u8>> {
    let fd = open(path, O_RDONLY);
    if fd < 0 {
        return None;
    }
    let mut out = Vec::new();
    let mut buf = [0u8; 1024];
    loop {
        let n = read(fd as usize, &mut buf);
        if n <= 0 {
            break;
        }
        let n = n as usize;
        out.extend_from_slice(&buf[..n]);
        if out.len() >= max {
            break;
        }
    }
    close(fd as usize);
    Some(out)
}

/// Name and primary GID from `/etc/passwd`; the decimal uid is used when no
/// entry exists, and the GID falls back to the uid.  This is not NSS.
fn passwd_lookup(uid: u32) -> (String, u32) {
    if let Some(data) = read_small(b"/etc/passwd", 16 * 1024) {
        for line in data.split(|b| *b == b'\n') {
            let mut field = 0usize;
            let mut start = 0usize;
            let mut name: Option<&[u8]> = None;
            let mut got_uid: Option<u32> = None;
            let mut gid: Option<u32> = None;
            let mut i = 0usize;
            while i <= line.len() {
                if i == line.len() || line[i] == b':' {
                    let v = &line[start..i];
                    match field {
                        0 => name = Some(v),
                        2 => got_uid = core::str::from_utf8(v).ok().and_then(parse_decimal),
                        3 => gid = core::str::from_utf8(v).ok().and_then(parse_decimal),
                        _ => {}
                    }
                    field += 1;
                    start = i + 1;
                }
                i += 1;
            }
            if got_uid == Some(uid) {
                let n = name
                    .and_then(|v| core::str::from_utf8(v).ok())
                    .filter(|v| !v.is_empty())
                    .unwrap_or("");
                let name = if n.is_empty() {
                    format!("{}", uid)
                } else {
                    n.to_string()
                };
                return (name, gid.unwrap_or(uid));
            }
        }
    }
    (format!("{}", uid), uid)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Liveness {
    Alive,
    Dead,
    Unknown,
}

fn pid_liveness(pid: u32) -> Liveness {
    if pid == 0 {
        return Liveness::Dead;
    }
    let mut tasks = [PsEntry::zeroed(); 64];
    let n = ps(&mut tasks);
    if n < 0 {
        return Liveness::Unknown;
    }
    let n = (n as usize).min(tasks.len());
    for task in &tasks[..n] {
        if task.pid == pid {
            return if task.state == TASK_ZOMBIE {
                Liveness::Dead
            } else {
                Liveness::Alive
            };
        }
    }
    if n < tasks.len() {
        Liveness::Dead
    } else {
        Liveness::Unknown
    }
}

fn realtime_usec() -> u64 {
    clock_realtime_ns() / 1000
}

fn mono_usec() -> u64 {
    uptime().saturating_mul(1000)
}

impl Svc {
    fn find_session(&self, id: &str) -> Option<usize> {
        self.sessions.iter().position(|s| s.id == id)
    }

    fn find_session_by_pid(&self, pid: u32) -> Option<usize> {
        self.sessions.iter().position(|s| s.pid == pid)
    }

    fn find_session_by_path(&self, path: &str) -> Option<usize> {
        let id = path.strip_prefix(SESSION_PREFIX)?;
        if id.is_empty() || id.contains('/') {
            return None;
        }
        self.find_session(id)
    }

    fn user_exists(&self, uid: u32) -> bool {
        self.sessions.iter().any(|s| s.uid == uid)
    }

    fn active_id(&self) -> Option<&str> {
        self.active.as_deref()
    }

    fn session_is_active(&self, s: &Session) -> bool {
        s.seat == login1::SEAT0 && self.active_id() == Some(s.id.as_str())
    }

    fn session_state(&self, s: &Session) -> &'static str {
        if self.session_is_active(s) {
            "active"
        } else {
            "online"
        }
    }

    fn session_path(&self, id: &str) -> String {
        login1::session_path(id)
    }

    fn seat_sessions(&self) -> Vec<usize> {
        self.sessions
            .iter()
            .enumerate()
            .filter(|(_, s)| s.seat == login1::SEAT0)
            .map(|(i, _)| i)
            .collect()
    }

    fn pick_active_after_remove(&mut self, removed: &str) {
        if self.active.as_deref() != Some(removed) {
            return;
        }
        self.active = self
            .sessions
            .iter()
            .filter(|s| s.seat == login1::SEAT0)
            .last()
            .map(|s| s.id.clone());
    }

    fn reply_empty(&mut self, msg: &Message) {
        if !msg.wants_reply() {
            return;
        }
        if let Err(e) = self.conn.reply(msg, "", &[]) {
            println!("LOGIND-FAIL reply {}", e);
            self.exit = true;
        }
    }

    fn reply_values(&mut self, msg: &Message, sig: &str, vals: &[Value]) {
        if !msg.wants_reply() {
            return;
        }
        if let Err(e) = self.conn.reply(msg, sig, vals) {
            println!("LOGIND-FAIL reply {}", e);
            self.exit = true;
        }
    }

    fn reply_error(&mut self, msg: &Message, name: &str, text: &str) {
        if !msg.wants_reply() {
            return;
        }
        if self.verbose {
            println!("LOGIND-ERROR member={} name={}", msg.member.as_deref().unwrap_or("-"), name);
        }
        if let Err(e) = self.conn.reply_error(msg, name, text) {
            println!("LOGIND-FAIL error-reply {}", e);
            self.exit = true;
        }
    }

    fn caller_uid(&mut self, msg: &Message) -> Option<u32> {
        let sender = msg.sender.as_deref()?;
        let reply = match self.conn.call(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "GetConnectionUnixUser",
            "s",
            &[Value::String(sender.to_string())],
        ) {
            Ok(m) => m,
            Err(_) => {
                self.reply_error(msg, ERR_FAILED, "cannot query the caller's uid");
                return None;
            }
        };
        if reply.kind != wire::TYPE_RETURN {
            self.reply_error(msg, ERR_FAILED, "GetConnectionUnixUser failed");
            return None;
        }
        let vals = reply.values().ok()?;
        let uid = vals.first().and_then(Value::as_u32);
        if uid.is_none() {
            self.reply_error(msg, ERR_FAILED, "GetConnectionUnixUser reply shape");
        }
        uid
    }

    fn authorized(&mut self, msg: &Message, session_uid: u32) -> Option<u32> {
        let uid = self.caller_uid(msg)?;
        if uid != 0 && uid != session_uid {
            self.reply_error(msg, ERR_ACCESS_DENIED, "caller is not the session owner");
            return None;
        }
        Some(uid)
    }

    fn emit_manager(&mut self, member: &str, sig: &str, vals: &[Value]) {
        if let Err(e) = self
            .conn
            .emit(login1::MANAGER_PATH, login1::MANAGER_IFACE, member, sig, vals)
        {
            println!("LOGIND-FAIL emit {} {}", member, e);
            self.exit = true;
        }
    }

    fn emit_session(&mut self, id: &str, member: &str, sig: &str, vals: &[Value]) {
        let path = self.session_path(id);
        if let Err(e) = self
            .conn
            .emit(&path, login1::SESSION_IFACE, member, sig, vals)
        {
            println!("LOGIND-FAIL emit {} {}", member, e);
            self.exit = true;
        }
    }

    fn emit_props(&mut self, path: &str, iface: &str, names: &[&str], prop: fn(&Svc, &str, &str) -> Option<(&'static str, Value)>) {
        if self.exit {
            return;
        }
        let mut changed: Vec<Value> = Vec::new();
        for name in names {
            let Some((sig, value)) = prop(self, path, name) else {
                continue;
            };
            changed.push(Value::Struct(vec![
                Value::String((*name).to_string()),
                Value::Variant(sig.to_string(), Box::new(value)),
            ]));
        }
        if changed.is_empty() {
            return;
        }
        let vals = [
            Value::String(iface.to_string()),
            Value::Array(changed),
            Value::Array(Vec::new()),
        ];
        if let Err(e) = self.conn.emit(
            path,
            "org.freedesktop.DBus.Properties",
            "PropertiesChanged",
            "sa{sv}as",
            &vals,
        ) {
            println!("LOGIND-FAIL emit PropertiesChanged {}", e);
            self.exit = true;
        }
    }

    fn emit_session_props(&mut self, id: &str, names: &[&str]) {
        let path = self.session_path(id);
        let iface = login1::SESSION_IFACE;
        let mut changed: Vec<Value> = Vec::new();
        for name in names {
            let Some((sig, value)) = self.session_prop_id(id, name) else {
                continue;
            };
            changed.push(Value::Struct(vec![
                Value::String((*name).to_string()),
                Value::Variant(sig.to_string(), Box::new(value)),
            ]));
        }
        if changed.is_empty() {
            return;
        }
        let vals = [
            Value::String(iface.to_string()),
            Value::Array(changed),
            Value::Array(Vec::new()),
        ];
        if let Err(e) = self.conn.emit(
            &path,
            "org.freedesktop.DBus.Properties",
            "PropertiesChanged",
            "sa{sv}as",
            &vals,
        ) {
            println!("LOGIND-FAIL emit PropertiesChanged {}", e);
            self.exit = true;
        }
    }

    fn emit_seat_props(&mut self, names: &[&str]) {
        self.emit_props(
            login1::SEAT0_PATH,
            login1::SEAT_IFACE,
            names,
            Svc::seat_prop,
        );
    }

    fn emit_user_props(&mut self, uid: u32, names: &[&str]) {
        let path = login1::user_path(uid);
        self.emit_props(&path, login1::USER_IFACE, names, Svc::user_prop_for);
    }

    fn emit_manager_props(&mut self, names: &[&str]) {
        self.emit_props(
            login1::MANAGER_PATH,
            login1::MANAGER_IFACE,
            names,
            Svc::manager_prop,
        );
    }

    fn session_prop_id(&self, id: &str, name: &str) -> Option<(&'static str, Value)> {
        let idx = self.find_session(id)?;
        self.session_prop_idx(idx, name)
    }

    fn session_prop_idx(&self, idx: usize, name: &str) -> Option<(&'static str, Value)> {
        let s = self.sessions.get(idx)?;
        let v = match name {
            "Id" => ("s", Value::String(s.id.clone())),
            "User" => (
                "(uo)",
                Value::Struct(vec![
                    Value::U32(s.uid),
                    Value::ObjectPath(login1::user_path(s.uid)),
                ]),
            ),
            "Name" => ("s", Value::String(s.user.clone())),
            "Timestamp" => ("t", Value::U64(s.created_usec)),
            "TimestampMonotonic" => ("t", Value::U64(s.created_mono_usec)),
            "VTNr" => ("u", Value::U32(s.vtnr)),
            "Seat" => (
                "(so)",
                if s.seat.is_empty() {
                    Value::Struct(vec![
                        Value::String(String::new()),
                        Value::ObjectPath("/".to_string()),
                    ])
                } else {
                    Value::Struct(vec![
                        Value::String(s.seat.clone()),
                        Value::ObjectPath(login1::SEAT0_PATH.to_string()),
                    ])
                },
            ),
            "TTY" => ("s", Value::String(s.tty.clone())),
            "Display" => ("s", Value::String(s.display.clone())),
            "Remote" => ("b", Value::Bool(s.remote)),
            "RemoteHost" => ("s", Value::String(s.remote_host.clone())),
            "RemoteUser" => ("s", Value::String(s.remote_user.clone())),
            "Service" => ("s", Value::String(s.service.clone())),
            "Desktop" => ("s", Value::String(s.desktop.clone())),
            "Scope" => ("s", Value::String(String::new())),
            "Leader" => ("u", Value::U32(s.pid)),
            "Audit" => ("u", Value::U32(0)),
            "Type" => ("s", Value::String(s.kind.clone())),
            "Class" => ("s", Value::String(s.class.clone())),
            "Active" => ("b", Value::Bool(self.session_is_active(s))),
            "State" => ("s", Value::String(self.session_state(s).to_string())),
            "CanIdle" => ("b", Value::Bool(false)),
            "CanLock" => ("b", Value::Bool(true)),
            "LockedHint" => ("b", Value::Bool(s.locked)),
            _ => return None,
        };
        Some(v)
    }

    fn session_prop(&self, path: &str, name: &str) -> Option<(&'static str, Value)> {
        let idx = self.find_session_by_path(path)?;
        self.session_prop_idx(idx, name)
    }

    fn seat_prop(&self, path: &str, name: &str) -> Option<(&'static str, Value)> {
        if path != login1::SEAT0_PATH {
            return None;
        }
        let v = match name {
            "Id" => ("s", Value::String(login1::SEAT0.to_string())),
            "ActiveSession" => {
                let active = self
                    .active_id()
                    .and_then(|id| self.find_session(id))
                    .filter(|i| self.sessions[*i].seat == login1::SEAT0);
                match active {
                    Some(i) => (
                        "(so)",
                        Value::Struct(vec![
                            Value::String(self.sessions[i].id.clone()),
                            Value::ObjectPath(self.session_path(&self.sessions[i].id)),
                        ]),
                    ),
                    None => (
                        "(so)",
                        Value::Struct(vec![
                            Value::String(String::new()),
                            Value::ObjectPath("/".to_string()),
                        ]),
                    ),
                }
            }
            "CanTTY" => ("b", Value::Bool(false)),
            "CanGraphical" => ("b", Value::Bool(false)),
            "CanMultiSession" => ("b", Value::Bool(true)),
            "Sessions" => {
                let mut arr = Vec::new();
                for i in self.seat_sessions() {
                    let s = &self.sessions[i];
                    arr.push(Value::Struct(vec![
                        Value::String(s.id.clone()),
                        Value::ObjectPath(self.session_path(&s.id)),
                    ]));
                }
                ("a(so)", Value::Array(arr))
            }
            _ => return None,
        };
        Some(v)
    }

    fn user_prop_for(&self, path: &str, name: &str) -> Option<(&'static str, Value)> {
        let uid = path
            .strip_prefix(USER_PREFIX)
            .and_then(parse_decimal)?;
        self.user_prop(uid, name)
    }

    fn user_prop(&self, uid: u32, name: &str) -> Option<(&'static str, Value)> {
        let first = self.sessions.iter().find(|s| s.uid == uid)?;
        let active = self
            .sessions
            .iter()
            .find(|s| s.uid == uid && self.session_is_active(s));
        let v = match name {
            "UID" => ("u", Value::U32(uid)),
            "GID" => ("u", Value::U32(first.gid)),
            "Name" => ("s", Value::String(first.user.clone())),
            "Timestamp" => ("t", Value::U64(first.created_usec)),
            "TimestampMonotonic" => ("t", Value::U64(first.created_mono_usec)),
            "RuntimePath" => ("s", Value::String(String::new())),
            "Service" => ("s", Value::String(String::new())),
            "Slice" => ("s", Value::String(String::new())),
            "Display" => (
                "(so)",
                Value::Struct(vec![
                    Value::String(String::new()),
                    Value::ObjectPath("/".to_string()),
                ]),
            ),
            "State" => (
                "s",
                Value::String(if active.is_some() { "active" } else { "online" }.to_string()),
            ),
            "Sessions" => {
                let mut arr = Vec::new();
                for s in self.sessions.iter().filter(|s| s.uid == uid) {
                    arr.push(Value::Struct(vec![
                        Value::String(s.id.clone()),
                        Value::ObjectPath(self.session_path(&s.id)),
                    ]));
                }
                ("a(so)", Value::Array(arr))
            }
            "Linger" => ("b", Value::Bool(false)),
            _ => return None,
        };
        Some(v)
    }

    fn inhibited_list(&self, mode: &str) -> String {
        let mut out = String::new();
        for what in [
            "shutdown",
            "sleep",
            "idle",
            "handle-power-key",
            "handle-suspend-key",
            "handle-hibernate-key",
            "handle-lid-switch",
        ] {
            let present = self
                .inhibitors
                .iter()
                .any(|i| i.mode == mode && i.what.split(':').any(|x| x == what));
            if present {
                if !out.is_empty() {
                    out.push(':');
                }
                out.push_str(what);
            }
        }
        out
    }

    fn has_block(&self, what: &str) -> bool {
        self.inhibitors
            .iter()
            .any(|i| i.mode == "block" && i.what.split(':').any(|x| x == what))
    }

    fn manager_prop(&self, path: &str, name: &str) -> Option<(&'static str, Value)> {
        if path != login1::MANAGER_PATH {
            return None;
        }
        let v = match name {
            "NCurrentSessions" => ("t", Value::U64(self.sessions.len() as u64)),
            "NCurrentInhibitors" => ("t", Value::U64(self.inhibitors.len() as u64)),
            "SessionsMax" => ("t", Value::U64(MAX_SESSIONS as u64)),
            "InhibitorsMax" => ("t", Value::U64(MAX_INHIBITORS as u64)),
            "BlockInhibited" => ("s", Value::String(self.inhibited_list("block"))),
            "DelayInhibited" => ("s", Value::String(self.inhibited_list("delay"))),
            "PreparingForShutdown" => ("b", Value::Bool(self.preparing_shutdown)),
            "PreparingForSleep" => ("b", Value::Bool(false)),
            _ => return None,
        };
        Some(v)
    }

    fn add_session_signals(&mut self, id: &str, uid: u32, first_for_user: bool) {
        let path = self.session_path(id);
        let vals = [Value::String(id.to_string()), Value::ObjectPath(path)];
        self.emit_manager("SessionNew", "so", &vals);
        if first_for_user {
            let upath = login1::user_path(uid);
            let uvals = [Value::U32(uid), Value::ObjectPath(upath)];
            self.emit_manager("UserNew", "uo", &uvals);
        }
    }

    fn remove_session_by_id(&mut self, id: &str, kill_leader: bool) {
        let Some(idx) = self.find_session(id) else {
            return;
        };
        let (uid, pid) = (self.sessions[idx].uid, self.sessions[idx].pid);
        if kill_leader && pid != 0 && pid != getpid() as u32 {
            let _ = kill_sig(pid as i32, SIGTERM);
        }
        let s = self.sessions.remove(idx);
        self.pick_active_after_remove(&s.id);
        let path = self.session_path(&s.id);
        let vals = [Value::String(s.id.clone()), Value::ObjectPath(path)];
        self.emit_manager("SessionRemoved", "so", &vals);
        let last = !self.user_exists(uid);
        if last {
            let upath = login1::user_path(uid);
            let uvals = [Value::U32(uid), Value::ObjectPath(upath)];
            self.emit_manager("UserRemoved", "uo", &uvals);
        }
        self.emit_manager_props(&["NCurrentSessions"]);
        if s.seat == login1::SEAT0 {
            self.emit_seat_props(&["ActiveSession", "Sessions"]);
        }
        if !last {
            self.emit_user_props(uid, &["State", "Sessions"]);
        }
    }

    fn reap_dead_sessions(&mut self) {
        let now = os::now_ms();
        if now.saturating_sub(self.last_reap_ms) < 500 {
            return;
        }
        self.last_reap_ms = now;
        let mut dead: Vec<String> = Vec::new();
        for s in &self.sessions {
            if pid_liveness(s.pid) == Liveness::Dead {
                dead.push(s.id.clone());
            }
        }
        for id in dead {
            println!("LOGIND-SESSION-REAP id={}", id);
            self.remove_session_by_id(&id, false);
        }
    }

    fn activate(&mut self, msg: &Message, idx: usize) {
        let uid = self.sessions[idx].uid;
        if self.authorized(msg, uid).is_none() {
            return;
        }
        let id = self.sessions[idx].id.clone();
        let seat = self.sessions[idx].seat.clone();
        if seat != login1::SEAT0 {
            self.reply_error(
                msg,
                ERR_NOT_SUPPORTED,
                "session has no seat; this M1 has no display controller to activate",
            );
            return;
        }
        let old = self.active.clone();
        self.active = Some(id.clone());
        if let Some(old) = old {
            self.emit_session_props(&old, &["Active", "State"]);
        }
        self.emit_session_props(&id, &["Active", "State"]);
        self.emit_seat_props(&["ActiveSession"]);
        self.reply_empty(msg);
    }

    fn lock_session(&mut self, msg: &Message, idx: usize, locked: bool) {
        let (uid, id) = (self.sessions[idx].uid, self.sessions[idx].id.clone());
        if self.authorized(msg, uid).is_none() {
            return;
        }
        self.set_locked(&id, locked);
        self.reply_empty(msg);
    }

    fn set_locked(&mut self, id: &str, locked: bool) {
        let Some(idx) = self.find_session(id) else {
            return;
        };
        self.sessions[idx].locked = locked;
        self.emit_session(id, if locked { "Lock" } else { "Unlock" }, "", &[]);
        self.emit_session_props(id, &["LockedHint"]);
    }

    fn kill_session(&mut self, msg: &Message, idx: usize, whom: &str, sig: i32) {
        let (uid, pid, id) = (
            self.sessions[idx].uid,
            self.sessions[idx].pid,
            self.sessions[idx].id.clone(),
        );
        if self.authorized(msg, uid).is_none() {
            return;
        }
        if whom == "all" {
            self.reply_error(
                msg,
                ERR_NOT_SUPPORTED,
                "no session cgroup/process-tree tracking; kill the leader or track processes yourself",
            );
            return;
        }
        if whom != "leader" {
            self.reply_error(msg, ERR_INVALID_ARGS, "whom must be \"leader\"");
            return;
        }
        if !(0..=64).contains(&sig) {
            self.reply_error(msg, ERR_INVALID_ARGS, "invalid signal number");
            return;
        }
        if pid == 0 || pid == getpid() as u32 {
            self.reply_error(msg, ERR_ACCESS_DENIED, "refusing to signal this process");
            return;
        }
        if sig != 0 {
            let r = kill_sig(pid as i32, sig as usize);
            if r < 0 {
                self.reply_error(msg, ERR_FAILED, "kill failed");
                return;
            }
        }
        println!("LOGIND-SESSION-KILL id={} pid={} sig={}", id, Dec(pid as i64), Dec(sig as i64));
        self.reply_empty(msg);
    }

    fn terminate_user(&mut self, msg: &Message, uid: u32) {
        let caller = match self.caller_uid(msg) {
            Some(u) => u,
            None => return,
        };
        if caller != 0 && caller != uid {
            self.reply_error(msg, ERR_ACCESS_DENIED, "caller may only terminate its own sessions");
            return;
        }
        let ids: Vec<String> = self
            .sessions
            .iter()
            .filter(|s| s.uid == uid)
            .map(|s| s.id.clone())
            .collect();
        if ids.is_empty() {
            self.reply_error(msg, ERR_NO_SUCH_USER, "no sessions for this uid");
            return;
        }
        for id in ids {
            self.remove_session_by_id(&id, true);
        }
        self.reply_empty(msg);
    }

    fn terminate_seat(&mut self, msg: &Message, seat: &str) {
        if seat != login1::SEAT0 {
            self.reply_error(msg, ERR_NO_SUCH_SEAT, "unknown seat");
            return;
        }
        let uid = match self.caller_uid(msg) {
            Some(u) => u,
            None => return,
        };
        if uid != 0 {
            self.reply_error(msg, ERR_ACCESS_DENIED, "terminating a seat requires uid 0");
            return;
        }
        let ids: Vec<String> = self
            .sessions
            .iter()
            .filter(|s| s.seat == login1::SEAT0)
            .map(|s| s.id.clone())
            .collect();
        for id in ids {
            self.remove_session_by_id(&id, true);
        }
        self.reply_empty(msg);
    }

    fn can_result(&mut self, msg: &Message, op: &str) {
        let uid = match self.caller_uid(msg) {
            Some(u) => u,
            None => return,
        };
        let result = if op == "suspend" {
            "na"
        } else if !self.allow_power || uid != 0 {
            "no"
        } else if self.has_block("shutdown") {
            "inhibited"
        } else {
            "yes"
        };
        self.reply_values(msg, "s", &[Value::String(result.to_string())]);
    }

    fn power_action(&mut self, msg: &Message, reboot: bool) {
        let uid = match self.caller_uid(msg) {
            Some(u) => u,
            None => return,
        };
        if !self.allow_power {
            self.reply_error(
                msg,
                ERR_NOT_SUPPORTED,
                "power operations are disabled; start logind with --allow-power to wire them to SYS_SHUTDOWN",
            );
            return;
        }
        if uid != 0 {
            self.reply_error(msg, ERR_ACCESS_DENIED, "power operations require uid 0");
            return;
        }
        if self.has_block("shutdown") {
            self.reply_error(
                msg,
                ERR_OPERATION_IN_PROGRESS,
                "a block inhibitor for shutdown is held",
            );
            return;
        }
        self.preparing_shutdown = true;
        self.reply_empty(msg);
        self.emit_manager("PrepareForShutdown", "b", &[Value::Bool(true)]);
        println!(
            "LOGIND-POWER action={} uid={}",
            if reboot { "reboot" } else { "poweroff" },
            Dec(uid as i64)
        );
        // Give the broker, the caller and the serial console time to flush
        // the reply, PrepareForShutdown signal and audit line before the
        // machine actually goes down.
        sleep(750);
        shutdown(if reboot { 1 } else { 0 });
    }

    fn create_session(&mut self, msg: &Message) {
        let vals = match msg.values() {
            Ok(v) => v,
            Err(_) => {
                self.reply_error(msg, ERR_INVALID_ARGS, "invalid CreateSession body");
                return;
            }
        };
        if vals.len() != 14 {
            self.reply_error(msg, ERR_INVALID_ARGS, "CreateSession has 14 arguments");
            return;
        }
        let Some(uid) = vals[0].as_u32() else {
            self.reply_error(msg, ERR_INVALID_ARGS, "uid must be u32");
            return;
        };
        let Some(pid) = vals[1].as_u32() else {
            self.reply_error(msg, ERR_INVALID_ARGS, "pid must be u32");
            return;
        };
        let Some(service) = vals[2].as_str() else {
            self.reply_error(msg, ERR_INVALID_ARGS, "service must be a string");
            return;
        };
        let Some(kind) = vals[3].as_str() else {
            self.reply_error(msg, ERR_INVALID_ARGS, "type must be a string");
            return;
        };
        let Some(class) = vals[4].as_str() else {
            self.reply_error(msg, ERR_INVALID_ARGS, "class must be a string");
            return;
        };
        let Some(desktop) = vals[5].as_str() else {
            self.reply_error(msg, ERR_INVALID_ARGS, "desktop must be a string");
            return;
        };
        let Some(seat) = vals[6].as_str() else {
            self.reply_error(msg, ERR_INVALID_ARGS, "seat must be a string");
            return;
        };
        let Some(vtnr) = vals[7].as_u32() else {
            self.reply_error(msg, ERR_INVALID_ARGS, "vtnr must be u32");
            return;
        };
        let Some(tty) = vals[8].as_str() else {
            self.reply_error(msg, ERR_INVALID_ARGS, "tty must be a string");
            return;
        };
        let Some(display) = vals[9].as_str() else {
            self.reply_error(msg, ERR_INVALID_ARGS, "display must be a string");
            return;
        };
        let Some(remote) = vals[10].as_bool() else {
            self.reply_error(msg, ERR_INVALID_ARGS, "remote must be boolean");
            return;
        };
        let Some(remote_user) = vals[11].as_str() else {
            self.reply_error(msg, ERR_INVALID_ARGS, "remote_user must be a string");
            return;
        };
        let Some(remote_host) = vals[12].as_str() else {
            self.reply_error(msg, ERR_INVALID_ARGS, "remote_host must be a string");
            return;
        };
        let Some(auth_type) = vals[13].as_str() else {
            self.reply_error(msg, ERR_INVALID_ARGS, "auth_type must be a string");
            return;
        };

        let caller = match self.caller_uid(msg) {
            Some(u) => u,
            None => return,
        };
        // Session creation is privileged: native `ps` does not expose a
        // process's uid, so the service cannot verify that `pid` really
        // belongs to `uid`.  Allowing an unprivileged caller would let it
        // register another user's process and then terminate it.
        if caller != 0 {
            self.reply_error(
                msg,
                ERR_ACCESS_DENIED,
                "CreateSession requires uid 0 (leader ownership cannot be verified)",
            );
            return;
        }
        if pid == 0 || pid_liveness(pid) != Liveness::Alive {
            self.reply_error(
                msg,
                ERR_INVALID_ARGS,
                "pid must name a live native task (peer pid lookup is unavailable in native AF_UNIX)",
            );
            return;
        }
        if let Some(idx) = self.find_session_by_pid(pid) {
            self.reply_created(msg, idx, true);
            return;
        }
        if self.sessions.len() >= MAX_SESSIONS {
            self.reply_error(msg, ERR_LIMITS, "the bound of 8 sessions is reached");
            return;
        }
        if !valid_text(service, MAX_NAME, false) {
            self.reply_error(msg, ERR_INVALID_ARGS, "invalid service name");
            return;
        }
        if !matches!(
            kind,
            "unspecified" | "tty" | "x11" | "wayland" | "mir" | "web"
        ) {
            self.reply_error(msg, ERR_INVALID_ARGS, "unknown session type");
            return;
        }
        if class != "user" {
            self.reply_error(
                msg,
                ERR_NOT_SUPPORTED,
                "only class \"user\" is implemented (no greeter/lock-screen manager)",
            );
            return;
        }
        if !valid_text(desktop, MAX_TEXT, true) {
            self.reply_error(msg, ERR_INVALID_ARGS, "invalid desktop string");
            return;
        }
        if !seat.is_empty() && seat != login1::SEAT0 {
            self.reply_error(msg, ERR_NO_SUCH_SEAT, "unknown seat");
            return;
        }
        if vtnr != 0 {
            self.reply_error(msg, ERR_NOT_SUPPORTED, "no virtual terminals exist on FerrumOS");
            return;
        }
        if !valid_text(tty, MAX_TEXT, true) {
            self.reply_error(msg, ERR_INVALID_ARGS, "invalid tty string");
            return;
        }
        if !display.is_empty() {
            self.reply_error(
                msg,
                ERR_NOT_SUPPORTED,
                "no display server integration; display must be empty in logind M1",
            );
            return;
        }
        if !valid_text(remote_user, MAX_TEXT, true)
            || !valid_text(remote_host, MAX_TEXT, true)
            || !valid_text(auth_type, MAX_TEXT, true)
        {
            self.reply_error(msg, ERR_INVALID_ARGS, "invalid remote/auth string");
            return;
        }

        let (user, gid) = passwd_lookup(uid);
        let id = format!("{}", self.next_session);
        self.next_session = self.next_session.saturating_add(1).max(1);
        let first_for_user = !self.user_exists(uid);
        let session = Session {
            id: id.clone(),
            uid,
            gid,
            user,
            pid,
            service: service.to_string(),
            kind: kind.to_string(),
            class: class.to_string(),
            desktop: desktop.to_string(),
            seat: seat.to_string(),
            vtnr,
            tty: tty.to_string(),
            display: display.to_string(),
            remote,
            remote_user: remote_user.to_string(),
            remote_host: remote_host.to_string(),
            _auth_type: auth_type.to_string(),
            created_usec: realtime_usec(),
            created_mono_usec: mono_usec(),
            locked: false,
        };
        self.sessions.push(session);
        if seat == login1::SEAT0 && self.active.is_none() {
            self.active = Some(id.clone());
        }
        println!(
            "LOGIND-SESSION-NEW id={} uid={} pid={} seat={} type={}",
            id,
            Dec(uid as i64),
            Dec(pid as i64),
            if seat.is_empty() { "-" } else { seat },
            kind
        );
        let idx = self.sessions.len() - 1;
        self.add_session_signals(&id, uid, first_for_user);
        self.emit_manager_props(&["NCurrentSessions"]);
        self.emit_user_props(uid, &["State", "Sessions"]);
        if seat == login1::SEAT0 {
            self.emit_seat_props(&["ActiveSession", "Sessions"]);
        }
        self.reply_created(msg, idx, false);
    }

    fn reply_created(&mut self, msg: &Message, idx: usize, existing: bool) {
        let (id, seat, vtnr) = {
            let s = &self.sessions[idx];
            (s.id.clone(), s.seat.clone(), s.vtnr)
        };
        let vals = [
            Value::String(id.clone()),
            Value::ObjectPath(self.session_path(&id)),
            Value::String(String::new()),
            Value::String(seat),
            Value::U32(vtnr),
            Value::Bool(existing),
        ];
        self.reply_values(msg, "sossub", &vals);
    }

    fn inhibit(&mut self, msg: &Message) {
        let vals = match msg.values() {
            Ok(v) => v,
            Err(_) => {
                self.reply_error(msg, ERR_INVALID_ARGS, "invalid Inhibit body");
                return;
            }
        };
        if vals.len() != 4 {
            self.reply_error(msg, ERR_INVALID_ARGS, "Inhibit(ssss)");
            return;
        }
        let Some(what) = vals[0].as_str() else {
            self.reply_error(msg, ERR_INVALID_ARGS, "what must be a string");
            return;
        };
        let Some(who) = vals[1].as_str() else {
            self.reply_error(msg, ERR_INVALID_ARGS, "who must be a string");
            return;
        };
        let Some(why) = vals[2].as_str() else {
            self.reply_error(msg, ERR_INVALID_ARGS, "why must be a string");
            return;
        };
        let Some(mode) = vals[3].as_str() else {
            self.reply_error(msg, ERR_INVALID_ARGS, "mode must be a string");
            return;
        };
        if what.is_empty() || what.len() > MAX_TEXT {
            self.reply_error(msg, ERR_INVALID_ARGS, "what must be a colon-separated list");
            return;
        }
        const ALLOWED: [&str; 7] = [
            "shutdown",
            "sleep",
            "idle",
            "handle-power-key",
            "handle-suspend-key",
            "handle-hibernate-key",
            "handle-lid-switch",
        ];
        for part in what.split(':') {
            if !ALLOWED.contains(&part) {
                self.reply_error(msg, ERR_INVALID_ARGS, "unknown inhibitor type");
                return;
            }
        }
        if !valid_text(who, MAX_TEXT, false) || !valid_text(why, MAX_TEXT, false) {
            self.reply_error(msg, ERR_INVALID_ARGS, "who/why must be short non-empty strings");
            return;
        }
        if !matches!(mode, "block" | "delay" | "block-weak") {
            self.reply_error(msg, ERR_INVALID_ARGS, "mode must be block, delay or block-weak");
            return;
        }
        if self.inhibitors.len() >= MAX_INHIBITORS {
            self.reply_error(msg, ERR_LIMITS, "the bound of 8 inhibitors is reached");
            return;
        }
        if !self.conn.unix_fd_negotiated() {
            self.reply_error(
                msg,
                ERR_INVALID_ARGS,
                "Inhibit needs a UNIX_FD-negotiated connection",
            );
            return;
        }
        let uid = match self.caller_uid(msg) {
            Some(u) => u,
            None => return,
        };
        let mut fds = [0i32; 2];
        let r = pipe(&mut fds);
        if r < 0 {
            self.reply_error(msg, ERR_FAILED, "cannot create the inhibitor pipe");
            return;
        }
        // The caller receives the write end.  We keep the read end and poll it
        // for POLLHUP, which is the real close-the-fd release signal.
        self.inhibitors.push(Inhibitor {
            read_fd: fds[0],
            what: what.to_string(),
            who: who.to_string(),
            why: why.to_string(),
            mode: mode.to_string(),
            uid,
            pid: 0,
        });
        println!(
            "LOGIND-INHIBIT what={} mode={} uid={} count={}",
            what,
            mode,
            Dec(uid as i64),
            Dec(self.inhibitors.len() as i64)
        );
        self.emit_manager_props(&["NCurrentInhibitors", "BlockInhibited", "DelayInhibited"]);
        self.reply_values(msg, "h", &[Value::UnixFd(fds[1])]);
    }

    fn release_inhibitor_at(&mut self, idx: usize) {
        if idx >= self.inhibitors.len() {
            return;
        }
        let inh = self.inhibitors.remove(idx);
        os::close(inh.read_fd);
        println!("LOGIND-INHIBIT-RELEASED who={} count={}", inh.who, Dec(self.inhibitors.len() as i64));
        self.emit_manager_props(&["NCurrentInhibitors", "BlockInhibited", "DelayInhibited"]);
    }

    fn handle_properties(&mut self, msg: &Message, path: &str) {
        let member = msg.member.as_deref().unwrap_or("");
        let vals = match msg.values() {
            Ok(v) => v,
            Err(_) => {
                self.reply_error(msg, ERR_INVALID_ARGS, "invalid Properties body");
                return;
            }
        };
        let iface = match self.object_iface(path) {
            Some(i) => i,
            None => {
                self.reply_error(msg, ERR_UNKNOWN_OBJECT, "unknown object path");
                return;
            }
        };
        match member {
            "Get" => {
                if vals.len() != 2 {
                    self.reply_error(msg, ERR_INVALID_ARGS, "Properties.Get(ss)");
                    return;
                }
                let (Some(req_iface), Some(name)) = (vals[0].as_str(), vals[1].as_str()) else {
                    self.reply_error(msg, ERR_INVALID_ARGS, "Properties.Get(ss)");
                    return;
                };
                if req_iface != iface {
                    self.reply_error(msg, ERR_UNKNOWN_INTERFACE, "unknown property interface");
                    return;
                }
                match self.prop_for(path, name) {
                    Some((sig, value)) => {
                        self.reply_values(
                            msg,
                            "v",
                            &[Value::Variant(sig.to_string(), Box::new(value))],
                        );
                    }
                    None => self.reply_error(msg, ERR_UNKNOWN_PROPERTY, "unknown property"),
                }
            }
            "GetAll" => {
                if vals.len() != 1 {
                    self.reply_error(msg, ERR_INVALID_ARGS, "Properties.GetAll(s)");
                    return;
                }
                let Some(req_iface) = vals[0].as_str() else {
                    self.reply_error(msg, ERR_INVALID_ARGS, "Properties.GetAll(s)");
                    return;
                };
                if req_iface != iface {
                    self.reply_error(msg, ERR_UNKNOWN_INTERFACE, "unknown property interface");
                    return;
                }
                let names = self.prop_names(path, iface);
                let mut out = Vec::new();
                for name in names {
                    if let Some((sig, value)) = self.prop_for(path, name) {
                        out.push(Value::Struct(vec![
                            Value::String(name.to_string()),
                            Value::Variant(sig.to_string(), Box::new(value)),
                        ]));
                    }
                }
                self.reply_values(msg, "a{sv}", &[Value::Array(out)]);
            }
            "Set" => {
                if vals.len() != 3 {
                    self.reply_error(msg, ERR_INVALID_ARGS, "Properties.Set(ssv)");
                    return;
                }
                let (Some(req_iface), Some(name)) = (vals[0].as_str(), vals[1].as_str()) else {
                    self.reply_error(msg, ERR_INVALID_ARGS, "Properties.Set(ssv)");
                    return;
                };
                if req_iface != iface {
                    self.reply_error(msg, ERR_UNKNOWN_INTERFACE, "unknown property interface");
                    return;
                }
                let Value::Variant(sig, value) = &vals[2] else {
                    self.reply_error(msg, ERR_INVALID_ARGS, "property value must be a variant");
                    return;
                };
                if iface == login1::SESSION_IFACE && name == "LockedHint" && sig == "b" {
                    let Some(on) = value.as_bool() else {
                        self.reply_error(msg, ERR_INVALID_ARGS, "LockedHint must be boolean");
                        return;
                    };
                    let Some(idx) = self.find_session_by_path(path) else {
                        self.reply_error(msg, ERR_UNKNOWN_OBJECT, "unknown session");
                        return;
                    };
                    let uid = self.sessions[idx].uid;
                    if self.authorized(msg, uid).is_none() {
                        return;
                    }
                    let id = self.sessions[idx].id.clone();
                    self.set_locked(&id, on);
                    self.reply_empty(msg);
                } else {
                    self.reply_error(
                        msg,
                        ERR_PROPERTY_READ_ONLY,
                        "property is read-only in logind M1",
                    );
                }
            }
            _ => self.reply_error(msg, ERR_UNKNOWN_METHOD, "unknown Properties method"),
        }
    }

    fn object_iface(&self, path: &str) -> Option<&'static str> {
        if path == login1::MANAGER_PATH {
            Some(login1::MANAGER_IFACE)
        } else if path == login1::SEAT0_PATH {
            Some(login1::SEAT_IFACE)
        } else if self.find_session_by_path(path).is_some() {
            Some(login1::SESSION_IFACE)
        } else if let Some(uid) = path.strip_prefix(USER_PREFIX).and_then(parse_decimal) {
            if self.user_exists(uid) {
                Some(login1::USER_IFACE)
            } else {
                None
            }
        } else {
            None
        }
    }

    fn prop_for(&self, path: &str, name: &str) -> Option<(&'static str, Value)> {
        if path == login1::MANAGER_PATH {
            self.manager_prop(path, name)
        } else if path == login1::SEAT0_PATH {
            self.seat_prop(path, name)
        } else if self.find_session_by_path(path).is_some() {
            self.session_prop(path, name)
        } else {
            self.user_prop_for(path, name)
        }
    }

    fn prop_names(&self, path: &str, iface: &str) -> &'static [&'static str] {
        if path == login1::MANAGER_PATH && iface == login1::MANAGER_IFACE {
            &[
                "NCurrentSessions",
                "NCurrentInhibitors",
                "SessionsMax",
                "InhibitorsMax",
                "BlockInhibited",
                "DelayInhibited",
                "PreparingForShutdown",
                "PreparingForSleep",
            ]
        } else if path == login1::SEAT0_PATH && iface == login1::SEAT_IFACE {
            &[
                "Id",
                "ActiveSession",
                "CanTTY",
                "CanGraphical",
                "CanMultiSession",
                "Sessions",
            ]
        } else if iface == login1::SESSION_IFACE {
            &[
                "Id",
                "User",
                "Name",
                "Timestamp",
                "TimestampMonotonic",
                "VTNr",
                "Seat",
                "TTY",
                "Display",
                "Remote",
                "RemoteHost",
                "RemoteUser",
                "Service",
                "Desktop",
                "Scope",
                "Leader",
                "Audit",
                "Type",
                "Class",
                "Active",
                "State",
                "CanIdle",
                "CanLock",
                "LockedHint",
            ]
        } else if iface == login1::USER_IFACE {
            &[
                "UID",
                "GID",
                "Name",
                "Timestamp",
                "TimestampMonotonic",
                "RuntimePath",
                "Service",
                "Slice",
                "Display",
                "State",
                "Sessions",
                "Linger",
            ]
        } else {
            &[]
        }
    }

    fn handle_manager(&mut self, msg: &Message) {
        let member = msg.member.as_deref().unwrap_or("");
        let vals = match msg.values() {
            Ok(v) => v,
            Err(_) => {
                self.reply_error(msg, ERR_INVALID_ARGS, "invalid Manager body");
                return;
            }
        };
        match member {
            "GetSession" => {
                let Some(id) = vals.first().and_then(Value::as_str) else {
                    self.reply_error(msg, ERR_INVALID_ARGS, "GetSession(s)");
                    return;
                };
                match self.find_session(id) {
                    Some(_) => self.reply_values(
                        msg,
                        "o",
                        &[Value::ObjectPath(self.session_path(id))],
                    ),
                    None => self.reply_error(msg, ERR_NO_SUCH_SESSION, "no such session"),
                }
            }
            "GetSessionByPID" => {
                let Some(pid) = vals.first().and_then(Value::as_u32) else {
                    self.reply_error(msg, ERR_INVALID_ARGS, "GetSessionByPID(u)");
                    return;
                };
                match self.find_session_by_pid(pid) {
                    Some(idx) => {
                        let path = self.session_path(&self.sessions[idx].id);
                        self.reply_values(msg, "o", &[Value::ObjectPath(path)]);
                    }
                    None => self.reply_error(msg, ERR_NO_SUCH_SESSION, "no session for this pid"),
                }
            }
            "GetUser" => {
                let Some(uid) = vals.first().and_then(Value::as_u32) else {
                    self.reply_error(msg, ERR_INVALID_ARGS, "GetUser(u)");
                    return;
                };
                if self.user_exists(uid) {
                    self.reply_values(
                        msg,
                        "o",
                        &[Value::ObjectPath(login1::user_path(uid))],
                    );
                } else {
                    self.reply_error(msg, ERR_NO_SUCH_USER, "no session for this uid");
                }
            }
            "GetUserByPID" => {
                let Some(pid) = vals.first().and_then(Value::as_u32) else {
                    self.reply_error(msg, ERR_INVALID_ARGS, "GetUserByPID(u)");
                    return;
                };
                match self.find_session_by_pid(pid) {
                    Some(idx) => {
                        let uid = self.sessions[idx].uid;
                        self.reply_values(
                            msg,
                            "o",
                            &[Value::ObjectPath(login1::user_path(uid))],
                        );
                    }
                    None => self.reply_error(msg, ERR_NO_SUCH_USER, "no user for this pid"),
                }
            }
            "GetSeat" => {
                let Some(seat) = vals.first().and_then(Value::as_str) else {
                    self.reply_error(msg, ERR_INVALID_ARGS, "GetSeat(s)");
                    return;
                };
                if seat == login1::SEAT0 {
                    self.reply_values(
                        msg,
                        "o",
                        &[Value::ObjectPath(login1::SEAT0_PATH.to_string())],
                    );
                } else {
                    self.reply_error(msg, ERR_NO_SUCH_SEAT, "unknown seat");
                }
            }
            "ListSessions" => {
                let mut out = Vec::new();
                for s in &self.sessions {
                    out.push(Value::Struct(vec![
                        Value::String(s.id.clone()),
                        Value::U32(s.uid),
                        Value::String(s.user.clone()),
                        Value::String(s.seat.clone()),
                        Value::ObjectPath(self.session_path(&s.id)),
                    ]));
                }
                self.reply_values(msg, "a(susso)", &[Value::Array(out)]);
            }
            "ListUsers" => {
                let mut uids: Vec<u32> = Vec::new();
                for s in &self.sessions {
                    if !uids.contains(&s.uid) {
                        uids.push(s.uid);
                    }
                }
                let mut out = Vec::new();
                for uid in uids {
                    let name = self
                        .sessions
                        .iter()
                        .find(|s| s.uid == uid)
                        .map(|s| s.user.clone())
                        .unwrap_or_default();
                    out.push(Value::Struct(vec![
                        Value::U32(uid),
                        Value::String(name),
                        Value::ObjectPath(login1::user_path(uid)),
                    ]));
                }
                self.reply_values(msg, "a(uso)", &[Value::Array(out)]);
            }
            "ListSeats" => {
                let out = vec![Value::Struct(vec![
                    Value::String(login1::SEAT0.to_string()),
                    Value::ObjectPath(login1::SEAT0_PATH.to_string()),
                ])];
                self.reply_values(msg, "a(so)", &[Value::Array(out)]);
            }
            "ListInhibitors" => {
                let mut out = Vec::new();
                for i in &self.inhibitors {
                    out.push(Value::Struct(vec![
                        Value::String(i.what.clone()),
                        Value::String(i.who.clone()),
                        Value::String(i.why.clone()),
                        Value::String(i.mode.clone()),
                        Value::U32(i.uid),
                        Value::U32(i.pid),
                    ]));
                }
                self.reply_values(msg, "a(ssssuu)", &[Value::Array(out)]);
            }
            "CreateSession" => self.create_session(msg),
            "ReleaseSession" => {
                let Some(id) = vals.first().and_then(Value::as_str) else {
                    self.reply_error(msg, ERR_INVALID_ARGS, "ReleaseSession(s)");
                    return;
                };
                let Some(idx) = self.find_session(id) else {
                    self.reply_error(msg, ERR_NO_SUCH_SESSION, "no such session");
                    return;
                };
                let uid = self.sessions[idx].uid;
                if self.authorized(msg, uid).is_none() {
                    return;
                }
                self.remove_session_by_id(id, false);
                self.reply_empty(msg);
            }
            "ActivateSession" => {
                let Some(id) = vals.first().and_then(Value::as_str) else {
                    self.reply_error(msg, ERR_INVALID_ARGS, "ActivateSession(s)");
                    return;
                };
                match self.find_session(id) {
                    Some(idx) => self.activate(msg, idx),
                    None => self.reply_error(msg, ERR_NO_SUCH_SESSION, "no such session"),
                }
            }
            "LockSession" => {
                let Some(id) = vals.first().and_then(Value::as_str) else {
                    self.reply_error(msg, ERR_INVALID_ARGS, "LockSession(s)");
                    return;
                };
                match self.find_session(id) {
                    Some(idx) => self.lock_session(msg, idx, true),
                    None => self.reply_error(msg, ERR_NO_SUCH_SESSION, "no such session"),
                }
            }
            "UnlockSession" => {
                let Some(id) = vals.first().and_then(Value::as_str) else {
                    self.reply_error(msg, ERR_INVALID_ARGS, "UnlockSession(s)");
                    return;
                };
                match self.find_session(id) {
                    Some(idx) => self.lock_session(msg, idx, false),
                    None => self.reply_error(msg, ERR_NO_SUCH_SESSION, "no such session"),
                }
            }
            "LockSessions" | "UnlockSessions" => {
                let uid = match self.caller_uid(msg) {
                    Some(u) => u,
                    None => return,
                };
                if uid != 0 {
                    self.reply_error(msg, ERR_ACCESS_DENIED, "global locking requires uid 0");
                    return;
                }
                let locked = member == "LockSessions";
                let ids: Vec<String> = self.sessions.iter().map(|s| s.id.clone()).collect();
                for id in ids {
                    self.set_locked(&id, locked);
                }
                self.reply_empty(msg);
            }
            "KillSession" => {
                if vals.len() != 3 {
                    self.reply_error(msg, ERR_INVALID_ARGS, "KillSession(ss i)");
                    return;
                }
                let (Some(id), Some(whom)) = (vals[0].as_str(), vals[1].as_str()) else {
                    self.reply_error(msg, ERR_INVALID_ARGS, "KillSession(ss i)");
                    return;
                };
                let Some(sig) = vals[2].as_i32() else {
                    self.reply_error(msg, ERR_INVALID_ARGS, "signal must be i32");
                    return;
                };
                match self.find_session(id) {
                    Some(idx) => self.kill_session(msg, idx, whom, sig),
                    None => self.reply_error(msg, ERR_NO_SUCH_SESSION, "no such session"),
                }
            }
            "TerminateSession" => {
                let Some(id) = vals.first().and_then(Value::as_str) else {
                    self.reply_error(msg, ERR_INVALID_ARGS, "TerminateSession(s)");
                    return;
                };
                let Some(idx) = self.find_session(id) else {
                    self.reply_error(msg, ERR_NO_SUCH_SESSION, "no such session");
                    return;
                };
                let uid = self.sessions[idx].uid;
                if self.authorized(msg, uid).is_none() {
                    return;
                }
                println!("LOGIND-SESSION-TERMINATE id={}", id);
                self.remove_session_by_id(id, true);
                self.reply_empty(msg);
            }
            "TerminateUser" => {
                let Some(uid) = vals.first().and_then(Value::as_u32) else {
                    self.reply_error(msg, ERR_INVALID_ARGS, "TerminateUser(u)");
                    return;
                };
                self.terminate_user(msg, uid);
            }
            "TerminateSeat" => {
                let Some(seat) = vals.first().and_then(Value::as_str) else {
                    self.reply_error(msg, ERR_INVALID_ARGS, "TerminateSeat(s)");
                    return;
                };
                self.terminate_seat(msg, seat);
            }
            "CanPowerOff" => self.can_result(msg, "poweroff"),
            "CanReboot" => self.can_result(msg, "reboot"),
            "CanSuspend" => self.can_result(msg, "suspend"),
            "PowerOff" => self.power_action(msg, false),
            "Reboot" => self.power_action(msg, true),
            "Suspend" => {
                self.reply_error(
                    msg,
                    ERR_NOT_SUPPORTED,
                    "suspend is not implemented: the kernel has no S3/S4 path",
                );
            }
            "Inhibit" => self.inhibit(msg),
            _ => self.reply_error(msg, ERR_UNKNOWN_METHOD, "unknown Manager method"),
        }
    }

    fn handle_session(&mut self, msg: &Message, idx: usize) {
        let member = msg.member.as_deref().unwrap_or("");
        let vals = match msg.values() {
            Ok(v) => v,
            Err(_) => {
                self.reply_error(msg, ERR_INVALID_ARGS, "invalid Session body");
                return;
            }
        };
        match member {
            "Terminate" => {
                let uid = self.sessions[idx].uid;
                if self.authorized(msg, uid).is_none() {
                    return;
                }
                let id = self.sessions[idx].id.clone();
                println!("LOGIND-SESSION-TERMINATE id={}", id);
                self.remove_session_by_id(&id, true);
                self.reply_empty(msg);
            }
            "Activate" => self.activate(msg, idx),
            "Lock" => self.lock_session(msg, idx, true),
            "Unlock" => self.lock_session(msg, idx, false),
            "SetLockedHint" => {
                let Some(on) = vals.first().and_then(Value::as_bool) else {
                    self.reply_error(msg, ERR_INVALID_ARGS, "SetLockedHint(b)");
                    return;
                };
                let uid = self.sessions[idx].uid;
                if self.authorized(msg, uid).is_none() {
                    return;
                }
                let id = self.sessions[idx].id.clone();
                self.set_locked(&id, on);
                self.reply_empty(msg);
            }
            "Kill" => {
                if vals.len() != 2 {
                    self.reply_error(msg, ERR_INVALID_ARGS, "Kill(si)");
                    return;
                }
                let Some(whom) = vals[0].as_str() else {
                    self.reply_error(msg, ERR_INVALID_ARGS, "Kill(si)");
                    return;
                };
                let Some(sig) = vals[1].as_i32() else {
                    self.reply_error(msg, ERR_INVALID_ARGS, "signal must be i32");
                    return;
                };
                self.kill_session(msg, idx, whom, sig);
            }
            _ => self.reply_error(msg, ERR_UNKNOWN_METHOD, "unknown Session method"),
        }
    }

    fn handle_seat(&mut self, msg: &Message) {
        let member = msg.member.as_deref().unwrap_or("");
        let vals = match msg.values() {
            Ok(v) => v,
            Err(_) => {
                self.reply_error(msg, ERR_INVALID_ARGS, "invalid Seat body");
                return;
            }
        };
        match member {
            "Terminate" => self.terminate_seat(msg, login1::SEAT0),
            "ActivateSession" => {
                let Some(id) = vals.first().and_then(Value::as_str) else {
                    self.reply_error(msg, ERR_INVALID_ARGS, "Seat.ActivateSession(s)");
                    return;
                };
                match self.find_session(id) {
                    Some(idx) if self.sessions[idx].seat == login1::SEAT0 => {
                        self.activate(msg, idx)
                    }
                    _ => self.reply_error(msg, ERR_NO_SUCH_SESSION, "no such session on seat0"),
                }
            }
            "SwitchTo" => {
                self.reply_error(
                    msg,
                    ERR_NOT_SUPPORTED,
                    "no virtual terminals exist; SwitchTo(vtnr) is not available",
                );
            }
            "SwitchToNext" | "SwitchToPrevious" => {
                let sessions = self.seat_sessions();
                if sessions.is_empty() {
                    self.reply_error(msg, ERR_NO_SUCH_SESSION, "no sessions on seat0");
                    return;
                }
                let current = self
                    .active
                    .as_deref()
                    .and_then(|id| sessions.iter().position(|i| self.sessions[*i].id == id));
                let next = if member == "SwitchToNext" {
                    match current {
                        Some(p) => (p + 1) % sessions.len(),
                        None => 0,
                    }
                } else {
                    match current {
                        Some(p) => (p + sessions.len() - 1) % sessions.len(),
                        None => sessions.len() - 1,
                    }
                };
                self.activate(msg, sessions[next]);
            }
            _ => self.reply_error(msg, ERR_UNKNOWN_METHOD, "unknown Seat method"),
        }
    }

    fn handle_user(&mut self, msg: &Message, uid: u32) {
        let member = msg.member.as_deref().unwrap_or("");
        let vals = match msg.values() {
            Ok(v) => v,
            Err(_) => {
                self.reply_error(msg, ERR_INVALID_ARGS, "invalid User body");
                return;
            }
        };
        match member {
            "Terminate" => self.terminate_user(msg, uid),
            "Kill" => {
                let Some(sig) = vals.first().and_then(Value::as_i32) else {
                    self.reply_error(msg, ERR_INVALID_ARGS, "User.Kill(i)");
                    return;
                };
                let caller = match self.caller_uid(msg) {
                    Some(u) => u,
                    None => return,
                };
                if caller != 0 && caller != uid {
                    self.reply_error(msg, ERR_ACCESS_DENIED, "caller may only signal its own user");
                    return;
                }
                if !(0..=64).contains(&sig) {
                    self.reply_error(msg, ERR_INVALID_ARGS, "invalid signal number");
                    return;
                }
                let pids: Vec<u32> = self
                    .sessions
                    .iter()
                    .filter(|s| s.uid == uid)
                    .map(|s| s.pid)
                    .collect();
                if pids.is_empty() {
                    self.reply_error(msg, ERR_NO_SUCH_USER, "no sessions for this uid");
                    return;
                }
                if sig != 0 {
                    for pid in pids {
                        if pid != 0 && pid != getpid() as u32 {
                            let _ = kill_sig(pid as i32, sig as usize);
                        }
                    }
                }
                self.reply_empty(msg);
            }
            _ => self.reply_error(msg, ERR_UNKNOWN_METHOD, "unknown User method"),
        }
    }

    fn handle_call(&mut self, msg: &Message) {
        let path = msg.path.as_deref().unwrap_or("");
        let iface = msg.interface.as_deref().unwrap_or("");
        let member = msg.member.as_deref().unwrap_or("");
        if self.verbose {
            println!(
                "LOGIND-CALL path={} iface={} member={}",
                path, iface, member
            );
        }
        if self.object_iface(path).is_none() {
            self.reply_error(msg, ERR_UNKNOWN_OBJECT, "unknown object path");
            return;
        }
        if iface == "org.freedesktop.DBus.Peer" {
            match member {
                "Ping" => self.reply_empty(msg),
                "GetMachineId" => self.reply_values(
                    msg,
                    "s",
                    &[Value::String(self.conn.machine_id().to_string())],
                ),
                _ => self.reply_error(msg, ERR_UNKNOWN_METHOD, "unknown Peer method"),
            }
            return;
        }
        if iface == "org.freedesktop.DBus.Introspectable" {
            if member != "Introspect" {
                self.reply_error(msg, ERR_UNKNOWN_METHOD, "unknown Introspectable method");
                return;
            }
            let xml = self.introspect_xml(path);
            self.reply_values(msg, "s", &[Value::String(xml)]);
            return;
        }
        if iface == "org.freedesktop.DBus.Properties" {
            self.handle_properties(msg, path);
            return;
        }
        if path == login1::MANAGER_PATH {
            if iface == login1::MANAGER_IFACE {
                self.handle_manager(msg);
            } else if iface == "org.ferrum.Login1" && member == "Exit" {
                self.reply_empty(msg);
                println!("LOGIND-EXIT reason=request");
                self.exit = true;
            } else {
                self.reply_error(msg, ERR_UNKNOWN_INTERFACE, "unknown Manager interface");
            }
            return;
        }
        if let Some(idx) = self.find_session_by_path(path) {
            if iface == login1::SESSION_IFACE {
                self.handle_session(msg, idx);
            } else {
                self.reply_error(msg, ERR_UNKNOWN_INTERFACE, "unknown Session interface");
            }
            return;
        }
        if path == login1::SEAT0_PATH {
            if iface == login1::SEAT_IFACE {
                self.handle_seat(msg);
            } else {
                self.reply_error(msg, ERR_UNKNOWN_INTERFACE, "unknown Seat interface");
            }
            return;
        }
        if let Some(uid) = path.strip_prefix(USER_PREFIX).and_then(parse_decimal) {
            if iface == login1::USER_IFACE {
                self.handle_user(msg, uid);
            } else {
                self.reply_error(msg, ERR_UNKNOWN_INTERFACE, "unknown User interface");
            }
        }
    }

    fn introspect_xml(&self, path: &str) -> String {
        if path == login1::MANAGER_PATH {
            let mut s = String::new();
            s.push_str("<!DOCTYPE node PUBLIC \"-//freedesktop//DTD D-BUS Object Introspection 1.0//EN\"\n");
            s.push_str("\"http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd\">\n");
            s.push_str("<node name=\"/org/freedesktop/login1\">\n");
            s.push_str("<interface name=\"org.freedesktop.login1.Manager\">\n");
            s.push_str("<method name=\"GetSession\"><arg type=\"s\" direction=\"in\"/><arg type=\"o\" direction=\"out\"/></method>\n");
            s.push_str("<method name=\"GetSessionByPID\"><arg type=\"u\" direction=\"in\"/><arg type=\"o\" direction=\"out\"/></method>\n");
            s.push_str("<method name=\"GetUser\"><arg type=\"u\" direction=\"in\"/><arg type=\"o\" direction=\"out\"/></method>\n");
            s.push_str("<method name=\"GetUserByPID\"><arg type=\"u\" direction=\"in\"/><arg type=\"o\" direction=\"out\"/></method>\n");
            s.push_str("<method name=\"GetSeat\"><arg type=\"s\" direction=\"in\"/><arg type=\"o\" direction=\"out\"/></method>\n");
            s.push_str("<method name=\"ListSessions\"><arg type=\"a(susso)\" direction=\"out\"/></method>\n");
            s.push_str("<method name=\"ListUsers\"><arg type=\"a(uso)\" direction=\"out\"/></method>\n");
            s.push_str("<method name=\"ListSeats\"><arg type=\"a(so)\" direction=\"out\"/></method>\n");
            s.push_str("<method name=\"ListInhibitors\"><arg type=\"a(ssssuu)\" direction=\"out\"/></method>\n");
            s.push_str("<method name=\"CreateSession\"><arg type=\"u\" direction=\"in\"/><arg type=\"u\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"u\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"b\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"s\" direction=\"out\"/><arg type=\"o\" direction=\"out\"/><arg type=\"s\" direction=\"out\"/><arg type=\"s\" direction=\"out\"/><arg type=\"u\" direction=\"out\"/><arg type=\"b\" direction=\"out\"/></method>\n");
            s.push_str("<method name=\"ReleaseSession\"><arg type=\"s\" direction=\"in\"/></method>\n");
            s.push_str("<method name=\"ActivateSession\"><arg type=\"s\" direction=\"in\"/></method>\n");
            s.push_str("<method name=\"LockSession\"><arg type=\"s\" direction=\"in\"/></method>\n");
            s.push_str("<method name=\"UnlockSession\"><arg type=\"s\" direction=\"in\"/></method>\n");
            s.push_str("<method name=\"LockSessions\"/>\n");
            s.push_str("<method name=\"UnlockSessions\"/>\n");
            s.push_str("<method name=\"KillSession\"><arg type=\"s\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"i\" direction=\"in\"/></method>\n");
            s.push_str("<method name=\"TerminateSession\"><arg type=\"s\" direction=\"in\"/></method>\n");
            s.push_str("<method name=\"TerminateUser\"><arg type=\"u\" direction=\"in\"/></method>\n");
            s.push_str("<method name=\"TerminateSeat\"><arg type=\"s\" direction=\"in\"/></method>\n");
            s.push_str("<method name=\"PowerOff\"><arg type=\"b\" direction=\"in\"/></method>\n");
            s.push_str("<method name=\"Reboot\"><arg type=\"b\" direction=\"in\"/></method>\n");
            s.push_str("<method name=\"Suspend\"><arg type=\"b\" direction=\"in\"/></method>\n");
            s.push_str("<method name=\"CanPowerOff\"><arg type=\"s\" direction=\"out\"/></method>\n");
            s.push_str("<method name=\"CanReboot\"><arg type=\"s\" direction=\"out\"/></method>\n");
            s.push_str("<method name=\"CanSuspend\"><arg type=\"s\" direction=\"out\"/></method>\n");
            s.push_str("<method name=\"Inhibit\"><arg type=\"s\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"h\" direction=\"out\"/></method>\n");
            s.push_str("<signal name=\"SessionNew\"><arg type=\"s\"/><arg type=\"o\"/></signal>\n");
            s.push_str("<signal name=\"SessionRemoved\"><arg type=\"s\"/><arg type=\"o\"/></signal>\n");
            s.push_str("<signal name=\"UserNew\"><arg type=\"u\"/><arg type=\"o\"/></signal>\n");
            s.push_str("<signal name=\"UserRemoved\"><arg type=\"u\"/><arg type=\"o\"/></signal>\n");
            s.push_str("<signal name=\"PrepareForShutdown\"><arg type=\"b\"/></signal>\n");
            s.push_str("<property name=\"NCurrentSessions\" type=\"t\" access=\"read\"/>\n");
            s.push_str("<property name=\"NCurrentInhibitors\" type=\"t\" access=\"read\"/>\n");
            s.push_str("<property name=\"SessionsMax\" type=\"t\" access=\"read\"/>\n");
            s.push_str("<property name=\"InhibitorsMax\" type=\"t\" access=\"read\"/>\n");
            s.push_str("<property name=\"BlockInhibited\" type=\"s\" access=\"read\"/>\n");
            s.push_str("<property name=\"DelayInhibited\" type=\"s\" access=\"read\"/>\n");
            s.push_str("<property name=\"PreparingForShutdown\" type=\"b\" access=\"read\"/>\n");
            s.push_str("<property name=\"PreparingForSleep\" type=\"b\" access=\"read\"/>\n");
            s.push_str("</interface>\n");
            s.push_str("<interface name=\"org.ferrum.Login1\">\n<method name=\"Exit\"/>\n</interface>\n");
            s.push_str(common_xml());
            s.push_str("</node>\n");
            return s;
        }
        if path == login1::SEAT0_PATH {
            let mut s = String::new();
            s.push_str("<!DOCTYPE node PUBLIC \"-//freedesktop//DTD D-BUS Object Introspection 1.0//EN\"\n");
            s.push_str("\"http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd\">\n");
            s.push_str("<node name=\"/org/freedesktop/login1/seat/seat0\">\n");
            s.push_str("<interface name=\"org.freedesktop.login1.Seat\">\n");
            s.push_str("<method name=\"Terminate\"/>\n");
            s.push_str("<method name=\"ActivateSession\"><arg type=\"s\" direction=\"in\"/></method>\n");
            s.push_str("<method name=\"SwitchTo\"><arg type=\"u\" direction=\"in\"/></method>\n");
            s.push_str("<method name=\"SwitchToNext\"/>\n");
            s.push_str("<method name=\"SwitchToPrevious\"/>\n");
            s.push_str("<property name=\"Id\" type=\"s\" access=\"read\"/>\n");
            s.push_str("<property name=\"ActiveSession\" type=\"(so)\" access=\"read\"/>\n");
            s.push_str("<property name=\"CanTTY\" type=\"b\" access=\"read\"/>\n");
            s.push_str("<property name=\"CanGraphical\" type=\"b\" access=\"read\"/>\n");
            s.push_str("<property name=\"CanMultiSession\" type=\"b\" access=\"read\"/>\n");
            s.push_str("<property name=\"Sessions\" type=\"a(so)\" access=\"read\"/>\n");
            s.push_str("</interface>\n");
            s.push_str(common_xml());
            s.push_str("</node>\n");
            return s;
        }
        if self.find_session_by_path(path).is_some() {
            let mut s = String::new();
            s.push_str("<!DOCTYPE node PUBLIC \"-//freedesktop//DTD D-BUS Object Introspection 1.0//EN\"\n");
            s.push_str("\"http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd\">\n");
            s.push_str(&format!("<node name=\"{}\">\n", path));
            s.push_str("<interface name=\"org.freedesktop.login1.Session\">\n");
            s.push_str("<method name=\"Terminate\"/>\n");
            s.push_str("<method name=\"Activate\"/>\n");
            s.push_str("<method name=\"Lock\"/>\n");
            s.push_str("<method name=\"Unlock\"/>\n");
            s.push_str("<method name=\"SetLockedHint\"><arg type=\"b\" direction=\"in\"/></method>\n");
            s.push_str("<method name=\"Kill\"><arg type=\"s\" direction=\"in\"/><arg type=\"i\" direction=\"in\"/></method>\n");
            s.push_str("<signal name=\"Lock\"/>\n");
            s.push_str("<signal name=\"Unlock\"/>\n");
            for p in self.prop_names(path, login1::SESSION_IFACE) {
                let ty = self
                    .prop_for(path, p)
                    .map(|(sig, _)| sig)
                    .unwrap_or("s");
                let access = if *p == "LockedHint" { "readwrite" } else { "read" };
                s.push_str(&format!(
                    "<property name=\"{}\" type=\"{}\" access=\"{}\"/>\n",
                    p, ty, access
                ));
            }
            s.push_str("</interface>\n");
            s.push_str(common_xml());
            s.push_str("</node>\n");
            return s;
        }
        if let Some(uid) = path.strip_prefix(USER_PREFIX).and_then(parse_decimal) {
            let mut s = String::new();
            s.push_str("<!DOCTYPE node PUBLIC \"-//freedesktop//DTD D-BUS Object Introspection 1.0//EN\"\n");
            s.push_str("\"http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd\">\n");
            s.push_str(&format!("<node name=\"{}\">\n", path));
            s.push_str("<interface name=\"org.freedesktop.login1.User\">\n");
            s.push_str("<method name=\"Terminate\"/>\n");
            s.push_str("<method name=\"Kill\"><arg type=\"i\" direction=\"in\"/></method>\n");
            for p in self.prop_names(path, login1::USER_IFACE) {
                let ty = self
                    .prop_for(path, p)
                    .map(|(sig, _)| sig)
                    .unwrap_or("s");
                s.push_str(&format!(
                    "<property name=\"{}\" type=\"{}\" access=\"read\"/>\n",
                    p, ty
                ));
            }
            s.push_str("</interface>\n");
            s.push_str(common_xml());
            s.push_str("</node>\n");
            let _ = uid;
            return s;
        }
        String::new()
    }

    fn handle_message(&mut self, msg: Message) {
        match msg.kind {
            wire::TYPE_CALL => self.handle_call(&msg),
            wire::TYPE_SIGNAL => {
                if msg.member.as_deref() == Some("NameLost") {
                    println!("LOGIND-NAMELOST");
                }
            }
            _ => {}
        }
    }

    /// Drain messages already queued inside `Conn` (for example the first
    /// activation call, which the broker delivers before the RequestName
    /// reply while `Conn::call` is blocked).  A queued message is not visible
    /// as socket POLLIN, so every loop must drain the queue unconditionally.
    fn drain_conn(&mut self) -> bool {
        loop {
            match self.conn.try_recv() {
                Ok(Some(msg)) => self.handle_message(msg),
                Ok(None) => return true,
                Err(ConnError::Disconnected) => {
                    println!("LOGIND-DISCONNECT");
                    self.exit = true;
                    return false;
                }
                Err(e) => {
                    println!("LOGIND-FAIL recv {}", e);
                    self.exit = true;
                    return false;
                }
            }
            if self.exit {
                return false;
            }
        }
    }

    fn poll_once(&mut self) {
        if !self.drain_conn() {
            return;
        }
        let mut pfds: Vec<PollFd> = Vec::with_capacity(self.inhibitors.len() + 1);
        pfds.push(PollFd::new(self.conn.fd(), os::POLLIN));
        for inh in &self.inhibitors {
            pfds.push(PollFd::new(inh.read_fd, os::POLLIN));
        }
        let r = poll(&mut pfds, 200);
        if r >= 0 {
            let mut released: Vec<usize> = Vec::new();
            for (i, inh) in self.inhibitors.iter().enumerate() {
                let rev = pfds
                    .get(i + 1)
                    .map(|p| p.revents)
                    .unwrap_or(0);
                if rev & (os::POLLHUP | os::POLLERR | os::POLLNVAL) != 0 {
                    let _ = inh;
                    released.push(i);
                }
            }
            for i in released.into_iter().rev() {
                self.release_inhibitor_at(i);
            }
            let crev = pfds.first().map(|p| p.revents).unwrap_or(0);
            if crev & (os::POLLERR | os::POLLNVAL) != 0 {
                println!("LOGIND-DISCONNECT reason=poll");
                self.exit = true;
                return;
            }
            if crev & (os::POLLIN | os::POLLHUP) != 0 {
                if !self.drain_conn() {
                    return;
                }
            }
        }
        self.reap_dead_sessions();
    }

    fn run(&mut self) -> i32 {
        println!(
            "LOGIND-READY name={} unique={} pid={} sessions_max={} inhibitors_max={} allow_power={}",
            login1::LOGIN1_NAME,
            self.conn.unique_name(),
            Dec(getpid() as i64),
            Dec(MAX_SESSIONS as i64),
            Dec(MAX_INHIBITORS as i64),
            if self.allow_power { 1 } else { 0 }
        );
        while !self.exit {
            if STOP_REQUESTED.load(Ordering::Relaxed) {
                println!("LOGIND-SIGNAL stop");
                break;
            }
            self.poll_once();
        }
        for inh in self.inhibitors.drain(..) {
            os::close(inh.read_fd);
        }
        println!("LOGIND-EXIT code=0");
        0
    }
}

fn common_xml() -> &'static str {
    "<interface name=\"org.freedesktop.DBus.Peer\">\n\
     <method name=\"Ping\"/>\n\
     <method name=\"GetMachineId\"><arg type=\"s\" direction=\"out\"/></method>\n\
     </interface>\n\
     <interface name=\"org.freedesktop.DBus.Introspectable\">\n\
     <method name=\"Introspect\"><arg type=\"s\" direction=\"out\"/></method>\n\
     </interface>\n\
     <interface name=\"org.freedesktop.DBus.Properties\">\n\
     <method name=\"Get\"><arg type=\"s\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"v\" direction=\"out\"/></method>\n\
     <method name=\"Set\"><arg type=\"s\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"v\" direction=\"in\"/></method>\n\
     <method name=\"GetAll\"><arg type=\"s\" direction=\"in\"/><arg type=\"a{sv}\" direction=\"out\"/></method>\n\
     <signal name=\"PropertiesChanged\"><arg type=\"s\"/><arg type=\"a{sv}\"/><arg type=\"as\"/></signal>\n\
     </interface>\n"
}

fn connect_bus(address: &[u8]) -> Option<Conn> {
    let mut opts = Options::new();
    opts.negotiate_unix_fd = true;
    opts.call_timeout_ms = 15_000;
    match Conn::connect(address, &opts) {
        Ok(c) => Some(c),
        Err(e) => {
            println!("LOGIND-FAIL connect {}", e);
            None
        }
    }
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let _ = signal(SIGTERM, on_term as *const () as usize);
    let _ = signal(SIGINT, on_term as *const () as usize);

    let mut address = DEFAULT_ADDRESS.to_vec();
    // Standard D-Bus activation: the bus passes the address it listens on.
    if let Some(v) = env_lookup(b"DBUS_STARTER_ADDRESS") {
        if let Some(path) = v.strip_prefix(b"unix:path=") {
            if !path.is_empty() && path.len() <= 107 {
                address = path.to_vec();
            }
        }
    }
    let mut allow_power = false;
    let mut verbose = false;
    let mut i = 1usize;
    while let Some(a) = arg_str(argc, argv, i) {
        if a == b"--address" {
            match arg_str(argc, argv, i + 1) {
                Some(v) if !v.is_empty() && v.len() <= 107 => {
                    address = v.to_vec();
                    i += 2;
                }
                _ => usage(),
            }
        } else if a == b"--allow-power" {
            allow_power = true;
            i += 1;
        } else if a == b"--verbose" || a == b"-v" {
            verbose = true;
            i += 1;
        } else if a == b"--help" || a == b"-h" {
            usage();
        } else {
            usage();
        }
    }
    let mut conn = match connect_bus(&address) {
        Some(c) => c,
        None => return 1,
    };
    match conn.request_name(login1::LOGIN1_NAME, 0) {
        Ok(1) | Ok(4) => {}
        Ok(r) => {
            println!("LOGIND-FAIL RequestName reply={}", Dec(r as i64));
            return 1;
        }
        Err(e) => {
            println!("LOGIND-FAIL RequestName {}", e);
            return 1;
        }
    }
    let mut svc = Svc {
        conn,
        sessions: Vec::new(),
        inhibitors: Vec::new(),
        next_session: 1,
        active: None,
        allow_power,
        verbose,
        exit: false,
        last_reap_ms: 0,
        preparing_shutdown: false,
    };
    let code = svc.run();
    code
}
