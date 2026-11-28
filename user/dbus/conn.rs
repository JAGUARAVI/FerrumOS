//! Native D-Bus client connection: auth, framing, calls, replies, signals.

#![allow(dead_code)]

use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use alloc::vec;
use core::fmt;

use crate::os;
use crate::wire::{self, Build, Message, Value, MAX_MESSAGE};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ConnError {
    Errno(i32),
    Wire(&'static str),
    Auth(&'static str),
    Disconnected,
    Timeout,
    Closed,
}

impl fmt::Display for ConnError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConnError::Errno(e) => write!(f, "errno {} ({})", e, os::errno_name(*e)),
            ConnError::Wire(s) => write!(f, "wire: {}", s),
            ConnError::Auth(s) => write!(f, "auth: {}", s),
            ConnError::Disconnected => f.write_str("peer disconnected"),
            ConnError::Timeout => f.write_str("timeout"),
            ConnError::Closed => f.write_str("connection closed"),
        }
    }
}

impl From<wire::WireError> for ConnError {
    fn from(e: wire::WireError) -> Self {
        ConnError::Wire(e.text)
    }
}

impl From<i32> for ConnError {
    fn from(e: i32) -> Self {
        ConnError::Errno(e)
    }
}

pub type CResult<T> = Result<T, ConnError>;

pub struct Rx {
    buf: Vec<u8>,
    base: usize,
    pending: Vec<(usize, Vec<i32>)>,
}

impl Rx {
    pub fn new() -> Self {
        Rx {
            buf: Vec::new(),
            base: 0,
            pending: Vec::new(),
        }
    }
    pub fn push(&mut self, data: &[u8], fds: Vec<i32>) {
        if !fds.is_empty() {
            self.pending.push((self.base + self.buf.len(), fds));
        }
        self.buf.extend_from_slice(data);
    }
    pub fn clear_fds(&mut self) {
        for (_, fds) in self.pending.drain(..) {
            for fd in fds {
                os::close(fd);
            }
        }
    }
    pub fn buffered_len(&self) -> usize {
        self.buf.len()
    }
    pub fn next(&mut self) -> CResult<Option<Message>> {
        if self.buf.is_empty() {
            return Ok(None);
        }
        let parsed = match wire::parse(&self.buf) {
            Ok(p) => p,
            Err(e) => {
                self.clear_fds();
                return Err(ConnError::Wire(e.text));
            }
        };
        let (mut msg, total) = match parsed {
            Some(v) => v,
            None => {
                if self.buf.len() > MAX_MESSAGE {
                    self.clear_fds();
                    return Err(ConnError::Wire("message too large"));
                }
                return Ok(None);
            }
        };
        let mut fds: Vec<i32> = Vec::new();
        if let Some(pos) = self.pending.iter().position(|(off, _)| *off == self.base) {
            fds = self.pending.remove(pos).1;
        } else if self.pending.first().map(|(off, _)| *off < self.base).unwrap_or(false) {
            self.clear_fds();
            return Err(ConnError::Wire("descriptors not at message start"));
        }
        if msg.fd_count != fds.len() {
            for fd in fds {
                os::close(fd);
            }
            return Err(ConnError::Wire("SCM_RIGHTS count does not match body"));
        }
        msg.fds = fds;
        if msg.values().is_err() {
            return Err(ConnError::Wire("invalid UNIX_FD index or body value"));
        }
        self.buf.drain(..total);
        self.base += total;
        if self.buf.is_empty() {
            self.buf.clear();
        }
        Ok(Some(msg))
    }
}

impl Drop for Rx {
    fn drop(&mut self) {
        self.clear_fds();
    }
}

pub struct Options {
    pub negotiate_unix_fd: bool,
    pub auth_timeout_ms: u64,
    pub call_timeout_ms: u64,
}

impl Options {
    pub fn new() -> Self {
        Options {
            negotiate_unix_fd: true,
            auth_timeout_ms: 5000,
            call_timeout_ms: 10000,
        }
    }
}

impl Default for Options {
    fn default() -> Self {
        Self::new()
    }
}

pub struct Conn {
    fd: i32,
    rx: Rx,
    auth_buf: Vec<u8>,
    next_serial: u32,
    unique: String,
    machine_id: String,
    unix_fd: bool,
    queue: VecDeque<Message>,
    call_timeout_ms: u64,
}

impl Drop for Conn {
    fn drop(&mut self) {
        if self.fd >= 0 {
            os::close(self.fd);
        }
    }
}

impl Conn {
    /// Raw transport descriptor, for a privileged parent that forks a user
    /// session and must not leak its bus connection across exec.
    pub fn raw_fd(&self) -> i32 {
        self.fd
    }

    /// Connect, authenticate and send `Hello`.
    pub fn connect(path: &[u8], opts: &Options) -> CResult<Conn> {
        let fd = os::connect(path)?;
        Conn::from_fd(fd, opts)
    }

    /// Wrap an already-connected non-blocking stream descriptor.
    pub fn from_fd(fd: i32, opts: &Options) -> CResult<Conn> {
        let mut c = Conn {
            fd,
            rx: Rx::new(),
            auth_buf: Vec::new(),
            next_serial: 1,
            unique: String::new(),
            machine_id: String::new(),
            unix_fd: false,
            queue: VecDeque::new(),
            call_timeout_ms: opts.call_timeout_ms,
        };
        c.authenticate(opts)?;
        c.hello()?;
        Ok(c)
    }

    fn authenticate(&mut self, opts: &Options) -> CResult<()> {
        let deadline = os::now_ms().saturating_add(opts.auth_timeout_ms);
        let mut cmd = Vec::new();
        cmd.push(0);
        cmd.extend_from_slice(b"AUTH EXTERNAL ");
        cmd.extend_from_slice(os::hex_uid(crate::getuid()).as_bytes());
        cmd.extend_from_slice(b"\r\n");
        os::send_all(self.fd, &cmd, &[], deadline)?;
        let line = self.auth_line(deadline)?;
        if !line.starts_with(b"OK ") && line != b"OK" {
            return Err(ConnError::Auth("server rejected EXTERNAL auth"));
        }
        if let Some(guid) = line.strip_prefix(b"OK ") {
            if let Ok(s) = core::str::from_utf8(guid) {
                self.machine_id = s.to_string();
            }
        }
        if opts.negotiate_unix_fd {
            os::send_all(self.fd, b"NEGOTIATE_UNIX_FD\r\n", &[], deadline)?;
            let line = self.auth_line(deadline)?;
            if line == b"AGREE_UNIX_FD" {
                self.unix_fd = true;
            } else if !line.starts_with(b"ERROR") {
                return Err(ConnError::Auth("bad UNIX_FD negotiation response"));
            }
        }
        os::send_all(self.fd, b"BEGIN\r\n", &[], deadline)?;
        let leftover = core::mem::take(&mut self.auth_buf);
        if !leftover.is_empty() {
            self.rx.push(&leftover, Vec::new());
        }
        Ok(())
    }

    fn auth_line(&mut self, deadline: u64) -> CResult<Vec<u8>> {
        loop {
            if let Some(line) = os::take_line(&mut self.auth_buf) {
                return Ok(line);
            }
            if self.auth_buf.len() > 4096 {
                return Err(ConnError::Auth("auth line too long"));
            }
            let now = os::now_ms();
            if now >= deadline {
                return Err(ConnError::Timeout);
            }
            let rev = os::poll1(self.fd, os::POLLIN, 200)?;
            if rev & (os::POLLERR | os::POLLNVAL) != 0 {
                return Err(ConnError::Disconnected);
            }
            if rev & os::POLLIN == 0 {
                continue;
            }
            let mut buf = [0u8; 512];
            let (n, fds, _flags) = os::recv_segment(self.fd, &mut buf)?;
            for fd in fds {
                os::close(fd);
            }
            if n == 0 {
                return Err(ConnError::Disconnected);
            }
            self.auth_buf.extend_from_slice(&buf[..n]);
        }
    }

    fn hello(&mut self) -> CResult<()> {
        let reply = self.call(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "Hello",
            "",
            &[],
        )?;
        if reply.kind != wire::TYPE_RETURN {
            return Err(ConnError::Auth("Hello failed"));
        }
        let vals = reply.values()?;
        if vals.len() != 1 {
            return Err(ConnError::Auth("Hello reply shape"));
        }
        let name = vals[0]
            .as_str()
            .ok_or(ConnError::Auth("Hello reply is not a string"))?;
        if !name.starts_with(':') {
            return Err(ConnError::Auth("Hello reply is not a unique name"));
        }
        self.unique = name.to_string();
        Ok(())
    }

    pub fn fd(&self) -> i32 {
        self.fd
    }
    pub fn unique_name(&self) -> &str {
        &self.unique
    }
    pub fn machine_id(&self) -> &str {
        &self.machine_id
    }
    pub fn unix_fd_negotiated(&self) -> bool {
        self.unix_fd
    }
    pub fn set_unix_fd(&mut self, on: bool) {
        self.unix_fd = on;
    }

    fn serial(&mut self) -> u32 {
        let s = self.next_serial;
        self.next_serial = self.next_serial.wrapping_add(1);
        if self.next_serial == 0 {
            self.next_serial = 1;
        }
        s
    }

    fn send_built(&mut self, data: &[u8], fds: &[i32]) -> CResult<()> {
        let deadline = os::now_ms().saturating_add(self.call_timeout_ms);
        os::send_all(self.fd, data, fds, deadline)?;
        Ok(())
    }

    /// Send a method call and wait for its reply.  Signals and unrelated
    /// incoming messages are queued for `recv`.
    pub fn call(
        &mut self,
        dest: &str,
        path: &str,
        iface: &str,
        member: &str,
        sig: &str,
        values: &[Value],
    ) -> CResult<Message> {
        let (body, fds) = wire::marshal(sig, values)?;
        let serial = self.serial();
        let data = wire::build(&Build {
            kind: wire::TYPE_CALL,
            flags: 0,
            serial,
            path: Some(path),
            interface: Some(iface),
            member: Some(member),
            error_name: None,
            reply_serial: None,
            destination: Some(dest),
            sender: None,
            signature: sig,
            body: &body,
            fd_count: fds.len(),
        })?;
        if !fds.is_empty() && !self.unix_fd {
            return Err(ConnError::Auth("UNIX_FD not negotiated"));
        }
        self.send_built(&data, &fds)?;
        for fd in fds {
            os::close(fd);
        }
        if let Some(msg) = self.queue.iter().position(|m| {
            (m.kind == wire::TYPE_RETURN || m.kind == wire::TYPE_ERROR)
                && m.reply_serial == Some(serial)
        }) {
            return Ok(self.queue.remove(msg).unwrap());
        }
        let deadline = os::now_ms().saturating_add(self.call_timeout_ms);
        loop {
            let Some(msg) = self.recv_until(deadline)? else {
                return Err(ConnError::Timeout);
            };
            if (msg.kind == wire::TYPE_RETURN || msg.kind == wire::TYPE_ERROR)
                && msg.reply_serial == Some(serial)
            {
                return Ok(msg);
            }
            self.queue.push_back(msg);
            while self.queue.len() > 64 {
                self.queue.pop_front();
            }
        }
    }

    /// Send a method call without waiting for the reply.  Returns the serial;
    /// use `recv` to obtain the eventual METHOD_RETURN/METHOD_ERROR.
    pub fn send_call_only(
        &mut self,
        dest: &str,
        path: &str,
        iface: &str,
        member: &str,
        sig: &str,
        values: &[Value],
    ) -> CResult<u32> {
        let (body, fds) = wire::marshal(sig, values)?;
        let serial = self.serial();
        let data = wire::build(&Build {
            kind: wire::TYPE_CALL,
            flags: 0,
            serial,
            path: Some(path),
            interface: Some(iface),
            member: Some(member),
            error_name: None,
            reply_serial: None,
            destination: Some(dest),
            sender: None,
            signature: sig,
            body: &body,
            fd_count: fds.len(),
        })?;
        if !fds.is_empty() && !self.unix_fd {
            return Err(ConnError::Auth("UNIX_FD not negotiated"));
        }
        self.send_built(&data, &fds)?;
        for fd in fds {
            os::close(fd);
        }
        Ok(serial)
    }

    /// Fire-and-forget method call (sets NO_REPLY).
    pub fn send_no_reply(
        &mut self,
        dest: &str,
        path: &str,
        iface: &str,
        member: &str,
        sig: &str,
        values: &[Value],
    ) -> CResult<()> {
        let (body, fds) = wire::marshal(sig, values)?;
        let serial = self.serial();
        let data = wire::build(&Build {
            kind: wire::TYPE_CALL,
            flags: wire::FLAG_NO_REPLY,
            serial,
            path: Some(path),
            interface: Some(iface),
            member: Some(member),
            error_name: None,
            reply_serial: None,
            destination: Some(dest),
            sender: None,
            signature: sig,
            body: &body,
            fd_count: fds.len(),
        })?;
        self.send_built(&data, &fds)?;
        for fd in fds {
            os::close(fd);
        }
        Ok(())
    }

    pub fn emit(
        &mut self,
        path: &str,
        iface: &str,
        member: &str,
        sig: &str,
        values: &[Value],
    ) -> CResult<()> {
        let (body, fds) = wire::marshal(sig, values)?;
        let serial = self.serial();
        let data = wire::build(&Build {
            kind: wire::TYPE_SIGNAL,
            flags: 0,
            serial,
            path: Some(path),
            interface: Some(iface),
            member: Some(member),
            error_name: None,
            reply_serial: None,
            destination: None,
            sender: None,
            signature: sig,
            body: &body,
            fd_count: fds.len(),
        })?;
        self.send_built(&data, &fds)?;
        for fd in fds {
            os::close(fd);
        }
        Ok(())
    }

    pub fn reply(
        &mut self,
        call: &Message,
        sig: &str,
        values: &[Value],
    ) -> CResult<()> {
        let dest = call
            .sender
            .as_deref()
            .ok_or(ConnError::Wire("call has no sender"))?;
        let (body, fds) = wire::marshal(sig, values)?;
        let serial = self.serial();
        let data = wire::build(&Build {
            kind: wire::TYPE_RETURN,
            flags: 0,
            serial,
            path: None,
            interface: None,
            member: None,
            error_name: None,
            reply_serial: Some(call.serial),
            destination: Some(dest),
            sender: None,
            signature: sig,
            body: &body,
            fd_count: fds.len(),
        })?;
        self.send_built(&data, &fds)?;
        for fd in fds {
            os::close(fd);
        }
        Ok(())
    }

    pub fn reply_error(&mut self, call: &Message, name: &str, text: &str) -> CResult<()> {
        let dest = call
            .sender
            .as_deref()
            .ok_or(ConnError::Wire("call has no sender"))?;
        let (body, fds) = wire::marshal("s", &[Value::String(text.to_string())])?;
        let serial = self.serial();
        let data = wire::build(&Build {
            kind: wire::TYPE_ERROR,
            flags: 0,
            serial,
            path: None,
            interface: None,
            member: None,
            error_name: Some(name),
            reply_serial: Some(call.serial),
            destination: Some(dest),
            sender: None,
            signature: "s",
            body: &body,
            fd_count: fds.len(),
        })?;
        self.send_built(&data, &fds)?;
        for fd in fds {
            os::close(fd);
        }
        Ok(())
    }

    fn recv_until(&mut self, deadline: u64) -> CResult<Option<Message>> {
        loop {
            if let Some(msg) = self.rx.next()? {
                return Ok(Some(msg));
            }
            let now = os::now_ms();
            if now >= deadline {
                return Ok(None);
            }
            let wait = (deadline - now).min(200) as i64;
            let rev = os::poll1(self.fd, os::POLLIN, wait)?;
            if rev & (os::POLLERR | os::POLLNVAL) != 0 {
                return Err(ConnError::Disconnected);
            }
            if rev & os::POLLIN == 0 {
                continue;
            }
            let mut buf = [0u8; 16 * 1024];
            let (n, fds, _flags) = os::recv_segment(self.fd, &mut buf)?;
            if n == 0 {
                return Err(ConnError::Disconnected);
            }
            self.rx.push(&buf[..n], fds);
        }
    }

    /// Receive one message, using the queue first.
    pub fn recv(&mut self, timeout_ms: u64) -> CResult<Option<Message>> {
        if let Some(msg) = self.queue.pop_front() {
            return Ok(Some(msg));
        }
        let deadline = os::now_ms().saturating_add(timeout_ms);
        self.recv_until(deadline)
    }

    /// Drain any already-buffered messages without blocking.
    pub fn try_recv(&mut self) -> CResult<Option<Message>> {
        if let Some(msg) = self.queue.pop_front() {
            return Ok(Some(msg));
        }
        if let Some(msg) = self.rx.next()? {
            return Ok(Some(msg));
        }
        let rev = os::poll1(self.fd, os::POLLIN, 0)?;
        if rev & os::POLLIN == 0 {
            return Ok(None);
        }
        let mut buf = [0u8; 16 * 1024];
        let (n, fds, _flags) = os::recv_segment(self.fd, &mut buf)?;
        if n == 0 {
            return Err(ConnError::Disconnected);
        }
        self.rx.push(&buf[..n], fds);
        self.rx.next()
    }

    pub fn request_name(&mut self, name: &str, flags: u32) -> CResult<u32> {
        let reply = self.call(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "RequestName",
            "su",
            &[Value::String(name.to_string()), Value::U32(flags)],
        )?;
        if reply.kind != wire::TYPE_RETURN {
            return Err(ConnError::Wire("RequestName error"));
        }
        let vals = reply.values()?;
        vals.first()
            .and_then(Value::as_u32)
            .ok_or(ConnError::Wire("RequestName reply shape"))
    }

    pub fn release_name(&mut self, name: &str) -> CResult<u32> {
        let reply = self.call(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "ReleaseName",
            "s",
            &[Value::String(name.to_string())],
        )?;
        let vals = reply.values()?;
        vals.first()
            .and_then(Value::as_u32)
            .ok_or(ConnError::Wire("ReleaseName reply shape"))
    }

    pub fn list_names(&mut self) -> CResult<Vec<String>> {
        let reply = self.call(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "ListNames",
            "",
            &[],
        )?;
        let vals = reply.values()?;
        let arr = vals
            .first()
            .and_then(Value::as_array)
            .ok_or(ConnError::Wire("ListNames reply shape"))?;
        let mut out = Vec::new();
        for v in arr {
            if let Some(s) = v.as_str() {
                out.push(s.to_string());
            }
        }
        Ok(out)
    }

    pub fn get_name_owner(&mut self, name: &str) -> CResult<String> {
        let reply = self.call(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "GetNameOwner",
            "s",
            &[Value::String(name.to_string())],
        )?;
        if reply.kind == wire::TYPE_ERROR {
            return Err(ConnError::Wire("NameHasNoOwner"));
        }
        let vals = reply.values()?;
        vals.first()
            .and_then(Value::as_str)
            .map(|s| s.to_string())
            .ok_or(ConnError::Wire("GetNameOwner reply shape"))
    }

    pub fn name_has_owner(&mut self, name: &str) -> CResult<bool> {
        let reply = self.call(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "NameHasOwner",
            "s",
            &[Value::String(name.to_string())],
        )?;
        let vals = reply.values()?;
        vals.first()
            .and_then(Value::as_bool)
            .ok_or(ConnError::Wire("NameHasOwner reply shape"))
    }

    pub fn add_match(&mut self, rule: &str) -> CResult<()> {
        let reply = self.call(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "AddMatch",
            "s",
            &[Value::String(rule.to_string())],
        )?;
        if reply.kind != wire::TYPE_RETURN {
            return Err(ConnError::Wire("AddMatch error"));
        }
        Ok(())
    }

    pub fn remove_match(&mut self, rule: &str) -> CResult<()> {
        let reply = self.call(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "RemoveMatch",
            "s",
            &[Value::String(rule.to_string())],
        )?;
        if reply.kind != wire::TYPE_RETURN {
            return Err(ConnError::Wire("RemoveMatch error"));
        }
        Ok(())
    }

    pub fn ping(&mut self) -> CResult<()> {
        let _ = self.call(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus.Peer",
            "Ping",
            "",
            &[],
        )?;
        Ok(())
    }

    pub fn get_machine_id(&mut self) -> CResult<String> {
        let reply = self.call(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus.Peer",
            "GetMachineId",
            "",
            &[],
        )?;
        let vals = reply.values()?;
        vals.first()
            .and_then(Value::as_str)
            .map(|s| s.to_string())
            .ok_or(ConnError::Wire("GetMachineId reply shape"))
    }

    pub fn introspect(&mut self) -> CResult<String> {
        let reply = self.call(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus.Introspectable",
            "Introspect",
            "",
            &[],
        )?;
        let vals = reply.values()?;
        vals.first()
            .and_then(Value::as_str)
            .map(|s| s.to_string())
            .ok_or(ConnError::Wire("Introspect reply shape"))
    }

    pub fn disconnect(mut self) {
        let fd = self.fd;
        self.fd = -1;
        os::close(fd);
        self.rx.clear_fds();
    }
}

pub fn error_name(msg: &Message) -> &str {
    msg.error_name.as_deref().unwrap_or("")
}

pub fn error_text(msg: &Message) -> String {
    match msg.values() {
        Ok(vals) => vals
            .first()
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        Err(_) => String::from("<invalid error body>"),
    }
}

pub fn render_message(msg: &Message) -> String {
    let mut s = String::new();
    match msg.kind {
        wire::TYPE_CALL => s.push_str("call"),
        wire::TYPE_RETURN => s.push_str("return"),
        wire::TYPE_ERROR => s.push_str("error"),
        wire::TYPE_SIGNAL => s.push_str("signal"),
        _ => s.push_str("unknown"),
    }
    s.push_str(&format!(
        " serial={} sender={} dest={}",
        msg.serial,
        msg.sender.as_deref().unwrap_or("-"),
        msg.destination.as_deref().unwrap_or("-")
    ));
    if let Some(p) = &msg.path {
        s.push_str(&format!(" path={}", p));
    }
    if let Some(i) = &msg.interface {
        s.push_str(&format!(" interface={}", i));
    }
    if let Some(m) = &msg.member {
        s.push_str(&format!(" member={}", m));
    }
    if let Some(e) = &msg.error_name {
        s.push_str(&format!(" error={}", e));
    }
    if let Some(r) = msg.reply_serial {
        s.push_str(&format!(" reply_serial={}", r));
    }
    s.push_str(&format!(" sig={}", msg.signature));
    match msg.values() {
        Ok(vals) => {
            for v in vals {
                s.push_str(" | ");
                s.push_str(&wire::render_value(&v));
            }
        }
        Err(e) => s.push_str(&format!(" | <{}>", e.text)),
    }
    s
}

pub fn parse_typed_arg(arg: &str) -> CResult<(String, Value)> {
    let (ty, rest) = arg
        .split_once(':')
        .ok_or(ConnError::Wire("argument must be TYPE:VALUE"))?;
    if ty.len() != 1 {
        return Err(ConnError::Wire("argument type must be one byte"));
    }
    let c = ty.as_bytes()[0] as char;
    let v = match c {
        's' => Value::String(rest.to_string()),
        'o' => Value::ObjectPath(rest.to_string()),
        'g' => Value::Signature(rest.to_string()),
        'u' => Value::U32(
            rest.parse::<u32>()
                .map_err(|_| ConnError::Wire("bad u32 argument"))?,
        ),
        'i' => Value::I32(
            rest.parse::<i32>()
                .map_err(|_| ConnError::Wire("bad i32 argument"))?,
        ),
        'b' => match rest {
            "true" | "1" => Value::Bool(true),
            "false" | "0" => Value::Bool(false),
            _ => return Err(ConnError::Wire("bad bool argument")),
        },
        'y' => Value::Byte(
            rest.parse::<u8>()
                .map_err(|_| ConnError::Wire("bad byte argument"))?,
        ),
        'q' => Value::U16(
            rest.parse::<u16>()
                .map_err(|_| ConnError::Wire("bad u16 argument"))?,
        ),
        'n' => Value::I16(
            rest.parse::<i16>()
                .map_err(|_| ConnError::Wire("bad i16 argument"))?,
        ),
        'x' => Value::I64(
            rest.parse::<i64>()
                .map_err(|_| ConnError::Wire("bad i64 argument"))?,
        ),
        't' => Value::U64(
            rest.parse::<u64>()
                .map_err(|_| ConnError::Wire("bad u64 argument"))?,
        ),
        'd' => Value::F64(
            rest.parse::<f64>()
                .map_err(|_| ConnError::Wire("bad f64 argument"))?,
        ),
        'a' => {
            let mut items = Vec::new();
            if !rest.is_empty() {
                for part in rest.split(',') {
                    if let Some((et, ev)) = part.split_once(':') {
                        let (s, v) = parse_typed_arg(&format!("{}:{}", et, ev))?;
                        let _ = s;
                        items.push(v);
                    } else {
                        items.push(Value::String(part.to_string()));
                    }
                }
            }
            Value::Array(items)
        }
        'v' => {
            let (s, v) = parse_typed_arg(rest)?;
            Value::Variant(s, alloc::boxed::Box::new(v))
        }
        _ => return Err(ConnError::Wire("unsupported CLI argument type")),
    };
    Ok((ty.to_string(), v))
}

pub fn signature_for(values: &[Value]) -> String {
    let mut s = String::new();
    for v in values {
        s.push_str(&wire::value_signature(v));
    }
    s
}

#[allow(dead_code)]
pub fn empty_values() -> Vec<Value> {
    vec![]
}
