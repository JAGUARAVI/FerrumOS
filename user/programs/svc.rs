// svc: control CLI for the native FerrumOS service supervisor (`svcd`).
//
// The CLI is deliberately a thin line-protocol client.  It can only address
// names that svcd already has in its bounded config; there is no command
// execution, path expansion, or arbitrary file access through the socket.
//
// Usage:
//   svc [-s SOCKET] LIST
//   svc [-s SOCKET] STATUS NAME
//   svc [-s SOCKET] START NAME
//   svc [-s SOCKET] STOP NAME
//   svc [-s SOCKET] RESTART NAME
//   svc [-s SOCKET] SHUTDOWN
//   svc [-s SOCKET] PING
//
// Exit status: 0 success, 1 server error, 2 usage or connection failure.
#![no_std]
#![no_main]

include!("../userlib.rs");

const DEFAULT_SOCKET: &[u8] = b"/run/svcd.sock";
const FALLBACK_SOCKET: &[u8] = b"/tmp/svcd.sock";
const RESPONSE_MAX: usize = 8192;
const NAME_MAX: usize = 24;

fn eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

fn eq_ignore_case(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i].to_ascii_uppercase() != b[i].to_ascii_uppercase() {
            return false;
        }
        i += 1;
    }
    true
}

fn valid_name(name: &[u8]) -> bool {
    if name.is_empty() || name.len() > NAME_MAX {
        return false;
    }
    let mut i = 0;
    while i < name.len() {
        let c = name[i];
        if !(c.is_ascii_alphanumeric() || c == b'_' || c == b'.' || c == b'-') {
            return false;
        }
        i += 1;
    }
    true
}

fn append(buf: &mut [u8], pos: &mut usize, s: &[u8]) {
    let room = buf.len().saturating_sub(*pos);
    let n = s.len().min(room);
    buf[*pos..*pos + n].copy_from_slice(&s[..n]);
    *pos += n;
}

fn usage() -> i32 {
    write_all(
        2,
        b"usage: svc [-s SOCKET] LIST|STATUS NAME|START NAME|STOP NAME|RESTART NAME|SHUTDOWN|PING\n",
    );
    2
}

fn connect_path(path: &[u8]) -> isize {
    let fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if fd < 0 {
        return fd;
    }
    let addr = SockAddrUn::path_name(path);
    let r = connect_unix(fd as usize, addr.as_bytes());
    if r < 0 {
        let _ = close(fd as usize);
        return r;
    }
    fd
}

fn connect_control(override_path: Option<&[u8]>) -> isize {
    if let Some(path) = override_path {
        return connect_path(path);
    }
    if let Some(path) = env_lookup(b"SVCD_SOCKET") {
        if !path.is_empty() {
            return connect_path(path);
        }
    }
    let fd = connect_path(DEFAULT_SOCKET);
    if fd >= 0 {
        return fd;
    }
    connect_path(FALLBACK_SOCKET)
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    let mut i = 0usize;
    while i + needle.len() <= hay.len() {
        if &hay[i..i + needle.len()] == needle {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn first_line(resp: &[u8]) -> &[u8] {
    let mut end = resp.len();
    let mut i = 0usize;
    while i < resp.len() {
        if resp[i] == b'\n' {
            end = i;
            break;
        }
        i += 1;
    }
    let mut line = &resp[..end];
    if !line.is_empty() && line[line.len() - 1] == b'\r' {
        line = &line[..line.len() - 1];
    }
    line
}

fn read_response(fd: usize, expect_end: bool, timeout_ms: i64, buf: &mut [u8]) -> (usize, bool) {
    let mut total = 0usize;
    loop {
        let mut fds = [PollFd::new(fd as i32, POLLIN)];
        let r = poll(&mut fds, timeout_ms);
        if r <= 0 {
            return (total, false);
        }
        if total >= buf.len() {
            return (total, false);
        }
        let n = read(fd, &mut buf[total..]);
        if n < 0 {
            if n == EINTR {
                continue;
            }
            return (total, false);
        }
        if n == 0 {
            return (total, true);
        }
        total += n as usize;
        let got = &buf[..total];
        if got.starts_with(b"ERR") {
            return (total, true);
        }
        if expect_end {
            if find(got, b"\nEND\n").is_some() {
                return (total, true);
            }
        } else if got.ends_with(b"\n") {
            return (total, true);
        }
    }
}

fn emit_line(line: &[u8]) {
    write_all(1, line);
    write_all(1, b"\n");
}

fn main_impl(argc: usize, argv: *const *const u8) -> i32 {
    let mut sock_override: Option<&[u8]> = None;
    let mut words: [&[u8]; 3] = [b""; 3];
    let mut nw = 0usize;
    let mut ai = 1usize;
    while ai < argc {
        let Some(arg) = (unsafe { argv_get(argc, argv, ai) }) else {
            return usage();
        };
        if eq(arg, b"-s") || eq(arg, b"--socket") {
            ai += 1;
            if ai >= argc {
                return usage();
            }
            let Some(path) = (unsafe { argv_get(argc, argv, ai) }) else {
                return usage();
            };
            if path.is_empty() || path.len() > 100 {
                return usage();
            }
            sock_override = Some(path);
        } else {
            if nw == words.len() {
                return usage();
            }
            words[nw] = arg;
            nw += 1;
        }
        ai += 1;
    }
    if nw == 0 {
        return usage();
    }
    let cmd = words[0];
    let mut upper = [0u8; 8];
    if cmd.len() > upper.len() {
        return usage();
    }
    let mut i = 0usize;
    while i < cmd.len() {
        upper[i] = cmd[i].to_ascii_uppercase();
        i += 1;
    }
    let upper = &upper[..cmd.len()];

    let wants_name = eq_ignore_case(upper, b"STATUS")
        || eq_ignore_case(upper, b"START")
        || eq_ignore_case(upper, b"STOP")
        || eq_ignore_case(upper, b"RESTART");
    let no_name = eq_ignore_case(upper, b"LIST")
        || eq_ignore_case(upper, b"SHUTDOWN")
        || eq_ignore_case(upper, b"PING");
    if wants_name {
        if nw != 2 || !valid_name(words[1]) {
            return usage();
        }
    } else if no_name {
        if nw != 1 {
            return usage();
        }
    } else {
        return usage();
    }

    let mut req = [0u8; 160];
    let mut rn = 0usize;
    append(&mut req, &mut rn, upper);
    if wants_name {
        append(&mut req, &mut rn, b" ");
        append(&mut req, &mut rn, words[1]);
    }
    append(&mut req, &mut rn, b"\n");

    let fd = connect_control(sock_override);
    if fd < 0 {
        write_all(
            2,
            b"svc: cannot connect to svcd (tried /run/svcd.sock, /tmp/svcd.sock)\n",
        );
        return 2;
    }
    let sent = write_all(fd as usize, &req[..rn]);
    if sent != rn {
        let _ = close(fd as usize);
        write_all(2, b"svc: request write failed\n");
        return 2;
    }

    let expect_end = eq_ignore_case(upper, b"LIST") || eq_ignore_case(upper, b"STATUS");
    let mut resp = [0u8; RESPONSE_MAX];
    let wait_ms = if eq_ignore_case(upper, b"SHUTDOWN") { 30_000 } else { 5_000 };
    let (n, complete) = read_response(fd as usize, expect_end, wait_ms, &mut resp);
    let _ = close(fd as usize);
    if n == 0 {
        write_all(2, b"svc: empty response from svcd\n");
        return 2;
    }
    let body = &resp[..n];
    let first = first_line(body);

    if first.starts_with(b"ERR") {
        emit_line(first);
        return 1;
    }
    if eq_ignore_case(upper, b"PING") {
        if first.starts_with(b"PONG") {
            emit_line(first);
            return 0;
        }
        emit_line(first);
        return 2;
    }
    if !first.starts_with(b"OK") {
        write_all(2, b"svc: malformed response: ");
        emit_line(first);
        return 2;
    }
    if expect_end && !complete {
        write_all(2, b"svc: truncated response from svcd\n");
        return 2;
    }

    if eq_ignore_case(upper, b"LIST") {
        let mut pos = 0usize;
        // Skip the "OK n" header.
        while pos < body.len() && body[pos] != b'\n' {
            pos += 1;
        }
        if pos < body.len() {
            pos += 1;
        }
        while pos < body.len() {
            let start = pos;
            while pos < body.len() && body[pos] != b'\n' {
                pos += 1;
            }
            let line = &body[start..pos];
            if eq(line, b"END") {
                return 0;
            }
            if !line.is_empty() {
                emit_line(line);
            }
            if pos < body.len() {
                pos += 1;
            }
        }
        return 0;
    }

    if eq_ignore_case(upper, b"STATUS") {
        let mut pos = 0usize;
        while pos < body.len() && body[pos] != b'\n' {
            pos += 1;
        }
        if pos < body.len() {
            pos += 1;
        }
        let start = pos;
        while pos < body.len() && body[pos] != b'\n' {
            pos += 1;
        }
        emit_line(&body[start..pos]);
        return 0;
    }

    emit_line(first);
    0
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    // Placeholder: the real implementation replaces main_impl below.
    main_impl(argc, argv)
}
