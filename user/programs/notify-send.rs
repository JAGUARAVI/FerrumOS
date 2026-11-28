//! `notify-send`: small native `org.freedesktop.Notifications` client.
//!
//! Usage:
//!   notify-send [--address PATH] [--expire MS] [--action KEY LABEL] \
//!               [--replaces ID] SUMMARY [BODY]
//!   notify-send [--address PATH] --close ID
//!   notify-send [--address PATH] --invoke ID KEY
//!
//! This is a real D-Bus method client over the native ABI, not a shell-out to
//! a Linux notification binary.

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

use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use crate::conn::{Conn, Options};
use crate::wire::Value;

const DEFAULT_ADDRESS: &[u8] = b"/run/dbus/system_bus_socket";
const NAME: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";
const IFACE: &str = "org.freedesktop.Notifications";

fn arg_str(argc: usize, argv: *const *const u8, i: usize) -> Option<&'static [u8]> {
    unsafe { argv_get(argc, argv, i) }
}

fn usage() -> ! {
    println!("usage: notify-send [--address PATH] [--expire MS] [--action KEY LABEL] [--replaces ID] SUMMARY [BODY]");
    println!("       notify-send [--address PATH] --close ID | --invoke ID KEY");
    exit(2)
}

fn parse_u32(b: &[u8]) -> Option<u32> {
    if b.is_empty() {
        return None;
    }
    let mut v: u32 = 0;
    for &c in b {
        if !c.is_ascii_digit() {
            return None;
        }
        v = v.checked_mul(10)?.checked_add((c - b'0') as u32)?;
    }
    Some(v)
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
    let mut expire: i32 = 0;
    let mut replaces: u32 = 0;
    let mut action: Option<(Vec<u8>, Vec<u8>)> = None;
    let mut close_id: Option<u32> = None;
    let mut invoke: Option<(u32, Vec<u8>)> = None;
    let mut positional: Vec<Vec<u8>> = Vec::new();
    let mut i = 1usize;
    while let Some(a) = arg_str(argc, argv, i) {
        match a {
            b"--address" => {
                let Some(v) = arg_str(argc, argv, i + 1) else { usage() };
                if v.is_empty() || v.len() > 107 {
                    usage();
                }
                address = v.to_vec();
                i += 2;
            }
            b"--expire" => {
                let Some(v) = arg_str(argc, argv, i + 1) else { usage() };
                let Some(n) = parse_u32(v) else { usage() };
                expire = n as i32;
                i += 2;
            }
            b"--replaces" => {
                let Some(v) = arg_str(argc, argv, i + 1) else { usage() };
                let Some(n) = parse_u32(v) else { usage() };
                replaces = n;
                i += 2;
            }
            b"--action" => {
                let (Some(k), Some(label)) =
                    (arg_str(argc, argv, i + 1), arg_str(argc, argv, i + 2))
                else {
                    usage()
                };
                action = Some((k.to_vec(), label.to_vec()));
                i += 3;
            }
            b"--close" => {
                let Some(v) = arg_str(argc, argv, i + 1) else { usage() };
                close_id = parse_u32(v);
                if close_id.is_none() {
                    usage();
                }
                i += 2;
            }
            b"--invoke" => {
                let (Some(v), Some(k)) =
                    (arg_str(argc, argv, i + 1), arg_str(argc, argv, i + 2))
                else {
                    usage()
                };
                let Some(id) = parse_u32(v) else { usage() };
                invoke = Some((id, k.to_vec()));
                i += 3;
            }
            b"--help" | b"-h" => usage(),
            _ => {
                if a.len() > 4096 {
                    usage();
                }
                positional.push(a.to_vec());
                i += 1;
            }
        }
    }

    let mut opts = Options::new();
    opts.call_timeout_ms = 15_000;
    let mut c = match Conn::connect(&address, &opts) {
        Ok(c) => c,
        Err(e) => {
            println!("NOTIFY-SEND-FAIL connect {}", e);
            return 1;
        }
    };
    if let Some(id) = close_id {
        let r = c.call(
            NAME,
            PATH,
            IFACE,
            "CloseNotification",
            "u",
            &[Value::U32(id)],
        );
        match r {
            Ok(_) => {
                println!("NOTIFY-SEND-CLOSED id={}", Dec(id as i64));
                0
            }
            Err(e) => {
                println!("NOTIFY-SEND-FAIL close {}", e);
                1
            }
        }
    } else if let Some((id, key)) = invoke {
        let key = match core::str::from_utf8(&key) {
            Ok(s) => s,
            Err(_) => {
                println!("NOTIFY-SEND-FAIL action key is not UTF-8");
                return 1;
            }
        };
        let r = c.call(
            NAME,
            PATH,
            "org.ferrum.Notifications1",
            "InvokeAction",
            "us",
            &[Value::U32(id), Value::String(key.to_string())],
        );
        match r {
            Ok(_) => {
                println!(
                    "NOTIFY-SEND-INVOKED id={} key={}",
                    Dec(id as i64),
                    key
                );
                0
            }
            Err(e) => {
                println!("NOTIFY-SEND-FAIL invoke {}", e);
                1
            }
        }
    } else {
        if positional.is_empty() {
            usage();
        }
        let summary = match core::str::from_utf8(&positional[0]) {
            Ok(s) => s,
            Err(_) => {
                println!("NOTIFY-SEND-FAIL summary is not UTF-8");
                return 1;
            }
        };
        let body = positional
            .get(1)
            .and_then(|b| core::str::from_utf8(b).ok())
            .unwrap_or("");
        let mut actions: Vec<Value> = Vec::new();
        if let Some((k, label)) = &action {
            let (Ok(k), Ok(label)) = (core::str::from_utf8(k), core::str::from_utf8(label))
            else {
                println!("NOTIFY-SEND-FAIL action is not UTF-8");
                return 1;
            };
            actions.push(Value::String(k.to_string()));
            actions.push(Value::String(label.to_string()));
        }
        let values = [
            Value::String("notify-send".to_string()),
            Value::U32(replaces),
            Value::String(String::new()),
            Value::String(summary.to_string()),
            Value::String(body.to_string()),
            Value::Array(actions),
            Value::Array(Vec::new()),
            Value::I32(expire),
        ];
        match c.call(NAME, PATH, IFACE, "Notify", "susssasa{sv}i", &values) {
            Ok(reply) => match reply.values() {
                Ok(vals) => {
                    if let Some(id) = vals.first().and_then(Value::as_u32) {
                        println!("NOTIFY-SEND id={}", Dec(id as i64));
                        0
                    } else {
                        println!("NOTIFY-SEND-FAIL malformed Notify reply");
                        1
                    }
                }
                Err(e) => {
                    println!("NOTIFY-SEND-FAIL reply {}", e);
                    1
                }
            },
            Err(e) => {
                println!("NOTIFY-SEND-FAIL notify {}", e);
                1
            }
        }
    }
}
