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

/// The current record being built.  Every marker (`emit`/`kv`/`print_byte`)
/// appends here; a newline terminates the record into the report file (and,
/// for human diagnosis, the console).  Keeping one buffer per record means no
/// caller can write a record that bypasses the report.
static mut CUR: [u8; 512] = [0; 512];
static mut CUR_LEN: usize = 0;

fn cur_put(bytes: &[u8]) {
    unsafe {
        for &b in bytes {
            if CUR_LEN < CUR.len() {
                CUR[CUR_LEN] = b;
                CUR_LEN += 1;
            }
        }
    }
}

fn emit(tag: &str) {
    cur_put(b"HYPRPROBE-");
    cur_put(tag.as_bytes());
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
            && (i == 0 || line[i - 1] == b'"' || line[i - 1] == b' ' || line[i - 1] == b'\t')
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
    cur_put(b" ");
    cur_put(name.as_bytes());
    cur_put(b"=");
    cur_put(value.unwrap_or(b"-"));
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

/// Parse Hyprland's plain (non-JSON) reply.  Each object starts with a
/// header line and continues with indented `key: value` lines; clients are
/// separated by a blank line.  This format is much more stable than the JSON
/// for a tiny no-allocator probe: there is no nesting to track.
fn plain_objects(runtime: &str, request: &str, per: &str, keys: &[&str], out: &mut [u8]) -> Result<(), &'static str> {
    let n = ipc(runtime, request, out)?;
    let buf = &out[..n];
    let mut fields: [Option<&[u8]>; 8] = [None; 8];
    let mut any = false;
    let mut line_start = 0usize;
    while line_start <= buf.len() {
        let mut line_end = line_start;
        while line_end < buf.len() && buf[line_end] != b'\n' {
            line_end += 1;
        }
        let raw = &buf[line_start..line_end];
        let line = trim(raw);
        if line.is_empty() {
            // A blank line terminates an object (Hyprland prints one between
            // clients; the last one may end at EOF).
            if any {
                flush_object(per, keys, &fields);
                any = false;
                fields = [None; 8];
            }
            line_start = line_end + 1;
            continue;
        }
        for (j, k) in keys.iter().enumerate().take(fields.len()) {
            if fields[j].is_none() {
                if let Some(v) = plain_field(line, k) {
                    fields[j] = Some(v);
                    any = true;
                }
            }
        }
        // A `Window <addr> -> ...` header starts a new object for clients.
        line_start = line_end + 1;
    }
    if any {
        flush_object(per, keys, &fields);
    }
    Ok(())
}

fn trim(s: &[u8]) -> &[u8] {
    let mut a = 0usize;
    let mut b = s.len();
    while a < b && (s[a] == b' ' || s[a] == b'\t' || s[a] == b'\r') {
        a += 1;
    }
    while b > a && (s[b - 1] == b' ' || s[b - 1] == b'\t' || s[b - 1] == b'\r') {
        b -= 1;
    }
    &s[a..b]
}

/// `key: value` at the start of a trimmed line.  The colon must follow the
/// exact key, so `initialClass` cannot satisfy `class`.
fn plain_field<'a>(line: &'a [u8], key: &str) -> Option<&'a [u8]> {
    // `address`: the client header is "Window <addr> -> <title>:".
    if key == "address" {
        let head = b"Window ";
        if line.len() > head.len() && &line[..head.len()] == head {
            let rest = &line[head.len()..];
            let end = rest.iter().position(|&b| b == b' ').unwrap_or(rest.len());
            if end > 0 {
                return Some(&rest[..end]);
            }
        }
        return None;
    }
    // Hyprland's plain workspace header is "workspace ID <n> (<name>) on
    // monitor <m>:"; `id` is the numeric run after "workspace ID ".
    if key == "id" {
        let head = b"workspace ID ";
        if line.len() > head.len() && &line[..head.len()] == head {
            let mut end = head.len();
            while end < line.len() && line[end].is_ascii_digit() {
                end += 1;
            }
            if end > head.len() {
                return Some(&line[head.len()..end]);
            }
        }
        return None;
    }
    let pat = key.as_bytes();
    if line.len() <= pat.len() + 1 || &line[..pat.len()] != pat || line[pat.len()] != b':' {
        return None;
    }
    Some(trim(&line[pat.len() + 1..]))
}

fn flush_object(per: &str, keys: &[&str], fields: &[Option<&[u8]>; 8]) {
    emit(per);
    for (j, k) in keys.iter().enumerate().take(fields.len()) {
        kv(k, fields[j]);
    }
    print_byte(b'\n');
}

fn print_byte(b: u8) {
    if b == b'\n' {
        // End of a record: mirror it to the console and append it to the
        // report file (which is the gate's only channel).
        unsafe {
            write_all(1, &CUR[..CUR_LEN]);
            write_all(1, b"\n");
            let mut rec = [0u8; 520];
            rec[..CUR_LEN].copy_from_slice(&CUR[..CUR_LEN]);
            rec[CUR_LEN] = b';';
            rec[CUR_LEN + 1] = b'\n';
            report_line(&rec[..CUR_LEN + 2]);
            CUR_LEN = 0;
        }
        return;
    }
    cur_put(&[b]);
}

/// Mirror of the report for the gate.  The serial console is shared by the
/// compositor, the clients and this probe, so a line can be interleaved with
/// another process's output; the gate reads this file instead of scraping
/// the console.  Best-effort: a missing file must not fail the command.
static mut REPORT_FD: isize = -1;
/// The report is accumulated and written once at exit as a single line: the
/// session console is shared, and one write of a short line cannot be
/// interleaved by another process's output.
static mut REPORT: [u8; 4096] = [0; 4096];
static mut REPORT_LEN: usize = 0;

fn report_open() {
    // /tmp is the writable memfs on the shipped image.
    let fd = open(b"/tmp/hyprprobe.report", O_WRONLY | O_CREAT | O_TRUNC);
    unsafe {
        REPORT_FD = fd;
    }
}

fn report_line(bytes: &[u8]) {
    unsafe {
        for &b in bytes {
            if b == b'\n' {
                continue;
            }
            if REPORT_LEN < REPORT.len() {
                REPORT[REPORT_LEN] = b;
                REPORT_LEN += 1;
            }
        }
        if REPORT_LEN < REPORT.len() {
            REPORT[REPORT_LEN] = b' ';
            REPORT_LEN += 1;
        }
    }
}

fn report_flush() {
    unsafe {
        if REPORT_FD >= 0 && REPORT_LEN > 0 {
            write_all(REPORT_FD as usize, &REPORT[..REPORT_LEN]);
            // Make the compact file a single line: the trailing newline the
            // records carry is replaced by a space in the copy the gate reads.
            REPORT_FD = -1;
        }
    }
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
    report_open();
    let Some(cmd) = (unsafe { argv_get(argc, argv, first) }) else {
        write_all(1, b"HYPRPROBE-FAIL reason=usage\n");
        return 2;
    };
    let result: Result<(), &'static str> = match cmd {
        b"monitors" => plain_objects(runtime, "monitors", "MONITOR",
                                     &["Monitor", "width", "height", "scale"], &mut buf),
        b"clients" => plain_objects(runtime, "clients", "CLIENT",
                                    &["Window", "mapped", "at", "size", "workspace",
                                      "address", "class", "floating", "title"], &mut buf),
        b"workspaces" => plain_objects(runtime, "workspaces", "WORKSPACE",
                                       &["id", "windows", "lastwindow"], &mut buf),
        b"activeworkspace" => plain_objects(runtime, "activeworkspace", "ACTIVEWS",
                                            &["id", "windows", "lastwindow"], &mut buf),
        b"activewindow" => plain_objects(runtime, "activewindow", "ACTIVEWINDOW",
                                         &["address", "class", "floating", "title"], &mut buf),
        b"layers" => {
            // Plain layers reply, one line per surface:
            //   "\t\tLayer <addr>: xywh: x y w h, namespace: <ns>"
            match ipc(runtime, "layers", &mut buf) {
                Ok(n) => {
                    for line in (Lines { buf: &buf[..n], pos: 0 }) {
                        let l = trim(line);
                        let head = b"Layer ";
                        if !l.starts_with(head) {
                            continue;
                        }
                        // Geometry follows "xywh: ".
                        let Some(geom_at) = l.windows(5).position(|w| w == b"xywh:") else {
                            continue;
                        };
                        let rest = &l[geom_at + 5..];
                        let Some(ns_at) = rest.windows(11).position(|w| w == b"namespace: ") else {
                            continue;
                        };
                        let nums = trim(&rest[..ns_at]);
                        let ns = trim(&rest[ns_at + 11..]);
                        emit("LAYER");
                        let mut it = nums.split(|&b| b == b' ').filter(|p| !p.is_empty());
                        for k in ["x", "y", "w", "h"] {
                            kv(k, it.next());
                        }
                        kv("namespace", Some(ns));
                        print_byte(b'\n');
                    }
                    Ok(())
                }
                Err(e) => Err(e),
            }
        }
        b"dispatch" => {
            // The shell splits the message into words; join every remaining
            // argument so "dispatch layoutmsg swapwithmaster" reaches
            // Hyprland as one dispatcher line.
            let mut msg = [0u8; 256];
            let mut mn = 0usize;
            let mut i = first + 1;
            while let Some(part) = (unsafe { argv_get(argc, argv, i) }) {
                if mn > 0 && mn < msg.len() {
                    msg[mn] = b' ';
                    mn += 1;
                }
                let n = part.len().min(msg.len() - mn);
                msg[mn..mn + n].copy_from_slice(&part[..n]);
                mn += n;
                i += 1;
            }
            if mn == 0 {
                write_all(1, b"HYPRPROBE-FAIL reason=usage\n");
                return 2;
            }
            dispatch(runtime, text(&msg[..mn]), &mut buf)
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
            report_flush();
            0
        }
        Err(e) => {
            emit("FAIL");
            kv("command", Some(cmd));
            kv("reason", Some(e.as_bytes()));
            print_byte(b'\n');
            report_flush();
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
