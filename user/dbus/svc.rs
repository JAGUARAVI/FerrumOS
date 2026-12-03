//! Shared object/property/method harness for native D-Bus services.
//!
//! Every FerrumOS service is a freestanding native-ABI program that owns one
//! well-known bus name and a small object tree.  Before this module each
//! service reimplemented `Peer`, `Introspectable`, `Properties.Get/GetAll/Set`
//! and `ObjectManager.GetManagedObjects`; the desktop services added in
//! `user/programs/{netmanagerd,upowerd,accountsd,polkitd,portald}.rs` share
//! this dispatcher instead.  The wire encoding and connection live in
//! `wire.rs`/`conn.rs`; this file only routes method calls to a typed handler
//! and generates introspection from the same definitions the dispatcher uses.
//!
//! Deliberate limits: one well-known name per process, exact object paths
//! (dynamic objects are fixed at startup), no implicit interface matching for
//! properties, and no Java-style annotations.  A handler that cannot perform
//! an operation must return a real D-Bus error; the harness never fabricates a
//! successful reply.

#![allow(dead_code)]

use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use core::fmt::Write as _;

use crate::conn::{Conn, ConnError, Options};
use crate::os;
use crate::wire::{self, Message, Value};
use crate::{getpid, poll, Dec, PollFd};

pub const PEER_IFACE: &str = "org.freedesktop.DBus.Peer";
pub const INTROSPECT_IFACE: &str = "org.freedesktop.DBus.Introspectable";
pub const PROPS_IFACE: &str = "org.freedesktop.DBus.Properties";
pub const OM_IFACE: &str = "org.freedesktop.DBus.ObjectManager";

pub const ERR_FAILED: &str = "org.freedesktop.DBus.Error.Failed";
pub const ERR_INVALID_ARGS: &str = "org.freedesktop.DBus.Error.InvalidArgs";
pub const ERR_UNKNOWN_METHOD: &str = "org.freedesktop.DBus.Error.UnknownMethod";
pub const ERR_UNKNOWN_INTERFACE: &str = "org.freedesktop.DBus.Error.UnknownInterface";
pub const ERR_UNKNOWN_OBJECT: &str = "org.freedesktop.DBus.Error.UnknownObject";
pub const ERR_UNKNOWN_PROPERTY: &str = "org.freedesktop.DBus.Error.UnknownProperty";
pub const ERR_PROPERTY_READ_ONLY: &str = "org.freedesktop.DBus.Error.PropertyReadOnly";
pub const ERR_NOT_SUPPORTED: &str = "org.freedesktop.DBus.Error.NotSupported";
pub const ERR_ACCESS_DENIED: &str = "org.freedesktop.DBus.Error.AccessDenied";

#[derive(Clone, Copy)]
pub struct PropDef {
    pub name: &'static str,
    pub sig: &'static str,
    pub writable: bool,
}

pub const fn prop(name: &'static str, sig: &'static str) -> PropDef {
    PropDef {
        name,
        sig,
        writable: false,
    }
}

pub const fn prop_rw(name: &'static str, sig: &'static str) -> PropDef {
    PropDef {
        name,
        sig,
        writable: true,
    }
}

#[derive(Clone, Copy)]
pub struct MethodDef {
    pub name: &'static str,
    pub in_sig: &'static str,
    pub out_sig: &'static str,
}

pub const fn method(
    name: &'static str,
    in_sig: &'static str,
    out_sig: &'static str,
) -> MethodDef {
    MethodDef {
        name,
        in_sig,
        out_sig,
    }
}

#[derive(Clone, Copy)]
pub struct SignalDef {
    pub name: &'static str,
    pub sig: &'static str,
}

pub const fn signal(name: &'static str, sig: &'static str) -> SignalDef {
    SignalDef { name, sig }
}

#[derive(Clone, Copy)]
pub struct IfaceDef {
    pub name: &'static str,
    pub props: &'static [PropDef],
    pub methods: &'static [MethodDef],
    pub signals: &'static [SignalDef],
}

/// Marker interface included in an object definition to advertise
/// `org.freedesktop.DBus.ObjectManager` on that object.  Its methods are
/// generated and dispatched by the harness, not by the service handler.
pub static OM_IFACE_DEF: IfaceDef = IfaceDef {
    name: OM_IFACE,
    props: &[],
    methods: &[],
    signals: &[],
};

#[derive(Clone)]
pub struct ObjectDef {
    pub path: String,
    pub ifaces: &'static [&'static IfaceDef],
}

impl ObjectDef {
    pub fn new(path: &str, ifaces: &'static [&'static IfaceDef]) -> ObjectDef {
        ObjectDef {
            path: path.to_string(),
            ifaces,
        }
    }
}

/// A handler implements the service-specific interfaces of one object tree.
/// Standard interfaces are dispatched before these callbacks.
pub trait Handler {
    fn get_property(
        &mut self,
        conn: &mut Conn,
        path: &str,
        iface: &str,
        name: &str,
    ) -> Option<(&'static str, Value)>;

    fn set_property(
        &mut self,
        _conn: &mut Conn,
        _path: &str,
        _iface: &str,
        _name: &str,
        _value: &Value,
    ) -> Outcome {
        Outcome::Error(ERR_PROPERTY_READ_ONLY, "property is read-only".to_string())
    }

    fn call(
        &mut self,
        conn: &mut Conn,
        msg: &Message,
        path: &str,
        iface: &str,
        member: &str,
        vals: &[Value],
    ) -> Outcome;

    /// Periodic work (property-change polling, deferred replies).  Runs before
    /// every poll wait; implementations must be bounded.
    fn tick(&mut self, _conn: &mut Conn) {}

    /// Non-method-call traffic (signals and method returns/errors).  A
    /// deferred-reply service uses this to observe an agent's response to a
    /// call it sent with `Conn::send_call_only`.
    fn message(&mut self, _conn: &mut Conn, _msg: &Message) {}

    /// A service may stop itself after a protocol request (for example a
    /// private Quit control method).  The harness still exits cleanly when the
    /// bus closes the connection.
    fn done(&self) -> bool {
        false
    }
}

pub enum Outcome {
    /// Reply with the given signature and values.
    Reply(&'static str, Vec<Value>),
    /// Reply with a D-Bus error.
    Error(&'static str, String),
    /// The handler will send the reply later (for example after an
    /// authentication agent responds).  The harness leaves the call open.
    Deferred,
    /// The handler already replied on the connection.
    NoReply,
}

pub struct Service {
    pub conn: Conn,
    pub name: String,
    pub objects: Vec<ObjectDef>,
    pub tag: &'static str,
    pub verbose: bool,
    exit: bool,
}

impl Service {
    /// Connect to `address`, authenticate and request `name`.  The caller
    /// supplies the object tree before `run`.
    pub fn connect(
        address: &[u8],
        name: &str,
        tag: &'static str,
        objects: Vec<ObjectDef>,
        verbose: bool,
    ) -> Result<Service, String> {
        let mut opts = Options::new();
        opts.negotiate_unix_fd = false;
        opts.call_timeout_ms = 15_000;
        let mut conn = Conn::connect(address, &opts).map_err(|e| format!("connect: {}", e))?;
        match conn.request_name(name, 0) {
            Ok(1) | Ok(4) => {}
            Ok(r) => return Err(format!("RequestName reply {}", r)),
            Err(e) => return Err(format!("RequestName: {}", e)),
        }
        Ok(Service {
            conn,
            name: name.to_string(),
            objects,
            tag,
            verbose,
            exit: false,
        })
    }

    pub fn run<H: Handler>(&mut self, h: &mut H) -> i32 {
        println!(
            "{}-READY name={} unique={} pid={}",
            self.tag,
            self.name,
            self.conn.unique_name(),
            Dec(getpid() as i64)
        );
        let mut next_liveness = os::now_ms().saturating_add(2000);
        while !self.exit && !h.done() {
            if !self.drain(h) {
                break;
            }
            if self.exit || h.done() {
                break;
            }
            h.tick(&mut self.conn);
            if self.exit || h.done() {
                break;
            }
            // The broker closes every client socket on shutdown.  Poll HUP is
            // normally enough, but a missed wakeup on a multi-client AF_UNIX
            // close would leave a service alive on a dead bus.  A bounded
            // ownership probe detects that case and also notices a replaced
            // name.
            let now = os::now_ms();
            if now >= next_liveness {
                next_liveness = now.saturating_add(2000);
                match self.conn.name_has_owner(&self.name) {
                    Ok(true) => {}
                    Ok(false) => {
                        println!("{}-LIVENESS-LOST name={}", self.tag, self.name);
                        self.exit = true;
                        break;
                    }
                    Err(_) => {
                        println!("{}-LIVENESS-LOST name={}", self.tag, self.name);
                        self.exit = true;
                        break;
                    }
                }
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
                if !self.drain(h) {
                    break;
                }
            }
            if rev & os::POLLHUP != 0 {
                let _ = self.drain(h);
                break;
            }
        }
        println!("{}-EXIT code=0", self.tag);
        0
    }

    fn drain<H: Handler>(&mut self, h: &mut H) -> bool {
        loop {
            match self.conn.try_recv() {
                Ok(Some(msg)) => self.handle(h, &msg),
                Ok(None) => return true,
                Err(ConnError::Disconnected) | Err(ConnError::Closed) => {
                    self.exit = true;
                    return false;
                }
                Err(e) => {
                    println!("{}-FAIL recv {}", self.tag, e);
                    self.exit = true;
                    return false;
                }
            }
            if self.exit || h.done() {
                return false;
            }
        }
    }

    fn object_index(&self, path: &str) -> Option<usize> {
        self.objects.iter().position(|o| o.path == path)
    }

    fn has_iface(&self, idx: usize, iface: &str) -> bool {
        self.objects
            .get(idx)
            .map(|o| o.ifaces.iter().any(|i| i.name == iface))
            .unwrap_or(false)
    }

    fn has_children(&self, path: &str) -> bool {
        let prefix = if path.ends_with('/') {
            path.to_string()
        } else {
            format!("{}/", path)
        };
        self.objects.iter().any(|o| {
            o.path.len() > prefix.len()
                && o.path.starts_with(&prefix)
                && !o.path[prefix.len()..].contains('/')
        })
    }

    fn child_names(&self, path: &str) -> Vec<String> {
        let prefix = if path.ends_with('/') {
            path.to_string()
        } else {
            format!("{}/", path)
        };
        let mut out: Vec<String> = Vec::new();
        for o in &self.objects {
            if o.path.len() <= prefix.len() || !o.path.starts_with(&prefix) {
                continue;
            }
            let tail = &o.path[prefix.len()..];
            let name = match tail.find('/') {
                Some(0) | None if tail.is_empty() => continue,
                Some(n) => &tail[..n],
                None => tail,
            };
            if !name.is_empty() && !out.iter().any(|x| x == name) {
                out.push(name.to_string());
            }
        }
        out
    }

    fn reply(&mut self, msg: &Message, sig: &str, vals: &[Value]) {
        if !msg.wants_reply() {
            return;
        }
        if let Err(e) = self.conn.reply(msg, sig, vals) {
            println!("{}-FAIL reply {}", self.tag, e);
            self.exit = true;
        }
    }

    fn reply_error(&mut self, msg: &Message, name: &str, text: &str) {
        if !msg.wants_reply() {
            return;
        }
        if self.verbose {
            println!(
                "{}-ERROR member={} name={} text={}",
                self.tag,
                msg.member.as_deref().unwrap_or("-"),
                name,
                text
            );
        }
        if let Err(e) = self.conn.reply_error(msg, name, text) {
            println!("{}-FAIL error-reply {}", self.tag, e);
            self.exit = true;
        }
    }

    fn handle<H: Handler>(&mut self, h: &mut H, msg: &Message) {
        if msg.kind != wire::TYPE_CALL {
            h.message(&mut self.conn, msg);
            return;
        }
        let path = msg.path.as_deref().unwrap_or("");
        let iface = msg.interface.as_deref().unwrap_or("");
        let member = msg.member.as_deref().unwrap_or("");
        let vals = match msg.values() {
            Ok(v) => v,
            Err(e) => {
                self.reply_error(msg, ERR_INVALID_ARGS, e.text);
                return;
            }
        };
        if self.verbose {
            println!(
                "{}-CALL path={} iface={} member={}",
                self.tag, path, iface, member
            );
        }
        let exact = self.object_index(path);

        if iface == PEER_IFACE {
            match member {
                "Ping" => self.reply(msg, "", &[]),
                "GetMachineId" => {
                    let id = self.conn.machine_id().to_string();
                    self.reply(msg, "s", &[Value::String(id)]);
                }
                _ => self.reply_error(msg, ERR_UNKNOWN_METHOD, "unknown Peer method"),
            }
            return;
        }
        if iface == INTROSPECT_IFACE {
            if member != "Introspect" {
                self.reply_error(msg, ERR_UNKNOWN_METHOD, "unknown Introspectable method");
                return;
            }
            if exact.is_some() || self.has_children(path) {
                let xml = self.node_xml(path, exact);
                self.reply(msg, "s", &[Value::String(xml)]);
            } else {
                self.reply_error(msg, ERR_UNKNOWN_OBJECT, "unknown object");
            }
            return;
        }
        if iface == PROPS_IFACE {
            self.handle_properties(h, msg, exact, member, &vals);
            return;
        }
        if iface == OM_IFACE {
            if member != "GetManagedObjects" {
                self.reply_error(msg, ERR_UNKNOWN_METHOD, "unknown ObjectManager method");
                return;
            }
            if exact.map(|i| self.has_iface(i, OM_IFACE)).unwrap_or(false) {
                let out = self.managed_objects(h);
                self.reply(msg, "a{oa{sa{sv}}}", &[out]);
            } else {
                self.reply_error(msg, ERR_UNKNOWN_OBJECT, "object has no ObjectManager");
            }
            return;
        }

        let Some(idx) = exact else {
            self.reply_error(msg, ERR_UNKNOWN_OBJECT, "unknown object");
            return;
        };
        if iface.is_empty() {
            // Interface-less calls are legal.  Only dispatch when exactly one
            // service interface on this object defines the member.
            let mut found: Option<&'static str> = None;
            let mut ambiguous = false;
            for idef in self.objects[idx].ifaces {
                if idef.methods.iter().any(|m| m.name == member) {
                    if found.is_some() {
                        ambiguous = true;
                    } else {
                        found = Some(idef.name);
                    }
                }
            }
            match found {
                Some(name) if !ambiguous => {
                    let p = self.objects[idx].path.clone();
                    self.dispatch(h, msg, &p, name, member, &vals);
                }
                _ => self.reply_error(msg, ERR_UNKNOWN_METHOD, "ambiguous or unknown method"),
            }
            return;
        }
        if !self.has_iface(idx, iface) {
            self.reply_error(msg, ERR_UNKNOWN_INTERFACE, "unknown interface");
            return;
        }
        let p = self.objects[idx].path.clone();
        self.dispatch(h, msg, &p, iface, member, &vals);
    }

    fn dispatch<H: Handler>(
        &mut self,
        h: &mut H,
        msg: &Message,
        path: &str,
        iface: &str,
        member: &str,
        vals: &[Value],
    ) {
        match h.call(&mut self.conn, msg, path, iface, member, vals) {
            Outcome::Reply(sig, out) => self.reply(msg, sig, &out),
            Outcome::Error(name, text) => self.reply_error(msg, name, &text),
            Outcome::Deferred | Outcome::NoReply => {}
        }
    }

    fn handle_properties<H: Handler>(
        &mut self,
        h: &mut H,
        msg: &Message,
        exact: Option<usize>,
        member: &str,
        vals: &[Value],
    ) {
        let Some(idx) = exact else {
            self.reply_error(msg, ERR_UNKNOWN_OBJECT, "unknown object");
            return;
        };
        let path = self.objects[idx].path.clone();
        match member {
            "Get" => {
                if vals.len() != 2 {
                    self.reply_error(msg, ERR_INVALID_ARGS, "Properties.Get(ss)");
                    return;
                }
                let (Some(iface), Some(name)) = (vals[0].as_str(), vals[1].as_str()) else {
                    self.reply_error(msg, ERR_INVALID_ARGS, "Get arguments must be strings");
                    return;
                };
                if !self.has_iface(idx, iface) {
                    self.reply_error(msg, ERR_UNKNOWN_INTERFACE, "unknown interface");
                    return;
                }
                match h.get_property(&mut self.conn, &path, iface, name) {
                    Some((sig, value)) => self.reply(
                        msg,
                        "v",
                        &[Value::Variant(sig.to_string(), Box::new(value))],
                    ),
                    None => self.reply_error(msg, ERR_UNKNOWN_PROPERTY, "unknown property"),
                }
            }
            "GetAll" => {
                if vals.len() != 1 {
                    self.reply_error(msg, ERR_INVALID_ARGS, "Properties.GetAll(s)");
                    return;
                }
                let Some(iface) = vals[0].as_str() else {
                    self.reply_error(msg, ERR_INVALID_ARGS, "GetAll argument must be a string");
                    return;
                };
                if !self.has_iface(idx, iface) {
                    // The spec says GetAll for an interface the object does
                    // not implement returns an empty mapping, not an error.
                    self.reply(msg, "a{sv}", &[Value::Array(Vec::new())]);
                    return;
                }
                let dict = self.all_props(h, idx, iface);
                self.reply(msg, "a{sv}", &[Value::Array(dict)]);
            }
            "Set" => {
                if vals.len() != 3 {
                    self.reply_error(msg, ERR_INVALID_ARGS, "Properties.Set(ssv)");
                    return;
                }
                let (Some(iface), Some(name)) = (vals[0].as_str(), vals[1].as_str()) else {
                    self.reply_error(msg, ERR_INVALID_ARGS, "Set interface/property must be strings");
                    return;
                };
                let Value::Variant(sig, value) = &vals[2] else {
                    self.reply_error(msg, ERR_INVALID_ARGS, "Set value must be a variant");
                    return;
                };
                let Some(def) = self.property_def(idx, iface, name) else {
                    self.reply_error(msg, ERR_UNKNOWN_PROPERTY, "unknown property");
                    return;
                };
                if def.sig != sig.as_str() {
                    self.reply_error(msg, ERR_INVALID_ARGS, "property variant type mismatch");
                    return;
                }
                if !def.writable {
                    self.reply_error(msg, ERR_PROPERTY_READ_ONLY, "property is read-only");
                    return;
                }
                match h.set_property(&mut self.conn, &path, iface, name, value) {
                    Outcome::Reply(_, _) => self.reply(msg, "", &[]),
                    Outcome::Error(name, text) => self.reply_error(msg, name, &text),
                    Outcome::Deferred | Outcome::NoReply => {}
                }
            }
            _ => self.reply_error(msg, ERR_UNKNOWN_METHOD, "unknown Properties method"),
        }
    }

    fn property_def(&self, idx: usize, iface: &str, name: &str) -> Option<PropDef> {
        let obj = self.objects.get(idx)?;
        let idef = obj.ifaces.iter().find(|i| i.name == iface)?;
        idef.props.iter().copied().find(|p| p.name == name)
    }

    fn all_props<H: Handler>(&mut self, h: &mut H, idx: usize, iface: &str) -> Vec<Value> {
        let mut defs: Vec<PropDef> = Vec::new();
        if let Some(obj) = self.objects.get(idx) {
            if let Some(idef) = obj.ifaces.iter().find(|i| i.name == iface) {
                defs.extend_from_slice(idef.props);
            }
        }
        let path = self.objects[idx].path.clone();
        let mut out = Vec::new();
        for def in defs {
            if let Some((sig, value)) = h.get_property(&mut self.conn, &path, iface, def.name) {
                out.push(Value::Struct(vec![
                    Value::String(def.name.to_string()),
                    Value::Variant(sig.to_string(), Box::new(value)),
                ]));
            }
        }
        out
    }

    fn managed_objects<H: Handler>(&mut self, h: &mut H) -> Value {
        let mut objs = Vec::new();
        for idx in 0..self.objects.len() {
            let path = self.objects[idx].path.clone();
            let mut ifaces = Vec::new();
            let names: Vec<&'static str> = self.objects[idx]
                .ifaces
                .iter()
                .filter(|i| i.name != OM_IFACE)
                .map(|i| i.name)
                .collect();
            for name in names {
                let dict = self.all_props(h, idx, name);
                ifaces.push(Value::Struct(vec![
                    Value::String(name.to_string()),
                    Value::Array(dict),
                ]));
            }
            objs.push(Value::Struct(vec![
                Value::ObjectPath(path),
                Value::Array(ifaces),
            ]));
        }
        Value::Array(objs)
    }

    fn node_xml(&self, path: &str, exact: Option<usize>) -> String {
        let mut s = String::new();
        s.push_str("<!DOCTYPE node PUBLIC \"-//freedesktop//DTD D-BUS Object Introspection 1.0//EN\"\n");
        s.push_str("\"http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd\">\n");
        let _ = write!(s, "<node name=\"{}\">\n", xml_escape(path));
        if let Some(idx) = exact {
            for idef in self.objects[idx].ifaces {
                if idef.name == OM_IFACE {
                    continue;
                }
                push_iface_xml(&mut s, idef);
            }
        }
        for child in self.child_names(path) {
            let _ = write!(s, "<node name=\"{}\"/>\n", xml_escape(&child));
        }
        s.push_str("<interface name=\"org.freedesktop.DBus.Properties\">\n");
        s.push_str("<method name=\"Get\"><arg name=\"interface_name\" type=\"s\" direction=\"in\"/><arg name=\"property_name\" type=\"s\" direction=\"in\"/><arg name=\"value\" type=\"v\" direction=\"out\"/></method>\n");
        s.push_str("<method name=\"GetAll\"><arg name=\"interface_name\" type=\"s\" direction=\"in\"/><arg name=\"properties\" type=\"a{sv}\" direction=\"out\"/></method>\n");
        s.push_str("<method name=\"Set\"><arg name=\"interface_name\" type=\"s\" direction=\"in\"/><arg name=\"property_name\" type=\"s\" direction=\"in\"/><arg name=\"value\" type=\"v\" direction=\"in\"/></method>\n");
        s.push_str("<signal name=\"PropertiesChanged\"><arg name=\"interface_name\" type=\"s\"/><arg name=\"changed_properties\" type=\"a{sv}\"/><arg name=\"invalidated_properties\" type=\"as\"/></signal>\n");
        s.push_str("</interface>\n");
        s.push_str("<interface name=\"org.freedesktop.DBus.Introspectable\">\n");
        s.push_str("<method name=\"Introspect\"><arg name=\"xml_data\" type=\"s\" direction=\"out\"/></method>\n");
        s.push_str("</interface>\n");
        s.push_str("<interface name=\"org.freedesktop.DBus.Peer\">\n");
        s.push_str("<method name=\"Ping\"/>\n");
        s.push_str("<method name=\"GetMachineId\"><arg name=\"machine_uuid\" type=\"s\" direction=\"out\"/></method>\n");
        s.push_str("</interface>\n");
        if exact.map(|i| self.has_iface(i, OM_IFACE)).unwrap_or(false) {
            s.push_str("<interface name=\"org.freedesktop.DBus.ObjectManager\">\n");
            s.push_str("<method name=\"GetManagedObjects\"><arg name=\"objects_interfaces_and_properties\" type=\"a{oa{sa{sv}}}\" direction=\"out\"/></method>\n");
            s.push_str("</interface>\n");
        }
        s.push_str("</node>\n");
        s
    }
}

fn push_iface_xml(s: &mut String, idef: &IfaceDef) {
    let _ = write!(s, "<interface name=\"{}\">\n", idef.name);
    for m in idef.methods {
        let _ = write!(s, "<method name=\"{}\">", m.name);
        for ty in split_sig(m.in_sig) {
            let _ = write!(s, "<arg type=\"{}\" direction=\"in\"/>", ty);
        }
        for ty in split_sig(m.out_sig) {
            let _ = write!(s, "<arg type=\"{}\" direction=\"out\"/>", ty);
        }
        s.push_str("</method>\n");
    }
    for sig in idef.signals {
        let _ = write!(s, "<signal name=\"{}\">", sig.name);
        for ty in split_sig(sig.sig) {
            let _ = write!(s, "<arg type=\"{}\"/>", ty);
        }
        s.push_str("</signal>\n");
    }
    for p in idef.props {
        let _ = write!(
            s,
            "<property name=\"{}\" type=\"{}\" access=\"{}\"/>\n",
            p.name,
            p.sig,
            if p.writable { "readwrite" } else { "read" }
        );
    }
    s.push_str("</interface>\n");
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

/// Split a D-Bus signature into its top-level complete types.  The wire
/// parser already validated the signature; this is only for introspection
/// element generation.
pub fn split_sig(sig: &str) -> Vec<&str> {
    let b = sig.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < b.len() {
        let start = i;
        i = match b[i] {
            b'a' => {
                i += 1;
                if i < b.len() && b[i] == b'{' {
                    i = skip_body(b, i);
                } else {
                    i = skip_one(b, i);
                }
                i
            }
            b'(' => skip_body(b, i),
            _ => {
                i += 1;
                i
            }
        };
        if i > start {
            if let Ok(s) = core::str::from_utf8(&b[start..i]) {
                out.push(s);
            }
        }
    }
    out
}

fn skip_one(b: &[u8], mut i: usize) -> usize {
    if i >= b.len() {
        return i;
    }
    if b[i] == b'a' {
        i += 1;
        return skip_one(b, i);
    }
    if b[i] == b'(' || b[i] == b'{' {
        return skip_body(b, i);
    }
    i + 1
}

fn skip_body(b: &[u8], start: usize) -> usize {
    let open = b[start];
    let close = if open == b'(' { b')' } else { b'}' };
    let mut depth = 0usize;
    let mut i = start;
    while i < b.len() {
        if b[i] == open {
            depth += 1;
        } else if b[i] == close {
            depth -= 1;
            if depth == 0 {
                return i + 1;
            }
        }
        i += 1;
    }
    b.len()
}

/// Emit a real `PropertiesChanged` signal.
pub fn emit_props(
    conn: &mut Conn,
    path: &str,
    iface: &str,
    changed: Vec<(&'static str, &'static str, Value)>,
) -> Result<(), ConnError> {
    let mut dict = Vec::new();
    for (name, sig, value) in changed {
        dict.push(Value::Struct(vec![
            Value::String(name.to_string()),
            Value::Variant(sig.to_string(), Box::new(value)),
        ]));
    }
    if dict.is_empty() {
        return Ok(());
    }
    conn.emit(
        path,
        PROPS_IFACE,
        "PropertiesChanged",
        "sa{sv}as",
        &[
            Value::String(iface.to_string()),
            Value::Array(dict),
            Value::Array(Vec::new()),
        ],
    )
}

/// Caller uid from the bus driver's live peer credentials.  The broker checks
/// the claimed EXTERNAL uid against the kernel `SYS_PEERCRED` identity at
/// accept time, so this is the kernel-backed uid, not a client-supplied value.
pub fn caller_uid(conn: &mut Conn, sender: &str) -> Result<u32, String> {
    let reply = conn
        .call(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "GetConnectionUnixUser",
            "s",
            &[Value::String(sender.to_string())],
        )
        .map_err(|e| format!("GetConnectionUnixUser: {}", e))?;
    if reply.kind != wire::TYPE_RETURN {
        return Err("GetConnectionUnixUser failed".to_string());
    }
    reply
        .values()
        .ok()
        .and_then(|v| v.first().and_then(Value::as_u32))
        .ok_or_else(|| "GetConnectionUnixUser reply shape".to_string())
}

pub fn caller_uid_of(conn: &mut Conn, msg: &Message) -> Result<u32, String> {
    let sender = msg
        .sender
        .as_deref()
        .ok_or_else(|| "call has no sender".to_string())?;
    caller_uid(conn, sender)
}

/// Parse a decimal u32 without sign; used for pid/uid fields.
pub fn parse_u32(s: &str) -> Option<u32> {
    if s.is_empty() || s.len() > 10 {
        return None;
    }
    let mut v: u32 = 0;
    for c in s.bytes() {
        if !c.is_ascii_digit() {
            return None;
        }
        v = v.checked_mul(10)?.checked_add((c - b'0') as u32)?;
    }
    Some(v)
}

/// Read a bounded text file, returning `None` for a missing/unreadable file.
pub fn read_text(path: &[u8], max: usize) -> Option<String> {
    let data = os::read_file(path, max).ok()?;
    String::from_utf8(data).ok()
}

/// Atomic tmp+rename write used by the writable FFS2 account/settings stores.
/// The native ABI has no fsync, so this is atomic against a crash that leaves
/// the old name, not power-loss durable.
pub fn write_atomic(path: &[u8], tmp: &[u8], data: &[u8], mode: u32) -> bool {
    if crate::write_file(tmp, data) < 0 {
        return false;
    }
    let _ = crate::chmod(tmp, mode);
    if crate::rename(tmp, path) < 0 {
        let _ = crate::unlink(tmp);
        return false;
    }
    true
}

// ---------------------------------------------------------------------------
// /etc/passwd and /etc/group readers (live FFS2 seed first, initrd fallback)
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct PasswdEntry {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    pub gecos: String,
    pub home: String,
    pub shell: String,
}

pub fn read_passwd_entries() -> Vec<PasswdEntry> {
    let mut out: Vec<PasswdEntry> = Vec::new();
    for path in [b"/disk/etc/passwd".as_slice(), b"/etc/passwd".as_slice()] {
        let Some(text) = read_text(path, 64 * 1024) else {
            continue;
        };
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut f = line.split(':');
            let (Some(name), Some(_pw), Some(uid), Some(gid)) =
                (f.next(), f.next(), f.next(), f.next())
            else {
                continue;
            };
            let (Some(gecos), Some(home), Some(shell)) = (f.next(), f.next(), f.next()) else {
                continue;
            };
            let (Some(uid), Some(gid)) = (parse_u32(uid), parse_u32(gid)) else {
                continue;
            };
            if name.is_empty() || out.iter().any(|e| e.uid == uid || e.name == name) {
                continue;
            }
            out.push(PasswdEntry {
                name: name.to_string(),
                uid,
                gid,
                gecos: gecos.to_string(),
                home: home.to_string(),
                shell: shell.to_string(),
            });
        }
    }
    out
}

pub fn passwd_by_name(name: &str) -> Option<PasswdEntry> {
    read_passwd_entries().into_iter().find(|e| e.name == name)
}

pub fn passwd_by_uid(uid: u32) -> Option<PasswdEntry> {
    read_passwd_entries().into_iter().find(|e| e.uid == uid)
}

/// True when `user` is listed in one of the administrative groups.  Root is
/// always administrative regardless of group membership.
pub fn user_is_admin(user: &str, uid: u32) -> bool {
    if uid == 0 {
        return true;
    }
    for path in [b"/disk/etc/group".as_slice(), b"/etc/group".as_slice()] {
        let Some(text) = read_text(path, 64 * 1024) else {
            continue;
        };
        for line in text.lines() {
            let mut f = line.trim().split(':');
            let (Some(name), Some(_pw), Some(_gid), Some(members)) =
                (f.next(), f.next(), f.next(), f.next())
            else {
                continue;
            };
            if !matches!(name, "wheel" | "sudo" | "admin" | "adm") {
                continue;
            }
            if members.split(',').any(|m| m == user) {
                return true;
            }
        }
    }
    false
}

/// Rewrite one colon field of a `/disk/etc/passwd` line.  Returns false when
/// the uid is not present or the file cannot be written atomically.
pub fn update_passwd_field(uid: u32, field: usize, value: &str) -> bool {
    if value.contains(':') || value.len() > 128 {
        return false;
    }
    const PATH: &[u8] = b"/disk/etc/passwd";
    const TMP: &[u8] = b"/disk/etc/passwd.tmp";
    let Some(text) = read_text(PATH, 64 * 1024) else {
        return false;
    };
    let mut out = String::with_capacity(text.len() + 64);
    let mut found = false;
    for line in text.lines() {
        let mut parts: Vec<&str> = line.split(':').collect();
        if parts.len() >= 7 {
            if let Some(u) = parse_u32(parts[2]) {
                if u == uid {
                    if let Some(slot) = parts.get_mut(field) {
                        *slot = value;
                        found = true;
                    }
                }
            }
        }
        out.push_str(&parts.join(":"));
        out.push('\n');
    }
    if !found {
        return false;
    }
    write_atomic(PATH, TMP, out.as_bytes(), 0o644)
}

/// Real-name field from a GECOS string (the part before the first comma).
pub fn gecos_real_name(gecos: &str) -> &str {
    gecos.split(',').next().unwrap_or("")
}

/// Fixed-size text check shared by the services.
pub fn valid_text(s: &str, max: usize, allow_empty: bool) -> bool {
    if s.len() > max || (!allow_empty && s.is_empty()) {
        return false;
    }
    !s.as_bytes().contains(&0)
}
