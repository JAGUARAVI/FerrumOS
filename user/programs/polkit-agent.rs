//! `polkit-agent`: native PolicyKit authentication agent.
//!
//! It registers a real `org.freedesktop.PolicyKit1.AuthenticationAgent` object
//! with the native authority, then answers `BeginAuthentication` by prompting
//! on the console, verifying the account password against the native
//! Argon2id shadow store, and sending `AuthenticationAgentResponse` only on
//! success.  The authority requires the agent to run as uid 0 (the same
//! privileged-helper boundary polkit uses for `polkit-agent-helper-1`).
//!
//! A wrong password or an unknown identity returns a real D-Bus error to the
//! authority, which fails the pending `CheckAuthorization`; no success reply
//! is fabricated.
//!
//! Usage: polkit-agent [--address PATH] [--user UID] [--verbose]

#![no_std]
#![no_main]

extern crate alloc;

include!("../userlib.rs");

#[path = "../auth/mod.rs"]
mod auth;
#[path = "../authflow.rs"]
mod authflow;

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

use crate::auth::argon2;
use crate::auth::ct;
use crate::authflow::*;
use crate::conn::Conn;
use crate::svc::{Handler, IfaceDef, MethodDef, ObjectDef, Outcome, Service};
use crate::wire::{Message, Value};

const DEFAULT_ADDRESS: &[u8] = b"/run/dbus/system_bus_socket";
const NAME: &str = "org.ferrum.PolicyKitAgent";
const PATH: &str = "/org/ferrum/PolicyKit1/Agent";
const AGENT_IFACE: &str = "org.freedesktop.PolicyKit1.AuthenticationAgent";
const AUTHORITY: &str = "org.freedesktop.PolicyKit1";
const AUTHORITY_PATH: &str = "/org/freedesktop/PolicyKit1/Authority";
const AUTHORITY_IFACE: &str = "org.freedesktop.PolicyKit1.Authority";
const MAX_PASSWORD: usize = 128;
const ERR_FAILED: &str = "org.freedesktop.PolicyKit1.Error.Failed";
const ERR_INVALID_ARGS: &str = "org.freedesktop.DBus.Error.InvalidArgs";

const METHODS: &[MethodDef] = &[svc::method(
    "BeginAuthentication",
    "sssa{ss}sa(sa{sv})",
    "",
)];

static AGENT_DEF: IfaceDef = IfaceDef {
    name: AGENT_IFACE,
    props: &[],
    methods: METHODS,
    signals: &[],
};

static OBJECT_IFACES: &[&IfaceDef] = &[&AGENT_DEF];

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

fn identity_uid(identities: &Value) -> Option<u32> {
    let Value::Array(items) = identities else {
        return None;
    };
    for item in items {
        let Value::Struct(f) = item else { continue };
        if f.len() != 2 || f[0].as_str() != Some("unix-user") {
            continue;
        }
        if let Value::Array(dict) = &f[1] {
            for entry in dict {
                let Value::Struct(kv) = entry else { continue };
                if kv.len() == 2 && kv[0].as_str() == Some("uid") {
                    if let Value::Variant(_, v) = &kv[1] {
                        if let Value::U32(uid) = **v {
                            return Some(uid);
                        }
                    }
                }
            }
        }
    }
    None
}

struct Agent {
    uid: u32,
    verbose: bool,
}

impl Agent {
    fn verify(&mut self, name: &[u8], password: &[u8]) -> bool {
        let Some(account) = lookup_account(name) else {
            return false;
        };
        let cfg = argon2::Config::new(argon2::GUEST_M_KIB, argon2::GUEST_T, argon2::GUEST_P);
        let words = match cfg.work_words() {
            Ok(w) => w,
            Err(_) => return false,
        };
        let addr = mmap(words * 8, PROT_READ | PROT_WRITE);
        if addr <= 0 {
            return false;
        }
        let work = unsafe { core::slice::from_raw_parts_mut(addr as *mut u64, words) };
        let state = verify_password(account.name(), password, work);
        argon2::wipe_work(work);
        munmap(addr as usize, words * 8);
        verify_ok(state)
    }
}

impl Handler for Agent {
    fn get_property(
        &mut self,
        _conn: &mut Conn,
        _path: &str,
        _iface: &str,
        _name: &str,
    ) -> Option<(&'static str, Value)> {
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
        if path != PATH || iface != AGENT_IFACE || member != "BeginAuthentication" {
            return Outcome::Error(svc::ERR_UNKNOWN_METHOD, "unknown agent method".to_string());
        }
        if vals.len() != 6 {
            return Outcome::Error(ERR_INVALID_ARGS, "BeginAuthentication shape".to_string());
        }
        let (Some(action_id), Some(message), Some(cookie)) =
            (vals[0].as_str(), vals[1].as_str(), vals[4].as_str())
        else {
            return Outcome::Error(ERR_INVALID_ARGS, "agent arguments".to_string());
        };
        let Some(uid) = identity_uid(&vals[5]) else {
            return Outcome::Error(
                ERR_FAILED,
                "BeginAuthentication has no unix-user identity".to_string(),
            );
        };
        if uid != self.uid {
            return Outcome::Error(
                ERR_FAILED,
                format!("agent is registered for uid {}, not {}", self.uid, uid),
            );
        }
        let Some(account) = lookup_account_by_uid(uid) else {
            return Outcome::Error(ERR_FAILED, "identity has no local account".to_string());
        };
        if self.verbose {
            println!(
                "POLKIT-AGENT-PROMPT action={} uid={} cookie={}",
                action_id,
                Dec(uid as i64),
                cookie
            );
        }
        let mut prompt = [0u8; 64];
        let mut n = 0usize;
        for b in b"Password: " {
            prompt[n] = *b;
            n += 1;
        }
        let _ = action_id;
        let _ = message;
        let mut password = [0u8; MAX_PASSWORD];
        let pn = read_password(&prompt[..n], &mut password);
        let ok = self.verify(account.name(), &password[..pn]);
        ct::wipe_bytes(&mut password);
        if !ok {
            println!(
                "POLKIT-AGENT-AUTH uid={} action={} result=denied",
                Dec(uid as i64),
                action_id
            );
            return Outcome::Error(ERR_FAILED, "authentication failed".to_string());
        }
        let identity = Value::Struct(vec![
            Value::String("unix-user".to_string()),
            sv_dict(vec![("uid", "u", Value::U32(uid))]),
        ]);
        match conn.call(
            AUTHORITY,
            AUTHORITY_PATH,
            AUTHORITY_IFACE,
            "AuthenticationAgentResponse",
            "s(sa{sv})",
            &[Value::String(cookie.to_string()), identity],
        ) {
            Ok(reply) if reply.kind == crate::wire::TYPE_RETURN => {
                println!(
                    "POLKIT-AGENT-AUTH uid={} action={} result=ok",
                    Dec(uid as i64),
                    action_id
                );
                Outcome::Reply("", Vec::new())
            }
            Ok(reply) => Outcome::Error(
                ERR_FAILED,
                format!(
                    "authority rejected the response: {}",
                    reply.error_name.as_deref().unwrap_or("?")
                ),
            ),
            Err(e) => Outcome::Error(ERR_FAILED, format!("response transport: {}", e)),
        }
    }
}

fn arg_str(argc: usize, argv: *const *const u8, i: usize) -> Option<&'static [u8]> {
    unsafe { argv_get(argc, argv, i) }
}

fn usage() -> ! {
    println!("usage: polkit-agent [--address PATH] [--user UID] [--verbose]");
    exit(2)
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    if getuid() != 0 {
        println!("POLKIT-AGENT-FAIL reason=not-root");
        return 1;
    }
    let mut address = DEFAULT_ADDRESS.to_vec();
    if let Some(v) = env_lookup(b"DBUS_STARTER_ADDRESS") {
        if let Some(path) = v.strip_prefix(b"unix:path=") {
            if !path.is_empty() && path.len() <= 107 {
                address = path.to_vec();
            }
        }
    }
    let mut uid = 0u32;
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
        } else if a == b"--user" {
            match arg_str(argc, argv, i + 1).and_then(|v| core::str::from_utf8(v).ok()) {
                Some(v) => match svc::parse_u32(v) {
                    Some(u) => {
                        uid = u;
                        i += 2;
                    }
                    None => usage(),
                },
                None => usage(),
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
    if lookup_account_by_uid(uid).is_none() {
        println!("POLKIT-AGENT-FAIL reason=unknown-user uid={}", Dec(uid as i64));
        return 1;
    }
    let objects = vec![ObjectDef::new(PATH, OBJECT_IFACES)];
    let mut service = match Service::connect(&address, NAME, "POLKIT-AGENT", objects, verbose) {
        Ok(s) => s,
        Err(e) => {
            println!("POLKIT-AGENT-FAIL {}", e);
            return 1;
        }
    };
    let subject = Value::Struct(vec![
        Value::String("unix-user".to_string()),
        sv_dict(vec![("uid", "u", Value::U32(uid))]),
    ]);
    match service.conn.call(
        AUTHORITY,
        AUTHORITY_PATH,
        AUTHORITY_IFACE,
        "RegisterAuthenticationAgent",
        "(sa{sv})ss",
        &[
            subject,
            Value::String("C".to_string()),
            Value::ObjectPath(PATH.to_string()),
        ],
    ) {
        Ok(reply) if reply.kind == crate::wire::TYPE_RETURN => {
            println!(
                "POLKIT-AGENT-REGISTERED uid={} unique={}",
                Dec(uid as i64),
                service.conn.unique_name()
            );
        }
        Ok(reply) => {
            println!(
                "POLKIT-AGENT-FAIL register={}",
                reply.error_name.as_deref().unwrap_or("?")
            );
            return 1;
        }
        Err(e) => {
            println!("POLKIT-AGENT-FAIL register-transport={}", e);
            return 1;
        }
    }
    service.run(&mut Agent { uid, verbose })
}
