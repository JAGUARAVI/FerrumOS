// FerrumOS full-screen web browser.
//
//   /bin/browser [url]
//
// Framebuffer + backbuffer, PS/2 mouse/keyboard input, a from-scratch HTML
// parser / CSS cascade / block-inline layout engine, file://, HTTP and
// rustls-backed HTTPS transports, and a dark modern chrome.  Page scripts run
// in a compact in-tree ES5-subset JavaScript interpreter.
#![no_std]
#![no_main]
#![allow(static_mut_refs)]

extern crate alloc;

include!("../userlib.rs");

mod font {
    include!("../../kernel/src/font.rs");
}

#[path = "../browser/gfx.rs"]
mod gfx;
#[path = "../browser/util.rs"]
mod util;
#[path = "../browser/style.rs"]
mod style;
#[path = "../browser/dom.rs"]
mod dom;
#[path = "../browser/html.rs"]
mod html;
#[path = "../browser/css.rs"]
mod css;
#[path = "../browser/js.rs"]
mod js;
#[path = "../browser/layout.rs"]
mod layout;
#[path = "../browser/page.rs"]
mod page;
#[path = "../browser/hpack_tables.rs"]
mod hpack_tables;
#[path = "../browser/http2.rs"]
mod http2;
#[path = "../browser/net.rs"]
mod net;
#[path = "../browser/tls.rs"]
mod tls;
#[path = "../browser/fs.rs"]
mod fs;
#[path = "../browser/png.rs"]
mod png;
#[path = "../browser/image.rs"]
mod image;
#[path = "../browser/app.rs"]
mod app;

static mut BROWSER: app::Browser = app::Browser::new();

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    if !gfx::init() {
        println!("browser: no usable 32bpp framebuffer / backbuffer (need SYS_FB_INFO + SYS_FB_MAP + SYS_MMAP)");
        return -1;
    }

    crate::gui(true);

    // The DOM arena, JavaScript objects and rustls all allocate.  Use the
    // program break (the 32 MiB mmap window is already reserved for the
    // framebuffer and PNG arenas).  This is the native brk path.
    if !ferrum_heap::init(16 * 1024 * 1024) {
        crate::write_all(1, b"browser: native heap init failed (DOM/JS cannot start)\n");
        return -1;
    }
    if !crate::tls::init() {
        crate::write_all(1, b"browser: TLS platform hooks failed\n");
    }

    let mut initial = [0u8; 512];
    let mut n = 0usize;
    let mut ca = [0u8; 256];
    let mut ca_len = 0usize;
    let mut i = 1usize;
    while i < argc {
        if let Some(arg) = unsafe { argv_get(argc, argv, i) } {
            if arg == b"--ca".as_slice() {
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
    if ca_len > 0 && !crate::tls::load_ca(&ca[..ca_len]) {
        crate::write_all(1, b"browser: could not load --ca trust anchor\n");
    }

    let b = unsafe { &mut *core::ptr::addr_of_mut!(BROWSER) };
    b.start(&initial[..n]);
    let code = b.run();
    crate::gui(false);
    code
}
