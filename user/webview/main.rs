// FerrumOS native webview: one embeddable native-ABI Wayland xdg_toplevel.
//
//   /bin/webview [--socket PATH] file:///disk/doc.html
//   FERRUM_WAYLAND=/run/wayland-0 /bin/webview http://10.0.2.2:8000/
//
// This is not a second browser engine.  It links the same in-tree modules as
// `/bin/browser` (HTML, DOM, CSS, layout, Boa, images, HTTP/TLS) and adds only
// the host component: one chrome-less view, input routing, the system text
// clipboard, a bounded JS<->native string bridge, history/back, an error page
// and clean shutdown.  There are no tabs, address bar, bookmarks or browser
// chrome here.
#![no_std]
#![no_main]
#![allow(static_mut_refs)]

extern crate alloc;
extern crate std;

#[path = "../browser/os.rs"]
mod os;
pub use os::*;

#[path = "../wayland/sys_native.rs"]
mod sys;
#[path = "../wayland/wire.rs"]
mod wire;

// The vendored Boa `std` shim owns the global allocator and panic handler;
// its allocator forwards to these FerrumOS native heap symbols.
mod rt {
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
#[path = "../browser/boajs.rs"]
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
#[path = "../browser/gzip.rs"]
mod gzip;
#[path = "../browser/image.rs"]
mod image;
#[path = "../browser/wayland.rs"]
mod wayland;
#[path = "view.rs"]
mod view;

static mut VIEW: view::Webview = view::Webview::new();

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let mut socket = crate::env_lookup(b"FERRUM_WAYLAND");
    let mut initial = [0u8; 512];
    let mut n = 0usize;
    let mut ca = [0u8; 256];
    let mut ca_len = 0usize;
    let mut i = 1usize;
    while i < argc {
        if let Some(arg) = unsafe { argv_get(argc, argv, i) } {
            if arg == b"--socket".as_slice() || arg == b"--wayland".as_slice() {
                if let Some(path) = unsafe { argv_get(argc, argv, i + 1) } {
                    socket = Some(unsafe {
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
    crate::write_all(1, b"webview: native engine (Boa 0.21.1, native ABI)\n");

    // A webview is a compositor component, not a framebuffer takeover.  There
    // is deliberately no fallback to the kernel console: without a Wayland
    // seat the host app must present its own error surface.
    let Some(path) = socket else {
        crate::write_all(2, b"webview: no Wayland socket (set FERRUM_WAYLAND or --socket)\n");
        return 2;
    };
    if !wayland::init_app(
        path,
        b"ferrum.webview",
        b"Ferrum Webview",
        b"webviewwl",
        b"WEBVIEW-WAYLAND-READY",
    ) {
        crate::write_all(2, b"webview: Wayland init failed\n");
        return 1;
    }
    crate::gui(true);

    if !crate::tls::init() {
        crate::write_all(1, b"webview: TLS platform hooks failed\n");
    }
    if ca_len > 0 && !crate::tls::load_ca(&ca[..ca_len]) {
        crate::write_all(1, b"webview: could not load --ca trust anchor\n");
    }

    let v = unsafe { &mut *core::ptr::addr_of_mut!(VIEW) };
    v.start(&initial[..n]);
    let code = v.run();
    wayland::shutdown();
    crate::gui(false);
    code
}
