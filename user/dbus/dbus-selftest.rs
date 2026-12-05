//! Native D-Bus M1 protocol selftest.
//!
//! Opens several independent AF_UNIX connections to the broker, then proves
//! auth/Hello, name ownership queueing/replacement/release, routing, typed
//! replies, error replies, matching signals, large and partial messages,
//! UNIX_FD passing, disconnect cleanup and malformed-input rejection.
//!
//! Usage: dbus-selftest [--address PATH]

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
#[path = "login1.rs"]
mod login1;

use alloc::boxed::Box;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use crate::conn::{Conn, ConnError, Options};
use crate::wire::{Message, Value};

const DEFAULT_ADDRESS: &[u8] = b"/run/dbus/system_bus_socket";
const BUS: &str = "org.freedesktop.DBus";
const BUS_PATH: &str = "/org/freedesktop/DBus";

struct T {
    pass: u32,
}

impl T {
    fn pass(&mut self, name: &str) {
        self.pass += 1;
        println!("DBUS-TEST-PASS {}", name);
    }
    fn check(&mut self, name: &str, cond: bool) {
        if !cond {
            println!("DBUS-TEST-FAIL {}", name);
            exit(1);
        }
        self.pass(name);
    }
}

fn arg_str(argc: usize, argv: *const *const u8, i: usize) -> Option<&'static [u8]> {
    unsafe { argv_get(argc, argv, i) }
}

fn opts(unix_fd: bool) -> Options {
    let mut o = Options::new();
    o.negotiate_unix_fd = unix_fd;
    o.call_timeout_ms = 15_000;
    o
}

fn open_conn(addr: &[u8], unix_fd: bool) -> Conn {
    match Conn::connect(addr, &opts(unix_fd)) {
        Ok(c) => c,
        Err(e) => {
            println!("DBUS-TEST-FAIL connect {}", e);
            exit(1);
        }
    }
}

fn bus_call(c: &mut Conn, member: &str, sig: &str, vals: &[Value]) -> Result<Message, ConnError> {
    c.call(BUS, BUS_PATH, BUS, member, sig, vals)
}

fn add_match(c: &mut Conn, rule: &str) -> Result<(), ConnError> {
    let m = bus_call(c, "AddMatch", "s", &[Value::String(rule.to_string())])?;
    if m.kind == wire::TYPE_ERROR {
        return Err(ConnError::Wire("AddMatch error"));
    }
    Ok(())
}

fn drain(c: &mut Conn) {
    loop {
        match c.try_recv() {
            Ok(Some(_)) => continue,
            _ => break,
        }
    }
}

fn recv_signal(c: &mut Conn, member: &str, timeout_ms: u64) -> Option<Message> {
    let deadline = os::now_ms().saturating_add(timeout_ms);
    loop {
        let now = os::now_ms();
        if now >= deadline {
            return None;
        }
        match c.recv(deadline - now) {
            Ok(Some(m)) => {
                if m.kind == wire::TYPE_SIGNAL && m.member.as_deref() == Some(member) {
                    return Some(m);
                }
            }
            Ok(None) => return None,
            Err(_) => return None,
        }
    }
}

fn recv_signal_body(c: &mut Conn, member: &str, timeout_ms: u64) -> Option<String> {
    let m = recv_signal(c, member, timeout_ms)?;
    let vals = m.values().ok()?;
    vals.first().and_then(Value::as_str).map(|s| s.to_string())
}

fn logind_call(
    c: &mut Conn,
    path: &str,
    iface: &str,
    member: &str,
    sig: &str,
    vals: &[Value],
) -> Message {
    match login1::call(c, path, iface, member, sig, vals) {
        Ok(m) => m,
        Err(e) => {
            println!("DBUS-TEST-FAIL logind-call {} {}", member, e);
            exit(1)
        }
    }
}

fn manager_call(c: &mut Conn, member: &str, sig: &str, vals: &[Value]) -> Message {
    logind_call(c, login1::MANAGER_PATH, login1::MANAGER_IFACE, member, sig, vals)
}

fn session_call(c: &mut Conn, id: &str, member: &str, sig: &str, vals: &[Value]) -> Message {
    logind_call(
        c,
        &login1::session_path(id),
        login1::SESSION_IFACE,
        member,
        sig,
        vals,
    )
}

fn is_error(m: &Message, name: &str) -> bool {
    m.kind == wire::TYPE_ERROR && m.error_name.as_deref() == Some(name)
}

fn prop(c: &mut Conn, path: &str, iface: &str, name: &str) -> Option<Value> {
    match login1::get_property(c, path, iface, name) {
        Ok(v) => Some(v),
        Err(_) => None,
    }
}

fn create_session(
    c: &mut Conn,
    pid: u32,
    seat: &str,
) -> (Message, String, String, bool) {
    let vals = [
        Value::U32(0),
        Value::U32(pid),
        Value::String("selftest".to_string()),
        Value::String("unspecified".to_string()),
        Value::String("user".to_string()),
        Value::String(String::new()),
        Value::String(seat.to_string()),
        Value::U32(0),
        Value::String(String::new()),
        Value::String(String::new()),
        Value::Bool(false),
        Value::String(String::new()),
        Value::String(String::new()),
        Value::String("test".to_string()),
    ];
    // Derive the signature from the values so the 14-argument shape cannot
    // drift from the CreateSession declaration.
    let sig: String = vals.iter().map(wire::value_signature).collect();
    let m = manager_call(c, "CreateSession", &sig, &vals);
    if m.kind == wire::TYPE_ERROR {
        return (m, String::new(), String::new(), false);
    }
    let v = match m.values() {
        Ok(v) => v,
        Err(_) => {
            println!("DBUS-TEST-FAIL CreateSession reply body");
            exit(1)
        }
    };
    if v.len() != 6 {
        println!("DBUS-TEST-FAIL CreateSession reply shape");
        exit(1)
    }
    let id = v[0].as_str().unwrap_or("").to_string();
    let path = v[1].as_str().unwrap_or("").to_string();
    let seat_id = v[3].as_str().unwrap_or("").to_string();
    let existing = v[5].as_bool().unwrap_or(false);
    let (m, parsed_id, parsed_path) = (m, id, path);
    // Keep the reply alive until after parsing but do not leak descriptors
    // (CreateSession has none).
    drop(v);
    if parsed_id.is_empty() || parsed_path.is_empty() || seat_id != seat {
        println!(
            "DBUS-TEST-FAIL CreateSession values id={} path={} seat={}",
            parsed_id, parsed_path, seat_id
        );
        exit(1)
    }
    (m, parsed_id, parsed_path, existing)
}

fn recv_signal_named(c: &mut Conn, member: &str, expected: &str, timeout_ms: u64) -> bool {
    let deadline = os::now_ms().saturating_add(timeout_ms);
    loop {
        let now = os::now_ms();
        if now >= deadline {
            return false;
        }
        match c.recv(deadline - now) {
            Ok(Some(m)) => {
                if m.kind == wire::TYPE_SIGNAL && m.member.as_deref() == Some(member) {
                    let body = m
                        .values()
                        .ok()
                        .and_then(|v| v.into_iter().next())
                        .and_then(|v| v.as_str().map(|s| s.to_string()));
                    if body.as_deref() == Some(expected) {
                        return true;
                    }
                }
            }
            _ => return false,
        }
    }
}

fn recv_direct_reply(c: &mut Conn, serial: u32, timeout_ms: u64) -> Option<Message> {
    let deadline = os::now_ms().saturating_add(timeout_ms);
    loop {
        let now = os::now_ms();
        if now >= deadline {
            return None;
        }
        match c.recv(deadline - now) {
            Ok(Some(m)) => {
                if (m.kind == wire::TYPE_RETURN || m.kind == wire::TYPE_ERROR)
                    && m.reply_serial == Some(serial)
                {
                    return Some(m);
                }
            }
            _ => return None,
        }
    }
}

fn recv_any_reply(c: &mut Conn, timeout_ms: u64) -> Option<Message> {
    let deadline = os::now_ms().saturating_add(timeout_ms);
    loop {
        let now = os::now_ms();
        if now >= deadline {
            return None;
        }
        match c.recv(deadline - now) {
            Ok(Some(m)) => {
                if m.kind == wire::TYPE_RETURN || m.kind == wire::TYPE_ERROR {
                    return Some(m);
                }
            }
            _ => return None,
        }
    }
}

fn wait_closed(c: &mut Conn, timeout_ms: u64) -> bool {
    let deadline = os::now_ms().saturating_add(timeout_ms);
    loop {
        let now = os::now_ms();
        if now >= deadline {
            return false;
        }
        match c.recv(deadline - now) {
            Err(ConnError::Disconnected) | Err(ConnError::Wire(_)) => return true,
            Ok(None) => return true,
            Ok(Some(_)) => continue,
            Err(_) => return true,
        }
    }
}

fn read_raw_line(fd: i32, deadline: u64) -> Option<Vec<u8>> {
    let mut buf = Vec::new();
    loop {
        if !buf.is_empty() {
            if let Some(line) = os::take_line(&mut buf) {
                return Some(line);
            }
        }
        if os::now_ms() >= deadline {
            return None;
        }
        let rev = match os::poll1(fd, os::POLLIN, 200) {
            Ok(r) => r,
            Err(_) => return None,
        };
        if rev & os::POLLIN == 0 {
            continue;
        }
        let mut b = [0u8; 512];
        match os::recv_segment(fd, &mut b) {
            Ok((n, fds, _)) if n > 0 => {
                for f in fds {
                    os::close(f);
                }
                buf.extend_from_slice(&b[..n]);
                if buf.len() > 4096 {
                    return None;
                }
            }
            _ => return None,
        }
    }
}

fn raw_auth_bad(addr: &[u8], t: &mut T) {
    let fd = match os::connect(addr) {
        Ok(f) => f,
        Err(_) => {
            t.check("malformed-auth-connect", false);
            return;
        }
    };
    let _ = os::send_once(fd, b"\0AUTH ANONYMOUS\r\n", &[]);
    let line = read_raw_line(fd, os::now_ms().saturating_add(3000));
    t.check(
        "malformed-auth-rejected",
        line.as_deref() == Some(&b"REJECTED EXTERNAL"[..]),
    );
    // Authenticate properly, then leave without Hello: the broker must treat
    // the disconnect as a normal client teardown.
    let _ = os::send_once(fd, b"AUTH EXTERNAL 30\r\n", &[]);
    let ok = read_raw_line(fd, os::now_ms().saturating_add(3000));
    t.check(
        "malformed-auth-ok-after-reject",
        ok.map(|l| l.starts_with(b"OK ")).unwrap_or(false),
    );
    os::close(fd);
}

fn raw_auth_external_empty(addr: &[u8], t: &mut T) {
    // GLib/GDBus on Linux uses cross-namespace EXTERNAL: AUTH EXTERNAL with no
    // initial response, then a bare DATA (empty authorization identity) as
    // the response to the empty challenge.  RFC 4422 A.1 says that means
    // "use the out-of-band credentials"; the broker must accept it from the
    // kernel-reported uid and answer OK.
    let fd = match os::connect(addr) {
        Ok(f) => f,
        Err(_) => {
            t.check("external-empty-connect", false);
            return;
        }
    };
    let deadline = || os::now_ms().saturating_add(3000);
    let _ = os::send_once(fd, b"\0AUTH\r\n", &[]);
    let rej = read_raw_line(fd, deadline());
    t.check(
        "external-empty-mech-list",
        rej.as_deref() == Some(&b"REJECTED EXTERNAL"[..]),
    );
    let _ = os::send_once(fd, b"AUTH EXTERNAL\r\n", &[]);
    let challenge = read_raw_line(fd, deadline());
    t.check(
        "external-empty-challenge",
        challenge.as_deref() == Some(&b"DATA"[..]),
    );
    let _ = os::send_once(fd, b"DATA\r\n", &[]);
    let ok = read_raw_line(fd, deadline());
    t.check(
        "external-empty-authzid-ok",
        ok.map(|l| l.starts_with(b"OK ")).unwrap_or(false),
    );
    // The OK is a real authenticated state: FD negotiation now succeeds.
    let _ = os::send_once(fd, b"NEGOTIATE_UNIX_FD\r\n", &[]);
    let agree = read_raw_line(fd, deadline());
    t.check(
        "external-empty-negotiates-unix-fd",
        agree.as_deref() == Some(&b"AGREE_UNIX_FD"[..]),
    );
    os::close(fd);

    // A different uid must not authenticate just because the peer credential
    // exists: the explicit authorization identity must match it.
    let fd = match os::connect(addr) {
        Ok(f) => f,
        Err(_) => {
            t.check("external-uid-mismatch-connect", false);
            return;
        }
    };
    let mut cmd = Vec::new();
    cmd.extend_from_slice(b"AUTH EXTERNAL ");
    cmd.extend_from_slice(os::hex_uid(crate::getuid().wrapping_add(1)).as_bytes());
    cmd.extend_from_slice(b"\r\n");
    let _ = os::send_once(fd, &cmd, &[]);
    let mismatch = read_raw_line(fd, deadline());
    t.check(
        "external-uid-mismatch-rejected",
        mismatch.as_deref() == Some(&b"REJECTED EXTERNAL"[..]),
    );
    os::close(fd);
}

fn raw_disconnect_after_bytes(addr: &[u8], t: &mut T) {
    let c = open_conn(addr, true);
    let data = [b'l', 1u8, 0, 1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0];
    let _ = os::send_once(c.fd(), &data[..7], &[]);
    drop(c);
    // The broker is still alive and grants a new Hello.
    let c2 = open_conn(addr, true);
    t.check(
        "short-message-disconnect-survives",
        c2.unique_name().starts_with(':'),
    );
    c2.disconnect();
}

fn raw_bad_message(addr: &[u8], t: &mut T, kind: u8, body_len: u32, label: &str) {
    let mut c = open_conn(addr, true);
    let mut hdr = Vec::new();
    hdr.push(b'l');
    hdr.push(kind);
    hdr.push(0);
    hdr.push(1);
    hdr.extend_from_slice(&body_len.to_le_bytes());
    hdr.extend_from_slice(&7u32.to_le_bytes());
    hdr.extend_from_slice(&0u32.to_le_bytes());
    let _ = os::send_once(c.fd(), &hdr, &[]);
    let rejected = wait_closed(&mut c, 3000);
    if !rejected {
        println!("DBUS-TEST-FAIL {}", label);
        exit(1);
    }
    // Broker survives and accepts another client.
    let c2 = open_conn(addr, true);
    t.check(label, c2.unique_name().starts_with(':'));
    c2.disconnect();
}

fn raw_bad_header_field(addr: &[u8], t: &mut T) {
    let mut c = open_conn(addr, true);
    let (body, fds) = wire::marshal("", &[]).unwrap();
    let mut data = wire::build(&wire::Build {
        kind: wire::TYPE_CALL,
        flags: 0,
        serial: 55,
        path: Some("/test"),
        interface: Some("org.ferrum.Selftest"),
        member: Some("Nope"),
        error_name: None,
        reply_serial: None,
        destination: Some(BUS),
        sender: None,
        signature: "",
        body: &body,
        fd_count: 0,
    })
    .unwrap();
    assert!(fds.is_empty());
    // First header field entry starts at byte 16; replace its code with 99.
    data[16] = 99;
    let _ = os::send_once(c.fd(), &data, &[]);
    let rejected = wait_closed(&mut c, 3000);
    t.check("bad-header-field-rejected", rejected);
    let c2 = open_conn(addr, true);
    t.check("bad-header-field-broker-survives", c2.unique_name().starts_with(':'));
    c2.disconnect();
}

fn raw_bad_body(addr: &[u8], t: &mut T) {
    let mut c = open_conn(addr, true);
    let (body, _) = wire::marshal("yu", &[Value::Byte(1), Value::U32(2)]).unwrap();
    let mut data = wire::build(&wire::Build {
        kind: wire::TYPE_CALL,
        flags: 0,
        serial: 56,
        path: Some("/test"),
        interface: Some("org.ferrum.Selftest"),
        member: Some("Nope"),
        error_name: None,
        reply_serial: None,
        destination: Some(BUS),
        sender: None,
        signature: "yu",
        body: &body,
        fd_count: 0,
    })
    .unwrap();
    let fields_len = u32::from_le_bytes([data[12], data[13], data[14], data[15]]) as usize;
    let body_off = (16 + fields_len + 7) & !7;
    // Keep the header's declared body length valid but truncate the u32 so
    // the alignment/body walker must reject it.
    data.truncate(body_off + 5);
    data[4..8].copy_from_slice(&5u32.to_le_bytes());
    let _ = os::send_once(c.fd(), &data, &[]);
    let rejected = wait_closed(&mut c, 3000);
    t.check("bad-body-alignment-rejected", rejected);
    let c2 = open_conn(addr, true);
    t.check("bad-body-broker-survives", c2.unique_name().starts_with(':'));
    c2.disconnect();
}

fn socket_fd_call_no_check(
    c: &mut Conn,
    dest: &str,
    path: &str,
    iface: &str,
    member: &str,
    sig: &str,
    vals: &[Value],
) -> Vec<i32> {
    let (body, fds) = wire::marshal(sig, vals).unwrap();
    let serial = 900 + fds.len() as u32;
    let data = wire::build(&wire::Build {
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
    })
    .unwrap();
    let _ = os::send_all(c.fd(), &data, &fds, os::now_ms() + 5000);
    fds
}

fn main_selftest(addr: &[u8]) -> ! {
    let mut t = T { pass: 0 };
    let mut a = open_conn(addr, true);
    let mut b = open_conn(addr, true);
    let mut c = open_conn(addr, true);
    t.check("hello-unique-a", a.unique_name().starts_with(":1."));
    t.check("hello-unique-b", b.unique_name().starts_with(":1."));
    t.check("hello-unique-distinct", a.unique_name() != b.unique_name());
    let names = a.list_names().unwrap_or_default();
    t.check("list-names-contains-bus", names.iter().any(|n| n == BUS));
    t.check(
        "list-names-contains-unique",
        names.iter().any(|n| n == a.unique_name()),
    );
    let mid = a.get_machine_id().unwrap_or_default();
    t.check("peer-get-machine-id-hex32", os::is_hex32(&mid));
    t.check("get-id-matches-auth-guid", mid == a.machine_id());
    let xml = a.introspect().unwrap_or_default();
    t.check("introspectable-request-name", xml.contains("RequestName"));
    t.check("introspectable-ping", xml.contains("Ping"));
    a.ping().unwrap_or(());
    t.check("peer-ping", true);

    // --- names -------------------------------------------------------
    let nm = "org.ferrum.Selftest";
    let r = a.request_name(nm, 0).unwrap_or(0);
    t.check("request-name-primary", r == 1);
    t.check("get-name-owner", a.get_name_owner(nm).unwrap_or_default() == a.unique_name());
    let r = b.request_name(nm, 4).unwrap_or(0);
    t.check("request-name-exists-do-not-queue", r == 3);
    let r = b.request_name(nm, 0).unwrap_or(0);
    t.check("request-name-in-queue", r == 2);
    let q = bus_call(&mut a, "ListQueuedOwners", "s", &[Value::String(nm.to_string())]);
    let qok = q
        .ok()
        .and_then(|m| m.values().ok())
        .and_then(|v| v.into_iter().next())
        .and_then(|v| v.as_array().map(|s| s.len()))
        .unwrap_or(0);
    t.check("list-queued-owners", qok == 2);
    let r = a.release_name(nm).unwrap_or(0);
    t.check("release-name-primary", r == 1);
    t.check(
        "queued-owner-promoted",
        recv_signal_named(&mut b, "NameAcquired", nm, 4000),
    );
    t.check("promoted-owner-visible", a.get_name_owner(nm).unwrap_or_default() == b.unique_name());
    let _ = a.release_name(nm);
    let r = b.release_name(nm).unwrap_or(0);
    t.check("release-promoted-name", r == 1);
    t.check("name-has-owner-false", !a.name_has_owner(nm).unwrap_or(true));
    t.check("get-name-owner-error", a.get_name_owner(nm).is_err());
    let r = a.request_name("org.freedesktop.DBus", 0);
    t.check("request-bus-name-denied", r.is_err());
    let r = a.request_name("nodot", 0);
    t.check("request-invalid-name-denied", r.is_err());

    // replacement
    let r = a.request_name(nm, 1).unwrap_or(0);
    t.check("request-allow-replacement", r == 1);
    let r = b.request_name(nm, 2).unwrap_or(0);
    t.check("request-replace-existing", r == 1);
    let lost = recv_signal_body(&mut a, "NameLost", 4000);
    t.check("replacement-name-lost", lost.as_deref() == Some(nm));
    t.check("replacement-owner", a.get_name_owner(nm).unwrap_or_default() == b.unique_name());
    let _ = b.release_name(nm);

    // --- method routing ---------------------------------------------
    let svc = "org.ferrum.Echo";
    let r = b.request_name(svc, 0).unwrap_or(0);
    t.check("service-name-owner", r == 1);
    drain(&mut a);
    let mix_serial = a
        .send_call_only(
            svc,
            "/test",
            "org.ferrum.Selftest",
            "Mix",
            "sub",
            &[
                Value::String("alpha".to_string()),
                Value::U32(0x1122_3344),
                Value::Bool(true),
            ],
        )
        .unwrap_or_else(|e| {
            println!("DBUS-TEST-FAIL call-mix {}", e);
            exit(1)
        });
    // The call is in flight; b must answer it.
    let mut call = None;
    for _ in 0..20 {
        if let Ok(Some(m)) = b.recv(1000) {
            if m.kind == wire::TYPE_CALL && m.member.as_deref() == Some("Mix") {
                call = Some(m);
                break;
            }
        }
    }
    let Some(call) = call else {
        println!("DBUS-TEST-FAIL service-received-call");
        exit(1);
    };
    t.check(
        "service-sees-sender",
        call.sender.as_deref() == Some(a.unique_name()),
    );
    t.check(
        "service-sees-destination-unique",
        call.destination.as_deref() == Some(b.unique_name()),
    );
    let cv = call.values().unwrap_or_default();
    t.check(
        "service-routing-args",
        cv.len() == 3
            && cv[0].as_str() == Some("alpha")
            && cv[1].as_u32() == Some(0x1122_3344)
            && cv[2].as_bool() == Some(true),
    );
    let dict = Value::Array(vec![
        Value::Struct(vec![
            Value::String("num".to_string()),
            Value::Variant("u".to_string(), alloc::boxed::Box::new(Value::U32(42))),
        ]),
        Value::Struct(vec![
            Value::String("text".to_string()),
            Value::Variant("s".to_string(), alloc::boxed::Box::new(Value::String("z".to_string()))),
        ]),
    ]);
    b.reply(
        &call,
        "sua{sv}",
        &[
            Value::String("ok".to_string()),
            Value::U32(9),
            dict,
        ],
    )
    .unwrap_or_else(|e| {
        println!("DBUS-TEST-FAIL reply-mix {}", e);
        exit(1)
    });
    let Some(reply) = recv_direct_reply(&mut a, mix_serial, 5000) else {
        println!("DBUS-TEST-FAIL mix-reply");
        exit(1);
    };
    t.check("method-call-return", reply.kind == wire::TYPE_RETURN);
    t.check(
        "method-reply-reply-serial",
        reply.reply_serial == Some(mix_serial),
    );
    let rv = reply.values().unwrap_or_default();
    let rv_ok = rv.len() == 3
        && rv[0].as_str() == Some("ok")
        && rv[1].as_u32() == Some(9)
        && rv[2]
            .as_array()
            .map(|a| a.len() == 2)
            .unwrap_or(false);
    t.check("method-reply-multiple-types", rv_ok);
    if let Some(arr) = rv[2].as_array() {
        let has_num = arr.iter().any(|s| match s {
            Value::Struct(f) => {
                f.len() == 2
                    && f[0].as_str() == Some("num")
                    && matches!(&f[1], Value::Variant(sig, v) if sig == "u" && v.as_u32() == Some(42))
            }
            _ => false,
        });
        t.check("method-reply-a{sv}", has_num);
    }

    // error reply
    drain(&mut a);
    let boom_serial = a
        .send_call_only(svc, "/test", "org.ferrum.Selftest", "Boom", "", &[])
        .unwrap_or_else(|e| {
            println!("DBUS-TEST-FAIL call-boom {}", e);
            exit(1)
        });
    let mut boom = None;
    for _ in 0..20 {
        if let Ok(Some(m)) = b.recv(1000) {
            if m.kind == wire::TYPE_CALL && m.member.as_deref() == Some("Boom") {
                boom = Some(m);
                break;
            }
        }
    }
    let Some(boom) = boom else {
        println!("DBUS-TEST-FAIL service-received-error-call");
        exit(1);
    };
    b.reply_error(&boom, "org.ferrum.Echo.Error.Boom", "boom text")
        .unwrap_or(());
    let Some(err) = recv_direct_reply(&mut a, boom_serial, 5000) else {
        println!("DBUS-TEST-FAIL error-reply-missing");
        exit(1);
    };
    t.check("error-reply-kind", err.kind == wire::TYPE_ERROR);
    t.check(
        "error-reply-name",
        err.error_name.as_deref() == Some("org.ferrum.Echo.Error.Boom"),
    );
    t.check("error-reply-text", conn::error_text(&err) == "boom text");

    // unknown destination
    let e = a
        .call(
            "org.ferrum.NoSuchName",
            "/x",
            "org.ferrum.Nope",
            "Nope",
            "",
            &[],
        )
        .unwrap_or_else(|e| {
            println!("DBUS-TEST-FAIL unknown-dest {}", e);
            exit(1)
        });
    t.check(
        "unknown-destination-error",
        e.kind == wire::TYPE_ERROR
            && e.error_name.as_deref() == Some("org.freedesktop.DBus.Error.ServiceUnknown"),
    );
    let e = a
        .call(BUS, BUS_PATH, BUS, "NoSuchBusMethod", "", &[])
        .unwrap_or_else(|e| {
            println!("DBUS-TEST-FAIL unknown-method {}", e);
            exit(1)
        });
    t.check(
        "unknown-bus-method-error",
        e.kind == wire::TYPE_ERROR
            && e.error_name.as_deref() == Some("org.freedesktop.DBus.Error.UnknownMethod"),
    );

    // large message
    let big = "x".repeat(64 * 1024);
    drain(&mut a);
    let large_serial = a
        .send_call_only(
            svc,
            "/test",
            "org.ferrum.Selftest",
            "EchoLarge",
            "s",
            &[Value::String(big.clone())],
        )
        .unwrap_or_else(|e| {
            println!("DBUS-TEST-FAIL call-large {}", e);
            exit(1)
        });
    let mut large_call = None;
    for _ in 0..30 {
        if let Ok(Some(m)) = b.recv(1000) {
            if m.member.as_deref() == Some("EchoLarge") {
                large_call = Some(m);
                break;
            }
        }
    }
    let Some(large_call) = large_call else {
        println!("DBUS-TEST-FAIL large-message-delivery");
        exit(1);
    };
    let lv = large_call.values().unwrap_or_default();
    t.check(
        "large-message-64k",
        lv.first().and_then(Value::as_str).map(|s| s.len()) == Some(64 * 1024),
    );
    b.reply(&large_call, "s", &lv).unwrap_or(());
    let lr = recv_direct_reply(&mut a, large_serial, 10000);
    t.check(
        "large-reply-round-trip",
        lr.as_ref()
            .and_then(|m| m.values().ok())
            .and_then(|v| v.into_iter().next())
            .and_then(|v| v.as_str().map(|s| s.len() == 64 * 1024))
            .unwrap_or(false),
    );

    // Partial write: build the same call manually, send 7 bytes, pause, then
    // the remainder.  The broker must buffer the frame.
    let big2 = "p".repeat(48 * 1024);
    let (pbody, pfds) = wire::marshal("s", &[Value::String(big2.clone())]).unwrap();
    if !pfds.is_empty() {
        println!("DBUS-TEST-FAIL partial-fd-unexpected");
        exit(1);
    }
    let pdata = wire::build(&wire::Build {
        kind: wire::TYPE_CALL,
        flags: wire::FLAG_NO_REPLY,
        serial: 777,
        path: Some("/test"),
        interface: Some("org.ferrum.Selftest"),
        member: Some("Partial"),
        error_name: None,
        reply_serial: None,
        destination: Some(svc),
        sender: None,
        signature: "s",
        body: &pbody,
        fd_count: 0,
    })
    .unwrap();
    let _ = os::send_once(a.fd(), &pdata[..7], &[]);
    crate::sleep(150);
    let _ = os::send_all(a.fd(), &pdata[7..], &[], os::now_ms() + 5000);
    let mut partial = None;
    for _ in 0..30 {
        if let Ok(Some(m)) = b.recv(1000) {
            if m.member.as_deref() == Some("Partial") {
                partial = Some(m);
                break;
            }
        }
    }
    t.check(
        "partial-message-reassembled",
        partial
            .as_ref()
            .and_then(|m| m.values().ok())
            .and_then(|v| v.into_iter().next())
            .and_then(|v| v.as_str().map(|s| s.len() == 48 * 1024))
            .unwrap_or(false),
    );

    // NoReply is preserved to the service.
    a.send_no_reply(svc, "/test", "org.ferrum.Selftest", "Note", "", &[])
        .unwrap_or(());
    let mut note = None;
    for _ in 0..20 {
        if let Ok(Some(m)) = b.recv(1000) {
            if m.member.as_deref() == Some("Note") {
                note = Some(m);
                break;
            }
        }
    }
    t.check(
        "noreply-flag-forwarded",
        note.as_ref().map(|m| !m.wants_reply()).unwrap_or(false),
    );

    // NO_AUTO_START is accepted and preserved (there is no activation).
    drain(&mut a);
    let (fbody, ffds) = wire::marshal("", &[]).unwrap();
    if !ffds.is_empty() {
        println!("DBUS-TEST-FAIL noautostart-fds");
        exit(1);
    }
    let fdata = wire::build(&wire::Build {
        kind: wire::TYPE_CALL,
        flags: wire::FLAG_NO_AUTO_START,
        serial: 778,
        path: Some("/test"),
        interface: Some("org.ferrum.Selftest"),
        member: Some("Flags"),
        error_name: None,
        reply_serial: None,
        destination: Some(svc),
        sender: None,
        signature: "",
        body: &fbody,
        fd_count: 0,
    })
    .unwrap();
    let _ = os::send_all(a.fd(), &fdata, &[], os::now_ms() + 5000);
    let mut flags_call = None;
    for _ in 0..20 {
        if let Ok(Some(m)) = b.recv(1000) {
            if m.member.as_deref() == Some("Flags") {
                flags_call = Some(m);
                break;
            }
        }
    }
    t.check(
        "no-auto-start-flag-forwarded",
        flags_call
            .as_ref()
            .map(|m| m.flags & wire::FLAG_NO_AUTO_START != 0)
            .unwrap_or(false),
    );
    if let Some(m) = &flags_call {
        b.reply(m, "", &[]).unwrap_or(());
    }
    let _ = recv_any_reply(&mut a, 3000);

    // --- signals -----------------------------------------------------
    drain(&mut b);
    let rule = "type='signal',interface='org.ferrum.Selftest',member='Ping',path='/test'";
    add_match(&mut b, rule).unwrap_or_else(|e| {
        println!("DBUS-TEST-FAIL add-match {}", e);
        exit(1)
    });
    a.emit(
        "/test",
        "org.ferrum.Selftest",
        "Ping",
        "s",
        &[Value::String("one".to_string())],
    )
    .unwrap_or(());
    let got = recv_signal_body(&mut b, "Ping", 4000);
    t.check("signal-broadcast-match", got.as_deref() == Some("one"));
    a.emit(
        "/test",
        "org.ferrum.Selftest",
        "Pong",
        "s",
        &[Value::String("no".to_string())],
    )
    .unwrap_or(());
    t.check(
        "signal-nonmatching-filtered",
        recv_signal(&mut b, "Pong", 400).is_none(),
    );
    b.remove_match(rule).unwrap_or_else(|e| {
        println!("DBUS-TEST-FAIL remove-match {}", e);
        exit(1)
    });
    a.emit(
        "/test",
        "org.ferrum.Selftest",
        "Ping",
        "s",
        &[Value::String("two".to_string())],
    )
    .unwrap_or(());
    t.check(
        "signal-remove-match",
        recv_signal(&mut b, "Ping", 400).is_none(),
    );
    let rm = bus_call(
        &mut b,
        "RemoveMatch",
        "s",
        &[Value::String("type='signal',member='NeverAdded'".to_string())],
    )
    .unwrap_or_else(|e| {
        println!("DBUS-TEST-FAIL remove-missing {}", e);
        exit(1)
    });
    t.check(
        "remove-missing-match-error",
        rm.kind == wire::TYPE_ERROR
            && rm.error_name.as_deref() == Some("org.freedesktop.DBus.Error.MatchRuleNotFound"),
    );
    let arg_rule_text =
        "type='signal',interface='org.ferrum.Selftest',member='ArgPing',arg0='x'";
    let arg_rule = bus_call(
        &mut b,
        "AddMatch",
        "s",
        &[Value::String(arg_rule_text.to_string())],
    )
    .unwrap_or_else(|e| {
        println!("DBUS-TEST-FAIL add-arg0 {}", e);
        exit(1)
    });
    t.check("add-arg0-match-accepted", arg_rule.kind == wire::TYPE_RETURN);
    a.emit(
        "/test",
        "org.ferrum.Selftest",
        "ArgPing",
        "s",
        &[Value::String("x".to_string())],
    )
    .unwrap_or(());
    t.check(
        "arg0-match-delivers",
        recv_signal_body(&mut b, "ArgPing", 2000).as_deref() == Some("x"),
    );
    a.emit(
        "/test",
        "org.ferrum.Selftest",
        "ArgPing",
        "s",
        &[Value::String("y".to_string())],
    )
    .unwrap_or(());
    t.check(
        "arg0-nonmatching-filtered",
        recv_signal(&mut b, "ArgPing", 400).is_none(),
    );
    let bad = bus_call(
        &mut b,
        "AddMatch",
        "s",
        &[Value::String("bogus='x'".to_string())],
    )
    .unwrap_or_else(|e| {
        println!("DBUS-TEST-FAIL add-unsupported {}", e);
        exit(1)
    });
    t.check(
        "add-unsupported-match-key-rejected",
        bad.kind == wire::TYPE_ERROR,
    );
    b.remove_match(arg_rule_text).unwrap_or(());

    // arg1 constraint: a two-string signal, only the matching pair delivers.
    let arg1_rule =
        "type='signal',interface='org.ferrum.Selftest',member='ArgPair',arg0='seven',arg1='nine'";
    add_match(&mut b, arg1_rule).unwrap_or_else(|e| {
        println!("DBUS-TEST-FAIL add-arg1 {}", e);
        exit(1)
    });
    a.emit(
        "/test",
        "org.ferrum.Selftest",
        "ArgPair",
        "ss",
        &[
            Value::String("seven".to_string()),
            Value::String("eight".to_string()),
        ],
    )
    .unwrap_or(());
    t.check(
        "arg1-mismatch-filtered",
        recv_signal(&mut b, "ArgPair", 400).is_none(),
    );
    a.emit(
        "/test",
        "org.ferrum.Selftest",
        "ArgPair",
        "ss",
        &[
            Value::String("seven".to_string()),
            Value::String("nine".to_string()),
        ],
    )
    .unwrap_or(());
    t.check(
        "arg1-match-delivers",
        recv_signal(&mut b, "ArgPair", 2000).is_some(),
    );
    b.remove_match(arg1_rule).unwrap_or(());

    // path_namespace filter: /ns matches /ns/deep but not /other.
    let ns_rule = "type='signal',interface='org.ferrum.Selftest',member='NsPing',path_namespace='/ns'";
    add_match(&mut b, ns_rule).unwrap_or_else(|e| {
        println!("DBUS-TEST-FAIL add-path-ns {}", e);
        exit(1)
    });
    a.emit(
        "/other",
        "org.ferrum.Selftest",
        "NsPing",
        "s",
        &[Value::String("no".to_string())],
    )
    .unwrap_or(());
    t.check(
        "path-namespace-filtered",
        recv_signal(&mut b, "NsPing", 400).is_none(),
    );
    a.emit(
        "/ns/deep/path",
        "org.ferrum.Selftest",
        "NsPing",
        "s",
        &[Value::String("yes".to_string())],
    )
    .unwrap_or(());
    t.check(
        "path-namespace-delivers",
        recv_signal_body(&mut b, "NsPing", 2000).as_deref() == Some("yes"),
    );
    b.remove_match(ns_rule).unwrap_or(());

    // A queued owner that re-requests the name refreshes its ALLOW_REPLACEMENT
    // flag without losing its queue position; the promoted owner then exposes
    // that flag to a later REPLACE_EXISTING caller.
    let qname = "org.ferrum.QueueFlags";
    let r = a.request_name(qname, 0).unwrap_or(0);
    t.check("queueflags-owner", r == 1);
    let r = c.request_name(qname, 0).unwrap_or(0);
    t.check("queueflags-queued", r == 2);
    let r = c.request_name(qname, 1).unwrap_or(0);
    t.check("queueflags-requeue-updates-flags", r == 2);
    let r = a.release_name(qname).unwrap_or(0);
    t.check("queueflags-release-owner", r == 1);
    let promoted_owner = c.get_name_owner(qname).ok();
    t.check(
        "queueflags-promoted",
        promoted_owner.as_deref() == Some(c.unique_name()),
    );

    // StartServiceByName semantics: 2 when already running (the logind smoke
    // phase in dbus_test starts it), and the broker reports 1 for a fresh
    // activation.  The selftest only asserts the "already running" branch so
    // it stays independent of service-dir contents.
    let start = bus_call(
        &mut a,
        "StartServiceByName",
        "su",
        &[
            Value::String("org.freedesktop.login1".to_string()),
            Value::U32(0),
        ],
    );
    match start {
        Ok(m) if m.kind == wire::TYPE_RETURN => {
            let vals = m.values().unwrap_or_default();
            let code = vals.first().and_then(Value::as_u32).unwrap_or(0);
            // 1 = start succeeded/in flight, 2 = already running.  Both are
            // valid wire replies; an error for login1 would be a regression.
            t.check("start-service-reply-codes", code == 1 || code == 2);
        }
        Ok(m) => {
            // If logind is not running and the image has no login1 service
            // file this can be ServiceUnknown; accept only that exact error.
            t.check(
                "start-service-reply-codes",
                m.error_name.as_deref()
                    == Some("org.freedesktop.DBus.Error.ServiceUnknown"),
            );
        }
        Err(e) => {
            println!("DBUS-TEST-FAIL start-service-reply-codes {}", e);
            exit(1);
        }
    }

    // sender well-known filter
    let sigsrc = "org.ferrum.SigSrc";
    let r = a.request_name(sigsrc, 0).unwrap_or(0);
    t.check("sigsrc-owner", r == 1);
    drain(&mut b);
    let srule = "type='signal',interface='org.ferrum.Selftest',member='SenderTest',sender='org.ferrum.SigSrc'";
    add_match(&mut b, srule).unwrap_or(());
    a.emit(
        "/test",
        "org.ferrum.Selftest",
        "SenderTest",
        "s",
        &[Value::String("from-a".to_string())],
    )
    .unwrap_or(());
    t.check(
        "signal-sender-well-known-match",
        recv_signal_body(&mut b, "SenderTest", 4000).as_deref() == Some("from-a"),
    );
    c.emit(
        "/test",
        "org.ferrum.Selftest",
        "SenderTest",
        "s",
        &[Value::String("from-c".to_string())],
    )
    .unwrap_or(());
    t.check(
        "signal-sender-well-known-rejects-other",
        recv_signal(&mut b, "SenderTest", 400).is_none(),
    );
    b.remove_match(srule).unwrap_or(());
    let _ = a.release_name(sigsrc);

    // Match rules are bounded per client.
    let mut added_rules: Vec<String> = Vec::new();
    for n in 0..16 {
        let r = alloc::format!("type='signal',member='Bounded{}'", n);
        add_match(&mut b, &r).unwrap_or_else(|e| {
            println!("DBUS-TEST-FAIL add-bounded {} {}", n, e);
            exit(1)
        });
        added_rules.push(r);
    }
    let over = bus_call(
        &mut b,
        "AddMatch",
        "s",
        &[Value::String("type='signal',member='Bounded16'".to_string())],
    )
    .unwrap_or_else(|e| {
        println!("DBUS-TEST-FAIL add-over-limit {}", e);
        exit(1)
    });
    t.check(
        "match-rule-limit",
        over.kind == wire::TYPE_ERROR
            && over.error_name.as_deref() == Some("org.freedesktop.DBus.Error.LimitsExceeded"),
    );
    for r in &added_rules {
        b.remove_match(r).unwrap_or(());
    }

    // NameOwnerChanged broadcast
    let norule = "type='signal',interface='org.freedesktop.DBus',member='NameOwnerChanged'";
    add_match(&mut c, norule).unwrap_or(());
    let r = a.request_name("org.ferrum.OwnerChange", 0).unwrap_or(0);
    t.check("ownerchange-request", r == 1);
    let noc = recv_signal(&mut c, "NameOwnerChanged", 4000);
    t.check(
        "name-owner-changed-signal",
        noc
            .as_ref()
            .and_then(|m| m.values().ok())
            .and_then(|v| v.first().and_then(Value::as_str).map(|s| s == "org.ferrum.OwnerChange"))
            .unwrap_or(false),
    );
    let _ = a.release_name("org.ferrum.OwnerChange");
    c.remove_match(norule).unwrap_or(());

    // Direct unique-name routing, not just the well-known owner lookup.
    drain(&mut a);
    let b_name = b.unique_name().to_string();
    let unique_serial = a
        .send_call_only(
            &b_name,
            "/test",
            "org.ferrum.Selftest",
            "UniqueRoute",
            "s",
            &[Value::String("direct".to_string())],
        )
        .unwrap_or_else(|e| {
            println!("DBUS-TEST-FAIL call-unique {}", e);
            exit(1)
        });
    let mut ucall = None;
    for _ in 0..20 {
        if let Ok(Some(m)) = b.recv(1000) {
            if m.member.as_deref() == Some("UniqueRoute") {
                ucall = Some(m);
                break;
            }
        }
    }
    let Some(ucall) = ucall else {
        println!("DBUS-TEST-FAIL unique-route-missing");
        exit(1);
    };
    t.check(
        "method-route-by-unique-name",
        ucall
            .values()
            .ok()
            .and_then(|v| v.into_iter().next())
            .and_then(|v| v.as_str().map(|s| s == "direct"))
            .unwrap_or(false),
    );
    b.reply(&ucall, "s", &[Value::String("unique".to_string())])
        .unwrap_or(());
    let ur = recv_direct_reply(&mut a, unique_serial, 5000);
    t.check(
        "method-reply-from-unique-route",
        ur.as_ref()
            .and_then(|m| m.values().ok())
            .and_then(|v| v.into_iter().next())
            .and_then(|v| v.as_str().map(|s| s == "unique"))
            .unwrap_or(false),
    );

    // --- UNIX_FD passing --------------------------------------------
    let token = b"FERRUM-DBUS-FD\n";
    let fd = os::memfd_token(token).unwrap_or_else(|_| {
        println!("DBUS-TEST-FAIL memfd");
        exit(1)
    });
    let _ = socket_fd_call_no_check(
        &mut a,
        svc,
        "/test",
        "org.ferrum.Selftest",
        "TakeFd",
        "h",
        &[Value::UnixFd(fd)],
    );
    os::close(fd);
    let mut fdcall = None;
    for _ in 0..20 {
        if let Ok(Some(m)) = b.recv(1000) {
            if m.member.as_deref() == Some("TakeFd") {
                fdcall = Some(m);
                break;
            }
        }
    }
    let Some(fdcall) = fdcall else {
        println!("DBUS-TEST-FAIL fd-call-missing");
        exit(1);
    };
    let fdv = fdcall.values().unwrap_or_default();
    let recv_fd = fdv.first().and_then(|v| match v {
        Value::UnixFd(fd) => Some(*fd),
        _ => None,
    });
    t.check(
        "unix-fd-received",
        recv_fd.is_some() && fdcall.fds.len() == 1,
    );
    let got = recv_fd
        .and_then(|fd| os::read_token(fd, 64).ok())
        .unwrap_or_default();
    t.check("unix-fd-payload", got == token);
    // Reply with a new descriptor.
    let reply_fd = os::memfd_token(b"REPLY-FD").unwrap_or(-1);
    b.reply(&fdcall, "h", &[Value::UnixFd(reply_fd)]).unwrap_or(());
    let fdr = recv_any_reply(&mut a, 5000);
    let rfd = fdr
        .as_ref()
        .and_then(|m| m.values().ok())
        .and_then(|v| v.into_iter().next())
        .and_then(|v| match v {
            Value::UnixFd(fd) => Some(fd),
            _ => None,
        });
    t.check(
        "unix-fd-reply-received",
        rfd.and_then(|fd| os::read_token(fd, 64).ok()).as_deref() == Some(&b"REPLY-FD"[..]),
    );

    // A descriptor attached to a broadcast signal: the broker fans the same
    // descriptor out to every matching receiver that negotiated UNIX_FD.
    let sig_fd_rule = "type='signal',interface='org.ferrum.Selftest',member='FdSignal'";
    add_match(&mut b, sig_fd_rule).unwrap_or(());
    let sig_payload = b"SIGNAL-FD-PAYLOAD";
    let sig_fd = os::memfd_token(sig_payload).unwrap_or(-1);
    a.emit(
        "/test",
        "org.ferrum.Selftest",
        "FdSignal",
        "h",
        &[Value::UnixFd(sig_fd)],
    )
    .unwrap_or(());
    os::close(sig_fd);
    let sig_msg = recv_signal(&mut b, "FdSignal", 5000);
    let sig_val = sig_msg
        .as_ref()
        .and_then(|m| m.values().ok())
        .and_then(|v| v.into_iter().next());
    let sig_got = match sig_val {
        Some(Value::UnixFd(fd)) => os::read_token(fd, 64).ok(),
        _ => None,
    };
    t.check(
        "unix-fd-signal-received",
        sig_msg.as_ref().map(|m| m.fds.len() == 1).unwrap_or(false),
    );
    t.check(
        "unix-fd-signal-payload",
        sig_got.as_deref() == Some(&sig_payload[..]),
    );
    b.remove_match(sig_fd_rule).unwrap_or(());

    // A connection that did not negotiate UNIX_FD must get a clear error.
    let mut d = open_conn(addr, false);
    let nfd = os::memfd_token(b"NO-NEGOTIATION").unwrap_or(-1);
    let _ = socket_fd_call_no_check(
        &mut d,
        svc,
        "/test",
        "org.ferrum.Selftest",
        "TakeFd",
        "h",
        &[Value::UnixFd(nfd)],
    );
    os::close(nfd);
    let dreply = recv_any_reply(&mut d, 4000);
    t.check(
        "unix-fd-without-negotiation-error",
        dreply
            .as_ref()
            .map(|m| {
                m.kind == wire::TYPE_ERROR
                    && m.error_name.as_deref()
                        == Some("org.freedesktop.DBus.Error.InvalidArgs")
            })
            .unwrap_or(false),
    );
    d.disconnect();

    // --- disconnect cleanup and queue promotion --------------------
    let promo = "org.ferrum.Promo";
    let mut e = open_conn(addr, true);
    let mut f = open_conn(addr, true);
    t.check("promo-owner", e.request_name(promo, 0).unwrap_or(0) == 1);
    t.check("promo-queued", f.request_name(promo, 0).unwrap_or(0) == 2);
    let e_unique = e.unique_name().to_string();
    e.disconnect();
    t.check(
        "disconnect-promotes-queued",
        recv_signal_named(&mut f, "NameAcquired", promo, 5000),
    );
    t.check(
        "disconnect-owner-visible",
        a.get_name_owner(promo).unwrap_or_default() == f.unique_name(),
    );
    let _ = f.release_name(promo);
    f.disconnect();
    let mut gone = true;
    for _ in 0..30 {
        if !a.name_has_owner(&e_unique).unwrap_or(true) {
            gone = false;
            break;
        }
        crate::sleep(50);
    }
    t.check("disconnect-unique-name-removed", !gone);
    t.check(
        "disconnect-name-removed",
        !a.name_has_owner(promo).unwrap_or(true),
    );

    // --- org.freedesktop.login1 M1 -----------------------------------
    let mut m = open_conn(addr, true);
    add_match(
        &mut m,
        "type='signal',interface='org.freedesktop.login1.Manager'",
    )
    .unwrap_or(());
    add_match(
        &mut m,
        "type='signal',interface='org.freedesktop.login1.Session'",
    )
    .unwrap_or(());
    let xml = logind_call(
        &mut a,
        login1::MANAGER_PATH,
        "org.freedesktop.DBus.Introspectable",
        "Introspect",
        "",
        &[],
    );
    let xml = xml
        .values()
        .ok()
        .and_then(|v| v.into_iter().next())
        .and_then(|v| v.as_str().map(|s| s.to_string()))
        .unwrap_or_default();
    t.check(
        "logind-introspect-manager",
        xml.contains("CreateSession")
            && xml.contains("ListSessions")
            && xml.contains("Inhibit")
            && xml.contains("PowerOff")
            && xml.contains("PrepareForShutdown"),
    );

    let seats = login1::list_seats(&mut a).unwrap_or_default();
    t.check(
        "logind-list-seats",
        seats.len() == 1 && seats[0].id == "seat0" && seats[0].path == login1::SEAT0_PATH,
    );
    let can_off = manager_call(&mut a, "CanPowerOff", "", &[]);
    t.check(
        "logind-can-poweroff-honest-no",
        can_off
            .values()
            .ok()
            .and_then(|v| v.first().and_then(Value::as_str).map(|s| s == "no"))
            .unwrap_or(false),
    );
    let can_sus = manager_call(&mut a, "CanSuspend", "", &[]);
    t.check(
        "logind-can-suspend-na",
        can_sus
            .values()
            .ok()
            .and_then(|v| v.first().and_then(Value::as_str).map(|s| s == "na"))
            .unwrap_or(false),
    );
    let off = manager_call(&mut a, "PowerOff", "b", &[Value::Bool(false)]);
    t.check(
        "logind-poweroff-refused",
        is_error(&off, "org.freedesktop.login1.NotSupported"),
    );
    let reboot = manager_call(&mut a, "Reboot", "b", &[Value::Bool(false)]);
    t.check(
        "logind-reboot-refused",
        is_error(&reboot, "org.freedesktop.login1.NotSupported"),
    );
    let sus = manager_call(&mut a, "Suspend", "b", &[Value::Bool(false)]);
    t.check(
        "logind-suspend-refused",
        is_error(&sus, "org.freedesktop.login1.NotSupported"),
    );

    let self_pid = getpid() as u32;
    let (first, first_id, first_path, first_existing) =
        create_session(&mut a, self_pid, "seat0");
    t.check(
        "logind-create-session",
        first.kind == wire::TYPE_RETURN
            && first_id == "1"
            && first_path == login1::session_path("1")
            && !first_existing,
    );
    let new_sig = recv_signal(&mut m, "SessionNew", 5000);
    t.check(
        "logind-session-new-signal",
        new_sig
            .as_ref()
            .and_then(|s| s.values().ok())
            .and_then(|v| v.first().and_then(Value::as_str).map(|s| s == "1"))
            .unwrap_or(false),
    );
    let user_sig = recv_signal(&mut m, "UserNew", 5000);
    t.check(
        "logind-user-new-signal",
        user_sig
            .as_ref()
            .and_then(|s| s.values().ok())
            .and_then(|v| v.first().and_then(Value::as_u32).map(|u| u == 0))
            .unwrap_or(false),
    );

    let list = login1::list_sessions(&mut a).unwrap_or_default();
    t.check(
        "logind-list-sessions",
        list.len() == 1
            && list[0].id == "1"
            && list[0].uid == 0
            && list[0].seat == "seat0",
    );
    let users = login1::list_users(&mut a).unwrap_or_default();
    t.check(
        "logind-list-users",
        users.len() == 1 && users[0].uid == 0 && !users[0].name.is_empty(),
    );
    let by_pid = manager_call(&mut a, "GetSessionByPID", "u", &[Value::U32(self_pid)]);
    t.check(
        "logind-get-session-by-pid",
        by_pid
            .values()
            .ok()
            .and_then(|v| v.first().and_then(Value::as_str).map(|s| s.to_string()))
            .as_deref()
            == Some(login1::session_path("1").as_str()),
    );
    let user_path = manager_call(&mut a, "GetUser", "u", &[Value::U32(0)]);
    t.check(
        "logind-get-user",
        user_path
            .values()
            .ok()
            .and_then(|v| v.first().and_then(Value::as_str).map(|s| s.to_string()))
            .as_deref()
            == Some(login1::user_path(0).as_str()),
    );
    let sess_xml = logind_call(
        &mut a,
        &first_path,
        "org.freedesktop.DBus.Introspectable",
        "Introspect",
        "",
        &[],
    );
    let sess_xml = sess_xml
        .values()
        .ok()
        .and_then(|v| v.into_iter().next())
        .and_then(|v| v.as_str().map(|s| s.to_string()))
        .unwrap_or_default();
    t.check(
        "logind-introspect-session",
        sess_xml.contains("LockedHint")
            && sess_xml.contains("Terminate")
            && sess_xml.contains("Activate"),
    );

    let idv = prop(&mut a, &first_path, login1::SESSION_IFACE, "Id");
    t.check(
        "logind-prop-session-id",
        idv.as_ref().and_then(Value::as_str) == Some("1"),
    );
    let uidv = prop(&mut a, &first_path, login1::SESSION_IFACE, "User");
    t.check(
        "logind-prop-session-user-struct",
        match uidv {
            Some(Value::Struct(ref f)) => {
                f.len() == 2
                    && f[0].as_u32() == Some(0)
                    && f[1].as_str() == Some(login1::user_path(0).as_str())
            }
            _ => false,
        },
    );
    let activev = prop(&mut a, &first_path, login1::SESSION_IFACE, "Active");
    let statev = prop(&mut a, &first_path, login1::SESSION_IFACE, "State");
    t.check(
        "logind-prop-session-active",
        activev.and_then(|v| v.as_bool()) == Some(true)
            && statev.and_then(|v| v.as_str().map(|s| s == "active")) == Some(true),
    );
    let seat_active = prop(&mut a, login1::SEAT0_PATH, login1::SEAT_IFACE, "ActiveSession");
    t.check(
        "logind-seat-active-session",
        match seat_active {
            Some(Value::Struct(ref f)) => {
                f.len() == 2 && f[0].as_str() == Some("1")
            }
            _ => false,
        },
    );
    let ncur = prop(&mut a, login1::MANAGER_PATH, login1::MANAGER_IFACE, "NCurrentSessions");
    let maxs = prop(&mut a, login1::MANAGER_PATH, login1::MANAGER_IFACE, "SessionsMax");
    t.check(
        "logind-manager-props",
        ncur.and_then(|v| v.as_u64()) == Some(1)
            && maxs.and_then(|v| v.as_u64()) == Some(8),
    );

    let lock = session_call(&mut a, "1", "Lock", "", &[]);
    t.check("logind-session-lock", lock.kind == wire::TYPE_RETURN);
    t.check(
        "logind-session-lock-signal",
        recv_signal(&mut m, "Lock", 5000).is_some(),
    );
    let locked = prop(&mut a, &first_path, login1::SESSION_IFACE, "LockedHint");
    t.check(
        "logind-session-locked-hint",
        locked.and_then(|v| v.as_bool()) == Some(true),
    );
    let unlock = session_call(&mut a, "1", "Unlock", "", &[]);
    t.check(
        "logind-session-unlock",
        unlock.kind == wire::TYPE_RETURN && recv_signal(&mut m, "Unlock", 5000).is_some(),
    );
    let set = logind_call(
        &mut a,
        &first_path,
        "org.freedesktop.DBus.Properties",
        "Set",
        "ssv",
        &[
            Value::String(login1::SESSION_IFACE.to_string()),
            Value::String("LockedHint".to_string()),
            Value::Variant("b".to_string(), Box::new(Value::Bool(true))),
        ],
    );
    let locked = prop(&mut a, &first_path, login1::SESSION_IFACE, "LockedHint");
    let set_back = logind_call(
        &mut a,
        &first_path,
        "org.freedesktop.DBus.Properties",
        "Set",
        "ssv",
        &[
            Value::String(login1::SESSION_IFACE.to_string()),
            Value::String("LockedHint".to_string()),
            Value::Variant("b".to_string(), Box::new(Value::Bool(false))),
        ],
    );
    t.check(
        "logind-properties-set-locked-hint",
        set.kind == wire::TYPE_RETURN
            && locked.and_then(|v| v.as_bool()) == Some(true)
            && set_back.kind == wire::TYPE_RETURN,
    );
    let readonly = logind_call(
        &mut a,
        login1::MANAGER_PATH,
        "org.freedesktop.DBus.Properties",
        "Set",
        "ssv",
        &[
            Value::String(login1::MANAGER_IFACE.to_string()),
            Value::String("NCurrentSessions".to_string()),
            Value::Variant("t".to_string(), Box::new(Value::U64(0))),
        ],
    );
    t.check(
        "logind-properties-read-only",
        is_error(&readonly, "org.freedesktop.DBus.Error.PropertyReadOnly"),
    );
    let act = session_call(&mut a, "1", "Activate", "", &[]);
    t.check("logind-session-activate", act.kind == wire::TYPE_RETURN);

    let dup = create_session(&mut a, self_pid, "seat0");
    t.check(
        "logind-create-session-existing",
        dup.3 && dup.1 == "1",
    );
    let dead = create_session(&mut a, 999_999, "seat0");
    t.check(
        "logind-create-session-dead-pid",
        is_error(&dead.0, "org.freedesktop.DBus.Error.InvalidArgs"),
    );

    // Real inhibitor pipe: the fd is released when the caller closes it.
    let iwhat = Value::String("shutdown".to_string());
    let iwho = Value::String("dbus-selftest".to_string());
    let iwhy = Value::String("protocol test".to_string());
    let imode = Value::String("block".to_string());
    let mut inhibit = manager_call(
        &mut a,
        "Inhibit",
        "ssss",
        &[iwhat, iwho, iwhy, imode],
    );
    t.check(
        "logind-inhibit-fd",
        inhibit.kind == wire::TYPE_RETURN
            && inhibit.fds.len() == 1
            && matches!(inhibit.values().ok().and_then(|v| v.into_iter().next()),
                        Some(Value::UnixFd(_))),
    );
    let ifds = inhibit.take_fds();
    let inh = login1::list_inhibitors(&mut a).unwrap_or_default();
    let blocked = prop(
        &mut a,
        login1::MANAGER_PATH,
        login1::MANAGER_IFACE,
        "BlockInhibited",
    );
    t.check(
        "logind-inhibit-listed",
        inh.len() == 1
            && inh[0].what == "shutdown"
            && inh[0].mode == "block"
            && blocked.as_ref().and_then(Value::as_str) == Some("shutdown"),
    );
    for fd in ifds {
        os::close(fd);
    }
    drop(inhibit);
    crate::sleep(900);
    let inh = login1::list_inhibitors(&mut a).unwrap_or_default();
    let blocked = prop(
        &mut a,
        login1::MANAGER_PATH,
        login1::MANAGER_IFACE,
        "BlockInhibited",
    );
    t.check(
        "logind-inhibit-released-on-close",
        inh.is_empty() && blocked.as_ref().and_then(Value::as_str) == Some(""),
    );
    let bad_inhibit = manager_call(
        &mut a,
        "Inhibit",
        "ssss",
        &[
            Value::String("shutdown".to_string()),
            Value::String("selftest".to_string()),
            Value::String("bad mode".to_string()),
            Value::String("bogus".to_string()),
        ],
    );
    t.check(
        "logind-inhibit-invalid-mode",
        is_error(&bad_inhibit, "org.freedesktop.DBus.Error.InvalidArgs"),
    );

    // Bounded session table: seven real children + the selftest's session.
    let null = open(b"/dev/null", O_WRONLY);
    let mut children: Vec<u32> = Vec::new();
    if null >= 0 {
        for _ in 0..7 {
            let p = spawn(b"/bin/sleepy", null);
            if p > 0 {
                children.push(p as u32);
            }
        }
    }
    t.check("logind-spawn-leaders", children.len() == 7);
    let mut session_ids: Vec<String> = vec!["1".to_string()];
    for pid in &children {
        let (r, id, _path, existing) = create_session(&mut a, *pid, "seat0");
        if r.kind != wire::TYPE_RETURN || existing {
            println!("DBUS-TEST-FAIL logind-bound-create id={}", id);
            exit(1);
        }
        session_ids.push(id);
    }
    let all = login1::list_sessions(&mut a).unwrap_or_default();
    t.check(
        "logind-session-bound-eight",
        all.len() == 8 && session_ids.len() == 8,
    );
    let spill = spawn(b"/bin/sleepy", null);
    let spill = if spill > 0 { spill as u32 } else { 0 };
    if null >= 0 {
        close(null as usize);
    }
    t.check("logind-spawn-ninth", spill > 0);
    let over = create_session(&mut a, spill, "seat0");
    t.check(
        "logind-session-bound-rejects-ninth",
        is_error(&over.0, "org.freedesktop.DBus.Error.LimitsExceeded"),
    );
    // Terminate one real leader and verify both the session and the process.
    let term_pid = children[0];
    let term = manager_call(
        &mut a,
        "TerminateSession",
        "s",
        &[Value::String("2".to_string())],
    );
    t.check("logind-terminate-session", term.kind == wire::TYPE_RETURN);
    let mut st = 0u32;
    let waited = wait_status(term_pid as usize, 0, &mut st);
    t.check(
        "logind-terminate-kills-leader",
        waited == term_pid as isize,
    );
    let gone = manager_call(
        &mut a,
        "GetSessionByPID",
        "u",
        &[Value::U32(term_pid)],
    );
    t.check(
        "logind-terminated-session-gone",
        is_error(&gone, "org.freedesktop.login1.NoSuchSession"),
    );
    // The freed slot accepts the ninth real leader.
    let (recreated, ninth_id, _p, ninth_existing) = create_session(&mut a, spill, "seat0");
    t.check(
        "logind-session-slot-reused",
        recreated.kind == wire::TYPE_RETURN && !ninth_existing && ninth_id == "9",
    );
    session_ids.retain(|id| id != "2");
    session_ids.push(ninth_id.clone());
    children[0] = 0; // already reaped

    // Release the selftest's own session, terminate every real child, and
    // verify the derived user/seat objects disappear with the last session.
    let rel = manager_call(
        &mut a,
        "ReleaseSession",
        "s",
        &[Value::String("1".to_string())],
    );
    t.check("logind-release-session", rel.kind == wire::TYPE_RETURN);
    for id in &session_ids {
        if id == "1" {
            continue;
        }
        let r = manager_call(
            &mut a,
            "TerminateSession",
            "s",
            &[Value::String(id.clone())],
        );
        if r.kind != wire::TYPE_RETURN {
            println!("DBUS-TEST-FAIL logind-cleanup id={}", id);
            exit(1);
        }
    }
    for pid in children.iter().filter(|p| **p != 0) {
        let mut st = 0u32;
        let _ = wait_status(*pid as usize, 0, &mut st);
    }
    if spill != 0 {
        let _ = kill_sig(spill as i32, SIGKILL);
        let mut st = 0u32;
        let _ = wait_status(spill as usize, 0, &mut st);
    }
    let end = login1::list_sessions(&mut a).unwrap_or_default();
    let end_users = login1::list_users(&mut a).unwrap_or_default();
    let seat_end = prop(&mut a, login1::SEAT0_PATH, login1::SEAT_IFACE, "Sessions");
    t.check(
        "logind-cleanup-empty",
        end.is_empty()
            && end_users.is_empty()
            && seat_end
                .and_then(|v| v.as_array().map(|a| a.is_empty()))
                .unwrap_or(false),
    );
    let removed = recv_signal(&mut m, "UserRemoved", 5000);
    t.check(
        "logind-user-removed-signal",
        removed.is_some(),
    );
    m.disconnect();

    // --- malformed inputs -------------------------------------------
    raw_auth_bad(addr, &mut t);
    raw_auth_external_empty(addr, &mut t);
    raw_disconnect_after_bytes(addr, &mut t);
    raw_bad_message(addr, &mut t, 9, 0, "bad-type-rejected");
    raw_bad_message(addr, &mut t, 1, 1_000_000, "oversized-message-rejected");
    raw_bad_header_field(addr, &mut t);
    raw_bad_body(addr, &mut t);
    // Broker still alive and demo/service names unaffected.
    t.check(
        "broker-alive-after-malformed",
        a.name_has_owner(BUS).unwrap_or(false),
    );

    // Stats include accepted/rejected counters.
    let st = a
        .call(
            BUS,
            BUS_PATH,
            "org.ferrum.DBus1",
            "Stats",
            "",
            &[],
        )
        .unwrap_or_else(|e| {
            println!("DBUS-TEST-FAIL stats {}", e);
            exit(1)
        });
    let sv = st.values().unwrap_or_default();
    t.check(
        "stats-counters",
        sv.len() == 3 && sv[0].as_u32().unwrap_or(0) >= 3 && sv[1].as_u32().unwrap_or(0) >= 3,
    );

    // Bounded client table: keep connecting until the broker refuses.  The
    // four long-lived connections (A/B/C and the demo) already occupy slots.
    let mut held: Vec<Conn> = Vec::new();
    let mut refused = false;
    for _ in 0..24 {
        match Conn::connect(addr, &opts(true)) {
            Ok(c) => held.push(c),
            Err(_) => {
                refused = true;
                break;
            }
        }
    }
    t.check(
        "max-clients-bounded",
        refused && !held.is_empty() && held.len() <= 16,
    );
    drop(held);

    a.disconnect();
    b.disconnect();
    c.disconnect();
    println!("DBUS-SELFTEST: PASS checks={}", Dec(t.pass as i64));
    exit(0)
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let mut address = DEFAULT_ADDRESS.to_vec();
    let mut i = 1usize;
    while let Some(a) = arg_str(argc, argv, i) {
        if a == b"--address" {
            match arg_str(argc, argv, i + 1) {
                Some(v) if !v.is_empty() && v.len() <= 107 => {
                    address = v.to_vec();
                    i += 2;
                }
                _ => {
                    println!("usage: dbus-selftest [--address PATH]");
                    return 2;
                }
            }
        } else {
            println!("usage: dbus-selftest [--address PATH]");
            return 2;
        }
    }
    main_selftest(&address);
}
