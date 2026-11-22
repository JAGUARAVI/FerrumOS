// FerrumOS full-screen web browser.
//
//   /bin/browser [url]
//
// Framebuffer + backbuffer, PS/2 mouse/keyboard input, a from-scratch HTML
// parser / CSS cascade / block-inline layout engine, file:// and plain HTTP
// transports, and a dark modern chrome.  No TLS; page scripts run in a
// compact in-tree ES5-subset JavaScript interpreter.
#![no_std]
#![no_main]
#![allow(static_mut_refs)]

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
#[path = "../browser/net.rs"]
mod net;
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

    let mut initial = [0u8; 512];
    let mut n = 0usize;
    if argc > 1 {
        if let Some(s) = unsafe { argv_get(argc, argv, 1) } {
            n = s.len().min(511);
            initial[..n].copy_from_slice(&s[..n]);
        }
    }

    let b = unsafe { &mut *core::ptr::addr_of_mut!(BROWSER) };
    b.start(&initial[..n]);
    let code = b.run();
    crate::gui(false);
    code
}
