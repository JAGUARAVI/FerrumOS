// session: native FerrumOS session launcher and .desktop session parser.
//
// This is the display-manager-facing half of the desktop stack: it reads the
// freedesktop session directories that GDM and SDDM use
//
//     /usr/share/wayland-sessions/*.desktop
//     /usr/share/xsessions/*.desktop
//
// and can start a selected Wayland session.  It is deliberately a normal
// native userland program: no libc, no GLib, no D-Bus, no PAM.  The parser is
// the authority for what the display-manager lane lists; the launcher starts
// the selected session compositor and its first client with an explicit
// environment through SYS_SPAWN_EX / SYS_SPAWN_LINUX.
//
// Session files may carry these FerrumOS extensions (ignored by GDM/SDDM):
//
//   X-Ferrum-Abi=linux              Exec is a Linux-ABI ELF
//   X-Ferrum-Parent-Compositor=...  start this host compositor first
//   X-Ferrum-Parent-Compositor-Abi=native|linux
//   X-Ferrum-Parent-Socket=/run/wayland-0
//   X-Ferrum-Compositor=...         session compositor (e.g. Weston)
//   X-Ferrum-Compositor-Abi=native|linux
//   X-Ferrum-Compositor-Socket=/run/weston-0
//   X-Ferrum-Wayland-Display=/run/weston-0
//   X-Ferrum-Session-Bus=/disk/bin/dbusd --address /run/dbus/session_bus_socket
//   X-Ferrum-Session-Bus-Socket=/run/dbus/session_bus_socket
//
// They are ordinary desktop-entry keys, so a stock session file still parses
// and starts on the host compositor.
//
// Usage:
//   session list [--dir DIR] [--all] [--json]
//   session show ID [--dir DIR]
//   session start ID [--dir DIR] [--dry-run] [--no-parent] [--no-compositor] [--inherit-display] [--parent-display PATH]
//   session selftest
//
// Exit codes: 0 success, 1 usage/not found, 2 parse error, 3 unsupported
// session type (X11), 4 a required component is missing, 5 child failed.

#![no_std]
#![no_main]

extern crate alloc;

include!("../userlib.rs");

use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::alloc::{GlobalAlloc, Layout};

// The session launcher is short-lived; a bump allocator over native mmap is
// enough and keeps the binary out of the kernel heap's allocator ABI.
struct Bump;
static mut HEAP_CUR: usize = 0;
static mut HEAP_END: usize = 0;
unsafe impl GlobalAlloc for Bump {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let align = layout.align().max(8);
        let mut p = (HEAP_CUR + align - 1) & !(align - 1);
        if p.checked_add(layout.size()).map_or(true, |e| e > HEAP_END) {
            let need = layout.size().max(1024 * 1024) + align + 4096;
            let len = (need + 4095) & !4095;
            let r = mmap(len, 3);
            if r <= 0 {
                return core::ptr::null_mut();
            }
            let base = r as usize;
            HEAP_CUR = base;
            HEAP_END = base + len;
            p = (HEAP_CUR + align - 1) & !(align - 1);
        }
        HEAP_CUR = p + layout.size();
        p as *mut u8
    }
    unsafe fn dealloc(&self, _p: *mut u8, _l: Layout) {}
    unsafe fn realloc(&self, p: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let np = self.alloc(Layout::from_size_align_unchecked(new_size, layout.align()));
        if !np.is_null() {
            core::ptr::copy_nonoverlapping(p, np, layout.size().min(new_size));
        }
        np
    }
}
#[global_allocator]
static ALLOC: Bump = Bump;

const DEFAULT_DIRS: [&[u8]; 4] = [
    b"/usr/share/wayland-sessions",
    b"/disk/usr/share/wayland-sessions",
    b"/usr/share/xsessions",
    b"/disk/usr/share/xsessions",
];
const MAX_FILE: usize = 64 * 1024;
const MAX_ENTRIES: usize = 128;
const WAIT_MS: u64 = 60_000;

#[derive(Clone, Default)]
struct Desktop {
    file: String,
    id: String,
    name: String,
    comment: String,
    exec: String,
    try_exec: String,
    ty: String,
    desktop_names: String,
    abi: String,
    parent: String,
    parent_abi: String,
    parent_socket: String,
    compositor: String,
    compositor_abi: String,
    compositor_socket: String,
    bus: String,
    bus_socket: String,
    runtime_dir: String,
    /// Directory the nested compositor's Wayland socket lives in.  Kept
    /// separate from `runtime_dir` (XDG_RUNTIME_DIR) because the AF_UNIX
    /// sun_path limit makes the two contracts different.
    socket_dir: String,
    /// `X-Ferrum-Per-User-Runtime=true`: the descriptor's clients derive
    /// private sockets from XDG_RUNTIME_DIR, so the launcher keeps the
    /// inherited per-user directory for clients and gives the nested
    /// compositor a short socket directory.  Must match the display
    /// manager's reading of the same key.
    per_user_runtime: bool,
    display: String,
    x11: bool,
    x11_server: String,
    x11_wm: String,
    x11_display: String,
    hidden: bool,
    no_display: bool,
    parse_error: String,
}

fn bytes_to_string(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn trim(s: &str) -> &str {
    s.trim_matches(|c: char| c == ' ' || c == '\t' || c == '\r')
}

fn read_file(path: &[u8]) -> Option<Vec<u8>> {
    let fd = open(path, O_RDONLY);
    if fd < 0 {
        return None;
    }
    let fd = fd as usize;
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = read(fd, &mut buf);
        if n <= 0 {
            break;
        }
        if out.len() + n as usize > MAX_FILE {
            break;
        }
        out.extend_from_slice(&buf[..n as usize]);
    }
    let _ = close(fd);
    Some(out)
}

fn path_exists(path: &str) -> bool {
    if path.is_empty() {
        return false;
    }
    stat(path.as_bytes()) >= 0
}

/// Errno from the same lookup `path_exists` uses, for an honest fallback log.
fn stat_errno(path: &str) -> isize {
    let r = stat(path.as_bytes());
    if r < 0 { -r } else { 0 }
}

fn find_in_path(name: &str) -> bool {
    if name.contains('/') {
        return path_exists(name);
    }
    for dir in ["/bin", "/disk/bin", "/usr/bin", "/disk/usr/bin"] {
        let mut p = String::new();
        p.push_str(dir);
        p.push('/');
        p.push_str(name);
        if path_exists(&p) {
            return true;
        }
    }
    false
}

fn dir_entries(dir: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut ents = [Dirent::zeroed(); MAX_ENTRIES];
    let n = readdir(dir.as_bytes(), &mut ents);
    if n <= 0 {
        return out;
    }
    let n = (n as usize).min(MAX_ENTRIES);
    for e in &ents[..n] {
        let name = e.name_bytes();
        if name.is_empty() || name == b"." || name == b".." {
            continue;
        }
        if !name.ends_with(b".desktop") {
            continue;
        }
        let mut p = String::new();
        p.push_str(dir);
        p.push('/');
        p.push_str(&bytes_to_string(name));
        out.push(p);
    }
    out.sort();
    out
}

fn unescape_value(s: &str) -> String {
    let mut out = String::new();
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('s') => out.push(' '),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

fn parse_desktop(path: &str, data: &[u8]) -> Desktop {
    let mut d = Desktop {
        file: path.to_string(),
        ..Default::default()
    };
    let text = bytes_to_string(data);
    let mut in_entry = false;
    let mut saw_entry = false;
    for raw in text.lines() {
        let line = trim(raw);
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_entry = line == "[Desktop Entry]";
            if in_entry {
                saw_entry = true;
            }
            continue;
        }
        if !in_entry {
            continue;
        }
        let Some(eq) = line.find('=') else {
            continue;
        };
        let key = trim(&line[..eq]);
        let value = unescape_value(trim(&line[eq + 1..]));
        match key {
            "Name" => d.name = value,
            "Comment" => d.comment = value,
            "Exec" => d.exec = value,
            "TryExec" => d.try_exec = value,
            "Type" => d.ty = value,
            "DesktopNames" => d.desktop_names = value,
            "Hidden" => d.hidden = value.eq_ignore_ascii_case("true"),
            "NoDisplay" => d.no_display = value.eq_ignore_ascii_case("true"),
            "X-Ferrum-Abi" => d.abi = value,
            "X-Ferrum-Parent-Compositor" => d.parent = value,
            "X-Ferrum-Parent-Compositor-Abi" => d.parent_abi = value,
            "X-Ferrum-Parent-Socket" => d.parent_socket = value,
            "X-Ferrum-Compositor" => d.compositor = value,
            "X-Ferrum-Compositor-Abi" => d.compositor_abi = value,
            "X-Ferrum-Compositor-Socket" => d.compositor_socket = value,
            "X-Ferrum-Session-Bus" => d.bus = value,
            "X-Ferrum-Session-Bus-Socket" => d.bus_socket = value,
            "X-Ferrum-Runtime-Dir" => d.runtime_dir = value,
            "X-Ferrum-Per-User-Runtime" => {
                d.per_user_runtime = value.eq_ignore_ascii_case("true")
            }
            "X-Ferrum-Wayland-Display" => d.display = value,
            "X-Ferrum-X11" => d.x11 = value.eq_ignore_ascii_case("true") || value == "1",
            "X-Ferrum-X11-Server" => d.x11_server = value,
            "X-Ferrum-X11-WM" => d.x11_wm = value,
            "X-Ferrum-X11-Display" => d.x11_display = value,
            _ => {}
        }
    }
    if d.x11_display.is_empty() {
        d.x11_display = ":0".to_string();
    }
    if d.file.contains("/xsessions/") {
        d.x11 = true;
    }
    if !saw_entry {
        d.parse_error = "missing [Desktop Entry]".to_string();
    }
    if d.exec.is_empty() && d.parse_error.is_empty() {
        d.parse_error = "missing Exec".to_string();
    }
    if d.ty.is_empty() {
        d.ty = "Application".to_string();
    }
    if d.name.is_empty() {
        d.name = d.exec.clone();
    }
    if d.abi.is_empty() {
        d.abi = "native".to_string();
    }
    if d.parent_abi.is_empty() {
        d.parent_abi = "native".to_string();
    }
    if d.compositor_abi.is_empty() {
        d.compositor_abi = "linux".to_string();
    }
    d
}

fn collect(dir: &str, out: &mut Vec<Desktop>) {
    for path in dir_entries(dir) {
        if let Some(data) = read_file(path.as_bytes()) {
            let mut d = parse_desktop(&path, &data);
            let stem = path
                .rsplit('/')
                .next()
                .unwrap_or(&path)
                .trim_end_matches(".desktop");
            d.id = stem.to_string();
            out.push(d);
        }
    }
}

fn load_sessions(dirs: &[String]) -> Vec<Desktop> {
    let mut out = Vec::new();
    if dirs.is_empty() {
        for d in DEFAULT_DIRS {
            collect(&bytes_to_string(d), &mut out);
        }
    } else {
        for d in dirs {
            collect(d, &mut out);
        }
    }
    out.sort_by(|a, b| a.id.cmp(&b.id).then(a.file.cmp(&b.file)));
    out
}

fn available(d: &Desktop) -> (bool, &'static str) {
    if !d.parse_error.is_empty() {
        return (false, "parse");
    }
    if d.hidden {
        return (false, "hidden");
    }
    if d.ty != "Application" {
        return (false, "type");
    }
    if !d.try_exec.is_empty() && !find_in_path(&d.try_exec) {
        return (false, "tryexec");
    }
    let first = d.exec.split_whitespace().next().unwrap_or("");
    if first.is_empty() {
        return (false, "exec");
    }
    let found = find_in_path(first);
    if !found {
        return (false, "exec-missing");
    }
    (true, "ok")
}

fn quote(s: &str) -> String {
    let mut out = String::new();
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

fn print_session(d: &Desktop, verbose: bool) {
    let (ok, why) = available(d);
    let mut line = String::new();
    line.push_str("SESSION id=");
    line.push_str(&d.id);
    line.push_str(" name=");
    line.push_str(&quote(&d.name));
    line.push_str(" type=");
    line.push_str(if d.file.contains("/xsessions/") { "x11" } else { "wayland" });
    line.push_str(" available=");
    line.push_str(if ok { "yes" } else { "no" });
    line.push_str(" reason=");
    line.push_str(why);
    line.push_str(" exec=");
    line.push_str(&quote(&d.exec));
    line.push_str(" file=");
    line.push_str(&d.file);
    if !d.desktop_names.is_empty() {
        line.push_str(" desktop=");
        line.push_str(&quote(&d.desktop_names));
    }
    println!("{}", line);
    if verbose {
        if !d.comment.is_empty() {
            println!("  COMMENT {}", d.comment);
        }
        if !d.parent.is_empty() {
            println!("  PARENT-COMPOSITOR {} ({})", d.parent, d.parent_abi);
        }
        if !d.compositor.is_empty() {
            println!("  COMPOSITOR {} ({})", d.compositor, d.compositor_abi);
        }
        if !d.bus.is_empty() {
            println!("  SESSION-BUS {}", d.bus);
        }
        if !d.display.is_empty() {
            println!("  WAYLAND-DISPLAY {}", d.display);
        }
        if !d.parse_error.is_empty() {
            println!("  PARSE-ERROR {}", d.parse_error);
        }
    }
}

fn json_escape(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push(' '),
            _ => out.push(c),
        }
    }
    out
}

fn print_json(sessions: &[Desktop]) {
    print!("[");
    let mut first = true;
    for d in sessions {
        if d.hidden || d.no_display {
            continue;
        }
        let (ok, why) = available(d);
        if !first {
            print!(",");
        }
        first = false;
        print!(
            "{{\"id\":\"{}\",\"name\":\"{}\",\"type\":\"{}\",\"exec\":\"{}\",\"file\":\"{}\",\"available\":{},\"reason\":\"{}\"}}",
            json_escape(&d.id),
            json_escape(&d.name),
            if d.file.contains("/xsessions/") { "x11" } else { "wayland" },
            json_escape(&d.exec),
            json_escape(&d.file),
            if ok { "true" } else { "false" },
            json_escape(why)
        );
    }
    println!("]");
}

// ---------------------------------------------------------------------------
// Exec parsing
// ---------------------------------------------------------------------------

/// Split an Exec value the way a display manager does: whitespace separates
/// words, double and single quotes group, backslash escapes the next byte in
/// an unquoted or double-quoted word.  Field codes are removed; `%%` becomes a
/// literal `%`.  There is no shell expansion and no globbing.
fn exec_tokens(exec: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut have = false;
    let mut quote: Option<char> = None;
    let mut it = exec.chars().peekable();
    while let Some(c) = it.next() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
                have = true;
                continue;
            }
            if c == '\\' && q == '"' {
                if let Some(n) = it.next() {
                    cur.push(n);
                    have = true;
                }
                continue;
            }
            cur.push(c);
            have = true;
            continue;
        }
        match c {
            '"' | '\'' => {
                quote = Some(c);
                have = true;
            }
            '\\' => {
                if let Some(n) = it.next() {
                    cur.push(n);
                    have = true;
                }
            }
            ' ' | '\t' | '\n' | '\r' => {
                if have {
                    out.push(core::mem::take(&mut cur));
                    have = false;
                }
            }
            '%' => {
                let code = it.next();
                match code {
                    Some('%') => {
                        cur.push('%');
                        have = true;
                    }
                    Some('f') | Some('F') | Some('u') | Some('U') | Some('i')
                    | Some('c') | Some('k') | Some('d') | Some('D') | Some('n')
                    | Some('N') | Some('v') | Some('m') => {}
                    Some(other) => {
                        cur.push('%');
                        cur.push(other);
                        have = true;
                    }
                    None => {
                        cur.push('%');
                        have = true;
                    }
                }
            }
            _ => {
                cur.push(c);
                have = true;
            }
        }
    }
    if have {
        out.push(cur);
    }
    out
}

// ---------------------------------------------------------------------------
// Launching
// ---------------------------------------------------------------------------

fn env_has(list: &[String], key: &str) -> bool {
    for e in list {
        if let Some(eq) = e.find('=') {
            if &e[..eq] == key {
                return true;
            }
        }
    }
    false
}

fn push_env(list: &mut Vec<String>, key: &str, value: &str) {
    if env_has(list, key) {
        return;
    }
    let mut s = String::new();
    s.push_str(key);
    s.push('=');
    s.push_str(value);
    list.push(s);
}

fn env_value(key: &str) -> Option<String> {
    let mut i = 0usize;
    while let Some(e) = env_get(i) {
        let s = bytes_to_string(e);
        if let Some(v) = s.strip_prefix(key) {
            if let Some(v) = v.strip_prefix('=') {
                return Some(v.to_string());
            }
        }
        i += 1;
    }
    None
}

/// First render node the kernel actually created.  The GL test machine has
/// one virtio-gpu-gl function (`renderD128`); checking the next minors keeps
/// the selector honest when another DRM device owns D128.
fn render_node() -> Option<&'static str> {
    for node in ["/dev/dri/renderD128", "/dev/dri/renderD129", "/dev/dri/renderD130"] {
        if path_exists(node) {
            return Some(node);
        }
    }
    None
}

#[repr(C)]
struct VirtgpuGetparam {
    param: u64,
    value: u64,
}

/// `DRM_IOCTL_VIRTGPU_GETPARAM` (`_IOWR('d', 0x43, struct)`).
const DRM_IOCTL_VIRTGPU_GETPARAM: usize = 0xC010_6443;
const VIRTGPU_PARAM_3D_FEATURES: u64 = 1;

/// The 2D virtio-gpu model still exposes a render node, but reports
/// `3D_FEATURES=0`; only a real virgl device may be selected.
fn render_node_3d(node: &str) -> (isize, u64) {
    let fd = open(node.as_bytes(), O_RDWR | O_CLOEXEC);
    if fd < 0 {
        return (fd, 0);
    }
    let mut value: u64 = 0;
    let mut p = VirtgpuGetparam {
        param: VIRTGPU_PARAM_3D_FEATURES,
        /* Linux UAPI: `value` is a user pointer to the output, not the
         * output itself.  The kernel copies the result there. */
        value: &mut value as *mut u64 as u64,
    };
    let r = ioctl_ptr(fd as usize, DRM_IOCTL_VIRTGPU_GETPARAM, &mut p);
    let _ = close(fd as usize);
    (r, value)
}

fn base_env(session: &Desktop) -> Vec<String> {
    let mut env: Vec<String> = Vec::new();
    let runtime = "/run";
    let display = if !session.display.is_empty() {
        session.display.clone()
    } else if !session.compositor_socket.is_empty() {
        session.compositor_socket.clone()
    } else {
        "/run/wayland-0".to_string()
    };
    // Overrides first: the kernel passes envp in order and getenv() takes the
    // first match.
    push_env(&mut env, "XDG_RUNTIME_DIR", "/tmp/xdg");
    push_env(&mut env, "WAYLAND_DISPLAY", &display);
    push_env(&mut env, "XDG_SESSION_TYPE", "wayland");
    push_env(&mut env, "XDG_CURRENT_DESKTOP", if session.desktop_names.is_empty() { &session.id } else { &session.desktop_names });
    push_env(&mut env, "XDG_SESSION_DESKTOP", &session.id);
    push_env(&mut env, "PATH", "/bin:/disk/bin:/usr/bin:/disk/usr/bin");
    push_env(&mut env, "HOME", "/tmp/home");
    // The C.utf8 locale and the XCursor theme are shipped by the
    // ferrum-hyprland payload (the base image has neither).  Glibc 2.39
    // resolves "C.UTF-8" to that locale and foot refuses a non-UTF-8 one,
    // while the raw Wayland clients use the cursor theme.  Other session
    // closures do not carry these payloads and keep the historical C locale.
    if session.per_user_runtime {
        push_env(&mut env, "LANG", "C.UTF-8");
        push_env(&mut env, "LC_ALL", "C.UTF-8");
        // The payload installs C.utf8 under /disk/lib/locale (the guest's
        // /usr is the read-only initrd), so point glibc at it.
        push_env(&mut env, "LOCPATH", "/disk/lib/locale");
        push_env(&mut env, "XCURSOR_PATH", "/disk/share/icons");
        push_env(&mut env, "XCURSOR_THEME", "ferrum");
    } else {
        push_env(&mut env, "LANG", "C");
        push_env(&mut env, "LC_ALL", "C");
    }
    push_env(&mut env, "LD_LIBRARY_PATH", "/disk/lib:/lib:/disk/lib64:/lib64");
    push_env(&mut env, "XKB_CONFIG_ROOT", "/disk/share/X11/xkb");
    push_env(&mut env, "XKB_CONFIG_EXTRA_PATH", "/disk/share/X11/xkb");
    push_env(&mut env, "FONTCONFIG_FILE", "/disk/etc/fonts/fonts.conf");
    push_env(&mut env, "FONTCONFIG_PATH", "/disk/etc/fonts");
    push_env(&mut env, "GCONV_PATH", "/disk/lib/gconv");
    push_env(&mut env, "XDG_CACHE_HOME", "/tmp/cache");
    push_env(&mut env, "XDG_CONFIG_HOME", "/tmp/config");
    push_env(&mut env, "XDG_DATA_HOME", "/tmp/share");
    push_env(&mut env, "XDG_DATA_DIRS", "/disk/share:/usr/share");
    push_env(&mut env, "XDG_CONFIG_DIRS", "/disk/etc/xdg");
    push_env(&mut env, "GSETTINGS_SCHEMA_DIR", "/disk/share/glib-2.0/schemas");
    push_env(&mut env, "GIO_USE_VFS", "local");
    push_env(&mut env, "GTK_THEME", "Adwaita");
    // Renderer selection is fact-based.  A virtio-gpu-gl guest exposes a
    // DRM render node and the staged Mesa virtio_gpu_dri.so; Hyprland's
    // Aquamarine Wayland backend then runs EGL on that node and reads the
    // output FBO back into the wl_shm buffer (the parent composer has no
    // dmabuf import).  Without a render node the documented softpipe path
    // remains.  FERRUM_GPU=off/softpipe forces the fallback.
    let force_soft = matches!(env_value("FERRUM_GPU").as_deref(), Some("off") | Some("2d") | Some("softpipe"));
    let node = if force_soft { None } else { render_node() };
    let driver = path_exists("/disk/lib/dri/virtio_gpu_dri.so");
    let (has_3d, d3d_ioctl, d3d_value) = match node {
        Some(n) => {
            let (r, value) = render_node_3d(n);
            (r == 0 && value != 0, r, value)
        }
        None => (false, 0, 0),
    };
    let gpu = node.is_some() && driver && has_3d;
    if gpu {
        let node = node.unwrap_or("/dev/dri/renderD128");
        println!("SESSION-GPU mode=virtio-gpu renderer=virgl render_node={}", node);
        push_env(&mut env, "HYPRLAND_DRM_RENDER_NODE", node);
        push_env(&mut env, "MESA_LOADER_DRIVER_OVERRIDE", "virtio_gpu");
        // QEMU 8.2 egl-headless cannot screendump a virtio-gpu-gl texture
        // scanout.  A GL guest has the emulated VGA too; the native parent
        // presents there so QMP keeps the session pixels.  The renderer and
        // the scanout are separate facts and are logged separately.
        push_env(&mut env, "WAYLAND_FORCE_FB", "1");
    } else {
        if !force_soft && node.is_some() && !driver {
            println!("SESSION-GPU-STAT path=/disk/lib/dri/virtio_gpu_dri.so errno={} uid={}",
                     stat_errno("/disk/lib/dri/virtio_gpu_dri.so"), getuid());
        }
        if !force_soft && node.is_some() && driver && !has_3d {
            println!("SESSION-GPU-3D node={} ioctl={} value={} uid={}",
                     node.unwrap_or("?"), d3d_ioctl, d3d_value, getuid());
        }
        let why = if force_soft { "forced-softpipe" }
                  else if node.is_none() { "no-render-node" }
                  else { "no-virtio-driver" };
        println!("SESSION-GPU mode=softpipe reason={}", why);
        push_env(&mut env, "LIBGL_ALWAYS_SOFTWARE", "1");
        // FerrumOS stage_mesa.py ships Mesa's pure-C softpipe driver; llvmpipe
        // must not be selected.  The paths are the guest /disk package layout.
        push_env(&mut env, "GALLIUM_DRIVER", "softpipe");
        push_env(&mut env, "MESA_LOADER_DRIVER_OVERRIDE", "swrast");
        // Point Hyprland at a nonexistent node so it selects the surfaceless
        // EGL platform deterministically in the fallback.
        push_env(&mut env, "HYPRLAND_DRM_RENDER_NODE", "/dev/dri/renderD999");
    }
    push_env(&mut env, "LIBGL_DRIVERS_PATH", "/disk/lib/dri");
    push_env(&mut env, "GBM_BACKENDS_PATH", "/disk/lib/gbm");
    push_env(&mut env, "__EGL_VENDOR_LIBRARY_DIRS", "/disk/share/glvnd/egl_vendor.d");
    // glvnd 1.7.0 searches the explicit vendor file first; the EGL gate uses
    // the same variable and the guest prefix is /disk, not /.
    push_env(&mut env, "__EGL_VENDOR_LIBRARY_FILENAMES",
             "/disk/share/glvnd/egl_vendor.d/50_mesa.json");
    // The nested Hyprland output always uses Aquamarine's Wayland/wl_shm
    // backend; the guest's DRM node is the renderer, not a scanout path for
    // this session.
    push_env(&mut env, "HYPRLAND_FORCE_WAYLAND_BACKEND", "1");
    push_env(&mut env, "GDK_BACKEND", "wayland");
    push_env(&mut env, "GDK_GL", "disable");
    push_env(&mut env, "GSK_RENDERER", "cairo");
    push_env(&mut env, "GTK_A11Y", "none");
    push_env(&mut env, "NO_AT_BRIDGE", "1");
    push_env(&mut env, "GSETTINGS_BACKEND", "memory");
    push_env(&mut env, "DBUS_SESSION_BUS_ADDRESS", "disabled:");
    // wlroots/Sway nested backend: use the parent Wayland display and the
    // software pixman renderer.  These are harmless to Weston.
    push_env(&mut env, "WLR_BACKENDS", "wayland");
    push_env(&mut env, "WLR_RENDERER", "pixman");
    push_env(&mut env, "WLR_LIBINPUT_NO_DEVICES", "1");
    push_env(&mut env, "WLR_NO_HARDWARE_CURSORS", "1");
    // Preserve anything the caller exported that we do not override.
    let mut i = 0usize;
    while let Some(e) = env_get(i) {
        let s = bytes_to_string(e);
        if let Some(eq) = s.find('=') {
            if !env_has(&env, &s[..eq]) {
                env.push(s);
            }
        }
        i += 1;
    }
    env
}

fn env_vec_refs(env: &[String]) -> Vec<&[u8]> {
    env.iter().map(|s| s.as_bytes()).collect()
}

fn argv_refs(argv: &[String]) -> Vec<&[u8]> {
    argv.iter().map(|s| s.as_bytes()).collect()
}

fn wait_socket(path: &str, ms: u64) -> bool {
    let fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC | SOCK_NONBLOCK, 0);
    if fd < 0 {
        return false;
    }
    let fd = fd as usize;
    let sa = SockAddrUn::path_name(path.as_bytes());
    let mut waited = 0u64;
    let mut ok = false;
    let mut tries = 0u32;
    while waited < ms {
        let r = connect_unix(fd, sa.as_bytes());
        if r == 0 {
            ok = true;
            break;
        }
        if tries < 3 {
        }
        tries += 1;
        sleep(100);
        waited += 100;
    }
    let _ = close(fd);
    ok
}

fn spawn_component(
    label: &str,
    command: &str,
    abi: &str,
    env: &[String],
    stdin_fd: isize,
    stdout_fd: isize,
    stderr_fd: isize,
) -> Option<u32> {
    let mut toks = exec_tokens(command);
    if toks.is_empty() {
        println!("SESSION-ERROR {} has an empty command", label);
        return None;
    }
    // A dynamic Linux compositor is started through the static exec shim:
    // the native->Linux static spawn path is the tested one, and the shim
    // then uses the ordinary Linux execve path for the dynamic closure.
    if abi == "linux" {
        toks.insert(0, "/disk/bin/de-launch".to_string());
    }
    let argv: Vec<&[u8]> = argv_refs(&toks);
    let envv: Vec<&[u8]> = env_vec_refs(env);
    let path = toks[0].as_bytes();
    let pid = if abi == "linux" {
        let mut av: Vec<ExecString> = Vec::new();
        let mut ev: Vec<ExecString> = Vec::new();
        for a in &argv {
            av.push(ExecString {
                ptr: a.as_ptr() as usize,
                len: a.len(),
            });
        }
        for e in &envv {
            ev.push(ExecString {
                ptr: e.as_ptr() as usize,
                len: e.len(),
            });
        }
        spawn_linux(path, &av, &ev, stdin_fd as i32, stdout_fd as i32, stderr_fd as i32)
    } else {
        spawn_ex(path, &argv, &envv, stdin_fd, stdout_fd, stderr_fd)
    };
    if pid <= 0 {
        println!("SESSION-ERROR {} spawn {} errno {}", label, toks[0], pid);
        return None;
    }
    println!("SESSION-{} pid={} path={}", label, pid, toks[0]);
    Some(pid as u32)
}

fn kill_and_wait(pid: u32) {
    // Linux-ABI children are a thread group; the native kill bridge terminates
    // the group.  Do not call the blocking `wait(pid)` here: an Xwayland/WM
    // child that has not yet left its run loop used to block the session
    // launcher forever and the DM never logged the logout.  The session
    // leader's exit reparents any remaining zombie to the kernel reaper.
    println!("SESSION-TEARDOWN pid={} signal=15", pid);
    let _ = kill(pid, 15);
    sleep(100);
    println!("SESSION-TEARDOWN pid={} signal=9", pid);
    let _ = kill(pid, 9);
}

fn set_env(list: &mut Vec<String>, key: &str, value: &str) {
    let mut prefix = String::new();
    prefix.push_str(key);
    prefix.push('=');
    list.retain(|e| !e.starts_with(&prefix));
    let mut s = String::new();
    s.push_str(key);
    s.push('=');
    s.push_str(value);
    list.insert(0, s);
}

fn x11_socket_path(display: &str) -> String {
    // Rootless Xwayland uses the abstract/local socket /tmp/.X11-unix/XN.
    let mut digits = String::new();
    for c in display.chars().skip_while(|c| *c != ':').skip(1) {
        if c.is_ascii_digit() {
            digits.push(c);
        } else {
            break;
        }
    }
    if digits.is_empty() {
        digits.push('0');
    }
    let mut p = String::new();
    p.push_str("/tmp/.X11-unix/X");
    p.push_str(&digits);
    p
}

/// X11 session through real rootless Xwayland.  The X server is a client of
/// the display manager's Wayland compositor; the X window manager redirects
/// root children (Xwayland rootless surfaces do not map without one) and the
/// session's Exec is the X11 client.  This is the same transport `make
/// test-x11` proves, reached through the .desktop session path.
fn start_x11_session(
    session: &Desktop,
    env: &[String],
    wayland_display: &str,
    stdin_fd: isize,
    out_fd: isize,
    err_fd: isize,
) -> i32 {
    let _ = mkdir(b"/tmp/.X11-unix");
    let _ = chmod(b"/tmp/.X11-unix", 0o1777);
    let mut senv: Vec<String> = Vec::new();
    for e in env {
        senv.push(e.clone());
    }
    set_env(&mut senv, "XDG_SESSION_TYPE", "x11");
    set_env(&mut senv, "WAYLAND_DISPLAY", wayland_display);
    set_env(&mut senv, "DISPLAY", &session.x11_display);
    if !session.runtime_dir.is_empty() {
        set_env(&mut senv, "XDG_RUNTIME_DIR", &session.runtime_dir);
    }
    let server = if session.x11_server.is_empty() {
        "/disk/bin/x11-launch xwayland".to_string()
    } else {
        session.x11_server.clone()
    };
    let wm = if session.x11_wm.is_empty() {
        "/disk/bin/x11-launch wm".to_string()
    } else {
        session.x11_wm.clone()
    };
    let Some(server_pid) = spawn_component(
        "X11-SERVER",
        &server,
        "linux",
        &senv,
        stdin_fd,
        out_fd,
        err_fd,
    ) else {
        return 5;
    };
    let sock = x11_socket_path(&session.x11_display);
    if !wait_socket(&sock, WAIT_MS) {
        println!("SESSION-ERROR X11 socket {} did not appear", sock);
        kill_and_wait(server_pid);
        return 5;
    }
    println!("SESSION-X11-SERVER-READY socket={}", sock);
    let mut wenv: Vec<String> = Vec::new();
    for e in &senv {
        wenv.push(e.clone());
    }
    set_env(&mut wenv, "DISPLAY", &session.x11_display);
    let wm_pid = spawn_component("X11-WM", &wm, "linux", &wenv,
                                 stdin_fd, out_fd, err_fd).unwrap_or(0);
    // The WM must install its SubstructureRedirect before the session client
    // maps; a short settle is enough for the local X connection.
    sleep(900);
    let mut cenv: Vec<String> = Vec::new();
    for e in &senv {
        cenv.push(e.clone());
    }
    set_env(&mut cenv, "DISPLAY", &session.x11_display);
    set_env(&mut cenv, "GDK_BACKEND", "x11");
    set_env(&mut cenv, "QT_QPA_PLATFORM", "xcb");
    let Some(client_pid) = spawn_component(
        "CLIENT",
        &session.exec,
        &session.abi,
        &cenv,
        stdin_fd,
        out_fd,
        err_fd,
    ) else {
        if wm_pid != 0 {
            kill_and_wait(wm_pid);
        }
        kill_and_wait(server_pid);
        return 5;
    };
    let code = wait(client_pid);
    println!("SESSION-CLIENT-EXIT pid={} status={}", client_pid, code);
    if wm_pid != 0 {
        kill_and_wait(wm_pid);
    }
    kill_and_wait(server_pid);
    println!("SESSION-DONE id={} status={}", session.id, code);
    if code == 0 { 0 } else { 5 }
}

/// Name passed to a compositor's own `--socket[=]NAME` option, if any.
/// A relative name is created under the launcher's XDG_RUNTIME_DIR, so when
/// a display manager supplies a per-login `--runtime-dir` override the
/// expected compositor socket must be rebased onto that directory too.
fn compositor_socket_option(command: &str) -> Option<String> {
    let mut toks = command.split_whitespace();
    while let Some(tok) = toks.next() {
        if let Some(name) = tok.strip_prefix("--socket=") {
            if !name.is_empty() {
                return Some(name.to_string());
            }
        } else if tok == "--socket" {
            if let Some(name) = toks.next() {
                if !name.is_empty() {
                    return Some(name.to_string());
                }
            }
        }
    }
    None
}

fn start_session(session_in: &Desktop, dry_run: bool, no_parent: bool, no_compositor: bool,
                 inherit_display: bool, parent_display: &str, runtime_dir: &str,
                 extra_env: &[String]) -> i32 {
    let mut owned = session_in.clone();
    // Only Hyprland derives a second socket from XDG_RUNTIME_DIR whose path
    // is close to the AF_UNIX sun_path limit (its IPC socket is
    // $XDG_RUNTIME_DIR/hypr/<65-byte signature>/.socket.sock).  It therefore
    // gets the split this block documents; every other session keeps the
    // historical single `--runtime-dir` contract that its gate asserts.
    let hyprland = owned.per_user_runtime;
    // `--runtime-dir` names the per-login directory the nested compositor
    // puts its Wayland socket in.  It is deliberately short because an AF_UNIX
    // sun_path is 108 bytes.  XDG_RUNTIME_DIR is a different contract: the
    // display manager supplies the per-user directory (`/run/user/<uid>`) and
    // clients derive their own files from it.  Keep an inherited per-user
    // XDG_RUNTIME_DIR for Hyprland; only fall back to the socket directory
    // when the caller did not supply one.
    let inherited_runtime = if hyprland {
        env_value("XDG_RUNTIME_DIR")
            .filter(|v| v.starts_with("/run/user/"))
            .unwrap_or_else(|| runtime_dir.to_string())
    } else {
        runtime_dir.to_string()
    };
    if !runtime_dir.is_empty() {
        owned.runtime_dir = inherited_runtime.clone();
        owned.socket_dir = runtime_dir.to_string();
        if !owned.compositor.is_empty() {
            if let Some(name) = compositor_socket_option(&owned.compositor) {
                // A compositor with its own `--socket=NAME` (Weston uses
                // `--socket=weston-0`) creates that relative name under the
                // per-login XDG_RUNTIME_DIR, not under the descriptor's
                // static runtime directory.  Rebase both the wait path and
                // the client display onto the override directory.
                if !name.starts_with('/') {
                    let mut s = runtime_dir.to_string();
                    s.push('/');
                    s.push_str(&name);
                    owned.compositor_socket = s.clone();
                    owned.display = s;
                }
            } else {
                owned.compositor_socket = {
                    let mut s = runtime_dir.to_string();
                    s.push_str("/wayland-1");
                    s
                };
                owned.display = owned.compositor_socket.clone();
            }
        }
    }
    // Hyprland derives BOTH its nested Wayland socket and its IPC socket from
    // XDG_RUNTIME_DIR, and the IPC path is
    // "<dir>/hypr/<65-byte signature>/.socket.sock" against a 108-byte
    // sun_path.  The per-login /tmp/ferrum-dm-session/run-<pid> directory
    // (29) plus that suffix is 110, so the compositor logs "IPC will not
    // work".  Give the compositor /run/hypr and point the launcher's wait
    // path and the clients' WAYLAND_DISPLAY at the socket it will create.
    let mut compositor_runtime = String::new();
    if !owned.socket_dir.is_empty() {
        compositor_runtime = if !hyprland || owned.socket_dir.len() <= 24 {
            owned.socket_dir.clone()
        } else {
            "/run/hypr".to_string()
        };
    }
    if hyprland && !compositor_runtime.is_empty() && !owned.compositor_socket.is_empty() {
        let name = owned
            .compositor_socket
            .rsplit('/')
            .next()
            .unwrap_or("wayland-1");
        let mut cs = compositor_runtime.clone();
        cs.push('/');
        cs.push_str(name);
        owned.compositor_socket = cs;
        // A nested compositor is the client's display; the parent
        // compositor is only the nested compositor's own output.
        owned.display = owned.compositor_socket.clone();
    }
    let session = &owned;
    let (ok, why) = available(session);
    if !ok {
        println!("SESSION-UNAVAILABLE id={} reason={}", session.id, why);
        return 4;
    }
    for d in ["/tmp/home", "/tmp/cache", "/tmp/config", "/tmp/share", "/tmp/xdg"] {
        let _ = mkdir(d.as_bytes());
    }
    let _ = chmod(b"/tmp/xdg", 0o700);
    let mut env = base_env(session);
    // `base_env` only fills unset keys, and a PAM `pam_env` stack commonly
    // supplies `LANG=C`.  foot refuses a non-UTF-8 locale, so the Hyprland
    // session pins UTF-8 instead of inheriting C; other sessions keep the
    // historical C locale.
    if session.per_user_runtime {
        set_env(&mut env, "LANG", "C.UTF-8");
        set_env(&mut env, "LC_ALL", "C.UTF-8");
    }
    for pair in extra_env {
        if let Some(eq) = pair.find('=') {
            let key = &pair[..eq];
            let val = &pair[eq + 1..];
            if !key.is_empty() {
                set_env(&mut env, key, val);
            }
        }
    }
    if !session.runtime_dir.is_empty() {
        if hyprland {
            // A display-manager login supplies the freedesktop per-user
            // runtime directory (/run/user/<uid>) and dm already created it
            // with the account credentials.  The direct root-shell path has
            // no DM, so fall back to the short socket directory.  The client
            // must never see a directory it cannot write.
            let mut ok = if session.runtime_dir.starts_with("/run/user/") {
                let _ = mkdir(b"/run/user");
                let _ = mkdir(session.runtime_dir.as_bytes());
                let _ = chmod(session.runtime_dir.as_bytes(), 0o700);
                path_exists(&session.runtime_dir)
            } else {
                false
            };
            if !ok && !session.socket_dir.is_empty() {
                let _ = mkdir(session.socket_dir.as_bytes());
                let _ = chmod(session.socket_dir.as_bytes(), 0o700);
                if path_exists(&session.socket_dir) {
                    ok = true;
                    set_env(&mut env, "XDG_RUNTIME_DIR", &session.socket_dir);
                }
            }
            if !ok {
                set_env(&mut env, "XDG_RUNTIME_DIR", &session.runtime_dir);
            }
        } else {
            // Historical contract: `--runtime-dir` is both the launcher's
            // XDG_RUNTIME_DIR and the compositor socket directory.
            let _ = mkdir(session.runtime_dir.as_bytes());
            let _ = chmod(session.runtime_dir.as_bytes(), 0o700);
            set_env(&mut env, "XDG_RUNTIME_DIR", &session.runtime_dir);
        }
    }
    let has_compositor = !no_compositor && !session.compositor.is_empty();
    let display = if has_compositor {
        if !session.display.is_empty() {
            session.display.clone()
        } else if !session.compositor_socket.is_empty() {
            session.compositor_socket.clone()
        } else {
            "/run/weston-0".to_string()
        }
    } else if inherit_display {
        let mut i = 0usize;
        let mut found = String::new();
        while let Some(e) = env_get(i) {
            let s = bytes_to_string(e);
            if let Some(v) = s.strip_prefix("WAYLAND_DISPLAY=") {
                found.push_str(v);
                break;
            }
            i += 1;
        }
        if found.is_empty() { "/run/wayland-0".to_string() } else { found }
    } else if !session.display.is_empty() {
        session.display.clone()
    } else if !session.socket_dir.is_empty() {
        let mut s = session.socket_dir.clone();
        s.push_str("/wayland-1");
        s
    } else if !session.compositor_socket.is_empty() {
        session.compositor_socket.clone()
    } else {
        "/run/wayland-0".to_string()
    };
    println!(
        "SESSION-START id={} name={} type={} display={} abi={}",
        session.id,
        quote(&session.name),
        if session.x11 { "x11" } else { "wayland" },
        if session.x11 { &session.x11_display } else { &display },
        session.abi
    );
    if dry_run {
        for e in &env {
            if e.starts_with("XDG_") || e.starts_with("WAYLAND_") || e.starts_with("LD_")
                || e.starts_with("DISPLAY=") {
                println!("SESSION-ENV {}", e);
            }
        }
        return 0;
    }
    // Optional native session bus broker.  Started before any session
    // component so org.freedesktop.DBus is reachable when the client starts.
    let mut bus_pid = 0u32;
    if !session.bus.is_empty() {
        let declared = if session.bus_socket.is_empty() {
            "/run/dbus/session_bus_socket".to_string()
        } else {
            session.bus_socket.clone()
        };
        // /run/dbus is root-owned for the system bus, and the DM's system
        // broker already owns /run/dbus/system_bus_socket.  A display-manager
        // login passes a per-login writable runtime directory; a session bus
        // belongs there.  The descriptors still name the standard session
        // path, so relay the broker to that well-known path only when this is
        // a user session (the DM's root system bus is never replaced).
        let mut sock = declared.clone();
        // A descriptor that opts into the per-user runtime keeps its bus in
        // the short socket directory (the historical single directory for
        // every other session).
        let bus_root = if hyprland && !session.socket_dir.is_empty() {
            session.socket_dir.clone()
        } else {
            session.runtime_dir.clone()
        };
        if !bus_root.is_empty() && declared.starts_with("/run/dbus/") {
            let mut p = bus_root.clone();
            p.push_str("/bus");
            sock = p;
        }
        let mut bus_cmd = session.bus.clone();
        if sock != declared {
            bus_cmd = bus_cmd.replace(&declared, &sock);
        }
        let mut addr = String::new();
        addr.push_str("unix:path=");
        addr.push_str(&sock);
        set_env(&mut env, "DBUS_SESSION_BUS_ADDRESS", &addr);
        let _ = mkdir(b"/run/dbus");
        // Reuse a broker that already owns the socket (a DM session bus).
        if !wait_socket(&sock, 0) {
            let Some(pid) = spawn_component(
                "BUS",
                &bus_cmd,
                "native",
                &env,
                -1,
                1,
                2,
            ) else {
                return 5;
            };
            bus_pid = pid;
            if !wait_socket(&sock, WAIT_MS) {
                println!("SESSION-ERROR session bus socket {} did not appear", sock);
                kill_and_wait(bus_pid);
                return 5;
            }
        }
        println!("SESSION-BUS-READY socket={}", sock);
    }
    if session.x11 {
        let rc = start_x11_session(session, &env, &display, -1, 1, 2);
        if bus_pid != 0 {
            kill_and_wait(bus_pid);
        }
        return rc;
    }

    // Child output goes to a file so a dynamic-loader error is recoverable
    // even when a compositor owns the console.  The session launcher's own
    // SESSION-* markers stay on the serial console.
    // Pass the console descriptors explicitly.  A native open(O_CREAT) log
    // file was not persisted by FFS2 in this path, and the child must not
    // silently lose its output; fd 1/2 are the session launcher's own.
    let out_fd: isize = 1;
    let err_fd: isize = 2;
    let log_fd: isize = -1;
    let stdin_fd: isize = -1;
    let close_stdin = |_fd: isize| {};

    let mut parent_pid = 0u32;
    let mut compositor_pid = 0u32;
    if !no_parent && !session.parent.is_empty() {
        // The parent compositor is the native host display server.  It must
        // come up before a nested compositor can connect.
        let mut penv = env.clone();
        for e in penv.iter_mut() {
            if e.starts_with("WAYLAND_DISPLAY=") {
                *e = "WAYLAND_DISPLAY=/run/wayland-0".to_string();
            }
        }
        let Some(pid) = spawn_component(
            "PARENT",
            &session.parent,
            &session.parent_abi,
            &penv,
            stdin_fd,
            out_fd,
            err_fd,
        ) else {
            if bus_pid != 0 { kill_and_wait(bus_pid); }
            close_stdin(stdin_fd);
            return 5;
        };
        parent_pid = pid;
        let sock = if session.parent_socket.is_empty() {
            "/run/wayland-0"
        } else {
            &session.parent_socket
        };
        if !wait_socket(sock, WAIT_MS) {
            println!("SESSION-ERROR parent socket {} did not appear", sock);
            kill_and_wait(parent_pid);
            if bus_pid != 0 { kill_and_wait(bus_pid); }
            close_stdin(stdin_fd);
            return 5;
        }
        println!("SESSION-PARENT-READY socket={}", sock);
    }

    if !no_compositor && !session.compositor.is_empty() {
        // A nested compositor connects to the parent display, not to the
        // socket it is about to create.  Hyprland creates its nested Wayland
        // socket under XDG_RUNTIME_DIR using the name we passed, so this
        // environment keeps the short socket directory; the *client*
        // below keeps the per-user directory.
        let mut cenv = env.clone();
        // A nested compositor derives its own files from XDG_RUNTIME_DIR
        // (Hyprland: $XDG_RUNTIME_DIR/hypr/<instance signature>/.socket.sock).
        // The signature is ~65 bytes and a sun_path is 108, so a per-login
        // directory like /tmp/ferrum-dm-session/run-11 overflows it.  Give
        // the compositor a short, compositor-owned directory (the same
        // /run/hypr the shipped descriptor declares) and keep the
        // freedesktop per-user directory for the clients.
        // "<dir>/hypr/<65-byte signature>/.socket.sock" must fit 108 bytes,
        // so the compositor directory is at most 24 characters.
        let compositor_runtime = if !hyprland || session.socket_dir.len() <= 24 {
            session.runtime_dir.clone()
        } else {
            "/run/hypr".to_string()
        };
        if !compositor_runtime.is_empty() {
            let _ = mkdir(compositor_runtime.as_bytes());
            let _ = chmod(compositor_runtime.as_bytes(), 0o700);
        }
        for e in cenv.iter_mut() {
            if !compositor_runtime.is_empty() && e.starts_with("XDG_RUNTIME_DIR=") {
                *e = {
                    let mut s = String::new();
                    s.push_str("XDG_RUNTIME_DIR=");
                    s.push_str(&compositor_runtime);
                    s
                };
            }
        }
        let parent_display = if !parent_display.is_empty() {
            parent_display.to_string()
        } else if !session.parent_socket.is_empty() {
            session.parent_socket.clone()
        } else {
            "/run/wayland-0".to_string()
        };
        for e in cenv.iter_mut() {
            if e.starts_with("WAYLAND_DISPLAY=") {
                *e = {
                    let mut s = String::new();
                    s.push_str("WAYLAND_DISPLAY=");
                    s.push_str(&parent_display);
                    s
                };
            }
        }
        // A previous session can leave the compositor's socket file behind.
        // `wait_socket` would then connect to a dead (or stale) listener and
        // the first client would fail; remove it before the new compositor
        // owns the name.
        if !session.compositor_socket.is_empty() {
            let _ = unlink(session.compositor_socket.as_bytes());
        }
        let Some(pid) = spawn_component(
            "COMPOSITOR",
            &session.compositor,
            &session.compositor_abi,
            &cenv,
            stdin_fd,
            out_fd,
            err_fd,
        ) else {
            if parent_pid != 0 {
                kill_and_wait(parent_pid);
            }
            if bus_pid != 0 { kill_and_wait(bus_pid); }
            close_stdin(stdin_fd);
            return 5;
        };
        compositor_pid = pid;
        let sock = if session.compositor_socket.is_empty() {
            "/run/weston-0"
        } else {
            &session.compositor_socket
        };
        if !wait_socket(sock, WAIT_MS) {
            println!("SESSION-ERROR compositor socket {} did not appear", sock);
            kill_and_wait(compositor_pid);
            if parent_pid != 0 {
                kill_and_wait(parent_pid);
            }
            if bus_pid != 0 { kill_and_wait(bus_pid); }
            close_stdin(stdin_fd);
            return 5;
        }
        println!("SESSION-COMPOSITOR-READY socket={}", sock);
    }

    // The client inherits the selected display: the nested compositor's
    // socket when one was started, otherwise the caller's display-manager
    // socket (--inherit-display).
    for e in env.iter_mut() {
        if e.starts_with("WAYLAND_DISPLAY=") {
            *e = {
                let mut s = String::new();
                s.push_str("WAYLAND_DISPLAY=");
                s.push_str(&display);
                s
            };
        }
    }
    let Some(client_pid) = spawn_component(
        "CLIENT",
        &session.exec,
        &session.abi,
        &env,
        stdin_fd,
        out_fd,
        err_fd,
    ) else {
        if compositor_pid != 0 {
            kill_and_wait(compositor_pid);
        }
        if parent_pid != 0 {
            kill_and_wait(parent_pid);
        }
        if bus_pid != 0 { kill_and_wait(bus_pid); }
        close_stdin(stdin_fd);
        return 5;
    };
    close_stdin(stdin_fd);
    if log_fd >= 0 {
        let _ = close(log_fd as usize);
    }
    let code = wait(client_pid);
    println!("SESSION-CLIENT-EXIT pid={} status={}", client_pid, code);
    if compositor_pid != 0 {
        kill_and_wait(compositor_pid);
    }
    if parent_pid != 0 {
        kill_and_wait(parent_pid);
    }
    if bus_pid != 0 {
        kill_and_wait(bus_pid);
    }
    println!("SESSION-DONE id={} status={}", session.id, code);
    if code == 0 { 0 } else { 5 }
}

fn find_session(sessions: &[Desktop], want: &str) -> Option<usize> {
    for (i, d) in sessions.iter().enumerate() {
        if d.id == want || d.name == want {
            return Some(i);
        }
        for n in d.desktop_names.split(';') {
            if !n.is_empty() && n == want {
                return Some(i);
            }
        }
    }
    None
}

fn usage() -> ! {
    println!("usage: session list [--dir DIR] [--all] [--json]");
    println!("       session show ID [--dir DIR]");
    println!("       session start ID [--dir DIR] [--dry-run] [--no-parent] [--no-compositor] [--inherit-display] [--parent-display PATH] [--runtime-dir DIR]");
    println!("       session selftest");
    exit(1)
}

fn arg_value<'a>(argc: usize, argv: *const *const u8, i: &mut usize) -> Option<String> {
    *i += 1;
    if *i >= argc {
        return None;
    }
    unsafe { argv_get(argc, argv, *i) }.map(bytes_to_string)
}

fn selftest() -> i32 {
    let sample = b"[Desktop Entry]\n\
Name=Sample Session\n\
Comment=A quoted Exec parser fixture\n\
Exec=\"/disk/bin/sample\" --flag \"two words\" %U %%\n\
Type=Application\n\
DesktopNames=Sample;Test;\n\
X-Ferrum-Abi=linux\n\
X-Ferrum-Compositor=/disk/bin/weston --socket=weston-0\n\
X-Ferrum-Compositor-Socket=/run/weston-0\n\
X-Ferrum-Wayland-Display=/run/weston-0\n";
    let d = parse_desktop("/tmp/sample.desktop", sample);
    let toks = exec_tokens(&d.exec);
    let want = ["/disk/bin/sample", "--flag", "two words", "%"];
    if d.name != "Sample Session" || d.id != "" || d.abi != "linux" || d.ty != "Application" {
        println!("SESSION-SELFTEST-FAIL fields");
        return 2;
    }
    if toks.len() != want.len() {
        println!("SESSION-SELFTEST-FAIL token-count={}", toks.len());
        return 2;
    }
    for (a, b) in toks.iter().zip(want.iter()) {
        if a != b {
            println!("SESSION-SELFTEST-FAIL token {} != {}", quote(a), quote(b));
            return 2;
        }
    }
    if d.compositor_socket != "/run/weston-0" || d.display != "/run/weston-0" {
        println!("SESSION-SELFTEST-FAIL extensions");
        return 2;
    }
    println!("SESSION-SELFTEST-OK tokens=4 parser=desktop-entry v1");
    0
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let Some(cmd) = (unsafe { argv_get(argc, argv, 1) }) else {
        usage();
    };
    let cmd = bytes_to_string(cmd);
    if cmd == "-h" || cmd == "--help" || cmd == "help" {
        usage();
    }
    if cmd == "selftest" {
        return selftest();
    }
    let mut dirs: Vec<String> = Vec::new();
    let mut all = false;
    let mut json = false;
    let mut verbose = false;
    let mut dry_run = false;
    let mut no_parent = false;
    let mut no_compositor = false;
    let mut inherit_display = false;
    let mut parent_display = String::new();
    let mut runtime_dir = String::new();
    let mut extra_env: Vec<String> = Vec::new();
    let mut positional: Option<String> = None;
    let mut i = 2usize;
    while i < argc {
        let a = match unsafe { argv_get(argc, argv, i) } {
            Some(v) => bytes_to_string(v),
            None => break,
        };
        match a.as_str() {
            "--dir" => {
                let Some(v) = arg_value(argc, argv, &mut i) else {
                    usage();
                };
                dirs.push(v);
            }
            "--all" => all = true,
            "--json" => json = true,
            "--verbose" | "-v" => verbose = true,
            "--dry-run" => dry_run = true,
            "--no-parent" => no_parent = true,
            "--no-compositor" => no_compositor = true,
            "--inherit-display" => inherit_display = true,
            "--parent-display" => {
                let Some(v) = arg_value(argc, argv, &mut i) else {
                    usage();
                };
                parent_display = v;
            }
            "--runtime-dir" => {
                let Some(v) = arg_value(argc, argv, &mut i) else {
                    usage();
                };
                runtime_dir = v;
            }
            "--env" => {
                let Some(v) = arg_value(argc, argv, &mut i) else {
                    usage();
                };
                extra_env.push(v);
            }
            _ if a.starts_with("--") => {
                println!("session: unknown option {}", a);
                return 1;
            }
            _ => {
                if positional.is_some() {
                    println!("session: unexpected argument {}", a);
                    return 1;
                }
                positional = Some(a);
            }
        }
        i += 1;
    }
    let sessions = load_sessions(&dirs);
    if cmd == "list" {
        if json {
            print_json(&sessions);
            return 0;
        }
        let mut shown = 0;
        for d in &sessions {
            if !all && (d.hidden || d.no_display) {
                continue;
            }
            print_session(d, verbose);
            shown += 1;
        }
        println!("SESSION-LIST count={} dirs={}", shown, if dirs.is_empty() { 4 } else { dirs.len() });
        return 0;
    }
    if cmd == "show" || cmd == "start" {
        let Some(want) = positional else {
            println!("session: {} requires a session ID", cmd);
            return 1;
        };
        let Some(idx) = find_session(&sessions, &want) else {
            println!("session: no session named {}", want);
            return 1;
        };
        let d = &sessions[idx];
        if cmd == "show" {
            print_session(d, true);
            println!("  EXEC-TOKENS {}", exec_tokens(&d.exec).join(" | "));
            return 0;
        }
        return start_session(d, dry_run, no_parent, no_compositor, inherit_display,
                             &parent_display, &runtime_dir, &extra_env);
    }
    println!("session: unknown command {}", cmd);
    usage()
}
