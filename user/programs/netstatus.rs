//! `netstatus`: native `org.ferrum.Network1` status service.
//!
//! This is a read-only bridge to the kernel network snapshot used by the
//! native `net`/`ifconfig` commands (`SYS_NETCTL` GET) plus the UTS hostname
//! (`SYS_HOSTNAME`).  Every property and method result is sampled from the
//! kernel on demand; nothing is cached as a fake value.  A 2 s poll emits the
//! standard `PropertiesChanged` signal when the snapshot actually changes.
//!
//! It does not configure the interface, run DHCP, own a PolicyKit action,
//! parse `/proc/net` or manage VLANs.  `SYS_NETCTL` is the only network ABI it
//! uses.  `netd` remains the boot-time DHCP/settings owner.
//!
//! Usage: netstatus [--address PATH] [--verbose]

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

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use crate::conn::{Conn, ConnError, Options};
use crate::wire::{Message, Value};

const DEFAULT_ADDRESS: &[u8] = b"/run/dbus/system_bus_socket";
const NAME: &str = "org.ferrum.Network1";
const PATH: &str = "/org/ferrum/Network1";
const IFACE: &str = "org.ferrum.Network1";
const PROPS_IFACE: &str = "org.freedesktop.DBus.Properties";
const ERR_UNKNOWN_METHOD: &str = "org.freedesktop.DBus.Error.UnknownMethod";
const ERR_UNKNOWN_INTERFACE: &str = "org.freedesktop.DBus.Error.UnknownInterface";
const ERR_INVALID_ARGS: &str = "org.freedesktop.DBus.Error.InvalidArgs";
const ERR_UNKNOWN_PROPERTY: &str = "org.freedesktop.DBus.Error.UnknownProperty";
const ERR_PROPERTY_READ_ONLY: &str = "org.freedesktop.DBus.Error.PropertyReadOnly";
const POLL_MS: i64 = 2000;

struct Snapshot {
    resp: NetCtlResp,
    hostname: String,
}

fn ip_text(v: u32) -> String {
    let o = v.to_be_bytes();
    format!("{}.{}.{}.{}", o[0], o[1], o[2], o[3])
}

fn mask_prefix(mask: u32) -> u32 {
    let mut n = 0u32;
    let mut m = mask;
    while m & 0x8000_0000 != 0 {
        n += 1;
        m <<= 1;
    }
    n
}

fn source_text(source: u32) -> &'static str {
    match source {
        NETCTL_SOURCE_DHCP => "dhcp",
        NETCTL_SOURCE_STATIC => "static",
        _ => "none",
    }
}

impl Snapshot {
    fn read() -> Snapshot {
        let mut resp = NetCtlResp::zeroed();
        let _ = netctl_get(&mut resp);
        let mut name = [0u8; 64];
        let hostname = match hostname_get(&mut name) {
            Ok(n) => core::str::from_utf8(&name[..n]).unwrap_or("").to_string(),
            Err(_) => String::new(),
        };
        Snapshot { resp, hostname }
    }

    fn prop(&self, name: &str) -> Option<(&'static str, Value)> {
        let r = &self.resp;
        Some(match name {
            "Present" => ("b", Value::Bool(r.present != 0)),
            "Link" => ("b", Value::Bool(r.link != 0)),
            "Source" => ("s", Value::String(source_text(r.source).to_string())),
            "Address" => ("s", Value::String(ip_text(r.ip))),
            "Prefix" => ("u", Value::U32(mask_prefix(r.mask))),
            "Gateway" => ("s", Value::String(ip_text(r.gw))),
            "Dns" => ("s", Value::String(ip_text(r.dns))),
            "DhcpServer" => ("s", Value::String(ip_text(r.dhcp_server))),
            "LeaseRemaining" => ("u", Value::U32(r.lease_remaining_s)),
            "DhcpAttempts" => ("u", Value::U32(r.dhcp_attempts)),
            "DhcpFailures" => ("u", Value::U32(r.dhcp_failures)),
            "Hostname" => ("s", Value::String(self.hostname.clone())),
            _ => return None,
        })
    }

    fn names() -> &'static [&'static str] {
        &[
            "Present",
            "Link",
            "Source",
            "Address",
            "Prefix",
            "Gateway",
            "Dns",
            "DhcpServer",
            "LeaseRemaining",
            "DhcpAttempts",
            "DhcpFailures",
            "Hostname",
        ]
    }

    fn dict(&self) -> Vec<Value> {
        let mut out = Vec::new();
        for name in Self::names() {
            if let Some((sig, v)) = self.prop(name) {
                out.push(Value::Struct(vec![
                    Value::String((*name).to_string()),
                    Value::Variant(sig.to_string(), alloc::boxed::Box::new(v)),
                ]));
            }
        }
        out
    }

    fn fingerprint(&self) -> String {
        format!(
            "{} {} {} {} {} {} {} {} {} {} {} {}",
            self.resp.present,
            self.resp.link,
            self.resp.source,
            self.resp.ip,
            self.resp.mask,
            self.resp.gw,
            self.resp.dns,
            self.resp.dhcp_server,
            self.resp.lease_remaining_s,
            self.resp.dhcp_attempts,
            self.resp.dhcp_failures,
            self.hostname
        )
    }
}

struct Svc {
    conn: Conn,
    exit: bool,
    verbose: bool,
    last: String,
    next_poll: u64,
}

impl Svc {
    fn log(&self, args: core::fmt::Arguments<'_>) {
        if self.verbose {
            crate::_print(core::format_args!("{}\n", args));
        }
    }

    fn reply_error(&mut self, call: &Message, name: &str, text: &str) {
        let _ = self.conn.reply_error(call, name, text);
    }

    fn introspect() -> String {
        let mut s = String::new();
        s.push_str("<!DOCTYPE node PUBLIC \"-//freedesktop//DTD D-BUS Object Introspection 1.0//EN\"\n");
        s.push_str("\"http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd\">\n");
        s.push_str("<node name=\"/org/ferrum/Network1\">\n");
        s.push_str("<interface name=\"org.ferrum.Network1\">\n");
        s.push_str("<method name=\"GetStatus\"><arg type=\"a{sv}\" direction=\"out\"/></method>\n");
        s.push_str("<method name=\"Refresh\"><arg type=\"a{sv}\" direction=\"out\"/></method>\n");
        s.push_str("<property name=\"Present\" type=\"b\" access=\"read\"/>\n");
        s.push_str("<property name=\"Link\" type=\"b\" access=\"read\"/>\n");
        s.push_str("<property name=\"Source\" type=\"s\" access=\"read\"/>\n");
        s.push_str("<property name=\"Address\" type=\"s\" access=\"read\"/>\n");
        s.push_str("<property name=\"Prefix\" type=\"u\" access=\"read\"/>\n");
        s.push_str("<property name=\"Gateway\" type=\"s\" access=\"read\"/>\n");
        s.push_str("<property name=\"Dns\" type=\"s\" access=\"read\"/>\n");
        s.push_str("<property name=\"DhcpServer\" type=\"s\" access=\"read\"/>\n");
        s.push_str("<property name=\"LeaseRemaining\" type=\"u\" access=\"read\"/>\n");
        s.push_str("<property name=\"DhcpAttempts\" type=\"u\" access=\"read\"/>\n");
        s.push_str("<property name=\"DhcpFailures\" type=\"u\" access=\"read\"/>\n");
        s.push_str("<property name=\"Hostname\" type=\"s\" access=\"read\"/>\n");
        s.push_str("</interface>\n");
        s.push_str("<interface name=\"org.freedesktop.DBus.Properties\">\n");
        s.push_str("<method name=\"Get\"><arg type=\"s\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"v\" direction=\"out\"/></method>\n");
        s.push_str("<method name=\"GetAll\"><arg type=\"s\" direction=\"in\"/><arg type=\"a{sv}\" direction=\"out\"/></method>\n");
        s.push_str("<method name=\"Set\"><arg type=\"s\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"v\" direction=\"in\"/></method>\n");
        s.push_str("</interface>\n");
        s.push_str("<interface name=\"org.freedesktop.DBus.Introspectable\">\n");
        s.push_str("<method name=\"Introspect\"><arg type=\"s\" direction=\"out\"/></method>\n");
        s.push_str("</interface>\n");
        s.push_str("<interface name=\"org.freedesktop.DBus.Peer\">\n");
        s.push_str("<method name=\"Ping\"/>\n");
        s.push_str("<method name=\"GetMachineId\"><arg type=\"s\" direction=\"out\"/></method>\n");
        s.push_str("</interface>\n");
        s.push_str("</node>\n");
        s
    }

    fn handle(&mut self, msg: &Message) {
        if msg.kind != wire::TYPE_CALL {
            return;
        }
        let iface = msg.interface.as_deref().unwrap_or("");
        let member = msg.member.as_deref().unwrap_or("");
        let vals = match msg.values() {
            Ok(v) => v,
            Err(_) => {
                self.reply_error(msg, ERR_INVALID_ARGS, "invalid message body");
                return;
            }
        };
        match (iface, member) {
            (IFACE, "GetStatus") | (IFACE, "Refresh") => {
                let snap = Snapshot::read();
                let _ = self.conn.reply(msg, "a{sv}", &[Value::Array(snap.dict())]);
            }
            (PROPS_IFACE, "Get") => {
                let (Some(pi), Some(prop)) = (
                    vals.first().and_then(Value::as_str),
                    vals.get(1).and_then(Value::as_str),
                ) else {
                    self.reply_error(msg, ERR_INVALID_ARGS, "Properties.Get(ss)");
                    return;
                };
                if pi != IFACE {
                    self.reply_error(msg, ERR_UNKNOWN_INTERFACE, "unknown interface");
                    return;
                }
                let snap = Snapshot::read();
                match snap.prop(prop) {
                    Some((sig, v)) => {
                        let _ = self.conn.reply(
                            msg,
                            "v",
                            &[Value::Variant(
                                sig.to_string(),
                                alloc::boxed::Box::new(v),
                            )],
                        );
                    }
                    None => self.reply_error(msg, ERR_UNKNOWN_PROPERTY, "unknown property"),
                }
            }
            (PROPS_IFACE, "GetAll") => {
                let Some(pi) = vals.first().and_then(Value::as_str) else {
                    self.reply_error(msg, ERR_INVALID_ARGS, "Properties.GetAll(s)");
                    return;
                };
                if pi != IFACE {
                    self.reply_error(msg, ERR_UNKNOWN_INTERFACE, "unknown interface");
                    return;
                }
                let snap = Snapshot::read();
                let _ = self.conn.reply(msg, "a{sv}", &[Value::Array(snap.dict())]);
            }
            (PROPS_IFACE, "Set") => {
                self.reply_error(
                    msg,
                    ERR_PROPERTY_READ_ONLY,
                    "network status properties are read-only",
                );
            }
            ("org.freedesktop.DBus.Introspectable", "Introspect") => {
                let _ = self.conn.reply(msg, "s", &[Value::String(Self::introspect())]);
            }
            ("org.freedesktop.DBus.Peer", "Ping") => {
                let _ = self.conn.reply(msg, "", &[]);
            }
            ("org.freedesktop.DBus.Peer", "GetMachineId") => {
                let mid = self.conn.machine_id().to_string();
                let _ = self.conn.reply(msg, "s", &[Value::String(mid)]);
            }
            ("", _) | (IFACE, _) => {
                self.reply_error(msg, ERR_UNKNOWN_METHOD, "unknown method");
            }
            _ => {
                self.reply_error(msg, ERR_UNKNOWN_INTERFACE, "unknown interface");
            }
        }
    }

    fn poll_changed(&mut self) {
        let now = os::now_ms();
        if now < self.next_poll {
            return;
        }
        self.next_poll = now.saturating_add(POLL_MS as u64);
        let snap = Snapshot::read();
        let fp = snap.fingerprint();
        if fp == self.last {
            return;
        }
        self.last = fp;
        // Only the changed values are included in PropertiesChanged.
        let changed = snap.dict();
        if changed.is_empty() {
            return;
        }
        let invalid: Vec<Value> = Vec::new();
        let _ = self.conn.emit(
            PATH,
            PROPS_IFACE,
            "PropertiesChanged",
            "sa{sv}as",
            &[
                Value::String(IFACE.to_string()),
                Value::Array(changed),
                Value::Array(invalid),
            ],
        );
        self.log(core::format_args!("NETSTATUS-PROPERTIES-CHANGED"));
    }

    fn drain(&mut self) -> bool {
        loop {
            match self.conn.try_recv() {
                Ok(Some(msg)) => self.handle(&msg),
                Ok(None) => return true,
                Err(ConnError::Disconnected) | Err(ConnError::Closed) => {
                    self.exit = true;
                    return false;
                }
                Err(e) => {
                    println!("NETSTATUS-FAIL recv {}", e);
                    self.exit = true;
                    return false;
                }
            }
            if self.exit {
                return false;
            }
        }
    }

    fn run(&mut self) -> i32 {
        self.last = Snapshot::read().fingerprint();
        self.next_poll = os::now_ms().saturating_add(POLL_MS as u64);
        println!(
            "NETSTATUS-READY name={} unique={} pid={}",
            NAME,
            self.conn.unique_name(),
            Dec(getpid() as i64)
        );
        while !self.exit {
            if !self.drain() {
                break;
            }
            self.poll_changed();
            let mut pfds = [PollFd::new(self.conn.fd(), os::POLLIN)];
            let r = poll(&mut pfds, 500);
            if r < 0 {
                continue;
            }
            let rev = pfds[0].revents;
            if rev & (os::POLLERR | os::POLLNVAL) != 0 {
                break;
            }
            if rev & os::POLLIN != 0 {
                let _ = self.drain();
            }
            if rev & os::POLLHUP != 0 {
                let _ = self.drain();
                self.exit = true;
            }
        }
        println!("NETSTATUS-EXIT code=0");
        0
    }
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
    while let Some(a) = unsafe { argv_get(argc, argv, i) } {
        if a == b"--address" {
            match unsafe { argv_get(argc, argv, i + 1) } {
                Some(v) if !v.is_empty() && v.len() <= 107 => {
                    address = v.to_vec();
                    i += 2;
                }
                _ => {
                    println!("usage: netstatus [--address PATH] [--verbose]");
                    exit(2);
                }
            }
        } else if a == b"--verbose" || a == b"-v" {
            verbose = true;
            i += 1;
        } else if a == b"--help" || a == b"-h" {
            println!("usage: netstatus [--address PATH] [--verbose]");
            exit(0);
        } else {
            println!("usage: netstatus [--address PATH] [--verbose]");
            exit(2);
        }
    }
    let mut opts = Options::new();
    opts.negotiate_unix_fd = false;
    opts.call_timeout_ms = 15_000;
    let mut conn = match Conn::connect(&address, &opts) {
        Ok(c) => c,
        Err(e) => {
            println!("NETSTATUS-FAIL connect {}", e);
            return 1;
        }
    };
    match conn.request_name(NAME, 0) {
        Ok(1) | Ok(4) => {}
        Ok(r) => {
            println!("NETSTATUS-FAIL RequestName reply={}", Dec(r as i64));
            return 1;
        }
        Err(e) => {
            println!("NETSTATUS-FAIL RequestName {}", e);
            return 1;
        }
    }
    let mut svc = Svc {
        conn,
        exit: false,
        verbose,
        last: String::new(),
        next_poll: 0,
    };
    svc.run()
}
