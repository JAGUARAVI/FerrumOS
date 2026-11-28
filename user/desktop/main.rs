//! `ferrum-desktop`: the native FerrumOS desktop shell.
//!
//! It is a single freestanding native-ABI ELF (`no_std` + `alloc`, only the
//! FerrumOS native syscall table, no libc and no Linux ABI).  It connects to
//! `/run/wayland-0` as an ordinary Wayland client and owns only shm buffers
//! and xdg toplevels; it never touches DRM or the kernel framebuffer.
//!
//! Usage:
//!   ferrum-desktop [--socket PATH] [--self-test]

#![no_std]
#![no_main]

extern crate alloc;

include!("../userlib.rs");
include!("../settings_core.rs");

#[path = "../wayland/native_alloc.rs"]
mod native_alloc;
#[path = "../wayland/sys_native.rs"]
mod sys;
#[path = "../wayland/wire.rs"]
mod wire;

mod font {
    // Spleen 8x16 CP437 table (BSD-2-Clause), the same in-tree font embedded
    // by the kernel console and user/browser.  No font is fetched at build
    // time; scalable GTK/Firefox fonts live in system/fonts.
    include!("../../kernel/src/font.rs");
}

mod shell;
mod settings;
mod term;
mod theme;
mod toolkit;
mod ui;
mod widgets;

/// Atomically formatted log line (one `write` syscall) for reliable serial
/// markers shared with the compositor.
#[macro_export]
macro_rules! dlog {
    ($($arg:tt)*) => {{
        let s = alloc::format!("{}\n", format_args!($($arg)*));
        let _ = crate::write_all(1, s.as_bytes());
    }};
}

const DEFAULT_SOCKET: &[u8] = b"/run/wayland-0";
const MAX_SOCKET: usize = 107;

fn usage() -> ! {
    println!("usage: ferrum-desktop [--socket PATH] [--self-test]");
    crate::exit(2);
}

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

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let mut path = [0u8; 108];
    let mut path_len = DEFAULT_SOCKET.len();
    path[..path_len].copy_from_slice(DEFAULT_SOCKET);
    // A display manager sets WAYLAND_DISPLAY for the session.  Honour it so
    // the same binary works under /run/wayland-0, the DM's greeter socket, or
    // a nested compositor without a --socket argument in the .desktop file.
    if let Some(v) = env_lookup(b"WAYLAND_DISPLAY") {
        if !v.is_empty() && v.len() <= MAX_SOCKET {
            path = [0u8; 108];
            path[..v.len()].copy_from_slice(v);
            path_len = v.len();
        }
    }
    let mut self_test = false;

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
                    println!("ferrum-desktop: socket path must be 1..107 bytes");
                    return 2;
                }
                path = [0u8; 108];
                path[..v.len()].copy_from_slice(v);
                path_len = v.len();
            }
            b"--self-test" => self_test = true,
            b"-h" | b"--help" => usage(),
            _ => {
                println!("ferrum-desktop: unknown argument");
                usage();
            }
        }
        i += 1;
    }

    // A desktop owns the keyboard.  SYS_GUI only suppresses the kernel
    // console input path (`sched::gui_active`), so Ctrl+C/Ctrl+V reach the
    // compositor's evdev client instead of being interpreted by the shell
    // line editor or signalling the foreground job.  It does not map a
    // framebuffer or switch the pixel path.
    let _ = crate::gui(true);
    let rc = shell::run(&path[..path_len], self_test);
    let _ = crate::gui(false);
    rc
}
