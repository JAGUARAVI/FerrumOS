//! FerrumOS native D-Bus M1 broker.
//!
//! Single-threaded no_std event loop over non-blocking AF_UNIX streams.
//! Bounded clients, bounded queues, strict wire validation and no panics on
//! malformed peer input.

#![allow(dead_code)]

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use crate::conn::Rx;
use crate::os;
use crate::policy::{BusType, Policy};
use crate::wire::{self, Build, Message, Value, MAX_FDS, MAX_MESSAGE};

pub const BUS_NAME: &str = "org.freedesktop.DBus";
pub const BUS_PATH: &str = "/org/freedesktop/DBus";
pub const BUS_IFACE: &str = "org.freedesktop.DBus";
pub const DEFAULT_GUID: &str = "0123456789abcdef0123456789abcdef";

pub const NAME_FLAG_ALLOW_REPLACEMENT: u32 = 1;
pub const NAME_FLAG_REPLACE_EXISTING: u32 = 2;
pub const NAME_FLAG_DO_NOT_QUEUE: u32 = 4;

pub const REQUEST_PRIMARY_OWNER: u32 = 1;
pub const REQUEST_IN_QUEUE: u32 = 2;
pub const REQUEST_EXISTS: u32 = 3;
pub const REQUEST_ALREADY_OWNER: u32 = 4;

pub const RELEASE_RELEASED: u32 = 1;
pub const RELEASE_NON_EXISTENT: u32 = 2;
pub const RELEASE_NOT_OWNER: u32 = 3;

const MAX_MATCHES: usize = 16;
const MAX_OUT_QUEUE: usize = 64;
const AUTH_TIMEOUT_MS: u64 = 30_000;
const PARTIAL_TIMEOUT_MS: u64 = 60_000;
const OUT_TIMEOUT_MS: u64 = 60_000;
const ACCEPT_BACKLOG: u32 = 16;
const MAX_SERVICES: usize = 64;
const MAX_PENDING: usize = 32;
const ACTIVATION_TIMEOUT_MS: u64 = 120_000;
// The admin directory wins over the vendor directory, matching the usual
// system/session-bus search order.  On the shipped image the initrd
// `/usr/share` files are the only activation metadata; test images can add a
// `.service` under `/disk` or pass `--service-dir`.
const SYSTEM_SERVICE_DIRS: [&[u8]; 3] = [
    b"/disk/etc/dbus-1/system-services",
    b"/usr/share/dbus-1/services",
    b"/disk/usr/share/dbus-1/services",
];
const SESSION_SERVICE_DIRS: [&[u8]; 3] = [
    b"/disk/etc/dbus-1/services",
    b"/usr/share/dbus-1/services",
    b"/disk/usr/share/dbus-1/services",
];

const ERR_FAILED: &str = "org.freedesktop.DBus.Error.Failed";
const ERR_INVALID_ARGS: &str = "org.freedesktop.DBus.Error.InvalidArgs";
const ERR_UNKNOWN_METHOD: &str = "org.freedesktop.DBus.Error.UnknownMethod";
const ERR_UNKNOWN_INTERFACE: &str = "org.freedesktop.DBus.Error.UnknownInterface";
const ERR_UNKNOWN_OBJECT: &str = "org.freedesktop.DBus.Error.UnknownObject";
const ERR_NAME_HAS_NO_OWNER: &str = "org.freedesktop.DBus.Error.NameHasNoOwner";
const ERR_MATCH_NOT_FOUND: &str = "org.freedesktop.DBus.Error.MatchRuleNotFound";
const ERR_SERVICE_UNKNOWN: &str = "org.freedesktop.DBus.Error.ServiceUnknown";
const ERR_ACCESS_DENIED: &str = "org.freedesktop.DBus.Error.AccessDenied";
const ERR_NOT_SUPPORTED: &str = "org.freedesktop.DBus.Error.NotSupported";
const ERR_LIMITS: &str = "org.freedesktop.DBus.Error.LimitsExceeded";
const ERR_UNKNOWN_PROPERTY: &str = "org.freedesktop.DBus.Error.UnknownProperty";
const ERR_PROPERTY_READ_ONLY: &str = "org.freedesktop.DBus.Error.PropertyReadOnly";
const ERR_SPAWN_EXEC_FAILED: &str = "org.freedesktop.DBus.Error.Spawn.ExecFailed";
const ERR_SPAWN_CHILD_EXITED: &str = "org.freedesktop.DBus.Error.Spawn.ChildExited";
const ERR_TIMED_OUT: &str = "org.freedesktop.DBus.Error.TimedOut";

struct FdSet {
    fds: Vec<i32>,
}

impl Drop for FdSet {
    fn drop(&mut self) {
        for fd in self.fds.drain(..) {
            os::close(fd);
        }
    }
}

struct Out {
    data: Vec<u8>,
    fds: Option<Rc<FdSet>>,
    fds_sent: bool,
    since: u64,
}

/// Maximum number of positional `argN` constraints in one match rule.  A
/// real desktop rule uses at most a handful; the bound keeps decoding work and
/// memory fixed for a hostile client.
const MAX_ARG_RULES: usize = 8;

struct Rule {
    raw: String,
    kind: Option<String>,
    interface: Option<String>,
    member: Option<String>,
    path: Option<String>,
    path_namespace: Option<String>,
    sender: Option<String>,
    /// Positional string constraints: `(index, value)` from `argN`.  Each
    /// value matches a string/object-path/signature argument at that index.
    args: Vec<(u8, String)>,
    /// `arg0namespace`: the first body argument is a bus name and the rule
    /// matches when `value` equals the first dotted element or is that name.
    arg0namespace: Option<String>,
    /// `eavesdrop='true'`: receive unicast traffic not addressed to this
    /// connection (only permitted in monitor mode or by bus policy).
    eavesdrop: bool,
}

struct Client {
    fd: i32,
    uid: u32,
    pid: u32,
    gid: u32,
    /// Kernel supplementary groups captured from `/proc/<pid>/status` at
    /// accept time (primary GID is always included).
    groups: Vec<u32>,
    /// True when the kernel supplied the peer's out-of-band identity.
    /// An empty EXTERNAL authorization identity is accepted only with real
    /// peer credentials, never as a fallback for "unknown".
    peercred: bool,
    authed: bool,
    begun: bool,
    unix_fd: bool,
    helloed: bool,
    unique: Option<String>,
    auth_buf: Vec<u8>,
    auth_waiting_uid: bool,
    rx: Rx,
    out: VecDeque<Out>,
    auth_deadline: u64,
    partial_since: u64,
    out_since: u64,
    close_after_out: bool,
    close_reason: &'static str,
    matches: Vec<Rule>,
    /// `BecomeMonitor` turned this connection into a read-only monitor: it
    /// receives every routed message, may not send, and owns no names.
    monitor: bool,
}

struct ServiceEntry {
    name: String,
    exec: String,
    source: String,
}

struct PendingCall {
    src: usize,
    dest: String,
    msg: Message,
    since: u64,
}

struct Activation {
    name: String,
    pid: i32,
    since: u64,
}

impl Drop for Client {
    fn drop(&mut self) {
        os::close(self.fd);
    }
}

/// One queued waiter for a well-known name.  The flags are those of the
/// `RequestName` call that put the connection in the queue, so a later
/// `ALLOW_REPLACEMENT` update or a `DO_NOT_QUEUE` request behaves per spec.
#[derive(Clone)]
struct QueueEntry {
    id: usize,
    allow_replacement: bool,
}

struct NameEntry {
    name: String,
    owner: usize,
    allow_replacement: bool,
    queue: Vec<QueueEntry>,
}

pub struct Options {
    pub address: Vec<u8>,
    pub max_clients: usize,
    pub machine_id: String,
    pub verbose: bool,
    pub bus_type: BusType,
    /// Parsed policy file bytes (`--config-file` or the default path chosen by
    /// the daemon).  `None` selects the built-in system/session policy.
    pub config: Option<Vec<u8>>,
    /// Extra activation directories; empty means the bus-type default list.
    pub service_dirs: Vec<Vec<u8>>,
}

pub struct Server {
    listener: i32,
    address: Vec<u8>,
    clients: Vec<Option<Client>>,
    names: Vec<NameEntry>,
    services: Vec<ServiceEntry>,
    bus_type: BusType,
    policy: Policy,
    service_dirs: Vec<Vec<u8>>,
    pending: Vec<PendingCall>,
    activating: Vec<Activation>,
    activation_env: Vec<(String, String)>,
    next_unique: u32,
    bus_serial: u32,
    machine_id: String,
    verbose: bool,
    shutting_down: bool,
    shutdown_deadline: u64,
    accepted_total: u64,
    rejected_total: u64,
    activated_total: u64,
    activation_failed_total: u64,
    /// Enforced queue/traffic bounds.  Values come from the bus config
    /// `<limit>` elements and are clamped to what this single-threaded broker
    /// can honestly deliver.
    max_matches: usize,
    max_out_queue: usize,
    max_pending: usize,
    max_message: usize,
}

impl Drop for Server {
    fn drop(&mut self) {
        os::close(self.listener);
    }
}

fn is_unique_name(name: &str) -> bool {
    name.starts_with(':') && name.len() > 2 && name.len() <= 255
}

fn valid_well_known(name: &str) -> bool {
    if name.is_empty() || name.len() > 255 || name.starts_with(':') || name == BUS_NAME {
        return false;
    }
    let mut elems = 0;
    for part in name.split('.') {
        if part.is_empty() || part.len() > 64 {
            return false;
        }
        if part.as_bytes()[0].is_ascii_digit()
            || !part
                .as_bytes()
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
        {
            return false;
        }
        elems += 1;
    }
    elems >= 2
}

fn valid_rule_value(s: &str) -> bool {
    !s.is_empty() && s.len() <= 255 && !s.as_bytes().contains(&0)
}

/// Wire message type as the string used in match rules.
fn kind_name(kind: u8) -> &'static str {
    match kind {
        wire::TYPE_CALL => "method_call",
        wire::TYPE_RETURN => "method_return",
        wire::TYPE_ERROR => "error",
        wire::TYPE_SIGNAL => "signal",
        _ => "unknown",
    }
}

/// True when object path `path` is `namespace` itself or lives underneath it.
fn path_is_in_namespace(path: &str, namespace: &str) -> bool {
    namespace == "/"
        || path == namespace
        || (path.starts_with(namespace) && path.as_bytes().get(namespace.len()) == Some(&b'/'))
}

fn parse_rule(raw: &str) -> Result<Rule, &'static str> {
    if raw.len() > 1024 {
        return Err("match rule too long");
    }
    let mut rule = Rule {
        raw: raw.to_string(),
        kind: None,
        interface: None,
        member: None,
        path: None,
        path_namespace: None,
        sender: None,
        args: Vec::new(),
        arg0namespace: None,
        eavesdrop: false,
    };
    let bytes = raw.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let ks = i;
        while i < bytes.len() && bytes[i] != b'=' {
            i += 1;
        }
        if i >= bytes.len() {
            return Err("match rule missing =");
        }
        let key = core::str::from_utf8(&bytes[ks..i]).map_err(|_| "match key UTF-8")?;
        i += 1;
        while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t') {
            i += 1;
        }
        if i >= bytes.len() {
            return Err("match rule missing value");
        }
        let value = if bytes[i] == b'\'' || bytes[i] == b'"' {
            let q = bytes[i];
            i += 1;
            let mut v = Vec::new();
            let mut closed = false;
            while i < bytes.len() {
                let b = bytes[i];
                i += 1;
                if b == b'\\' && i < bytes.len() {
                    v.push(bytes[i]);
                    i += 1;
                } else if b == q {
                    closed = true;
                    break;
                } else {
                    v.push(b);
                }
            }
            if !closed {
                return Err("match rule unterminated quote");
            }
            core::str::from_utf8(&v)
                .map_err(|_| "match value UTF-8")?
                .to_string()
        } else {
            let vs = i;
            while i < bytes.len() && bytes[i] != b',' {
                i += 1;
            }
            core::str::from_utf8(&bytes[vs..i])
                .map_err(|_| "match value UTF-8")?
                .trim()
                .to_string()
        };
        if !valid_rule_value(&value) {
            return Err("invalid match value");
        }
        let duplicate = match key {
            "type" => rule.kind.is_some(),
            "interface" => rule.interface.is_some(),
            "member" => rule.member.is_some(),
            "path" => rule.path.is_some(),
            "path_namespace" => rule.path_namespace.is_some(),
            "sender" => rule.sender.is_some(),
            "arg0namespace" => rule.arg0namespace.is_some(),
            "eavesdrop" => false,
            _ if key.starts_with("arg") && key.len() > 3 => {
                let Ok(idx) = key[3..].parse::<u8>() else {
                    return Err("argN index is not a number");
                };
                if idx as usize >= MAX_ARG_RULES || idx >= 64 {
                    return Err("argN index out of range");
                }
                if rule.args.iter().any(|(i, _)| *i == idx) {
                    return Err("duplicate argN key");
                }
                if rule.args.len() >= MAX_ARG_RULES {
                    return Err("too many argN keys");
                }
                false
            }
            _ => return Err("unsupported match rule key"),
        };
        if duplicate {
            return Err("duplicate match rule key");
        }
        match key {
            "type" => rule.kind = Some(value),
            "interface" => rule.interface = Some(value),
            "member" => rule.member = Some(value),
            "path" => {
                if value.is_empty() || value.as_bytes()[0] != b'/' {
                    return Err("path must be an absolute object path");
                }
                rule.path = Some(value);
            }
            "path_namespace" => {
                if value != "/" && (value.is_empty() || value.as_bytes()[0] != b'/') {
                    return Err("path_namespace must be an absolute object path");
                }
                rule.path_namespace = Some(value);
            }
            "sender" => rule.sender = Some(value),
            "arg0namespace" => {
                if !valid_well_known(&value) && !is_unique_name(&value) {
                    return Err("arg0namespace must be a bus name");
                }
                rule.arg0namespace = Some(value);
            }
            "eavesdrop" => {
                if value != "true" && value != "false" {
                    return Err("eavesdrop must be true or false");
                }
                rule.eavesdrop = value == "true";
            }
            _ => {
                let idx = key[3..].parse::<u8>().map_err(|_| "argN index is not a number")?;
                rule.args.push((idx, value));
            }
        }
        while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t') {
            i += 1;
        }
        if i < bytes.len() {
            if bytes[i] != b',' {
                return Err("match rule missing comma");
            }
            i += 1;
        }
    }
    if let Some(k) = &rule.kind {
        if k != "signal" && k != "method_call" && k != "method_return" && k != "error" {
            return Err("unknown match rule message type");
        }
    }
    rule.args.sort_by_key(|(i, _)| *i);
    Ok(rule)
}

/// String-like body arguments for the `argN`/`arg0namespace` match rules.
/// The wire layer validated the signature and body already, so a decode
/// failure simply means no positional rule can match.  `None` marks a
/// non-string argument; an empty string is a real value and matches `argN=''`.
fn signal_args(msg: &Message) -> Vec<Option<String>> {
    let mut out = Vec::new();
    let Ok(vals) = msg.values() else {
        return out;
    };
    for v in vals.iter().take(MAX_ARG_RULES) {
        match v {
            Value::String(s) | Value::ObjectPath(s) | Value::Signature(s) => {
                out.push(Some(s.clone()))
            }
            _ => out.push(None),
        }
    }
    out
}

/// True when a bus name `name` is `namespace` or a dotted member of it.
fn name_in_namespace(name: &str, namespace: &str) -> bool {
    name == namespace
        || (name.starts_with(namespace)
            && name.as_bytes().get(namespace.len()) == Some(&b'.'))
}

/// Parse a D-Bus `.service` file.  Only the two keys the bus needs are read;
/// `User=`/`SystemdService=` are ignored because this broker has no user
/// switching or systemd unit manager.
fn parse_service_file(data: &[u8]) -> Option<(String, String)> {
    let text = core::str::from_utf8(data).ok()?;
    let mut section = "";
    let mut name: Option<String> = None;
    let mut exec: Option<String> = None;
    for raw in text.lines() {
        let line = os::trim_ascii(raw.as_bytes());
        if line.is_empty() || line[0] == b'#' || line[0] == b';' {
            continue;
        }
        if line[0] == b'[' && line[line.len() - 1] == b']' {
            section = core::str::from_utf8(&line[1..line.len() - 1]).unwrap_or("");
            continue;
        }
        if section != "D-BUS Service" {
            continue;
        }
        let Some(eq) = line.iter().position(|b| *b == b'=') else {
            continue;
        };
        let key = os::trim_ascii(&line[..eq]);
        let val = os::trim_ascii(&line[eq + 1..]);
        let Ok(val) = core::str::from_utf8(val) else {
            continue;
        };
        match key {
            b"Name" => name = Some(val.to_string()),
            b"Exec" => exec = Some(val.to_string()),
            _ => {}
        }
    }
    Some((name?, exec?))
}

/// Split an `Exec=` command line into argv.  This is deliberately not a
/// shell: whitespace separates words, single/double quotes group, and a
/// backslash escapes the next byte.  No expansion, redirection or pipes.
fn split_command(exec: &str) -> Vec<String> {
    let bytes = exec.as_bytes();
    let mut out = Vec::new();
    let mut cur: Vec<u8> = Vec::new();
    let mut quote: u8 = 0;
    let mut any = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        i += 1;
        if quote != 0 {
            if b == quote {
                quote = 0;
            } else if b == b'\\' && i < bytes.len() {
                cur.push(bytes[i]);
                i += 1;
            } else {
                cur.push(b);
            }
            any = true;
            continue;
        }
        match b {
            b'\'' | b'"' => {
                quote = b;
                any = true;
            }
            b'\\' if i < bytes.len() => {
                cur.push(bytes[i]);
                i += 1;
                any = true;
            }
            b' ' | b'\t' => {
                if any {
                    if let Ok(s) = core::str::from_utf8(&cur) {
                        out.push(s.to_string());
                    }
                    cur.clear();
                    any = false;
                    if out.len() >= 32 {
                        return out;
                    }
                }
            }
            _ => {
                cur.push(b);
                any = true;
            }
        }
    }
    if any {
        if let Ok(s) = core::str::from_utf8(&cur) {
            out.push(s.to_string());
        }
    }
    out
}

impl Server {
    pub fn new(opts: &Options) -> Result<Server, i32> {
        let policy = match Policy::load(opts.bus_type, opts.config.as_deref()) {
            Ok(p) => p,
            Err(e) => {
                crate::_print(core::format_args!(
                    "DBUSD-CONFIG-FAIL type={} error={}\n",
                    opts.bus_type.name(),
                    e
                ));
                return Err(-1);
            }
        };
        let listener = os::bind_listen(&opts.address, ACCEPT_BACKLOG)?;
        // The config limit caps connection slots; the CLI `--max-clients`
        // cannot raise it above the configured/derived bound.
        let configured = policy
            .limit("max_completed_connections")
            .or_else(|| policy.limit("max_connections_per_user"))
            .map(|v| v.clamp(1, 256) as usize);
        let slots = match configured {
            Some(limit) => opts.max_clients.max(1).min(limit),
            None => opts.max_clients.max(1),
        };
        let mut clients = Vec::new();
        for _ in 0..slots {
            clients.push(None);
        }
        let service_dirs = if opts.service_dirs.is_empty() {
            let dirs: &[&[u8]] = match opts.bus_type {
                BusType::System => &SYSTEM_SERVICE_DIRS,
                BusType::Session => &SESSION_SERVICE_DIRS,
            };
            dirs.iter().map(|d| d.to_vec()).collect()
        } else {
            opts.service_dirs.clone()
        };
        // `max_message_size` is a per-message bound; the wire layer has its
        // own hard ceiling so a malicious peer can never ask for a larger
        // allocation than MAX_MESSAGE.
        let max_message = policy
            .bounded_limit("max_message_size", MAX_MESSAGE as u64, 4096, MAX_MESSAGE as u64)
            as usize;
        let max_pending = policy.bounded_limit(
            "max_pending_call_replies",
            MAX_PENDING as u64,
            1,
            1024,
        ) as usize;
        // Default 256 KiB of queued bytes per connection, clamped into
        // [4 KiB, 4 MiB]; real services flush quickly and a stalled peer is
        // disconnected by the output timeout.
        let max_out_queue = policy.bounded_limit(
            "max_outgoing_bytes",
            (MAX_MESSAGE * 2) as u64,
            4096,
            4 * 1024 * 1024,
        ) as usize;
        let mut server = Server {
            listener,
            address: opts.address.clone(),
            clients,
            names: Vec::new(),
            services: Vec::new(),
            bus_type: opts.bus_type,
            policy,
            service_dirs,
            pending: Vec::new(),
            activating: Vec::new(),
            activation_env: Vec::new(),
            next_unique: 0,
            bus_serial: 1,
            machine_id: opts.machine_id.clone(),
            verbose: opts.verbose,
            shutting_down: false,
            shutdown_deadline: 0,
            accepted_total: 0,
            rejected_total: 0,
            activated_total: 0,
            activation_failed_total: 0,
            max_matches: MAX_MATCHES,
            max_out_queue,
            max_pending,
            max_message,
        };
        let rules = server.policy.rules.len();
        let default_allow = server.policy.default_allow;
        server.log(core::format_args!(
            "DBUSD-POLICY type={} rules={} default_allow={} service_dirs={} limits={} max_message={} max_out_bytes={} max_clients={}",
            opts.bus_type.name(),
            rules,
            if default_allow { 1 } else { 0 },
            server.service_dirs.len(),
            server.policy.limits.len(),
            server.max_message,
            server.max_out_queue,
            server.clients.len()
        ));
        server.load_services();
        Ok(server)
    }

    pub fn address_len(&self) -> usize {
        0
    }

    fn serial(&mut self) -> u32 {
        let s = self.bus_serial;
        self.bus_serial = self.bus_serial.wrapping_add(1);
        if self.bus_serial == 0 {
            self.bus_serial = 1;
        }
        s
    }

    fn log(&self, args: core::fmt::Arguments<'_>) {
        crate::_print(core::format_args!("{}\n", args));
    }

    fn unique_of(&self, id: usize) -> Option<&str> {
        self.clients
            .get(id)
            .and_then(|c| c.as_ref())
            .and_then(|c| c.unique.as_deref())
    }

    fn find_unique(&self, name: &str) -> Option<usize> {
        for (i, c) in self.clients.iter().enumerate() {
            if let Some(c) = c {
                if c.helloed && c.unique.as_deref() == Some(name) {
                    return Some(i);
                }
            }
        }
        None
    }

    fn find_name(&self, name: &str) -> Option<usize> {
        self.names.iter().position(|n| n.name == name)
    }

    fn lookup(&self, name: &str) -> Option<usize> {
        if is_unique_name(name) {
            self.find_unique(name)
        } else if name == BUS_NAME {
            None
        } else {
            self.find_name(name)
                .and_then(|i| self.names.get(i))
                .map(|n| n.owner)
        }
    }

    fn owns_name(&self, id: usize, name: &str) -> bool {
        self.names
            .iter()
            .any(|n| n.name == name && n.owner == id)
    }

    fn client_ident(&self, id: usize) -> Option<(u32, u32, Vec<u32>)> {
        self.clients
            .get(id)
            .and_then(|c| c.as_ref())
            .map(|c| (c.uid, c.gid, c.groups.clone()))
    }

    fn owned_names_of(&self, id: usize) -> Vec<String> {
        let mut out = Vec::new();
        for n in &self.names {
            if n.owner == id {
                out.push(n.name.clone());
            }
        }
        out
    }

    fn policy_log_deny(&self, action: &str, id: usize, text: core::fmt::Arguments<'_>) {
        let (uid, gid) = self
            .clients
            .get(id)
            .and_then(|c| c.as_ref())
            .map(|c| (c.uid, c.gid))
            .unwrap_or((0, 0));
        self.log(core::format_args!(
            "DBUSD-POLICY-DENY action={} client={} uid={} gid={} {}",
            action, id, uid, gid, text
        ));
    }

    fn policy_allow_own(&self, id: usize, name: &str) -> bool {
        let Some((uid, _gid, groups)) = self.client_ident(id) else {
            return false;
        };
        if self.policy.allow_own(uid, &groups, name) {
            return true;
        }
        self.policy_log_deny(
            "own",
            id,
            core::format_args!("name={}", name),
        );
        false
    }

    /// `target` is the resolved recipient, if one exists, so rules written
    /// against a well-known name also match calls addressed by unique name.
    fn policy_allow_send(&self, id: usize, msg: &Message, target: Option<usize>) -> bool {
        let Some((uid, _gid, groups)) = self.client_ident(id) else {
            return false;
        };
        let mut dest_names: Vec<String> = Vec::new();
        if let Some(t) = target {
            dest_names = self.owned_names_of(t);
        }
        if msg.destination.as_deref() == Some(BUS_NAME) && !dest_names.iter().any(|n| n == BUS_NAME) {
            dest_names.push(BUS_NAME.to_string());
        }
        let ok = self.policy.allow_send(
            uid,
            &groups,
            msg.destination.as_deref(),
            &dest_names,
            msg.interface.as_deref().unwrap_or(""),
            msg.member.as_deref().unwrap_or(""),
            msg.path.as_deref().unwrap_or(""),
            msg.kind,
        );
        if !ok {
            self.policy_log_deny(
                "send",
                id,
                core::format_args!(
                    "dest={} interface={} member={}",
                    msg.destination.as_deref().unwrap_or("-"),
                    msg.interface.as_deref().unwrap_or("-"),
                    msg.member.as_deref().unwrap_or("-")
                ),
            );
        }
        ok
    }

    fn policy_allow_receive(&self, id: usize, src: usize, msg: &Message) -> bool {
        let Some((uid, _gid, groups)) = self.client_ident(id) else {
            return false;
        };
        let sender = self.unique_of(src).unwrap_or("").to_string();
        let sender_names = self.owned_names_of(src);
        let ok = self.policy.allow_receive(
            uid,
            &groups,
            &sender,
            &sender_names,
            msg.interface.as_deref().unwrap_or(""),
            msg.member.as_deref().unwrap_or(""),
            msg.path.as_deref().unwrap_or(""),
            msg.kind,
        );
        if !ok {
            self.policy_log_deny(
                "receive",
                id,
                core::format_args!(
                    "sender={} interface={} member={}",
                    sender,
                    msg.interface.as_deref().unwrap_or("-"),
                    msg.member.as_deref().unwrap_or("-")
                ),
            );
        }
        ok
    }

    fn enqueue(&mut self, id: usize, data: Vec<u8>, fds: Option<Rc<FdSet>>) -> bool {
        let Some(slot) = self.clients.get_mut(id) else {
            return false;
        };
        let Some(c) = slot.as_mut() else { return false };
        // Bound both the queue depth and the total queued bytes: a single
        // 256 KiB message plus many small ones must not grow this connection's
        // memory without limit.  `max_out_queue` is the config's
        // `max_outgoing_bytes` clamped into a workable range; the depth cap
        // is a conservative messages-per-connection bound.
        let queued_bytes: usize = c.out.iter().map(|o| o.data.len()).sum();
        if c.out.len() >= MAX_OUT_QUEUE || queued_bytes + data.len() > self.max_out_queue {
            c.close_after_out = true;
            c.close_reason = "output queue full";
            return false;
        }
        let now = os::now_ms();
        if c.out.is_empty() {
            c.out_since = now;
        }
        c.out.push_back(Out {
            data,
            fds,
            fds_sent: false,
            since: now,
        });
        true
    }

    fn bus_return(
        &mut self,
        id: usize,
        reply_serial: u32,
        sig: &str,
        values: &[Value],
    ) -> bool {
        let dest = match self.unique_of(id) {
            Some(s) => s.to_string(),
            None => return false,
        };
        let (body, fds) = match wire::marshal(sig, values) {
            Ok(v) => v,
            Err(_) => return false,
        };
        let serial = self.serial();
        let data = match wire::build(&Build {
            kind: wire::TYPE_RETURN,
            flags: 0,
            serial,
            path: None,
            interface: None,
            member: None,
            error_name: None,
            reply_serial: Some(reply_serial),
            destination: Some(&dest),
            sender: Some(BUS_NAME),
            signature: sig,
            body: &body,
            fd_count: fds.len(),
        }) {
            Ok(d) => d,
            Err(e) => {
                self.log(core::format_args!(
                    "DBUSD-BUILD-FAIL kind=return reply={} err={}",
                    reply_serial, e
                ));
                return false;
            }
        };
        if self.verbose {
            let mut hex = String::new();
            for b in data.iter().take(96) {
                hex.push_str(&format!("{:02x}", b));
            }
            self.log(core::format_args!(
                "DBUSD-SEND-RETURN serial={} reply={} dest={} len={} hex={}",
                serial,
                reply_serial,
                dest,
                data.len(),
                hex
            ));
        }
        let fds = if fds.is_empty() {
            None
        } else {
            Some(Rc::new(FdSet { fds }))
        };
        let ok = self.enqueue(id, data, fds);
        if !ok {
            self.log(core::format_args!(
                "DBUSD-ENQUEUE-FAIL kind=return reply={}",
                reply_serial
            ));
        }
        ok
    }

    fn bus_error(&mut self, id: usize, reply_serial: u32, name: &str, text: &str) -> bool {
        let dest = match self.unique_of(id) {
            Some(s) => s.to_string(),
            None => return false,
        };
        let (body, fds) = match wire::marshal(
            "s",
            &[Value::String(text.to_string())],
        ) {
            Ok(v) => v,
            Err(_) => return false,
        };
        let serial = self.serial();
        let data = match wire::build(&Build {
            kind: wire::TYPE_ERROR,
            flags: 0,
            serial,
            path: None,
            interface: None,
            member: None,
            error_name: Some(name),
            reply_serial: Some(reply_serial),
            destination: Some(&dest),
            sender: Some(BUS_NAME),
            signature: "s",
            body: &body,
            fd_count: fds.len(),
        }) {
            Ok(d) => d,
            Err(_) => return false,
        };
        let fds = if fds.is_empty() {
            None
        } else {
            Some(Rc::new(FdSet { fds }))
        };
        self.enqueue(id, data, fds)
    }

    fn error_for(&mut self, id: usize, msg: &Message, name: &str, text: &str) {
        if msg.wants_reply() {
            self.bus_error(id, msg.serial, name, text);
        }
    }

    fn signal_unicast(
        &mut self,
        to: usize,
        member: &str,
        sig: &str,
        values: &[Value],
    ) {
        let dest = match self.unique_of(to) {
            Some(s) => s.to_string(),
            None => return,
        };
        let (body, fds) = match wire::marshal(sig, values) {
            Ok(v) => v,
            Err(_) => return,
        };
        let serial = self.serial();
        let data = match wire::build(&Build {
            kind: wire::TYPE_SIGNAL,
            flags: 0,
            serial,
            path: Some(BUS_PATH),
            interface: Some(BUS_IFACE),
            member: Some(member),
            error_name: None,
            reply_serial: None,
            destination: Some(&dest),
            sender: Some(BUS_NAME),
            signature: sig,
            body: &body,
            fd_count: fds.len(),
        }) {
            Ok(d) => d,
            Err(_) => return,
        };
        let fds = if fds.is_empty() {
            None
        } else {
            Some(Rc::new(FdSet { fds }))
        };
        self.enqueue(to, data, fds);
    }

    fn signal_owner_changed(&mut self, name: &str, old: &str, new: &str) {
        let vals = [
            Value::String(name.to_string()),
            Value::String(old.to_string()),
            Value::String(new.to_string()),
        ];
        let (body, fds) = match wire::marshal("sss", &vals) {
            Ok(v) => v,
            Err(_) => return,
        };
        let fds = if fds.is_empty() {
            None
        } else {
            Some(Rc::new(FdSet { fds }))
        };
        let recipients: Vec<usize> = (0..self.clients.len())
            .filter(|i| {
                self.clients
                    .get(*i)
                    .and_then(|c| c.as_ref())
                    .map(|c| c.helloed)
                    .unwrap_or(false)
            })
            .collect();
        for id in recipients {
            if !self.rule_matches(
                id,
                BUS_NAME,
                None,
                BUS_PATH,
                BUS_IFACE,
                "NameOwnerChanged",
                "signal",
                &[Some(name.to_string())],
                None,
            ) {
                continue;
            }
            let serial = self.serial();
            let data = match wire::build(&Build {
                kind: wire::TYPE_SIGNAL,
                flags: 0,
                serial,
                path: Some(BUS_PATH),
                interface: Some(BUS_IFACE),
                member: Some("NameOwnerChanged"),
                error_name: None,
                reply_serial: None,
                destination: None,
                sender: Some(BUS_NAME),
                signature: "sss",
                body: &body,
                fd_count: 0,
            }) {
                Ok(d) => d,
                Err(_) => continue,
            };
            self.enqueue(id, data, fds.clone());
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn rule_matches(
        &self,
        id: usize,
        sender_unique: &str,
        sender_id: Option<usize>,
        path: &str,
        iface: &str,
        member: &str,
        kind: &str,
        args: &[Option<String>],
        destination: Option<&str>,
    ) -> bool {
        let Some(c) = self.clients.get(id).and_then(|c| c.as_ref()) else {
            return false;
        };
        for r in &c.matches {
            if let Some(k) = &r.kind {
                if k != kind {
                    continue;
                }
            }
            if let Some(v) = &r.interface {
                if v != iface {
                    continue;
                }
            }
            if let Some(v) = &r.member {
                if v != member {
                    continue;
                }
            }
            if let Some(v) = &r.path {
                if v != path {
                    continue;
                }
            }
            if let Some(ns) = &r.path_namespace {
                if !path_is_in_namespace(path, ns) {
                    continue;
                }
            }
            if !r.args.is_empty() {
                let mut ok = true;
                for (idx, want) in &r.args {
                    match args.get(*idx as usize) {
                        Some(Some(got)) if got == want => {}
                        _ => {
                            ok = false;
                            break;
                        }
                    }
                }
                if !ok {
                    continue;
                }
            }
            if let Some(ns) = &r.arg0namespace {
                // The first argument is a bus name; match the namespace or a
                // dotted member of it.  Unique names share the ":1" namespace
                // rules, so this covers both `arg0namespace='org.foo'` and a
                // rule written against a unique prefix.
                match args.first() {
                    Some(Some(a)) if name_in_namespace(a, ns) => {}
                    _ => continue,
                }
            }
            if let Some(v) = &r.sender {
                let mut m = v == sender_unique;
                if !m {
                    if let Some(sid) = sender_id {
                        m = self
                            .names
                            .iter()
                            .any(|n| n.owner == sid && n.name == *v);
                    }
                }
                if !m {
                    continue;
                }
            }
            // `eavesdrop='true'` rules only receive unicast traffic in
            // monitor mode; broadcast traffic matches on the normal keys.
            if r.eavesdrop && destination.is_some() && !self.is_monitor(id) {
                continue;
            }
            return true;
        }
        false
    }

    fn is_monitor(&self, id: usize) -> bool {
        self.clients
            .get(id)
            .and_then(|c| c.as_ref())
            .map(|c| c.monitor)
            .unwrap_or(false)
    }

    /// Deliver one already-routed message to every monitor connection whose
    /// match rules accept it.  Monitor mode replaces a connection's rules with
    /// `eavesdrop=true` when it has none, so a bare `BecomeMonitor([])` sees
    /// every message on the bus.
    fn deliver_to_monitors(
        &mut self,
        exclude: Option<usize>,
        msg: &Message,
        sender_unique: &str,
        sender_id: Option<usize>,
        fds: Option<Rc<FdSet>>,
    ) {
        let monitors: Vec<usize> = (0..self.clients.len())
            .filter(|i| {
                self.clients
                    .get(*i)
                    .and_then(|c| c.as_ref())
                    .map(|c| c.helloed && c.monitor)
                    .unwrap_or(false)
            })
            .collect();
        if monitors.is_empty() {
            return;
        }
        let path = msg.path.as_deref().unwrap_or("");
        let iface = msg.interface.as_deref().unwrap_or("");
        let member = msg.member.as_deref().unwrap_or("");
        let kind = kind_name(msg.kind);
        let args = signal_args(msg);
        for id in monitors {
            if exclude == Some(id) {
                continue;
            }
            if msg.fd_count > 0 {
                // A monitor that did not negotiate UNIX_FD cannot receive a
                // descriptor; skip it rather than forward a broken body.
                let negotiated = self
                    .clients
                    .get(id)
                    .and_then(|c| c.as_ref())
                    .map(|c| c.unix_fd)
                    .unwrap_or(false);
                if !negotiated {
                    continue;
                }
            }
            if !self.rule_matches(
                id,
                sender_unique,
                sender_id,
                path,
                iface,
                member,
                kind,
                &args,
                msg.destination.as_deref(),
            ) {
                continue;
            }
            let data = match wire::build(&Build {
                kind: msg.kind,
                flags: msg.flags & wire::FLAG_MASK,
                serial: msg.serial,
                path: msg.path.as_deref(),
                interface: msg.interface.as_deref(),
                member: msg.member.as_deref(),
                error_name: msg.error_name.as_deref(),
                reply_serial: msg.reply_serial,
                destination: msg.destination.as_deref(),
                sender: Some(sender_unique),
                signature: &msg.signature,
                body: &msg.body,
                fd_count: msg.fd_count,
            }) {
                Ok(d) => d,
                Err(_) => continue,
            };
            self.enqueue(id, data, fds.clone());
        }
    }

    fn become_monitor(&mut self, id: usize, rules: Vec<String>) -> Result<(), &'static str> {
        let (uid, _gid, groups) = match self.client_ident(id) {
            Some(v) => v,
            None => return Err("unknown connection"),
        };
        if !self.policy.allow_eavesdrop(uid, &groups) {
            self.policy_log_deny("eavesdrop", id, core::format_args!("monitor=1"));
            return Err("connection is not allowed to monitor the bus");
        }
        let Some(c) = self.clients.get_mut(id).and_then(|c| c.as_mut()) else {
            return Err("unknown connection");
        };
        c.matches.clear();
        for text in &rules {
            let mut r = parse_rule(text)?;
            // Monitor rules are inherently eavesdropping: the daemon forces
            // the flag so `BecomeMonitor([])` and filtered monitors use the
            // same delivery path.
            r.eavesdrop = true;
            if c.matches.len() >= MAX_MATCHES {
                return Err("too many match rules");
            }
            c.matches.push(r);
        }
        if c.matches.is_empty() {
            c.matches.push(Rule {
                raw: String::new(),
                kind: None,
                interface: None,
                member: None,
                path: None,
                path_namespace: None,
                sender: None,
                args: Vec::new(),
                arg0namespace: None,
                eavesdrop: true,
            });
        }
        c.monitor = true;
        // A monitor owns no names and only receives; any queued output stays
        // (the BecomeMonitor reply itself) and is flushed normally.
        Ok(())
    }

    /// Release every well-known name owned by `id` without promoting queued
    /// waiters?  `drop_client` already handles promotion; a monitor becomes
    /// read-only after `BecomeMonitor`, so names it held must be released and
    /// NameOwnerChanged emitted.
    fn release_all_names(&mut self, id: usize) {
        let owned: Vec<String> = self
            .names
            .iter()
            .filter(|n| n.owner == id)
            .map(|n| n.name.clone())
            .collect();
        for name in owned {
            self.release_name(id, &name);
        }
    }

    fn name_acquired(&mut self, id: usize, name: &str) {
        self.signal_unicast(
            id,
            "NameAcquired",
            "s",
            &[Value::String(name.to_string())],
        );
    }

    fn name_lost(&mut self, id: usize, name: &str) {
        self.signal_unicast(id, "NameLost", "s", &[Value::String(name.to_string())]);
    }

    fn request_name(&mut self, id: usize, name: &str, flags: u32) -> u32 {
        if let Some(pos) = self.find_name(name) {
            if self.names[pos].owner == id {
                if flags & NAME_FLAG_ALLOW_REPLACEMENT != 0 {
                    self.names[pos].allow_replacement = true;
                }
                return REQUEST_ALREADY_OWNER;
            }
            if flags & NAME_FLAG_REPLACE_EXISTING != 0 && self.names[pos].allow_replacement {
                let old = self.names[pos].owner;
                self.names[pos].queue.retain(|q| q.id != id);
                self.names[pos].owner = id;
                self.names[pos].allow_replacement = flags & NAME_FLAG_ALLOW_REPLACEMENT != 0;
                let old_unique = self.unique_of(old).unwrap_or("").to_string();
                let new_unique = self.unique_of(id).unwrap_or("").to_string();
                self.name_lost(old, name);
                self.name_acquired(id, name);
                self.signal_owner_changed(name, &old_unique, &new_unique);
                self.deliver_pending(name);
                return REQUEST_PRIMARY_OWNER;
            }
            if flags & NAME_FLAG_DO_NOT_QUEUE != 0 {
                return REQUEST_EXISTS;
            }
            let entry = QueueEntry {
                id,
                allow_replacement: flags & NAME_FLAG_ALLOW_REPLACEMENT != 0,
            };
            if let Some(q) = self.names[pos].queue.iter_mut().find(|q| q.id == id) {
                // A queued caller refreshes its own flags; the queue position
                // is unchanged.
                q.allow_replacement = entry.allow_replacement;
            } else {
                self.names[pos].queue.push(entry);
            }
            return REQUEST_IN_QUEUE;
        }
        let unique = self.unique_of(id).unwrap_or("").to_string();
        self.names.push(NameEntry {
            name: name.to_string(),
            owner: id,
            allow_replacement: flags & NAME_FLAG_ALLOW_REPLACEMENT != 0,
            queue: Vec::new(),
        });
        self.name_acquired(id, name);
        self.signal_owner_changed(name, "", &unique);
        self.deliver_pending(name);
        REQUEST_PRIMARY_OWNER
    }

    fn release_name(&mut self, id: usize, name: &str) -> u32 {
        let Some(pos) = self.find_name(name) else {
            return RELEASE_NON_EXISTENT;
        };
        if self.names[pos].owner == id {
            let old_unique = self.unique_of(id).unwrap_or("").to_string();
            self.name_lost(id, name);
            let mut promoted: Option<QueueEntry> = None;
            while let Some(next) = self.names[pos].queue.first().cloned() {
                self.names[pos].queue.remove(0);
                if self.unique_of(next.id).is_some() {
                    promoted = Some(next);
                    break;
                }
            }
            if let Some(next) = promoted {
                self.names[pos].owner = next.id;
                self.names[pos].allow_replacement = next.allow_replacement;
                let new_unique = self.unique_of(next.id).unwrap_or("").to_string();
                self.name_acquired(next.id, name);
                self.signal_owner_changed(name, &old_unique, &new_unique);
            } else {
                self.names.remove(pos);
                self.signal_owner_changed(name, &old_unique, "");
            }
            return RELEASE_RELEASED;
        }
        if let Some(pos) = self.find_name(name) {
            if let Some(q) = self.names[pos].queue.iter().position(|q| q.id == id) {
                self.names[pos].queue.remove(q);
                return RELEASE_RELEASED;
            }
        }
        RELEASE_NOT_OWNER
    }

    fn drop_client(&mut self, id: usize, reason: &'static str) {
        let Some(slot) = self.clients.get_mut(id) else { return };
        let Some(mut c) = slot.take() else { return };
        let unique = c.unique.clone().unwrap_or_default();
        let had_name = !unique.is_empty();
        c.close_reason = reason;
        // Explicitly release queued descriptors now; dropping `c` closes the
        // socket and its receive descriptors.
        while let Some(out) = c.out.pop_front() {
            drop(out);
        }
        drop(c);
        self.rejected_total += 1;
        if had_name {
            self.log(core::format_args!(
                "DBUSD-DISCONNECT unique={} reason={}",
                unique,
                reason
            ));
        }

        // Remove from queues and promote owners where needed.
        let mut events: Vec<(String, String, String)> = Vec::new();
        let mut i = 0usize;
        while i < self.names.len() {
            let owned = self.names[i].owner == id;
            self.names[i].queue.retain(|q| q.id != id);
            if owned {
                let old_unique = unique.clone();
                let mut promoted = None;
                while let Some(next) = self.names[i].queue.first().cloned() {
                    self.names[i].queue.remove(0);
                    if self.unique_of(next.id).is_some() {
                        promoted = Some(next);
                        break;
                    }
                }
                if let Some(next) = promoted {
                    self.names[i].owner = next.id;
                    self.names[i].allow_replacement = next.allow_replacement;
                    let new_unique = self.unique_of(next.id).unwrap_or("").to_string();
                    let nm = self.names[i].name.clone();
                    self.name_acquired(next.id, &nm);
                    events.push((nm, old_unique, new_unique));
                } else {
                    let name = self.names[i].name.clone();
                    self.names.remove(i);
                    events.push((name, old_unique, String::new()));
                    continue;
                }
            }
            i += 1;
        }
        if had_name {
            events.push((unique.clone(), unique.clone(), String::new()));
        }
        for (name, old, new) in events {
            self.signal_owner_changed(&name, &old, &new);
        }
    }

    fn handle_auth(&mut self, id: usize, line: &[u8]) -> bool {
        if line.is_empty() {
            return true;
        }
        let machine = self.machine_id.clone();
        let Some(c) = self.clients.get_mut(id).and_then(|c| c.as_mut()) else {
            return false;
        };
        if line == b"BEGIN" {
            if !c.authed {
                let _ = os::send_once(c.fd, b"ERROR not authenticated\r\n", &[]);
                return true;
            }
            c.begun = true;
            let left = core::mem::take(&mut c.auth_buf);
            if !left.is_empty() {
                c.rx.push(&left, Vec::new());
            }
            let uid = c.uid;
            let ufd = c.unix_fd;
            self.log(core::format_args!(
                "DBUSD-AUTH client={} uid={} unix_fd={}",
                id,
                uid,
                if ufd { 1 } else { 0 }
            ));
            return true;
        }
        if line == b"CANCEL" {
            c.authed = false;
            c.unix_fd = false;
            c.auth_waiting_uid = false;
            let _ = os::send_once(c.fd, b"REJECTED EXTERNAL\r\n", &[]);
            return true;
        }
        if c.auth_waiting_uid {
            c.auth_waiting_uid = false;
            // RFC 4422 appendix A.1: an empty authorization identity means
            // "whatever identity the out-of-band credentials say".  GDBus on
            // Linux sends exactly this (cross-namespace EXTERNAL): it asks
            // with a bare AUTH EXTERNAL, then answers the empty DATA challenge
            // with a bare DATA instead of a hex decimal uid.  The identity is
            // only trusted when the kernel gave us SO_PEERCRED-equivalent
            // credentials for this connection.
            let data = if line == b"DATA" {
                Some(c.uid)
            } else {
                line.strip_prefix(b"DATA ")
                    .and_then(|rest| os::decode_external_uid(os::trim_ascii(rest)))
            };
            match data {
                Some(uid) if c.peercred && c.uid == uid => {
                    c.uid = uid;
                    c.authed = true;
                    let ok = format!("OK {}\r\n", machine);
                    let _ = os::send_once(c.fd, ok.as_bytes(), &[]);
                }
                _ => {
                    let _ = os::send_once(c.fd, b"REJECTED EXTERNAL\r\n", &[]);
                }
            }
            return true;
        }
        if line == b"AUTH" {
            let _ = os::send_once(c.fd, b"REJECTED EXTERNAL\r\n", &[]);
            return true;
        }
        if line == b"AUTH EXTERNAL" {
            // The initial response may be omitted; ask for it with DATA.
            c.auth_waiting_uid = true;
            let _ = os::send_once(c.fd, b"DATA\r\n", &[]);
            return true;
        }
        if let Some(rest) = line.strip_prefix(b"AUTH EXTERNAL ") {
            let hex = os::trim_ascii(rest);
            match os::decode_external_uid(hex) {
                Some(uid) if c.peercred && c.uid == uid => {
                    c.uid = uid;
                    c.authed = true;
                    let ok = format!("OK {}\r\n", machine);
                    let _ = os::send_once(c.fd, ok.as_bytes(), &[]);
                }
                _ => {
                    let _ = os::send_once(c.fd, b"REJECTED EXTERNAL\r\n", &[]);
                }
            }
            return true;
        }
        if line.starts_with(b"AUTH ") {
            let _ = os::send_once(c.fd, b"REJECTED EXTERNAL\r\n", &[]);
            return true;
        }
        if line == b"NEGOTIATE_UNIX_FD" {
            if c.authed {
                c.unix_fd = true;
                let _ = os::send_once(c.fd, b"AGREE_UNIX_FD\r\n", &[]);
            } else {
                let _ = os::send_once(c.fd, b"ERROR not authenticated\r\n", &[]);
            }
            return true;
        }
        if line.starts_with(b"ERROR") {
            return true;
        }
        let _ = os::send_once(c.fd, b"ERROR unknown auth command\r\n", &[]);
        true
    }

    fn read_client(&mut self, id: usize, now: u64) -> bool {
        loop {
            let Some(slot) = self.clients.get(id) else { return false };
            let Some(c) = slot.as_ref() else { return false };
            if c.close_after_out {
                return true;
            }
            let fd = c.fd;
            let begun = c.begun;
            let mut buf = [0u8; 16 * 1024];
            match os::recv_segment(fd, &mut buf) {
                Ok((0, fds, _)) => {
                    for f in fds {
                        os::close(f);
                    }
                    self.drop_client(id, "peer closed");
                    return false;
                }
                Ok((n, fds, _flags)) => {
                    if !begun {
                        for f in fds {
                            os::close(f);
                        }
                        let Some(c) = self.clients.get_mut(id).and_then(|c| c.as_mut())
                        else {
                            return false;
                        };
                        let mut data = &buf[..n];
                        if c.auth_buf.is_empty() && !data.is_empty() && data[0] == 0 {
                            data = &data[1..];
                        }
                        c.auth_buf.extend_from_slice(data);
                        if c.auth_buf.len() > 4096 {
                            self.drop_client(id, "auth line too long");
                            return false;
                        }
                        loop {
                            let line = {
                                let Some(c) =
                                    self.clients.get_mut(id).and_then(|c| c.as_mut())
                                else {
                                    return false;
                                };
                                os::take_line(&mut c.auth_buf)
                            };
                            let Some(line) = line else { break };
                            if !self.handle_auth(id, &line) {
                                return false;
                            }
                            let begun_now = self
                                .clients
                                .get(id)
                                .and_then(|c| c.as_ref())
                                .map(|c| c.begun)
                                .unwrap_or(false);
                            if begun_now {
                                break;
                            }
                        }
                        // After BEGIN, any remainder was moved into rx by
                        // handle_auth; fall through to frame processing.
                        let begun_now = self
                            .clients
                            .get(id)
                            .and_then(|c| c.as_ref())
                            .map(|c| c.begun)
                            .unwrap_or(false);
                        if !begun_now {
                            continue;
                        }
                    } else {
                        let Some(c) = self.clients.get_mut(id).and_then(|c| c.as_mut())
                        else {
                            return false;
                        };
                        c.rx.push(&buf[..n], fds);
                    }
                    self.drain_frames(id, now);
                    let still = self
                        .clients
                        .get(id)
                        .and_then(|c| c.as_ref())
                        .map(|c| !c.close_after_out)
                        .unwrap_or(false);
                    if !still {
                        return true;
                    }
                }
                Err(e) if e == os::EAGAIN || e == os::EINTR => {
                    // No more input right now.
                    let Some(c) = self.clients.get_mut(id).and_then(|c| c.as_mut())
                    else {
                        return false;
                    };
                    if c.rx.buffered_len() > 0 {
                        if c.partial_since == 0 {
                            c.partial_since = now;
                        }
                    } else {
                        c.partial_since = 0;
                    }
                    return true;
                }
                Err(_) => {
                    self.drop_client(id, "receive error");
                    return false;
                }
            }
        }
    }

    fn drain_frames(&mut self, id: usize, now: u64) {
        loop {
            let outcome = {
                let Some(c) = self.clients.get_mut(id).and_then(|c| c.as_mut()) else {
                    return;
                };
                c.rx.next()
            };
            match outcome {
                Err(e) => {
                    self.rejected_total += 1;
                    self.log(core::format_args!(
                        "DBUSD-REJECT client={} reason={}",
                        id, e
                    ));
                    self.drop_client(id, "wire protocol error");
                    return;
                }
                Ok(None) => {
                    let Some(c) = self.clients.get_mut(id).and_then(|c| c.as_mut()) else {
                        return;
                    };
                    if c.rx.buffered_len() == 0 {
                        c.partial_since = 0;
                    } else if c.partial_since == 0 {
                        c.partial_since = now;
                    }
                    return;
                }
                Ok(Some(msg)) => {
                    self.handle_message(id, msg);
                    let close = self
                        .clients
                        .get(id)
                        .and_then(|c| c.as_ref())
                        .map(|c| c.close_after_out)
                        .unwrap_or(true);
                    if close {
                        return;
                    }
                }
            }
        }
    }

    fn handle_message(&mut self, id: usize, msg: Message) {
        if msg.sender.is_some() {
            self.log(core::format_args!(
                "DBUSD-REJECT client={} reason=sender field set by client",
                id
            ));
            self.drop_client(id, "sender field set by client");
            return;
        }
        let helloed = self
            .clients
            .get(id)
            .and_then(|c| c.as_ref())
            .map(|c| c.helloed)
            .unwrap_or(false);
        if !helloed {
            let is_hello = msg.kind == wire::TYPE_CALL
                && msg.destination.as_deref() == Some(BUS_NAME)
                && msg.interface.as_deref() == Some(BUS_IFACE)
                && msg.member.as_deref() == Some("Hello");
            if !is_hello {
                self.log(core::format_args!(
                    "DBUSD-REJECT client={} reason=message before Hello",
                    id
                ));
                self.drop_client(id, "message before Hello");
                return;
            }
        }
        if msg.fd_count > MAX_FDS {
            self.error_for(id, &msg, ERR_LIMITS, "too many file descriptors");
            return;
        }
        if msg.body.len() + 256 > self.max_message {
            // Per-bus `max_message_size` (wire.rs still caps the hard
            // ceiling so a peer can never force a larger buffer).
            self.error_for(id, &msg, ERR_LIMITS, "message exceeds max_message_size");
            return;
        }
        // A monitor is read-only: it may still be allowed to call
        // RemoveMatch/AddMatch?  The daemon forbids all further calls.  The
        // BecomeMonitor reply is already queued when this check sees a later
        // message.
        if self.is_monitor(id) {
            self.log(core::format_args!(
                "DBUSD-REJECT client={} reason=monitor tried to send",
                id
            ));
            self.drop_client(id, "monitor attempted to send");
            return;
        }
        if msg.fd_count > 0 {
            let negotiated = self
                .clients
                .get(id)
                .and_then(|c| c.as_ref())
                .map(|c| c.unix_fd)
                .unwrap_or(false);
            if !negotiated {
                self.error_for(
                    id,
                    &msg,
                    ERR_INVALID_ARGS,
                    "UNIX_FD was not negotiated on this connection",
                );
                self.rejected_total += 1;
                self.log(core::format_args!(
                    "DBUSD-REJECT client={} reason=UNIX_FD without negotiation",
                    id
                ));
                return;
            }
        }
        match msg.kind {
            wire::TYPE_CALL => {
                if msg.destination.as_deref() == Some(BUS_NAME) {
                    // Calls handled by the bus itself never reach
                    // `forward_call`, so monitors see them here.
                    let sender = self.unique_of(id).unwrap_or("").to_string();
                    self.deliver_to_monitors(Some(id), &msg, &sender, Some(id), None);
                }
                self.route_call(id, msg)
            }
            wire::TYPE_RETURN | wire::TYPE_ERROR => self.route_reply(id, msg),
            wire::TYPE_SIGNAL => self.route_signal(id, msg),
            _ => {}
        }
    }

    fn handle_bus_call(&mut self, id: usize, msg: Message) {
        let iface = msg.interface.as_deref().unwrap_or("");
        let member = msg.member.as_deref().unwrap_or("");
        let path = msg.path.as_deref().unwrap_or("");
        // Introspection is defined for the bus object and for the object-path
        // ancestors that contain it.  A real client (`gdbus introspect`)
        // walks from `/` downwards, so answering only the exact bus path
        // breaks tooling.
        if iface == "org.freedesktop.DBus.Introspectable" && member == "Introspect" {
            if let Some(xml) = bus_node_xml(path) {
                self.bus_return(id, msg.serial, "s", &[Value::String(xml)]);
            } else {
                self.error_for(id, &msg, ERR_UNKNOWN_OBJECT, "unknown bus object path");
            }
            return;
        }
        if path != BUS_PATH {
            self.error_for(id, &msg, ERR_UNKNOWN_OBJECT, "unknown bus object path");
            return;
        }
        if msg.fd_count > 0 {
            self.error_for(id, &msg, ERR_INVALID_ARGS, "bus methods take no fds");
            return;
        }
        let vals = match msg.values() {
            Ok(v) => v,
            Err(e) => {
                self.error_for(id, &msg, ERR_INVALID_ARGS, e.text);
                return;
            }
        };
        match (iface, member) {
            (BUS_IFACE, "Hello") => {
                if !vals.is_empty() {
                    self.error_for(id, &msg, ERR_INVALID_ARGS, "Hello takes no arguments");
                    return;
                }
                let already = self
                    .clients
                    .get(id)
                    .and_then(|c| c.as_ref())
                    .map(|c| c.helloed)
                    .unwrap_or(false);
                if already {
                    self.error_for(id, &msg, ERR_FAILED, "Hello already handled");
                    return;
                }
                let name = format!(":1.{}", self.next_unique);
                self.next_unique = self.next_unique.wrapping_add(1);
                if let Some(c) = self.clients.get_mut(id).and_then(|c| c.as_mut()) {
                    c.unique = Some(name.clone());
                    c.helloed = true;
                }
                self.log(core::format_args!("DBUSD-HELLO unique={}", name));
                self.bus_return(
                    id,
                    msg.serial,
                    "s",
                    &[Value::String(name.clone())],
                );
                self.name_acquired(id, &name);
                self.signal_owner_changed(&name, "", &name);
            }
            (BUS_IFACE, "RequestName") => {
                if vals.len() != 2 {
                    self.error_for(id, &msg, ERR_INVALID_ARGS, "RequestName(su)");
                    return;
                }
                let Some(name) = vals[0].as_str() else {
                    self.error_for(id, &msg, ERR_INVALID_ARGS, "name must be a string");
                    return;
                };
                let Some(flags) = vals[1].as_u32() else {
                    self.error_for(id, &msg, ERR_INVALID_ARGS, "flags must be u32");
                    return;
                };
                if !valid_well_known(name) {
                    self.error_for(id, &msg, ERR_ACCESS_DENIED, "invalid or reserved bus name");
                    return;
                }
                if flags & !7 != 0 {
                    self.error_for(id, &msg, ERR_INVALID_ARGS, "unknown RequestName flags");
                    return;
                }
                let name = name.to_string();
                if !self.policy_allow_own(id, &name) {
                    self.error_for(
                        id,
                        &msg,
                        ERR_ACCESS_DENIED,
                        "connection is not allowed to own this name",
                    );
                    return;
                }
                let reply = self.request_name(id, &name, flags);
                self.log(core::format_args!(
                    "DBUSD-NAME request={} owner={} reply={}",
                    name,
                    self.unique_of(id).unwrap_or("-"),
                    reply
                ));
                self.bus_return(id, msg.serial, "u", &[Value::U32(reply)]);
            }
            (BUS_IFACE, "ReleaseName") => {
                if vals.len() != 1 {
                    self.error_for(id, &msg, ERR_INVALID_ARGS, "ReleaseName(s)");
                    return;
                }
                let Some(name) = vals[0].as_str() else {
                    self.error_for(id, &msg, ERR_INVALID_ARGS, "name must be a string");
                    return;
                };
                let name = name.to_string();
                let reply = self.release_name(id, &name);
                self.log(core::format_args!(
                    "DBUSD-NAME release={} reply={}",
                    name,
                    reply
                ));
                self.bus_return(id, msg.serial, "u", &[Value::U32(reply)]);
            }
            (BUS_IFACE, "ListNames") => {
                if !vals.is_empty() {
                    self.error_for(id, &msg, ERR_INVALID_ARGS, "ListNames takes no arguments");
                    return;
                }
                let mut names: Vec<String> = Vec::new();
                names.push(BUS_NAME.to_string());
                for c in self.clients.iter().flatten() {
                    if c.helloed {
                        if let Some(u) = &c.unique {
                            names.push(u.clone());
                        }
                    }
                }
                for n in &self.names {
                    names.push(n.name.clone());
                }
                names.sort();
                names.dedup();
                let arr: Vec<Value> = names.into_iter().map(Value::String).collect();
                self.bus_return(id, msg.serial, "as", &[Value::Array(arr)]);
            }
            (BUS_IFACE, "ListActivatableNames") => {
                let mut names: Vec<String> =
                    self.services.iter().map(|s| s.name.clone()).collect();
                names.sort();
                names.dedup();
                let arr: Vec<Value> = names.into_iter().map(Value::String).collect();
                self.bus_return(id, msg.serial, "as", &[Value::Array(arr)]);
            }
            (BUS_IFACE, "GetNameOwner") => {
                if vals.len() != 1 {
                    self.error_for(id, &msg, ERR_INVALID_ARGS, "GetNameOwner(s)");
                    return;
                }
                let Some(name) = vals[0].as_str() else {
                    self.error_for(id, &msg, ERR_INVALID_ARGS, "name must be a string");
                    return;
                };
                let owner = if name == BUS_NAME {
                    Some(BUS_NAME.to_string())
                } else {
                    self.lookup(name)
                        .and_then(|i| self.unique_of(i))
                        .map(|s| s.to_string())
                };
                match owner {
                    Some(o) => {
                        self.bus_return(id, msg.serial, "s", &[Value::String(o)]);
                    }
                    None => {
                        self.error_for(
                            id,
                            &msg,
                            ERR_NAME_HAS_NO_OWNER,
                            "name has no owner",
                        );
                    }
                }
            }
            (BUS_IFACE, "NameHasOwner") => {
                if vals.len() != 1 {
                    self.error_for(id, &msg, ERR_INVALID_ARGS, "NameHasOwner(s)");
                    return;
                }
                let Some(name) = vals[0].as_str() else {
                    self.error_for(id, &msg, ERR_INVALID_ARGS, "name must be a string");
                    return;
                };
                let has = name == BUS_NAME || self.lookup(name).is_some();
                self.bus_return(id, msg.serial, "b", &[Value::Bool(has)]);
            }
            (BUS_IFACE, "ListQueuedOwners") => {
                let Some(name) = vals.first().and_then(Value::as_str) else {
                    self.error_for(id, &msg, ERR_INVALID_ARGS, "ListQueuedOwners(s)");
                    return;
                };
                let Some(pos) = self.find_name(name) else {
                    self.error_for(id, &msg, ERR_NAME_HAS_NO_OWNER, "name has no owner");
                    return;
                };
                let mut out = Vec::new();
                if let Some(u) = self.unique_of(self.names[pos].owner) {
                    out.push(Value::String(u.to_string()));
                }
                for q in self.names[pos].queue.clone() {
                    if let Some(u) = self.unique_of(q.id) {
                        out.push(Value::String(u.to_string()));
                    }
                }
                self.bus_return(id, msg.serial, "as", &[Value::Array(out)]);
            }
            (BUS_IFACE, "AddMatch") => {
                let Some(rule_text) = vals.first().and_then(Value::as_str) else {
                    self.error_for(id, &msg, ERR_INVALID_ARGS, "AddMatch(s)");
                    return;
                };
                let rule = match parse_rule(rule_text) {
                    Ok(r) => r,
                    Err(e) => {
                        self.error_for(id, &msg, ERR_INVALID_ARGS, e);
                        return;
                    }
                };
                if rule.eavesdrop {
                    // Post-D-Bus-1.5 behaviour: eavesdropping match rules are
                    // only accepted when bus policy allows eavesdropping.
                    // Monitor mode is the supported alternative and applies
                    // the same policy check in BecomeMonitor.
                    let (uid, _gid, groups) = match self.client_ident(id) {
                        Some(v) => v,
                        None => return,
                    };
                    if !self.policy.allow_eavesdrop(uid, &groups) {
                        self.policy_log_deny(
                            "eavesdrop",
                            id,
                            core::format_args!("rule={}", rule_text),
                        );
                        self.error_for(
                            id,
                            &msg,
                            ERR_ACCESS_DENIED,
                            "connection is not allowed to eavesdrop",
                        );
                        return;
                    }
                }
                let count = self
                    .clients
                    .get(id)
                    .and_then(|c| c.as_ref())
                    .map(|c| c.matches.len())
                    .unwrap_or(0);
                if count >= self.max_matches {
                    self.error_for(id, &msg, ERR_LIMITS, "too many match rules");
                    return;
                }
                let raw = rule.raw.clone();
                if let Some(c) = self.clients.get_mut(id).and_then(|c| c.as_mut()) {
                    c.matches.push(rule);
                } else {
                    return;
                }
                self.bus_return(id, msg.serial, "", &[]);
                self.log(core::format_args!(
                    "DBUSD-MATCH add client={} rule={}",
                    id, raw
                ));
            }
            (BUS_IFACE, "RemoveMatch") => {
                let Some(rule_text) = vals.first().and_then(Value::as_str) else {
                    self.error_for(id, &msg, ERR_INVALID_ARGS, "RemoveMatch(s)");
                    return;
                };
                let removed = {
                    let Some(c) = self.clients.get_mut(id).and_then(|c| c.as_mut()) else {
                        return;
                    };
                    if let Some(pos) = c.matches.iter().position(|r| r.raw == rule_text) {
                        c.matches.remove(pos);
                        true
                    } else {
                        false
                    }
                };
                if removed {
                    self.bus_return(id, msg.serial, "", &[]);
                } else {
                    self.error_for(id, &msg, ERR_MATCH_NOT_FOUND, "match rule not found");
                }
            }
            (BUS_IFACE, "GetId") => {
                let idv = self.machine_id.clone();
                self.bus_return(id, msg.serial, "s", &[Value::String(idv)]);
            }
            ("org.freedesktop.DBus.Monitoring", "BecomeMonitor") => {
                if vals.len() != 2 {
                    self.error_for(id, &msg, ERR_INVALID_ARGS, "BecomeMonitor(asu)");
                    return;
                }
                let Value::Array(items) = &vals[0] else {
                    self.error_for(id, &msg, ERR_INVALID_ARGS, "rules must be an array of strings");
                    return;
                };
                if vals[1].as_u32() != Some(0) {
                    self.error_for(id, &msg, ERR_INVALID_ARGS, "BecomeMonitor flags must be 0");
                    return;
                }
                let mut rules: Vec<String> = Vec::new();
                for item in items {
                    let Some(text) = item.as_str() else {
                        self.error_for(id, &msg, ERR_INVALID_ARGS, "rule must be a string");
                        return;
                    };
                    rules.push(text.to_string());
                }
                match self.become_monitor(id, rules) {
                    Ok(()) => {
                        self.bus_return(id, msg.serial, "", &[]);
                        // Well-known names are released so other services can
                        // take over; the monitor keeps its unique connection.
                        self.release_all_names(id);
                        self.log(core::format_args!(
                            "DBUSD-MONITOR client={} unique={}",
                            id,
                            self.unique_of(id).unwrap_or("-")
                        ));
                    }
                    Err(text) => {
                        self.error_for(id, &msg, ERR_ACCESS_DENIED, text);
                    }
                }
            }
            (BUS_IFACE, "GetConnectionUnixUser") => {
                // Standard form takes a bus name; the zero-argument form is
                // kept for older clients and returns the caller's own uid.
                let target = if vals.is_empty() {
                    Some(id)
                } else if vals.len() == 1 {
                    let Some(name) = vals[0].as_str() else {
                        self.error_for(id, &msg, ERR_INVALID_ARGS, "name must be a string");
                        return;
                    };
                    if name == BUS_NAME {
                        None
                    } else {
                        match self.lookup(name) {
                            Some(target) => Some(target),
                            None => {
                                self.error_for(
                                    id,
                                    &msg,
                                    ERR_NAME_HAS_NO_OWNER,
                                    "name has no owner",
                                );
                                return;
                            }
                        }
                    }
                } else {
                    self.error_for(id, &msg, ERR_INVALID_ARGS, "GetConnectionUnixUser([s])");
                    return;
                };
                let uid = match target {
                    Some(target) => self
                        .clients
                        .get(target)
                        .and_then(|c| c.as_ref())
                        .map(|c| c.uid)
                        .unwrap_or(0),
                    // The bus itself is not a client; its uid is 0 in this
                    // single-user native broker.
                    None => 0,
                };
                self.bus_return(id, msg.serial, "u", &[Value::U32(uid)]);
            }
            (BUS_IFACE, "GetConnectionUnixProcessID") => {
                let Some(name) = vals.first().and_then(Value::as_str) else {
                    self.error_for(id, &msg, ERR_INVALID_ARGS, "GetConnectionUnixProcessID(s)");
                    return;
                };
                let pid = if name == BUS_NAME {
                    crate::getpid() as u32
                } else {
                    match self.lookup(name) {
                        Some(t) => self
                            .clients
                            .get(t)
                            .and_then(|c| c.as_ref())
                            .map(|c| c.pid)
                            .unwrap_or(0),
                        None => {
                            self.error_for(id, &msg, ERR_NAME_HAS_NO_OWNER, "name has no owner");
                            return;
                        }
                    }
                };
                self.bus_return(id, msg.serial, "u", &[Value::U32(pid)]);
            }
            (BUS_IFACE, "GetConnectionCredentials") => {
                let Some(name) = vals.first().and_then(Value::as_str) else {
                    self.error_for(id, &msg, ERR_INVALID_ARGS, "GetConnectionCredentials(s)");
                    return;
                };
                let target = if name == BUS_NAME {
                    None
                } else {
                    match self.lookup(name) {
                        Some(t) => Some(t),
                        None => {
                            self.error_for(id, &msg, ERR_NAME_HAS_NO_OWNER, "name has no owner");
                            return;
                        }
                    }
                };
                let (uid, pid, gid) = match target {
                    Some(t) => self
                        .clients
                        .get(t)
                        .and_then(|c| c.as_ref())
                        .map(|c| (c.uid, c.pid, c.gid))
                        .unwrap_or((0, 0, 0)),
                    None => (0, crate::getpid() as u32, 0),
                };
                let entries = vec![
                    Value::Struct(vec![
                        Value::String("UnixUserID".to_string()),
                        Value::Variant("u".to_string(), Box::new(Value::U32(uid))),
                    ]),
                    Value::Struct(vec![
                        Value::String("UnixGroupIDs".to_string()),
                        Value::Variant(
                            "au".to_string(),
                            Box::new(Value::Array(vec![Value::U32(gid)])),
                        ),
                    ]),
                    Value::Struct(vec![
                        Value::String("ProcessID".to_string()),
                        Value::Variant("u".to_string(), Box::new(Value::U32(pid))),
                    ]),
                ];
                self.bus_return(id, msg.serial, "a{sv}", &[Value::Array(entries)]);
            }
            (BUS_IFACE, "StartServiceByName") => {
                if vals.len() != 2 {
                    self.error_for(id, &msg, ERR_INVALID_ARGS, "StartServiceByName(su)");
                    return;
                }
                let Some(name) = vals[0].as_str() else {
                    self.error_for(id, &msg, ERR_INVALID_ARGS, "name must be a string");
                    return;
                };
                if vals[1].as_u32().is_none() {
                    self.error_for(id, &msg, ERR_INVALID_ARGS, "flags must be u32");
                    return;
                }
                let name = name.to_string();
                // Wire reply codes are BUS_START_REPLY_SUCCESS (1) when the
                // service is now running (started or already running) and
                // BUS_START_REPLY_ALREADY_RUNNING (2) when it was already
                // running before this request.  The old broker always used 1,
                // which broke clients that distinguish the two.
                if self.lookup(&name).is_some() {
                    self.bus_return(id, msg.serial, "u", &[Value::U32(2)]);
                    return;
                }
                match self.start_service(&name) {
                    Ok(_) => {
                        // Starting is asynchronous: the name is owned after
                        // the child connects.  `1` means "activation was
                        // started (or is in flight)".
                        self.bus_return(id, msg.serial, "u", &[Value::U32(1)]);
                    }
                    Err(_) => {
                        self.error_for(
                            id,
                            &msg,
                            ERR_SERVICE_UNKNOWN,
                            "the name is not activatable",
                        );
                    }
                }
            }
            (BUS_IFACE, "UpdateActivationEnvironment") => {
                if vals.len() != 1 {
                    self.error_for(id, &msg, ERR_INVALID_ARGS, "UpdateActivationEnvironment(a{ss})");
                    return;
                }
                let Value::Array(items) = &vals[0] else {
                    self.error_for(id, &msg, ERR_INVALID_ARGS, "expected a{ss}");
                    return;
                };
                let mut added = 0usize;
                for item in items {
                    let Value::Struct(pair) = item else { continue };
                    if pair.len() != 2 {
                        continue;
                    }
                    let (Some(k), Some(v)) = (pair[0].as_str(), pair[1].as_str()) else {
                        continue;
                    };
                    if k.is_empty()
                        || k.len() > 128
                        || v.len() > 1024
                        || k.as_bytes().contains(&b'=')
                        || k.as_bytes().contains(&0)
                        || v.as_bytes().contains(&0)
                    {
                        self.error_for(id, &msg, ERR_INVALID_ARGS, "invalid environment entry");
                        return;
                    }
                    if self.activation_env.len() >= 32
                        && !self.activation_env.iter().any(|(ek, _)| ek == k)
                    {
                        self.error_for(id, &msg, ERR_LIMITS, "too many activation variables");
                        return;
                    }
                    if let Some(slot) = self.activation_env.iter_mut().find(|(ek, _)| ek == k) {
                        slot.1 = v.to_string();
                    } else {
                        self.activation_env.push((k.to_string(), v.to_string()));
                    }
                    added += 1;
                }
                self.log(core::format_args!(
                    "DBUSD-ACTIVATION-ENV client={} entries={}",
                    id, added
                ));
                self.bus_return(id, msg.serial, "", &[]);
            }
            ("org.freedesktop.DBus.Properties", "Get") => {
                if vals.len() != 2 {
                    self.error_for(id, &msg, ERR_INVALID_ARGS, "Properties.Get(ss)");
                    return;
                }
                let (Some(iface), Some(prop)) = (vals[0].as_str(), vals[1].as_str()) else {
                    self.error_for(id, &msg, ERR_INVALID_ARGS, "interface/property must be strings");
                    return;
                };
                if iface != BUS_IFACE {
                    self.error_for(id, &msg, ERR_UNKNOWN_INTERFACE, "unknown bus interface");
                    return;
                }
                match prop {
                    "Features" => {
                        let features = vec![
                            Value::String("UnixFileDescriptorPassing".to_string()),
                        ];
                        self.bus_return(
                            id,
                            msg.serial,
                            "v",
                            &[Value::Variant(
                                "as".to_string(),
                                Box::new(Value::Array(features)),
                            )],
                        );
                    }
                    "Interfaces" => {
                        // Interfaces implemented by the message bus itself.
                        // Monitoring is available (BecomeMonitor); Debug.Stats
                        // is not, so it is deliberately absent.
                        let ifaces = vec![Value::String(
                            "org.freedesktop.DBus.Monitoring".to_string(),
                        )];
                        self.bus_return(
                            id,
                            msg.serial,
                            "v",
                            &[Value::Variant(
                                "as".to_string(),
                                Box::new(Value::Array(ifaces)),
                            )],
                        );
                    }
                    _ => {
                        self.error_for(id, &msg, ERR_UNKNOWN_PROPERTY, "unknown bus property");
                    }
                }
            }
            ("org.freedesktop.DBus.Properties", "GetAll") => {
                if vals.len() != 1 {
                    self.error_for(id, &msg, ERR_INVALID_ARGS, "Properties.GetAll(s)");
                    return;
                }
                let Some(iface) = vals[0].as_str() else {
                    self.error_for(id, &msg, ERR_INVALID_ARGS, "interface must be a string");
                    return;
                };
                if iface != BUS_IFACE {
                    self.error_for(id, &msg, ERR_UNKNOWN_INTERFACE, "unknown bus interface");
                    return;
                }
                let entries = vec![
                    Value::Struct(vec![
                        Value::String("Features".to_string()),
                        Value::Variant(
                            "as".to_string(),
                            Box::new(Value::Array(vec![Value::String(
                                "UnixFileDescriptorPassing".to_string(),
                            )])),
                        ),
                    ]),
                    Value::Struct(vec![
                        Value::String("Interfaces".to_string()),
                        Value::Variant(
                            "as".to_string(),
                            Box::new(Value::Array(vec![Value::String(
                                "org.freedesktop.DBus.Monitoring".to_string(),
                            )])),
                        ),
                    ]),
                ];
                self.bus_return(id, msg.serial, "a{sv}", &[Value::Array(entries)]);
            }
            ("org.freedesktop.DBus.Properties", "Set") => {
                self.error_for(
                    id,
                    &msg,
                    ERR_PROPERTY_READ_ONLY,
                    "the bus exposes read-only properties",
                );
            }
            ("org.freedesktop.DBus.ObjectManager", "GetManagedObjects") => {
                let features = Value::Array(vec![Value::String(
                    "UnixFileDescriptorPassing".to_string(),
                )]);
                let ifaces = Value::Array(vec![Value::String(
                    "org.freedesktop.DBus.Monitoring".to_string(),
                )]);
                // a{oa{sa{sv}}}: one bus object with its interface property
                // map.  The bus driver does not expose child objects.
                let props = Value::Array(vec![
                    Value::Struct(vec![
                        Value::String("Features".to_string()),
                        Value::Variant("as".to_string(), Box::new(features)),
                    ]),
                    Value::Struct(vec![
                        Value::String("Interfaces".to_string()),
                        Value::Variant("as".to_string(), Box::new(ifaces)),
                    ]),
                ]);
                let entries = vec![Value::Struct(vec![
                    Value::ObjectPath(BUS_PATH.to_string()),
                    Value::Array(vec![Value::Struct(vec![
                        Value::String(BUS_IFACE.to_string()),
                        props,
                    ])]),
                ])];
                self.bus_return(
                    id,
                    msg.serial,
                    "a{oa{sa{sv}}}",
                    &[Value::Array(entries)],
                );
            }
            ("org.freedesktop.DBus.Peer", "Ping") => {
                self.bus_return(id, msg.serial, "", &[]);
            }
            ("org.freedesktop.DBus.Peer", "GetMachineId") => {
                let mid = self.machine_id.clone();
                self.bus_return(id, msg.serial, "s", &[Value::String(mid)]);
            }
            ("org.freedesktop.DBus.Introspectable", "Introspect") => {
                self.bus_return(
                    id,
                    msg.serial,
                    "s",
                    &[Value::String(introspect_xml())],
                );
            }
            ("org.ferrum.DBus1", "Shutdown") => {
                self.bus_return(id, msg.serial, "", &[]);
                self.shutting_down = true;
                self.shutdown_deadline =
                    os::now_ms().saturating_add(2000);
                self.log(core::format_args!("DBUSD-SHUTDOWN requested by client={}", id));
            }
            ("org.ferrum.DBus1", "Stats") => {
                let ac = self.accepted_total as u32;
                let rej = self.rejected_total as u32;
                let nc = self.clients.iter().filter(|c| c.is_some()).count() as u32;
                self.bus_return(
                    id,
                    msg.serial,
                    "uuu",
                    &[Value::U32(ac), Value::U32(rej), Value::U32(nc)],
                );
            }
            (BUS_IFACE, _) => {
                self.error_for(id, &msg, ERR_UNKNOWN_METHOD, "unknown bus method");
            }
            ("org.freedesktop.DBus.Peer", _)
            | ("org.freedesktop.DBus.Introspectable", _)
            | ("org.ferrum.DBus1", _) => {
                self.error_for(id, &msg, ERR_UNKNOWN_METHOD, "unknown interface method");
            }
            _ => {
                self.error_for(id, &msg, ERR_UNKNOWN_INTERFACE, "unknown bus interface");
            }
        }
    }

    fn forward_call(&mut self, src: usize, target: usize, mut msg: Message) -> bool {
        if !self.policy_allow_receive(target, src, &msg) {
            self.error_for(
                src,
                &msg,
                ERR_ACCESS_DENIED,
                "destination is not allowed to receive this method call",
            );
            return false;
        }
        if msg.fd_count > 0 {
            let negotiated = self
                .clients
                .get(target)
                .and_then(|c| c.as_ref())
                .map(|c| c.unix_fd)
                .unwrap_or(false);
            if !negotiated {
                self.error_for(
                    src,
                    &msg,
                    ERR_INVALID_ARGS,
                    "destination did not negotiate UNIX_FD",
                );
                return false;
            }
        }
        let sender = match self.unique_of(src) {
            Some(s) => s.to_string(),
            None => return false,
        };
        let target_unique = match self.unique_of(target) {
            Some(s) => s.to_string(),
            None => return false,
        };
        let fds = msg.take_fds();
        let fdset = if fds.is_empty() {
            None
        } else {
            Some(Rc::new(FdSet { fds }))
        };
        let data = match wire::build(&Build {
            kind: wire::TYPE_CALL,
            flags: msg.flags & wire::FLAG_MASK,
            serial: msg.serial,
            path: msg.path.as_deref(),
            interface: msg.interface.as_deref(),
            member: msg.member.as_deref(),
            error_name: None,
            reply_serial: None,
            destination: Some(&target_unique),
            sender: Some(&sender),
            signature: &msg.signature,
            body: &msg.body,
            fd_count: msg.fd_count,
        }) {
            Ok(d) => d,
            Err(e) => {
                self.error_for(src, &msg, ERR_FAILED, e.text);
                return false;
            }
        };
        let ok = self.enqueue(target, data, fdset.clone());
        self.deliver_to_monitors(Some(src), &msg, &sender, Some(src), fdset);
        if self.verbose {
            self.log(core::format_args!(
                "DBUSD-ROUTE call {} -> {} member={}",
                sender,
                target_unique,
                msg.member.as_deref().unwrap_or("-")
            ));
        }
        ok
    }

    fn route_call(&mut self, src: usize, msg: Message) {
        let dest = msg.destination.clone().unwrap_or_default();
        let target = self.lookup(&dest);
        if !self.policy_allow_send(src, &msg, target) {
            self.error_for(
                src,
                &msg,
                ERR_ACCESS_DENIED,
                "connection is not allowed to send this method call",
            );
            return;
        }
        if dest == BUS_NAME {
            self.handle_bus_call(src, msg);
            return;
        }
        if let Some(target) = target {
            self.forward_call(src, target, msg);
            return;
        }
        if !is_unique_name(&dest) && self.find_service(&dest).is_some() {
            if self.pending.len() >= self.max_pending {
                self.error_for(src, &msg, ERR_LIMITS, "too many pending activation calls");
                return;
            }
            if !self.is_activating(&dest) {
                if let Err(text) = self.start_service(&dest) {
                    self.error_for(src, &msg, ERR_SPAWN_EXEC_FAILED, text);
                    return;
                }
            }
            self.pending.push(PendingCall {
                src,
                dest,
                msg,
                since: os::now_ms(),
            });
            return;
        }
        self.error_for(
            src,
            &msg,
            ERR_SERVICE_UNKNOWN,
            "the name has no owner and no .service file",
        );
    }

    fn route_reply(&mut self, src: usize, mut msg: Message) {
        let dest = msg.destination.clone().unwrap_or_default();
        let target = if dest == BUS_NAME {
            None
        } else {
            self.lookup(&dest)
        };
        let Some(target) = target else {
            // Replies cannot be answered with another error; drop.
            self.log(core::format_args!(
                "DBUSD-DROP reply to unknown name={}",
                dest
            ));
            return;
        };
        if !self.policy_allow_send(src, &msg, None) {
            self.log(core::format_args!(
                "DBUSD-DROP reply denied by send policy dest={}",
                dest
            ));
            return;
        }
        if !self.policy_allow_receive(target, src, &msg) {
            self.log(core::format_args!(
                "DBUSD-DROP reply denied by receive policy dest={}",
                dest
            ));
            return;
        }
        if msg.fd_count > 0 {
            let negotiated = self
                .clients
                .get(target)
                .and_then(|c| c.as_ref())
                .map(|c| c.unix_fd)
                .unwrap_or(false);
            if !negotiated {
                return;
            }
        }
        let sender = match self.unique_of(src) {
            Some(s) => s.to_string(),
            None => return,
        };
        let target_unique = match self.unique_of(target) {
            Some(s) => s.to_string(),
            None => return,
        };
        let fds = msg.take_fds();
        let fdset = if fds.is_empty() {
            None
        } else {
            Some(Rc::new(FdSet { fds }))
        };
        let data = match wire::build(&Build {
            kind: msg.kind,
            flags: 0,
            serial: msg.serial,
            path: None,
            interface: None,
            member: None,
            error_name: msg.error_name.as_deref(),
            reply_serial: msg.reply_serial,
            destination: Some(&target_unique),
            sender: Some(&sender),
            signature: &msg.signature,
            body: &msg.body,
            fd_count: msg.fd_count,
        }) {
            Ok(d) => d,
            Err(_) => return,
        };
        self.enqueue(target, data, fdset.clone());
        self.deliver_to_monitors(Some(src), &msg, &sender, Some(src), fdset);
    }

    fn route_signal(&mut self, src: usize, mut msg: Message) {
        let sender = match self.unique_of(src) {
            Some(s) => s.to_string(),
            None => return,
        };
        if !self.policy_allow_send(src, &msg, None) {
            return;
        }
        let path = msg.path.clone().unwrap_or_default();
        let iface = msg.interface.clone().unwrap_or_default();
        let member = msg.member.clone().unwrap_or_default();
        let fds = msg.take_fds();
        let fdset = if fds.is_empty() {
            None
        } else {
            Some(Rc::new(FdSet { fds }))
        };
        if let Some(dest) = msg.destination.clone() {
            let Some(target) = self.lookup(&dest) else {
                return;
            };
            if !self.policy_allow_receive(target, src, &msg) {
                return;
            }
            if msg.fd_count > 0 {
                let neg = self
                    .clients
                    .get(target)
                    .and_then(|c| c.as_ref())
                    .map(|c| c.unix_fd)
                    .unwrap_or(false);
                if !neg {
                    return;
                }
            }
            let target_unique = match self.unique_of(target) {
                Some(s) => s.to_string(),
                None => return,
            };
            let data = match wire::build(&Build {
                kind: wire::TYPE_SIGNAL,
                flags: 0,
                serial: msg.serial,
                path: Some(&path),
                interface: Some(&iface),
                member: Some(&member),
                error_name: None,
                reply_serial: None,
                destination: Some(&target_unique),
                sender: Some(&sender),
                signature: &msg.signature,
                body: &msg.body,
                fd_count: msg.fd_count,
            }) {
                Ok(d) => d,
                Err(_) => return,
            };
            self.enqueue(target, data, fdset.clone());
            self.deliver_to_monitors(Some(src), &msg, &sender, Some(src), fdset);
            return;
        }
        let args = signal_args(&msg);
        let recipients: Vec<usize> = (0..self.clients.len())
            .filter(|i| {
                self.clients
                    .get(*i)
                    .and_then(|c| c.as_ref())
                    .map(|c| c.helloed)
                    .unwrap_or(false)
            })
            .collect();
        let mut delivered = 0usize;
        for id in recipients {
            if !self.rule_matches(
                id,
                &sender,
                Some(src),
                &path,
                &iface,
                &member,
                "signal",
                &args,
                None,
            ) {
                continue;
            }
            if !self.policy_allow_receive(id, src, &msg) {
                continue;
            }
            if msg.fd_count > 0 {
                let neg = self
                    .clients
                    .get(id)
                    .and_then(|c| c.as_ref())
                    .map(|c| c.unix_fd)
                    .unwrap_or(false);
                if !neg {
                    continue;
                }
            }
            let data = match wire::build(&Build {
                kind: wire::TYPE_SIGNAL,
                flags: 0,
                serial: msg.serial,
                path: Some(&path),
                interface: Some(&iface),
                member: Some(&member),
                error_name: None,
                reply_serial: None,
                destination: None,
                sender: Some(&sender),
                signature: &msg.signature,
                body: &msg.body,
                fd_count: msg.fd_count,
            }) {
                Ok(d) => d,
                Err(_) => continue,
            };
            if self.enqueue(id, data, fdset.clone()) {
                delivered += 1;
            }
        }
        self.deliver_to_monitors(Some(src), &msg, &sender, Some(src), fdset.clone());
        if self.verbose {
            self.log(core::format_args!(
                "DBUSD-ROUTE signal {} member={} recipients={}",
                sender, member, delivered
            ));
        }
    }

    fn flush_client(&mut self, id: usize, now: u64) -> bool {
        enum Act {
            Continue,
            Done,
            Idle,
            Drop(&'static str),
        }
        loop {
            let act = {
                let Some(c) = self.clients.get_mut(id).and_then(|c| c.as_mut()) else {
                    return false;
                };
                match c.out.front_mut() {
                    None => {
                        if c.close_after_out {
                            Act::Drop(c.close_reason)
                        } else {
                            Act::Done
                        }
                    }
                    Some(out) => {
                        if now.saturating_sub(out.since) > OUT_TIMEOUT_MS {
                            Act::Drop("output timeout")
                        } else {
                            let pass: &[i32] = if out.fds_sent {
                                &[]
                            } else {
                                out.fds
                                    .as_ref()
                                    .map(|f| f.fds.as_slice())
                                    .unwrap_or(&[])
                            };
                            match os::send_once(c.fd, &out.data, pass) {
                                Ok(0) => Act::Drop("zero-length send"),
                                Ok(n) => {
                                    if n > out.data.len() {
                                        Act::Drop("short send accounting")
                                    } else {
                                        out.data.drain(..n);
                                        if !pass.is_empty() {
                                            out.fds_sent = true;
                                        }
                                        if out.data.is_empty() {
                                            c.out.pop_front();
                                            if c.out.is_empty() {
                                                c.out_since = now;
                                            }
                                        }
                                        Act::Continue
                                    }
                                }
                                Err(e) if e == os::EAGAIN || e == os::EINTR => Act::Idle,
                                Err(_) => Act::Drop("send error"),
                            }
                        }
                    }
                }
            };
            match act {
                Act::Continue => continue,
                Act::Done => return true,
                Act::Idle => return true,
                Act::Drop(r) => {
                    self.drop_client(id, r);
                    return false;
                }
            }
        }
    }

    fn accept_ready(&mut self) {
        loop {
            match os::accept(self.listener) {
                Ok(Some(fd)) => {
                    self.accepted_total += 1;
                    let slot = self.clients.iter().position(|c| c.is_none());
                    let Some(slot) = slot else {
                        os::close(fd);
                        self.rejected_total += 1;
                        self.log(core::format_args!(
                            "DBUSD-REJECT reason=max clients ({})",
                            self.clients.len()
                        ));
                        continue;
                    };
                    let now = os::now_ms();
                    let cred = os::peercred(fd);
                    let peercred = cred.is_some();
                    let (pid, uid, gid) = match cred {
                        Some(c) => (c.pid, c.uid, c.gid),
                        None => (0, 0, 0),
                    };
                    let groups = self.policy.groups_for_peer(pid, uid, gid);
                    self.clients[slot] = Some(Client {
                        fd,
                        uid,
                        pid,
                        gid,
                        groups,
                        peercred,
                        authed: false,
                        begun: false,
                        unix_fd: false,
                        helloed: false,
                        unique: None,
                        auth_buf: Vec::new(),
                        auth_waiting_uid: false,
                        rx: Rx::new(),
                        out: VecDeque::new(),
                        auth_deadline: now.saturating_add(AUTH_TIMEOUT_MS),
                        partial_since: 0,
                        out_since: 0,
                        close_after_out: false,
                        close_reason: "",
                        matches: Vec::new(),
                        monitor: false,
                    });
                    self.log(core::format_args!(
                        "DBUSD-ACCEPT client={} slot={}",
                        self.accepted_total,
                        slot
                    ));
                }
                Ok(None) => break,
                Err(_) => break,
            }
        }
    }

    fn load_services(&mut self) {
        let dirs = self.service_dirs.clone();
        for dir in &dirs {
            for name in os::list_files(dir, 64) {
                if !name.ends_with(b".service") {
                    continue;
                }
                let mut path = dir.to_vec();
                path.push(b'/');
                path.extend_from_slice(&name);
                let Ok(data) = os::read_file(&path, 8192) else {
                    continue;
                };
                let Some((svc_name, exec)) = parse_service_file(&data) else {
                    self.log(core::format_args!(
                        "DBUSD-SERVICE-IGNORE path={} reason=missing Name/Exec",
                        core::str::from_utf8(&path).unwrap_or("?")
                    ));
                    continue;
                };
                if !valid_well_known(&svc_name) {
                    continue;
                }
                if self.services.iter().any(|s| s.name == svc_name) {
                    continue;
                }
                if self.services.len() >= MAX_SERVICES {
                    break;
                }
                let source = core::str::from_utf8(&path).unwrap_or("?").to_string();
                self.log(core::format_args!(
                    "DBUSD-SERVICE name={} exec={} source={}",
                    svc_name,
                    exec,
                    source
                ));
                self.services.push(ServiceEntry {
                    name: svc_name,
                    exec,
                    source,
                });
            }
        }
    }

    fn find_service(&self, name: &str) -> Option<&ServiceEntry> {
        self.services.iter().find(|s| s.name == name)
    }

    fn is_activating(&self, name: &str) -> bool {
        self.activating.iter().any(|a| a.name == name)
    }

    fn activation_address(&self) -> String {
        let p = core::str::from_utf8(&self.address).unwrap_or("/run/dbus/system_bus_socket");
        format!("unix:path={}", p)
    }

    /// Start the `.service` program for `name`.  Returns 1 when an activation
    /// is already in flight and 2 when a new child was spawned.
    fn start_service(&mut self, name: &str) -> Result<u32, &'static str> {
        if self.is_activating(name) {
            return Ok(1);
        }
        let Some(svc) = self.find_service(name) else {
            return Err("not activatable");
        };
        let exec = svc.exec.clone();
        let source = svc.source.clone();
        let mut argv = split_command(&exec);
        if argv.is_empty() {
            return Err("empty Exec");
        }
        let path = argv.remove(0);
        let mut full_argv: Vec<String> = Vec::new();
        full_argv.push(path.clone());
        full_argv.extend(argv);
        let addr = self.activation_address();
        let mut env: Vec<String> = Vec::new();
        env.push("PATH=/bin:/disk/bin".to_string());
        env.push(format!("DBUS_STARTER_ADDRESS={}", addr));
        env.push(format!("DBUS_STARTER_BUS_TYPE={}", self.bus_type.name()));
        if matches!(self.bus_type, BusType::Session) {
            env.push(format!("DBUS_SESSION_BUS_ADDRESS={}", addr));
        } else {
            env.push(format!("DBUS_SYSTEM_BUS_ADDRESS={}", addr));
        }
        env.push("HOME=/root".to_string());
        for (k, v) in &self.activation_env {
            env.push(format!("{}={}", k, v));
        }
        let av: Vec<&str> = full_argv.iter().map(|s| s.as_str()).collect();
        let ev: Vec<&str> = env.iter().map(|s| s.as_str()).collect();
        match os::spawn_env(&path, &av, &ev) {
            Ok(pid) => {
                self.activated_total = self.activated_total.saturating_add(1);
                self.log(core::format_args!(
                    "DBUSD-ACTIVATE name={} pid={} exec={} source={}",
                    name, pid, exec, source
                ));
                self.activating.push(Activation {
                    name: name.to_string(),
                    pid,
                    since: os::now_ms(),
                });
                Ok(2)
            }
            Err(e) => {
                self.activation_failed_total = self.activation_failed_total.saturating_add(1);
                self.log(core::format_args!(
                    "DBUSD-ACTIVATE-FAIL name={} errno={} exec={}",
                    name,
                    e,
                    exec
                ));
                Err("spawn failed")
            }
        }
    }

    fn fail_pending(&mut self, name: &str, error: &str, text: &str) {
        let pending = core::mem::take(&mut self.pending);
        let mut keep = Vec::new();
        for p in pending {
            if p.dest == name {
                self.error_for(p.src, &p.msg, error, text);
            } else {
                keep.push(p);
            }
        }
        self.pending = keep;
    }

    fn deliver_pending(&mut self, name: &str) {
        let Some(target) = self.lookup(name) else { return };
        let pending = core::mem::take(&mut self.pending);
        let mut keep = Vec::new();
        let mut delivered = 0usize;
        for p in pending {
            if p.dest == name {
                if self.forward_call(p.src, target, p.msg) {
                    delivered += 1;
                }
            } else {
                keep.push(p);
            }
        }
        self.pending = keep;
        if delivered > 0 {
            self.log(core::format_args!(
                "DBUSD-ACTIVATION-DELIVER name={} calls={}",
                name, delivered
            ));
        }
    }

    fn check_activations(&mut self, now: u64) {
        let mut i = 0usize;
        while i < self.activating.len() {
            let pid = self.activating[i].pid;
            let name = self.activating[i].name.clone();
            let since = self.activating[i].since;
            let mut status: u32 = 0;
            let r = crate::wait_status(pid as usize, crate::WNOHANG, &mut status);
            let owned = self.lookup(&name).is_some();
            // Once the service owns its name, the activation has completed:
            // stop tracking the pid.  Otherwise the timeout path would kill a
            // healthy service much later (after it released the name), which
            // is exactly what a clean Quit does.
            if owned && r != pid as isize {
                self.activating.remove(i);
                continue;
            }
            if r == pid as isize {
                self.activating.remove(i);
                if !owned {
                    self.activation_failed_total =
                        self.activation_failed_total.saturating_add(1);
                    self.log(core::format_args!(
                        "DBUSD-ACTIVATE-EXIT name={} pid={} status={:#x}",
                        name, pid, status
                    ));
                    self.fail_pending(
                        &name,
                        ERR_SPAWN_CHILD_EXITED,
                        "the activated service exited before owning its name",
                    );
                }
                continue;
            }
            if !owned && now.saturating_sub(since) > ACTIVATION_TIMEOUT_MS {
                let _ = crate::kill_sig(pid, 15);
                self.activating.remove(i);
                self.activation_failed_total = self.activation_failed_total.saturating_add(1);
                self.log(core::format_args!(
                    "DBUSD-ACTIVATE-TIMEOUT name={} pid={}",
                    name, pid
                ));
                self.fail_pending(
                    &name,
                    ERR_TIMED_OUT,
                    "the activated service did not acquire its name in time",
                );
                continue;
            }
            i += 1;
        }
    }

    /// Fail activation-pending calls whose target never took the name.  The
    /// per-call `since` is otherwise only informational; a pending call must
    /// not be able to occupy a queue slot forever.
    fn check_pending(&mut self, now: u64) {
        if self.pending.is_empty() {
            return;
        }
        let pending = core::mem::take(&mut self.pending);
        let mut keep: Vec<PendingCall> = Vec::new();
        for p in pending {
            if now.saturating_sub(p.since) > ACTIVATION_TIMEOUT_MS {
                self.activation_failed_total = self.activation_failed_total.saturating_add(1);
                self.log(core::format_args!(
                    "DBUSD-PENDING-TIMEOUT dest={} since={}",
                    p.dest, p.since
                ));
                self.error_for(
                    p.src,
                    &p.msg,
                    ERR_TIMED_OUT,
                    "the activation did not complete in time",
                );
            } else {
                keep.push(p);
            }
        }
        self.pending = keep;
    }

    fn check_timeouts(&mut self, now: u64) {
        for id in 0..self.clients.len() {
            let Some(c) = self.clients.get(id).and_then(|c| c.as_ref()) else {
                continue;
            };
            if !c.begun && now >= c.auth_deadline {
                self.drop_client(id, "auth timeout");
                continue;
            }
            if c.partial_since != 0 && now.saturating_sub(c.partial_since) > PARTIAL_TIMEOUT_MS
            {
                self.drop_client(id, "partial message timeout");
                continue;
            }
            if !c.out.is_empty() && now.saturating_sub(c.out_since) > OUT_TIMEOUT_MS {
                self.drop_client(id, "output timeout");
            }
        }
    }

    pub fn run(&mut self) -> i32 {
        loop {
            self.accept_ready();
            let now = os::now_ms();
            self.check_timeouts(now);
            self.check_activations(now);
            self.check_pending(now);

            let mut pfds: Vec<crate::PollFd> =
                Vec::with_capacity(self.clients.len() + 1);
            pfds.push(crate::PollFd::new(self.listener, os::POLLIN));
            let mut map: Vec<usize> = Vec::with_capacity(self.clients.len());
            for (id, c) in self.clients.iter().enumerate() {
                if let Some(c) = c {
                    let mut ev = os::POLLIN;
                    if !c.out.is_empty() {
                        ev |= os::POLLOUT;
                    }
                    pfds.push(crate::PollFd::new(c.fd, ev));
                    map.push(id);
                }
            }
            let timeout = if self.shutting_down { 50 } else { 200 };
            let r = crate::poll(&mut pfds, timeout);
            if r < 0 {
                let e = r as i32;
                if e != os::EINTR {
                    self.log(core::format_args!("DBUSD-POLL-ERROR errno={}", e));
                }
            } else {
                let now = os::now_ms();
                let listener_rev = pfds[0].revents;
                if listener_rev & os::POLLIN != 0 {
                    self.accept_ready();
                }
                for (i, id) in map.iter().enumerate() {
                    let id = *id;
                    if i + 1 >= pfds.len() {
                        break;
                    }
                    let rev = pfds[i + 1].revents;
                    if rev == 0 {
                        continue;
                    }
                    if rev & (os::POLLERR | os::POLLHUP | os::POLLNVAL) != 0 {
                        // Try to read any final queued bytes, then drop.
                        let keep = self.read_client(id, now);
                        if keep {
                            self.drop_client(id, "hangup");
                        }
                        continue;
                    }
                    if rev & os::POLLIN != 0 {
                        if !self.read_client(id, now) {
                            continue;
                        }
                    }
                    if rev & os::POLLOUT != 0 {
                        self.flush_client(id, now);
                    }
                }
            }
            for id in 0..self.clients.len() {
                if self.clients.get(id).and_then(|c| c.as_ref()).is_some() {
                    self.flush_client(id, os::now_ms());
                }
            }
            if self.shutting_down {
                let pending = self
                    .clients
                    .iter()
                    .flatten()
                    .any(|c| !c.out.is_empty());
                if !pending || os::now_ms() >= self.shutdown_deadline {
                    self.log(core::format_args!(
                        "DBUSD-EXIT clients={} accepted={} rejected={}",
                        self.clients.iter().filter(|c| c.is_some()).count(),
                        self.accepted_total,
                        self.rejected_total
                    ));
                    return 0;
                }
            }
        }
    }
}

pub fn introspect_xml() -> String {
    let mut s = String::new();
    s.push_str(
        "<!DOCTYPE node PUBLIC \"-//freedesktop//DTD D-BUS Object Introspection 1.0//EN\"\n\
         \"http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd\">\n\
         <node name=\"/org/freedesktop/DBus\">\n\
         <interface name=\"org.freedesktop.DBus\">\n\
         <method name=\"Hello\"><arg name=\"unique_name\" type=\"s\" direction=\"out\"/></method>\n\
         <method name=\"RequestName\"><arg name=\"name\" type=\"s\" direction=\"in\"/><arg name=\"flags\" type=\"u\" direction=\"in\"/><arg name=\"reply\" type=\"u\" direction=\"out\"/></method>\n\
         <method name=\"ReleaseName\"><arg name=\"name\" type=\"s\" direction=\"in\"/><arg name=\"reply\" type=\"u\" direction=\"out\"/></method>\n\
         <method name=\"ListNames\"><arg name=\"names\" type=\"as\" direction=\"out\"/></method>\n\
         <method name=\"ListActivatableNames\"><arg name=\"names\" type=\"as\" direction=\"out\"/></method>\n\
         <method name=\"GetNameOwner\"><arg name=\"name\" type=\"s\" direction=\"in\"/><arg name=\"owner\" type=\"s\" direction=\"out\"/></method>\n\
         <method name=\"NameHasOwner\"><arg name=\"name\" type=\"s\" direction=\"in\"/><arg name=\"has_owner\" type=\"b\" direction=\"out\"/></method>\n\
         <method name=\"ListQueuedOwners\"><arg name=\"name\" type=\"s\" direction=\"in\"/><arg name=\"owners\" type=\"as\" direction=\"out\"/></method>\n\
         <method name=\"AddMatch\"><arg name=\"rule\" type=\"s\" direction=\"in\"/></method>\n\
         <method name=\"RemoveMatch\"><arg name=\"rule\" type=\"s\" direction=\"in\"/></method>\n\
         <method name=\"GetId\"><arg name=\"machine_id\" type=\"s\" direction=\"out\"/></method>\n\
         <method name=\"GetConnectionUnixUser\"><arg name=\"bus_name\" type=\"s\" direction=\"in\"/><arg name=\"unix_user\" type=\"u\" direction=\"out\"/></method>\n\
         <method name=\"GetConnectionUnixProcessID\"><arg name=\"bus_name\" type=\"s\" direction=\"in\"/><arg name=\"pid\" type=\"u\" direction=\"out\"/></method>\n\
         <method name=\"GetConnectionCredentials\"><arg name=\"bus_name\" type=\"s\" direction=\"in\"/><arg name=\"credentials\" type=\"a{sv}\" direction=\"out\"/></method>\n\
         <method name=\"StartServiceByName\"><arg name=\"name\" type=\"s\" direction=\"in\"/><arg name=\"flags\" type=\"u\" direction=\"in\"/><arg name=\"reply\" type=\"u\" direction=\"out\"/></method>\n\
         <method name=\"UpdateActivationEnvironment\"><arg name=\"environment\" type=\"a{ss}\" direction=\"in\"/></method>\n\
         <property name=\"Features\" type=\"as\" access=\"read\"/>\n\
         <property name=\"Interfaces\" type=\"as\" access=\"read\"/>\n\
         <signal name=\"NameAcquired\"><arg name=\"name\" type=\"s\"/></signal>\n\
         <signal name=\"NameLost\"><arg name=\"name\" type=\"s\"/></signal>\n\
         <signal name=\"NameOwnerChanged\"><arg name=\"name\" type=\"s\"/><arg name=\"old_owner\" type=\"s\"/><arg name=\"new_owner\" type=\"s\"/></signal>\n\
         </interface>\n\
         <interface name=\"org.freedesktop.DBus.Properties\">\n\
         <method name=\"Get\"><arg name=\"interface_name\" type=\"s\" direction=\"in\"/><arg name=\"property_name\" type=\"s\" direction=\"in\"/><arg name=\"value\" type=\"v\" direction=\"out\"/></method>\n\
         <method name=\"GetAll\"><arg name=\"interface_name\" type=\"s\" direction=\"in\"/><arg name=\"properties\" type=\"a{sv}\" direction=\"out\"/></method>\n\
         <method name=\"Set\"><arg name=\"interface_name\" type=\"s\" direction=\"in\"/><arg name=\"property_name\" type=\"s\" direction=\"in\"/><arg name=\"value\" type=\"v\" direction=\"in\"/></method>\n\
         <signal name=\"PropertiesChanged\"><arg name=\"interface_name\" type=\"s\"/><arg name=\"changed_properties\" type=\"a{sv}\"/><arg name=\"invalidated_properties\" type=\"as\"/></signal>\n\
         </interface>\n\
         <interface name=\"org.freedesktop.DBus.Peer\">\n\
         <method name=\"Ping\"/>\n\
         <method name=\"GetMachineId\"><arg name=\"machine_uuid\" type=\"s\" direction=\"out\"/></method>\n\
         </interface>\n\
         <interface name=\"org.freedesktop.DBus.Introspectable\">\n\
         <method name=\"Introspect\"><arg name=\"xml_data\" type=\"s\" direction=\"out\"/></method>\n\
         </interface>\n\
         <interface name=\"org.freedesktop.DBus.Monitoring\">\n\
         <method name=\"BecomeMonitor\"><arg name=\"rules\" type=\"as\" direction=\"in\"/><arg name=\"flags\" type=\"u\" direction=\"in\"/></method>\n\
         </interface>\n\
         <interface name=\"org.freedesktop.DBus.ObjectManager\">\n\
         <method name=\"GetManagedObjects\"><arg name=\"objects_interfaces_and_properties\" type=\"a{oa{sa{sv}}}\" direction=\"out\"/></method>\n\
         </interface>\n\
         <interface name=\"org.ferrum.DBus1\">\n\
         <method name=\"Stats\"><arg name=\"connections\" type=\"u\" direction=\"out\"/><arg name=\"accepted\" type=\"u\" direction=\"out\"/><arg name=\"rejected\" type=\"u\" direction=\"out\"/></method>\n\
         <method name=\"Shutdown\"/>\n\
         </interface>\n\
         </node>\n",
    );
    s
}

/// Introspection for the bus object tree.  `/` and every ancestor of
/// `/org/freedesktop/DBus` return a node with their immediate children, which
/// is what `gdbus introspect` and `busctl introspect` walk.  Any other path is
/// not part of the bus object tree and returns `None`.
fn bus_node_xml(path: &str) -> Option<String> {
    const BUS_ELEMS: [&str; 3] = ["org", "freedesktop", "DBus"];
    let valid = path == "/"
        || path == "/org"
        || path == "/org/freedesktop"
        || path == BUS_PATH;
    if !valid {
        return None;
    }
    if path == BUS_PATH {
        return Some(introspect_xml());
    }
    let depth = if path == "/" {
        0
    } else {
        // Number of path elements already present.
        path.split('/').filter(|e| !e.is_empty()).count()
    };
    let child = BUS_ELEMS.get(depth)?;
    let mut s = String::new();
    s.push_str("<!DOCTYPE node PUBLIC \"-//freedesktop//DTD D-BUS Object Introspection 1.0//EN\"\n");
    s.push_str("\"http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd\">\n");
    s.push_str(&format!("<node name=\"{}\">\n", path));
    s.push_str("<interface name=\"org.freedesktop.DBus.Introspectable\">\n");
    s.push_str("<method name=\"Introspect\"><arg name=\"xml_data\" type=\"s\" direction=\"out\"/></method>\n");
    s.push_str("</interface>\n");
    s.push_str(&format!("<node name=\"{}\"/>\n", child));
    s.push_str("</node>\n");
    Some(s)
}
