//! `dbus-test-service`: activatable native service used by
//! `tests/dbus/dbus_services_test.py`.
//!
//! It is intentionally small but exercises the real broker paths: activation
//! by `.service` file, RequestName, method replies/errors, a broadcast
//! signal, a bidirectional `UNIX_FD` round trip and a clean Exit.  It is a
//! test fixture, not a shipping desktop service.
//!
//! Usage: dbus-test-service [--address PATH] [--verbose]

#![no_std]
#![no_main]

extern crate alloc;

include!("../userlib.rs");

#[path = "alloc.rs"]
mod native_alloc;
#[path = "os.rs"]
mod os;
#[path = "wire.rs"]
mod wire;
#[path = "conn.rs"]
mod conn;

use alloc::string::{String, ToString};
use alloc::vec;

use crate::conn::{Conn, ConnError, Options};
use crate::wire::{Message, Value};

const DEFAULT_ADDRESS: &[u8] = b"/run/dbus/system_bus_socket";
const NAME: &str = "org.ferrum.TestActivatable";
const PATH: &str = "/org/ferrum/Test";
const IFACE: &str = "org.ferrum.Test";
const ERR_UNKNOWN_METHOD: &str = "org.freedesktop.DBus.Error.UnknownMethod";
const ERR_UNKNOWN_INTERFACE: &str = "org.freedesktop.DBus.Error.UnknownInterface";
const ERR_INVALID_ARGS: &str = "org.freedesktop.DBus.Error.InvalidArgs";
const ERR_UNKNOWN_PROPERTY: &str = "org.freedesktop.DBus.Error.UnknownProperty";

struct Svc {
    conn: Conn,
    exit: bool,
    calls: u32,
    verbose: bool,
}

fn arg_str(argc: usize, argv: *const *const u8, i: usize) -> Option<&'static [u8]> {
    unsafe { argv_get(argc, argv, i) }
}

fn usage() -> ! {
    println!("usage: dbus-test-service [--address PATH] [--verbose]");
    exit(2)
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
        s.push_str("<node name=\"/org/ferrum/Test\">\n");
        s.push_str("<interface name=\"org.ferrum.Test\">\n");
        s.push_str("<method name=\"Echo\"><arg type=\"s\" direction=\"in\"/><arg type=\"s\" direction=\"out\"/></method>\n");
        s.push_str("<method name=\"Pid\"><arg type=\"u\" direction=\"out\"/></method>\n");
        s.push_str("<method name=\"Calls\"><arg type=\"u\" direction=\"out\"/></method>\n");
        s.push_str("<method name=\"Fail\"/>\n");
        s.push_str("<method name=\"EmitSignal\"><arg type=\"s\" direction=\"in\"/></method>\n");
        s.push_str("<method name=\"EmitArgs\"><arg type=\"s\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/></method>\n");
        s.push_str("<method name=\"FdEcho\"><arg type=\"h\" direction=\"in\"/><arg type=\"h\" direction=\"out\"/></method>\n");
        s.push_str("<method name=\"FdReply\"><arg type=\"s\" direction=\"in\"/><arg type=\"h\" direction=\"out\"/></method>\n");
        s.push_str("<method name=\"FdSignal\"><arg type=\"s\" direction=\"in\"/><arg type=\"h\" direction=\"out\"/></method>\n");
        s.push_str("<method name=\"Exit\"/>\n");
        s.push_str("<signal name=\"TestSignal\"><arg type=\"s\"/></signal>\n");
        s.push_str("<signal name=\"FdTestSignal\"><arg type=\"s\"/><arg type=\"h\"/></signal>\n");
        s.push_str("<signal name=\"Pinged\"><arg type=\"s\"/><arg type=\"s\"/></signal>\n");
        s.push_str("<property name=\"Pid\" type=\"u\" access=\"read\"/>\n");
        s.push_str("<property name=\"Calls\" type=\"u\" access=\"read\"/>\n");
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
        self.calls = self.calls.saturating_add(1);
        match (iface, member) {
            (IFACE, "Echo") => {
                let Some(text) = vals.first().and_then(Value::as_str) else {
                    self.reply_error(msg, ERR_INVALID_ARGS, "Echo(s)");
                    return;
                };
                if text.len() > 512 {
                    self.reply_error(msg, ERR_INVALID_ARGS, "Echo text too long");
                    return;
                }
                let _ = self
                    .conn
                    .reply(msg, "s", &[Value::String(text.to_string())]);
            }
            (IFACE, "Pid") => {
                let _ = self
                    .conn
                    .reply(msg, "u", &[Value::U32(getpid() as u32)]);
            }
            (IFACE, "Calls") => {
                let _ = self.conn.reply(msg, "u", &[Value::U32(self.calls)]);
            }
            (IFACE, "Fail") => {
                self.reply_error(msg, "org.ferrum.Test.Error.Boom", "requested failure");
            }
            (IFACE, "EmitSignal") => {
                let Some(text) = vals.first().and_then(Value::as_str) else {
                    self.reply_error(msg, ERR_INVALID_ARGS, "EmitSignal(s)");
                    return;
                };
                let _ = self.conn.emit(
                    PATH,
                    "org.ferrum.Policy",
                    "TestSignal",
                    "s",
                    &[Value::String(text.to_string())],
                );
                let _ = self.conn.reply(msg, "", &[]);
            }
            (IFACE, "FdEcho") => {
                let Some(Value::UnixFd(fd)) = vals.first() else {
                    self.reply_error(msg, ERR_INVALID_ARGS, "FdEcho(h)");
                    return;
                };
                let mut buf = [0u8; 256];
                let n = match os::read_all_fd(*fd, &mut buf) {
                    Ok(n) => n,
                    Err(_) => {
                        self.reply_error(msg, ERR_INVALID_ARGS, "cannot read input fd");
                        return;
                    }
                };
                for b in buf[..n].iter_mut() {
                    b.make_ascii_uppercase();
                }
                let out = match os::memfd(b"dbus-fd-echo", &buf[..n]) {
                    Ok(fd) => fd,
                    Err(_) => {
                        self.reply_error(msg, ERR_INVALID_ARGS, "cannot create reply fd");
                        return;
                    }
                };
                let _ = self.conn.reply(msg, "h", &[Value::UnixFd(out)]);
            }
            (IFACE, "EmitArgs") => {
                let (Some(a), Some(b)) = (
                    vals.first().and_then(Value::as_str),
                    vals.get(1).and_then(Value::as_str),
                ) else {
                    self.reply_error(msg, ERR_INVALID_ARGS, "EmitArgs(ss)");
                    return;
                };
                let _ = self.conn.emit(
                    PATH,
                    IFACE,
                    "Pinged",
                    "ss",
                    &[Value::String(a.to_string()), Value::String(b.to_string())],
                );
                let _ = self.conn.reply(msg, "", &[]);
            }
            (IFACE, "FdReply") => {
                // Return a descriptor embedded in a method reply: the broker
                // must carry SCM_RIGHTS from the service back to the caller.
                let Some(text) = vals.first().and_then(Value::as_str) else {
                    self.reply_error(msg, ERR_INVALID_ARGS, "FdReply(s)");
                    return;
                };
                if text.len() > 256 {
                    self.reply_error(msg, ERR_INVALID_ARGS, "FdReply text too long");
                    return;
                }
                let out = match os::memfd(b"dbus-fd-reply", text.as_bytes()) {
                    Ok(fd) => fd,
                    Err(_) => {
                        self.reply_error(msg, ERR_INVALID_ARGS, "cannot create reply fd");
                        return;
                    }
                };
                let _ = self.conn.reply(msg, "h", &[Value::UnixFd(out)]);
            }
            (IFACE, "FdSignal") => {
                // Broadcast a signal carrying a descriptor.  The broker fans
                // it out only to connections that negotiated UNIX_FD and
                // whose match rules accept the signal.
                let Some(text) = vals.first().and_then(Value::as_str) else {
                    self.reply_error(msg, ERR_INVALID_ARGS, "FdSignal(s)");
                    return;
                };
                if text.len() > 256 {
                    self.reply_error(msg, ERR_INVALID_ARGS, "FdSignal text too long");
                    return;
                }
                let out = match os::memfd(b"dbus-fd-signal", text.as_bytes()) {
                    Ok(fd) => fd,
                    Err(_) => {
                        self.reply_error(msg, ERR_INVALID_ARGS, "cannot create signal fd");
                        return;
                    }
                };
                let _ = self.conn.emit(
                    PATH,
                    IFACE,
                    "FdTestSignal",
                    "sh",
                    &[Value::String(text.to_string()), Value::UnixFd(out)],
                );
                let _ = self.conn.reply(msg, "", &[]);
            }
            (IFACE, "Exit") => {
                let _ = self.conn.reply(msg, "", &[]);
                self.exit = true;
            }
            ("org.freedesktop.DBus.Properties", "Get") => {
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
                let (sig, v) = match prop {
                    "Pid" => ("u", Value::U32(getpid() as u32)),
                    "Calls" => ("u", Value::U32(self.calls)),
                    _ => {
                        self.reply_error(msg, ERR_UNKNOWN_PROPERTY, "unknown property");
                        return;
                    }
                };
                let _ = self.conn.reply(
                    msg,
                    "v",
                    &[Value::Variant(sig.to_string(), alloc::boxed::Box::new(v))],
                );
            }
            ("org.freedesktop.DBus.Properties", "GetAll") => {
                let Some(pi) = vals.first().and_then(Value::as_str) else {
                    self.reply_error(msg, ERR_INVALID_ARGS, "Properties.GetAll(s)");
                    return;
                };
                if pi != IFACE {
                    self.reply_error(msg, ERR_UNKNOWN_INTERFACE, "unknown interface");
                    return;
                }
                let entries = vec![
                    Value::Struct(vec![
                        Value::String("Pid".to_string()),
                        Value::Variant(
                            "u".to_string(),
                            alloc::boxed::Box::new(Value::U32(getpid() as u32)),
                        ),
                    ]),
                    Value::Struct(vec![
                        Value::String("Calls".to_string()),
                        Value::Variant(
                            "u".to_string(),
                            alloc::boxed::Box::new(Value::U32(self.calls)),
                        ),
                    ]),
                ];
                let _ = self.conn.reply(msg, "a{sv}", &[Value::Array(entries)]);
            }
            ("org.freedesktop.DBus.Properties", "Set") => {
                self.reply_error(
                    msg,
                    "org.freedesktop.DBus.Error.PropertyReadOnly",
                    "test-service properties are read-only",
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
                    println!("DBUS-TEST-SERVICE-FAIL recv {}", e);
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
        println!(
            "DBUS-TEST-SERVICE-READY name={} unique={} pid={}",
            NAME,
            self.conn.unique_name(),
            Dec(getpid() as i64)
        );
        while !self.exit {
            if !self.drain() {
                break;
            }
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
                // The bus closed after draining whatever was pending.
                let _ = self.drain();
                self.exit = true;
            }
        }
        println!("DBUS-TEST-SERVICE-EXIT code=0");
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
    let mut opts = Options::new();
    opts.negotiate_unix_fd = true;
    opts.call_timeout_ms = 15_000;
    let mut conn = match Conn::connect(&address, &opts) {
        Ok(c) => c,
        Err(e) => {
            println!("DBUS-TEST-SERVICE-FAIL connect {}", e);
            return 1;
        }
    };
    match conn.request_name(NAME, 0) {
        Ok(1) | Ok(4) => {}
        Ok(r) => {
            println!("DBUS-TEST-SERVICE-FAIL RequestName reply={}", Dec(r as i64));
            return 1;
        }
        Err(e) => {
            println!("DBUS-TEST-SERVICE-FAIL RequestName {}", e);
            return 1;
        }
    }
    let mut svc = Svc {
        conn,
        exit: false,
        calls: 0,
        verbose,
    };
    svc.run()
}
