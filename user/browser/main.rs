// FerrumOS full-screen web browser and native Wayland browser toplevel.
//
//   /bin/browser [url]
//   FERRUM_WAYLAND=/run/wayland-0 /bin/browser [url]
//
// The framebuffer path keeps the original PS/2/framebuffer UI.  With
// FERRUM_WAYLAND set, the same engine is an ordinary native-ABI xdg_toplevel
// on the in-tree wl_shm compositor; the kernel console/framebuffer is not the
// UI.  Page scripts run in the vendored no_std Boa engine.
#![no_std]
#![no_main]
#![allow(static_mut_refs)]

extern crate alloc;
extern crate std;

mod os;
pub use os::*;

#[path = "../wayland/sys_native.rs"]
mod sys;
#[path = "../wayland/wire.rs"]
mod wire;

// The vendored Boa `std` shim owns the global allocator and panic handler;
// its allocator forwards to these FerrumOS native heap symbols.
mod rt {
    // The Boa heap calls this for each 1 MiB growth chunk.  Use the program
    // break, not the 32 MiB anonymous-mmap window: page images, the
    // framebuffer backbuffer and Wayland shm buffers need that window.
    static mut BASE: usize = 0;
    static mut NEXT: usize = 0;
    static mut END: usize = 0;

    pub fn mmap(len: usize, _prot: u32) -> isize {
        unsafe {
            if BASE == 0 {
                let cur = crate::brk(0);
                if cur < 0 {
                    return -1;
                }
                let start = ((cur as usize) + 4095) & !4095;
                // USER_HEAP_LIMIT leaves the 2 MiB user stack untouched:
                // USER_BASE + 30 MiB - 2 MiB - 4 KiB.
                const HEAP_LIMIT: usize = 0x0000_0100_0000_0000 + 0x01BF_F000;
                let end = (start + 24 * 1024 * 1024).min(HEAP_LIMIT & !4095);
                if end <= start + 4096 {
                    return crate::mmap(len, _prot);
                }
                let got = crate::brk(end);
                if got < 0 || (got as usize) < end {
                    return crate::mmap(len, _prot);
                }
                BASE = start;
                NEXT = start;
                END = end;
            }
            let addr = (NEXT + 15) & !15;
            if addr.checked_add(len).map(|e| e > END).unwrap_or(true) {
                return crate::mmap(len, _prot);
            }
            NEXT = addr + len;
            addr as isize
        }
    }
}
#[path = "../js/heap.rs"]
mod heap;

mod font {
    include!("../../kernel/src/font.rs");
}

#[path = "gfx.rs"]
mod gfx;
#[path = "util.rs"]
mod util;
#[path = "style.rs"]
mod style;
#[path = "dom.rs"]
mod dom;
#[path = "html.rs"]
mod html;
#[path = "css.rs"]
mod css;
#[path = "boajs.rs"]
mod js;
#[path = "layout.rs"]
mod layout;
#[path = "page.rs"]
mod page;
#[path = "hpack_tables.rs"]
mod hpack_tables;
#[path = "http2.rs"]
mod http2;
#[path = "net.rs"]
mod net;
#[path = "tls.rs"]
mod tls;
#[path = "fs.rs"]
mod fs;
#[path = "png.rs"]
mod png;
#[path = "gzip.rs"]
mod gzip;
#[path = "image.rs"]
mod image;
#[path = "wayland.rs"]
mod wayland;
#[path = "app.rs"]
mod app;

static mut BROWSER: app::Browser = app::Browser::new();

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let mut wayland_socket = crate::env_lookup(b"FERRUM_WAYLAND");
    let mut initial = [0u8; 512];
    let mut n = 0usize;
    let mut ca = [0u8; 256];
    let mut ca_len = 0usize;
    let mut i = 1usize;
    while i < argc {
        if let Some(arg) = unsafe { argv_get(argc, argv, i) } {
            if arg == b"--wayland".as_slice() {
                if let Some(path) = unsafe { argv_get(argc, argv, i + 1) } {
                    // Keep the slice alive for the whole user_main body.
                    wayland_socket = Some(unsafe {
                        core::slice::from_raw_parts(path.as_ptr(), path.len())
                    });
                    i += 2;
                    continue;
                }
            } else if arg == b"--ca".as_slice() {
                if let Some(path) = unsafe { argv_get(argc, argv, i + 1) } {
                    ca_len = path.len().min(ca.len() - 1);
                    ca[..ca_len].copy_from_slice(&path[..ca_len]);
                    i += 2;
                    continue;
                }
            } else if n == 0 {
                n = arg.len().min(511);
                initial[..n].copy_from_slice(&arg[..n]);
            }
        }
        i += 1;
    }

    js::platform_init();
    crate::write_all(1, b"browser: Boa 0.21.1 page JavaScript (native ABI)\n");

    let wayland = wayland_socket.is_some();
    if wayland {
        let path = wayland_socket.unwrap();
        if !wayland::init(path) {
            crate::write_all(2, b"browser: Wayland init failed (FERRUM_WAYLAND)\n");
            return -1;
        }
        crate::gui(true);
    } else if !gfx::init() {
        println!("browser: no usable 32bpp framebuffer / backbuffer (need SYS_FB_INFO + SYS_FB_MAP + SYS_MMAP)");
        return -1;
    } else {
        crate::gui(true);
    }

    if !crate::tls::init() {
        crate::write_all(1, b"browser: TLS platform hooks failed\n");
    }

    if ca_len > 0 && !crate::tls::load_ca(&ca[..ca_len]) {
        crate::write_all(1, b"browser: could not load --ca trust anchor\n");
    }

    let b = unsafe { &mut *core::ptr::addr_of_mut!(BROWSER) };
    b.start(&initial[..n]);
    let code = b.run();
    if wayland {
        wayland::shutdown();
    }
    crate::gui(false);
    code
}