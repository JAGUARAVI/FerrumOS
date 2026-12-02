//! `pam_systemd.so`: create and release the login session.
//!
//! Two real registrations are made:
//!   * `org.freedesktop.login1.CreateSession` over the native D-Bus broker,
//!     with the calling pid as leader, the PAM service as `Service`, the
//!     requested type/class/seat/TTY and `pam` as the auth type.  The returned
//!     session id is published as `XDG_SESSION_ID`; closing calls
//!     `ReleaseSession`.
//!   * the kernel session (`SYS_SESSION`), which the native `login`, `dm` and
//!     `credprobe` paths use.  Closing leaves it.
//!
//! It also creates a private `XDG_RUNTIME_DIR` (`/tmp/run-user-<uid>`, mode
//! 0700, owned by the target account) because FerrumOS has no `/run` tmpfs.
//! Arguments: `address=PATH` (default `/run/dbus/system_bus_socket`),
//! `type=tty|wayland|x11|unspecified`, `class=user`, `seat=seat0`, `vtnr=N`,
//! `desktop=NAME`, `kernel=0`, `optional=1`.  `optional` turns a missing bus
//! into a warning/success; the default fails the session, because a login
//! stack that requested session registration should not silently skip it.
#![no_std]
#![no_main]

extern crate alloc;

include!("../../userlib.rs");
#[path = "../types.rs"]
mod types;
include!("../module_common.rs");

#[path = "../../dbus/alloc.rs"]
mod native_alloc;
#[path = "../../dbus/os.rs"]
mod os;
#[path = "../../dbus/wire.rs"]
mod wire;
#[path = "../../dbus/conn.rs"]
mod conn;
#[path = "../../dbus/login1.rs"]
mod login1;

use alloc::string::{String, ToString};

use crate::conn::{Conn, Options};
use crate::types::*;
use crate::wire::Value;

const DEFAULT_BUS: &[u8] = b"/run/dbus/system_bus_socket";

fn dec(buf: &mut [u8], mut v: u64) -> usize {
    let mut tmp = [0u8; 24];
    let mut n = 0usize;
    if v == 0 {
        buf[0] = b'0';
        return 1;
    }
    while v > 0 && n < tmp.len() {
        tmp[n] = b'0' + (v % 10) as u8;
        v /= 10;
        n += 1;
    }
    for i in 0..n {
        buf[i] = tmp[n - 1 - i];
    }
    n
}

fn read_file(path: &[u8], out: &mut [u8]) -> Option<usize> {
    let fd = open(path, O_RDONLY);
    if fd < 0 {
        return None;
    }
    let mut n = 0usize;
    while n < out.len() {
        let r = read(fd as usize, &mut out[n..]);
        if r <= 0 {
            break;
        }
        n += r as usize;
    }
    close(fd as usize);
    if n == 0 { None } else { Some(n) }
}

/// `(uid, gid)` from `/etc/passwd` (writable FFS2 seed first).
fn account_ids(user: &[u8]) -> Option<(u32, u32)> {
    let mut buf = [0u8; 8192];
    for path in [&b"/disk/etc/passwd"[..], &b"/etc/passwd"[..]] {
        let Some(n) = read_file(path, &mut buf) else {
            continue;
        };
        for line in buf[..n].split(|&c| c == b'\n') {
            let mut f = line.split(|&c| c == b':');
            if !eq(f.next().unwrap_or(b""), user) {
                continue;
            }
            let _ = f.next();
            let uid = f.next().and_then(parse_u32);
            let gid = f.next().and_then(parse_u32);
            return Some((uid?, gid?));
        }
    }
    None
}

unsafe fn make_runtime_dir(
    uid: u32,
    gid: u32,
    out: &mut [u8; 160],
    why: &mut &'static [u8],
) -> Option<usize> {
    let prefix = b"/tmp/run-user-";
    let mut n = prefix.len();
    out[..n].copy_from_slice(prefix);
    let mut digits = [0u8; 24];
    let d = dec(&mut digits, uid as u64);
    out[n..n + d].copy_from_slice(&digits[..d]);
    n += d;
    let r = mkdir(&out[..n]);
    if r < 0 && r != -9 {
        *why = b"runtime mkdir";
        return None;
    }
    if chmod(&out[..n], 0o700) < 0 {
        *why = b"runtime chmod";
        return None;
    }
    if chown(&out[..n], uid as i32, gid as i32) < 0 {
        *why = b"runtime chown";
        return None;
    }
    Some(n)
}

fn env_num(pamh: *mut c_void, name: &[u8], value: u64) -> c_int {
    let mut buf = [0u8; 32];
    let n = dec(&mut buf, value);
    unsafe { putenv(pamh, name, &buf[..n]) }
}

fn arg_or<'a>(args: *mut *const c_char, key: &[u8], default: &'a [u8]) -> &'a [u8] {
    arg(args, key).unwrap_or(default)
}

unsafe extern "C" fn open_session(
    pamh: *mut c_void,
    _flags: c_int,
    args: *mut *const c_char,
) -> c_int {
    let Some(user) = user(pamh) else {
        return PAM_USER_UNKNOWN;
    };
    let Some((uid, gid)) = account_ids(user) else {
        return PAM_USER_UNKNOWN;
    };
    let ty = arg_or(args, b"type", b"unspecified");
    let class = arg_or(args, b"class", b"user");
    if !eq(class, b"user") {
        return PAM_SESSION_ERR;
    }
    let seat = arg_or(args, b"seat", b"seat0");
    let desktop = arg(args, b"desktop").unwrap_or(b"");
    let vtnr = arg(args, b"vtnr").and_then(parse_u32).unwrap_or(0);
    let tty = item(pamh, PAM_TTY).unwrap_or(b"");
    let service = item(pamh, PAM_SERVICE).unwrap_or(b"unknown");
    let address = arg(args, b"address").unwrap_or(DEFAULT_BUS);
    let optional = has_arg(args, b"optional");

    // 1. logind session.  A missing/unreachable bus is not silently treated
    // as a session unless the administrator explicitly asked for optional.
    let mut logind_ok = false;
    let mut logind_id: [u8; 32] = [0; 32];
    let mut logind_len = 0usize;
    let mut logind_path: [u8; 96] = [0; 96];
    let mut logind_path_len = 0usize;
    let mut logind_seat: [u8; 32] = [0; 32];
    let mut logind_seat_len = 0usize;
    let mut opts = Options::new();
    opts.negotiate_unix_fd = false;
    opts.auth_timeout_ms = 3000;
    opts.call_timeout_ms = 5000;
    match Conn::connect(address, &opts) {
        Err(e) => {
            if !optional {
                let _ = say_error(pamh, b"logind session registration failed");
                let _ = e;
                return PAM_SESSION_ERR;
            }
        }
        Ok(mut c) => {
            let vals = [
                Value::U32(uid),
                Value::U32(getpid() as u32),
                Value::String(
                    core::str::from_utf8(service).unwrap_or("unknown").to_string(),
                ),
                Value::String(core::str::from_utf8(ty).unwrap_or("unspecified").to_string()),
                Value::String("user".to_string()),
                Value::String(core::str::from_utf8(desktop).unwrap_or("").to_string()),
                Value::String(core::str::from_utf8(seat).unwrap_or("seat0").to_string()),
                Value::U32(vtnr),
                Value::String(core::str::from_utf8(tty).unwrap_or("").to_string()),
                Value::String(String::new()),
                Value::Bool(false),
                Value::String(String::new()),
                Value::String(String::new()),
                Value::String("pam".to_string()),
            ];
            let sig: alloc::string::String = vals.iter().map(wire::value_signature).collect();
            match login1::call_manager(&mut c, "CreateSession", &sig, &vals) {
                Ok(m) if m.kind == wire::TYPE_RETURN => match m.values() {
                    Ok(v) => {
                        if let Some(id) = v.first().and_then(Value::as_str) {
                            let n = id.len().min(logind_id.len());
                            logind_id[..n].copy_from_slice(id.as_bytes());
                            logind_len = n;
                            logind_ok = true;
                        }
                        // CreateSession returns (id, object path, runtime
                        // path, seat, vtnr, existing).  Publish the real
                        // session path/seat when the service supplied them;
                        // pam_systemd exposes these as XDG_SESSION_PATH and
                        // XDG_SEAT.
                        if let Some(path) = v.get(1).and_then(Value::as_str) {
                            let n = path.len().min(logind_path.len());
                            logind_path[..n].copy_from_slice(path.as_bytes());
                            logind_path_len = n;
                        }
                        if let Some(s) = v.get(3).and_then(Value::as_str) {
                            let n = s.len().min(logind_seat.len());
                            logind_seat[..n].copy_from_slice(s.as_bytes());
                            logind_seat_len = n;
                        }
                    }
                    Err(_) => {}
                },
                Ok(m) => {
                    let _ = m;
                }
                Err(_) => {}
            }
        }
    }
    if !logind_ok && !optional {
        return PAM_SESSION_ERR;
    }

    // 2. Kernel session.  `session_get` first so an already-registered
    // process (for example a session worker's child) is reused.
    let mut kernel_ok = false;
    let mut kernel_id = 0u32;
    if arg(args, b"kernel") != Some(&b"0"[..]) {
        let mut s = NativeSessionV1::zeroed();
        if session_get(&mut s) == 0 {
            kernel_ok = true;
            kernel_id = s.id;
        } else {
            let mut req = NativeSessionV1::zeroed();
            req.seat = 0;
            req.flags = SESSION_FLAG_INTERACTIVE;
            if session_join(&mut req, 0) == 0 {
                kernel_ok = true;
                kernel_id = req.id;
            } else if !optional {
                let _ = say_error(pamh, b"kernel session join failed");
                // Roll back the logind record rather than leaving a session
                // that the kernel did not accept.
                if logind_ok {
                    let mut c2 = Conn::connect(address, &opts).ok();
                    if let Some(c2) = c2.as_mut() {
                        let id = core::str::from_utf8(&logind_id[..logind_len]).unwrap_or("");
                        let _ = login1::call_manager(
                            c2,
                            "ReleaseSession",
                            "s",
                            &[Value::String(id.to_string())],
                        );
                    }
                }
                return PAM_SESSION_ERR;
            }
        }
    }

    // 3. XDG session environment.  The id prefers logind's id, then the
    // kernel session id, and an unregistered optional stack gets an empty id.
    let mut idbuf = [0u8; 32];
    let idlen = if logind_ok {
        idbuf[..logind_len].copy_from_slice(&logind_id[..logind_len]);
        logind_len
    } else if kernel_ok {
        dec(&mut idbuf, kernel_id as u64)
    } else {
        0
    };
    let _ = putenv(pamh, b"XDG_SESSION_ID", &idbuf[..idlen]);
    let _ = putenv(pamh, b"XDG_SESSION_TYPE", ty);
    let _ = putenv(pamh, b"XDG_SESSION_CLASS", b"user");
    let _ = putenv(pamh, b"XDG_SEAT", seat);
    let _ = env_num(pamh, b"XDG_VTNR", vtnr as u64);
    if logind_path_len > 0 {
        let _ = putenv(pamh, b"XDG_SESSION_PATH", &logind_path[..logind_path_len]);
    }
    if logind_seat_len > 0 {
        let _ = putenv(pamh, b"XDG_SEAT", &logind_seat[..logind_seat_len]);
    }
    if !desktop.is_empty() {
        let _ = putenv(pamh, b"XDG_SESSION_DESKTOP", desktop);
    }
    let mut runtime = [0u8; 160];
    let mut why: &'static [u8] = b"runtime dir";
    if let Some(n) = make_runtime_dir(uid, gid, &mut runtime, &mut why) {
        let _ = putenv(pamh, b"XDG_RUNTIME_DIR", &runtime[..n]);
    } else {
        let _ = say_error(pamh, why);
        return PAM_SESSION_ERR;
    }
    let _ = putenv(pamh, b"PAM_SYSTEMD_LOGIND", if logind_ok { b"1" } else { b"0" });
    let _ = putenv(pamh, b"PAM_SYSTEMD_KERNEL", if kernel_ok { b"1" } else { b"0" });
    PAM_SUCCESS
}

unsafe extern "C" fn close_session(
    pamh: *mut c_void,
    _flags: c_int,
    args: *mut *const c_char,
) -> c_int {
    let address = arg(args, b"address").unwrap_or(DEFAULT_BUS);
    let mut rc = PAM_SUCCESS;
    let id = getenv(pamh, b"XDG_SESSION_ID").unwrap_or(b"");
    if getenv(pamh, b"PAM_SYSTEMD_LOGIND") == Some(b"1") && !id.is_empty() {
        let mut opts = Options::new();
        opts.negotiate_unix_fd = false;
        opts.auth_timeout_ms = 3000;
        opts.call_timeout_ms = 5000;
        match Conn::connect(address, &opts) {
            Ok(mut c) => {
                let sid = core::str::from_utf8(id).unwrap_or("");
                match login1::call_manager(
                    &mut c,
                    "ReleaseSession",
                    "s",
                    &[Value::String(sid.to_string())],
                ) {
                    Ok(m) if m.kind == wire::TYPE_RETURN => {}
                    _ => rc = PAM_SESSION_ERR,
                }
            }
            Err(_) => rc = PAM_SESSION_ERR,
        }
    }
    if getenv(pamh, b"PAM_SYSTEMD_KERNEL") == Some(b"1") {
        let r = session_leave();
        if r != 0 && r != -3 {
            rc = PAM_SESSION_ERR;
        }
    }
    rc
}

unsafe extern "C" fn ok(
    _pamh: *mut c_void,
    _flags: c_int,
    _args: *mut *const c_char,
) -> c_int {
    PAM_SUCCESS
}

#[no_mangle]
pub static FERRUM_PAM_MODULE_SYSTEMD: PamModule = PamModule {
    name: b"pam_systemd\0".as_ptr() as *const c_char,
    authenticate: Some(ok),
    setcred: Some(ok),
    acct_mgmt: Some(ok),
    open_session: Some(open_session),
    close_session: Some(close_session),
    chauthtok: Some(ok),
};

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    0
}
