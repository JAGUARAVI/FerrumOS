//! `portald`: native `org.freedesktop.portal.Desktop` service.
//!
//! This is the session-bus desktop portal for the two interfaces GTK/GNOME
//! actually use without extra UI: `org.freedesktop.portal.Settings` (version
//! 2) and `org.freedesktop.portal.NetworkMonitor` (version 2).  Settings are
//! read live from the shared `/disk/etc/ferrum/settings.conf` store and the
//! real GTK 3 `settings.ini`/`GTK_THEME` environment; network state is sampled
//! from `SYS_NETCTL`.  `SettingChanged` and `changed` are emitted only when a
//! sampled value actually changes.
//!
//! Screenshot, file-chooser, screen-cast, notification, inhibit, OpenURI and
//! account portals are deliberately **not advertised**: this image has no
//! compositor screencopy protocol, no portal file dialog and no cross-process
//! image pipeline, so methods that would need them are absent rather than
//! returning a fabricated success.  `Screenshot`/`FileChooser` calls therefore
//! get the standard `UnknownInterface` error and toolkits keep their own
//! fallback (GTK is not sandboxed in this image).
//!
//! Usage: portald [--address PATH] [--verbose]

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

const DEFAULT_ADDRESS: &[u8] = b"/run/dbus/session_bus_socket";
const NAME: &str = "org.freedesktop.portal.Desktop";
const PATH: &str = "/org/freedesktop/portal/desktop";
const SETTINGS_IFACE: &str = "org.freedesktop.portal.Settings";
const NET_IFACE: &str = "org.freedesktop.portal.NetworkMonitor";
const ERR_NOT_FOUND: &str = "org.freedesktop.portal.Error.NotFound";
const ERR_NOT_SUPPORTED: &str = "org.freedesktop.DBus.Error.NotSupported";
const ERR_INVALID_ARGS: &str = "org.freedesktop.DBus.Error.InvalidArgs";

const SETTINGS_PROPS: &[PropDef] = &[svc::prop("version", "u")];
const SETTINGS_METHODS: &[MethodDef] = &[
    svc::method("Read", "ss", "v"),
    svc::method("ReadOne", "ss", "v"),
    svc::method("ReadAll", "as", "a{sa{sv}}"),
];
const SETTINGS_SIGNALS: &[SignalDef] = &[svc::signal("SettingChanged", "ssv")];

const NET_PROPS: &[PropDef] = &[svc::prop("version", "u")];
const NET_METHODS: &[MethodDef] = &[
    svc::method("GetAvailable", "", "b"),
    svc::method("GetMetered", "", "b"),
    svc::method("GetConnectivity", "", "u"),
];
const NET_SIGNALS: &[SignalDef] = &[svc::signal("changed", "")];

static SETTINGS_DEF: IfaceDef = IfaceDef {
    name: SETTINGS_IFACE,
    props: SETTINGS_PROPS,
    methods: SETTINGS_METHODS,
    signals: SETTINGS_SIGNALS,
};
static NET_DEF: IfaceDef = IfaceDef {
    name: NET_IFACE,
    props: NET_PROPS,
    methods: NET_METHODS,
    signals: NET_SIGNALS,
};

static OBJECT_IFACES: &[&IfaceDef] = &[&SETTINGS_DEF, &NET_DEF];

fn gtk_ini(key: &str) -> Option<String> {
    for path in [
        b"/disk/etc/gtk-3.0/settings.ini".as_slice(),
        b"/etc/gtk-3.0/settings.ini".as_slice(),
    ] {
        let Some(text) = svc::read_text(path, 8192) else {
            continue;
        };
        for line in text.lines() {
            let line = line.trim();
            if line.starts_with('#') || line.starts_with('[') {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            if k.trim() == key {
                return Some(v.trim().to_string());
            }
        }
    }
    None
}

fn env_text(name: &[u8]) -> Option<String> {
    let v = env_lookup(name)?;
    core::str::from_utf8(v).ok().map(|s| s.to_string())
}

fn gtk_theme() -> String {
    if let Some(t) = env_text(b"GTK_THEME") {
        if !t.is_empty() {
            return t;
        }
    }
    gtk_ini("gtk-theme-name").unwrap_or_else(|| "Adwaita".to_string())
}

fn icon_theme() -> String {
    gtk_ini("gtk-icon-theme-name").unwrap_or_else(|| "Adwaita".to_string())
}

fn cursor_theme() -> String {
    gtk_ini("gtk-cursor-theme-name").unwrap_or_else(|| "Adwaita".to_string())
}

fn font_name() -> String {
    gtk_ini("gtk-font-name").unwrap_or_else(|| "Sans 10".to_string())
}

fn monospace_font() -> String {
    gtk_ini("gtk-monospace-font-name").unwrap_or_else(|| "Monospace 10".to_string())
}

fn animations_enabled() -> bool {
    match gtk_ini("gtk-enable-animations") {
        Some(v) => !matches!(v.as_str(), "false" | "0" | "no"),
        None => true,
    }
}

fn color_scheme() -> u32 {
    // The native desktop palette is dark (Nocturne/Ember); a toolkit asking the
    // portal should match the desktop, not the separate GTK theme.
    let load = load_settings();
    let theme = core::str::from_utf8(load.settings.theme()).unwrap_or("");
    if theme == "ferrum" || theme == "ember" || theme == "ferrum-nocturne" || theme == "ferrum-ember" {
        1
    } else if theme.is_empty() {
        0
    } else {
        0
    }
}

fn setting_value(namespace: &str, key: &str) -> Option<(&'static str, Value)> {
    match (namespace, key) {
        ("org.freedesktop.appearance", "color-scheme") => {
            Some(("u", Value::U32(color_scheme())))
        }
        ("org.freedesktop.appearance", "contrast") => Some(("u", Value::U32(0))),
        ("org.freedesktop.appearance", "reduced-motion") => Some(("u", Value::U32(0))),
        ("org.gnome.desktop.interface", "gtk-theme") => {
            Some(("s", Value::String(gtk_theme())))
        }
        ("org.gnome.desktop.interface", "icon-theme") => {
            Some(("s", Value::String(icon_theme())))
        }
        ("org.gnome.desktop.interface", "cursor-theme") => {
            Some(("s", Value::String(cursor_theme())))
        }
        ("org.gnome.desktop.interface", "font-name") => {
            Some(("s", Value::String(font_name())))
        }
        ("org.gnome.desktop.interface", "monospace-font-name") => {
            Some(("s", Value::String(monospace_font())))
        }
        ("org.gnome.desktop.interface", "text-scaling-factor") => {
            Some(("d", Value::F64(1.0)))
        }
        ("org.gnome.desktop.interface", "enable-animations") => {
            Some(("b", Value::Bool(animations_enabled())))
        }
        _ => None,
    }
}

fn names_match(pattern: &str, namespace: &str) -> bool {
    if pattern.is_empty() {
        return true;
    }
    if let Some(prefix) = pattern.strip_suffix('*') {
        return namespace.starts_with(prefix);
    }
    pattern == namespace
}

fn namespace_dict(namespace: &str) -> Vec<Value> {
    let mut out = Vec::new();
    let keys: &[&str] = match namespace {
        "org.freedesktop.appearance" => &["color-scheme", "contrast", "reduced-motion"],
        "org.gnome.desktop.interface" => &[
            "gtk-theme",
            "icon-theme",
            "cursor-theme",
            "font-name",
            "monospace-font-name",
            "text-scaling-factor",
            "enable-animations",
        ],
        _ => &[],
    };
    for key in keys {
        if let Some((sig, value)) = setting_value(namespace, key) {
            out.push(Value::Struct(vec![
                Value::String((*key).to_string()),
                Value::Variant(sig.to_string(), Box::new(value)),
            ]));
        }
    }
    out
}

#[derive(Clone)]
struct NetSnap {
    available: bool,
    connectivity: u32,
    link: bool,
    ip: u32,
    fp: String,
}

impl NetSnap {
    fn read() -> NetSnap {
        let mut r = NetCtlResp::zeroed();
        let _ = netctl_get(&mut r);
        let available = r.present != 0 && r.link != 0 && r.ip != 0;
        let connectivity = if !available {
            1 // local only / not configured
        } else if r.gw != 0 {
            2 // limited connectivity: no Internet reachability probe
        } else {
            1
        };
        NetSnap {
            available,
            connectivity,
            link: r.link != 0,
            ip: r.ip,
            fp: format!(
                "{} {} {} {} {} {}",
                r.present, r.link, r.source, r.ip, r.gw, r.dns
            ),
        }
    }
}

struct Portal {
    net: NetSnap,
    last_net_fp: String,
    last_scheme: u32,
    last_gtk_theme: String,
    last_icon_theme: String,
    next_net_poll: u64,
    next_settings_poll: u64,
}

impl Portal {
    fn new() -> Portal {
        let net = NetSnap::read();
        Portal {
            last_net_fp: net.fp.clone(),
            net,
            last_scheme: color_scheme(),
            last_gtk_theme: gtk_theme(),
            last_icon_theme: icon_theme(),
            next_net_poll: 0,
            next_settings_poll: 0,
        }
    }

    fn emit_net_changed(&mut self, conn: &mut Conn) {
        let _ = conn.emit(PATH, NET_IFACE, "changed", "", &[]);
        println!(
            "PORTAL-NET-CHANGE available={} connectivity={} link={} ip={}",
            if self.net.available { 1 } else { 0 },
            Dec(self.net.connectivity as i64),
            if self.net.link { 1 } else { 0 },
            Dec(self.net.ip as i64)
        );
    }

    fn emit_setting(&mut self, conn: &mut Conn, namespace: &str, key: &str, sig: &str, value: Value) {
        let _ = conn.emit(
            PATH,
            SETTINGS_IFACE,
            "SettingChanged",
            "ssv",
            &[
                Value::String(namespace.to_string()),
                Value::String(key.to_string()),
                Value::Variant(sig.to_string(), Box::new(value)),
            ],
        );
        println!("PORTAL-SETTING-CHANGE namespace={} key={}", namespace, key);
    }
}

impl Handler for Portal {
    fn get_property(
        &mut self,
        _conn: &mut Conn,
        path: &str,
        iface: &str,
        name: &str,
    ) -> Option<(&'static str, Value)> {
        if path != PATH {
            return None;
        }
        if iface == SETTINGS_IFACE && name == "version" {
            return Some(("u", Value::U32(2)));
        }
        if iface == NET_IFACE && name == "version" {
            return Some(("u", Value::U32(2)));
        }
        None
    }

    fn call(
        &mut self,
        conn: &mut Conn,
        _msg: &Message,
        path: &str,
        iface: &str,
        member: &str,
        vals: &[Value],
    ) -> Outcome {
        if path != PATH {
            return Outcome::Error(svc::ERR_UNKNOWN_OBJECT, "unknown object".to_string());
        }
        if iface == SETTINGS_IFACE {
            return match member {
                "Read" | "ReadOne" => {
                    if vals.len() != 2 {
                        return Outcome::Error(ERR_INVALID_ARGS, "Read(ss)".to_string());
                    }
                    let (Some(ns), Some(key)) = (vals[0].as_str(), vals[1].as_str()) else {
                        return Outcome::Error(ERR_INVALID_ARGS, "Read arguments".to_string());
                    };
                    let Some((sig, value)) = setting_value(ns, key) else {
                        return Outcome::Error(
                            ERR_NOT_FOUND,
                            format!("unknown setting {}.{}", ns, key),
                        );
                    };
                    if member == "Read" {
                        // Version 1's documented double-variant return.
                        Outcome::Reply(
                            "v",
                            vec![Value::Variant(
                                "v".to_string(),
                                Box::new(Value::Variant(sig.to_string(), Box::new(value))),
                            )],
                        )
                    } else {
                        Outcome::Reply(
                            "v",
                            vec![Value::Variant(sig.to_string(), Box::new(value))],
                        )
                    }
                }
                "ReadAll" => {
                    if vals.len() != 1 {
                        return Outcome::Error(ERR_INVALID_ARGS, "ReadAll(as)".to_string());
                    }
                    let patterns: Vec<&str> = vals[0]
                        .as_array()
                        .map(|a| a.iter().filter_map(Value::as_str).collect())
                        .unwrap_or_default();
                    let mut out = Vec::new();
                    for ns in [
                        "org.freedesktop.appearance",
                        "org.gnome.desktop.interface",
                    ] {
                        if !patterns.is_empty() && !patterns.iter().any(|p| names_match(p, ns)) {
                            continue;
                        }
                        out.push(Value::Struct(vec![
                            Value::String(ns.to_string()),
                            Value::Array(namespace_dict(ns)),
                        ]));
                    }
                    Outcome::Reply("a{sa{sv}}", vec![Value::Array(out)])
                }
                _ => Outcome::Error(
                    svc::ERR_UNKNOWN_METHOD,
                    "unknown Settings method".to_string(),
                ),
            };
        }
        if iface == NET_IFACE {
            return match member {
                "GetAvailable" => Outcome::Reply("b", vec![Value::Bool(self.net.available)]),
                "GetMetered" => {
                    // No metering data source exists; wired Ethernet is not
                    // metered, but this is not a per-connection measurement.
                    Outcome::Reply("b", vec![Value::Bool(false)])
                }
                "GetConnectivity" => {
                    Outcome::Reply("u", vec![Value::U32(self.net.connectivity)])
                }
                _ => Outcome::Error(
                    svc::ERR_UNKNOWN_METHOD,
                    "unknown NetworkMonitor method".to_string(),
                ),
            };
        }
        let _ = conn;
        Outcome::Error(
            svc::ERR_UNKNOWN_INTERFACE,
            format!("portal interface {} is not implemented", iface),
        )
    }

    fn tick(&mut self, conn: &mut Conn) {
        let now = os::now_ms();
        if now >= self.next_net_poll {
            self.next_net_poll = now.saturating_add(2000);
            let snap = NetSnap::read();
            if snap.fp != self.last_net_fp {
                self.last_net_fp = snap.fp.clone();
                self.net = snap;
                self.emit_net_changed(conn);
            }
        }
        if now >= self.next_settings_poll {
            self.next_settings_poll = now.saturating_add(2000);
            let scheme = color_scheme();
            if scheme != self.last_scheme {
                self.last_scheme = scheme;
                self.emit_setting(
                    conn,
                    "org.freedesktop.appearance",
                    "color-scheme",
                    "u",
                    Value::U32(scheme),
                );
            }
            let gtk = gtk_theme();
            if gtk != self.last_gtk_theme {
                self.last_gtk_theme = gtk.clone();
                self.emit_setting(
                    conn,
                    "org.gnome.desktop.interface",
                    "gtk-theme",
                    "s",
                    Value::String(gtk),
                );
            }
            let icons = icon_theme();
            if icons != self.last_icon_theme {
                self.last_icon_theme = icons.clone();
                self.emit_setting(
                    conn,
                    "org.gnome.desktop.interface",
                    "icon-theme",
                    "s",
                    Value::String(icons),
                );
            }
        }
    }
}

fn arg_str(argc: usize, argv: *const *const u8, i: usize) -> Option<&'static [u8]> {
    unsafe { argv_get(argc, argv, i) }
}

fn usage() -> ! {
    println!("usage: portald [--address PATH] [--verbose]");
    if let Some(v) = env_lookup(b"DBUS_STARTER_BUS_TYPE") {
        println!(
            "  DBUS_STARTER_BUS_TYPE={}",
            core::str::from_utf8(v).unwrap_or("?")
        );
    }
    exit(2)
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    // The desktop portal is a session-bus service.  A system-bus activation
    // would run it as root without the session's environment; refuse instead
    // of serving a second session's settings.
    if let Some(v) = env_lookup(b"DBUS_STARTER_BUS_TYPE") {
        if v == b"system" {
            println!("PORTAL-FAIL reason=system-bus");
            return 1;
        }
    }
    let mut address = DEFAULT_ADDRESS.to_vec();
    for var in [b"DBUS_STARTER_ADDRESS".as_slice(), b"DBUS_SESSION_BUS_ADDRESS".as_slice()] {
        if let Some(v) = env_lookup(var) {
            if let Some(path) = v.strip_prefix(b"unix:path=") {
                if !path.is_empty() && path.len() <= 107 {
                    address = path.to_vec();
                }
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
    let mut service = match Service::connect(&address, NAME, "PORTAL", objects, verbose) {
        Ok(s) => s,
        Err(e) => {
            println!("PORTAL-FAIL {}", e);
            return 1;
        }
    };
    service.run(&mut Portal::new())
}
