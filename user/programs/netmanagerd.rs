//! `netmanagerd`: native `org.freedesktop.NetworkManager` service.
//!
//! Every value is sampled from the live native network ABI:
//!
//!   * `SYS_NETCTL` GET gives presence/link source/IPv4 mask/gateway/DNS and
//!     lease counters;
//!   * `SYS_NETINFO` gives the hardware address, link flag and packet counters;
//!   * `SYS_HOSTNAME` gives the live UTS hostname.
//!
//! There is exactly one native interface (`eth0`) and no wireless stack, so
//! the object tree contains one wired Device and no synthetic Wi-Fi devices.
//! `ActivateConnection` re-runs a real bounded DHCP renew for a DHCP lease or
//! re-applies the live static address; `AddAndActivateConnection` accepts a
//! bounded manual IPv4 profile and programs the kernel.  `DeactivateConnection`
//! and profile persistence are honest `NotSupported` errors because the
//! native ABI has no address-teardown call and no `system-connections` store.
//!
//! Connectivity is `NONE` without an address and `LIMITED` with an address:
//! this service performs no captive-portal or Internet reachability probe, so
//! it never claims `FULL`.
//!
//! Usage: netmanagerd [--address PATH] [--verbose]

#![no_std]
#![no_main]

extern crate alloc;

include!("../userlib.rs");

include!("../settings_core.rs");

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

use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use crate::conn::Conn;
use crate::svc::{Handler, IfaceDef, MethodDef, ObjectDef, Outcome, PropDef, Service, SignalDef};
use crate::wire::{Message, Value};

const DEFAULT_ADDRESS: &[u8] = b"/run/dbus/system_bus_socket";
const NAME: &str = "org.freedesktop.NetworkManager";
const ROOT: &str = "/org/freedesktop/NetworkManager";
const IFACE: &str = "org.freedesktop.NetworkManager";
const DEV: &str = "/org/freedesktop/NetworkManager/Devices/1";
const DEV_IFACE: &str = "org.freedesktop.NetworkManager.Device";
const SETTINGS: &str = "/org/freedesktop/NetworkManager/Settings";
const SETTINGS_IFACE: &str = "org.freedesktop.NetworkManager.Settings";
const CONN: &str = "/org/freedesktop/NetworkManager/Settings/1";
const CONN_IFACE: &str = "org.freedesktop.NetworkManager.Settings.Connection";
const ACTIVE: &str = "/org/freedesktop/NetworkManager/ActiveConnection/1";
const ACTIVE_IFACE: &str = "org.freedesktop.NetworkManager.Connection.Active";
const IP4: &str = "/org/freedesktop/NetworkManager/IP4Config/1";
const IP4_IFACE: &str = "org.freedesktop.NetworkManager.IP4Config";
const DHCP4: &str = "/org/freedesktop/NetworkManager/DHCP4Config/1";
const DHCP4_IFACE: &str = "org.freedesktop.NetworkManager.DHCP4Config";

const ERR_UNKNOWN_DEVICE: &str = "org.freedesktop.NetworkManager.UnknownDevice";
const ERR_UNKNOWN_CONNECTION: &str = "org.freedesktop.NetworkManager.UnknownConnection";
const ERR_DEVICE_NOT_ACTIVE: &str = "org.freedesktop.NetworkManager.Device.NotActive";
const ERR_NOT_SUPPORTED: &str = "org.freedesktop.DBus.Error.NotSupported";
const ERR_ACCESS_DENIED: &str = "org.freedesktop.DBus.Error.AccessDenied";

const CONN_ID: &str = "Ferrum Wired";

const MANAGER_PROPS: &[PropDef] = &[
    svc::prop("Devices", "ao"),
    svc::prop("AllDevices", "ao"),
    svc::prop("NetworkingEnabled", "b"),
    svc::prop("WirelessEnabled", "b"),
    svc::prop("WirelessHardwareEnabled", "b"),
    svc::prop("Connectivity", "u"),
    svc::prop("PrimaryConnection", "o"),
    svc::prop("PrimaryConnectionType", "s"),
    svc::prop("ActivatingConnection", "o"),
    svc::prop("Startup", "b"),
    svc::prop("State", "u"),
    svc::prop("Metered", "u"),
    svc::prop("Version", "s"),
];

const MANAGER_METHODS: &[MethodDef] = &[
    svc::method("GetDevices", "", "ao"),
    svc::method("GetAllDevices", "", "ao"),
    svc::method("GetDeviceByIpIface", "s", "o"),
    svc::method("ActivateConnection", "ooo", "o"),
    svc::method("DeactivateConnection", "o", ""),
    svc::method("AddAndActivateConnection", "a{sa{sv}}oo", "oo"),
    svc::method("CheckConnectivity", "", "u"),
    svc::method("GetPermissions", "", "a{ss}"),
    svc::method("Enable", "b", ""),
    svc::method("Sleep", "b", ""),
];

const MANAGER_SIGNALS: &[SignalDef] = &[
    svc::signal("DeviceAdded", "o"),
    svc::signal("DeviceRemoved", "o"),
    svc::signal("StateChanged", "u"),
];

const DEVICE_PROPS: &[PropDef] = &[
    svc::prop("Udi", "s"),
    svc::prop("Interface", "s"),
    svc::prop("IpInterface", "s"),
    svc::prop("Driver", "s"),
    svc::prop("HwAddress", "s"),
    svc::prop("DeviceType", "u"),
    svc::prop("State", "u"),
    svc::prop("Managed", "b"),
    svc::prop("Autoconnect", "b"),
    svc::prop("ActiveConnection", "o"),
    svc::prop("AvailableConnections", "ao"),
    svc::prop("Ip4Config", "o"),
    svc::prop("Dhcp4Config", "o"),
    svc::prop("Ip6Config", "o"),
    svc::prop("Capabilities", "u"),
];

const DEVICE_METHODS: &[MethodDef] = &[
    svc::method("Disconnect", "", ""),
    svc::method("Delete", "", ""),
    svc::method("Reapply", "a{sa{sv}}tu", ""),
    svc::method("GetAppliedConnection", "u", "a{sa{sv}}a{sv}"),
];

const SETTINGS_PROPS: &[PropDef] = &[
    svc::prop("Hostname", "s"),
    svc::prop("CanModify", "b"),
    svc::prop("ConnectionsReadOnly", "b"),
];

const SETTINGS_METHODS: &[MethodDef] = &[
    svc::method("ListConnections", "", "ao"),
    svc::method("AddConnection", "a{sa{sv}}", "o"),
    svc::method("AddConnectionUnsaved", "a{sa{sv}}", "o"),
    svc::method("ReloadConnections", "", "b"),
    svc::method("SaveHostname", "s", ""),
];

const CONN_PROPS: &[PropDef] = &[svc::prop("Unsaved", "b"), svc::prop("Flags", "u")];

const CONN_METHODS: &[MethodDef] = &[
    svc::method("GetSettings", "", "a{sa{sv}}"),
    svc::method("GetSecrets", "s", "a{sa{sv}}"),
    svc::method("Update", "a{sa{sv}}", ""),
    svc::method("Update2", "a{sa{sv}}u", "a{sv}"),
    svc::method("Delete", "", ""),
    svc::method("GetAppliedConnection", "u", "a{sa{sv}}a{sv}"),
];

const ACTIVE_PROPS: &[PropDef] = &[
    svc::prop("Connection", "o"),
    svc::prop("SpecificObject", "o"),
    svc::prop("Id", "s"),
    svc::prop("Uuid", "s"),
    svc::prop("Type", "s"),
    svc::prop("Devices", "ao"),
    svc::prop("State", "u"),
    svc::prop("Default", "b"),
    svc::prop("Ip4Config", "o"),
    svc::prop("Dhcp4Config", "o"),
    svc::prop("Default6", "b"),
    svc::prop("Ip6Config", "o"),
    svc::prop("Vpn", "b"),
    svc::prop("Master", "o"),
];

const IP4_PROPS: &[PropDef] = &[
    svc::prop("Addresses", "aau"),
    svc::prop("AddressData", "aa{sv}"),
    svc::prop("Gateway", "s"),
    svc::prop("Nameservers", "au"),
    svc::prop("NameserverData", "aa{sv}"),
    svc::prop("Domains", "as"),
    svc::prop("Searches", "as"),
    svc::prop("DnsOptions", "as"),
    svc::prop("DnsPriority", "i"),
    svc::prop("WinsServers", "au"),
];

const DHCP_PROPS: &[PropDef] = &[svc::prop("Options", "a{sv}")];

static MANAGER_IFACE_DEF: IfaceDef = IfaceDef {
    name: IFACE,
    props: MANAGER_PROPS,
    methods: MANAGER_METHODS,
    signals: MANAGER_SIGNALS,
};
static DEVICE_IFACE_DEF: IfaceDef = IfaceDef {
    name: DEV_IFACE,
    props: DEVICE_PROPS,
    methods: DEVICE_METHODS,
    signals: &[],
};
static SETTINGS_IFACE_DEF: IfaceDef = IfaceDef {
    name: SETTINGS_IFACE,
    props: SETTINGS_PROPS,
    methods: SETTINGS_METHODS,
    signals: &[],
};
static CONN_IFACE_DEF: IfaceDef = IfaceDef {
    name: CONN_IFACE,
    props: CONN_PROPS,
    methods: CONN_METHODS,
    signals: &[],
};
static ACTIVE_IFACE_DEF: IfaceDef = IfaceDef {
    name: ACTIVE_IFACE,
    props: ACTIVE_PROPS,
    methods: &[],
    signals: &[],
};
static IP4_IFACE_DEF: IfaceDef = IfaceDef {
    name: IP4_IFACE,
    props: IP4_PROPS,
    methods: &[],
    signals: &[],
};
static DHCP_IFACE_DEF: IfaceDef = IfaceDef {
    name: DHCP4_IFACE,
    props: DHCP_PROPS,
    methods: &[],
    signals: &[],
};

static ROOT_IFACES: &[&IfaceDef] = &[&MANAGER_IFACE_DEF, &svc::OM_IFACE_DEF];
static DEV_IFACES: &[&IfaceDef] = &[&DEVICE_IFACE_DEF];
static SETTINGS_IFACES: &[&IfaceDef] = &[&SETTINGS_IFACE_DEF];
static CONN_IFACES: &[&IfaceDef] = &[&CONN_IFACE_DEF];
static ACTIVE_IFACES: &[&IfaceDef] = &[&ACTIVE_IFACE_DEF];
static IP4_IFACES: &[&IfaceDef] = &[&IP4_IFACE_DEF];
static DHCP_IFACES: &[&IfaceDef] = &[&DHCP_IFACE_DEF];

fn ip_text(v: u32) -> String {
    let o = v.to_be_bytes();
    format!("{}.{}.{}.{}", o[0], o[1], o[2], o[3])
}

fn mask_prefix(mask: u32) -> u32 {
    let mut n = 0u32;
    let mut m = mask;
    while m & 0x8000_0000 != 0 {
        n += 1;
        m <<= 1;
    }
    n
}

fn mac_text(mac: &[u8; 6]) -> String {
    format!(
        "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
    )
}

fn fnv64(data: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in data {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

fn uuid_for(machine_id: &str, ifname: &str) -> String {
    let a = fnv64(machine_id.as_bytes());
    let b = fnv64(ifname.as_bytes());
    let c = fnv64(format!("{}:{}", machine_id, ifname).as_bytes());
    let d = fnv64(b"ferrum-networkmanager");
    let h = format!("{:016x}{:016x}{:016x}{:016x}", a, b, c, d);
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

fn sv_dict(entries: Vec<(&'static str, &'static str, Value)>) -> Value {
    Value::Array(
        entries
            .into_iter()
            .map(|(k, sig, v)| {
                Value::Struct(vec![
                    Value::String(k.to_string()),
                    Value::Variant(sig.to_string(), Box::new(v)),
                ])
            })
            .collect(),
    )
}

fn ss_dict(entries: Vec<(&'static str, &'static str)>) -> Value {
    Value::Array(
        entries
            .into_iter()
            .map(|(k, v)| {
                Value::Struct(vec![
                    Value::String(k.to_string()),
                    Value::String(v.to_string()),
                ])
            })
            .collect(),
    )
}

fn variant_field<'a>(dict: &'a Value, key: &str) -> Option<(&'a str, &'a Value)> {
    let Value::Array(items) = dict else {
        return None;
    };
    for item in items {
        let Value::Struct(fields) = item else {
            continue;
        };
        if fields.len() != 2 {
            continue;
        }
        if fields[0].as_str() != Some(key) {
            continue;
        }
        if let Value::Variant(sig, v) = &fields[1] {
            return Some((sig.as_str(), v));
        }
    }
    None
}

fn dict_field<'a>(dict: &'a Value, key: &str) -> Option<&'a Value> {
    variant_field(dict, key).map(|(_, v)| v)
}

#[derive(Clone)]
struct Snap {
    present: bool,
    link: bool,
    source: u32,
    ip: u32,
    mask: u32,
    gw: u32,
    dns: u32,
    lease: u32,
    server: u32,
    attempts: u32,
    failures: u32,
    mac: [u8; 6],
    ifname: String,
    hostname: String,
}

impl Snap {
    fn read() -> Snap {
        let mut r = NetCtlResp::zeroed();
        let _ = netctl_get(&mut r);
        let mut ni = NetInfo::zeroed();
        let _ = netinfo(&mut ni);
        let mut hb = [0u8; 64];
        let hostname = match hostname_get(&mut hb) {
            Ok(n) => core::str::from_utf8(&hb[..n]).unwrap_or("").to_string(),
            Err(_) => String::new(),
        };
        Snap {
            present: r.present != 0,
            link: r.link != 0,
            source: r.source,
            ip: r.ip,
            mask: r.mask,
            gw: r.gw,
            dns: r.dns,
            lease: r.lease_remaining_s,
            server: r.dhcp_server,
            attempts: r.dhcp_attempts,
            failures: r.dhcp_failures,
            mac: ni.mac,
            ifname: if r.present != 0 { "eth0".to_string() } else { String::new() },
            hostname,
        }
    }

    fn active(&self) -> bool {
        self.present && self.link && self.ip != 0
    }

    fn state(&self) -> u32 {
        if !self.present || !self.link || self.ip == 0 {
            20 // NM_STATE_DISCONNECTED
        } else if self.gw != 0 {
            60 // NM_STATE_CONNECTED_SITE (no Internet probe)
        } else {
            50 // NM_STATE_CONNECTED_LOCAL
        }
    }

    fn device_state(&self) -> u32 {
        if self.active() {
            100 // NM_DEVICE_STATE_ACTIVATED
        } else {
            30 // NM_DEVICE_STATE_DISCONNECTED
        }
    }

    fn connectivity(&self) -> u32 {
        if self.active() {
            3 // LIMITED: address configured, reachability not probed
        } else {
            1 // NONE
        }
    }

    fn fp(&self) -> String {
        format!(
            "{} {} {} {} {} {} {} {} {} {}",
            self.present,
            self.link,
            self.source,
            self.ip,
            self.mask,
            self.gw,
            self.dns,
            self.server,
            self.ifname,
            self.hostname
        )
    }
}

struct NetManager {
    snap: Snap,
    last_fp: String,
    last_state: u32,
    next_poll: u64,
    uuid: String,
}

impl NetManager {
    fn new() -> NetManager {
        let snap = Snap::read();
        NetManager {
            last_fp: snap.fp(),
            last_state: snap.state(),
            snap,
            next_poll: 0,
            uuid: String::new(),
        }
    }

    fn ensure_uuid(&mut self, conn: &Conn) {
        if self.uuid.is_empty() {
            self.uuid = uuid_for(conn.machine_id(), "eth0");
        }
    }

    fn apply_live(&mut self) -> Result<(), (String, String)> {
        let mut out = NetCtlResp::zeroed();
        let rc = if self.snap.source == NETCTL_SOURCE_DHCP {
            netctl_dhcp(5_000, &mut out)
        } else {
            netctl_set(
                self.snap.ip.to_be_bytes(),
                mask_prefix(self.snap.mask) as u8,
                self.snap.gw.to_be_bytes(),
                self.snap.dns.to_be_bytes(),
                &mut out,
            )
        };
        if rc < 0 {
            return Err((
                ERR_DEVICE_NOT_ACTIVE.to_string(),
                format!("native network activation failed ({})", Dec(rc as i64)),
            ));
        }
        self.snap = Snap::read();
        self.last_fp = self.snap.fp();
        self.last_state = self.snap.state();
        if !self.snap.active() {
            return Err((
                ERR_DEVICE_NOT_ACTIVE.to_string(),
                "the interface did not obtain an IPv4 address".to_string(),
            ));
        }
        Ok(())
    }

    fn settings_value(&mut self, conn: &Conn) -> Value {
        self.ensure_uuid(conn);
        let connection = sv_dict(vec![
            ("id", "s", Value::String(CONN_ID.to_string())),
            ("uuid", "s", Value::String(self.uuid.clone())),
            ("type", "s", Value::String("802-3-ethernet".to_string())),
            ("autoconnect", "b", Value::Bool(true)),
        ]);
        let mut ipv4 = vec![
            (
                "method",
                "s",
                Value::String(if self.snap.source == NETCTL_SOURCE_DHCP {
                    "auto".to_string()
                } else {
                    "manual".to_string()
                }),
            ),
            ("may-fail", "b", Value::Bool(false)),
        ];
        if self.snap.source != NETCTL_SOURCE_DHCP && self.snap.ip != 0 {
            ipv4.push((
                "address-data",
                "aau",
                Value::Array(vec![Value::Array(vec![
                    Value::U32(self.snap.ip),
                    Value::U32(mask_prefix(self.snap.mask)),
                ])]),
            ));
            ipv4.push(("gateway", "s", Value::String(ip_text(self.snap.gw))));
            if self.snap.dns != 0 {
                ipv4.push((
                    "dns-data",
                    "aau",
                    Value::Array(vec![Value::Array(vec![Value::U32(self.snap.dns)])]),
                ));
            }
        }
        let ethernet = sv_dict(vec![
            (
                "mac-address",
                "ay",
                Value::Array(self.snap.mac.iter().map(|b| Value::Byte(*b)).collect()),
            ),
            (
                "assigned-mac-address",
                "s",
                Value::String("preserve".to_string()),
            ),
        ]);
        let proxy = sv_dict(vec![("method", "s", Value::String("none".to_string()))]);
        let ipv6 = sv_dict(vec![("method", "s", Value::String("disabled".to_string()))]);
        Value::Array(vec![
            Value::Struct(vec![Value::String("connection".to_string()), connection]),
            Value::Struct(vec![
                Value::String("ipv4".to_string()),
                sv_dict(ipv4),
            ]),
            Value::Struct(vec![Value::String("ipv6".to_string()), ipv6]),
            Value::Struct(vec![Value::String("ethernet".to_string()), ethernet]),
            Value::Struct(vec![Value::String("proxy".to_string()), proxy]),
        ])
    }

    fn apply_manual(&mut self, dict: &Value) -> Result<(), (String, String)> {
        let ipv4 = dict_field(dict, "ipv4").ok_or_else(|| {
            (
                svc::ERR_INVALID_ARGS.to_string(),
                "connection has no ipv4 setting".to_string(),
            )
        })?;
        let method = dict_field(ipv4, "method")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                (
                    svc::ERR_INVALID_ARGS.to_string(),
                    "ipv4.method is required".to_string(),
                )
            })?;
        if method == "auto" {
            return self.apply_live();
        }
        if method != "manual" {
            return Err((
                ERR_NOT_SUPPORTED.to_string(),
                format!("ipv4.method={} is not supported", method),
            ));
        }
        let addrs = dict_field(ipv4, "address-data")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                (
                    svc::ERR_INVALID_ARGS.to_string(),
                    "manual ipv4 requires address-data".to_string(),
                )
            })?;
        let first = addrs.first().and_then(Value::as_array).ok_or_else(|| {
            (
                svc::ERR_INVALID_ARGS.to_string(),
                "address-data is empty".to_string(),
            )
        })?;
        if first.len() < 2 {
            return Err((
                svc::ERR_INVALID_ARGS.to_string(),
                "address-data entry is not (address, prefix)".to_string(),
            ));
        }
        let ip = first[0].as_u32().ok_or_else(|| {
            (
                svc::ERR_INVALID_ARGS.to_string(),
                "address-data address is not u32".to_string(),
            )
        })?;
        let prefix = first[1].as_u32().unwrap_or(32) as u8;
        if ip == 0 || !(1..=32).contains(&prefix) {
            return Err((
                svc::ERR_INVALID_ARGS.to_string(),
                "invalid manual IPv4 address/prefix".to_string(),
            ));
        }
        let gw = dict_field(ipv4, "gateway")
            .and_then(Value::as_str)
            .and_then(|s| parse_ipv4(s.as_bytes()))
            .unwrap_or(0);
        let dns = dict_field(ipv4, "dns-data")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(Value::as_u32)
            .unwrap_or(0);
        let mut out = NetCtlResp::zeroed();
        let rc = netctl_set(
            ip.to_be_bytes(),
            prefix,
            gw.to_be_bytes(),
            dns.to_be_bytes(),
            &mut out,
        );
        if rc < 0 {
            return Err((
                ERR_DEVICE_NOT_ACTIVE.to_string(),
                format!("netctl SET failed ({})", Dec(rc as i64)),
            ));
        }
        self.snap = Snap::read();
        self.last_fp = self.snap.fp();
        self.last_state = self.snap.state();
        if !self.snap.active() {
            return Err((
                ERR_DEVICE_NOT_ACTIVE.to_string(),
                "static activation did not produce a live address".to_string(),
            ));
        }
        Ok(())
    }

    fn manager_prop(&mut self, conn: &Conn, name: &str) -> Option<(&'static str, Value)> {
        self.ensure_uuid(conn);
        let active = self.snap.active();
        Some(match name {
            "Devices" | "AllDevices" => (
                "ao",
                Value::Array(if self.snap.present {
                    vec![Value::ObjectPath(DEV.to_string())]
                } else {
                    Vec::new()
                }),
            ),
            "NetworkingEnabled" => ("b", Value::Bool(self.snap.present)),
            "WirelessEnabled" | "WirelessHardwareEnabled" => ("b", Value::Bool(false)),
            "Connectivity" => ("u", Value::U32(self.snap.connectivity())),
            "PrimaryConnection" => (
                "o",
                Value::ObjectPath(if active { ACTIVE } else { "/" }.to_string()),
            ),
            "PrimaryConnectionType" => (
                "s",
                Value::String(if active { "802-3-ethernet" } else { "" }.to_string()),
            ),
            "ActivatingConnection" => ("o", Value::ObjectPath("/".to_string())),
            "Startup" => ("b", Value::Bool(false)),
            "State" => ("u", Value::U32(self.snap.state())),
            "Metered" => ("u", Value::U32(0)),
            "Version" => ("s", Value::String("0.1-ferrum".to_string())),
            _ => return None,
        })
    }

    fn device_prop(&mut self, conn: &Conn, name: &str) -> Option<(&'static str, Value)> {
        self.ensure_uuid(conn);
        let active = self.snap.active();
        Some(match name {
            "Udi" => (
                "s",
                Value::String(format!("ferrum:net:{}", self.snap.ifname)),
            ),
            "Interface" => ("s", Value::String(self.snap.ifname.clone())),
            "IpInterface" => (
                "s",
                Value::String(if active { self.snap.ifname.clone() } else { String::new() }),
            ),
            // The kernel does not publish a PCI driver name to userland.
            "Driver" => ("s", Value::String(String::new())),
            "HwAddress" => ("s", Value::String(mac_text(&self.snap.mac))),
            "DeviceType" => ("u", Value::U32(1)),
            "State" => ("u", Value::U32(self.snap.device_state())),
            "Managed" => ("b", Value::Bool(true)),
            "Autoconnect" => ("b", Value::Bool(true)),
            "ActiveConnection" => (
                "o",
                Value::ObjectPath(if active { ACTIVE } else { "/" }.to_string()),
            ),
            "AvailableConnections" => (
                "ao",
                Value::Array(if self.snap.present {
                    vec![Value::ObjectPath(CONN.to_string())]
                } else {
                    Vec::new()
                }),
            ),
            "Ip4Config" => (
                "o",
                Value::ObjectPath(if active { IP4 } else { "/" }.to_string()),
            ),
            "Dhcp4Config" => (
                "o",
                Value::ObjectPath(
                    if active && self.snap.source == NETCTL_SOURCE_DHCP {
                        DHCP4
                    } else {
                        "/"
                    }
                    .to_string(),
                ),
            ),
            "Ip6Config" => ("o", Value::ObjectPath("/".to_string())),
            "Capabilities" => ("u", Value::U32(1)),
            _ => return None,
        })
    }

    fn settings_prop(&mut self, conn: &Conn, name: &str) -> Option<(&'static str, Value)> {
        self.ensure_uuid(conn);
        Some(match name {
            "Hostname" => ("s", Value::String(self.snap.hostname.clone())),
            "CanModify" => ("b", Value::Bool(true)),
            "ConnectionsReadOnly" => ("b", Value::Bool(true)),
            _ => return None,
        })
    }

    fn conn_prop(&mut self, conn: &Conn, name: &str) -> Option<(&'static str, Value)> {
        self.ensure_uuid(conn);
        Some(match name {
            "Unsaved" => ("b", Value::Bool(true)),
            "Flags" => ("u", Value::U32(0)),
            _ => return None,
        })
    }

    fn active_prop(&mut self, conn: &Conn, name: &str) -> Option<(&'static str, Value)> {
        self.ensure_uuid(conn);
        let active = self.snap.active();
        Some(match name {
            "Connection" => ("o", Value::ObjectPath(CONN.to_string())),
            "SpecificObject" => ("o", Value::ObjectPath("/".to_string())),
            "Id" => ("s", Value::String(CONN_ID.to_string())),
            "Uuid" => ("s", Value::String(self.uuid.clone())),
            "Type" => ("s", Value::String("802-3-ethernet".to_string())),
            "Devices" => ("ao", Value::Array(vec![Value::ObjectPath(DEV.to_string())])),
            "State" => ("u", Value::U32(if active { 2 } else { 4 })),
            "Default" => ("b", Value::Bool(active)),
            "Ip4Config" => (
                "o",
                Value::ObjectPath(if active { IP4 } else { "/" }.to_string()),
            ),
            "Dhcp4Config" => (
                "o",
                Value::ObjectPath(
                    if active && self.snap.source == NETCTL_SOURCE_DHCP {
                        DHCP4
                    } else {
                        "/"
                    }
                    .to_string(),
                ),
            ),
            "Default6" => ("b", Value::Bool(false)),
            "Ip6Config" => ("o", Value::ObjectPath("/".to_string())),
            "Vpn" => ("b", Value::Bool(false)),
            "Master" => ("o", Value::ObjectPath("/".to_string())),
            _ => return None,
        })
    }

    fn ip4_prop(&mut self, conn: &Conn, name: &str) -> Option<(&'static str, Value)> {
        self.ensure_uuid(conn);
        let active = self.snap.active();
        Some(match name {
            "Addresses" => (
                "aau",
                Value::Array(if active {
                    vec![Value::Array(vec![
                        Value::U32(self.snap.ip),
                        Value::U32(mask_prefix(self.snap.mask)),
                        Value::U32(self.snap.gw),
                    ])]
                } else {
                    Vec::new()
                }),
            ),
            "AddressData" => (
                "aa{sv}",
                Value::Array(if active {
                    vec![sv_dict(vec![
                        ("address", "s", Value::String(ip_text(self.snap.ip))),
                        ("prefix", "u", Value::U32(mask_prefix(self.snap.mask))),
                    ])]
                } else {
                    Vec::new()
                }),
            ),
            "Gateway" => (
                "s",
                Value::String(if active && self.snap.gw != 0 {
                    ip_text(self.snap.gw)
                } else {
                    String::new()
                }),
            ),
            "Nameservers" => (
                "au",
                Value::Array(if active && self.snap.dns != 0 {
                    vec![Value::U32(self.snap.dns)]
                } else {
                    Vec::new()
                }),
            ),
            "NameserverData" => (
                "aa{sv}",
                Value::Array(if active && self.snap.dns != 0 {
                    vec![sv_dict(vec![(
                        "address",
                        "s",
                        Value::String(ip_text(self.snap.dns)),
                    )])]
                } else {
                    Vec::new()
                }),
            ),
            "Domains" | "Searches" | "DnsOptions" => ("as", Value::Array(Vec::new())),
            "DnsPriority" => ("i", Value::I32(0)),
            "WinsServers" => ("au", Value::Array(Vec::new())),
            _ => return None,
        })
    }

    fn dhcp_prop(&mut self, conn: &Conn, name: &str) -> Option<(&'static str, Value)> {
        self.ensure_uuid(conn);
        if name != "Options" {
            return None;
        }
        let mut entries = Vec::new();
        if self.snap.active() && self.snap.source == NETCTL_SOURCE_DHCP {
            if self.snap.server != 0 {
                entries.push((
                    "dhcp-server-identifier",
                    "s",
                    Value::String(ip_text(self.snap.server)),
                ));
            }
            if self.snap.gw != 0 {
                entries.push(("routers", "s", Value::String(ip_text(self.snap.gw))));
            }
            if self.snap.dns != 0 {
                entries.push((
                    "domain_name_servers",
                    "s",
                    Value::String(ip_text(self.snap.dns)),
                ));
            }
            if self.snap.lease != 0 {
                entries.push((
                    "ip_address_lease_time",
                    "u",
                    Value::U32(self.snap.lease),
                ));
            }
        }
        Some(("a{sv}", sv_dict(entries)))
    }

    fn emit_changes(&mut self, conn: &mut Conn, old_state: u32) {
        let active = self.snap.active();
        let mut root = vec![
            (
                "State",
                "u",
                Value::U32(self.snap.state()),
            ),
            (
                "Connectivity",
                "u",
                Value::U32(self.snap.connectivity()),
            ),
            (
                "NetworkingEnabled",
                "b",
                Value::Bool(self.snap.present),
            ),
            (
                "PrimaryConnection",
                "o",
                Value::ObjectPath(if active { ACTIVE } else { "/" }.to_string()),
            ),
            (
                "PrimaryConnectionType",
                "s",
                Value::String(if active { "802-3-ethernet" } else { "" }.to_string()),
            ),
        ];
        root.push((
            "Devices",
            "ao",
            Value::Array(if self.snap.present {
                vec![Value::ObjectPath(DEV.to_string())]
            } else {
                Vec::new()
            }),
        ));
        let _ = svc::emit_props(conn, ROOT, IFACE, root);
        let mac = mac_text(&self.snap.mac);
        let _ = svc::emit_props(
            conn,
            DEV,
            DEV_IFACE,
            vec![
                ("State", "u", Value::U32(self.snap.device_state())),
                (
                    "IpInterface",
                    "s",
                    Value::String(if active { self.snap.ifname.clone() } else { String::new() }),
                ),
                ("HwAddress", "s", Value::String(mac)),
                (
                    "ActiveConnection",
                    "o",
                    Value::ObjectPath(if active { ACTIVE } else { "/" }.to_string()),
                ),
                (
                    "Ip4Config",
                    "o",
                    Value::ObjectPath(if active { IP4 } else { "/" }.to_string()),
                ),
                (
                    "Dhcp4Config",
                    "o",
                    Value::ObjectPath(
                        if active && self.snap.source == NETCTL_SOURCE_DHCP {
                            DHCP4
                        } else {
                            "/"
                        }
                        .to_string(),
                    ),
                ),
            ],
        );
        let _ = svc::emit_props(
            conn,
            ACTIVE,
            ACTIVE_IFACE,
            vec![(
                "State",
                "u",
                Value::U32(if active { 2 } else { 4 }),
            )],
        );
        let _ = svc::emit_props(
            conn,
            IP4,
            IP4_IFACE,
            vec![
                (
                    "Addresses",
                    "aau",
                    Value::Array(if active {
                        vec![Value::Array(vec![
                            Value::U32(self.snap.ip),
                            Value::U32(mask_prefix(self.snap.mask)),
                            Value::U32(self.snap.gw),
                        ])]
                    } else {
                        Vec::new()
                    }),
                ),
                (
                    "Gateway",
                    "s",
                    Value::String(if active && self.snap.gw != 0 {
                        ip_text(self.snap.gw)
                    } else {
                        String::new()
                    }),
                ),
            ],
        );
        let mut dhcp = Vec::new();
        if active && self.snap.source == NETCTL_SOURCE_DHCP {
            if self.snap.server != 0 {
                dhcp.push((
                    "dhcp-server-identifier",
                    "s",
                    Value::String(ip_text(self.snap.server)),
                ));
            }
            if self.snap.gw != 0 {
                dhcp.push(("routers", "s", Value::String(ip_text(self.snap.gw))));
            }
            if self.snap.dns != 0 {
                dhcp.push((
                    "domain_name_servers",
                    "s",
                    Value::String(ip_text(self.snap.dns)),
                ));
            }
        }
        let _ = svc::emit_props(conn, DHCP4, DHCP4_IFACE, vec![("Options", "a{sv}", sv_dict(dhcp))]);
        let state = self.snap.state();
        if state != old_state {
            let _ = conn.emit(ROOT, IFACE, "StateChanged", "u", &[Value::U32(state)]);
        }
        println!(
            "NETWORKMANAGER-CHANGE state={} connectivity={} active={} ip={}",
            Dec(state as i64),
            Dec(self.snap.connectivity() as i64),
            if active { 1 } else { 0 },
            Dec(self.snap.ip as i64)
        );
    }
}

impl Handler for NetManager {
    fn get_property(
        &mut self,
        conn: &mut Conn,
        path: &str,
        iface: &str,
        name: &str,
    ) -> Option<(&'static str, Value)> {
        if path == ROOT && iface == IFACE {
            return self.manager_prop(conn, name);
        }
        if path == DEV && iface == DEV_IFACE {
            return self.device_prop(conn, name);
        }
        if path == SETTINGS && iface == SETTINGS_IFACE {
            return self.settings_prop(conn, name);
        }
        if path == CONN && iface == CONN_IFACE {
            return self.conn_prop(conn, name);
        }
        if path == ACTIVE && iface == ACTIVE_IFACE {
            return self.active_prop(conn, name);
        }
        if path == IP4 && iface == IP4_IFACE {
            return self.ip4_prop(conn, name);
        }
        if path == DHCP4 && iface == DHCP4_IFACE {
            return self.dhcp_prop(conn, name);
        }
        None
    }

    fn call(
        &mut self,
        conn: &mut Conn,
        msg: &Message,
        path: &str,
        iface: &str,
        member: &str,
        vals: &[Value],
    ) -> Outcome {
        if path == ROOT && iface == IFACE {
            return match member {
                "GetDevices" | "GetAllDevices" => Outcome::Reply(
                    "ao",
                    vec![Value::Array(if self.snap.present {
                        vec![Value::ObjectPath(DEV.to_string())]
                    } else {
                        Vec::new()
                    })],
                ),
                "GetDeviceByIpIface" => {
                    let Some(name) = vals.first().and_then(Value::as_str) else {
                        return Outcome::Error(
                            svc::ERR_INVALID_ARGS,
                            "GetDeviceByIpIface(s)".to_string(),
                        );
                    };
                    if self.snap.present && name == self.snap.ifname {
                        Outcome::Reply("o", vec![Value::ObjectPath(DEV.to_string())])
                    } else {
                        Outcome::Error(
                            ERR_UNKNOWN_DEVICE,
                            format!("no device with ip interface {}", name),
                        )
                    }
                }
                "ActivateConnection" => {
                    if vals.len() != 3 {
                        return Outcome::Error(
                            svc::ERR_INVALID_ARGS,
                            "ActivateConnection(ooo)".to_string(),
                        );
                    }
                    let connection = vals[0].as_str().unwrap_or("");
                    let device = vals[1].as_str().unwrap_or("");
                    let specific = vals[2].as_str().unwrap_or("");
                    if connection != CONN && connection != "/" {
                        return Outcome::Error(
                            ERR_UNKNOWN_CONNECTION,
                            format!("unknown connection {}", connection),
                        );
                    }
                    if device != DEV && device != "/" {
                        return Outcome::Error(
                            ERR_UNKNOWN_DEVICE,
                            format!("unknown device {}", device),
                        );
                    }
                    if specific != "/" {
                        return Outcome::Error(
                            ERR_NOT_SUPPORTED,
                            "specific_object is not supported".to_string(),
                        );
                    }
                    match self.apply_live() {
                        Ok(()) => Outcome::Reply("o", vec![Value::ObjectPath(ACTIVE.to_string())]),
                        Err((name, text)) => Outcome::Error(if name == ERR_DEVICE_NOT_ACTIVE {
                            ERR_DEVICE_NOT_ACTIVE
                        } else {
                            ERR_UNKNOWN_CONNECTION
                        }, text),
                    }
                }
                "DeactivateConnection" => Outcome::Error(
                    ERR_NOT_SUPPORTED,
                    "the native netctl ABI has no address teardown; "
                        .to_string()
                        + "the live lease cannot be deactivated",
                ),
                "AddAndActivateConnection" => {
                    if vals.len() != 3 {
                        return Outcome::Error(
                            svc::ERR_INVALID_ARGS,
                            "AddAndActivateConnection(a{sa{sv}}oo)".to_string(),
                        );
                    }
                    let device = vals[1].as_str().unwrap_or("");
                    if device != DEV && device != "/" {
                        return Outcome::Error(
                            ERR_UNKNOWN_DEVICE,
                            format!("unknown device {}", device),
                        );
                    }
                    match self.apply_manual(&vals[0]) {
                        Ok(()) => Outcome::Reply(
                            "oo",
                            vec![
                                Value::ObjectPath(CONN.to_string()),
                                Value::ObjectPath(ACTIVE.to_string()),
                            ],
                        ),
                        Err((name, text)) => Outcome::Error(if name == ERR_DEVICE_NOT_ACTIVE {
                            ERR_DEVICE_NOT_ACTIVE
                        } else {
                            ERR_NOT_SUPPORTED
                        }, text),
                    }
                }
                "CheckConnectivity" => Outcome::Reply("u", vec![Value::U32(self.snap.connectivity())]),
                "GetPermissions" => {
                    let uid = match svc::caller_uid_of(conn, msg) {
                        Ok(u) => u,
                        Err(e) => return Outcome::Error(svc::ERR_FAILED, e),
                    };
                    let answer = if uid == 0 { "yes" } else { "no" };
                    let entries = vec![
                        (
                            "org.freedesktop.NetworkManager.network-control",
                            answer,
                        ),
                        (
                            "org.freedesktop.NetworkManager.settings.modify.system",
                            answer,
                        ),
                        (
                            "org.freedesktop.NetworkManager.settings.modify.hostname",
                            answer,
                        ),
                    ];
                    Outcome::Reply("a{ss}", vec![ss_dict(entries)])
                }
                "Enable" => {
                    let Some(on) = vals.first().and_then(Value::as_bool) else {
                        return Outcome::Error(svc::ERR_INVALID_ARGS, "Enable(b)".to_string());
                    };
                    if on && self.snap.present {
                        Outcome::Reply("", Vec::new())
                    } else if !on {
                        Outcome::Error(
                            ERR_NOT_SUPPORTED,
                            "the kernel has no networking disable switch".to_string(),
                        )
                    } else {
                        Outcome::Error(ERR_UNKNOWN_DEVICE, "no usable NIC is present".to_string())
                    }
                }
                "Sleep" => Outcome::Error(
                    ERR_NOT_SUPPORTED,
                    "the kernel has no system sleep state".to_string(),
                ),
                _ => Outcome::Error(svc::ERR_UNKNOWN_METHOD, "unknown Manager method".to_string()),
            };
        }
        if path == DEV && iface == DEV_IFACE {
            return Outcome::Error(
                ERR_NOT_SUPPORTED,
                "the native netctl ABI cannot disconnect or delete the live device".to_string(),
            );
        }
        if path == SETTINGS && iface == SETTINGS_IFACE {
            return match member {
                "ListConnections" => Outcome::Reply(
                    "ao",
                    vec![Value::Array(if self.snap.present {
                        vec![Value::ObjectPath(CONN.to_string())]
                    } else {
                        Vec::new()
                    })],
                ),
                "AddConnection" | "AddConnectionUnsaved" => Outcome::Error(
                    ERR_NOT_SUPPORTED,
                    "there is no persistent system-connections store; use "
                        .to_string()
                        + "AddAndActivateConnection for an unsaved live profile",
                ),
                "ReloadConnections" => Outcome::Reply("b", vec![Value::Bool(false)]),
                "SaveHostname" => {
                    let Some(name) = vals.first().and_then(Value::as_str) else {
                        return Outcome::Error(svc::ERR_INVALID_ARGS, "SaveHostname(s)".to_string());
                    };
                    if !valid_hostname(name.as_bytes()) {
                        return Outcome::Error(
                            svc::ERR_INVALID_ARGS,
                            "invalid hostname".to_string(),
                        );
                    }
                    let uid = match svc::caller_uid_of(conn, msg) {
                        Ok(u) => u,
                        Err(e) => return Outcome::Error(svc::ERR_FAILED, e),
                    };
                    if uid != 0 {
                        return Outcome::Error(
                            ERR_ACCESS_DENIED,
                            "only uid 0 may change the hostname".to_string(),
                        );
                    }
                    let old = self.snap.hostname.clone();
                    let rc = hostname_set(name.as_bytes());
                    if rc < 0 {
                        return Outcome::Error(
                            svc::ERR_FAILED,
                            format!("hostname_set failed ({})", Dec(rc as i64)),
                        );
                    }
                    let mut load = load_settings();
                    if !load.settings.set(b"hostname", name.as_bytes())
                        || save_settings(&load.settings) < 0
                    {
                        let _ = hostname_set(old.as_bytes());
                        return Outcome::Error(
                            svc::ERR_FAILED,
                            "hostname changed in the UTS namespace but settings.conf "
                                .to_string()
                                + "could not be updated; restored the old name",
                        );
                    }
                    self.snap = Snap::read();
                    let _ = svc::emit_props(
                        conn,
                        SETTINGS,
                        SETTINGS_IFACE,
                        vec![("Hostname", "s", Value::String(self.snap.hostname.clone()))],
                    );
                    Outcome::Reply("", Vec::new())
                }
                _ => Outcome::Error(
                    svc::ERR_UNKNOWN_METHOD,
                    "unknown Settings method".to_string(),
                ),
            };
        }
        if path == CONN && iface == CONN_IFACE {
            return match member {
                "GetSettings" => Outcome::Reply("a{sa{sv}}", vec![self.settings_value(conn)]),
                "GetSecrets" => Outcome::Reply("a{sa{sv}}", vec![Value::Array(Vec::new())]),
                "Update" | "Update2" | "Delete" => Outcome::Error(
                    ERR_NOT_SUPPORTED,
                    "the unsaved live profile cannot be modified or deleted".to_string(),
                ),
                _ => Outcome::Error(svc::ERR_UNKNOWN_METHOD, "unknown Connection method".to_string()),
            };
        }
        if path == ACTIVE || path == IP4 || path == DHCP4 {
            return Outcome::Error(svc::ERR_UNKNOWN_METHOD, "no methods on this object".to_string());
        }
        Outcome::Error(svc::ERR_UNKNOWN_OBJECT, "unknown object".to_string())
    }

    fn tick(&mut self, conn: &mut Conn) {
        let now = os::now_ms();
        if now < self.next_poll {
            return;
        }
        self.next_poll = now.saturating_add(1000);
        let snap = Snap::read();
        let fp = snap.fp();
        if fp == self.last_fp {
            return;
        }
        let old_state = self.last_state;
        self.snap = snap;
        self.last_fp = fp;
        self.last_state = self.snap.state();
        self.emit_changes(conn, old_state);
    }
}

fn arg_str(argc: usize, argv: *const *const u8, i: usize) -> Option<&'static [u8]> {
    unsafe { argv_get(argc, argv, i) }
}

fn usage() -> ! {
    println!("usage: netmanagerd [--address PATH] [--verbose]");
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
        ObjectDef::new(ROOT, ROOT_IFACES),
        ObjectDef::new(DEV, DEV_IFACES),
        ObjectDef::new(SETTINGS, SETTINGS_IFACES),
        ObjectDef::new(CONN, CONN_IFACES),
        ObjectDef::new(ACTIVE, ACTIVE_IFACES),
        ObjectDef::new(IP4, IP4_IFACES),
        ObjectDef::new(DHCP4, DHCP_IFACES),
    ];
    let mut service = match Service::connect(&address, NAME, "NETWORKMANAGER", objects, verbose) {
        Ok(s) => s,
        Err(e) => {
            println!("NETWORKMANAGER-FAIL {}", e);
            return 1;
        }
    };
    let mut handler = NetManager::new();
    service.run(&mut handler)
}
