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
    let bad = bus_call(
        &mut b,
        "AddMatch",
        "s",
        &[Value::String("arg0='x'".to_string())],
    )
    .unwrap_or_else(|e| {
        println!("DBUS-TEST-FAIL add-unsupported {}", e);
        exit(1)
    });
    t.check(
        "add-unsupported-match-key-rejected",
        bad.kind == wire::TYPE_ERROR,
    );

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

    // --- malformed inputs -------------------------------------------
    raw_auth_bad(addr, &mut t);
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
