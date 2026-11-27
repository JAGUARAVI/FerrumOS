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
    eprintln!("  --tiling             opt-in master/stack tiling (default off)");
    eprintln!("  --tiling-gap N       background gap (default 8)");
    eprintln!("  --tiling-border N    compositor border (default 2)");
    eprintln!("  --tiling-top N       reserved top strip (default 48)");
    eprintln!("  --tiling-master N    master column percent (default 50)");
    std::process::exit(2);
}

fn main() {
    let mut socket_path = std::env::var("XDG_RUNTIME_DIR")
        .ok()
        .filter(|d| !d.is_empty())
        .map(|d| format!("{}/wayland-0", d))
        .unwrap_or_else(|| "/run/wayland-0".to_string());
    let mut width = 1024i32;
    let mut height = 768i32;
    let mut tiling = compositor::TilingConfig::default();
    let args: Vec<String> = std::env::args().collect();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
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

    let kms = match drm::Scanout::open() {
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
    };

    let (inputs, has_keyboard, has_pointer, has_touch) = input::probe();
    let mut server =
        compositor::Server::new(kms, width, height, inputs, has_keyboard, has_pointer, has_touch);
    server.set_tiling(tiling);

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
                20,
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
        if server.client_count() == 0 && false {
            // Keep serving; clients are expected to disconnect cleanly.
        }
    }
    unsafe {
        close(fd);
    }
}
