// hyprprobe: a tiny native-ABI inspector for a running Hyprland session.
//
// `hyprctl` links the whole C++/hyprutils dynamic closure; this probe speaks
// Hyprland's own IPC protocol (a stream socket at
// $XDG_RUNTIME_DIR/hypr/<instance signature>/.socket.sock) and prints exactly
// the fields the session gate asserts plus the dispatcher replies.  It runs on
// the native ABI, so it has no dynamic loader dependency.
//
// Every successful command prints one or more `HYPRPROBE-<KIND>` lines and a
// final `HYPRPROBE-OK command=<name>`; failures print `HYPRPROBE-FAIL
// command=<name> reason=<...>` and exit non-zero.
//
// usage: hyprprobe [--runtime DIR] COMMAND [ARG]
//   monitors | clients | workspaces | activeworkspace | activewindow | layers
//   dispatch <MSG>   e.g. "workspace 2", "layoutmsg swapwithmaster",
//                          "movefocus l", "killactive", "fullscreen 0"
//   raw <REQUEST>    e.g. "j/activeworkspace"
#![no_std]
#![no_main]

include!("../userlib.rs");

fn text(b: &[u8]) -> &str {
    core::str::from_utf8(b).unwrap_or("-")
}

fn emit(tag: &str) {
    write_all(1, b"HYPRPROBE-");
    write_all(1, tag.as_bytes());
}

/// Copy a str into a byte buffer, returning the used length.
fn put(buf: &mut [u8], s: &str) -> usize {
    let n = s.len().min(buf.len());
    buf[..n].copy_from_slice(&s.as_bytes()[..n]);
    n
}

/// Find the single instance directory under `<runtime>/hypr` and return the
/// NUL-free byte string `<runtime>/hypr/<signature>`.
fn instance_path(runtime: &str, out: &mut [u8; 160]) -> Option<usize> {
    let mut base = [0u8; 140];
    let mut n = put(&mut base, runtime);
    if n + 6 > base.len() {
        return None;
    }
    for &b in b"/hypr" {
        base[n] = b;
        n += 1;
    }
    let mut ents = [Dirent::zeroed(); 8];
    let count = readdir(&base[..n], &mut ents);
    if count <= 0 {
        return None;
    }
    for e in &ents[..(count as usize).min(ents.len())] {
        let name = e.name_bytes();
        if name.is_empty() || name == b"." || name == b".." {
            continue;
        }
        if n + 1 + name.len() >= out.len() {
            return None;
        }
        out[..n].copy_from_slice(&base[..n]);
        out[n] = b'/';
        out[n + 1..n + 1 + name.len()].copy_from_slice(name);
        return Some(n + 1 + name.len());
    }
    None
}

/// Send `request` to the session socket and read the reply.
fn ipc(runtime: &str, request: &str, out: &mut [u8]) -> Result<usize, &'static str> {
    let mut dir = [0u8; 160];
    let dn = instance_path(runtime, &mut dir).ok_or("no-instance")?;
    let mut sock = [0u8; 180];
    let mut sn = 0usize;
    for &b in &dir[..dn] {
        sock[sn] = b;
        sn += 1;
    }
    for &b in b"/.socket.sock" {
        sock[sn] = b;
        sn += 1;
    }
    if sn >= 108 {
        return Err("socket-path-too-long");
    }
    let fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if fd < 0 {
        return Err("socket");
    }
    let sa = SockAddrUn::path_name(&sock[..sn]);
    if connect_unix(fd as usize, sa.as_bytes()) != 0 {
        close(fd as usize);
        return Err("connect");
    }
    write_all(fd as usize, request.as_bytes());
    // Hyprland's read loop ends when the request is shorter than its buffer,
    // then writes the reply and closes; the probe reads until EOF.
    let mut total = 0usize;
    loop {
        if total >= out.len() {
            break;
        }
        let r = read(fd as usize, &mut out[total..]);
        if r <= 0 {
            break;
        }
        total += r as usize;
    }
    close(fd as usize);
    Ok(total)
}

/// Line-by-line scan of a Hyprland JSON reply.  Hyprland formats each
/// key/value on its own line, so `"key": value` can be found without a JSON
/// parser.  Returns the raw value bytes (string contents or a bare number).
fn field<'a>(line: &'a [u8], key: &str) -> Option<&'a [u8]> {
    let pat = key.as_bytes();
    let mut i = 0usize;
    while i + pat.len() + 2 <= line.len() {
        if &line[i..i + pat.len()] == pat
            && line[i + pat.len()] == b'"'
            && line[i + pat.len() + 1] == b':'
        {
            let mut j = i + pat.len() + 2;
            while j < line.len() && (line[j] == b' ' || line[j] == b'\t') {
                j += 1;
            }
            let quoted = j < line.len() && line[j] == b'"';
            if quoted {
                j += 1;
            }
            let start = j;
            if quoted {
                while j < line.len() && line[j] != b'"' {
                    j += 1;
                }
            } else {
                while j < line.len() && line[j] != b',' && line[j] != b'}' {
                    j += 1;
                }
                while j > start && line[j - 1] == b' ' {
                    j -= 1;
                }
            }
            return Some(&line[start..j]);
        }
        i += 1;
    }
    None
}

fn kv(name: &str, value: Option<&[u8]>) {
    write_all(1, b" ");
    write_all(1, name.as_bytes());
    write_all(1, b"=");
    write_all(1, value.unwrap_or(b"-"));
}

/// Iterate over the lines of a reply.
struct Lines<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Iterator for Lines<'a> {
    type Item = &'a [u8];
    fn next(&mut self) -> Option<&'a [u8]> {
        if self.pos >= self.buf.len() {
            return None;
        }
        let start = self.pos;
        let mut end = start;
        while end < self.buf.len() && self.buf[end] != b'\n' {
            end += 1;
        }
        self.pos = end + 1;
        Some(&self.buf[start..end])
    }
}

fn json_objects(runtime: &str, request: &str, per: &str, keys: &[&str], out: &mut [u8]) -> Result<(), &'static str> {
    let n = ipc(runtime, request, out)?;
    // Hyprland formats each JSON element as a multi-line object.  Collect a
    // whole element (until its closing brace) and print one marker per
    // element with every requested field, instead of one marker per line.
    let mut fields: [Option<&[u8]>; 8] = [None; 8];
    let mut any = false;
    for line in (Lines { buf: &out[..n], pos: 0 }) {
        let mut saw_key = false;
        for (i, k) in keys.iter().enumerate().take(fields.len()) {
            if let Some(v) = field(line, k) {
                fields[i] = Some(v);
                saw_key = true;
            }
        }
        if saw_key {
            any = true;
        }
        // The object's closing brace ends the element.  `j/activewindow`
        // returns "{}" for no window, which is handled by `any` staying
        // false.
        // Hyprland separates elements with a trailing comma: the closing
        // line is "}}," (client/workspace) or "}" (a single active window).
        let trimmed = line.trim_ascii_end();
        let closes = trimmed.ends_with(b"}") || trimmed.ends_with(b"},");
        if closes && any {
            emit(per);
            for (i, k) in keys.iter().enumerate().take(fields.len()) {
                kv(k, fields[i]);
            }
            print_byte(b'\n');
            any = false;
            fields = [None; 8];
        }
    }
    Ok(())
}

fn print_byte(b: u8) {
    write_all(1, &[b]);
}

fn dispatch(runtime: &str, msg: &str, out: &mut [u8]) -> Result<(), &'static str> {
    // Hyprland dispatcher IPC is the raw "dispatch <msg>" request.
    let mut req = [0u8; 256];
    let mut n = put(&mut req, "dispatch ");
    n += put(&mut req[n..], msg);
    let got = ipc(runtime, text(&req[..n]), out)?;
    if got == 0 || &out[..got.min(4)] == b"ok" {
        emit("DISPATCH");
        kv("msg", Some(msg.as_bytes()));
        print_byte(b'\n');
        Ok(())
    } else {
        Err("dispatch-rejected")
    }
}

fn run(runtime: &str, argv: *const *const u8, argc: usize, first: usize) -> i32 {
    let mut buf = [0u8; 64 * 1024];
    let Some(cmd) = (unsafe { argv_get(argc, argv, first) }) else {
        write_all(1, b"HYPRPROBE-FAIL reason=usage\n");
        return 2;
    };
    let result: Result<(), &'static str> = match cmd {
        b"monitors" => json_objects(runtime, "j/monitors", "MONITOR",
                                    &["name", "width", "height", "scale"], &mut buf),
        b"clients" => json_objects(runtime, "j/clients", "CLIENT",
                                   &["class", "title", "floating", "mapped",
                                     "focusHistoryID"], &mut buf),
        b"workspaces" => json_objects(runtime, "j/workspaces", "WORKSPACE",
                                      &["id", "name", "windows", "lastwindow"], &mut buf),
        b"activeworkspace" => json_objects(runtime, "j/activeworkspace", "ACTIVEWS",
                                           &["id", "name", "windows", "lastwindow"], &mut buf),
        b"activewindow" => json_objects(runtime, "j/activewindow", "ACTIVEWINDOW",
                                        &["class", "title", "floating", "mapped"], &mut buf),
        b"layers" => {
            match ipc(runtime, "j/layers", &mut buf) {
                Ok(n) => {
                    // layers JSON is one object per surface spread over
                    // several lines:
                    //   "address": ..., "x": N, "y": N, "w": N, "h": N,
                    //   "namespace": "..."
                    // so carry the geometry forward until the namespace line
                    // and print exactly one HYPRPROBE-LAYER per surface.
                    let mut x: Option<&[u8]> = None;
                    let mut y: Option<&[u8]> = None;
                    let mut w: Option<&[u8]> = None;
                    let mut h: Option<&[u8]> = None;
                    let mut seen = 0usize;
                    for line in (Lines { buf: &buf[..n], pos: 0 }) {
                        if let Some(v) = field(line, "x") {
                            x = Some(v);
                        }
                        if let Some(v) = field(line, "y") {
                            y = Some(v);
                        }
                        if let Some(v) = field(line, "w") {
                            w = Some(v);
                        }
                        if let Some(v) = field(line, "h") {
                            h = Some(v);
                        }
                        if let Some(ns) = field(line, "namespace") {
                            emit("LAYER");
                            let level = [b'0' + (seen.min(9) as u8)];
                            kv("level", Some(&level));
                            kv("namespace", Some(ns));
                            kv("x", x);
                            kv("y", y);
                            kv("w", w);
                            kv("h", h);
                            print_byte(b'\n');
                            x = None;
                            y = None;
                            w = None;
                            h = None;
                            seen += 1;
                        }
                    }
                    Ok(())
                }
                Err(e) => Err(e),
            }
        }
        b"dispatch" => {
            let Some(msg) = (unsafe { argv_get(argc, argv, first + 1) }) else {
                write_all(1, b"HYPRPROBE-FAIL reason=usage\n");
                return 2;
            };
            dispatch(runtime, text(msg), &mut buf)
        }
        b"raw" => {
            let Some(req) = (unsafe { argv_get(argc, argv, first + 1) }) else {
                write_all(1, b"HYPRPROBE-FAIL reason=usage\n");
                return 2;
            };
            match ipc(runtime, text(req), &mut buf) {
                Ok(n) => {
                    for line in (Lines { buf: &buf[..n], pos: 0 }) {
                        write_all(1, b"HYPRPROBE-RAW ");
                        write_all(1, line);
                        print_byte(b'\n');
                    }
                    Ok(())
                }
                Err(e) => Err(e),
            }
        }
        _ => {
            write_all(1, b"HYPRPROBE-FAIL reason=unknown-command\n");
            return 2;
        }
    };
    match result {
        Ok(()) => {
            emit("OK");
            kv("command", Some(cmd));
            print_byte(b'\n');
            0
        }
        Err(e) => {
            emit("FAIL");
            kv("command", Some(cmd));
            kv("reason", Some(e.as_bytes()));
            print_byte(b'\n');
            1
        }
    }
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let Some(a1) = (unsafe { argv_get(argc, argv, 1) }) else {
        write_all(1, b"usage: hyprprobe [--runtime DIR] COMMAND [ARG]\n");
        return 2;
    };
    if a1 == b"--runtime" {
        let Some(dir) = (unsafe { argv_get(argc, argv, 2) }) else {
            return 2;
        };
        let runtime = text(dir);
        return run(runtime, argv, argc, 3);
    }
    let mut rt = [0u8; 128];
    let mut rn = 0usize;
    let mut i = 0usize;
    while let Some(e) = env_get(i) {
        if let Some(v) = e.strip_prefix(b"XDG_RUNTIME_DIR=") {
            rn = put(&mut rt, text(v));
            break;
        }
        i += 1;
    }
    // The session launcher gives the nested compositor a short
    // XDG_RUNTIME_DIR (/run/hypr) because Hyprland's instance signature does
    // not fit a sun_path under the per-login directory.  This probe runs
    // from the root shell, which has no XDG_RUNTIME_DIR; try the
    // compositor-owned directory, then the freedesktop per-user one.
    if rn == 0 || instance_path(text(&rt[..rn]), &mut [0u8; 160]).is_none() {
        for candidate in ["/run/hypr", "/run/user/1000", "/tmp/xdg"] {
            if instance_path(candidate, &mut [0u8; 160]).is_some() {
                rn = put(&mut rt, candidate);
                break;
            }
        }
    }
    run(text(&rt[..rn]), argv, argc, 1)
}
