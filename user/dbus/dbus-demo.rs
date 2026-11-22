//! `dbus-demo`: native FerrumOS D-Bus M1 demo service.
//!
//! Exports `org.ferrum.Demo` at `/org/ferrum/Demo` with string/int/struct/
//! dict/variant/FD replies, an error reply and the `Pinged` signal.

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

use alloc::boxed::Box;
use alloc::string::{String, ToString};
use alloc::vec;

use crate::conn::{Conn, Options};
use crate::wire::Value;

const DEFAULT_ADDRESS: &[u8] = b"/run/dbus/system_bus_socket";
const PATH: &str = "/org/ferrum/Demo";
const IFACE: &str = "org.ferrum.Demo";
const ERR_UNKNOWN_METHOD: &str = "org.freedesktop.DBus.Error.UnknownMethod";
const ERR_INVALID_ARGS: &str = "org.freedesktop.DBus.Error.InvalidArgs";

fn arg_str(argc: usize, argv: *const *const u8, i: usize) -> Option<&'static [u8]> {
    unsafe { argv_get(argc, argv, i) }
}

fn usage() -> ! {
    println!("usage: dbus-demo [--address PATH] [--name BUSNAME]");
    exit(2)
}

fn one_str<'a>(vals: &'a [Value]) -> Option<&'a str> {
    if vals.len() == 1 {
        vals[0].as_str()
    } else {
        None
    }
}

fn handle(c: &mut Conn, msg: &wire::Message) -> Result<bool, conn::ConnError> {
    let member = msg.member.as_deref().unwrap_or("");
    let iface = msg.interface.as_deref().unwrap_or("");
    let path = msg.path.as_deref().unwrap_or("");
    if path != PATH || iface != IFACE {
        c.reply_error(msg, ERR_UNKNOWN_METHOD, "unknown demo object/interface")?;
        return Ok(false);
    }
    println!("DBUS-DEMO-CALL member={}", member);
    let vals = match msg.values() {
        Ok(v) => v,
        Err(_) => {
            c.reply_error(msg, ERR_INVALID_ARGS, "invalid argument body")?;
            return Ok(false);
        }
    };
    match member {
        "Echo" => {
            let Some(s) = one_str(&vals) else {
                c.reply_error(msg, ERR_INVALID_ARGS, "Echo(s)")?;
                return Ok(false);
            };
            c.reply(msg, "s", &[Value::String(s.to_string())])?;
        }
        "Add" => {
            if vals.len() != 2 {
                c.reply_error(msg, ERR_INVALID_ARGS, "Add(ii)")?;
                return Ok(false);
            }
            let (Value::I32(a), Value::I32(b)) = (&vals[0], &vals[1]) else {
                c.reply_error(msg, ERR_INVALID_ARGS, "Add(ii)")?;
                return Ok(false);
            };
            let r = a.wrapping_add(*b);
            c.reply(msg, "i", &[Value::I32(r)])?;
        }
        "Describe" => {
            let vals = vec![
                Value::Struct(vec![
                    Value::String("FerrumOS native D-Bus demo".to_string()),
                    Value::U32(7),
                    Value::Bool(true),
                ]),
            ];
            c.reply(msg, "(sub)", &vals)?;
        }
        "GetInfo" => {
            let dict = vec![
                Value::Struct(vec![
                    Value::String("name".to_string()),
                    Value::Variant("s".to_string(), Box::new(Value::String("org.ferrum.Demo".to_string()))),
                ]),
                Value::Struct(vec![
                    Value::String("version".to_string()),
                    Value::Variant("u".to_string(), Box::new(Value::U32(1))),
                ]),
                Value::Struct(vec![
                    Value::String("fd_capable".to_string()),
                    Value::Variant("b".to_string(), Box::new(Value::Bool(true))),
                ]),
            ];
            c.reply(msg, "a{sv}", &[Value::Array(dict)])?;
        }
        "MakeVariant" => {
            let Some(s) = one_str(&vals) else {
                c.reply_error(msg, ERR_INVALID_ARGS, "MakeVariant(s)")?;
                return Ok(false);
            };
            let v = Value::Variant("s".to_string(), Box::new(Value::String(s.to_string())));
            c.reply(msg, "v", &[v])?;
        }
        "GetFd" => {
            let fd = match os::memfd_token(b"FERRUM-DBUS-FD\n") {
                Ok(fd) => fd,
                Err(e) => {
                    c.reply_error(msg, "org.ferrum.Demo.Error.NoFd", os::errno_name(e))?;
                    return Ok(false);
                }
            };
            c.reply(msg, "h", &[Value::UnixFd(fd)])?;
        }
        "Fail" => {
            c.reply_error(
                msg,
                "org.ferrum.Demo.Error.Boom",
                "intentional demo failure",
            )?;
        }
        "Kick" => {
            let Some(s) = one_str(&vals) else {
                c.reply_error(msg, ERR_INVALID_ARGS, "Kick(s)")?;
                return Ok(false);
            };
            c.emit(
                PATH,
                IFACE,
                "Pinged",
                "s",
                &[Value::String(s.to_string())],
            )?;
            println!("DBUS-DEMO-SIGNAL member=Pinged payload={}", s);
            c.reply(msg, "", &[])?;
        }
        "Exit" => {
            c.reply(msg, "", &[])?;
            return Ok(true);
        }
        _ => {
            c.reply_error(msg, ERR_UNKNOWN_METHOD, "unknown demo method")?;
        }
    }
    Ok(false)
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let mut address = DEFAULT_ADDRESS.to_vec();
    let mut name = String::from("org.ferrum.Demo");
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
        } else if a == b"--name" {
            match arg_str(argc, argv, i + 1).and_then(|v| core::str::from_utf8(v).ok()) {
                Some(v) => {
                    name = v.to_string();
                    i += 2;
                }
                _ => usage(),
            }
        } else {
            usage();
        }
    }
    let mut o = Options::new();
    o.negotiate_unix_fd = true;
    o.call_timeout_ms = 10_000;
    let mut c = match Conn::connect(&address, &o) {
        Ok(c) => c,
        Err(e) => {
            println!("DBUS-DEMO-FAIL connect {}", e);
            return 1;
        }
    };
    match c.request_name(&name, 0) {
        Ok(r) => println!(
            "DBUS-DEMO-REQUEST name={} reply={}",
            name,
            Dec(r as i64)
        ),
        Err(e) => {
            println!("DBUS-DEMO-FAIL RequestName {}", e);
            return 1;
        }
    }
    println!(
        "DBUS-DEMO-READY name={} unique={} pid={}",
        name,
        c.unique_name(),
        Dec(getpid() as i64)
    );
    loop {
        let msg = match c.recv(1000) {
            Ok(Some(m)) => m,
            Ok(None) => continue,
            Err(conn::ConnError::Disconnected) => {
                println!("DBUS-DEMO-DISCONNECT");
                return 1;
            }
            Err(e) => {
                println!("DBUS-DEMO-FAIL recv {}", e);
                return 1;
            }
        };
        match msg.kind {
            wire::TYPE_CALL => match handle(&mut c, &msg) {
                Ok(true) => {
                    println!("DBUS-DEMO-EXIT");
                    return 0;
                }
                Ok(false) => {}
                Err(e) => {
                    println!("DBUS-DEMO-FAIL reply {}", e);
                    return 1;
                }
            },
            wire::TYPE_SIGNAL => {
                if msg.member.as_deref() == Some("NameLost") {
                    println!("DBUS-DEMO-NAMELOST");
                }
            }
            _ => {}
        }
    }
}
