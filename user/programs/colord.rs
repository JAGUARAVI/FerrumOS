//! `colord`: native `org.freedesktop.ColorManager` service.
//!
//! The native compositor has no ICC/profile pipeline and the kernel does not
//! expose DRM connector colour information to native userland, so this service
//! truthfully reports **zero** colour devices and profiles.  It does not
//! invent monitors or profiles; `GetDevices`, `GetDevicesByKind` and
//! `FindDeviceById`/`FindProfileById` return an empty list or `NotFound`.
//! Creation/deletion is `NotSupported` rather than a fake object id.
//!
//! GNOME Shell's colour plugin probes this name at login; with an empty device
//! list it disables colour management instead of logging a missing service.
//!
//! Usage: colord [--address PATH] [--verbose]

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
#[path = "../dbus/svc.rs"]
mod svc;

use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use crate::conn::Conn;
use crate::svc::{Handler, IfaceDef, MethodDef, ObjectDef, Outcome, PropDef, Service, SignalDef};
use crate::wire::{Message, Value};

const DEFAULT_ADDRESS: &[u8] = b"/run/dbus/system_bus_socket";
const NAME: &str = "org.freedesktop.ColorManager";
const PATH: &str = "/org/freedesktop/ColorManager";
const IFACE: &str = "org.freedesktop.ColorManager";
const ERR_NOT_FOUND: &str = "org.freedesktop.ColorManager.NotFound";
const ERR_NOT_SUPPORTED: &str = "org.freedesktop.DBus.Error.NotSupported";

const PROPS: &[PropDef] = &[
    svc::prop("DaemonVersion", "s"),
    svc::prop("SystemVendor", "s"),
    svc::prop("SystemModel", "s"),
    svc::prop("SystemVersion", "s"),
];

const METHODS: &[MethodDef] = &[
    svc::method("GetDevices", "", "ao"),
    svc::method("GetDevicesByKind", "u", "ao"),
    svc::method("GetProfiles", "", "ao"),
    svc::method("FindDeviceById", "s", "o"),
    svc::method("FindProfileById", "s", "o"),
    svc::method("CreateDevice", "ssa{sv}", "o"),
    svc::method("CreateProfile", "ssa{sv}", "o"),
    svc::method("DeleteDevice", "o", ""),
    svc::method("DeleteProfile", "o", ""),
];

const SIGNALS: &[SignalDef] = &[
    svc::signal("DeviceAdded", "o"),
    svc::signal("DeviceRemoved", "o"),
    svc::signal("ProfileAdded", "o"),
    svc::signal("ProfileRemoved", "o"),
    svc::signal("Changed", ""),
];

static MANAGER_IFACE: IfaceDef = IfaceDef {
    name: IFACE,
    props: PROPS,
    methods: METHODS,
    signals: SIGNALS,
};

static OBJECT_IFACES: &[&IfaceDef] = &[&MANAGER_IFACE, &svc::OM_IFACE_DEF];

struct Colord;

impl Handler for Colord {
    fn get_property(
        &mut self,
        _conn: &mut Conn,
        path: &str,
        iface: &str,
        name: &str,
    ) -> Option<(&'static str, Value)> {
        if path != PATH || iface != IFACE {
            return None;
        }
        Some(match name {
            "DaemonVersion" => ("s", Value::String("0.1-ferrum".to_string())),
            "SystemVendor" | "SystemModel" | "SystemVersion" => {
                ("s", Value::String(String::new()))
            }
            _ => return None,
        })
    }

    fn call(
        &mut self,
        _conn: &mut Conn,
        _msg: &Message,
        path: &str,
        iface: &str,
        member: &str,
        _vals: &[Value],
    ) -> Outcome {
        if path != PATH || iface != IFACE {
            return Outcome::Error(svc::ERR_UNKNOWN_OBJECT, "unknown object".to_string());
        }
        match member {
            "GetDevices" | "GetDevicesByKind" | "GetProfiles" => {
                Outcome::Reply("ao", vec![Value::Array(Vec::new())])
            }
            "FindDeviceById" | "FindProfileById" => Outcome::Error(
                ERR_NOT_FOUND,
                "no colour device or profile is present".to_string(),
            ),
            "CreateDevice" | "CreateProfile" | "DeleteDevice" | "DeleteProfile" => {
                Outcome::Error(
                    ERR_NOT_SUPPORTED,
                    "colour profile storage is not implemented".to_string(),
                )
            }
            _ => Outcome::Error(
                svc::ERR_UNKNOWN_METHOD,
                "unknown ColorManager method".to_string(),
            ),
        }
    }
}

fn arg_str(argc: usize, argv: *const *const u8, i: usize) -> Option<&'static [u8]> {
    unsafe { argv_get(argc, argv, i) }
}

fn usage() -> ! {
    println!("usage: colord [--address PATH] [--verbose]");
    exit(2)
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
    let objects = vec![ObjectDef::new(PATH, OBJECT_IFACES)];
    let mut service = match Service::connect(&address, NAME, "COLORD", objects, verbose) {
        Ok(s) => s,
        Err(e) => {
            println!("COLORD-FAIL {}", e);
            return 1;
        }
    };
    service.run(&mut Colord)
}
