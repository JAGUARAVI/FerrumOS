//! FerrumOS minimal Wayland `wl_shm` compositor core.
//!
//! This is the *Linux-ABI* frontend: a static Rust/glibc ELF used by
//! `make test-wayland` and `make test-libwayland` (the real
//! `libwayland-client` client is a Linux-ABI program).  The same
//! `compositor.rs`/`wire.rs`/`drm.rs`/`input.rs` core is also built as a
//! freestanding native-ABI ELF in `native_main.rs` (`make test-wayland-native`)
//! and uses only `int 0x80`/native syscalls there.  No Linux kernel or VM is
//! involved in either build.
//!
//! Usage:
//!   wayland [--socket PATH] [--width N] [--height N]

extern crate alloc;

#[path = "sys_linux.rs"]
mod sys;

mod compositor;
mod drm;
mod input;
mod protocols;
mod wire;

use std::os::raw::{c_int, c_void};

#[macro_export]
macro_rules! logline {
    ($($arg:tt)*) => {{
        use std::io::Write;
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, $($arg)*);
        let _ = out.flush();
    }};
}

const AF_UNIX: c_int = 1;
const SOCK_STREAM: c_int = 1;
const SOCK_NONBLOCK: c_int = 0o4000;
const SOCK_CLOEXEC: c_int = 0o2000000;
const POLLIN: i16 = 0x001;
const POLLERR: i16 = 0x008;
const POLLHUP: i16 = 0x010;
const POLLNVAL: i16 = 0x020;

#[repr(C)]
struct PollFd {
    fd: c_int,
    events: i16,
    revents: i16,
}

#[repr(C)]
struct SockaddrUn {
    family: u16,
    path: [u8; 108],
}

extern "C" {
    fn socket(domain: c_int, ty: c_int, protocol: c_int) -> c_int;
    fn bind(fd: c_int, addr: *const SockaddrUn, len: u32) -> c_int;
    fn listen(fd: c_int, backlog: c_int) -> c_int;
    fn accept4(fd: c_int, addr: *mut c_void, len: *mut u32, flags: c_int) -> c_int;
    fn close(fd: c_int) -> c_int;
    fn poll(fds: *mut PollFd, nfds: usize, timeout: c_int) -> c_int;
    fn __errno_location() -> *mut c_int;
}

fn errno() -> c_int {
    unsafe { *__errno_location() }
}

fn usage() -> ! {
    eprintln!("usage: wayland [--socket PATH] [--width N] [--height N]");
    eprintln!("  --headless           heap scanout for host protocol tests (no DRM)");
    eprintln!("  --fb                 present through the firmware framebuffer even when card0 exists");
    eprintln!("  --keyboard           advertise a keyboard even without evdev (host test)");
    eprintln!("  --dump PATH          with --headless, write the latest frame as PPM");
    eprintln!("  --direct-scanout     zero-copy fullscreen dma-buf scanout, software cursor off");
    eprintln!("  --tiling             opt-in master/stack tiling (default off)");
    eprintln!("  --tiling-gap N       background gap (default 8)");
    eprintln!("  --tiling-border N    compositor border (default 2)");
    eprintln!("  --tiling-top N       reserved top strip (default 48)");
    eprintln!("  --tiling-master N    master column percent (default 50)");
    eprintln!("  --output WxH         add a synthetic companion output (multi-output)");
    eprintln!("  --scale N            first output fractional scale in 1/120 units");
    eprintln!("  --keymap us|de       seat layout (alternate needs /disk/share/xkb/de.xkb)");
    eprintln!("  --no-pacing          present on every commit without the frame clock");
    std::process::exit(2);
}

fn dump_ppm(path: &str, pixels: &[u8], width: u32, height: u32, pitch: u32) {
    let mut out = Vec::with_capacity(15 + width as usize * height as usize * 3);
    out.extend_from_slice(format!("P6\n{} {}\n255\n", width, height).as_bytes());
    for y in 0..height as usize {
        let row = y * pitch as usize;
        for x in 0..width as usize {
            let off = row + x * 4;
            // XRGB8888 is little-endian: bytes are B, G, R, X.
            if off + 3 < pixels.len() {
                out.push(pixels[off + 2]);
                out.push(pixels[off + 1]);
                out.push(pixels[off]);
            }
        }
    }
    let tmp = format!("{}.tmp", path);
    if let Err(e) = std::fs::write(&tmp, out) {
        logline!("WAYLAND-DUMP-ERROR path={} error={}", path, e);
        return;
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        logline!("WAYLAND-DUMP-ERROR path={} error={}", path, e);
    }
}

fn main() {
    let mut socket_path = std::env::var("XDG_RUNTIME_DIR")
        .ok()
        .filter(|d| !d.is_empty())
        .map(|d| format!("{}/wayland-0", d))
        .unwrap_or_else(|| "/run/wayland-0".to_string());
    let mut width = 1024i32;
    let mut height = 768i32;
    let mut headless = false;
    let mut force_fb = false;
    let mut force_keyboard = false;
    let mut dump_path: Option<String> = None;
    let mut direct_scanout = false;
    let mut tiling = compositor::TilingConfig::default();
    let mut extra_output: Option<(i32, i32)> = None;
    let mut output_scale120: u32 = 120;
    let mut keymap_layout: u8 = 0;
    let mut no_pacing = false;
    let args: Vec<String> = std::env::args().collect();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--headless" => {
                headless = true;
            }
            "--fb" => {
                force_fb = true;
            }
            "--keyboard" => {
                force_keyboard = true;
            }
            "--direct-scanout" => {
                direct_scanout = true;
            }
            "--dump" => {
                i += 1;
                if i >= args.len() {
                    usage();
                }
                dump_path = Some(args[i].clone());
            }
            "--socket" => {
                i += 1;
                if i >= args.len() {
                    usage();
                }
                socket_path = args[i].clone();
            }
            "--width" => {
                i += 1;
                width = args.get(i).and_then(|v| v.parse().ok()).unwrap_or(0);
            }
            "--height" => {
                i += 1;
                height = args.get(i).and_then(|v| v.parse().ok()).unwrap_or(0);
            }
            "--tiling" => {
                tiling.enabled = true;
            }
            "--tiling-gap" | "--tiling-border" | "--tiling-top" | "--tiling-master" => {
                let flag = args[i].clone();
                i += 1;
                let n = args.get(i).and_then(|v| v.parse::<i32>().ok()).unwrap_or(-1);
                if n < 0 {
                    eprintln!("wayland: invalid tiling value");
                    std::process::exit(2);
                }
                match flag.as_str() {
                    "--tiling-gap" => tiling.gap = n,
                    "--tiling-border" => tiling.border = n,
                    "--tiling-top" => tiling.top = n,
                    _ => tiling.master = n,
                }
            }
            "--output" => {
                i += 1;
                if i >= args.len() {
                    usage();
                }
                let v = &args[i];
                let (w, h) = v.split_once('x').unwrap_or((v.as_str(), "768"));
                let w: i32 = w.parse().unwrap_or(0);
                let h: i32 = h.parse().unwrap_or(0);
                if w < 64 || h < 64 || w > 4096 || h > 4096 {
                    eprintln!("wayland: invalid --output size");
                    std::process::exit(2);
                }
                extra_output = Some((w, h));
            }
            "--scale" => {
                i += 1;
                let n: u32 = args.get(i).and_then(|v| v.parse().ok()).unwrap_or(0);
                if !(120..=480).contains(&n) {
                    eprintln!("wayland: --scale must be 120..480 (1/120 units)");
                    std::process::exit(2);
                }
                output_scale120 = n;
            }
            "--no-pacing" => no_pacing = true,
            "--keymap" => {
                i += 1;
                match args.get(i).map(|s| s.as_str()) {
                    Some("us") => keymap_layout = 0,
                    Some("de") => keymap_layout = 1,
                    _ => {
                        eprintln!("wayland: --keymap us|de");
                        std::process::exit(2);
                    }
                }
            }
            "-h" | "--help" => usage(),
            other => {
                eprintln!("wayland: unknown argument {}", other);
                usage();
            }
        }
        i += 1;
    }
    if width < 64 || height < 64 || width > 4096 || height > 4096 {
        eprintln!("wayland: invalid output size {}x{}", width, height);
        std::process::exit(2);
    }
    if socket_path.is_empty() || socket_path.as_bytes().len() > 107 {
        eprintln!("wayland: socket path must be 1..107 bytes");
        std::process::exit(2);
    }

    let kms = if headless {
        let k = drm::Scanout::open_memory(width as u32, height as u32);
        logline!("WAYLAND-MEMSCANOUT mode={}x{} pitch={}", k.width(), k.height(), k.pitch());
        Some(k)
    } else {
        let opened = if force_fb {
            drm::Scanout::open_firmware()
        } else {
            drm::Scanout::open()
        };
        match opened {
            Ok((Some(k), kind)) => {
                width = k.width() as i32;
                height = k.height() as i32;
                if kind == "drm" {
                    logline!(
                        "WAYLAND-DRM card0 mode={}x{} pitch={}",
                        k.width(),
                        k.height(),
                        k.pitch()
                    );
                    k.log_ids();
                } else {
                    logline!(
                        "WAYLAND-FBSCANOUT mode={}x{} pitch={} source=boot-framebuffer",
                        k.width(),
                        k.height(),
                        k.pitch()
                    );
                }
                Some(k)
            }
            Ok((None, _)) => {
                logline!("WAYLAND-NODRM /dev/dri/card0 missing; headless scanout");
                None
            }
            Err(e) => {
                logline!("WAYLAND-NODRM /dev/dri/card0 init failed: {}", e);
                None
            }
        }
    };

    let (inputs, mut has_keyboard, has_pointer, has_touch) = input::probe();
    if force_keyboard {
        has_keyboard = true;
        logline!("WAYLAND-KEYBOARD forced=1 (host protocol test)");
    }
    let mut server =
        compositor::Server::new(kms, width, height, inputs, has_keyboard, has_pointer, has_touch);
    server.set_tiling(tiling);
    server.set_direct_scanout(direct_scanout);
    server.set_output_scale(output_scale120);
    if let Some((ow, oh)) = extra_output {
        server.add_synthetic_output(ow, oh, output_scale120);
    }
    server.set_frame_pacing(server.scanout_backend() == "drm" && !no_pacing);
    if keymap_layout == 1 {
        // The alternate layout is only available when its compiled keymap is
        // staged; otherwise the fallback is the US keymap from Server::new.
        if let Ok(kfd) = std::fs::File::open("/disk/share/xkb/de.xkb") {
            use std::os::unix::io::IntoRawFd;
            let n = std::fs::metadata("/disk/share/xkb/de.xkb").map(|m| m.len() as u32).unwrap_or(0);
            if n > 0 && n < 1024 * 1024 {
                server.set_keymap(kfd.into_raw_fd(), n, 1);
            }
        } else {
            logline!("WAYLAND-KEYMAP-LAYOUT layout=de fallback=us reason=missing");
        }
    }
    let mut frame_stats_logged = false;

    let fd = unsafe {
        socket(
            AF_UNIX,
            SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC,
            0,
        )
    };
    if fd < 0 {
        logline!("WAYLAND-SOCKET-ERROR socket: errno {}", errno());
        std::process::exit(1);
    }
    let mut sa = SockaddrUn { family: AF_UNIX as u16, path: [0u8; 108] };
    let p = socket_path.as_bytes();
    sa.path[..p.len()].copy_from_slice(p);
    let len = (2 + p.len() + 1) as u32;
    if unsafe { bind(fd, &sa, len) } < 0 {
        let e = errno();
        logline!("WAYLAND-BIND-ERROR socket={} errno={}", socket_path, e);
        unsafe {
            close(fd);
        }
        std::process::exit(3);
    }
    if unsafe { listen(fd, 8) } < 0 {
        logline!("WAYLAND-LISTEN-ERROR errno={}", errno());
        unsafe {
            close(fd);
        }
        std::process::exit(4);
    }
    logline!(
        "WAYLAND-READY socket={} mode={}x{} drm={} scanout={} keyboard={} pointer={} touch={}",
        socket_path,
        width,
        height,
        if server.has_drm() { 1 } else { 0 },
        server.scanout_backend(),
        has_keyboard as u8,
        has_pointer as u8,
        has_touch as u8
    );
    logline!("WAYLAND-LIMITS clients={} objects={} shm={} message={}", compositor::MAX_CLIENTS, compositor::MAX_OBJECTS, compositor::MAX_SHM, wire::MAX_MESSAGE);

    let mut polled: Vec<PollFd> = Vec::new();
    let mut last_dump = u64::MAX;
    loop {
        polled.clear();
        polled.push(PollFd { fd, events: POLLIN, revents: 0 });
        for cfd in server.poll_fds() {
            polled.push(PollFd { fd: cfd, events: POLLIN, revents: 0 });
        }
        let n = unsafe {
            poll(
                polled.as_mut_ptr(),
                polled.len(),
                server.poll_timeout_c(),
            )
        };
        if n < 0 {
            let e = errno();
            if e == 4 {
                continue; // EINTR
            }
            logline!("WAYLAND-POLL-ERROR errno={}", e);
            break;
        }
        if polled[0].revents & POLLIN != 0 {
            loop {
                let cfd = unsafe { accept4(fd, std::ptr::null_mut(), std::ptr::null_mut(), SOCK_NONBLOCK | SOCK_CLOEXEC) };
                if cfd < 0 {
                    break;
                }
                server.accept(cfd);
            }
        }
        for pfd in polled.iter().skip(1) {
            if pfd.revents & (POLLERR | POLLHUP | POLLNVAL) != 0 {
                if let Some(ci) = server.client_slot_for_fd(pfd.fd) {
                    server.disconnect_fd(ci, "poll-hup");
                    continue;
                }
            }
            if pfd.revents & POLLIN != 0 {
                if let Some(ci) = server.client_slot_for_fd(pfd.fd) {
                    server.read_client_fd(ci);
                }
            }
        }
        server.poll_inputs();
        server.process_commits();
        server.reap_dead();
        if let Some(path) = dump_path.as_deref() {
            let n = server.present_count();
            if n != last_dump {
                last_dump = n;
                if let Some((pixels, w, h, pitch)) = server.scanout_image() {
                    dump_ppm(path, pixels, w, h, pitch);
                }
            }
        }
        if server.client_count() == 0 && false {
            // Keep serving; clients are expected to disconnect cleanly.
        }
    }
    server.log_frame_stats();
    let _ = frame_stats_logged;
    unsafe {
        close(fd);
    }
}
