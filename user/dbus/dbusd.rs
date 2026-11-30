//! `dbusd`: FerrumOS native D-Bus M1 message-bus broker.
//!
//! Usage: dbusd [--address PATH] [--max-clients N] [--machine-id HEX32]
//!              [--verbose]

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
#[path = "policy.rs"]
mod policy;
#[path = "broker.rs"]
mod broker;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::policy::BusType;

const DEFAULT_ADDRESS: &[u8] = b"/run/dbus/system_bus_socket";
const FALLBACK_ADDRESS: &[u8] = b"/tmp/dbus/system_bus_socket";
const SESSION_FALLBACK: &[u8] = b"/tmp/ferrum-session-bus";
const SYSTEM_CONFIG: [&[u8]; 3] = [
    b"/disk/etc/dbus-1/system.conf",
    b"/usr/share/dbus-1/system.conf",
    b"/disk/usr/share/dbus-1/system.conf",
];
const SESSION_CONFIG: [&[u8]; 3] = [
    b"/disk/etc/dbus-1/session.conf",
    b"/usr/share/dbus-1/session.conf",
    b"/disk/usr/share/dbus-1/session.conf",
];

fn arg_str(argc: usize, argv: *const *const u8, i: usize) -> Option<Vec<u8>> {
    unsafe { argv_get(argc, argv, i).map(|s| s.to_vec()) }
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

fn usage() -> ! {
    println!("usage: dbusd [--system|--session] [--address PATH] [--config-file PATH]");
    println!("             [--service-dir PATH]... [--max-clients N] [--machine-id HEX32]");
    println!("             [--print-address] [--verbose]");
    exit(2)
}

fn read_config(path: &[u8]) -> Result<Vec<u8>, i32> {
    os::read_file(path, 128 * 1024)
}

/// First readable default bus configuration, or `None` for the built-in
/// policy.  A missing optional file is not an error; an unreadable file that
/// exists is reported by `--config-file` only.
fn default_config(bus_type: BusType) -> Option<Vec<u8>> {
    let paths: &[&[u8]] = match bus_type {
        BusType::System => &SYSTEM_CONFIG,
        BusType::Session => &SESSION_CONFIG,
    };
    for p in paths {
        if let Ok(d) = read_config(p) {
            return Some(d);
        }
    }
    None
}

fn session_address(uid: u32) -> Vec<u8> {
    let _ = crate::mkdir(b"/run");
    let _ = crate::mkdir(b"/run/user");
    let dir = format!("/run/user/{}", uid);
    let _ = crate::mkdir(dir.as_bytes());
    format!("/run/user/{}/bus", uid).into_bytes()
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let mut bus_type = BusType::System;
    let mut address = DEFAULT_ADDRESS.to_vec();
    let mut max_clients = 16usize;
    let mut machine_id = broker::DEFAULT_GUID.to_string();
    let mut verbose = false;
    let mut explicit_address = false;
    let mut print_address = false;
    let mut config_file: Option<Vec<u8>> = None;
    let mut service_dirs: Vec<Vec<u8>> = Vec::new();
    let mut i = 1usize;
    while let Some(arg) = arg_str(argc, argv, i) {
        i += 1;
        if arg == b"--system" {
            bus_type = BusType::System;
            address = DEFAULT_ADDRESS.to_vec();
            explicit_address = false;
        } else if arg == b"--session" {
            bus_type = BusType::Session;
            address = session_address(getuid());
            explicit_address = false;
        } else if arg == b"--address" {
            match arg_str(argc, argv, i) {
                Some(v) if !v.is_empty() && v.len() <= 107 => {
                    address = v;
                    explicit_address = true;
                    i += 1;
                }
                _ => usage(),
            }
        } else if arg == b"--config-file" {
            match arg_str(argc, argv, i) {
                Some(v) if !v.is_empty() && v.len() <= 107 => {
                    config_file = Some(v);
                    i += 1;
                }
                _ => usage(),
            }
        } else if arg == b"--service-dir" {
            match arg_str(argc, argv, i) {
                Some(v) if !v.is_empty() && v.len() <= 107 => {
                    service_dirs.push(v);
                    i += 1;
                }
                _ => usage(),
            }
        } else if arg == b"--print-address" {
            print_address = true;
        } else if arg == b"--max-clients" {
            match arg_str(argc, argv, i).and_then(|v| parse_u32(&v)) {
                Some(v) if (1..=64).contains(&v) => {
                    max_clients = v as usize;
                    i += 1;
                }
                _ => usage(),
            }
        } else if arg == b"--machine-id" {
            match arg_str(argc, argv, i).and_then(|v| String::from_utf8(v).ok()) {
                Some(v) if os::is_hex32(&v) => {
                    machine_id = v;
                    i += 1;
                }
                _ => usage(),
            }
        } else if arg == b"--verbose" || arg == b"-v" {
            verbose = true;
        } else if arg == b"--help" || arg == b"-h" {
            usage();
        } else {
            println!(
                "dbusd: unknown argument {:?}",
                core::str::from_utf8(&arg).unwrap_or("<non-utf8>")
            );
            usage();
        }
    }

    // The standard system-bus path lives under /run.  The root is a writable
    // memfs on FerrumOS, so create the two directories when absent.  EEXIST
    // is the normal case for a restart and is ignored.
    let _ = crate::mkdir(b"/run");
    let _ = crate::mkdir(b"/run/dbus");
    let config = match config_file {
        Some(path) => match read_config(&path) {
            Ok(d) => Some(d),
            Err(e) => {
                println!(
                    "DBUSD-CONFIG-FAIL path={} errno={} ({})",
                    core::str::from_utf8(&path).unwrap_or("<non-utf8>"),
                    Dec(e as i64),
                    os::errno_name(e)
                );
                return 1;
            }
        },
        None => default_config(bus_type),
    };
    let mut opts = broker::Options {
        address: address.clone(),
        max_clients,
        machine_id: machine_id.clone(),
        verbose,
        bus_type,
        config,
        service_dirs,
    };
    let mut server = match broker::Server::new(&opts) {
        Ok(s) => s,
        Err(e) if !explicit_address && bus_type == BusType::System && address == DEFAULT_ADDRESS => {
            println!(
                "DBUSD-FALLBACK errno={} address=/tmp/dbus/system_bus_socket",
                Dec(e as i64)
            );
            address = FALLBACK_ADDRESS.to_vec();
            opts.address = address.clone();
            match broker::Server::new(&opts) {
                Ok(s) => s,
                Err(e) => {
                    println!("DBUSD-ERROR errno={} ({})", Dec(e as i64), os::errno_name(e));
                    return 1;
                }
            }
        }
        Err(e) if !explicit_address && bus_type == BusType::Session => {
            println!(
                "DBUSD-FALLBACK errno={} address=/tmp/ferrum-session-bus",
                Dec(e as i64)
            );
            address = SESSION_FALLBACK.to_vec();
            opts.address = address.clone();
            match broker::Server::new(&opts) {
                Ok(s) => s,
                Err(e) => {
                    println!("DBUSD-ERROR errno={} ({})", Dec(e as i64), os::errno_name(e));
                    return 1;
                }
            }
        }
        Err(e) => {
            println!("DBUSD-ERROR errno={} ({})", Dec(e as i64), os::errno_name(e));
            return 1;
        }
    };
    println!(
        "DBUSD-READY address={} max_clients={} machine_id={} pid={} bus={}",
        core::str::from_utf8(&address).unwrap_or("<non-utf8>"),
        Dec(max_clients as i64),
        machine_id,
        Dec(getpid() as i64),
        bus_type.name()
    );
    if print_address {
        println!(
            "DBUS-ADDRESS unix:path={}",
            core::str::from_utf8(&address).unwrap_or("<non-utf8>")
        );
    }
    let code = server.run();
    println!("DBUSD-DONE code={}", Dec(code as i64));
    code
}
