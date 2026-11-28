//! `notifyd`: native `org.freedesktop.Notifications` service.
//!
//! Real Notify/CloseNotification/GetCapabilities/GetServerInformation,
//! NotificationClosed and ActionInvoked signals, bounded storage and timeout
//! expiry.  The service also exports `org.freedesktop.DBus.Properties`,
//! `org.freedesktop.DBus.ObjectManager` and Introspectable/Peer on
//! `/org/freedesktop/Notifications`.
//!
//! There is no graphical toast surface yet.  A desktop would call the
//! non-standard `org.ferrum.Notifications1.InvokeAction` control method when
//! the user activates an action; the emitted `ActionInvoked` signal is the
//! real standard signal, not a synthesized test message.
//!
//! Usage: notifyd [--address PATH] [--verbose]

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

use alloc::boxed::Box;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use crate::conn::{Conn, ConnError, Options};
use crate::wire::{Message, Value};

const DEFAULT_ADDRESS: &[u8] = b"/run/dbus/system_bus_socket";
const NAME: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";
const IFACE: &str = "org.freedesktop.Notifications";
const PROPS_IFACE: &str = "org.freedesktop.DBus.Properties";
const OM_IFACE: &str = "org.freedesktop.DBus.ObjectManager";
const CONTROL_IFACE: &str = "org.ferrum.Notifications1";
const ERR_UNKNOWN_METHOD: &str = "org.freedesktop.DBus.Error.UnknownMethod";
const ERR_UNKNOWN_INTERFACE: &str = "org.freedesktop.DBus.Error.UnknownInterface";
const ERR_INVALID_ARGS: &str = "org.freedesktop.DBus.Error.InvalidArgs";
const ERR_UNKNOWN_PROPERTY: &str = "org.freedesktop.DBus.Error.UnknownProperty";
const ERR_PROPERTY_READ_ONLY: &str = "org.freedesktop.DBus.Error.PropertyReadOnly";
const ERR_LIMITS: &str = "org.freedesktop.DBus.Error.LimitsExceeded";
const MAX_NOTIFICATIONS: usize = 32;
const SERVER_NAME: &str = "FerrumOS Notification Daemon";
const SERVER_VENDOR: &str = "FerrumOS";
const SERVER_VERSION: &str = "0.1";
const SPEC_VERSION: &str = "1.2";

struct Notification {
    id: u32,
    app: String,
    summary: String,
    body: String,
    actions: Vec<(String, String)>,
    expire_at: u64,
    order: u64,
}

struct Svc {
    conn: Conn,
    notes: Vec<Notification>,
    next_id: u32,
    next_order: u64,
    verbose: bool,
    exit: bool,
}

fn arg_str(argc: usize, argv: *const *const u8, i: usize) -> Option<&'static [u8]> {
    unsafe { argv_get(argc, argv, i) }
}

fn usage() -> ! {
    println!("usage: notifyd [--address PATH] [--verbose]");
    exit(2)
}

fn capabilities() -> Vec<Value> {
    vec![
        Value::String("body".to_string()),
        Value::String("actions".to_string()),
        Value::String("persistence".to_string()),
    ]
}

fn server_info() -> Value {
    Value::Struct(vec![
        Value::String(SERVER_NAME.to_string()),
        Value::String(SERVER_VENDOR.to_string()),
        Value::String(SERVER_VERSION.to_string()),
        Value::String(SPEC_VERSION.to_string()),
    ])
}

fn read_str<'a>(vals: &'a [Value], i: usize) -> Option<&'a str> {
    vals.get(i).and_then(Value::as_str)
}

impl Svc {
    fn log(&self, args: core::fmt::Arguments<'_>) {
        if self.verbose {
            crate::_print(core::format_args!("{}\n", args));
        }
    }

    fn find(&self, id: u32) -> Option<usize> {
        self.notes.iter().position(|n| n.id == id)
    }

    fn emit_closed(&mut self, id: u32, reason: u32) {
        let _ = self.conn.emit(
            PATH,
            IFACE,
            "NotificationClosed",
            "uu",
            &[Value::U32(id), Value::U32(reason)],
        );
        println!(
            "NOTIFYD-CLOSED id={} reason={}",
            Dec(id as i64),
            Dec(reason as i64)
        );
    }

    fn close_id(&mut self, id: u32, reason: u32) -> bool {
        let Some(pos) = self.find(id) else { return false };
        self.notes.remove(pos);
        self.emit_closed(id, reason);
        true
    }

    fn expire(&mut self, now: u64) {
        let mut due: Vec<u32> = Vec::new();
        for n in &self.notes {
            if n.expire_at != 0 && now >= n.expire_at {
                due.push(n.id);
            }
        }
        for id in due {
            let _ = self.close_id(id, 1);
        }
    }

    fn next_expiry(&self) -> u64 {
        let mut min = 0u64;
        for n in &self.notes {
            if n.expire_at != 0 && (min == 0 || n.expire_at < min) {
                min = n.expire_at;
            }
        }
        min
    }

    fn handle_notify(&mut self, msg: &Message) -> Result<(), conn::ConnError> {
        let vals = match msg.values() {
            Ok(v) => v,
            Err(e) => {
                self.conn.reply_error(msg, ERR_INVALID_ARGS, e.text)?;
                return Ok(());
            }
        };
        if vals.len() != 8 {
            self.conn
                .reply_error(msg, ERR_INVALID_ARGS, "Notify takes 8 arguments")?;
            return Ok(());
        }
        let Some(app) = read_str(&vals, 0) else {
            self.conn
                .reply_error(msg, ERR_INVALID_ARGS, "app_name must be a string")?;
            return Ok(());
        };
        let Some(replaces) = vals[1].as_u32() else {
            self.conn
                .reply_error(msg, ERR_INVALID_ARGS, "replaces_id must be u32")?;
            return Ok(());
        };
        let _icon = read_str(&vals, 2).unwrap_or("");
        let Some(summary) = read_str(&vals, 3) else {
            self.conn
                .reply_error(msg, ERR_INVALID_ARGS, "summary must be a string")?;
            return Ok(());
        };
        let Some(body) = read_str(&vals, 4) else {
            self.conn
                .reply_error(msg, ERR_INVALID_ARGS, "body must be a string")?;
            return Ok(());
        };
        let mut actions: Vec<(String, String)> = Vec::new();
        if let Value::Array(items) = &vals[5] {
            let mut i = 0usize;
            while i + 1 < items.len() {
                if let (Some(k), Some(label)) = (items[i].as_str(), items[i + 1].as_str()) {
                    if !k.is_empty() && actions.len() < 8 {
                        actions.push((k.to_string(), label.to_string()));
                    }
                }
                i += 2;
            }
        }
        let hints_ok = matches!(&vals[6], Value::Array(_));
        let expire_ms = match &vals[7] {
            Value::I32(v) => *v,
            _ => 0,
        };
        if !hints_ok {
            self.conn
                .reply_error(msg, ERR_INVALID_ARGS, "hints must be a{{sv}}")?;
            return Ok(());
        }
        let now = os::now_ms();
        let action_count = actions.len();
        let id = if replaces != 0 {
            if let Some(pos) = self.find(replaces) {
                let note = &mut self.notes[pos];
                note.app = app.to_string();
                note.summary = summary.to_string();
                note.body = body.to_string();
                note.actions = actions.clone();
                note.expire_at = if expire_ms > 0 {
                    now.saturating_add(expire_ms as u64)
                } else {
                    0
                };
                self.next_order = self.next_order.wrapping_add(1);
                note.order = self.next_order;
                replaces
            } else {
                0
            }
        } else {
            0
        };
        let id = if id != 0 {
            id
        } else {
            if self.notes.len() >= MAX_NOTIFICATIONS {
                self.conn
                    .reply_error(msg, ERR_LIMITS, "notification storage is full")?;
                return Ok(());
            }
            let id = self.next_id;
            self.next_id = self.next_id.wrapping_add(1);
            if self.next_id == 0 {
                self.next_id = 1;
            }
            self.next_order = self.next_order.wrapping_add(1);
            self.notes.push(Notification {
                id,
                app: app.to_string(),
                summary: summary.to_string(),
                body: body.to_string(),
                actions: actions.clone(),
                expire_at: if expire_ms > 0 {
                    now.saturating_add(expire_ms as u64)
                } else {
                    0
                },
                order: self.next_order,
            });
            id
        };
        println!(
            "NOTIFYD-NOTIFY id={} app={} summary={} body={} actions={} replaces={} expire_ms={}",
            Dec(id as i64),
            app,
            summary,
            body,
            Dec(action_count as i64),
            Dec(replaces as i64),
            Dec(expire_ms as i64)
        );
        self.conn.reply(msg, "u", &[Value::U32(id)])?;
        Ok(())
    }

    fn handle_close(&mut self, msg: &Message) -> Result<(), conn::ConnError> {
        let vals = match msg.values() {
            Ok(v) => v,
            Err(e) => {
                self.conn.reply_error(msg, ERR_INVALID_ARGS, e.text)?;
                return Ok(());
            }
        };
        let Some(id) = vals.first().and_then(Value::as_u32) else {
            self.conn
                .reply_error(msg, ERR_INVALID_ARGS, "CloseNotification(u)")?;
            return Ok(());
        };
        let existed = self.close_id(id, 3);
        println!(
            "NOTIFYD-CLOSE-REQ id={} existed={}",
            Dec(id as i64),
            if existed { 1 } else { 0 }
        );
        self.conn.reply(msg, "", &[])?;
        Ok(())
    }

    fn handle_properties(&mut self, msg: &Message) -> Result<(), conn::ConnError> {
        let member = msg.member.as_deref().unwrap_or("");
        let vals = match msg.values() {
            Ok(v) => v,
            Err(e) => {
                self.conn.reply_error(msg, ERR_INVALID_ARGS, e.text)?;
                return Ok(());
            }
        };
        if member == "Get" {
            if vals.len() != 2 {
                self.conn.reply_error(msg, ERR_INVALID_ARGS, "Get(ss)")?;
                return Ok(());
            }
            let (Some(iface), Some(prop)) = (vals[0].as_str(), vals[1].as_str()) else {
                self.conn
                    .reply_error(msg, ERR_INVALID_ARGS, "interface/property must be strings")?;
                return Ok(());
            };
            if iface != IFACE {
                self.conn
                    .reply_error(msg, ERR_UNKNOWN_PROPERTY, "unknown interface")?;
                return Ok(());
            }
            let v = match prop {
                "ServerInformation" => {
                    Value::Variant("(ssss)".to_string(), Box::new(server_info()))
                }
                "Capabilities" => Value::Variant(
                    "as".to_string(),
                    Box::new(Value::Array(capabilities())),
                ),
                _ => {
                    self.conn
                        .reply_error(msg, ERR_UNKNOWN_PROPERTY, "unknown property")?;
                    return Ok(());
                }
            };
            self.conn.reply(msg, "v", &[v])?;
            return Ok(());
        }
        if member == "GetAll" {
            if vals.len() != 1 {
                self.conn.reply_error(msg, ERR_INVALID_ARGS, "GetAll(s)")?;
                return Ok(());
            }
            let Some(iface) = vals[0].as_str() else {
                self.conn
                    .reply_error(msg, ERR_INVALID_ARGS, "interface must be a string")?;
                return Ok(());
            };
            if iface != IFACE {
                self.conn
                    .reply_error(msg, ERR_UNKNOWN_PROPERTY, "unknown interface")?;
                return Ok(());
            }
            let entries = vec![
                Value::Struct(vec![
                    Value::String("ServerInformation".to_string()),
                    Value::Variant("(ssss)".to_string(), Box::new(server_info())),
                ]),
                Value::Struct(vec![
                    Value::String("Capabilities".to_string()),
                    Value::Variant("as".to_string(), Box::new(Value::Array(capabilities()))),
                ]),
            ];
            self.conn.reply(msg, "a{sv}", &[Value::Array(entries)])?;
            return Ok(());
        }
        if member == "Set" {
            self.conn.reply_error(
                msg,
                ERR_PROPERTY_READ_ONLY,
                "notification properties are read-only",
            )?;
            return Ok(());
        }
        self.conn
            .reply_error(msg, ERR_UNKNOWN_METHOD, "unknown Properties method")?;
        Ok(())
    }

    fn handle_control(&mut self, msg: &Message) -> Result<(), conn::ConnError> {
        let member = msg.member.as_deref().unwrap_or("");
        let vals = match msg.values() {
            Ok(v) => v,
            Err(e) => {
                self.conn.reply_error(msg, ERR_INVALID_ARGS, e.text)?;
                return Ok(());
            }
        };
        match member {
            "InvokeAction" => {
                if vals.len() != 2 {
                    self.conn
                        .reply_error(msg, ERR_INVALID_ARGS, "InvokeAction(us)")?;
                    return Ok(());
                }
                let (Some(id), Some(key)) = (vals[0].as_u32(), vals[1].as_str()) else {
                    self.conn
                        .reply_error(msg, ERR_INVALID_ARGS, "InvokeAction(us)")?;
                    return Ok(());
                };
                if self.find(id).is_none() {
                    self.conn
                        .reply_error(msg, ERR_INVALID_ARGS, "no such notification")?;
                    return Ok(());
                }
                self.conn.emit(
                    PATH,
                    IFACE,
                    "ActionInvoked",
                    "us",
                    &[Value::U32(id), Value::String(key.to_string())],
                )?;
                println!(
                    "NOTIFYD-ACTION id={} key={}",
                    Dec(id as i64),
                    key
                );
                self.conn.reply(msg, "", &[])?;
            }
            "ListNotifications" => {
                let mut items: Vec<Value> = Vec::new();
                for n in &self.notes {
                    items.push(Value::Struct(vec![
                        Value::U32(n.id),
                        Value::String(n.app.clone()),
                        Value::String(n.summary.clone()),
                        Value::String(n.body.clone()),
                    ]));
                }
                self.conn.reply(msg, "a(usss)", &[Value::Array(items)])?;
            }
            "Quit" => {
                self.conn.reply(msg, "", &[])?;
                println!("NOTIFYD-EXIT reason=request");
                self.exit = true;
            }
            _ => {
                self.conn
                    .reply_error(msg, ERR_UNKNOWN_METHOD, "unknown control method")?;
            }
        }
        Ok(())
    }

    fn handle_message(&mut self, msg: &Message) -> Result<(), conn::ConnError> {
        if msg.kind != wire::TYPE_CALL {
            return Ok(());
        }
        let path = msg.path.as_deref().unwrap_or("");
        let iface = msg.interface.as_deref().unwrap_or("");
        let member = msg.member.as_deref().unwrap_or("");
        if path != PATH {
            self.conn
                .reply_error(msg, "org.freedesktop.DBus.Error.UnknownObject", "unknown object")?;
            return Ok(());
        }
        self.log(core::format_args!(
            "NOTIFYD-CALL iface={} member={}",
            iface, member
        ));
        match iface {
            "org.freedesktop.DBus.Peer" => match member {
                "Ping" => self.conn.reply(msg, "", &[])?,
                "GetMachineId" => self.conn.reply(
                    msg,
                    "s",
                    &[Value::String(self.conn.machine_id().to_string())],
                )?,
                _ => self.conn.reply_error(msg, ERR_UNKNOWN_METHOD, "unknown Peer method")?,
            },
            "org.freedesktop.DBus.Introspectable" => {
                if member == "Introspect" {
                    self.conn
                        .reply(msg, "s", &[Value::String(introspect_xml())])?;
                } else {
                    self.conn
                        .reply_error(msg, ERR_UNKNOWN_METHOD, "unknown Introspectable method")?;
                }
            }
            PROPS_IFACE => self.handle_properties(msg)?,
            OM_IFACE => {
                if member == "GetManagedObjects" {
                    self.conn
                        .reply(msg, "a{oa{sa{sv}}}", &[managed_objects()])?;
                } else {
                    self.conn
                        .reply_error(msg, ERR_UNKNOWN_METHOD, "unknown ObjectManager method")?;
                }
            }
            IFACE => match member {
                "GetCapabilities" => {
                    self.conn
                        .reply(msg, "as", &[Value::Array(capabilities())])?;
                }
                "GetServerInformation" => {
                    self.conn.reply(msg, "(ssss)", &[server_info()])?;
                }
                "Notify" => self.handle_notify(msg)?,
                "CloseNotification" => self.handle_close(msg)?,
                _ => self.conn.reply_error(
                    msg,
                    ERR_UNKNOWN_METHOD,
                    "unknown Notifications method",
                )?,
            },
            CONTROL_IFACE => self.handle_control(msg)?,
            _ => self.conn.reply_error(
                msg,
                ERR_UNKNOWN_INTERFACE,
                "unknown notification interface",
            )?,
        }
        Ok(())
    }

    /// Drain messages already queued inside `Conn` (the first activation
    /// call arrives before the RequestName reply while `Conn::call` blocks).
    fn drain_conn(&mut self) -> bool {
        loop {
            match self.conn.try_recv() {
                Ok(Some(msg)) => {
                    if let Err(e) = self.handle_message(&msg) {
                        println!("NOTIFYD-FAIL {}", e);
                        self.exit = true;
                        return false;
                    }
                }
                Ok(None) => return true,
                Err(ConnError::Disconnected) => {
                    println!("NOTIFYD-DISCONNECT");
                    self.exit = true;
                    return false;
                }
                Err(e) => {
                    println!("NOTIFYD-FAIL recv {}", e);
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
        let now = os::now_ms();
        self.expire(now);
        let next = self.next_expiry();
        let mut timeout = 200i64;
        if next != 0 {
            let wait = next.saturating_sub(now);
            if wait < timeout as u64 {
                timeout = wait as i64;
            }
        }
        let mut pfds = [PollFd::new(self.conn.fd(), os::POLLIN)];
        let r = poll(&mut pfds, timeout);
        if r < 0 {
            return;
        }
        let rev = pfds[0].revents;
        if rev & (os::POLLERR | os::POLLNVAL) != 0 {
            println!("NOTIFYD-DISCONNECT");
            self.exit = true;
            return;
        }
        if rev & (os::POLLIN | os::POLLHUP) != 0 {
            let _ = self.drain_conn();
        }
    }

    fn run(&mut self) -> i32 {
        println!(
            "NOTIFYD-READY name={} unique={} pid={} max={}",
            NAME,
            self.conn.unique_name(),
            Dec(getpid() as i64),
            Dec(MAX_NOTIFICATIONS as i64)
        );
        while !self.exit {
            self.poll_once();
        }
        println!("NOTIFYD-EXIT code=0");
        0
    }
}

fn managed_objects() -> Value {
    let props = Value::Array(vec![
        Value::Struct(vec![
            Value::String("ServerInformation".to_string()),
            Value::Variant("(ssss)".to_string(), Box::new(server_info())),
        ]),
        Value::Struct(vec![
            Value::String("Capabilities".to_string()),
            Value::Variant("as".to_string(), Box::new(Value::Array(capabilities()))),
        ]),
    ]);
    let ifaces = Value::Array(vec![Value::Struct(vec![
        Value::String(IFACE.to_string()),
        props,
    ])]);
    Value::Array(vec![Value::Struct(vec![
        Value::ObjectPath(PATH.to_string()),
        ifaces,
    ])])
}

fn introspect_xml() -> String {
    let mut s = String::new();
    s.push_str("<!DOCTYPE node PUBLIC \"-//freedesktop//DTD D-BUS Object Introspection 1.0//EN\"\n");
    s.push_str("\"http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd\">\n");
    s.push_str("<node name=\"/org/freedesktop/Notifications\">\n");
    s.push_str("<interface name=\"org.freedesktop.Notifications\">\n");
    s.push_str("<method name=\"GetCapabilities\"><arg type=\"as\" direction=\"out\"/></method>\n");
    s.push_str("<method name=\"GetServerInformation\"><arg type=\"s\" direction=\"out\"/><arg type=\"s\" direction=\"out\"/><arg type=\"s\" direction=\"out\"/><arg type=\"s\" direction=\"out\"/></method>\n");
    s.push_str("<method name=\"Notify\"><arg type=\"s\" direction=\"in\"/><arg type=\"u\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"as\" direction=\"in\"/><arg type=\"a{sv}\" direction=\"in\"/><arg type=\"i\" direction=\"in\"/><arg type=\"u\" direction=\"out\"/></method>\n");
    s.push_str("<method name=\"CloseNotification\"><arg type=\"u\" direction=\"in\"/></method>\n");
    s.push_str("<signal name=\"NotificationClosed\"><arg type=\"u\"/><arg type=\"u\"/></signal>\n");
    s.push_str("<signal name=\"ActionInvoked\"><arg type=\"u\"/><arg type=\"s\"/></signal>\n");
    s.push_str("<property name=\"ServerInformation\" type=\"(ssss)\" access=\"read\"/>\n");
    s.push_str("<property name=\"Capabilities\" type=\"as\" access=\"read\"/>\n");
    s.push_str("</interface>\n");
    s.push_str("<interface name=\"org.freedesktop.DBus.Properties\">\n");
    s.push_str("<method name=\"Get\"><arg type=\"s\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"v\" direction=\"out\"/></method>\n");
    s.push_str("<method name=\"GetAll\"><arg type=\"s\" direction=\"in\"/><arg type=\"a{sv}\" direction=\"out\"/></method>\n");
    s.push_str("<method name=\"Set\"><arg type=\"s\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"v\" direction=\"in\"/></method>\n");
    s.push_str("</interface>\n");
    s.push_str("<interface name=\"org.freedesktop.DBus.ObjectManager\">\n");
    s.push_str("<method name=\"GetManagedObjects\"><arg type=\"a{oa{sa{sv}}}\" direction=\"out\"/></method>\n");
    s.push_str("</interface>\n");
    s.push_str("<interface name=\"org.freedesktop.DBus.Introspectable\">\n");
    s.push_str("<method name=\"Introspect\"><arg type=\"s\" direction=\"out\"/></method>\n");
    s.push_str("</interface>\n");
    s.push_str("<interface name=\"org.freedesktop.DBus.Peer\">\n");
    s.push_str("<method name=\"Ping\"/>\n");
    s.push_str("<method name=\"GetMachineId\"><arg type=\"s\" direction=\"out\"/></method>\n");
    s.push_str("</interface>\n");
    s.push_str("<interface name=\"org.ferrum.Notifications1\">\n");
    s.push_str("<method name=\"InvokeAction\"><arg type=\"u\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/></method>\n");
    s.push_str("<method name=\"ListNotifications\"><arg type=\"a(usss)\" direction=\"out\"/></method>\n");
    s.push_str("<method name=\"Quit\"/>\n");
    s.push_str("</interface>\n");
    s.push_str("</node>\n");
    s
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
            println!("NOTIFYD-FAIL connect {}", e);
            return 1;
        }
    };
    match conn.request_name(NAME, 0) {
        Ok(1) | Ok(4) => {}
        Ok(r) => {
            println!("NOTIFYD-FAIL RequestName reply={}", Dec(r as i64));
            return 1;
        }
        Err(e) => {
            println!("NOTIFYD-FAIL RequestName {}", e);
            return 1;
        }
    }
    let mut svc = Svc {
        conn,
        notes: Vec::new(),
        next_id: 1,
        next_order: 0,
        verbose,
        exit: false,
    };
    svc.run()
}
