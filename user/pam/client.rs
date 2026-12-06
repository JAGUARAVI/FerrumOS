// Shared client for the `pam-auth` worker.
//
// The native login tools (`login`, `su`, `passwd`) are static images: they
// cannot link `libpam.so.0`, so they spawn `/bin/pam-auth` (a dynamic native
// client) over two pipes and use its bounded line protocol.  Policy lives in
// `/etc/pam.d/<service>` exactly as it does for the display manager; the
// caller only performs the credential/session transition it already owns.
//
// Protocol: one request line in, `OK`/`FAIL` + optional `ENV` lines + `END`
// out.  A session request holds the PAM session open until `RELEASE` or EOF.

use core::ffi::c_int;

const PAM_AUTH: &[u8] = b"/disk/bin/pam-auth";
const MAX_REPLY: usize = 32768;

fn hex_encode(src: &[u8], out: &mut [u8]) -> usize {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let n = src.len().min(out.len() / 2);
    for i in 0..n {
        out[i * 2] = HEX[(src[i] >> 4) as usize];
        out[i * 2 + 1] = HEX[(src[i] & 0xf) as usize];
    }
    n * 2
}

/// Result of a worker call.  `fd` is the write end of the request pipe for a
/// session request (`opened`), which must stay open until `pam_auth_release`.
pub struct PamResult {
    pub ok: bool,
    pub code: u32,
    pub message: [u8; 128],
    pub message_len: usize,
    /// `RELEASE` pipe for a held session; -1 otherwise.
    pub fd: i32,
    pub pid: i32,
    pub env: [u8; MAX_REPLY],
    pub env_len: usize,
}

impl PamResult {
    fn empty() -> Self {
        PamResult {
            ok: false,
            code: 0,
            message: [0; 128],
            message_len: 0,
            fd: -1,
            pid: -1,
            env: [0; MAX_REPLY],
            env_len: 0,
        }
    }

    pub fn env_lines(&self) -> &[u8] {
        &self.env[..self.env_len]
    }
}

fn parse_num(s: &[u8]) -> u32 {
    let mut v = 0u32;
    for &b in s {
        if !b.is_ascii_digit() {
            break;
        }
        v = v.saturating_mul(10).saturating_add((b - b'0') as u32);
    }
    v
}

/// Run one worker request (`run_pam`, to avoid clashing with the native
/// `run`/`write` helpers available to the including program).  `tty` is the PAM_TTY value; pass `b""` for the
/// worker default.
///
/// `hold` keeps the request pipe open after the reply and reports it in
/// `result.fd`; the caller must call [`release`] when the session ends.
pub fn run_pam(
    op: &[u8],
    service: &[u8],
    user: &[u8],
    old: &[u8],
    new: &[u8],
    tty: &[u8],
    hold: bool,
) -> PamResult {
    let mut r = PamResult::empty();
    let mut inp = [0i32; 2];
    let mut outp = [0i32; 2];
    if pipe(&mut inp) != 0 || pipe(&mut outp) != 0 {
        r.message[..14].copy_from_slice(b"pipe failed");
        r.message_len = 11;
        return r;
    }
    // Build the request line before spawn so a malformed argument cannot leave
    // a child blocked on a pipe with no data.  The field layout is fixed
    // (`op service hex-user hex-old hex-new tty`) and an absent token is the
    // literal `-`, so an empty password cannot shift the remaining fields.
    let mut req = [0u8; 1024];
    let mut n = 0usize;
    let mut put = |req: &mut [u8; 1024], n: &mut usize, s: &[u8]| {
        let k = s.len().min(req.len() - *n);
        req[*n..*n + k].copy_from_slice(&s[..k]);
        *n += k;
    };
    put(&mut req, &mut n, op);
    put(&mut req, &mut n, b" ");
    let sv = service.len().min(63);
    put(&mut req, &mut n, &service[..sv]);
    put(&mut req, &mut n, b" ");
    n += hex_encode(user, &mut req[n..]);
    put(&mut req, &mut n, b" ");
    if old.is_empty() {
        put(&mut req, &mut n, b"-");
    } else {
        n += hex_encode(old, &mut req[n..]);
    }
    put(&mut req, &mut n, b" ");
    if new.is_empty() {
        put(&mut req, &mut n, b"-");
    } else {
        n += hex_encode(new, &mut req[n..]);
    }
    put(&mut req, &mut n, b" ");
    let tv = tty.len().min(31);
    put(&mut req, &mut n, &tty[..tv]);
    put(&mut req, &mut n, b"\n");

    let pid = spawn_ex(PAM_AUTH, &[b"pam-auth".as_ref()], &[], inp[0] as isize, outp[1] as isize, 2);
    let _ = close(inp[0] as usize);
    let _ = close(outp[1] as usize);
    if pid <= 0 {
        let _ = close(inp[1] as usize);
        let _ = close(outp[0] as usize);
        r.message[..15].copy_from_slice(b"spawn failed");
        r.message_len = 12;
        return r;
    }
    let _ = write_all(inp[1] as usize, &req[..n]);
    if !hold {
        let _ = close(inp[1] as usize);
    }

    let mut out = [0u8; MAX_REPLY];
    let mut on = 0usize;
    loop {
        if on >= out.len() {
            break;
        }
        let got = read(outp[0] as usize, &mut out[on..]);
        if got <= 0 {
            break;
        }
        on += got as usize;
        if out[..on].windows(4).any(|w| w == b"END\n") {
            break;
        }
    }
    let _ = close(outp[0] as usize);

    let mut pos = 0usize;
    while pos < on {
        let end = match out[pos..on].iter().position(|&c| c == b'\n') {
            Some(k) => pos + k,
            None => on,
        };
        let line = &out[pos..end];
        pos = if end < on { end + 1 } else { on };
        if line == b"END" {
            break;
        }
        if let Some(rest) = line.strip_prefix(b"OK") {
            let _ = rest;
            r.ok = true;
        } else if let Some(rest) = line.strip_prefix(b"FAIL ") {
            let mut it = rest.split(|&c| c == b' ');
            r.code = parse_num(it.next().unwrap_or(b""));
            let msg = it.next().unwrap_or(b"");
            let k = msg.len().min(r.message.len());
            r.message[..k].copy_from_slice(&msg[..k]);
            r.message_len = k;
            r.ok = false;
        } else if let Some(rest) = line.strip_prefix(b"ENV ") {
            let k = rest.len().min(r.env.len() - r.env_len);
            r.env[r.env_len..r.env_len + k].copy_from_slice(&rest[..k]);
            r.env_len += k;
            if r.env_len < r.env.len() {
                r.env[r.env_len] = b'\n';
                r.env_len += 1;
            }
        }
    }
    if hold && r.ok {
        r.fd = inp[1];
        r.pid = pid as i32;
    } else {
        let _ = close(inp[1] as usize);
        r.fd = -1;
        r.pid = pid as i32;
    }
    r
}

/// Release a held PAM session and wait for the worker.
pub fn release(res: &mut PamResult) {
    if res.fd >= 0 {
        let _ = write_all(res.fd as usize, b"RELEASE\n");
        let _ = close(res.fd as usize);
        res.fd = -1;
    }
    if res.pid > 0 {
        let _ = wait(res.pid as u32);
        res.pid = -1;
    }
}

/// Linux PAM's numeric status names for the messages the login tools print
/// (`pam_strerror`, renamed for the same reason).
pub fn pam_strerror(code: u32) -> &'static str {
    match code as c_int {
        0 => "Success",
        1 => "Critical component unavailable",
        2 => "Session recovery failed",
        3 => "System error",
        4 => "Out of memory",
        5 => "Buffer error",
        6 => "Permission denied",
        7 => "Authentication failure",
        8 => "Authentication service cannot retrieve credentials",
        9 => "Failed to lock the authentication token",
        10 => "User unknown",
        11 => "Maximum number of tries exceeded",
        12 => "Password has expired",
        13 => "Account has expired",
        14 => "Password change failed",
        15 => "Insufficient credentials",
        16 => "Authentication token expired",
        17 => "Authentication token is locked",
        18 => "Authentication token reuse is forbidden",
        19 => "Conversation error",
        20 => "Authentication token error",
        21 => "Module unknown",
        22 => "Bad item",
        23 => "Authentication service cannot retrieve authentication info",
        24 => "Credentials unavailable",
        25 => "Authentication information is unavailable",
        26 => "Ignore this module",
        27 => "Abort this module",
        28 => "Unknown module",
        _ => "Unknown error",
    }
}
