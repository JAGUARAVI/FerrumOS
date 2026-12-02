//! `dm-auth`: the display manager's short-lived PAM session worker.
//!
//! dm forks no PAM code in its long-lived root process.  It spawns this small
//! dynamically linked client with two pipes, writes the hex-encoded user and
//! password, and reads a bounded line protocol back.  The worker owns the
//! Argon2 work area (31 MiB under TCG) in a fresh address space, runs
//! `pam_authenticate`, `pam_acct_mgmt`, `pam_setcred` and `pam_open_session`,
//! copies the PAM environment, closes the session and exits.
//!
//! Input (stdin):  `AUTH <hex-user> <hex-password>\n`
//! Output (stdout):
//!   `OK\n`
//!   `UID <n>\nGID <n>\nHOME <path>\nSHELL <path>\n`
//!   `ENV <NAME>=<value>\n` ...
//!   `END\n`
//! or `FAIL <code> <message>\nEND\n`.
//!
//! This is the GDM `gdm-session-worker` shape: authentication is not in the
//! greeter, and it is not in the long-lived manager either.

#![no_std]
#![no_main]

include!("../userlib.rs");

#[path = "../pam/types.rs"]
mod types;

use crate::types::*;

const MAX_LINE: usize = 512;

fn read_line(fd: usize, out: &mut [u8]) -> Option<usize> {
    let mut n = 0usize;
    loop {
        if n >= out.len() {
            return Some(n);
        }
        let mut b = [0u8; 1];
        let r = read(fd, &mut b);
        if r <= 0 {
            return if n == 0 { None } else { Some(n) };
        }
        if b[0] == b'\n' {
            return Some(n);
        }
        if b[0] != b'\r' {
            out[n] = b[0];
            n += 1;
        }
    }
}

fn out_line(buf: &[u8]) {
    let mut line = [0u8; 640];
    let n = buf.len().min(line.len() - 2);
    line[..n].copy_from_slice(&buf[..n]);
    line[n] = b'\n';
    let _ = write_all(1, &line[..n + 1]);
}

fn hex_decode(s: &[u8], out: &mut [u8]) -> Option<usize> {
    if s.len() % 2 != 0 || s.len() / 2 > out.len() {
        return None;
    }
    fn nib(c: u8) -> Option<u8> {
        match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        }
    }
    for i in 0..s.len() / 2 {
        out[i] = (nib(s[i * 2])? << 4) | nib(s[i * 2 + 1])?;
    }
    Some(s.len() / 2)
}

fn cstr(dst: &mut [u8], s: &[u8]) -> usize {
    let n = s.len().min(dst.len() - 1);
    dst[..n].copy_from_slice(&s[..n]);
    dst[n] = 0;
    n
}

unsafe fn c_bytes<'a>(p: *const core::ffi::c_char) -> &'a [u8] {
    if p.is_null() {
        return &[];
    }
    let mut n = 0usize;
    while n < 1024 && *p.add(n) != 0 {
        n += 1;
    }
    core::slice::from_raw_parts(p as *const u8, n)
}

fn parse_u32(s: &[u8]) -> Option<u32> {
    if s.is_empty() {
        return None;
    }
    let mut v = 0u32;
    for &b in s {
        if !b.is_ascii_digit() {
            return None;
        }
        v = v.saturating_mul(10).saturating_add((b - b'0') as u32);
    }
    Some(v)
}

fn passwd_lookup(user: &[u8]) -> Option<(u32, u32, [u8; 128], usize, [u8; 128], usize)> {
    let mut buf = [0u8; 4096];
    let fd = open(b"/disk/etc/passwd", O_RDONLY);
    let n = if fd >= 0 {
        let mut n = 0usize;
        while n < buf.len() {
            let r = read(fd as usize, &mut buf[n..]);
            if r <= 0 {
                break;
            }
            n += r as usize;
        }
        close(fd as usize);
        n
    } else {
        0
    };
    let n = if n > 0 {
        n
    } else {
        let fd = open(b"/etc/passwd", O_RDONLY);
        if fd < 0 {
            return None;
        }
        let mut n = 0usize;
        while n < buf.len() {
            let r = read(fd as usize, &mut buf[n..]);
            if r <= 0 {
                break;
            }
            n += r as usize;
        }
        close(fd as usize);
        n
    };
    for line in buf[..n].split(|&b| b == b'\n') {
        let mut f = line.split(|&b| b == b':');
        let Some(name) = f.next() else { continue };
        if name != user {
            continue;
        }
        let _ = f.next();
        let uid = f.next().and_then(parse_u32)?;
        let gid = f.next().and_then(parse_u32)?;
        let _ = f.next();
        let home = f.next().unwrap_or(b"/");
        let shell = f.next().unwrap_or(b"/bin/sh");
        let mut h = [0u8; 128];
        let mut s = [0u8; 128];
        let hn = home.len().min(127);
        h[..hn].copy_from_slice(&home[..hn]);
        let sn = shell.len().min(127);
        s[..sn].copy_from_slice(&shell[..sn]);
        return Some((uid, gid, h, hn, s, sn));
    }
    None
}

extern "C" {
    fn pam_start(
        service: *const core::ffi::c_char,
        user: *const core::ffi::c_char,
        conv: *const PamConv,
        pamh: *mut *mut core::ffi::c_void,
    ) -> core::ffi::c_int;
    fn pam_end(pamh: *mut core::ffi::c_void, status: core::ffi::c_int) -> core::ffi::c_int;
    fn pam_authenticate(pamh: *mut core::ffi::c_void, flags: core::ffi::c_int) -> core::ffi::c_int;
    fn pam_acct_mgmt(pamh: *mut core::ffi::c_void, flags: core::ffi::c_int) -> core::ffi::c_int;
    fn pam_setcred(pamh: *mut core::ffi::c_void, flags: core::ffi::c_int) -> core::ffi::c_int;
    fn pam_open_session(pamh: *mut core::ffi::c_void, flags: core::ffi::c_int) -> core::ffi::c_int;
    fn pam_close_session(pamh: *mut core::ffi::c_void, flags: core::ffi::c_int) -> core::ffi::c_int;
    fn pam_set_item(
        pamh: *mut core::ffi::c_void,
        item_type: core::ffi::c_int,
        item: *const core::ffi::c_void,
    ) -> core::ffi::c_int;
    fn pam_getenv(
        pamh: *mut core::ffi::c_void,
        name: *const core::ffi::c_char,
    ) -> *const core::ffi::c_char;
    fn pam_ferrum_getenvlist(
        pamh: *mut core::ffi::c_void,
    ) -> *mut *mut core::ffi::c_char;
    fn pam_strerror(
        pamh: *mut core::ffi::c_void,
        errnum: core::ffi::c_int,
    ) -> *const core::ffi::c_char;
}

struct ConvData {
    user: *const u8,
    user_len: usize,
    pass: *const u8,
    pass_len: usize,
}

static mut RESP_BUF: [[u8; 256]; 4] = [[0; 256]; 4];
static mut RESPS: [PamResponse; 4] = [PamResponse {
    resp: core::ptr::null_mut(),
    resp_retcode: 0,
}; 4];

unsafe extern "C" fn conv(
    num_msg: core::ffi::c_int,
    msg: *mut *const PamMessage,
    resp: *mut *mut PamResponse,
    data: *mut core::ffi::c_void,
) -> core::ffi::c_int {
    if num_msg <= 0 || num_msg > 4 || msg.is_null() || resp.is_null() {
        return PAM_CONV_ERR;
    }
    let d = &*(data as *const ConvData);
    for i in 0..num_msg as usize {
        let m = &**msg.add(i);
        if m.msg.is_null() {
            return PAM_CONV_ERR;
        }
        let text = c_bytes(m.msg);
        if m.msg_style == PAM_ERROR_MSG || m.msg_style == PAM_TEXT_INFO {
            write_all(2, b"DM-AUTH-PAM: ");
            write_all(2, text);
            write_all(2, b"\n");
            RESPS[i].resp = core::ptr::null_mut();
            RESPS[i].resp_retcode = 0;
            continue;
        }
        let (src, len) = if m.msg_style == PAM_PROMPT_ECHO_ON {
            (d.user, d.user_len)
        } else if m.msg_style == PAM_PROMPT_ECHO_OFF {
            (d.pass, d.pass_len)
        } else {
            return PAM_CONV_ERR;
        };
        let n = len.min(RESP_BUF[i].len() - 1);
        if n > 0 && !src.is_null() {
            RESP_BUF[i][..n].copy_from_slice(core::slice::from_raw_parts(src, n));
        }
        RESP_BUF[i][n] = 0;
        RESPS[i].resp = RESP_BUF[i].as_mut_ptr() as *mut core::ffi::c_char;
        RESPS[i].resp_retcode = 0;
    }
    *resp = RESPS.as_mut_ptr();
    PAM_SUCCESS
}

unsafe fn auth_main(service_name: &[u8]) -> i32 {
    let mut line = [0u8; MAX_LINE];
    let Some(n) = read_line(0, &mut line) else {
        out_line(b"FAIL 3 no request");
        out_line(b"END");
        return 1;
    };
    let l = &line[..n];
    let mut toks = [&[][..]; 4];
    let mut nt = 0usize;
    for t in l.split(|&b| b == b' ') {
        if !t.is_empty() && nt < toks.len() {
            toks[nt] = t;
            nt += 1;
        }
    }
    if nt != 3 || toks[0] != b"AUTH" {
        out_line(b"FAIL 3 bad request");
        out_line(b"END");
        return 1;
    }
    let mut user = [0u8; 128];
    let mut pass = [0u8; 256];
    let Some(un) = hex_decode(toks[1], &mut user) else {
        out_line(b"FAIL 3 bad user");
        out_line(b"END");
        return 1;
    };
    let Some(pn) = hex_decode(toks[2], &mut pass) else {
        out_line(b"FAIL 3 bad password");
        out_line(b"END");
        return 1;
    };
    if un == 0 || pn > 128 {
        out_line(b"FAIL 3 bad credential length");
        out_line(b"END");
        return 1;
    }

    let mut service = [0u8; 64];
    let mut u = [0u8; 128];
    let mut p = [0u8; 256];
    cstr(&mut service, if service_name.is_empty() { b"ferrum-dm" } else { service_name });
    cstr(&mut u, &user[..un]);
    cstr(&mut p, &pass[..pn]);
    let conv_data = ConvData {
        user: user.as_ptr(),
        user_len: un,
        pass: pass.as_ptr(),
        pass_len: pn,
    };
    let pc = PamConv {
        conv: Some(conv),
        appdata_ptr: &conv_data as *const ConvData as *mut core::ffi::c_void,
    };
    let mut pamh: *mut core::ffi::c_void = core::ptr::null_mut();
    let rc = pam_start(
        service.as_ptr() as *const core::ffi::c_char,
        u.as_ptr() as *const core::ffi::c_char,
        &pc,
        &mut pamh,
    );
    if rc != PAM_SUCCESS || pamh.is_null() {
        let mut b = [0u8; 128];
        let msg = b"pam_start failed";
        let mut o = 0usize;
        for &c in b"FAIL " { b[o] = c; o += 1; }
        let mut v = rc.max(0) as u32;
        let mut tmp = [0u8; 12];
        let mut tn = 0usize;
        if v == 0 { tmp[0] = b'0'; tn = 1; } else {
            while v > 0 { tmp[tn] = b'0' + (v % 10) as u8; v /= 10; tn += 1; }
        }
        while tn > 0 { b[o] = tmp[tn - 1]; o += 1; tn -= 1; }
        b[o] = b' '; o += 1;
        for &c in msg { b[o] = c; o += 1; }
        out_line(&b[..o]);
        out_line(b"END");
        return 1;
    }
    let _ = pam_set_item(pamh, PAM_TTY, b"seat0\0".as_ptr() as *const core::ffi::c_void);
    let _ = pam_set_item(pamh, PAM_RHOST, b"local\0".as_ptr() as *const core::ffi::c_void);
    let _ = pam_set_item(pamh, PAM_RUSER, b"greeter\0".as_ptr() as *const core::ffi::c_void);

    // Passwords reach the modules through the conversation, exactly as a
    // Linux-PAM client does; PAM_AUTHTOK is module-private and is not seeded
    // by the application.
    let mut rc = pam_authenticate(pamh, 0);
    if rc == PAM_SUCCESS {
        rc = pam_acct_mgmt(pamh, 0);
    }
    if rc == PAM_SUCCESS {
        rc = pam_setcred(pamh, PAM_ESTABLISH_CRED);
    }
    if rc == PAM_SUCCESS {
        rc = pam_open_session(pamh, 0);
    }
    if rc != PAM_SUCCESS {
        let mut b = [0u8; 320];
        let mut o = 0usize;
        for &c in b"FAIL " { b[o] = c; o += 1; }
        let mut v = rc.max(0) as u32;
        let mut tmp = [0u8; 12];
        let mut tn = 0usize;
        if v == 0 { tmp[0] = b'0'; tn = 1; } else {
            while v > 0 { tmp[tn] = b'0' + (v % 10) as u8; v /= 10; tn += 1; }
        }
        while tn > 0 { b[o] = tmp[tn - 1]; o += 1; tn -= 1; }
        b[o] = b' '; o += 1;
        let es = c_bytes(pam_strerror(pamh, rc));
        for &c in es {
            if o < b.len() - 1 { b[o] = c; o += 1; }
        }
        out_line(&b[..o]);
        out_line(b"END");
        let _ = pam_end(pamh, rc);
        return 1;
    }

    let Some((uid, gid, home, hn, shell, sn)) = passwd_lookup(&user[..un]) else {
        out_line(b"FAIL 10 unknown account");
        out_line(b"END");
        let _ = pam_close_session(pamh, 0);
        let _ = pam_setcred(pamh, PAM_DELETE_CRED);
        let _ = pam_end(pamh, PAM_USER_UNKNOWN);
        return 1;
    };
    out_line(b"OK");
    let mut b = [0u8; 256];
    let mut o = 0usize;
    for &c in b"UID " { b[o] = c; o += 1; }
    let mut v = uid;
    let mut tmp = [0u8; 12];
    let mut tn = 0usize;
    if v == 0 { tmp[0] = b'0'; tn = 1; } else {
        while v > 0 { tmp[tn] = b'0' + (v % 10) as u8; v /= 10; tn += 1; }
    }
    while tn > 0 { b[o] = tmp[tn - 1]; o += 1; tn -= 1; }
    out_line(&b[..o]);
    o = 0;
    for &c in b"GID " { b[o] = c; o += 1; }
    v = gid;
    tn = 0;
    if v == 0 { tmp[0] = b'0'; tn = 1; } else {
        while v > 0 { tmp[tn] = b'0' + (v % 10) as u8; v /= 10; tn += 1; }
    }
    while tn > 0 { b[o] = tmp[tn - 1]; o += 1; tn -= 1; }
    out_line(&b[..o]);
    o = 0;
    for &c in b"HOME " { b[o] = c; o += 1; }
    for &c in &home[..hn] { b[o] = c; o += 1; }
    out_line(&b[..o]);
    o = 0;
    for &c in b"SHELL " { b[o] = c; o += 1; }
    for &c in &shell[..sn] { b[o] = c; o += 1; }
    out_line(&b[..o]);

    // Forward the complete PAM environment.  dm builds the session launcher
    // environment from this list, so pam_env/pam_systemd/pam_limits values and
    // any application-specific entries reach the real session instead of a
    // hard-coded five-name whitelist.
    let env = pam_ferrum_getenvlist(pamh);
    if !env.is_null() {
        let mut i = 0usize;
        while i < 64 {
            let p = *env.add(i);
            if p.is_null() {
                break;
            }
            let val = c_bytes(p);
            if val.is_empty() || val.len() > 300 {
                i += 1;
                continue;
            }
            let mut eb = [0u8; 512];
            let mut eo = 0usize;
            for &c in b"ENV " {
                eb[eo] = c;
                eo += 1;
            }
            for &c in val {
                if eo < eb.len() - 1 {
                    eb[eo] = c;
                    eo += 1;
                }
            }
            out_line(&eb[..eo]);
            i += 1;
        }
    }
    out_line(b"END");

    // Keep the PAM session open until the display manager releases it.  This
    // is the session-worker shape: pam_systemd's logind record is tied to a
    // live worker, not to a process that exits a millisecond after login.
    // EOF (the old dm behaviour) releases immediately.
    loop {
        let mut release = [0u8; 32];
        match read_line(0, &mut release) {
            Some(n) => {
                if &release[..n] == b"RELEASE" {
                    break;
                }
            }
            None => break,
        }
    }
    let _ = pam_close_session(pamh, 0);
    let _ = pam_setcred(pamh, PAM_DELETE_CRED);
    let _ = pam_end(pamh, PAM_SUCCESS);
    out_line(b"CLOSED");
    0
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let mut service: &[u8] = b"ferrum-dm";
    let mut i = 1usize;
    while i < argc {
        if let Some(a) = unsafe { argv_get(argc, argv, i) } {
            if a == b"--service" {
                i += 1;
                if let Some(v) = unsafe { argv_get(argc, argv, i) } {
                    service = v;
                }
            } else if a == b"--close-fd" {
                i += 1;
                if let Some(v) = unsafe { argv_get(argc, argv, i) } {
                    let mut fd = 0usize;
                    let mut ok = !v.is_empty();
                    for &c in v {
                        if !c.is_ascii_digit() {
                            ok = false;
                            break;
                        }
                        fd = fd.saturating_mul(10).saturating_add((c - b'0') as usize);
                    }
                    if ok && fd > 2 {
                        let _ = close(fd);
                    }
                }
            }
        }
        i += 1;
    }
    unsafe { auth_main(service) }
}
