//! `accountsd`: native `org.freedesktop.Accounts` service.
//!
//! Users come from the writable FFS2 `/disk/etc/passwd` seed (falling back to
//! the initrd `/etc/passwd`), so the list is real account data, not a
//! hard-coded demo list.  Real name/shell/locked state are read back from
//! passwd/shadow; per-user preferences that have no POSIX field (email,
//! language, session hints, password hint, icon path) live in
//! `/disk/etc/accountsservice/users/<uid>.conf`, written atomically.
//!
//! `SetRealName` and `SetShell` rewrite the FFS2 passwd file; `SetLocked`
//! prefixes/removes the real shadow `!` lock marker.  Credential changes that
//! this daemon cannot perform safely (`SetPassword`, account type, rename)
//! return `NotSupported`; `/bin/passwd` remains the password path.  No avatar
//! is invented: `IconFile` is empty unless the caller stores an absolute path
//! to an existing regular file.
//!
//! Usage: accountsd [--address PATH] [--verbose]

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

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use crate::conn::Conn;
use crate::svc::{Handler, IfaceDef, MethodDef, ObjectDef, Outcome, PasswdEntry, PropDef, Service, SignalDef};
use crate::wire::{Message, Value};

const DEFAULT_ADDRESS: &[u8] = b"/run/dbus/system_bus_socket";
const NAME: &str = "org.freedesktop.Accounts";
const ROOT: &str = "/org/freedesktop/Accounts";
const IFACE: &str = "org.freedesktop.Accounts";
const USER_PREFIX: &str = "/org/freedesktop/Accounts/User";
const USER_IFACE: &str = "org.freedesktop.Accounts.User";
const STATE_DIR: &[u8] = b"/disk/etc/accountsservice";
const USERS_DIR: &[u8] = b"/disk/etc/accountsservice/users";
const ERR_NO_USER: &str = "org.freedesktop.Accounts.Error.Failed";
const ERR_NOT_SUPPORTED: &str = "org.freedesktop.DBus.Error.NotSupported";
const ERR_INVALID_ARGS: &str = "org.freedesktop.DBus.Error.InvalidArgs";

const MANAGER_PROPS: &[PropDef] = &[
    svc::prop("DaemonVersion", "s"),
    svc::prop("HasNoUsers", "b"),
    svc::prop("HasMultipleUsers", "b"),
];

const MANAGER_METHODS: &[MethodDef] = &[
    svc::method("ListCachedUsers", "", "ao"),
    svc::method("FindUserById", "x", "o"),
    svc::method("FindUserByName", "s", "o"),
    svc::method("CacheUser", "s", "o"),
    svc::method("UncacheUser", "s", ""),
    svc::method("DeleteUser", "xb", ""),
    svc::method("CreateUser", "ssi", "o"),
];

const MANAGER_SIGNALS: &[SignalDef] = &[
    svc::signal("UserAdded", "o"),
    svc::signal("UserDeleted", "o"),
    svc::signal("UserChanged", "o"),
];

const USER_PROPS: &[PropDef] = &[
    svc::prop("Uid", "t"),
    svc::prop("UserName", "s"),
    svc::prop("RealName", "s"),
    svc::prop("AccountType", "i"),
    svc::prop("PasswordMode", "i"),
    svc::prop("PasswordHint", "s"),
    svc::prop("HomeDirectory", "s"),
    svc::prop("Shell", "s"),
    svc::prop("Email", "s"),
    svc::prop("Language", "s"),
    svc::prop("FormatsLocale", "s"),
    svc::prop("Session", "s"),
    svc::prop("SessionType", "s"),
    svc::prop("XSession", "s"),
    svc::prop("IconFile", "s"),
    svc::prop("Locked", "b"),
    svc::prop("AutomaticLogin", "b"),
    svc::prop("SystemAccount", "b"),
    svc::prop("LocalAccount", "b"),
    svc::prop("LoginFrequency", "t"),
    svc::prop("LoginTime", "t"),
    svc::prop("LoginHistory", "as"),
    svc::prop("IsLoaded", "b"),
    svc::prop("Saved", "b"),
];

const USER_METHODS: &[MethodDef] = &[
    svc::method("SetUserName", "s", ""),
    svc::method("SetRealName", "s", ""),
    svc::method("SetEmail", "s", ""),
    svc::method("SetLanguage", "s", ""),
    svc::method("SetFormatsLocale", "s", ""),
    svc::method("SetSession", "s", ""),
    svc::method("SetSessionType", "s", ""),
    svc::method("SetXSession", "s", ""),
    svc::method("SetIconFile", "s", ""),
    svc::method("SetPasswordHint", "s", ""),
    svc::method("SetShell", "s", ""),
    svc::method("SetPassword", "ss", ""),
    svc::method("SetPasswordMode", "i", ""),
    svc::method("SetLocked", "b", ""),
    svc::method("SetAccountType", "i", ""),
    svc::method("SetAutomaticLogin", "b", ""),
];

static MANAGER_IFACE_DEF: IfaceDef = IfaceDef {
    name: IFACE,
    props: MANAGER_PROPS,
    methods: MANAGER_METHODS,
    signals: MANAGER_SIGNALS,
};
static USER_IFACE_DEF: IfaceDef = IfaceDef {
    name: USER_IFACE,
    props: USER_PROPS,
    methods: USER_METHODS,
    signals: &[],
};

static ROOT_IFACES: &[&IfaceDef] = &[&MANAGER_IFACE_DEF, &svc::OM_IFACE_DEF];
static USER_IFACES: &[&IfaceDef] = &[&USER_IFACE_DEF];

fn user_path(uid: u32) -> String {
    format!("{}{}", USER_PREFIX, uid)
}

fn path_uid(path: &str) -> Option<u32> {
    let tail = path.strip_prefix(USER_PREFIX)?;
    if tail.is_empty() || tail.contains('/') {
        return None;
    }
    svc::parse_u32(tail)
}

fn as_i64(v: &Value) -> Option<i64> {
    match v {
        Value::I64(x) => Some(*x),
        Value::U64(x) => (*x).try_into().ok(),
        Value::I32(x) => Some(*x as i64),
        Value::U32(x) => Some(*x as i64),
        _ => None,
    }
}

fn state_path(uid: u32) -> String {
    format!("/disk/etc/accountsservice/users/{}.conf", uid)
}

#[derive(Clone, Default)]
struct UserState {
    email: String,
    language: String,
    formats_locale: String,
    session: String,
    session_type: String,
    xsession: String,
    icon_file: String,
    password_hint: String,
}

fn load_state(uid: u32) -> UserState {
    let mut st = UserState::default();
    let path = state_path(uid);
    let Some(text) = svc::read_text(path.as_bytes(), 4096) else {
        return st;
    };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        match k {
            "email" => st.email = v.to_string(),
            "language" => st.language = v.to_string(),
            "formats_locale" => st.formats_locale = v.to_string(),
            "session" => st.session = v.to_string(),
            "session_type" => st.session_type = v.to_string(),
            "xsession" => st.xsession = v.to_string(),
            "icon_file" => st.icon_file = v.to_string(),
            "password_hint" => st.password_hint = v.to_string(),
            _ => {}
        }
    }
    st
}

fn save_state(uid: u32, st: &UserState) -> bool {
    let _ = mkdir(STATE_DIR);
    let _ = mkdir(USERS_DIR);
    let mut out = String::new();
    for (k, v) in [
        ("email", &st.email),
        ("language", &st.language),
        ("formats_locale", &st.formats_locale),
        ("session", &st.session),
        ("session_type", &st.session_type),
        ("xsession", &st.xsession),
        ("icon_file", &st.icon_file),
        ("password_hint", &st.password_hint),
    ] {
        if v.contains('\n') || v.contains('\r') || v.len() > 255 {
            return false;
        }
        out.push_str(k);
        out.push('=');
        out.push_str(v);
        out.push('\n');
    }
    let path = state_path(uid);
    let tmp = format!("{}.tmp", path);
    svc::write_atomic(path.as_bytes(), tmp.as_bytes(), out.as_bytes(), 0o644)
}

fn shadow_hash(user: &str) -> Option<String> {
    for path in [b"/disk/etc/shadow".as_slice(), b"/etc/shadow".as_slice()] {
        let Some(text) = svc::read_text(path, 64 * 1024) else {
            continue;
        };
        for line in text.lines() {
            let mut f = line.split(':');
            let Some(name) = f.next() else { continue };
            if name != user {
                continue;
            }
            return f.next().map(|h| h.to_string());
        }
    }
    None
}

fn locked(hash: &str) -> bool {
    hash.starts_with('!')
}

fn password_mode(hash: &str) -> i32 {
    let h = hash.trim_start_matches('!');
    if h.is_empty() || h == "*" || h == "!" {
        2 // PASSWORD_MODE_NONE
    } else {
        0 // PASSWORD_MODE_REGULAR
    }
}

/// Lock or unlock the real shadow entry by adding/removing one leading `!`.
/// A password-less `*`/`!` entry cannot be unlocked here (there is no hash to
/// restore), so that request is refused.
fn set_shadow_locked(user: &str, want: bool) -> Result<(), String> {
    const PATH: &[u8] = b"/disk/etc/shadow";
    const TMP: &[u8] = b"/disk/etc/shadow.tmp";
    let text = svc::read_text(PATH, 64 * 1024)
        .ok_or_else(|| "writable /disk/etc/shadow is missing".to_string())?;
    let mut out = String::with_capacity(text.len() + 8);
    let mut found = false;
    for line in text.lines() {
        let mut parts: Vec<&str> = line.split(':').collect();
        if parts.len() >= 2 && parts[0] == user {
            let hash = parts[1];
            if want {
                if !hash.starts_with('!') {
                    let new = format!("!{}", hash);
                    parts[1] = &new;
                    // `parts` cannot hold a temporary borrow; rebuild below.
                    out.push_str(&parts.join(":"));
                    out.push('\n');
                    found = true;
                    continue;
                }
            } else {
                if hash.starts_with('!') && hash.len() > 1 {
                    parts[1] = &hash[1..];
                    out.push_str(&parts.join(":"));
                    out.push('\n');
                    found = true;
                    continue;
                }
                if hash == "*" || hash == "!" || hash.is_empty() {
                    return Err("account has no password to unlock".to_string());
                }
            }
            found = true;
        }
        out.push_str(line);
        out.push('\n');
    }
    if !found {
        return Err("user is not in /disk/etc/shadow".to_string());
    }
    if !svc::write_atomic(PATH, TMP, out.as_bytes(), 0o600) {
        return Err("could not rewrite /disk/etc/shadow".to_string());
    }
    Ok(())
}

fn valid_icon_path(path: &str) -> bool {
    if path.is_empty() {
        return true;
    }
    if !path.starts_with('/') || path.len() > 255 || path.as_bytes().contains(&0) {
        return false;
    }
    let mut st = FsStat {
        size: 0,
        kind: 4,
        _pad: 0,
    };
    let r = stat_ex(path.as_bytes(), &mut st);
    r == 0 && st.kind == 0
}

struct Accounts {
    cached: Vec<u32>,
}

impl Accounts {
    fn new() -> Accounts {
        Accounts {
            cached: svc::read_passwd_entries().iter().map(|e| e.uid).collect(),
        }
    }

    fn user(&self, path: &str) -> Option<PasswdEntry> {
        let uid = path_uid(path)?;
        svc::passwd_by_uid(uid)
    }

    fn uid(&self, path: &str) -> Option<u32> {
        path_uid(path)
    }

    fn user_prop(&self, uid: u32, name: &str) -> Option<(&'static str, Value)> {
        let entry = svc::passwd_by_uid(uid)?;
        let st = load_state(uid);
        let hash = shadow_hash(&entry.name).unwrap_or_else(|| "*".to_string());
        Some(match name {
            "Uid" => ("t", Value::U64(uid as u64)),
            "UserName" => ("s", Value::String(entry.name.clone())),
            "RealName" => (
                "s",
                Value::String(svc::gecos_real_name(&entry.gecos).to_string()),
            ),
            "AccountType" => (
                "i",
                Value::I32(if svc::user_is_admin(&entry.name, uid) { 1 } else { 0 }),
            ),
            "PasswordMode" => ("i", Value::I32(password_mode(&hash))),
            "PasswordHint" => ("s", Value::String(st.password_hint.clone())),
            "HomeDirectory" => ("s", Value::String(entry.home.clone())),
            "Shell" => ("s", Value::String(entry.shell.clone())),
            "Email" => ("s", Value::String(st.email.clone())),
            "Language" => ("s", Value::String(st.language.clone())),
            "FormatsLocale" => ("s", Value::String(st.formats_locale.clone())),
            "Session" => ("s", Value::String(st.session.clone())),
            "SessionType" => ("s", Value::String(st.session_type.clone())),
            "XSession" => ("s", Value::String(st.xsession.clone())),
            "IconFile" => ("s", Value::String(st.icon_file.clone())),
            "Locked" => ("b", Value::Bool(locked(&hash))),
            "AutomaticLogin" => ("b", Value::Bool(false)),
            "SystemAccount" => ("b", Value::Bool(uid < 1000)),
            "LocalAccount" => ("b", Value::Bool(true)),
            "LoginFrequency" => ("t", Value::U64(0)),
            "LoginTime" => ("t", Value::U64(0)),
            "LoginHistory" => ("as", Value::Array(Vec::new())),
            "IsLoaded" => ("b", Value::Bool(true)),
            "Saved" => ("b", Value::Bool(true)),
            _ => return None,
        })
    }

    fn update_state<F: FnOnce(&mut UserState)>(uid: u32, f: F) -> Outcome {
        if svc::passwd_by_uid(uid).is_none() {
            return Outcome::Error(ERR_NO_USER, "no such user".to_string());
        }
        let mut st = load_state(uid);
        f(&mut st);
        if save_state(uid, &st) {
            Outcome::Reply("", Vec::new())
        } else {
            Outcome::Error(
                svc::ERR_FAILED,
                "could not persist accountsservice state".to_string(),
            )
        }
    }
}

impl Handler for Accounts {
    fn get_property(
        &mut self,
        _conn: &mut Conn,
        path: &str,
        iface: &str,
        name: &str,
    ) -> Option<(&'static str, Value)> {
        if path == ROOT && iface == IFACE {
            let users = svc::read_passwd_entries();
            return Some(match name {
                "DaemonVersion" => ("s", Value::String("0.1-ferrum".to_string())),
                "HasNoUsers" => ("b", Value::Bool(users.is_empty())),
                "HasMultipleUsers" => ("b", Value::Bool(users.len() > 1)),
                _ => return None,
            });
        }
        if iface == USER_IFACE {
            let uid = self.uid(path)?;
            return self.user_prop(uid, name);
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
        vals: &[Value],
    ) -> Outcome {
        if path == ROOT && iface == IFACE {
            return match member {
                "ListCachedUsers" => Outcome::Reply(
                    "ao",
                    vec![Value::Array(
                        self.cached
                            .iter()
                            .map(|uid| Value::ObjectPath(user_path(*uid)))
                            .collect(),
                    )],
                ),
                "FindUserById" => {
                    let Some(raw) = vals.first().and_then(as_i64) else {
                        return Outcome::Error(ERR_INVALID_ARGS, "FindUserById(x)".to_string());
                    };
                    let uid = if raw < 0 { return Outcome::Error(ERR_NO_USER, "no such user".to_string()); } else { raw as u32 };
                    match svc::passwd_by_uid(uid) {
                        Some(_) => Outcome::Reply("o", vec![Value::ObjectPath(user_path(uid))]),
                        None => Outcome::Error(ERR_NO_USER, "no such user".to_string()),
                    }
                }
                "FindUserByName" => {
                    let Some(name) = vals.first().and_then(Value::as_str) else {
                        return Outcome::Error(ERR_INVALID_ARGS, "FindUserByName(s)".to_string());
                    };
                    match svc::passwd_by_name(name) {
                        Some(e) => Outcome::Reply("o", vec![Value::ObjectPath(user_path(e.uid))]),
                        None => Outcome::Error(ERR_NO_USER, "no such user".to_string()),
                    }
                }
                "CacheUser" => {
                    let Some(name) = vals.first().and_then(Value::as_str) else {
                        return Outcome::Error(ERR_INVALID_ARGS, "CacheUser(s)".to_string());
                    };
                    match svc::passwd_by_name(name) {
                        Some(e) => {
                            if !self.cached.contains(&e.uid) {
                                self.cached.push(e.uid);
                            }
                            Outcome::Reply("o", vec![Value::ObjectPath(user_path(e.uid))])
                        }
                        None => Outcome::Error(ERR_NO_USER, "no such user".to_string()),
                    }
                }
                "UncacheUser" => {
                    let Some(name) = vals.first().and_then(Value::as_str) else {
                        return Outcome::Error(ERR_INVALID_ARGS, "UncacheUser(s)".to_string());
                    };
                    if let Some(e) = svc::passwd_by_name(name) {
                        self.cached.retain(|u| *u != e.uid);
                    }
                    Outcome::Reply("", Vec::new())
                }
                "DeleteUser" => Outcome::Error(
                    ERR_NOT_SUPPORTED,
                    "deleting a real account and its home is not implemented".to_string(),
                ),
                "CreateUser" => Outcome::Error(
                    ERR_NOT_SUPPORTED,
                    "creating a real account is not implemented; use the native account tools"
                        .to_string(),
                ),
                _ => Outcome::Error(svc::ERR_UNKNOWN_METHOD, "unknown Accounts method".to_string()),
            };
        }
        if iface == USER_IFACE {
            let Some(uid) = path_uid(path) else {
                return Outcome::Error(svc::ERR_UNKNOWN_OBJECT, "unknown user object".to_string());
            };
            let Some(entry) = svc::passwd_by_uid(uid) else {
                return Outcome::Error(ERR_NO_USER, "no such user".to_string());
            };
            if member == "SetRealName" {
                let Some(v) = vals.first().and_then(Value::as_str) else {
                    return Outcome::Error(ERR_INVALID_ARGS, "SetRealName(s)".to_string());
                };
                if v.contains(':') || v.contains('\n') || v.len() > 128 {
                    return Outcome::Error(ERR_INVALID_ARGS, "invalid real name".to_string());
                }
                return if svc::update_passwd_field(uid, 4, v) {
                    Outcome::Reply("", Vec::new())
                } else {
                    Outcome::Error(
                        svc::ERR_FAILED,
                        "could not rewrite /disk/etc/passwd".to_string(),
                    )
                };
            }
            if member == "SetShell" {
                let Some(v) = vals.first().and_then(Value::as_str) else {
                    return Outcome::Error(ERR_INVALID_ARGS, "SetShell(s)".to_string());
                };
                if (!v.is_empty() && !v.starts_with('/'))
                    || v.contains(':')
                    || v.contains('\n')
                    || v.len() > 64
                {
                    return Outcome::Error(ERR_INVALID_ARGS, "invalid shell path".to_string());
                }
                return if svc::update_passwd_field(uid, 6, v) {
                    Outcome::Reply("", Vec::new())
                } else {
                    Outcome::Error(
                        svc::ERR_FAILED,
                        "could not rewrite /disk/etc/passwd".to_string(),
                    )
                };
            }
            if member == "SetLocked" {
                let Some(want) = vals.first().and_then(Value::as_bool) else {
                    return Outcome::Error(ERR_INVALID_ARGS, "SetLocked(b)".to_string());
                };
                return match set_shadow_locked(&entry.name, want) {
                    Ok(()) => Outcome::Reply("", Vec::new()),
                    Err(e) => Outcome::Error(ERR_NOT_SUPPORTED, e),
                };
            }
            if member == "SetPassword" {
                return Outcome::Error(
                    ERR_NOT_SUPPORTED,
                    "shadow password changes stay in /bin/passwd (native Argon2id)".to_string(),
                );
            }
            if member == "SetPasswordMode" {
                return Outcome::Error(
                    ERR_NOT_SUPPORTED,
                    "password mode follows the real shadow hash; use /bin/passwd".to_string(),
                );
            }
            if member == "SetAccountType" {
                return Outcome::Error(
                    ERR_NOT_SUPPORTED,
                    "administrative group membership is not changed by this service".to_string(),
                );
            }
            if member == "SetAutomaticLogin" {
                return Outcome::Error(
                    ERR_NOT_SUPPORTED,
                    "the display manager does not consume an autologin setting".to_string(),
                );
            }
            if member == "SetUserName" {
                return Outcome::Error(
                    ERR_NOT_SUPPORTED,
                    "renaming an account and its home is not implemented".to_string(),
                );
            }
            if !matches!(
                member,
                "SetEmail"
                    | "SetLanguage"
                    | "SetFormatsLocale"
                    | "SetSession"
                    | "SetSessionType"
                    | "SetXSession"
                    | "SetIconFile"
                    | "SetPasswordHint"
            ) {
                return Outcome::Error(
                    svc::ERR_UNKNOWN_METHOD,
                    "unknown user method".to_string(),
                );
            }
            let Some(v) = vals.first().and_then(Value::as_str) else {
                return Outcome::Error(ERR_INVALID_ARGS, "user setter takes a string".to_string());
            };
            if v.contains('\n') || v.contains('\r') || v.len() > 255 {
                return Outcome::Error(ERR_INVALID_ARGS, "invalid value".to_string());
            }
            if member == "SetIconFile" && !valid_icon_path(v) {
                return Outcome::Error(
                    ERR_INVALID_ARGS,
                    "icon path must be an absolute path to an existing regular file"
                        .to_string(),
                );
            }
            return Accounts::update_state(uid, |st| match member {
                "SetEmail" => st.email = v.to_string(),
                "SetLanguage" => st.language = v.to_string(),
                "SetFormatsLocale" => st.formats_locale = v.to_string(),
                "SetSession" => st.session = v.to_string(),
                "SetSessionType" => st.session_type = v.to_string(),
                "SetXSession" => st.xsession = v.to_string(),
                "SetIconFile" => st.icon_file = v.to_string(),
                "SetPasswordHint" => st.password_hint = v.to_string(),
                _ => {}
            });
        }
        Outcome::Error(svc::ERR_UNKNOWN_OBJECT, "unknown object".to_string())
    }
}

fn arg_str(argc: usize, argv: *const *const u8, i: usize) -> Option<&'static [u8]> {
    unsafe { argv_get(argc, argv, i) }
}

fn usage() -> ! {
    println!("usage: accountsd [--address PATH] [--verbose]");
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
    let mut objects = vec![ObjectDef::new(ROOT, ROOT_IFACES)];
    for e in svc::read_passwd_entries() {
        objects.push(ObjectDef::new(&user_path(e.uid), USER_IFACES));
    }
    let mut service = match Service::connect(&address, NAME, "ACCOUNTS", objects, verbose) {
        Ok(s) => s,
        Err(e) => {
            println!("ACCOUNTS-FAIL {}", e);
            return 1;
        }
    };
    let mut handler = Accounts::new();
    service.run(&mut handler)
}
