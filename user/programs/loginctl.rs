//! `loginctl`: minimal native CLI for the FerrumOS `org.freedesktop.login1`
//! M1 service.
//!
//! Usage:
//!   loginctl [--address PATH] list-sessions|list-users|list-seats|list-inhibitors
//!   loginctl [--address PATH] create-session PID [SEAT [SERVICE]]
//!   loginctl [--address PATH] get-session ID | get-user UID | get-seat ID
//!   loginctl [--address PATH] session-status [ID]
//!   loginctl [--address PATH] show-session [ID] | show-user UID | show-seat ID
//!   loginctl [--address PATH] lock-session [ID] | unlock-session [ID]
//!   loginctl [--address PATH] activate [ID] | terminate-session [ID]
//!   loginctl [--address PATH] kill-session ID [SIGNAL] leader
//!   loginctl [--address PATH] can-poweroff|can-reboot|can-suspend
//!   loginctl [--address PATH] poweroff|reboot|suspend
//!   loginctl [--address PATH] inhibit [--what W] [--who W] [--why W]
//!        [--mode block|delay] [--hold-ms N]
//!   loginctl [--address PATH] exit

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
#[path = "../dbus/login1.rs"]
mod login1;

use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::conn::{Conn, ConnError, Options};
use crate::wire::{Message, Value};

const DEFAULT_ADDRESS: &[u8] = b"/run/dbus/system_bus_socket";

fn arg_str(argc: usize, argv: *const *const u8, i: usize) -> Option<&'static [u8]> {
    unsafe { argv_get(argc, argv, i) }
}

fn usage() -> ! {
    println!("usage: loginctl [--address PATH] list-sessions|list-users|list-seats|list-inhibitors|lock-sessions|unlock-sessions|create-session PID [SEAT [SERVICE]]|session-status|show-session|show-user|show-seat|lock-session|unlock-session|activate|terminate-session|kill-session|can-poweroff|can-reboot|can-suspend|poweroff|reboot|suspend|inhibit|exit");
    exit(2)
}

fn fail_conn(what: &str, e: ConnError) -> ! {
    println!("LOGINCTL-ERROR {} {}", what, e);
    exit(1)
}

fn print_error(m: &Message) -> i32 {
    println!(
        "LOGINCTL-ERROR name={} message={}",
        m.error_name.as_deref().unwrap_or(""),
        conn::error_text(m)
    );
    1
}

fn call(c: &mut Conn, path: &str, iface: &str, member: &str, sig: &str, vals: &[Value]) -> i32 {
    match login1::call(c, path, iface, member, sig, vals) {
        Ok(m) if m.kind == wire::TYPE_ERROR => print_error(&m),
        Ok(m) => {
            print_reply(&m);
            0
        }
        Err(e) => {
            println!("LOGINCTL-ERROR {} {}", member, e);
            1
        }
    }
}

fn print_path_reply(tag: &str, m: &Message) -> i32 {
    let path = m
        .values()
        .ok()
        .and_then(|v| v.first().and_then(Value::as_str).map(|s| s.to_string()));
    match path {
        Some(p) => {
            println!("LOGINCTL-{} {}", tag, p);
            0
        }
        None => {
            println!("LOGINCTL-ERROR name={} message=reply is not an object path", tag);
            1
        }
    }
}

fn print_reply(m: &Message) {
    println!("LOGINCTL-REPLY sig={}", m.signature);
    match m.values() {
        Ok(vals) => {
            for v in vals {
                println!("VALUE {}", wire::render_value(&v));
            }
        }
        Err(e) => println!("LOGINCTL-REPLY-INVALID {}", e.text),
    }
}

fn open_conn(address: &[u8]) -> Conn {
    let mut o = Options::new();
    o.negotiate_unix_fd = true;
    o.call_timeout_ms = 15_000;
    match Conn::connect(address, &o) {
        Ok(c) => c,
        Err(e) => fail_conn("connect", e),
    }
}

fn default_session_id() -> String {
    if let Some(v) = env_lookup(b"XDG_SESSION_ID") {
        if let Ok(s) = core::str::from_utf8(v) {
            if !s.is_empty() && s.len() <= 64 {
                return s.to_string();
            }
        }
    }
    println!("LOGINCTL-ERROR no session id (set XDG_SESSION_ID or pass one)");
    exit(2)
}

fn session_id_arg(args: &[Vec<u8>], i: usize) -> String {
    match args.get(i) {
        Some(v) => core::str::from_utf8(v)
            .map(|s| s.to_string())
            .unwrap_or_else(|_| {
                println!("LOGINCTL-ERROR session id is not UTF-8");
                exit(2)
            }),
        None => default_session_id(),
    }
}

fn get_all_or_fail(c: &mut Conn, path: &str, iface: &str) -> Vec<(String, Value)> {
    match login1::get_all(c, path, iface) {
        Ok(v) => v,
        Err(e) => {
            println!("LOGINCTL-ERROR GetAll {} {}", path, e);
            exit(1)
        }
    }
}

fn find_prop<'a>(props: &'a [(String, Value)], name: &str) -> Option<&'a Value> {
    props.iter().find(|(n, _)| n == name).map(|(_, v)| v)
}

fn prop_str(props: &[(String, Value)], name: &str) -> String {
    find_prop(props, name)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn prop_bool(props: &[(String, Value)], name: &str) -> bool {
    find_prop(props, name)
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn prop_u32(props: &[(String, Value)], name: &str) -> u32 {
    find_prop(props, name)
        .and_then(Value::as_u32)
        .unwrap_or(0)
}

fn struct_str(v: Option<&Value>, index: usize) -> String {
    match v {
        Some(Value::Struct(items)) => items
            .get(index)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        _ => String::new(),
    }
}

fn struct_u32(v: Option<&Value>, index: usize) -> u32 {
    match v {
        Some(Value::Struct(items)) => items.get(index).and_then(Value::as_u32).unwrap_or(0),
        _ => 0,
    }
}

fn cmd_list_sessions(c: &mut Conn) -> i32 {
    match login1::list_sessions(c) {
        Ok(list) => {
            for s in &list {
                println!(
                    "SESSION id={} uid={} user={} seat={} path={}",
                    s.id,
                    Dec(s.uid as i64),
                    s.user,
                    if s.seat.is_empty() { "-" } else { &s.seat },
                    s.path
                );
            }
            println!("LOGINCTL-SESSIONS count={}", Dec(list.len() as i64));
            0
        }
        Err(e) => {
            println!("LOGINCTL-ERROR list-sessions {}", e);
            1
        }
    }
}

fn cmd_list_users(c: &mut Conn) -> i32 {
    match login1::list_users(c) {
        Ok(list) => {
            for u in &list {
                println!(
                    "USER uid={} name={} path={}",
                    Dec(u.uid as i64),
                    u.name,
                    u.path
                );
            }
            println!("LOGINCTL-USERS count={}", Dec(list.len() as i64));
            0
        }
        Err(e) => {
            println!("LOGINCTL-ERROR list-users {}", e);
            1
        }
    }
}

fn cmd_list_seats(c: &mut Conn) -> i32 {
    match login1::list_seats(c) {
        Ok(list) => {
            for s in &list {
                println!("SEAT id={} path={}", s.id, s.path);
            }
            println!("LOGINCTL-SEATS count={}", Dec(list.len() as i64));
            0
        }
        Err(e) => {
            println!("LOGINCTL-ERROR list-seats {}", e);
            1
        }
    }
}

fn cmd_list_inhibitors(c: &mut Conn) -> i32 {
    match login1::list_inhibitors(c) {
        Ok(list) => {
            for i in &list {
                println!(
                    "INHIBITOR what={} who={} why={} mode={} uid={} pid={}",
                    i.what,
                    i.who,
                    i.why,
                    i.mode,
                    Dec(i.uid as i64),
                    Dec(i.pid as i64)
                );
            }
            println!("LOGINCTL-INHIBITORS count={}", Dec(list.len() as i64));
            0
        }
        Err(e) => {
            println!("LOGINCTL-ERROR list-inhibitors {}", e);
            1
        }
    }
}

fn cmd_session_status(c: &mut Conn, id: &str) -> i32 {
    let path = login1::session_path(id);
    let props = get_all_or_fail(c, &path, login1::SESSION_IFACE);
    let uid = struct_u32(find_prop(&props, "User"), 0);
    let seat = struct_str(find_prop(&props, "Seat"), 0);
    println!(
        "SESSION id={} uid={} name={} seat={} active={} state={} locked={} leader={} type={} class={}",
        prop_str(&props, "Id"),
        Dec(uid as i64),
        prop_str(&props, "Name"),
        if seat.is_empty() { "-" } else { &seat },
        if prop_bool(&props, "Active") { "true" } else { "false" },
        prop_str(&props, "State"),
        if prop_bool(&props, "LockedHint") { "true" } else { "false" },
        Dec(prop_u32(&props, "Leader") as i64),
        prop_str(&props, "Type"),
        prop_str(&props, "Class"),
    );
    println!(
        "LOGINCTL-SESSION id={} path={} service={} tty={} display={} remote={}",
        prop_str(&props, "Id"),
        path,
        prop_str(&props, "Service"),
        if prop_str(&props, "TTY").is_empty() { "-" } else { "set" },
        if prop_str(&props, "Display").is_empty() { "-" } else { "set" },
        if prop_bool(&props, "Remote") { "true" } else { "false" }
    );
    0
}

fn cmd_create_session(c: &mut Conn, args: &[Vec<u8>]) -> i32 {
    let Some(pid) = args
        .first()
        .and_then(|v| core::str::from_utf8(v).ok())
        .and_then(|s| s.parse::<u32>().ok())
    else {
        usage()
    };
    let seat = args
        .get(1)
        .and_then(|v| core::str::from_utf8(v).ok())
        .unwrap_or("");
    let service = args
        .get(2)
        .and_then(|v| core::str::from_utf8(v).ok())
        .unwrap_or("loginctl");
    let vals = [
        Value::U32(getuid()),
        Value::U32(pid),
        Value::String(service.to_string()),
        Value::String("unspecified".to_string()),
        Value::String("user".to_string()),
        Value::String(String::new()),
        Value::String(seat.to_string()),
        Value::U32(0),
        Value::String(String::new()),
        Value::String(String::new()),
        Value::Bool(false),
        Value::String(String::new()),
        Value::String(String::new()),
        Value::String("loginctl".to_string()),
    ];
    let sig: String = vals.iter().map(wire::value_signature).collect();
    let m = match login1::call_manager(c, "CreateSession", &sig, &vals) {
        Ok(m) if m.kind == wire::TYPE_ERROR => return print_error(&m),
        Ok(m) => m,
        Err(e) => {
            println!("LOGINCTL-ERROR CreateSession {}", e);
            return 1;
        }
    };
    let vals = match m.values() {
        Ok(v) => v,
        Err(e) => {
            println!("LOGINCTL-ERROR CreateSession reply {}", e.text);
            return 1;
        }
    };
    if vals.len() != 6 {
        println!("LOGINCTL-ERROR CreateSession reply shape");
        return 1;
    }
    println!(
        "LOGINCTL-CREATE-SESSION id={} path={} seat={} existing={}",
        vals[0].as_str().unwrap_or(""),
        vals[1].as_str().unwrap_or(""),
        vals[3].as_str().unwrap_or(""),
        if vals[5].as_bool().unwrap_or(false) {
            "true"
        } else {
            "false"
        }
    );
    0
}

fn cmd_show(c: &mut Conn, path: &str, iface: &str, label: &str) -> i32 {
    let props = get_all_or_fail(c, path, iface);
    for (name, value) in &props {
        println!("PROP {}={}", name, wire::render_value(value));
    }
    println!("LOGINCTL-SHOW {} count={}", label, Dec(props.len() as i64));
    0
}

fn cmd_show_session(c: &mut Conn, id: &str) -> i32 {
    cmd_show(
        c,
        &login1::session_path(id),
        login1::SESSION_IFACE,
        "session",
    )
}

fn cmd_show_user(c: &mut Conn, uid: u32) -> i32 {
    cmd_show(c, &login1::user_path(uid), login1::USER_IFACE, "user")
}

fn cmd_show_seat(c: &mut Conn, id: &str) -> i32 {
    if id != login1::SEAT0 {
        println!(
            "LOGINCTL-ERROR name={} message=unknown seat",
            "org.freedesktop.login1.NoSuchSeat"
        );
        return 1;
    }
    cmd_show(c, login1::SEAT0_PATH, login1::SEAT_IFACE, "seat")
}

fn cmd_can(c: &mut Conn, op: &str) -> i32 {
    let member = match op {
        "poweroff" => "CanPowerOff",
        "reboot" => "CanReboot",
        "suspend" => "CanSuspend",
        _ => usage(),
    };
    match login1::call_manager(c, member, "", &[]) {
        Ok(m) if m.kind == wire::TYPE_ERROR => print_error(&m),
        Ok(m) => {
            let result = m
                .values()
                .ok()
                .and_then(|v| v.first().and_then(Value::as_str).map(|s| s.to_string()))
                .unwrap_or_default();
            println!("LOGINCTL-CAN op={} result={}", op, result);
            0
        }
        Err(e) => {
            println!("LOGINCTL-ERROR {} {}", member, e);
            1
        }
    }
}

fn cmd_power(c: &mut Conn, op: &str) -> i32 {
    let (member, tag) = match op {
        "poweroff" => ("PowerOff", "POWEROFF"),
        "reboot" => ("Reboot", "REBOOT"),
        "suspend" => ("Suspend", "SUSPEND"),
        _ => usage(),
    };
    match login1::call_manager(c, member, "b", &[Value::Bool(false)]) {
        Ok(m) if m.kind == wire::TYPE_ERROR => print_error(&m),
        Ok(_) => {
            println!("LOGINCTL-{}-OK", tag);
            0
        }
        Err(e) => {
            println!("LOGINCTL-ERROR {} {}", member, e);
            1
        }
    }
}

fn cmd_inhibit(c: &mut Conn, args: &[Vec<u8>]) -> i32 {
    let mut what = String::from("shutdown");
    let mut who = String::from("loginctl");
    let mut why = String::from("ferrum loginctl inhibitor");
    let mut mode = String::from("block");
    let mut hold_ms: u64 = 0;
    let mut i = 0usize;
    while i < args.len() {
        let a = core::str::from_utf8(&args[i]).unwrap_or("");
        let next = |i: &mut usize| -> Option<String> {
            *i += 1;
            args.get(*i)
                .and_then(|v| core::str::from_utf8(v).ok())
                .map(|s| s.to_string())
        };
        match a {
            "--what" => what = next(&mut i).unwrap_or_default(),
            "--who" => who = next(&mut i).unwrap_or_default(),
            "--why" => why = next(&mut i).unwrap_or_default(),
            "--mode" => mode = next(&mut i).unwrap_or_default(),
            "--hold-ms" => {
                hold_ms = next(&mut i)
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(0)
            }
            _ => usage(),
        }
        i += 1;
    }
    let vals = [
        Value::String(what.clone()),
        Value::String(who.clone()),
        Value::String(why.clone()),
        Value::String(mode.clone()),
    ];
    let mut msg = match login1::call_manager(c, "Inhibit", "ssss", &vals) {
        Ok(m) => m,
        Err(e) => {
            println!("LOGINCTL-ERROR Inhibit {}", e);
            return 1;
        }
    };
    if msg.kind == wire::TYPE_ERROR {
        return print_error(&msg);
    }
    let fds = msg.take_fds();
    let fd = msg
        .values()
        .ok()
        .and_then(|v| {
            v.into_iter().find_map(|x| match x {
                Value::UnixFd(fd) => Some(fd),
                _ => None,
            })
        })
        .or_else(|| fds.first().copied());
    let Some(fd) = fd else {
        println!("LOGINCTL-ERROR Inhibit reply carried no fd");
        return 1;
    };
    println!(
        "LOGINCTL-INHIBIT-READY what={} mode={} who={} fd={} hold_ms={}",
        what,
        mode,
        who,
        Dec(fd as i64),
        Dec(hold_ms as i64)
    );
    if hold_ms > 0 {
        let mut left = hold_ms;
        while left > 0 {
            let chunk = left.min(200);
            sleep(chunk);
            left -= chunk;
        }
    }
    close(fd as usize);
    println!("LOGINCTL-INHIBIT-RELEASED");
    0
}

fn cmd_exit(c: &mut Conn) -> i32 {
    match login1::call(
        c,
        login1::MANAGER_PATH,
        "org.ferrum.Login1",
        "Exit",
        "",
        &[],
    ) {
        Ok(m) if m.kind == wire::TYPE_ERROR => print_error(&m),
        Ok(_) => {
            println!("LOGINCTL-EXIT-OK");
            0
        }
        Err(e) => {
            println!("LOGINCTL-ERROR Exit {}", e);
            1
        }
    }
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let mut address = DEFAULT_ADDRESS.to_vec();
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
        } else {
            break;
        }
    }
    let Some(cmd) = arg_str(argc, argv, i) else { usage() };
    let mut rest: Vec<Vec<u8>> = Vec::new();
    let mut j = i + 1;
    while let Some(a) = arg_str(argc, argv, j) {
        rest.push(a.to_vec());
        j += 1;
    }
    let cmd = core::str::from_utf8(cmd).unwrap_or("");
    let mut c = open_conn(&address);
    match cmd {
        "list-sessions" => cmd_list_sessions(&mut c),
        "list-users" => cmd_list_users(&mut c),
        "list-seats" => cmd_list_seats(&mut c),
        "list-inhibitors" => cmd_list_inhibitors(&mut c),
        "create-session" => cmd_create_session(&mut c, &rest),
        "session-status" => {
            let id = session_id_arg(&rest, 0);
            cmd_session_status(&mut c, &id)
        }
        "show-session" => {
            let id = session_id_arg(&rest, 0);
            cmd_show_session(&mut c, &id)
        }
        "show-user" => match rest.first().and_then(|v| core::str::from_utf8(v).ok()).and_then(|s| s.parse::<u32>().ok()) {
            Some(uid) => cmd_show_user(&mut c, uid),
            None => usage(),
        },
        "show-seat" => match rest.first().and_then(|v| core::str::from_utf8(v).ok()) {
            Some(id) => cmd_show_seat(&mut c, id),
            None => cmd_show_seat(&mut c, login1::SEAT0),
        },
        "get-session" => {
            let Some(id) = rest.first().and_then(|v| core::str::from_utf8(v).ok()) else {
                usage()
            };
            match login1::call_manager(
                &mut c,
                "GetSession",
                "s",
                &[Value::String(id.to_string())],
            ) {
                Ok(m) if m.kind == wire::TYPE_ERROR => print_error(&m),
                Ok(m) => print_path_reply("SESSION-PATH", &m),
                Err(e) => {
                    println!("LOGINCTL-ERROR GetSession {}", e);
                    1
                }
            }
        }
        "get-user" => {
            let Some(uid) = rest.first().and_then(|v| core::str::from_utf8(v).ok()).and_then(|s| s.parse::<u32>().ok()) else {
                usage()
            };
            match login1::call_manager(&mut c, "GetUser", "u", &[Value::U32(uid)]) {
                Ok(m) if m.kind == wire::TYPE_ERROR => print_error(&m),
                Ok(m) => print_path_reply("USER-PATH", &m),
                Err(e) => {
                    println!("LOGINCTL-ERROR GetUser {}", e);
                    1
                }
            }
        }
        "get-seat" => {
            let id = rest
                .first()
                .and_then(|v| core::str::from_utf8(v).ok())
                .unwrap_or(login1::SEAT0);
            match login1::call_manager(
                &mut c,
                "GetSeat",
                "s",
                &[Value::String(id.to_string())],
            ) {
                Ok(m) if m.kind == wire::TYPE_ERROR => print_error(&m),
                Ok(m) => print_path_reply("SEAT-PATH", &m),
                Err(e) => {
                    println!("LOGINCTL-ERROR GetSeat {}", e);
                    1
                }
            }
        }
        // Manager-level lock/unlock: logind's LockSessions/UnlockSessions
        // emit Lock/Unlock to every active session.  This is the call the
        // greeter's Lock tool forwards (there is no session of its own).
        "lock-sessions" => login1::call_manager(&mut c, "LockSessions", "", &[])
            .map(|m| {
                if m.kind == wire::TYPE_ERROR { print_error(&m) } else {
                    println!("LOGINCTL-LOCK-SESSIONS-OK");
                    0
                }
            })
            .unwrap_or_else(|e| { println!("LOGINCTL-ERROR LockSessions {}", e); 1 }),
        "unlock-sessions" => login1::call_manager(&mut c, "UnlockSessions", "", &[])
            .map(|m| {
                if m.kind == wire::TYPE_ERROR { print_error(&m) } else {
                    println!("LOGINCTL-UNLOCK-SESSIONS-OK");
                    0
                }
            })
            .unwrap_or_else(|e| { println!("LOGINCTL-ERROR UnlockSessions {}", e); 1 }),
        "lock-session" => {
            let id = session_id_arg(&rest, 0);
            call(
                &mut c,
                &login1::session_path(&id),
                login1::SESSION_IFACE,
                "Lock",
                "",
                &[],
            )
        }
        "unlock-session" => {
            let id = session_id_arg(&rest, 0);
            call(
                &mut c,
                &login1::session_path(&id),
                login1::SESSION_IFACE,
                "Unlock",
                "",
                &[],
            )
        }
        "activate" | "activate-session" => {
            let id = session_id_arg(&rest, 0);
            call(
                &mut c,
                &login1::session_path(&id),
                login1::SESSION_IFACE,
                "Activate",
                "",
                &[],
            )
        }
        "terminate-session" => {
            let id = session_id_arg(&rest, 0);
            match login1::call_manager(
                &mut c,
                "TerminateSession",
                "s",
                &[Value::String(id.to_string())],
            ) {
                Ok(m) if m.kind == wire::TYPE_ERROR => print_error(&m),
                Ok(_) => {
                    println!("LOGINCTL-TERMINATE-OK id={}", id);
                    0
                }
                Err(e) => {
                    println!("LOGINCTL-ERROR TerminateSession {}", e);
                    1
                }
            }
        }
        "kill-session" => {
            let Some(id) = rest.first().and_then(|v| core::str::from_utf8(v).ok()) else {
                usage()
            };
            let sig = rest
                .get(1)
                .and_then(|v| core::str::from_utf8(v).ok())
                .and_then(|s| s.parse::<i32>().ok())
                .unwrap_or(SIGTERM as i32);
            let whom = rest
                .get(2)
                .and_then(|v| core::str::from_utf8(v).ok())
                .unwrap_or("leader");
            call(
                &mut c,
                &login1::session_path(id),
                login1::SESSION_IFACE,
                "Kill",
                "si",
                &[Value::String(whom.to_string()), Value::I32(sig)],
            )
        }
        "can-poweroff" => cmd_can(&mut c, "poweroff"),
        "can-reboot" => cmd_can(&mut c, "reboot"),
        "can-suspend" => cmd_can(&mut c, "suspend"),
        "poweroff" => cmd_power(&mut c, "poweroff"),
        "reboot" => cmd_power(&mut c, "reboot"),
        "suspend" => cmd_power(&mut c, "suspend"),
        "inhibit" => cmd_inhibit(&mut c, &rest),
        "exit" => cmd_exit(&mut c),
        "help" | "--help" | "-h" => usage(),
        _ => usage(),
    }
}
