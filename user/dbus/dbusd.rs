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
#[path = "broker.rs"]
mod broker;

use alloc::string::{String, ToString};
use alloc::vec::Vec;

const DEFAULT_ADDRESS: &[u8] = b"/run/dbus/system_bus_socket";
const FALLBACK_ADDRESS: &[u8] = b"/tmp/dbus/system_bus_socket";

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
    println!("usage: dbusd [--address PATH] [--max-clients N] [--machine-id HEX32] [--verbose]");
    exit(2)
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let mut address = DEFAULT_ADDRESS.to_vec();
    let mut max_clients = 16usize;
    let mut machine_id = broker::DEFAULT_GUID.to_string();
    let mut verbose = false;
    let mut explicit_address = false;
    let mut i = 1usize;
    while let Some(arg) = arg_str(argc, argv, i) {
        i += 1;
        if arg == b"--address" {
            match arg_str(argc, argv, i) {
                Some(v) if !v.is_empty() && v.len() <= 107 => {
                    address = v;
                    explicit_address = true;
                    i += 1;
                }
                _ => usage(),
            }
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
    let mut opts = broker::Options {
        address: address.clone(),
        max_clients,
        machine_id: machine_id.clone(),
        verbose,
    };
    let mut server = match broker::Server::new(&opts) {
        Ok(s) => s,
        Err(e) if !explicit_address && address == DEFAULT_ADDRESS => {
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
        Err(e) => {
            println!("DBUSD-ERROR errno={} ({})", Dec(e as i64), os::errno_name(e));
            return 1;
        }
    };
    println!(
        "DBUSD-READY address={} max_clients={} machine_id={} pid={}",
        core::str::from_utf8(&address).unwrap_or("<non-utf8>"),
        Dec(max_clients as i64),
        machine_id,
        Dec(getpid() as i64)
    );
    let code = server.run();
    println!("DBUSD-DONE code={}", Dec(code as i64));
    code
}
