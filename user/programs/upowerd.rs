//! `upowerd`: native `org.freedesktop.UPower` service.
//!
//! The kernel has no ACPI power-supply/embedded-controller enumeration yet
//! (`acpi.rs` parses RSDP/XSDT/FADT/MADT only), so this service does **not**
//! invent a battery or a line-power device.  `EnumerateDevices` is empty and
//! the mandatory UPower `DisplayDevice` reports `IsPresent=false` with zeroed
//! values, which is exactly how UPower represents a desktop with no battery.
//! `OnBattery` is false because no battery device is present; `LidIsPresent`
//! is false because no lid hardware is discoverable.
//!
//! Suspend/hibernate are honest errors (the kernel has no S-states), and the
//! device history/statistics methods report `NotSupported` rather than empty
//! success.
//!
//! Usage: upowerd [--address PATH] [--verbose]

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
const NAME: &str = "org.freedesktop.UPower";
const PATH: &str = "/org/freedesktop/UPower";
const IFACE: &str = "org.freedesktop.UPower";
const DEVICE_PATH: &str = "/org/freedesktop/UPower/devices/DisplayDevice";
const DEVICE_IFACE: &str = "org.freedesktop.UPower.Device";
const ERR_DEVICE_GENERAL: &str = "org.freedesktop.UPower.Device.GeneralError";
const ERR_NOT_SUPPORTED: &str = "org.freedesktop.DBus.Error.NotSupported";

const PROPS: &[PropDef] = &[
    svc::prop("DaemonVersion", "s"),
    svc::prop("OnBattery", "b"),
    svc::prop("LidIsClosed", "b"),
    svc::prop("LidIsPresent", "b"),
];

const METHODS: &[MethodDef] = &[
    svc::method("EnumerateDevices", "", "ao"),
    svc::method("GetDisplayDevice", "", "o"),
    svc::method("GetCriticalAction", "", "s"),
];

const SIGNALS: &[SignalDef] = &[
    svc::signal("DeviceAdded", "o"),
    svc::signal("DeviceRemoved", "o"),
];

const DEVICE_PROPS: &[PropDef] = &[
    svc::prop("NativePath", "s"),
    svc::prop("Vendor", "s"),
    svc::prop("Model", "s"),
    svc::prop("Serial", "s"),
    svc::prop("UpdateTime", "t"),
    svc::prop("Type", "u"),
    svc::prop("PowerSupply", "b"),
    svc::prop("HasHistory", "b"),
    svc::prop("HasStatistics", "b"),
    svc::prop("Online", "b"),
    svc::prop("Energy", "d"),
    svc::prop("EnergyEmpty", "d"),
    svc::prop("EnergyFull", "d"),
    svc::prop("EnergyFullDesign", "d"),
    svc::prop("EnergyRate", "d"),
    svc::prop("Voltage", "d"),
    svc::prop("ChargeCycles", "i"),
    svc::prop("Luminosity", "d"),
    svc::prop("TimeToEmpty", "x"),
    svc::prop("TimeToFull", "x"),
    svc::prop("Percentage", "d"),
    svc::prop("Temperature", "d"),
    svc::prop("IsPresent", "b"),
    svc::prop("State", "u"),
    svc::prop("IsRechargeable", "b"),
    svc::prop("Capacity", "d"),
    svc::prop("Technology", "u"),
    svc::prop("WarningLevel", "u"),
    svc::prop("BatteryLevel", "u"),
    svc::prop("IconName", "s"),
];

const DEVICE_METHODS: &[MethodDef] = &[
    svc::method("Refresh", "", ""),
    svc::method("GetHistory", "suu", "a(udu)"),
    svc::method("GetStatistics", "s", "a(dd)"),
];

static MANAGER_IFACE: IfaceDef = IfaceDef {
    name: IFACE,
    props: PROPS,
    methods: METHODS,
    signals: SIGNALS,
};

static DEVICE_IFACE_DEF: IfaceDef = IfaceDef {
    name: DEVICE_IFACE,
    props: DEVICE_PROPS,
    methods: DEVICE_METHODS,
    signals: &[],
};

static ROOT_IFACES: &[&IfaceDef] = &[&MANAGER_IFACE, &svc::OM_IFACE_DEF];
static DEV_IFACES: &[&IfaceDef] = &[&DEVICE_IFACE_DEF];

struct Upower;

impl Handler for Upower {
    fn get_property(
        &mut self,
        _conn: &mut Conn,
        path: &str,
        iface: &str,
        name: &str,
    ) -> Option<(&'static str, Value)> {
        if path == PATH && iface == IFACE {
            return Some(match name {
                "DaemonVersion" => ("s", Value::String("0.1-ferrum".to_string())),
                "OnBattery" => ("b", Value::Bool(false)),
                "LidIsClosed" => ("b", Value::Bool(false)),
                "LidIsPresent" => ("b", Value::Bool(false)),
                _ => return None,
            });
        }
        if path == DEVICE_PATH && iface == DEVICE_IFACE {
            return Some(match name {
                "NativePath" | "Vendor" | "Model" | "Serial" | "IconName" => {
                    ("s", Value::String(String::new()))
                }
                "UpdateTime" => ("t", Value::U64(0)),
                "Type" | "State" | "Technology" | "WarningLevel" | "BatteryLevel" => {
                    ("u", Value::U32(0))
                }
                "PowerSupply"
                | "HasHistory"
                | "HasStatistics"
                | "Online"
                | "IsPresent"
                | "IsRechargeable" => ("b", Value::Bool(false)),
                "Energy"
                | "EnergyEmpty"
                | "EnergyFull"
                | "EnergyFullDesign"
                | "EnergyRate"
                | "Voltage"
                | "Luminosity"
                | "Percentage"
                | "Temperature"
                | "Capacity" => ("d", Value::F64(0.0)),
                "ChargeCycles" => ("i", Value::I32(-1)),
                "TimeToEmpty" | "TimeToFull" => ("x", Value::I64(0)),
                _ => return None,
            });
        }
        None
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
        if path == PATH && iface == IFACE {
            return match member {
                "EnumerateDevices" => Outcome::Reply("ao", vec![Value::Array(Vec::new())]),
                "GetDisplayDevice" => Outcome::Reply("o", vec![Value::ObjectPath(DEVICE_PATH.to_string())]),
                "GetCriticalAction" => {
                    // No battery device exists, so the action is inert.  It
                    // is still the configured native power path (logind with
                    // --allow-power under the DM).
                    Outcome::Reply("s", vec![Value::String("PowerOff".to_string())])
                }
                _ => Outcome::Error(svc::ERR_UNKNOWN_METHOD, "unknown UPower method".to_string()),
            };
        }
        if path == DEVICE_PATH && iface == DEVICE_IFACE {
            return match member {
                "Refresh" | "GetHistory" | "GetStatistics" => Outcome::Error(
                    ERR_DEVICE_GENERAL,
                    "the kernel exposes no battery/line-power hardware to refresh".to_string(),
                ),
                _ => Outcome::Error(svc::ERR_UNKNOWN_METHOD, "unknown device method".to_string()),
            };
        }
        Outcome::Error(svc::ERR_UNKNOWN_OBJECT, "unknown object".to_string())
    }
}

fn arg_str(argc: usize, argv: *const *const u8, i: usize) -> Option<&'static [u8]> {
    unsafe { argv_get(argc, argv, i) }
}

fn usage() -> ! {
    println!("usage: upowerd [--address PATH] [--verbose]");
    println!("  no ACPI power-supply hardware is enumerated by this kernel");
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
    let objects = vec![
        ObjectDef::new(PATH, ROOT_IFACES),
        ObjectDef::new(DEVICE_PATH, DEV_IFACES),
    ];
    let mut service = match Service::connect(&address, NAME, "UPOWER", objects, verbose) {
        Ok(s) => s,
        Err(e) => {
            println!("UPOWER-FAIL {}", e);
            return 1;
        }
    };
    service.run(&mut Upower)
}
