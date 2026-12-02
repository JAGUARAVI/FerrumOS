//! `polkitprobe`: end-to-end native PolicyKit authority/agent probe.
//!
//! Used by tests/dbus/dbus_desktop_services_test.py.  It is a real bus client
//! and a real authentication agent object: it first proves that an interactive
//! auth_self action is reported as a challenge when no agent is registered,
//! registers an agent for the fixture uid 1000, receives the authority's
//! `BeginAuthentication`, verifies the documented fixture password against the
//! real shadow store with the native Argon2id code, and sends
//! `AuthenticationAgentResponse`.  The final `CheckAuthorization` reply must
//! report is_authorized=true.
//!
//! This is a test probe, not a production agent; the shipped `/bin/polkit-agent`
//! is the console agent.
//!
//! Usage: polkitprobe [--address PATH] [--password PW] [--verbose]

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
use crate::authflow::{lookup_account_by_uid, verify_ok, verify_password};
use crate::conn::Conn;
use crate::svc::{Handler, IfaceDef, MethodDef, ObjectDef, Outcome, Service};
use crate::wire::{Message, Value};

const DEFAULT_ADDRESS: &[u8] = b"/run/dbus/system_bus_socket";
const NAME: &str = "org.ferrum.PolicyKitProbe";
const PATH: &str = "/org/ferrum/PolicyKitProbe";
const AGENT_IFACE: &str = "org.freedesktop.PolicyKit1.AuthenticationAgent";
const AUTHORITY: &str = "org.freedesktop.PolicyKit1";
const AUTHORITY_PATH: &str = "/org/freedesktop/PolicyKit1/Authority";
const AUTHORITY_IFACE: &str = "org.freedesktop.PolicyKit1.Authority";
const TARGET_UID: u32 = 1000;
const ACTION: &str = "org.freedesktop.accounts.change-own-user-data";
const ERR_FAILED: &str = "org.freedesktop.PolicyKit1.Error.Failed";
const ERR_INVALID_ARGS: &str = "org.freedesktop.DBus.Error.InvalidArgs";
const MAX_PASSWORD: usize = 128;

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

fn result_fields(v: &Value) -> Option<(bool, bool)> {
    let Value::Struct(f) = v else { return None };
    if f.len() < 2 {
        return None;
    }
    Some((f[0].as_bool()?, f[1].as_bool()?))
}

struct Probe {
    password: String,
    verbose: bool,
    registered: bool,
    challenge_seen: bool,
    begin_seen: bool,
    check_serial: u32,
    check_cookie: String,
    check_result: bool,
    done: bool,
    exit_code: i32,
}

impl Probe {
    fn verify(&self, name: &[u8]) -> bool {
        let Some(account) = lookup_account_by_uid(TARGET_UID) else {
            return false;
        };
        if account.name() != name {
            return false;
        }
        let cfg = argon2::Config::new(argon2::GUEST_M_KIB, argon2::GUEST_T, argon2::GUEST_P);
        let Ok(words) = cfg.work_words() else {
            return false;
        };
        let addr = mmap(words * 8, PROT_READ | PROT_WRITE);
        if addr <= 0 {
            return false;
        }
        let work = unsafe { core::slice::from_raw_parts_mut(addr as *mut u64, words) };
        let mut pw = [0u8; MAX_PASSWORD];
        let n = self.password.len().min(MAX_PASSWORD);
        pw[..n].copy_from_slice(&self.password.as_bytes()[..n]);
        let st = verify_password(account.name(), &pw[..n], work);
        argon2::wipe_work(work);
        ct::wipe_bytes(&mut pw);
        munmap(addr as usize, words * 8);
        verify_ok(st)
    }

    fn send_check(&mut self, conn: &mut Conn, allow_interaction: bool) -> Result<(), String> {
        let subject = Value::Struct(vec![
            Value::String("unix-user".to_string()),
            sv_dict(vec![("uid", "u", Value::U32(TARGET_UID))]),
        ]);
        let flags = if allow_interaction { 1 } else { 0 };
        let serial = conn
            .send_call_only(
                AUTHORITY,
                AUTHORITY_PATH,
                AUTHORITY_IFACE,
                "CheckAuthorization",
                "(sa{sv})sa{ss}us",
                &[
                    subject,
                    Value::String(ACTION.to_string()),
                    Value::Array(Vec::new()),
                    Value::U32(flags),
                    Value::String("polkitprobe-cancel".to_string()),
                ],
            )
            .map_err(|e| format!("CheckAuthorization send: {}", e))?;
        if allow_interaction {
            self.check_serial = serial;
            println!("POLKITPROBE-CHECK-SENT serial={}", Dec(serial as i64));
        }
        Ok(())
    }
}

impl Handler for Probe {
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
            self.exit_code = 1;
            self.done = true;
            return Outcome::Error(ERR_INVALID_ARGS, "BeginAuthentication shape".to_string());
        }
        let (Some(action), Some(cookie)) = (vals[0].as_str(), vals[4].as_str()) else {
            self.exit_code = 1;
            self.done = true;
            return Outcome::Error(ERR_INVALID_ARGS, "BeginAuthentication args".to_string());
        };
        let Some(uid) = identity_uid(&vals[5]) else {
            self.exit_code = 1;
            self.done = true;
            return Outcome::Error(ERR_FAILED, "no unix-user identity".to_string());
        };
        println!(
            "POLKITPROBE-BEGIN action={} uid={} cookie={}",
            action,
            Dec(uid as i64),
            cookie
        );
        self.check_cookie = cookie.to_string();
        if action != ACTION || uid != TARGET_UID {
            self.exit_code = 1;
            self.done = true;
            return Outcome::Error(ERR_FAILED, "unexpected action/uid".to_string());
        }
        if !self.verify(b"ferrum") {
            println!("POLKITPROBE-PASSWORD result=denied");
            self.exit_code = 1;
            self.done = true;
            return Outcome::Error(ERR_FAILED, "fixture password verification failed".to_string());
        }
        println!("POLKITPROBE-PASSWORD result=ok");
        self.begin_seen = true;
        let identity = Value::Struct(vec![
            Value::String("unix-user".to_string()),
            sv_dict(vec![("uid", "u", Value::U32(TARGET_UID))]),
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
                println!("POLKITPROBE-RESPONSE result=ok");
                Outcome::Reply("", Vec::new())
            }
            Ok(reply) => {
                self.exit_code = 1;
                self.done = true;
                Outcome::Error(
                    ERR_FAILED,
                    format!("response rejected: {}", reply.error_name.as_deref().unwrap_or("?")),
                )
            }
            Err(e) => {
                self.exit_code = 1;
                self.done = true;
                Outcome::Error(ERR_FAILED, format!("response transport: {}", e))
            }
        }
    }

    fn message(&mut self, conn: &mut Conn, msg: &Message) {
        if msg.reply_serial != Some(self.check_serial) {
            return;
        }
        if msg.kind == crate::wire::TYPE_ERROR {
            println!(
                "POLKITPROBE-CHECK-ERROR name={}",
                msg.error_name.as_deref().unwrap_or("?")
            );
            self.exit_code = 1;
            self.done = true;
            return;
        }
        if msg.kind != crate::wire::TYPE_RETURN {
            return;
        }
        let Ok(vals) = msg.values() else {
            self.exit_code = 1;
            self.done = true;
            return;
        };
        let Some(result) = vals.first().and_then(result_fields) else {
            self.exit_code = 1;
            self.done = true;
            return;
        };
        println!(
            "POLKITPROBE-AUTH authorized={} challenge={}",
            if result.0 { 1 } else { 0 },
            if result.1 { 1 } else { 0 }
        );
        self.check_result = result.0;
        self.done = true;
        if !result.0 || result.1 || !self.begin_seen {
            self.exit_code = 1;
        }
    }

    fn tick(&mut self, _conn: &mut Conn) {}

    fn done(&self) -> bool {
        self.done
    }
}

fn arg_str(argc: usize, argv: *const *const u8, i: usize) -> Option<&'static [u8]> {
    unsafe { argv_get(argc, argv, i) }
}

fn usage() -> ! {
    println!("usage: polkitprobe [--address PATH] [--password PW] [--verbose]");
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
    let mut password = "ferrum".to_string();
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
        } else if a == b"--password" {
            match arg_str(argc, argv, i + 1).and_then(|v| core::str::from_utf8(v).ok()) {
                Some(v) => {
                    password = v.to_string();
                    i += 2;
                }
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
    let objects = vec![ObjectDef::new(PATH, OBJECT_IFACES)];
    let mut service = match Service::connect(&address, NAME, "POLKITPROBE", objects, verbose) {
        Ok(s) => s,
        Err(e) => {
            println!("POLKITPROBE-FAIL {}", e);
            return 1;
        }
    };

    // 1. No agent registered: an interactive-only action must report a
    // challenge without authorizing.
    let subject = Value::Struct(vec![
        Value::String("unix-user".to_string()),
        sv_dict(vec![("uid", "u", Value::U32(TARGET_UID))]),
    ]);
    match service.conn.call(
        AUTHORITY,
        AUTHORITY_PATH,
        AUTHORITY_IFACE,
        "CheckAuthorization",
        "(sa{sv})sa{ss}us",
        &[
            subject,
            Value::String(ACTION.to_string()),
            Value::Array(Vec::new()),
            Value::U32(0),
            Value::String("polkitprobe-noagent".to_string()),
        ],
    ) {
        Ok(reply) if reply.kind == crate::wire::TYPE_RETURN => {
            let ok = reply
                .values()
                .ok()
                .and_then(|v| v.first().cloned())
                .and_then(|v| result_fields(&v));
            match ok {
                Some((false, true)) => {
                    println!("POLKITPROBE-NOAGENT authorized=0 challenge=1");
                }
                Some((a, c)) => {
                    println!(
                        "POLKITPROBE-NOAGENT authorized={} challenge={}",
                        if a { 1 } else { 0 },
                        if c { 1 } else { 0 }
                    );
                    println!("POLKITPROBE-FAIL no-agent check did not challenge");
                    return 1;
                }
                None => {
                    println!("POLKITPROBE-FAIL bad no-agent reply");
                    return 1;
                }
            }
        }
        Ok(reply) => {
            println!(
                "POLKITPROBE-FAIL no-agent error={}",
                reply.error_name.as_deref().unwrap_or("?")
            );
            return 1;
        }
        Err(e) => {
            println!("POLKITPROBE-FAIL no-agent transport={}", e);
            return 1;
        }
    }

    // 2. Enumerate the real action catalog.
    match service.conn.call(
        AUTHORITY,
        AUTHORITY_PATH,
        AUTHORITY_IFACE,
        "EnumerateActions",
        "s",
        &[Value::String("C".to_string())],
    ) {
        Ok(reply) if reply.kind == crate::wire::TYPE_RETURN => {
            let n = reply
                .values()
                .ok()
                .and_then(|v| v.first().and_then(Value::as_array).map(|a| a.len()))
                .unwrap_or(0);
            println!("POLKITPROBE-ACTIONS count={}", Dec(n as i64));
            if n < 10 {
                println!("POLKITPROBE-FAIL action catalog too small");
                return 1;
            }
        }
        Ok(reply) => {
            println!(
                "POLKITPROBE-FAIL enumerate error={}",
                reply.error_name.as_deref().unwrap_or("?")
            );
            return 1;
        }
        Err(e) => {
            println!("POLKITPROBE-FAIL enumerate transport={}", e);
            return 1;
        }
    }

    // 3. Register the agent for uid 1000 and perform one interactive check.
    let subject = Value::Struct(vec![
        Value::String("unix-user".to_string()),
        sv_dict(vec![("uid", "u", Value::U32(TARGET_UID))]),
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
            println!("POLKITPROBE-REGISTER result=ok");
        }
        Ok(reply) => {
            println!(
                "POLKITPROBE-FAIL register={}",
                reply.error_name.as_deref().unwrap_or("?")
            );
            return 1;
        }
        Err(e) => {
            println!("POLKITPROBE-FAIL register-transport={}", e);
            return 1;
        }
    }
    let mut probe = Probe {
        password,
        verbose,
        registered: true,
        challenge_seen: false,
        begin_seen: false,
        check_serial: 0,
        check_cookie: String::new(),
        check_result: false,
        done: false,
        exit_code: 0,
    };
    if let Err(e) = probe.send_check(&mut service.conn, true) {
        println!("POLKITPROBE-FAIL {}", e);
        return 1;
    }
    let rc = service.run(&mut probe);
    if probe.exit_code != 0 {
        println!("POLKITPROBE-FAIL final");
        return probe.exit_code;
    }
    println!(
        "POLKITPROBE-DONE begin={} authorized={} rc={}",
        if probe.begin_seen { 1 } else { 0 },
        if probe.check_result { 1 } else { 0 },
        Dec(rc as i64)
    );
    0
}
