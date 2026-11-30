//! `settingsd`: native `org.ferrum.Settings1` service.
//!
//! This is a real bridge to the shared `user/settings_core.rs` store at
//! `/disk/etc/ferrum/settings.conf` (the same file used by `/bin/settings`
//! and the Settings GUI).  Every read re-opens and parses the store and every
//! write goes through the atomic tmp+rename path with the same validators, so
//! the service never serves a shadow copy.  A 2 s poll emits
//! `PropertiesChanged` when another writer (the CLI, GUI or a test) changes
//! the file.
//!
//! It does not apply network settings at runtime, call `SYS_NETCTL`, control
//! hostname policy, authenticate callers or provide per-user stores.  The bus
//! policy is the only access control; the shipped desktop/CLI run as root.
//!
//! Usage: settingsd [--address PATH] [--verbose]

#![no_std]
#![no_main]

extern crate alloc;

include!("../userlib.rs");
include!("../settings_core.rs");

#[path = "../dbus/alloc.rs"]
mod native_alloc;
#[path = "../dbus/os.rs"]
mod os;
#[path = "../dbus/wire.rs"]
mod wire;
#[path = "../dbus/conn.rs"]
mod conn;

use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use crate::conn::{Conn, ConnError, Options};
use crate::wire::{Message, Value};

const DEFAULT_ADDRESS: &[u8] = b"/run/dbus/system_bus_socket";
const NAME: &str = "org.ferrum.Settings1";
const PATH: &str = "/org/ferrum/Settings1";
const IFACE: &str = "org.ferrum.Settings1";
const PROPS_IFACE: &str = "org.freedesktop.DBus.Properties";
const ERR_UNKNOWN_METHOD: &str = "org.freedesktop.DBus.Error.UnknownMethod";
const ERR_UNKNOWN_INTERFACE: &str = "org.freedesktop.DBus.Error.UnknownInterface";
const ERR_INVALID_ARGS: &str = "org.freedesktop.DBus.Error.InvalidArgs";
const ERR_UNKNOWN_PROPERTY: &str = "org.freedesktop.DBus.Error.UnknownProperty";
const ERR_FAILED: &str = "org.freedesktop.DBus.Error.Failed";
const POLL_MS: i64 = 2000;

fn prop_for_key(key: &str) -> Option<&'static str> {
    Some(match key {
        "hostname" => "Hostname",
        "net.mode" => "NetworkMode",
        "net.ip" => "NetworkAddress",
        "net.prefix" => "NetworkPrefix",
        "net.gw" => "NetworkGateway",
        "net.dns" => "NetworkDns",
        "theme" => "Theme",
        "desktop.tiling" => "DesktopTiling",
        _ => return None,
    })
}

fn key_for_prop(prop: &str) -> Option<&'static str> {
    Some(match prop {
        "Hostname" => "hostname",
        "NetworkMode" => "net.mode",
        "NetworkAddress" => "net.ip",
        "NetworkPrefix" => "net.prefix",
        "NetworkGateway" => "net.gw",
        "NetworkDns" => "net.dns",
        "Theme" => "theme",
        "DesktopTiling" => "desktop.tiling",
        _ => return None,
    })
}

fn value_for(s: &Settings, key: &str) -> Option<String> {
    let mut buf = [0u8; 128];
    let n = s.get(key.as_bytes(), &mut buf)?;
    core::str::from_utf8(&buf[..n]).ok().map(|v| v.to_string())
}

fn variant_for(s: &Settings, prop: &str) -> Option<(&'static str, Value)> {
    let key = key_for_prop(prop)?;
    if key == "net.prefix" {
        return Some(("u", Value::U32(s.prefix as u32)));
    }
    if key == "desktop.tiling" {
        return Some(("b", Value::Bool(s.desktop_tiling)));
    }
    let text = value_for(s, key)?;
    Some(("s", Value::String(text)))
}

fn dict_all(s: &Settings) -> Vec<Value> {
    let mut out = Vec::new();
    for prop in [
        "Hostname",
        "NetworkMode",
        "NetworkAddress",
        "NetworkPrefix",
        "NetworkGateway",
        "NetworkDns",
        "Theme",
        "DesktopTiling",
    ] {
        if let Some((sig, v)) = variant_for(s, prop) {
            out.push(Value::Struct(vec![
                Value::String(prop.to_string()),
                Value::Variant(sig.to_string(), alloc::boxed::Box::new(v)),
            ]));
        }
    }
    out
}

struct Svc {
    conn: Conn,
    exit: bool,
    verbose: bool,
    last: Settings,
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
        s.push_str("<node name=\"/org/ferrum/Settings1\">\n");
        s.push_str("<interface name=\"org.ferrum.Settings1\">\n");
        s.push_str("<method name=\"Get\"><arg type=\"s\" direction=\"in\"/><arg type=\"s\" direction=\"out\"/></method>\n");
        s.push_str("<method name=\"GetAll\"><arg type=\"a{ss}\" direction=\"out\"/></method>\n");
        s.push_str("<method name=\"Set\"><arg type=\"s\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/></method>\n");
        s.push_str("<signal name=\"Changed\"><arg type=\"s\"/><arg type=\"s\"/></signal>\n");
        s.push_str("<property name=\"Hostname\" type=\"s\" access=\"readwrite\"/>\n");
        s.push_str("<property name=\"NetworkMode\" type=\"s\" access=\"readwrite\"/>\n");
        s.push_str("<property name=\"NetworkAddress\" type=\"s\" access=\"readwrite\"/>\n");
        s.push_str("<property name=\"NetworkPrefix\" type=\"u\" access=\"readwrite\"/>\n");
        s.push_str("<property name=\"NetworkGateway\" type=\"s\" access=\"readwrite\"/>\n");
        s.push_str("<property name=\"NetworkDns\" type=\"s\" access=\"readwrite\"/>\n");
        s.push_str("<property name=\"Theme\" type=\"s\" access=\"readwrite\"/>\n");
        s.push_str("<property name=\"DesktopTiling\" type=\"b\" access=\"readwrite\"/>\n");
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

    fn emit_changed(&mut self, key: &str, value: &str) {
        let _ = self.conn.emit(
            PATH,
            IFACE,
            "Changed",
            "ss",
            &[
                Value::String(key.to_string()),
                Value::String(value.to_string()),
            ],
        );
        if let Some(prop) = prop_for_key(key) {
            let s = load_settings().settings;
            if let Some((sig, v)) = variant_for(&s, prop) {
                let _ = self.conn.emit(
                    PATH,
                    PROPS_IFACE,
                    "PropertiesChanged",
                    "sa{sv}as",
                    &[
                        Value::String(IFACE.to_string()),
                        Value::Array(vec![Value::Struct(vec![
                            Value::String(prop.to_string()),
                            Value::Variant(sig.to_string(), alloc::boxed::Box::new(v)),
                        ])]),
                        Value::Array(Vec::new()),
                    ],
                );
            }
        }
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
            (IFACE, "Get") => {
                let Some(key) = vals.first().and_then(Value::as_str) else {
                    self.reply_error(msg, ERR_INVALID_ARGS, "Get(s key)");
                    return;
                };
                let s = load_settings().settings;
                match value_for(&s, key) {
                    Some(v) => {
                        let _ = self.conn.reply(msg, "s", &[Value::String(v)]);
                    }
                    None => self.reply_error(msg, ERR_INVALID_ARGS, "unknown settings key"),
                }
            }
            (IFACE, "GetAll") => {
                let s = load_settings().settings;
                let mut entries = Vec::new();
                for key in SETTINGS_KEYS {
                    let key_s = core::str::from_utf8(key).unwrap_or("");
                    if let Some(v) = value_for(&s, key_s) {
                        entries.push(Value::Struct(vec![
                            Value::String(key_s.to_string()),
                            Value::String(v),
                        ]));
                    }
                }
                let _ = self.conn.reply(msg, "a{ss}", &[Value::Array(entries)]);
            }
            (IFACE, "Set") => {
                let (Some(key), Some(value)) = (
                    vals.first().and_then(Value::as_str),
                    vals.get(1).and_then(Value::as_str),
                ) else {
                    self.reply_error(msg, ERR_INVALID_ARGS, "Set(s key, s value)");
                    return;
                };
                if key.len() > 64 || value.len() > 256 {
                    self.reply_error(msg, ERR_INVALID_ARGS, "key or value too long");
                    return;
                }
                let mut s = load_settings().settings;
                if !s.set(key.as_bytes(), value.as_bytes()) {
                    self.reply_error(msg, ERR_INVALID_ARGS, "invalid key or value");
                    return;
                }
                let r = save_settings(&s);
                if r < 0 {
                    let text = alloc::format!("cannot persist settings: errno {}", r);
                    self.reply_error(msg, ERR_FAILED, &text);
                    return;
                }
                let _ = self.conn.reply(msg, "", &[]);
                self.last = s;
                self.emit_changed(key, value);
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
                let s = load_settings().settings;
                match variant_for(&s, prop) {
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
                let s = load_settings().settings;
                let _ = self.conn.reply(msg, "a{sv}", &[Value::Array(dict_all(&s))]);
            }
            (PROPS_IFACE, "Set") => {
                let (Some(pi), Some(prop), Some(variant)) = (
                    vals.first().and_then(Value::as_str),
                    vals.get(1).and_then(Value::as_str),
                    vals.get(2),
                ) else {
                    self.reply_error(msg, ERR_INVALID_ARGS, "Properties.Set(ssv)");
                    return;
                };
                if pi != IFACE {
                    self.reply_error(msg, ERR_UNKNOWN_INTERFACE, "unknown interface");
                    return;
                }
                let Some(key) = key_for_prop(prop) else {
                    self.reply_error(msg, ERR_UNKNOWN_PROPERTY, "unknown property");
                    return;
                };
                let Value::Variant(_, inner) = variant else {
                    self.reply_error(msg, ERR_INVALID_ARGS, "property value is not a variant");
                    return;
                };
                let text = match (&**inner, key) {
                    (Value::String(v), "hostname") => v.clone(),
                    (Value::String(v), "net.mode") => v.clone(),
                    (Value::String(v), "net.ip") => v.clone(),
                    (Value::U32(v), "net.prefix") => alloc::format!("{}", v),
                    (Value::String(v), "net.gw") => v.clone(),
                    (Value::String(v), "net.dns") => v.clone(),
                    (Value::String(v), "theme") => v.clone(),
                    (Value::Bool(v), "desktop.tiling") => {
                        if *v { "on".to_string() } else { "off".to_string() }
                    }
                    _ => {
                        self.reply_error(
                            msg,
                            ERR_INVALID_ARGS,
                            "property type does not match the settings key",
                        );
                        return;
                    }
                };
                if text.len() > 256 {
                    self.reply_error(msg, ERR_INVALID_ARGS, "value too long");
                    return;
                }
                let mut s = load_settings().settings;
                if !s.set(key.as_bytes(), text.as_bytes()) {
                    self.reply_error(msg, ERR_INVALID_ARGS, "invalid value");
                    return;
                }
                let r = save_settings(&s);
                if r < 0 {
                    let err = alloc::format!("cannot persist settings: errno {}", r);
                    self.reply_error(msg, ERR_FAILED, &err);
                    return;
                }
                let _ = self.conn.reply(msg, "", &[]);
                self.last = s;
                self.emit_changed(key, &text);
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
        let s = load_settings().settings;
        if s.hostname_len == self.last.hostname_len
            && s.hostname[..s.hostname_len] == self.last.hostname[..self.last.hostname_len]
            && s.net_mode == self.last.net_mode
            && s.ip == self.last.ip
            && s.prefix == self.last.prefix
            && s.gw == self.last.gw
            && s.dns == self.last.dns
            && s.theme_len == self.last.theme_len
            && s.theme[..s.theme_len] == self.last.theme[..self.last.theme_len]
            && s.desktop_tiling == self.last.desktop_tiling
        {
            return;
        }
        self.last = s;
        let invalid: Vec<Value> = Vec::new();
        let _ = self.conn.emit(
            PATH,
            PROPS_IFACE,
            "PropertiesChanged",
            "sa{sv}as",
            &[
                Value::String(IFACE.to_string()),
                Value::Array(dict_all(&s)),
                Value::Array(invalid),
            ],
        );
        self.log(core::format_args!("SETTINGSD-PROPERTIES-CHANGED"));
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
                    println!("SETTINGSD-FAIL recv {}", e);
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
        self.last = load_settings().settings;
        self.next_poll = os::now_ms().saturating_add(POLL_MS as u64);
        println!(
            "SETTINGSD-READY name={} unique={} pid={}",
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
        println!("SETTINGSD-EXIT code=0");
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
                    println!("usage: settingsd [--address PATH] [--verbose]");
                    exit(2);
                }
            }
        } else if a == b"--verbose" || a == b"-v" {
            verbose = true;
            i += 1;
        } else if a == b"--help" || a == b"-h" {
            println!("usage: settingsd [--address PATH] [--verbose]");
            exit(0);
        } else {
            println!("usage: settingsd [--address PATH] [--verbose]");
            exit(2);
        }
    }
    let mut opts = Options::new();
    opts.negotiate_unix_fd = false;
    opts.call_timeout_ms = 15_000;
    let mut conn = match Conn::connect(&address, &opts) {
        Ok(c) => c,
        Err(e) => {
            println!("SETTINGSD-FAIL connect {}", e);
            return 1;
        }
    };
    match conn.request_name(NAME, 0) {
        Ok(1) | Ok(4) => {}
        Ok(r) => {
            println!("SETTINGSD-FAIL RequestName reply={}", Dec(r as i64));
            return 1;
        }
        Err(e) => {
            println!("SETTINGSD-FAIL RequestName {}", e);
            return 1;
        }
    }
    let mut svc = Svc {
        conn,
        exit: false,
        verbose,
        last: Settings::defaults(),
        next_poll: 0,
    };
    svc.run()
}
