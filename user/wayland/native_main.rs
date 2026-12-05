//! Native FerrumOS minimal Wayland `wl_shm` compositor.
//!
//! This is the A59 native-ABI build of the G6 `user/wayland/` core.  It uses
//! only `int 0x80`/native `syscall` (Task.abi == 0):
//!
//!   * `SYS_SOCKET` (33), `SYS_BIND` (69), `SYS_LISTEN` (70), `SYS_ACCEPT` (71)
//!     for the `/run/wayland-0` AF_UNIX listener;
//!   * `SYS_RECVMSG`/`SYS_SENDMSG` (73/72) with `SCM_RIGHTS` for wl_shm pools
//!     and the keyboard keymap descriptor;
//!   * `SYS_MMAP_FD` (75, MAP_SHARED) for received memfds and the DRM dumb
//!     buffer, `SYS_MUNMAP` (24) on teardown;
//!   * `SYS_OPEN` (8), `SYS_IOCTL` (58) and `SYS_READ` (2) on `/dev/dri/card0`
//!     and `/dev/input/event*`;
//!   * `SYS_POLL` (76) for the listener, clients and evdev descriptors.
//!
//! No Linux ABI, no libc, no libwayland, libdrm, libinput or libxkbcommon.
//! The wire protocol, xdg-shell state machine, shm validation and CPU
//! composite are the shared modules also used by the Linux-ABI build.
//!
//! Usage: wayland-native [--socket PATH] [--width N] [--height N] [--uid N] [--gid N]

#![no_std]
#![no_main]

extern crate alloc;

include!("../userlib.rs");

#[path = "native_alloc.rs"]
mod native_alloc;
#[path = "sys_native.rs"]
mod sys;

mod compositor;
mod drm;
mod input;
mod protocols;
mod wire;

#[macro_export]
macro_rules! logline {
    ($($arg:tt)*) => {{
        $crate::sys::log(::core::format_args!($($arg)*));
    }};
}

use core::ffi::c_int;

use crate::compositor::Server;

const DEFAULT_SOCKET: &[u8] = b"/run/wayland-0";
const MAX_SOCKET: usize = 107;

static mut DROP_CLIENTS: bool = false;

/// Display-manager logout hook: SIGUSR1 asks the compositor to disconnect
/// every client and repaint the background, without restarting the DRM
/// master.  A nested Linux session compositor can leave threads/surfaces
/// behind after the native session launcher's SIGKILL.
extern "C" fn on_drop_clients(_sig: i32) {
    unsafe {
        DROP_CLIENTS = true;
    }
}


fn usage() -> ! {
    println!("usage: wayland-native [--socket PATH] [--width N] [--height N]");
    println!("  --fb                 present through the firmware framebuffer even when card0 exists");
    println!("  --direct-scanout     zero-copy fullscreen dma-buf scanout, software cursor off");
    println!("  --tiling             opt-in master/stack tiling (default off)");
    println!("  --tiling-gap N       background gap (default 8)");
    println!("  --tiling-border N    compositor border (default 2)");
    println!("  --tiling-top N       reserved top strip (default 48)");
    println!("  --tiling-master N    master column percent (default 50)");
    println!("  --output WxH         add a synthetic companion output (multi-output)");
    println!("  --scale N            first output fractional scale in 1/120 units");
    println!("  --keymap us|de       seat layout (alternate needs /disk/share/xkb/de.xkb)");
    println!("  --no-pacing          present on every commit without the frame clock");
    crate::exit(2);
}

/// Borrow one NUL-terminated argv entry.
unsafe fn argv_bytes<'a>(argc: usize, argv: *const *const u8, i: usize) -> Option<&'a [u8]> {
    if i >= argc || argv.is_null() {
        return None;
    }
    let p = *argv.add(i);
    if p.is_null() {
        return None;
    }
    let mut n = 0usize;
    while n < 256 && *p.add(n) != 0 {
        n += 1;
    }
    Some(core::slice::from_raw_parts(p, n))
}

fn parse_i32(s: &[u8]) -> Option<i32> {
    if s.is_empty() {
        return None;
    }
    let mut v: i64 = 0;
    for &b in s {
        if !(b'0'..=b'9').contains(&b) {
            return None;
        }
        v = v * 10 + (b - b'0') as i64;
        if v > 1_000_000 {
            return None;
        }
    }
    Some(v as i32)
}

/// Session-launcher hand-off: present through the firmware framebuffer when
/// a GL guest needs QMP-capturable pixels (QEMU 8.2 egl-headless cannot
/// screendump a virtio-gpu-gl texture scanout).
fn env_flag(name: &[u8]) -> bool {
    let mut i = 0usize;
    while let Some(e) = env_get(i) {
        if let Some(v) = e.strip_prefix(name) {
            if v == b"=1" || v == b"=yes" || v == b"=true" {
                return true;
            }
        }
        i += 1;
    }
    false
}

fn path_str(p: &[u8], n: usize) -> &str {
    core::str::from_utf8(&p[..n]).unwrap_or("<non-utf8>")
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let mut path = [0u8; 108];
    let mut path_len = DEFAULT_SOCKET.len();
    path[..path_len].copy_from_slice(DEFAULT_SOCKET);
    let mut width = 1024i32;
    let mut height = 768i32;
    let mut force_fb = false;
    let mut direct_scanout = false;
    let mut tiling = compositor::TilingConfig::default();
    let mut extra_output: Option<(i32, i32)> = None;
    let mut output_scale120: u32 = 120;
    let mut keymap_layout: u8 = 0;
    let mut no_pacing = false;
    // Optional privilege drop for a compositor that only needs the evdev
    // nodes.  The display manager currently starts the DRM compositor as root
    // because devtmpfs DRM nodes are 0644; this flag is the path for a future
    // devtmpfs ACL/udev policy.  A normal `gui` invocation passes neither
    // flag.
    let mut drop_uid = u32::MAX;
    let mut drop_gid = u32::MAX;

    let mut i = 1usize;
    while i < argc {
        let Some(a) = (unsafe { argv_bytes(argc, argv, i) }) else {
            usage();
        };
        match a {
            b"--socket" => {
                i += 1;
                let Some(v) = (unsafe { argv_bytes(argc, argv, i) }) else {
                    usage();
                };
                if v.is_empty() || v.len() > MAX_SOCKET {
                    println!("wayland-native: socket path must be 1..107 bytes");
                    return 2;
                }
                path[..v.len()].copy_from_slice(v);
                path_len = v.len();
            }
            b"--width" => {
                i += 1;
                let Some(v) = (unsafe { argv_bytes(argc, argv, i) }) else {
                    usage();
                };
                width = parse_i32(v).unwrap_or(0);
            }
            b"--fb" => {
                force_fb = true;
            }
            b"--direct-scanout" => {
                direct_scanout = true;
            }
            b"--height" => {
                i += 1;
                let Some(v) = (unsafe { argv_bytes(argc, argv, i) }) else {
                    usage();
                };
                height = parse_i32(v).unwrap_or(0);
            }
            b"--tiling" => {
                tiling.enabled = true;
            }
            b"--uid" | b"--gid" => {
                let flag = a;
                i += 1;
                let Some(v) = (unsafe { argv_bytes(argc, argv, i) }) else {
                    usage();
                };
                let n = core::str::from_utf8(v).ok().and_then(|s| s.parse::<u32>().ok());
                let Some(n) = n else {
                    println!("wayland-native: invalid uid/gid");
                    return 2;
                };
                if flag == b"--uid" { drop_uid = n; } else { drop_gid = n; }
            }
            b"--tiling-gap" | b"--tiling-border" | b"--tiling-top" | b"--tiling-master" => {
                let flag = a;
                i += 1;
                let Some(v) = (unsafe { argv_bytes(argc, argv, i) }) else {
                    usage();
                };
                let n = parse_i32(v).unwrap_or(-1);
                if n < 0 {
                    println!("wayland-native: invalid tiling value");
                    return 2;
                }
                match flag {
                    b"--tiling-gap" => tiling.gap = n,
                    b"--tiling-border" => tiling.border = n,
                    b"--tiling-top" => tiling.top = n,
                    _ => tiling.master = n,
                }
            }
            b"--output" => {
                i += 1;
                let Some(v) = (unsafe { argv_bytes(argc, argv, i) }) else {
                    usage();
                };
                let (w, h) = match v.iter().position(|b| *b == b'x') {
                    Some(p) => (&v[..p], &v[p + 1..]),
                    None => (v, &b"768"[..]),
                };
                let w = parse_i32(w).unwrap_or(0);
                let h = parse_i32(h).unwrap_or(0);
                if w < 64 || h < 64 || w > 4096 || h > 4096 {
                    println!("wayland-native: invalid --output size");
                    return 2;
                }
                extra_output = Some((w, h));
            }
            b"--scale" => {
                i += 1;
                let Some(v) = (unsafe { argv_bytes(argc, argv, i) }) else {
                    usage();
                };
                let n = parse_i32(v).unwrap_or(0);
                if !(120..=480).contains(&n) {
                    println!("wayland-native: --scale must be 120..480");
                    return 2;
                }
                output_scale120 = n as u32;
            }
            b"--keymap" => {
                i += 1;
                let Some(v) = (unsafe { argv_bytes(argc, argv, i) }) else {
                    usage();
                };
                match v {
                    b"us" => keymap_layout = 0,
                    b"de" => keymap_layout = 1,
                    _ => {
                        println!("wayland-native: --keymap us|de");
                        return 2;
                    }
                }
            }
            b"--no-pacing" => no_pacing = true,
            b"-h" | b"--help" => usage(),
            _ => {
                println!("wayland-native: unknown argument");
                usage();
            }
        }
        i += 1;
    }
    if width < 64 || height < 64 || width > 4096 || height > 4096 {
        println!("wayland-native: invalid output size");
        return 2;
    }

    if drop_uid != u32::MAX && drop_uid != crate::getuid() {
        let gid = if drop_gid != u32::MAX { drop_gid } else { drop_uid };
        let mut req = crate::NativeCredV1::zeroed();
        req.flags = crate::CRED_SET_UID
            | crate::CRED_SET_GID
            | crate::CRED_SET_GROUPS
            | crate::CRED_SET_UMASK;
        req.uid = drop_uid;
        req.euid = drop_uid;
        req.suid = drop_uid;
        req.gid = gid;
        req.egid = gid;
        req.sgid = gid;
        req.umask = 0o022;
        req.ngroups = 0;
        let rc = crate::cred_set(&req, 0);
        logline!("WAYLAND-DROP uid={} gid={} rc={}", drop_uid, gid, rc);
        if rc != 0 {
            return 2;
        }
    }

    let force_fb = force_fb || env_flag(b"WAYLAND_FORCE_FB");
    let scanout = if force_fb {
        drm::Scanout::open_fb_preferred()
    } else {
        drm::Scanout::open()
    };
    let kms = match scanout {
        Ok((Some(k), kind)) => {
            width = k.width() as i32;
            height = k.height() as i32;
            if kind == "drm" {
                if force_fb {
                    logline!("WAYLAND-FB-FALLBACK scanout=drm reason=no-linear-framebuffer");
                }
                logline!(
                    "WAYLAND-DRM card0 mode={}x{} pitch={}",
                    k.width(),
                    k.height(),
                    k.pitch()
                );
                k.log_ids();
            } else {
                // Firmware framebuffer scanout: the display the text console
                // already uses.  Distinct from `WAYLAND-DRM`, so nobody can
                // mistake it for a KMS page-flip path.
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
    let mut server = Server::new(
        kms,
        width,
        height,
        inputs,
        has_keyboard,
        has_pointer,
        has_touch,
    );
    server.set_tiling(tiling);
    server.set_direct_scanout(direct_scanout);
    server.set_output_scale(output_scale120);
    if let Some((ow, oh)) = extra_output {
        server.add_synthetic_output(ow, oh, output_scale120);
    }
    server.set_frame_pacing(server.scanout_backend() == "drm" && !no_pacing);
    if keymap_layout == 1 {
        if let Ok(fd) = crate::sys::open(b"/disk/share/xkb/de.xkb", crate::sys::O_RDONLY | crate::sys::O_CLOEXEC) {
            let n = crate::sys::lseek(fd, 0, 2).unwrap_or(-1);
            if n > 0 && n < 1024 * 1024 {
                let _ = crate::sys::lseek(fd, 0, 0);
                server.set_keymap(fd, n as u32, 1);
            } else {
                crate::sys::close(fd);
                logline!("WAYLAND-KEYMAP-LAYOUT layout=de fallback=us reason=missing");
            }
        } else {
            logline!("WAYLAND-KEYMAP-LAYOUT layout=de fallback=us reason=missing");
        }
    }
    let _ = crate::signal(crate::SIGUSR1, on_drop_clients as *const () as usize);

    // Claim the display for the whole compositor lifetime.  `SYS_GUI` stops
    // the kernel console from painting into the framebuffer we draw into
    // (serial and the dmesg ring are unaffected), and it also routes input to
    // evdev instead of the shell line editor.  Set it before the first client
    // frame so no stray log line can land on the desktop.
    if server.scanout_backend() != "none" {
        let _ = crate::gui(true);
    }

    let listener = crate::socket(
        crate::AF_UNIX,
        crate::SOCK_STREAM | crate::SOCK_NONBLOCK | crate::SOCK_CLOEXEC,
        0,
    );
    if listener < 0 {
        logline!("WAYLAND-SOCKET-ERROR socket: errno {}", listener);
        return 1;
    }
    let listener = listener as usize;
    let sa = crate::SockAddrUn::path_name(&path[..path_len]);
    let r = crate::bind(listener, sa.as_bytes());
    if r < 0 {
        logline!("WAYLAND-BIND-ERROR socket={} errno={}", path_str(&path, path_len), r);
        let _ = crate::close(listener);
        return 3;
    }
    let r = crate::listen(listener, 8);
    if r < 0 {
        logline!("WAYLAND-LISTEN-ERROR errno={}", r);
        let _ = crate::close(listener);
        return 4;
    }
    logline!(
        "WAYLAND-READY socket={} mode={}x{} abi=native drm={} scanout={} keyboard={} pointer={} touch={}",
        path_str(&path, path_len),
        width,
        height,
        if server.has_drm() { 1 } else { 0 },
        server.scanout_backend(),
        has_keyboard as u8,
        has_pointer as u8,
        has_touch as u8
    );
    logline!(
        "WAYLAND-LIMITS clients={} objects={} shm={} message={}",
        compositor::MAX_CLIENTS,
        compositor::MAX_OBJECTS,
        compositor::MAX_SHM,
        wire::MAX_MESSAGE
    );

    let mut polled: alloc::vec::Vec<crate::PollFd> = alloc::vec::Vec::new();
    loop {
        if unsafe { DROP_CLIENTS } {
            unsafe {
                DROP_CLIENTS = false;
            }
            server.drop_all_clients();
        }

        polled.clear();
        polled.push(crate::PollFd::new(listener as i32, crate::POLLIN));
        for cfd in server.poll_fds() {
            polled.push(crate::PollFd::new(cfd, crate::POLLIN));
        }
        let n = crate::poll(&mut polled, server.poll_timeout_ms());
        if n < 0 {
            if n == crate::EINTR {
                continue;
            }
            logline!("WAYLAND-POLL-ERROR errno={}", n);
            break;
        }
        if polled[0].revents & crate::POLLIN != 0 {
            loop {
                let cfd = crate::accept(listener, 0, 0);
                if cfd < 0 {
                    break;
                }
                server.accept(cfd as c_int);
            }
        }
        for pfd in polled.iter().skip(1) {
            if pfd.revents & (crate::POLLERR | crate::POLLHUP | crate::POLLNVAL) != 0 {
                if let Some(ci) = server.client_slot_for_fd(pfd.fd) {
                    server.disconnect_fd(ci, "poll-hup");
                    continue;
                }
            }
            if pfd.revents & crate::POLLIN != 0 {
                if let Some(ci) = server.client_slot_for_fd(pfd.fd) {
                    server.read_client_fd(ci);
                }
            }
        }
        server.poll_inputs();
        server.process_commits();
        server.reap_dead();
    }
    let _ = crate::close(listener);
    server.log_frame_stats();
    let _ = crate::gui(false);
    0
}
