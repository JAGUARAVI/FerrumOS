//! `polkitd`: native `org.freedesktop.PolicyKit1` authority.
//!
//! This is a bounded PolicyKit authority over the native credential model:
//!
//!   * the caller and subject uid come from the broker's kernel-backed peer
//!     credentials (`GetConnectionUnixUser`/`PID`) or a live `/proc` read;
//!   * active sessions are read from the native `logind` service when it is
//!     running;
//!   * the action catalog below uses the upstream implicit values for the
//!     login1/NetworkManager/accounts/colord actions this image actually
//!     exposes;
//!   * an interactive check is delegated to a registered authentication agent
//!     over the real `BeginAuthentication`/`AuthenticationAgentResponse`
//!     protocol.  Registration requires uid 0.  The authority trusts a
//!     successful response from that privileged agent, mirroring polkit's
//!     setuid agent-helper boundary; the shipped `/bin/polkit-agent` verifies
//!     the user's password against the native Argon2id shadow store before it
//!     responds.
//!
//! Not implemented: temporary authorizations, cancellation retention,
//! polkit rules/JS, SELinux/AppArmor mediation, localization catalogs and a
//! graphical agent dialog.  `AuthenticationAgentResponse` is accepted only
//! from the registered agent's unique bus name.
//!
//! Usage: polkitd [--address PATH] [--verbose]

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
#[path = "../dbus/svc.rs"]
mod svc;

use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use crate::conn::Conn;
use crate::svc::{Handler, IfaceDef, MethodDef, ObjectDef, Outcome, PropDef, Service};
use crate::wire::{Message, Value};

const DEFAULT_ADDRESS: &[u8] = b"/run/dbus/system_bus_socket";
const NAME: &str = "org.freedesktop.PolicyKit1";
const ROOT: &str = "/org/freedesktop/PolicyKit1/Authority";
const IFACE: &str = "org.freedesktop.PolicyKit1.Authority";
const AGENT_IFACE: &str = "org.freedesktop.PolicyKit1.AuthenticationAgent";
const LOGIN1: &str = "org.freedesktop.login1";
const LOGIN1_PATH: &str = "/org/freedesktop/login1";
const LOGIN1_MANAGER: &str = "org.freedesktop.login1.Manager";
const SESSION_IFACE: &str = "org.freedesktop.login1.Session";

const ERR_FAILED: &str = "org.freedesktop.PolicyKit1.Error.Failed";
const ERR_CANCELLED: &str = "org.freedesktop.PolicyKit1.Error.Cancelled";
const ERR_NOT_SUPPORTED: &str = "org.freedesktop.PolicyKit1.Error.NotSupported";
const ERR_INVALID_ARGS: &str = "org.freedesktop.DBus.Error.InvalidArgs";
const ERR_ACCESS_DENIED: &str = "org.freedesktop.DBus.Error.AccessDenied";

const AUTH_NO: u32 = 0;
const AUTH_YES: u32 = 1;
const AUTH_SELF: u32 = 2;
const AUTH_ADMIN: u32 = 3;
const AUTH_SELF_KEEP: u32 = 4;
const AUTH_ADMIN_KEEP: u32 = 5;
const FLAG_ALLOW_USER_INTERACTION: u32 = 1;
const MAX_AGENTS: usize = 8;
const MAX_PENDING: usize = 8;
// The decision runs a real Argon2id verification in a separate process.
// The desktop gate measures roughly 2.3-3.0 s for the 31 MiB m=31MiB/t=3
// profile under QEMU TCG, but the helper is scheduled beside D-Bus traffic on
// a loaded host; keep a deliberately generous but still bounded window.
const CHECK_TIMEOUT_MS: u64 = 900_000;

struct Action {
    id: &'static str,
    description: &'static str,
    message: &'static str,
    any: u32,
    inactive: u32,
    active: u32,
}

const ACTIONS: &[Action] = &[
    Action { id: "org.freedesktop.login1.power-off", description: "Power off the system", message: "Authentication is required to power off the system.", any: AUTH_ADMIN_KEEP, inactive: AUTH_ADMIN_KEEP, active: AUTH_YES },
    Action { id: "org.freedesktop.login1.power-off-multiple-sessions", description: "Power off while other users are logged in", message: "Authentication is required to power off the system while other users are logged in.", any: AUTH_ADMIN_KEEP, inactive: AUTH_ADMIN_KEEP, active: AUTH_YES },
    Action { id: "org.freedesktop.login1.reboot", description: "Reboot the system", message: "Authentication is required to reboot the system.", any: AUTH_ADMIN_KEEP, inactive: AUTH_ADMIN_KEEP, active: AUTH_YES },
    Action { id: "org.freedesktop.login1.reboot-multiple-sessions", description: "Reboot while other users are logged in", message: "Authentication is required to reboot the system while other users are logged in.", any: AUTH_ADMIN_KEEP, inactive: AUTH_ADMIN_KEEP, active: AUTH_YES },
    Action { id: "org.freedesktop.login1.suspend", description: "Suspend the system", message: "Authentication is required to suspend the system.", any: AUTH_ADMIN_KEEP, inactive: AUTH_ADMIN_KEEP, active: AUTH_YES },
    Action { id: "org.freedesktop.login1.hibernate", description: "Hibernate the system", message: "Authentication is required to hibernate the system.", any: AUTH_ADMIN_KEEP, inactive: AUTH_ADMIN_KEEP, active: AUTH_YES },
    Action { id: "org.freedesktop.login1.inhibit-block-shutdown", description: "Inhibit system shutdown", message: "Authentication is required to inhibit system shutdown.", any: AUTH_NO, inactive: AUTH_YES, active: AUTH_YES },
    Action { id: "org.freedesktop.login1.inhibit-delay-shutdown", description: "Delay system shutdown", message: "Authentication is required to delay system shutdown.", any: AUTH_YES, inactive: AUTH_YES, active: AUTH_YES },
    Action { id: "org.freedesktop.login1.inhibit-block-sleep", description: "Inhibit system sleep", message: "Authentication is required to inhibit system sleep.", any: AUTH_NO, inactive: AUTH_YES, active: AUTH_YES },
    Action { id: "org.freedesktop.login1.inhibit-delay-sleep", description: "Delay system sleep", message: "Authentication is required to delay system sleep.", any: AUTH_YES, inactive: AUTH_YES, active: AUTH_YES },
    Action { id: "org.freedesktop.login1.inhibit-block-idle", description: "Inhibit automatic suspend", message: "Authentication is required to inhibit automatic suspend.", any: AUTH_YES, inactive: AUTH_YES, active: AUTH_YES },
    Action { id: "org.freedesktop.NetworkManager.network-control", description: "Control network connections", message: "Authentication is required to control network connections.", any: AUTH_ADMIN_KEEP, inactive: AUTH_ADMIN_KEEP, active: AUTH_YES },
    Action { id: "org.freedesktop.NetworkManager.settings.modify.system", description: "Modify system network connections", message: "Authentication is required to modify system network connections.", any: AUTH_ADMIN_KEEP, inactive: AUTH_ADMIN_KEEP, active: AUTH_ADMIN_KEEP },
    Action { id: "org.freedesktop.NetworkManager.settings.modify.own", description: "Modify own network connections", message: "Authentication is required to modify own network connections.", any: AUTH_YES, inactive: AUTH_YES, active: AUTH_YES },
    Action { id: "org.freedesktop.accounts.change-own-user-data", description: "Change own user data", message: "Authentication is required to change your own user data.", any: AUTH_SELF, inactive: AUTH_SELF, active: AUTH_SELF },
    Action { id: "org.freedesktop.accounts.user-administration", description: "Administer user accounts", message: "Authentication is required to administer user accounts.", any: AUTH_ADMIN_KEEP, inactive: AUTH_ADMIN_KEEP, active: AUTH_ADMIN_KEEP },
    Action { id: "org.freedesktop.color-manager.modify-profile", description: "Modify color profiles", message: "Authentication is required to modify color profiles.", any: AUTH_ADMIN_KEEP, inactive: AUTH_ADMIN_KEEP, active: AUTH_ADMIN_KEEP },
    Action { id: "org.freedesktop.policykit.exec", description: "Run a program as another user", message: "Authentication is required to run a program as another user.", any: AUTH_ADMIN, inactive: AUTH_ADMIN, active: AUTH_ADMIN },
];

const PROPS: &[PropDef] = &[
    svc::prop("BackendName", "s"),
    svc::prop("BackendVersion", "s"),
    svc::prop("BackendFeatures", "u"),
];

const METHODS: &[MethodDef] = &[
    svc::method("EnumerateActions", "s", "a(ssssssuuua{ss})"),
    svc::method("CheckAuthorization", "(sa{sv})sa{ss}us", "(bba{ss})"),
    svc::method("CancelCheckAuthorization", "s", ""),
    svc::method("RegisterAuthenticationAgent", "(sa{sv})ss", ""),
    svc::method("UnregisterAuthenticationAgent", "(sa{sv})ss", ""),
    svc::method("AuthenticationAgentResponse", "s(sa{sv})", ""),
    svc::method("AuthenticationAgentResponse2", "us(sa{sv})", ""),
];

static AUTHORITY_IFACE: IfaceDef = IfaceDef {
    name: IFACE,
    props: PROPS,
    methods: METHODS,
    signals: &[],
};

static ROOT_IFACES: &[&IfaceDef] = &[&AUTHORITY_IFACE];
static OBJECTS: &[&IfaceDef] = ROOT_IFACES;

struct Agent {
    sender: String,
    path: String,
    subject_uid: u32,
    locale: String,
}

struct Pending {
    src: String,
    serial: u32,
    cookie: String,
    cancel_id: String,
    expected_uid: u32,
    begin_serial: u32,
    deadline: u64,
    action_id: String,
    agent_sender: String,
}

#[derive(Clone, Copy)]
struct Subject {
    uid: u32,
    pid: u32,
    has_pid: bool,
}

struct Authority {
    agents: Vec<Agent>,
    pending: Vec<Pending>,
    cookie_seq: u64,
}

fn variant_field<'a>(dict: &'a Value, key: &str) -> Option<(&'a str, &'a Value)> {
    let Value::Array(items) = dict else {
        return None;
    };
    for item in items {
        let Value::Struct(fields) = item else {
            continue;
        };
        if fields.len() != 2 || fields[0].as_str() != Some(key) {
            continue;
        }
        if let Value::Variant(sig, v) = &fields[1] {
            return Some((sig.as_str(), v));
        }
    }
    None
}

fn dict_str<'a>(dict: &'a Value, key: &str) -> Option<&'a str> {
    variant_field(dict, key).and_then(|(_, v)| v.as_str())
}

fn dict_u32(dict: &Value, key: &str) -> Option<u32> {
    variant_field(dict, key).and_then(|(_, v)| match v {
        Value::U32(x) => Some(*x),
        Value::U64(x) => Some(*x as u32),
        Value::I32(x) if *x >= 0 => Some(*x as u32),
        _ => None,
    })
}

fn dict_u64(dict: &Value, key: &str) -> Option<u64> {
    variant_field(dict, key).and_then(|(_, v)| match v {
        Value::U64(x) => Some(*x),
        Value::U32(x) => Some(*x as u64),
        _ => None,
    })
}

fn action(id: &str) -> Option<&'static Action> {
    ACTIONS.iter().find(|a| a.id == id)
}

fn parse_identity(v: &Value) -> Option<u32> {
    let Value::Struct(fields) = v else {
        return None;
    };
    if fields.len() != 2 || fields[0].as_str() != Some("unix-user") {
        return None;
    }
    dict_u32(&fields[1], "uid")
}

fn ss_dict<'a>(entries: Vec<(&'static str, &'a str)>) -> Value {
    Value::Array(
        entries
            .into_iter()
            .map(|(k, v)| {
                Value::Struct(vec![
                    Value::String(k.to_string()),
                    Value::String(v.to_string()),
                ])
            })
            .collect(),
    )
}

fn sv_dict(entries: Vec<(&'static str, &'static str, Value)>) -> Value {
    Value::Array(
        entries
            .into_iter()
            .map(|(k, sig, v)| {
                Value::Struct(vec![
                    Value::String(k.to_string()),
                    Value::Variant(sig.to_string(), Box::new(v)),
                ])
            })
            .collect(),
    )
}

fn connection_uid_pid(conn: &mut Conn, sender: &str) -> Result<(u32, u32), String> {
    let uid_reply = conn
        .call(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "GetConnectionUnixUser",
            "s",
            &[Value::String(sender.to_string())],
        )
        .map_err(|e| format!("GetConnectionUnixUser: {}", e))?;
    let uid = uid_reply
        .values()
        .ok()
        .and_then(|v| v.first().and_then(Value::as_u32));
    let pid_reply = conn
        .call(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "GetConnectionUnixProcessID",
            "s",
            &[Value::String(sender.to_string())],
        )
        .map_err(|e| format!("GetConnectionUnixProcessID: {}", e))?;
    let pid = pid_reply
        .values()
        .ok()
        .and_then(|v| v.first().and_then(Value::as_u32));
    match (uid, pid) {
        (Some(uid), Some(pid)) => Ok((uid, pid)),
        _ => Err("bus driver returned no peer identity".to_string()),
    }
}

fn proc_uid(pid: u32) -> Option<u32> {
    let path = format!("/proc/{}/status", pid);
    let text = svc::read_text(path.as_bytes(), 16 * 1024)?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            let first = rest.split_whitespace().next()?;
            return svc::parse_u32(first);
        }
    }
    None
}

fn proc_starttime(pid: u32) -> Option<u64> {
    let path = format!("/proc/{}/stat", pid);
    let text = svc::read_text(path.as_bytes(), 16 * 1024)?;
    let close = text.rfind(')')?;
    let rest = &text[close + 1..];
    // After the comm field, field 3 (state) is index 0.  starttime is field 22
    // in the kernel's 1-based numbering, i.e. index 19 here.
    rest.split_whitespace().nth(19)?.parse::<u64>().ok()
}

fn parse_subject(
    v: &Value,
    conn: &mut Conn,
    caller_uid: u32,
    caller_pid: u32,
) -> Result<Subject, (String, String)> {
    let Value::Struct(fields) = v else {
        return Err((ERR_INVALID_ARGS.to_string(), "subject must be (sa{sv})".to_string()));
    };
    if fields.len() != 2 {
        return Err((ERR_INVALID_ARGS.to_string(), "subject shape".to_string()));
    }
    let Some(kind) = fields[0].as_str() else {
        return Err((ERR_INVALID_ARGS.to_string(), "subject kind must be a string".to_string()));
    };
    let details = &fields[1];
    match kind {
        "unix-user" => {
            let Some(uid) = dict_u32(details, "uid") else {
                return Err((ERR_INVALID_ARGS.to_string(), "unix-user subject needs uid".to_string()));
            };
            if svc::passwd_by_uid(uid).is_none() {
                return Err((ERR_FAILED.to_string(), "subject uid does not exist".to_string()));
            }
            Ok(Subject { uid, pid: 0, has_pid: false })
        }
        "unix-process" => {
            let Some(pid) = dict_u32(details, "pid") else {
                return Err((ERR_INVALID_ARGS.to_string(), "unix-process subject needs pid".to_string()));
            };
            if pid == 0 {
                return Err((ERR_INVALID_ARGS.to_string(), "pid must be non-zero".to_string()));
            }
            let uid = if pid == caller_pid {
                caller_uid
            } else if let Some(uid) = proc_uid(pid) {
                uid
            } else {
                return Err((
                    ERR_FAILED.to_string(),
                    "cannot resolve the subject pid to a live process".to_string(),
                ));
            };
            if let Some(want) = dict_u64(details, "start-time") {
                if want != 0 {
                    match proc_starttime(pid) {
                        Some(have) if have == want => {}
                        Some(_) => {
                            return Err((
                                ERR_FAILED.to_string(),
                                "subject start-time does not match the live process"
                                    .to_string(),
                            ))
                        }
                        None => {
                            return Err((
                                ERR_FAILED.to_string(),
                                "cannot verify the subject start-time".to_string(),
                            ))
                        }
                    }
                }
            }
            Ok(Subject { uid, pid, has_pid: true })
        }
        "system-bus-name" => {
            let Some(name) = dict_str(details, "name") else {
                return Err((
                    ERR_INVALID_ARGS.to_string(),
                    "system-bus-name subject needs name".to_string(),
                ));
            };
            match connection_uid_pid(conn, name) {
                Ok((uid, pid)) => Ok(Subject { uid, pid, has_pid: true }),
                Err(e) => Err((ERR_FAILED.to_string(), e)),
            }
        }
        _ => Err((
            ERR_NOT_SUPPORTED.to_string(),
            format!("subject kind {} is not supported", kind),
        )),
    }
}

/// True when logind reports an active session for `uid`.  A missing logind is
/// not an error: the subject is simply treated as having no session, so the
/// action's `implicit_any` value applies.
fn session_active(conn: &mut Conn, uid: u32) -> Option<bool> {
    if !conn.name_has_owner(LOGIN1).unwrap_or(false) {
        return None;
    }
    let reply = conn
        .call(LOGIN1, LOGIN1_PATH, LOGIN1_MANAGER, "ListSessions", "", &[])
        .ok()?;
    if reply.kind != crate::wire::TYPE_RETURN {
        return None;
    }
    let vals = reply.values().ok()?;
    let sessions = vals.first().and_then(Value::as_array)?;
    for s in sessions {
        let Value::Struct(f) = s else { continue };
        if f.len() < 5 || f[1].as_u32() != Some(uid) {
            continue;
        }
        let Some(path) = f[4].as_str() else { continue };
        let active = conn
            .call(
                LOGIN1,
                path,
                "org.freedesktop.DBus.Properties",
                "Get",
                "ss",
                &[
                    Value::String(SESSION_IFACE.to_string()),
                    Value::String("Active".to_string()),
                ],
            )
            .ok()?;
        if active.kind != crate::wire::TYPE_RETURN {
            continue;
        }
        let ok = active
            .values()
            .ok()
            .and_then(|v| v.first().cloned())
            .and_then(|v| match v {
                Value::Variant(_, inner) => inner.as_bool(),
                _ => None,
            })
            .unwrap_or(false);
        if ok {
            return Some(true);
        }
    }
    Some(false)
}

fn fake_call(src: &str, serial: u32) -> Message {
    Message {
        kind: crate::wire::TYPE_CALL,
        flags: 0,
        serial,
        path: None,
        interface: None,
        member: None,
        error_name: None,
        reply_serial: None,
        destination: None,
        sender: Some(src.to_string()),
        signature: String::new(),
        body: Vec::new(),
        fds: Vec::new(),
        fd_count: 0,
    }
}

fn reply_check(conn: &mut Conn, p: &Pending, authorized: bool, challenge: bool, log: &str) {
    let call = fake_call(&p.src, p.serial);
    let result = Value::Struct(vec![
        Value::Bool(authorized),
        Value::Bool(challenge),
        Value::Array(Vec::new()),
    ]);
    let _ = conn.reply(&call, "(bba{ss})", &[result]);
    println!(
        "POLKITD-CHECK cookie={} action={} authorized={} challenge={} result={}",
        p.cookie,
        p.action_id,
        if authorized { 1 } else { 0 },
        if challenge { 1 } else { 0 },
        log
    );
}

impl Authority {
    fn new() -> Authority {
        Authority {
            agents: Vec::new(),
            pending: Vec::new(),
            cookie_seq: 1,
        }
    }

    fn cookie(&mut self) -> String {
        self.cookie_seq = self.cookie_seq.wrapping_add(1);
        format!(
            "{:016x}{:08x}",
            os::now_ms(),
            (self.cookie_seq as u32) ^ (getpid() as u32)
        )
    }

    fn agent_for(&self, need_admin: bool, subject_uid: u32) -> Option<usize> {
        if need_admin {
            self.agents.iter().position(|a| a.subject_uid == 0)
        } else {
            self.agents
                .iter()
                .position(|a| a.subject_uid == subject_uid)
        }
    }

    fn find_pending_cookie(&self, cookie: &str) -> Option<usize> {
        self.pending.iter().position(|p| p.cookie == cookie)
    }

    fn find_pending_cancel(&self, id: &str) -> Option<usize> {
        if id.is_empty() {
            return None;
        }
        self.pending.iter().position(|p| p.cancel_id == id)
    }

    fn send_begin(
        &mut self,
        conn: &mut Conn,
        agent_idx: usize,
        action: &Action,
        cookie: &str,
        expected_uid: u32,
        caller_pid: u32,
    ) -> Result<u32, String> {
        let agent = &self.agents[agent_idx];
        let caller_pid_text = format!("{}", caller_pid);
        let details = ss_dict(vec![
            ("polkit.message", action.message),
            ("polkit.gettext_domain", "ferrum"),
            ("polkit.caller-pid", caller_pid_text.as_str()),
        ]);
        let ident = Value::Struct(vec![
            Value::String("unix-user".to_string()),
            sv_dict(vec![("uid", "u", Value::U32(expected_uid))]),
        ]);
        conn.send_call_only(
            &agent.sender,
            &agent.path,
            AGENT_IFACE,
            "BeginAuthentication",
            "sssa{ss}sa(sa{sv})",
            &[
                Value::String(action.id.to_string()),
                Value::String(action.message.to_string()),
                Value::String(String::new()),
                details,
                Value::String(cookie.to_string()),
                Value::Array(vec![ident]),
            ],
        )
        .map_err(|e| format!("BeginAuthentication: {}", e))
    }

    fn cleanup_agent(&mut self, sender: &str) {
        self.agents.retain(|a| a.sender != sender);
        // Pending checks whose agent disconnected can no longer succeed.
        let mut i = 0;
        while i < self.pending.len() {
            if self.pending[i].agent_sender == sender {
                let p = self.pending.remove(i);
                // The caller will see the timeout path; the reply is sent by
                // the caller of this helper, not here.
                let _ = p;
            } else {
                i += 1;
            }
        }
    }
}

impl Handler for Authority {
    fn get_property(
        &mut self,
        _conn: &mut Conn,
        path: &str,
        iface: &str,
        name: &str,
    ) -> Option<(&'static str, Value)> {
        if path != ROOT || iface != IFACE {
            return None;
        }
        Some(match name {
            "BackendName" => ("s", Value::String("ferrum-native".to_string())),
            "BackendVersion" => ("s", Value::String("0.1".to_string())),
            "BackendFeatures" => ("u", Value::U32(0)),
            _ => return None,
        })
    }

    fn call(
        &mut self,
        conn: &mut Conn,
        msg: &Message,
        path: &str,
        iface: &str,
        member: &str,
        vals: &[Value],
    ) -> Outcome {
        if path != ROOT || iface != IFACE {
            return Outcome::Error(svc::ERR_UNKNOWN_OBJECT, "unknown object".to_string());
        }
        let sender = msg.sender.as_deref().unwrap_or("");
        let (caller_uid, caller_pid) = match connection_uid_pid(conn, sender) {
            Ok(v) => v,
            Err(e) => return Outcome::Error(ERR_FAILED, e),
        };
        match member {
            "EnumerateActions" => {
                let mut out = Vec::new();
                for a in ACTIONS {
                    out.push(Value::Struct(vec![
                        Value::String(a.id.to_string()),
                        Value::String(a.description.to_string()),
                        Value::String(a.message.to_string()),
                        Value::String("FerrumOS".to_string()),
                        Value::String(String::new()),
                        Value::String(String::new()),
                        Value::U32(a.any),
                        Value::U32(a.inactive),
                        Value::U32(a.active),
                        Value::Array(Vec::new()),
                    ]));
                }
                Outcome::Reply("a(ssssssuuua{ss})", vec![Value::Array(out)])
            }
            "CheckAuthorization" => {
                if vals.len() != 5 {
                    return Outcome::Error(
                        ERR_INVALID_ARGS,
                        "CheckAuthorization((sa{sv})sa{ss}us)".to_string(),
                    );
                }
                let subject = match parse_subject(&vals[0], conn, caller_uid, caller_pid) {
                    Ok(s) => s,
                    Err((name, text)) => return Outcome::Error(if name == ERR_INVALID_ARGS {
                        ERR_INVALID_ARGS
                    } else if name == ERR_NOT_SUPPORTED {
                        ERR_NOT_SUPPORTED
                    } else {
                        ERR_FAILED
                    }, text),
                };
                let Some(action_id) = vals[1].as_str() else {
                    return Outcome::Error(ERR_INVALID_ARGS, "action id must be a string".to_string());
                };
                let Some(action) = action(action_id) else {
                    return Outcome::Error(ERR_FAILED, format!("unknown action {}", action_id));
                };
                let flags = vals[3].as_u32().unwrap_or(0);
                let cancel_id = vals[4].as_str().unwrap_or("").to_string();
                let active = session_active(conn, subject.uid);
                let implicit = match active {
                    None => action.any,
                    Some(true) => action.active,
                    Some(false) => action.inactive,
                };
                let is_auth = matches!(
                    implicit,
                    AUTH_SELF | AUTH_ADMIN | AUTH_SELF_KEEP | AUTH_ADMIN_KEEP
                );
                // Native root is the administrative identity: it exercises the
                // same authority as an authenticated admin without an agent.
                if subject.uid == 0 {
                    return Outcome::Reply(
                        "(bba{ss})",
                        vec![Value::Struct(vec![
                            Value::Bool(true),
                            Value::Bool(false),
                            Value::Array(Vec::new()),
                        ])],
                    );
                }
                if implicit == AUTH_YES {
                    return Outcome::Reply(
                        "(bba{ss})",
                        vec![Value::Struct(vec![
                            Value::Bool(true),
                            Value::Bool(false),
                            Value::Array(Vec::new()),
                        ])],
                    );
                }
                if !is_auth {
                    return Outcome::Reply(
                        "(bba{ss})",
                        vec![Value::Struct(vec![
                            Value::Bool(false),
                            Value::Bool(false),
                            Value::Array(Vec::new()),
                        ])],
                    );
                }
                let need_admin = matches!(implicit, AUTH_ADMIN | AUTH_ADMIN_KEEP);
                let Some(agent_idx) = self.agent_for(need_admin, subject.uid) else {
                    return Outcome::Reply(
                        "(bba{ss})",
                        vec![Value::Struct(vec![
                            Value::Bool(false),
                            Value::Bool(true),
                            Value::Array(Vec::new()),
                        ])],
                    );
                };
                if flags & FLAG_ALLOW_USER_INTERACTION == 0 {
                    return Outcome::Reply(
                        "(bba{ss})",
                        vec![Value::Struct(vec![
                            Value::Bool(false),
                            Value::Bool(true),
                            Value::Array(Vec::new()),
                        ])],
                    );
                }
                if self.pending.len() >= MAX_PENDING {
                    return Outcome::Error(
                        "org.freedesktop.DBus.Error.LimitsExceeded",
                        "too many pending authorization checks".to_string(),
                    );
                }
                let cookie = self.cookie();
                let expected_uid = if need_admin { 0 } else { subject.uid };
                let begin_serial = match self.send_begin(
                    conn,
                    agent_idx,
                    action,
                    &cookie,
                    expected_uid,
                    caller_pid,
                ) {
                    Ok(s) => s,
                    Err(e) => return Outcome::Error(ERR_FAILED, e),
                };
                let agent_sender = self.agents[agent_idx].sender.clone();
                self.pending.push(Pending {
                    src: sender.to_string(),
                    serial: msg.serial,
                    cookie: cookie.clone(),
                    cancel_id,
                    expected_uid,
                    begin_serial,
                    deadline: os::now_ms().saturating_add(CHECK_TIMEOUT_MS),
                    action_id: action.id.to_string(),
                    agent_sender,
                });
                println!(
                    "POLKITD-CHECK-START cookie={} action={} subject_uid={} admin={}",
                    cookie,
                    action.id,
                    Dec(subject.uid as i64),
                    if need_admin { 1 } else { 0 }
                );
                Outcome::Deferred
            }
            "CancelCheckAuthorization" => {
                let Some(id) = vals.first().and_then(Value::as_str) else {
                    return Outcome::Error(ERR_INVALID_ARGS, "CancelCheckAuthorization(s)".to_string());
                };
                if let Some(idx) = self.find_pending_cancel(id) {
                    let p = self.pending.remove(idx);
                    let call = fake_call(&p.src, p.serial);
                    let _ = conn.reply_error(
                        &call,
                        ERR_CANCELLED,
                        "the authorization check was cancelled",
                    );
                    println!("POLKITD-CANCEL cookie={} id={}", p.cookie, id);
                    Outcome::Reply("", Vec::new())
                } else {
                    Outcome::Error(ERR_FAILED, "no such cancellation id".to_string())
                }
            }
            "RegisterAuthenticationAgent" => {
                if caller_uid != 0 {
                    return Outcome::Error(
                        ERR_ACCESS_DENIED,
                        "authentication agents must run with uid 0".to_string(),
                    );
                }
                if vals.len() != 3 {
                    return Outcome::Error(
                        ERR_INVALID_ARGS,
                        "RegisterAuthenticationAgent((sa{sv})ss)".to_string(),
                    );
                }
                let subject = match parse_subject(&vals[0], conn, caller_uid, caller_pid) {
                    Ok(s) => s,
                    Err((_, text)) => return Outcome::Error(ERR_INVALID_ARGS, text),
                };
                let Some(locale) = vals[1].as_str() else {
                    return Outcome::Error(ERR_INVALID_ARGS, "locale must be a string".to_string());
                };
                let Some(agent_path) = vals[2].as_str() else {
                    return Outcome::Error(ERR_INVALID_ARGS, "agent path must be an object path".to_string());
                };
                if !agent_path.starts_with('/') || agent_path.len() > 255 {
                    return Outcome::Error(ERR_INVALID_ARGS, "invalid agent object path".to_string());
                }
                if let Some(pos) = self
                    .agents
                    .iter()
                    .position(|a| a.sender == sender && a.path == agent_path)
                {
                    self.agents[pos].subject_uid = subject.uid;
                    self.agents[pos].locale = locale.to_string();
                } else if self.agents.len() >= MAX_AGENTS {
                    return Outcome::Error(
                        "org.freedesktop.DBus.Error.LimitsExceeded",
                        "too many authentication agents".to_string(),
                    );
                } else {
                    self.agents.push(Agent {
                        sender: sender.to_string(),
                        path: agent_path.to_string(),
                        subject_uid: subject.uid,
                        locale: locale.to_string(),
                    });
                }
                println!(
                    "POLKITD-AGENT-REGISTER subject_uid={} path={}",
                    Dec(subject.uid as i64),
                    agent_path
                );
                Outcome::Reply("", Vec::new())
            }
            "UnregisterAuthenticationAgent" => {
                if caller_uid != 0 {
                    return Outcome::Error(
                        ERR_ACCESS_DENIED,
                        "authentication agents must run with uid 0".to_string(),
                    );
                }
                let Some(agent_path) = vals.get(2).and_then(Value::as_str) else {
                    return Outcome::Error(
                        ERR_INVALID_ARGS,
                        "UnregisterAuthenticationAgent((sa{sv})ss)".to_string(),
                    );
                };
                if let Some(pos) = self
                    .agents
                    .iter()
                    .position(|a| a.sender == sender && a.path == agent_path)
                {
                    self.agents.remove(pos);
                    println!("POLKITD-AGENT-UNREGISTER path={}", agent_path);
                    Outcome::Reply("", Vec::new())
                } else {
                    Outcome::Error(ERR_FAILED, "no such agent".to_string())
                }
            }
            "AuthenticationAgentResponse" | "AuthenticationAgentResponse2" => {
                let (cookie, identity, claimed_uid) = if member == "AuthenticationAgentResponse2" {
                    if vals.len() != 3 {
                        return Outcome::Error(
                            ERR_INVALID_ARGS,
                            "AuthenticationAgentResponse2(us(sa{sv}))".to_string(),
                        );
                    }
                    let Some(uid) = vals[0].as_u32() else {
                        return Outcome::Error(ERR_INVALID_ARGS, "agent uid must be u32".to_string());
                    };
                    let (Some(cookie), Some(identity)) =
                        (vals[1].as_str(), vals.get(2))
                    else {
                        return Outcome::Error(ERR_INVALID_ARGS, "bad agent response".to_string());
                    };
                    (cookie, identity, Some(uid))
                } else {
                    if vals.len() != 2 {
                        return Outcome::Error(
                            ERR_INVALID_ARGS,
                            "AuthenticationAgentResponse(s(sa{sv}))".to_string(),
                        );
                    }
                    let (Some(cookie), Some(identity)) = (vals[0].as_str(), vals.get(1)) else {
                        return Outcome::Error(ERR_INVALID_ARGS, "bad agent response".to_string());
                    };
                    (cookie, identity, None)
                };
                if let Some(uid) = claimed_uid {
                    if uid != caller_uid {
                        return Outcome::Error(
                            ERR_ACCESS_DENIED,
                            "agent response uid does not match the bus peer".to_string(),
                        );
                    }
                }
                let Some(idx) = self.find_pending_cookie(cookie) else {
                    return Outcome::Error(ERR_FAILED, "no pending check for that cookie".to_string());
                };
                if self.pending[idx].agent_sender != sender {
                    return Outcome::Error(
                        ERR_ACCESS_DENIED,
                        "only the registered agent may answer this cookie".to_string(),
                    );
                }
                let Some(identity_uid) = parse_identity(identity) else {
                    return Outcome::Error(
                        ERR_INVALID_ARGS,
                        "only a unix-user identity can complete an authentication".to_string(),
                    );
                };
                let p = self.pending.remove(idx);
                if identity_uid == p.expected_uid {
                    reply_check(conn, &p, true, false, "agent-ok");
                    Outcome::Reply("", Vec::new())
                } else {
                    reply_check(conn, &p, false, false, "agent-wrong-uid");
                    Outcome::Reply("", Vec::new())
                }
            }
            _ => Outcome::Error(svc::ERR_UNKNOWN_METHOD, "unknown PolicyKit method".to_string()),
        }
    }

    fn message(&mut self, conn: &mut Conn, msg: &Message) {
        // An agent that rejects BeginAuthentication (wrong password, cancel,
        // dialog error) sends a METHOD_ERROR reply.  Fail the pending check.
        if msg.kind == crate::wire::TYPE_ERROR {
            if let Some(reply_serial) = msg.reply_serial {
                if let Some(idx) = self.pending.iter().position(|p| p.begin_serial == reply_serial) {
                    let p = self.pending.remove(idx);
                    reply_check(conn, &p, false, false, "agent-error");
                }
            }
        }
        if msg.kind == crate::wire::TYPE_SIGNAL
            && msg.interface.as_deref() == Some("org.freedesktop.DBus")
            && msg.member.as_deref() == Some("NameOwnerChanged")
        {
            if let Ok(vals) = msg.values() {
                if vals.len() == 3 {
                    if let (Some(name), Some(_old), Some(new)) =
                        (vals[0].as_str(), vals[1].as_str(), vals[2].as_str())
                    {
                        if new.is_empty() {
                            let mut gone: Vec<Pending> = Vec::new();
                            let mut i = 0;
                            while i < self.pending.len() {
                                if self.pending[i].agent_sender == name {
                                    gone.push(self.pending.remove(i));
                                } else {
                                    i += 1;
                                }
                            }
                            for p in gone {
                                reply_check(conn, &p, false, false, "agent-gone");
                            }
                            self.agents.retain(|a| a.sender != name);
                        }
                    }
                }
            }
        }
    }

    fn tick(&mut self, conn: &mut Conn) {
        let now = os::now_ms();
        let mut i = 0;
        while i < self.pending.len() {
            if now >= self.pending[i].deadline {
                let p = self.pending.remove(i);
                reply_check(conn, &p, false, false, "timeout");
            } else {
                i += 1;
            }
        }
    }
}

fn arg_str(argc: usize, argv: *const *const u8, i: usize) -> Option<&'static [u8]> {
    unsafe { argv_get(argc, argv, i) }
}

fn usage() -> ! {
    println!("usage: polkitd [--address PATH] [--verbose]");
    exit(2)
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let mut address = DEFAULT_ADDRESS.to_vec();
    if let Some(v) = env_lookup(b"DBUS_STARTER_ADDRESS") {
        if let Some(path) = v.strip_prefix(b"unix:path=") {
            if !path.is_empty() && path.len() <= 107 {
                address = path.to_vec();
            }
        }
    }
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
        } else if a == b"--verbose" || a == b"-v" {
            verbose = true;
            i += 1;
        } else if a == b"--help" || a == b"-h" {
            usage();
        } else {
            usage();
        }
    }
    let objects = vec![ObjectDef::new(ROOT, OBJECTS)];
    let mut service = match Service::connect(&address, NAME, "POLKITD", objects, verbose) {
        Ok(s) => s,
        Err(e) => {
            println!("POLKITD-FAIL {}", e);
            return 1;
        }
    };
    // Watch agent disconnects so a pending interactive check fails promptly
    // instead of waiting for the full timeout.
    let _ = service.conn.call(
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
        "AddMatch",
        "s",
        &[Value::String(
            "type='signal',interface='org.freedesktop.DBus',member='NameOwnerChanged'"
                .to_string(),
        )],
    );
    service.run(&mut Authority::new())
}
