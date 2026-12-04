//! `dbus`: small busctl-like CLI for the FerrumOS native D-Bus M1 broker.
//!
//! Usage:
//!   dbus [--address PATH] list
//!   dbus [--address PATH] call DEST PATH IFACE.MEMBER [TYPE:VALUE ...]
//!   dbus [--address PATH] emit PATH IFACE.MEMBER [TYPE:VALUE ...]
//!   dbus [--address PATH] monitor [--count N] [--timeout SEC]
//!        [--interface I] [--member M] [--path P] [--sender S]
//!   dbus [--address PATH] name list|owner|acquire|release [NAME]
//!   dbus [--address PATH] ping|id|introspect|stats|shutdown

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
use alloc::vec::Vec;

use crate::conn::{Conn, ConnError, Options};
use crate::wire::Value;

const DEFAULT_ADDRESS: &[u8] = b"/run/dbus/system_bus_socket";

fn arg_str(argc: usize, argv: *const *const u8, i: usize) -> Option<&'static [u8]> {
    unsafe { argv_get(argc, argv, i) }
}

fn usage() -> ! {
    println!(
        "usage: dbus [--address PATH] list|activatable|start|call|emit|monitor|name|ping|id|introspect|stats|shutdown"
    );
    exit(2)
}

fn fail(msg: &str, e: ConnError) -> ! {
    println!("DBUS-ERROR {}: {}", msg, e);
    exit(1)
}

fn open_conn(address: &[u8], unix_fd: bool) -> Conn {
    let mut o = Options::new();
    o.negotiate_unix_fd = unix_fd;
    o.call_timeout_ms = 10_000;
    match Conn::connect(address, &o) {
        Ok(c) => c,
        Err(e) => fail("connect", e),
    }
}

fn parse_values(args: &[Vec<u8>]) -> Result<(String, Vec<Value>), ConnError> {
    let mut vals = Vec::new();
    let mut sig = String::new();
    for a in args {
        let s = core::str::from_utf8(a).map_err(|_| ConnError::Wire("argument is not UTF-8"))?;
        let (t, v) = conn::parse_typed_arg(s)?;
        sig.push_str(&t);
        vals.push(v);
    }
    Ok((sig, vals))
}

fn print_values(msg: &wire::Message) -> Result<(), ConnError> {
    let vals = msg.values()?;
    println!("DBUS-CALL-REPLY sig={}", msg.signature);
    for v in vals {
        println!("VALUE {}", wire::render_value(&v));
    }
    Ok(())
}

fn cmd_list(address: &[u8]) -> i32 {
    let mut c = open_conn(address, false);
    match c.list_names() {
        Ok(names) => {
            for n in &names {
                println!("NAME {}", n);
            }
            println!("DBUS-LIST count={}", Dec(names.len() as i64));
            0
        }
        Err(e) => fail("ListNames", e),
    }
}

fn cmd_name(address: &[u8], args: &[Vec<u8>]) -> i32 {
    let sub = args
        .first()
        .map(|v| core::str::from_utf8(v).unwrap_or(""))
        .unwrap_or("");
    match sub {
        "list" => cmd_list(address),
        "owner" => {
            let Some(name) = args.get(1) else { usage() };
            let name = core::str::from_utf8(name).unwrap_or("");
            let mut c = open_conn(address, false);
            match c.get_name_owner(name) {
                Ok(o) => {
                    println!("OWNER {} {}", name, o);
                    0
                }
                Err(_) => {
                    println!("DBUS-NAME-HAS-NO-OWNER {}", name);
                    1
                }
            }
        }
        "acquire" => {
            let Some(name) = args.get(1) else { usage() };
            let name = core::str::from_utf8(name).unwrap_or("");
            let flags = args
                .get(2)
                .and_then(|v| core::str::from_utf8(v).ok())
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(0);
            let mut c = open_conn(address, false);
            match c.request_name(name, flags) {
                Ok(r) => {
                    println!("NAME-ACQUIRED {} reply={}", name, Dec(r as i64));
                    0
                }
                Err(e) => fail("RequestName", e),
            }
        }
        "release" => {
            let Some(name) = args.get(1) else { usage() };
            let name = core::str::from_utf8(name).unwrap_or("");
            let mut c = open_conn(address, false);
            match c.release_name(name) {
                Ok(r) => {
                    println!("NAME-RELEASED {} reply={}", name, Dec(r as i64));
                    0
                }
                Err(e) => fail("ReleaseName", e),
            }
        }
        _ => usage(),
    }
}

fn split_iface_member(s: &str) -> Option<(&str, &str)> {
    s.rsplit_once('.')
}

fn cmd_call(address: &[u8], args: &[Vec<u8>], no_reply: bool) -> i32 {
    if args.len() < 3 {
        usage();
    }
    let dest = core::str::from_utf8(&args[0]).unwrap_or("");
    let path = core::str::from_utf8(&args[1]).unwrap_or("");
    let im = core::str::from_utf8(&args[2]).unwrap_or("");
    let Some((iface, member)) = split_iface_member(im) else {
        println!("DBUS-ERROR target must be INTERFACE.MEMBER");
        return 1;
    };
    let (sig, vals) = match parse_values(&args[3..]) {
        Ok(v) => v,
        Err(e) => fail("arguments", e),
    };
    let mut c = open_conn(address, false);
    if no_reply {
        match c.send_no_reply(dest, path, iface, member, &sig, &vals) {
            Ok(()) => {
                println!("DBUS-CALL-NOREPLY-OK member={}", member);
                0
            }
            Err(e) => fail("call", e),
        }
    } else {
        match c.call(dest, path, iface, member, &sig, &vals) {
            Ok(msg) => {
                if msg.kind == wire::TYPE_ERROR {
                    println!(
                        "DBUS-CALL-ERROR name={} message={}",
                        msg.error_name.as_deref().unwrap_or(""),
                        conn::error_text(&msg)
                    );
                    return 1;
                }
                if let Err(e) = print_values(&msg) {
                    fail("decode reply", e);
                }
                0
            }
            Err(e) => fail("call", e),
        }
    }
}

fn cmd_emit(address: &[u8], args: &[Vec<u8>]) -> i32 {
    if args.len() < 2 {
        usage();
    }
    let path = core::str::from_utf8(&args[0]).unwrap_or("");
    let im = core::str::from_utf8(&args[1]).unwrap_or("");
    let Some((iface, member)) = split_iface_member(im) else {
        println!("DBUS-ERROR target must be INTERFACE.MEMBER");
        return 1;
    };
    let (sig, vals) = match parse_values(&args[2..]) {
        Ok(v) => v,
        Err(e) => fail("arguments", e),
    };
    let mut c = open_conn(address, false);
    match c.emit(path, iface, member, &sig, &vals) {
        Ok(()) => {
            println!(
                "DBUS-EMIT-OK sender={} interface={} member={}",
                c.unique_name(),
                iface,
                member
            );
            0
        }
        Err(e) => fail("emit", e),
    }
}

fn cmd_monitor(address: &[u8], args: &[Vec<u8>]) -> i32 {
    let mut count: u64 = 1;
    let mut timeout_s: u64 = 20;
    let mut interface: Option<String> = None;
    let mut member: Option<String> = None;
    let mut path: Option<String> = None;
    let mut sender: Option<String> = None;
    let mut become_monitor = false;
    let mut i = 0usize;
    while i < args.len() {
        let a = core::str::from_utf8(&args[i]).unwrap_or("");
        let next = |i: &mut usize| -> Option<String> {
            *i += 1;
            args.get(*i)
                .and_then(|v| core::str::from_utf8(v).ok())
                .map(|s| s.to_string())
        };
        match a {
            "--count" => {
                if let Some(v) = next(&mut i) {
                    count = v.parse().unwrap_or(1);
                }
            }
            "--timeout" => {
                if let Some(v) = next(&mut i) {
                    timeout_s = v.parse().unwrap_or(20);
                }
            }
            "--interface" => interface = next(&mut i),
            "--member" => member = next(&mut i),
            "--path" => path = next(&mut i),
            "--sender" => sender = next(&mut i),
            "--become-monitor" => become_monitor = true,
            _ => usage(),
        }
        i += 1;
    }
    let mut rule = String::from("type='signal'");
    if let Some(v) = &interface {
        rule.push_str(&alloc::format!(",interface='{}'", v));
    }
    if let Some(v) = &member {
        rule.push_str(&alloc::format!(",member='{}'", v));
    }
    if let Some(v) = &path {
        rule.push_str(&alloc::format!(",path='{}'", v));
    }
    if let Some(v) = &sender {
        rule.push_str(&alloc::format!(",sender='{}'", v));
    }
    let mut c = open_conn(address, true);
    if become_monitor {
        // `BecomeMonitor` replaces match rules with a read-only eavesdrop
        // view of the whole bus.  The native CLI exposes it so the in-guest
        // tests cover the broker's Monitoring interface, not just AddMatch.
        match c.call(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus.Monitoring",
            "BecomeMonitor",
            "asu",
            &[
                Value::Array(alloc::vec![Value::String(rule.clone())]),
                Value::U32(0),
            ],
        ) {
            Ok(m) if m.kind == wire::TYPE_RETURN => {}
            Ok(m) => {
                let name: &'static str = match m.error_name.as_deref() {
                    Some("org.freedesktop.DBus.Error.AccessDenied") => {
                        "org.freedesktop.DBus.Error.AccessDenied"
                    }
                    Some("org.freedesktop.DBus.Error.InvalidArgs") => {
                        "org.freedesktop.DBus.Error.InvalidArgs"
                    }
                    _ => "unexpected BecomeMonitor reply",
                };
                fail("BecomeMonitor", ConnError::Wire(name))
            }
            Err(e) => fail("BecomeMonitor", e),
        }
        println!("DBUS-MONITOR-READY mode=monitor rule={}", rule);
    } else {
        if let Err(e) = c.add_match(&rule) {
            fail("AddMatch", e);
        }
        println!("DBUS-MONITOR-READY mode=match rule={}", rule);
    }
    let mut seen: u64 = 0;
    let deadline = os::now_ms().saturating_add(timeout_s.saturating_mul(1000));
    while count == 0 || seen < count {
        if os::now_ms() >= deadline {
            println!("DBUS-MONITOR-TIMEOUT seen={}", Dec(seen as i64));
            return 1;
        }
        let msg = match c.recv(1000) {
            Ok(Some(m)) => m,
            Ok(None) => continue,
            Err(e) => fail("monitor receive", e),
        };
        if msg.kind != wire::TYPE_SIGNAL {
            continue;
        }
        if let Some(v) = &interface {
            if msg.interface.as_deref() != Some(v.as_str()) {
                continue;
            }
        }
        if let Some(v) = &member {
            if msg.member.as_deref() != Some(v.as_str()) {
                continue;
            }
        }
        if let Some(v) = &path {
            if msg.path.as_deref() != Some(v.as_str()) {
                continue;
            }
        }
        println!(
            "DBUS-MONITOR type=signal serial={} sender={} path={} interface={} member={} body={}",
            Dec(msg.serial as i64),
            msg.sender.as_deref().unwrap_or("-"),
            msg.path.as_deref().unwrap_or("-"),
            msg.interface.as_deref().unwrap_or("-"),
            msg.member.as_deref().unwrap_or("-"),
            match msg.values() {
                Ok(vals) => {
                    let mut s = String::new();
                    for (j, v) in vals.iter().enumerate() {
                        if j > 0 {
                            s.push_str("; ");
                        }
                        s.push_str(&wire::render_value(v));
                    }
                    s
                }
                Err(_) => String::from("<invalid body>"),
            }
        );
        seen += 1;
    }
    println!("DBUS-MONITOR-DONE count={}", Dec(seen as i64));
    0
}

fn cmd_bus_simple(address: &[u8], iface: &str, member: &str, sig: &str, vals: &[Value]) -> i32 {
    let mut c = open_conn(address, false);
    match c.call(
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        iface,
        member,
        sig,
        vals,
    ) {
        Ok(msg) => {
            if msg.kind == wire::TYPE_ERROR {
                println!(
                    "DBUS-CALL-ERROR name={} message={}",
                    msg.error_name.as_deref().unwrap_or(""),
                    conn::error_text(&msg)
                );
                return 1;
            }
            if let Err(e) = print_values(&msg) {
                fail("decode reply", e);
            }
            0
        }
        Err(e) => fail(member, e),
    }
}

fn cmd_start(address: &[u8], args: &[Vec<u8>]) -> i32 {
    let Some(name) = args.first() else { usage() };
    let name = match core::str::from_utf8(name) {
        Ok(s) => s,
        Err(_) => usage(),
    };
    let mut c = open_conn(address, false);
    match c.call(
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
        "StartServiceByName",
        "su",
        &[Value::String(name.to_string()), Value::U32(0)],
    ) {
        Ok(msg) => {
            if msg.kind == wire::TYPE_ERROR {
                println!(
                    "DBUS-START-ERROR name={} error={} message={}",
                    name,
                    msg.error_name.as_deref().unwrap_or(""),
                    conn::error_text(&msg)
                );
                return 1;
            }
            match msg.values() {
                Ok(vals) => {
                    let r = vals.first().and_then(Value::as_u32).unwrap_or(0);
                    println!("DBUS-START name={} result={}", name, Dec(r as i64));
                    0
                }
                Err(e) => {
                    println!("DBUS-START-ERROR name={} message={}", name, e);
                    1
                }
            }
        }
        Err(e) => fail("StartServiceByName", e),
    }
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
                _ => usage(),
            }
        } else {
            break;
        }
    }
    let Some(cmd) = arg_str(argc, argv, i) else { usage() };
    let mut rest: Vec<Vec<u8>> = Vec::new();
    let mut j = i + 1;
    while let Some(a) = arg_str(argc, argv, j) {
        rest.push(a.to_vec());
        j += 1;
    }
    let cmd_s = core::str::from_utf8(cmd).unwrap_or("");
    match cmd_s {
        "list" => cmd_list(&address),
        "activatable" => cmd_bus_simple(
            &address,
            "org.freedesktop.DBus",
            "ListActivatableNames",
            "",
            &[],
        ),
        "start" => cmd_start(&address, &rest),
        "call" => cmd_call(&address, &rest, false),
        "call-no-reply" => cmd_call(&address, &rest, true),
        "emit" => cmd_emit(&address, &rest),
        "monitor" => cmd_monitor(&address, &rest),
        "name" => cmd_name(&address, &rest),
        "ping" => cmd_bus_simple(
            &address,
            "org.freedesktop.DBus.Peer",
            "Ping",
            "",
            &[],
        ),
        "id" => cmd_bus_simple(
            &address,
            "org.freedesktop.DBus",
            "GetId",
            "",
            &[],
        ),
        "introspect" => cmd_bus_simple(
            &address,
            "org.freedesktop.DBus.Introspectable",
            "Introspect",
            "",
            &[],
        ),
        "stats" => cmd_bus_simple(
            &address,
            "org.ferrum.DBus1",
            "Stats",
            "",
            &[],
        ),
        "shutdown" => cmd_bus_simple(
            &address,
            "org.ferrum.DBus1",
            "Shutdown",
            "",
            &[],
        ),
        "help" | "--help" | "-h" => usage(),
        _ => usage(),
    }
}
