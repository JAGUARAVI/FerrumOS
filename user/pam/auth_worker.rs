//! `pam-auth`: a small PAM authentication worker for the native login tools.
//!
//! `login`, `su` and `passwd` are static native binaries: they cannot link
//! `libpam.so.0` (the native loader is only linked into dynamic images) and
//! they deliberately own the credential/session transition themselves.  This
//! worker is the missing piece: it is a *dynamic* native client that runs the
//! real PAM stack for the named service and reports the result over a bounded
//! line protocol.  The caller keeps its own `switch_to_uid`/`exec_shell` code
//! and uses this only for authentication, account management and the optional
//! session hook.
//!
//! Input (stdin), one line:
//!   `AUTHHEX <service> <hex-user> <hex-password> [hex-tty]`
//!   `ACCT    <service> <hex-user>`
//!   `CHPASS  <service> <hex-user> <hex-old> <hex-new>`
//!
//! Output (stdout):
//!   `OK\n` then for AUTH/ACCT the PAM environment as `ENV NAME=value\n`,
//!   then `END\n`; or `FAIL <code> <message>\nEND\n`.
//!
//! `AUTHHEX` runs authenticate → account → setcred → open_session, then waits
//! for `RELEASE\n` (or EOF) before closing the session.  That is the session
//! worker shape `pam_systemd` needs: the logind record is tied to a live
//! process, not one that exits immediately.

#![no_std]
#![no_main]

include!("../userlib.rs");

use core::ffi::{c_char, c_int, c_void};

#[repr(C)]
#[derive(Clone, Copy)]
struct PamMessage {
    msg_style: c_int,
    msg: *const c_char,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct PamResponse {
    resp: *mut c_char,
    resp_retcode: c_int,
}

#[repr(C)]
struct PamConv {
    conv: Option<
        unsafe extern "C" fn(
            c_int,
            *mut *const PamMessage,
            *mut *mut PamResponse,
            *mut c_void,
        ) -> c_int,
    >,
    appdata_ptr: *mut c_void,
}

const PAM_SUCCESS: c_int = 0;
const PAM_CONV_ERR: c_int = 19;
const PAM_PROMPT_ECHO_OFF: c_int = 1;
const PAM_PROMPT_ECHO_ON: c_int = 2;
const PAM_ERROR_MSG: c_int = 3;
const PAM_TEXT_INFO: c_int = 4;
const PAM_ESTABLISH_CRED: c_int = 1;
const PAM_DELETE_CRED: c_int = 2;
const PAM_TTY: c_int = 3;
const PAM_RHOST: c_int = 4;
const PAM_RUSER: c_int = 5;

extern "C" {
    fn pam_start(
        service: *const c_char,
        user: *const c_char,
        conv: *const PamConv,
        pamh: *mut *mut c_void,
    ) -> c_int;
    fn pam_end(pamh: *mut c_void, status: c_int) -> c_int;
    fn pam_authenticate(pamh: *mut c_void, flags: c_int) -> c_int;
    fn pam_acct_mgmt(pamh: *mut c_void, flags: c_int) -> c_int;
    fn pam_setcred(pamh: *mut c_void, flags: c_int) -> c_int;
    fn pam_open_session(pamh: *mut c_void, flags: c_int) -> c_int;
    fn pam_close_session(pamh: *mut c_void, flags: c_int) -> c_int;
    fn pam_chauthtok(pamh: *mut c_void, flags: c_int) -> c_int;
    fn pam_set_item(pamh: *mut c_void, item_type: c_int, item: *const c_void) -> c_int;
    fn pam_strerror(pamh: *mut c_void, errnum: c_int) -> *const c_char;
    fn pam_ferrum_getenvlist(pamh: *mut c_void) -> *mut *const c_char;
}

const MAX_LINE: usize = 1024;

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

unsafe fn c_bytes<'a>(p: *const c_char) -> &'a [u8] {
    if p.is_null() {
        return &[];
    }
    let mut n = 0usize;
    while n < 1024 && *p.add(n) != 0 {
        n += 1;
    }
    core::slice::from_raw_parts(p as *const u8, n)
}

fn dec(v0: u32, out: &mut [u8], mut o: usize) -> usize {
    let mut v = v0;
    let mut tmp = [0u8; 12];
    let mut tn = 0usize;
    if v == 0 {
        tmp[0] = b'0';
        tn = 1;
    } else {
        while v > 0 {
            tmp[tn] = b'0' + (v % 10) as u8;
            v /= 10;
            tn += 1;
        }
    }
    while tn > 0 {
        if o < out.len() {
            out[o] = tmp[tn - 1];
            o += 1;
        }
        tn -= 1;
    }
    o
}

fn fail(pamh: *mut c_void, rc: c_int) {
    let mut b = [0u8; 320];
    let mut o = 0usize;
    for &c in b"FAIL " {
        b[o] = c;
        o += 1;
    }
    o = dec(rc.max(0) as u32, &mut b, o);
    b[o] = b' ';
    o += 1;
    unsafe {
        let es = c_bytes(pam_strerror(pamh, rc));
        for &c in es {
            if o < b.len() - 1 {
                b[o] = c;
                o += 1;
            }
        }
    }
    out_line(&b[..o]);
    out_line(b"END");
}

struct ConvData {
    user: *const u8,
    user_len: usize,
    pass: *const u8,
    pass_len: usize,
    new: *const u8,
    new_len: usize,
    /// Number of ECHO_OFF tokens already supplied.  In a password change the
    /// first one is the current token and every later one is the new token
    /// (libpam runs the PRELIM and UPDATE passes inside one pam_chauthtok).
    off_count: u32,
    /// True for a password change, where the prompt order above applies.
    changing: bool,
}

static mut RESP_BUF: [[u8; 256]; 4] = [[0; 256]; 4];
static mut RESPS: [PamResponse; 4] = [PamResponse {
    resp: core::ptr::null_mut(),
    resp_retcode: 0,
}; 4];

unsafe extern "C" fn conv(
    num_msg: c_int,
    msg: *mut *const PamMessage,
    resp: *mut *mut PamResponse,
    data: *mut c_void,
) -> c_int {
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
            write_all(2, b"PAM-AUTH: ");
            write_all(2, text);
            write_all(2, b"\n");
            RESPS[i].resp = core::ptr::null_mut();
            RESPS[i].resp_retcode = 0;
            continue;
        }
        let (src, len) = if m.msg_style == PAM_PROMPT_ECHO_ON {
            (d.user, d.user_len)
        } else if m.msg_style == PAM_PROMPT_ECHO_OFF {
            // In a password change the prompt text says which token is
            // wanted: `Current password:` is the old one, `New password:` and
            // `Retype new password:` are the new one.  Root has no current
            // token, so the first prompt it sees is already a new one.
            let is_new = if !d.changing {
                false
            } else {
                let says_current = text
                    .windows(7)
                    .any(|w| w.eq_ignore_ascii_case(b"current"));
                if says_current {
                    false
                } else {
                    true
                }
            };
            if is_new {
                (d.new, d.new_len)
            } else {
                (d.pass, d.pass_len)
            }
        } else {
            return PAM_CONV_ERR;
        };
        let n = len.min(RESP_BUF[i].len() - 1);
        if n > 0 && !src.is_null() {
            RESP_BUF[i][..n].copy_from_slice(core::slice::from_raw_parts(src, n));
        }
        RESP_BUF[i][n] = 0;
        RESPS[i].resp = RESP_BUF[i].as_mut_ptr() as *mut c_char;
        RESPS[i].resp_retcode = 0;
        if m.msg_style == PAM_PROMPT_ECHO_OFF {
            // SAFETY: same live stack local as the rest of the read above.
            let pd = d as *const ConvData as *mut ConvData;
            let n = (*pd).off_count + 1;
            core::ptr::addr_of_mut!((*pd).off_count).write_volatile(n);
        }
    }
    *resp = RESPS.as_mut_ptr();
    PAM_SUCCESS
}

/// Escape the environment for the line protocol: a value that contains a
/// newline cannot be forwarded verbatim.
fn emit_env(pamh: *mut c_void) {
    unsafe {
        let env = pam_ferrum_getenvlist(pamh);
        if env.is_null() {
            return;
        }
        let mut i = 0usize;
        while i < 64 {
            let p = *env.add(i);
            if p.is_null() {
                break;
            }
            let val = c_bytes(p);
            if val.is_empty() || val.len() > 300 || val.contains(&b'\n') {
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
}

fn main_inner() -> i32 {
    let mut line = [0u8; MAX_LINE];
    let Some(n) = read_line(0, &mut line) else {
        out_line(b"FAIL 3 no request");
        out_line(b"END");
        return 1;
    };
    let l = &line[..n];
    let mut toks = [&[][..]; 6];
    let mut nt = 0usize;
    for t in l.split(|&b| b == b' ') {
        if !t.is_empty() && nt < toks.len() {
            toks[nt] = t;
            nt += 1;
        }
    }
    if nt < 3 {
        out_line(b"FAIL 3 bad request");
        out_line(b"END");
        return 1;
    }
    // Fixed layout: `op service hex-user hex-old hex-new tty`, where `-`
    // means "no token in this field".  Fixed arity is what keeps an empty
    // old password from shifting the new password into the tty slot.
    if nt < 6 {
        out_line(b"FAIL 3 bad request");
        out_line(b"END");
        return 1;
    }
    let op = toks[0];
    let mut service = [0u8; 64];
    cstr(&mut service, if toks[1].is_empty() { b"login" } else { toks[1] });
    let mut user = [0u8; 128];
    let Some(un) = hex_decode(toks[2], &mut user) else {
        out_line(b"FAIL 3 bad user");
        out_line(b"END");
        return 1;
    };
    let mut pass = [0u8; 256];
    let mut new = [0u8; 256];
    let mut pn = 0usize;
    let mut nn = 0usize;
    if toks[3] != b"-" {
        let Some(k) = hex_decode(toks[3], &mut pass) else {
            out_line(b"FAIL 3 bad password");
            out_line(b"END");
            return 1;
        };
        pn = k;
    }
    if toks[4] != b"-" {
        let Some(k) = hex_decode(toks[4], &mut new) else {
            out_line(b"FAIL 3 bad new password");
            out_line(b"END");
            return 1;
        };
        nn = k;
    }
    if un == 0 || pn > 128 || nn > 128 {
        out_line(b"FAIL 3 bad credential length");
        out_line(b"END");
        return 1;
    }
    if op != b"AUTHHEX" && op != b"ACCT" && op != b"CHPASS" {
        out_line(b"FAIL 3 unknown operation");
        out_line(b"END");
        return 1;
    }
    let is_chpass = op == b"CHPASS";
    let wants_session = op == b"AUTHHEX";

    let mut u = [0u8; 128];
    let mut p = [0u8; 256];
    let mut np = [0u8; 256];
    cstr(&mut u, &user[..un]);
    cstr(&mut p, &pass[..pn]);
    cstr(&mut np, &new[..nn]);
    let conv_data = ConvData {
        user: user.as_ptr(),
        user_len: un,
        pass: pass.as_ptr(),
        pass_len: pn,
        new: new.as_ptr(),
        new_len: nn,
        off_count: 0,
        changing: is_chpass,
    };
    let pc = PamConv {
        conv: Some(conv),
        appdata_ptr: &conv_data as *const ConvData as *mut c_void,
    };
    let mut pamh: *mut c_void = core::ptr::null_mut();
    let rc = unsafe {
        pam_start(
            service.as_ptr() as *const c_char,
            u.as_ptr() as *const c_char,
            &pc,
            &mut pamh,
        )
    };
    if rc != PAM_SUCCESS || pamh.is_null() {
        out_line(b"FAIL 3 pam_start failed");
        out_line(b"END");
        return 1;
    }
    unsafe {
        let tty: &[u8] = if toks[5].is_empty() { b"console" } else { toks[5] };
        let mut tb = [0u8; 64];
        let tn = cstr(&mut tb, tty);
        let _ = pam_set_item(pamh, PAM_TTY, tb.as_ptr() as *const c_void);
        let _ = tn;
        let _ = pam_set_item(pamh, PAM_RHOST, b"local\0".as_ptr() as *const c_void);
        let _ = pam_set_item(pamh, PAM_RUSER, u.as_ptr() as *const c_void);
    }

    let rc: c_int;
    if is_chpass {
        // libpam runs the PRELIM then UPDATE pass inside one call.
        rc = unsafe { pam_chauthtok(pamh, 0) };
        if rc == PAM_SUCCESS {
            out_line(b"OK");
            out_line(b"END");
        } else {
            fail(pamh, rc);
        }
        unsafe { pam_end(pamh, rc) };
        return if rc == PAM_SUCCESS { 0 } else { 1 };
    }

    let mut rc = unsafe { pam_authenticate(pamh, 0) };
    if rc == PAM_SUCCESS {
        rc = unsafe { pam_acct_mgmt(pamh, 0) };
    }
    if rc == PAM_SUCCESS && wants_session {
        rc = unsafe { pam_setcred(pamh, PAM_ESTABLISH_CRED) };
        if rc == PAM_SUCCESS {
            rc = unsafe { pam_open_session(pamh, 0) };
        }
    }
    if rc != PAM_SUCCESS {
        fail(pamh, rc);
        unsafe { pam_end(pamh, rc) };
        return 1;
    }
    out_line(b"OK");
    emit_env(pamh);
    out_line(b"END");
    if !wants_session {
        unsafe { pam_end(pamh, PAM_SUCCESS) };
        return 0;
    }
    // Hold the session (and pam_systemd's logind record) until the caller
    // says RELEASE.  EOF also releases.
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
    unsafe {
        let _ = pam_close_session(pamh, 0);
        let _ = pam_setcred(pamh, PAM_DELETE_CRED);
        let _ = pam_end(pamh, PAM_SUCCESS);
    }
    out_line(b"CLOSED");
    0
}

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    main_inner()
}
