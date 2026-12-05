// The browser application: state, navigation, chrome, input and rendering.

use alloc::string::{String, ToString};

use crate::dom::{self, Dom};
use crate::gfx;
use crate::html::{self, Node, NONE};
use crate::image;
use crate::js;
use crate::layout::{self, Cmd, C_IMG, C_OUTLINE, C_ROUND_OUTLINE, C_TEXT, F_BOLD,
                    F_ITALIC, F_LOWER, F_STRIKE, F_UNDERLINE, F_UPPER};
use crate::page;
use crate::util::{eq_ci, starts_with, trim, Buf};

// The shipping `/bin/browser` links the native Wayland backend and the Boa
// page interpreter.  Keep one app state machine so an optional compact build
// (`ferrum_boa_host` off) still compiles the compositor calls behind a no-op.
#[cfg(ferrum_boa_host)]
use crate::wayland;
#[cfg(not(ferrum_boa_host))]
mod wayland {
    pub fn active() -> bool { false }
    pub fn present_blocked() -> bool { false }
    pub fn poll(_out: &mut [crate::InputEvent], _timeout_ms: u64) -> isize { 0 }
    pub fn close_requested() -> bool { false }
    pub fn take_resized() -> Option<(i32, i32)> { None }
    pub fn pump_resize() -> Option<(i32, i32)> { None }
    pub fn begin_frame() -> bool { false }
    pub fn frame_needs_full() -> bool { false }
    pub fn present(_dmg: crate::gfx::Damage) {}
    pub fn set_title(_text: &[u8]) {}
}

const HTML_CAP: usize = 1_200_000;
const TEXT_CAP: usize = 512_000;
const ATTR_CAP: usize = 512_000;
const NODE_CAP: usize = 8192;
const HISTORY_MAX: usize = 24;

static mut HTML_BUF: [u8; HTML_CAP] = [0; HTML_CAP];
static mut TEXT_BUF: [u8; TEXT_CAP] = [0; TEXT_CAP];
static mut ATTR_BUF: [u8; ATTR_CAP] = [0; ATTR_CAP];
static mut NODES: [Node; NODE_CAP] = [Node::empty(); NODE_CAP];

fn bulk() -> &'static mut [u8] {
    unsafe { &mut *core::ptr::addr_of_mut!(HTML_BUF) }
}
fn texts() -> &'static [u8] {
    unsafe { &*core::ptr::addr_of!(TEXT_BUF) }
}
fn texts_mut() -> &'static mut [u8] {
    unsafe { &mut *core::ptr::addr_of_mut!(TEXT_BUF) }
}
fn attrs() -> &'static [u8] {
    unsafe { &*core::ptr::addr_of!(ATTR_BUF) }
}
fn attrs_mut() -> &'static mut [u8] {
    unsafe { &mut *core::ptr::addr_of_mut!(ATTR_BUF) }
}
fn nodes_mut() -> &'static mut [Node; NODE_CAP] {
    unsafe { &mut *core::ptr::addr_of_mut!(NODES) }
}
fn nodes_ref() -> &'static [Node; NODE_CAP] {
    unsafe { &*core::ptr::addr_of!(NODES) }
}

pub const TOOLBAR_H: i32 = 46;
pub const PAGEBAR_H: i32 = 26;
pub const STATUS_H: i32 = 26;

const C_BG: u32 = 0x0a0d13;
const C_TOOL_TOP: u32 = 0x171e2a;
const C_TOOL_BOT: u32 = 0x10151e;
const C_LINE: u32 = 0x252e3d;
const C_PAGEBAR: u32 = 0x0b1019;
const C_INK: u32 = 0xdbe4f0;
const C_MUTED: u32 = 0x8b98ad;
const C_FAINT: u32 = 0x626f84;
const C_AMBER: u32 = 0xe8a33d;
const C_AMBER_HI: u32 = 0xf7c46b;
const C_BLUE: u32 = 0x5aa9e6;
const C_GREEN: u32 = 0x7ec699;
const C_RED: u32 = 0xe0685f;
const C_FIELD: u32 = 0x0b0f16;
const C_FIELD_FOCUS: u32 = 0x0e141e;
const C_HOVER: u32 = 0x202a3a;

/// The native Wayland backend emits input kind 4 for wheel/axis deltas; the
/// kernel SYS_INPUT ABI has no scroll event.  Keep the value local so the
/// compact framebuffer build does not depend on the Boa shim's constants.
const EV_SCROLL_KIND: u8 = 4;

#[derive(Clone, Copy)]
struct Hist {
    url: [u8; 512],
    len: u16,
    scroll: i32,
}

impl Hist {
    const fn new() -> Self {
        Hist {
            url: [0; 512],
            len: 0,
            scroll: 0,
        }
    }
}

pub struct Browser {
    cx: i32,
    cy: i32,
    last_buttons: u8,
    dragging_scroll: bool,
    drag_off: i32,

    url: [u8; 512],
    url_len: usize,
    url_caret: usize,
    url_focus: bool,
    url_selected: bool,

    current: [u8; 512],
    current_len: usize,
    title: [u8; 128],
    title_len: usize,
    status: [u8; 200],
    status_len: usize,

    hist: [Hist; HISTORY_MAX],
    hist_n: usize,
    hist_pos: usize,

    scroll: i32,
    max_scroll: i32,
    page_h: i32,
    page_nodes: usize,
    page_body: u16,
    page_bytes: usize,
    page_kind: u8, // 0 about, 1 file, 2 http, 3 error
    http_status: u16,
    error: bool,
    tls: bool,
    https: bool,
    tls_version: u8,
    proto: u8, // net::PROTO_*: HTTP application protocol of the last page
    tls_msg: [u8; 200],
    tls_msg_len: usize,
    load_ms: u64,
    js_scripts: usize,
    js_writes: usize,
    js_mutations: usize,
    js_errors: usize,
    title_from_js: bool,

    dom: Option<Dom>,
    focused_input: u32,

    hover_btn: u8,
    hover_link: u16,
    clock: [u8; 12],
    clock_len: usize,
    last_clock: u64,
    last_blink: u64,

    /// Last cursor position that was presented, for damage tracking.
    presented_cx: i32,
    presented_cy: i32,
    /// Non-full damage accumulated between frames (cursor, clock, caret).
    partial: gfx::Damage,

    dirty: bool,
    pub quit: bool,
}

/// Set by the console-write hook; read and cleared by the frame loop.
static mut CONSOLE_DAMAGED: bool = false;
/// Set once the first composed frame has reached the front buffer.
static mut FRAME_PRESENTED: bool = false;

/// Called from `os::write` after every console diagnostic.  The kernel text
/// console paints (and scrolls) the whole framebuffer for each line, so a
/// full-screen GUI program would otherwise leave its page buried under the
/// log.  Once a frame has been presented the composed page lives in the
/// backbuffer, so restoring it is one bounded blit; before that, the loop
/// paints normally.
fn mark_console_damaged() {
    unsafe {
        CONSOLE_DAMAGED = true;
        // Only the direct framebuffer path can restore itself here: the
        // backbuffer holds the last composed scene and the console write did
        // not change any browser state.  The Wayland path must not touch the
        // shm front buffer outside a frame; it redraws on the next poll.
        if FRAME_PRESENTED && !wayland::active() && gfx::ready() {
            gfx::blit_rect(gfx::Damage::full());
        }
    }
}

impl Browser {
    pub const fn new() -> Self {
        Browser {
            cx: 0,
            cy: 0,
            last_buttons: 0,
            dragging_scroll: false,
            drag_off: 0,
            url: [0; 512],
            url_len: 0,
            url_caret: 0,
            url_focus: false,
            url_selected: false,
            current: [0; 512],
            current_len: 0,
            title: [0; 128],
            title_len: 0,
            status: [0; 200],
            status_len: 0,
            hist: [Hist::new(); HISTORY_MAX],
            hist_n: 0,
            hist_pos: 0,
            scroll: 0,
            max_scroll: 0,
            page_h: 0,
            page_nodes: 0,
            page_body: 0,
            page_bytes: 0,
            page_kind: 0,
            http_status: 0,
            error: false,
            tls: false,
            https: false,
            tls_version: 0,
            proto: 0,
            tls_msg: [0; 200],
            tls_msg_len: 0,
            load_ms: 0,
            js_scripts: 0,
            js_writes: 0,
            js_mutations: 0,
            js_errors: 0,
            title_from_js: false,
            dom: None,
            focused_input: u32::MAX,
            hover_btn: 0,
            hover_link: 0,
            clock: [0; 12],
            clock_len: 0,
            last_clock: 0,
            last_blink: 0,
            presented_cx: -1000,
            presented_cy: -1000,
            partial: gfx::Damage::NONE,
            dirty: true,
            quit: false,
        }
    }

    pub fn start(&mut self, initial: &[u8]) {
        let sw = gfx::width();
        let sh = gfx::height();
        self.cx = sw / 2;
        self.cy = sh / 2;
        self.dom = Some(Dom::new());
        self.tick_clock(true);
        // Any console write paints text over the framebuffer.  In a
        // full-screen run that destroys the page, so the frame loop re-blits
        // its backbuffer after diagnostics.  The hook only sets a flag; the
        // repaint happens in `run()` where the whole scene can be composed.
        crate::set_write_hook(mark_console_damaged);
        let url: &[u8] = if initial.is_empty() { b"about:ferrum" } else { initial };
        self.navigate(url, true);
        self.log_geometry();
        self.dirty = true;
    }

    /// A compositor configure changed the logical window size.  The gfx
    /// backbuffer already covers the maximum output size; relayout reflows
    /// the page into the new viewport.
    pub fn on_resize(&mut self, w: i32, h: i32) {
        // The compositor buffer is already the new size and the backbuffer is
        // allocated for the output maximum, but gfx still has the old logical
        // width/height.  Without this the frame is composed at the old size
        // and the newly exposed columns/rows stay uninitialised.
        if !gfx::resize_logical(w, h) {
            return;
        }
        if self.dom.is_some() {
            self.relayout();
        }
        self.cx = self.cx.clamp(0, gfx::width().saturating_sub(1));
        self.cy = self.cy.clamp(0, gfx::height().saturating_sub(1));
        self.scroll = self.scroll.clamp(0, self.max_scroll.max(0));
        self.dirty = true;
    }

    pub fn run(&mut self) -> i32 {
        let mut events = [crate::InputEvent {
            kind: 0,
            code: 0,
            scancode: 0,
            pressed: 0,
            buttons: 0,
            _pad: 0,
            dx: 0,
            dy: 0,
        }; 48];
        loop {
            // Sleep until the next visual deadline (clock second, caret blink,
            // JS timer) instead of a fixed 40 ms poll.  Input arrivals wake
            // the syscall immediately, so this changes idle cost and timer
            // latency, not pointer latency.  A pending frame is drained and
            // drawn first: under TCG the 500 ms idle wait can stretch well
            // past its deadline, and the first paint must not wait for it.
            let console_damaged = unsafe { CONSOLE_DAMAGED };
            if console_damaged {
                unsafe { CONSOLE_DAMAGED = false };
            }
            let frame_due = self.dirty
                || console_damaged
                || !self.partial.is_empty()
                || self.cx != self.presented_cx
                || self.cy != self.presented_cy;
            let mut wait = if frame_due { 0 } else { self.next_wait_ms() };
            if wayland::active() && wayland::present_blocked() {
                wait = wait.min(2);
            }
            let n = if wayland::active() {
                wayland::poll(&mut events, wait)
            } else {
                crate::input(&mut events, wait)
            };
            let mut dmg = gfx::Damage::NONE;
            if n > 0 {
                for ev in events.iter().take(n as usize) {
                    self.handle(ev);
                }
            }
            if wayland::close_requested() {
                self.quit = true;
            }
            if let Some((w, h)) = wayland::pump_resize() {
                self.on_resize(w, h);
            }
            if self.quit {
                return 0;
            }
            dmg = dmg.union(self.tick_clock(false));
            if let Some(dom) = self.dom.as_mut() {
                let _ = js::tick(dom, crate::uptime());
            }
            if js::take_dirty() {
                self.relayout();
            }
            if self.dirty || console_damaged {
                dmg = gfx::Damage::full();
                self.dirty = false;
                self.partial = gfx::Damage::NONE;
            } else {
                dmg = dmg.union(self.partial);
                self.partial = gfx::Damage::NONE;
                let moved = self.cx != self.presented_cx || self.cy != self.presented_cy;
                if moved {
                    // Redraw the old cursor cell from the scene and paint the
                    // new one; both rectangles must reach the front buffer.
                    self.cursor_rect(self.presented_cx, self.presented_cy, &mut dmg);
                    self.cursor_rect(self.cx, self.cy, &mut dmg);
                }
            }
            if !dmg.is_empty() {
                if wayland::active() {
                    if wayland::begin_frame() {
                        if wayland::frame_needs_full() {
                            dmg = gfx::Damage::full();
                        }
                        self.draw(dmg);
                        wayland::present(dmg);
                        unsafe { FRAME_PRESENTED = true };
                    } else {
                        // Both shm buffers are still owned by the compositor.
                        // Keep the scene dirty and retry after its release.
                        self.dirty = true;
                    }
                } else {
                    self.draw(dmg);
                    unsafe { FRAME_PRESENTED = true };
                }
            }
            self.presented_cx = self.cx;
            self.presented_cy = self.cy;
        }
    }

    fn cursor_rect(&self, x: i32, y: i32, d: &mut gfx::Damage) {
        // The cursor sprite is 12x19; one pixel of slack covers the outline.
        d.add(x - 1, y - 1, 14, 21);
    }

    /// Milliseconds until the next thing this loop must do.  Input always
    /// interrupts the wait early; this only bounds idle wakeups.
    fn next_wait_ms(&self) -> u64 {
        let now = crate::uptime();
        let mut wait = 1000u64;
        // The status clock refreshes its text on a 500 ms check.
        let since = now.saturating_sub(self.last_clock);
        wait = wait.min(500 - since.min(500));
        // The URL caret blinks at 2 Hz while the field is focused.
        if self.url_focus && !self.url_selected {
            let phase = now % 500;
            wait = wait.min(500 - phase);
        }
        if let Some(due) = js::next_due() {
            wait = wait.min(due.saturating_sub(now));
        }
        wait.max(1)
    }

    // -----------------------------------------------------------------------
    // navigation
    // -----------------------------------------------------------------------

    fn navigate(&mut self, input: &[u8], push: bool) {
        let mut norm = Buf::<512>::new();
        if !normalize_url(input, &mut norm) {
            self.page_kind = 3;
            self.error = true;
            self.set_status(b"URL is too long or empty");
            self.set_url_display(b"about:ferrum");
            self.dirty = true;
            return;
        }
        if push {
            if self.hist_n > 0 {
                self.hist[self.hist_pos].scroll = self.scroll;
            }
            if self.hist_n == 0 {
                self.hist_pos = 0;
                self.hist_n = 1;
            } else if self.hist_pos + 1 < HISTORY_MAX {
                self.hist_pos += 1;
                self.hist_n = self.hist_pos + 1;
            } else {
                let mut i = 1;
                while i < HISTORY_MAX {
                    self.hist[i - 1] = self.hist[i];
                    i += 1;
                }
                self.hist_pos = HISTORY_MAX - 1;
                self.hist_n = HISTORY_MAX;
            }
            let h = &mut self.hist[self.hist_pos];
            h.len = norm.n.min(511) as u16;
            h.url[..h.len as usize].copy_from_slice(&norm.d[..h.len as usize]);
            h.scroll = 0;
        }
        self.set_url_display(norm.as_bytes());
        self.url_focus = false;
        self.url_selected = false;
        self.load(norm.as_bytes());
    }

    fn go_back(&mut self) {
        if self.hist_pos == 0 || self.hist_n == 0 {
            return;
        }
        self.hist[self.hist_pos].scroll = self.scroll;
        self.hist_pos -= 1;
        let h = self.hist[self.hist_pos];
        let mut url = [0u8; 512];
        let n = h.len as usize;
        url[..n].copy_from_slice(&h.url[..n]);
        self.set_url_display(&url[..n]);
        self.load(&url[..n]);
        self.scroll = h.scroll.clamp(0, self.max_scroll);
        self.dirty = true;
    }

    fn go_forward(&mut self) {
        if self.hist_n == 0 || self.hist_pos + 1 >= self.hist_n {
            return;
        }
        self.hist[self.hist_pos].scroll = self.scroll;
        self.hist_pos += 1;
        let h = self.hist[self.hist_pos];
        let mut url = [0u8; 512];
        let n = h.len as usize;
        url[..n].copy_from_slice(&h.url[..n]);
        self.set_url_display(&url[..n]);
        self.load(&url[..n]);
        self.scroll = h.scroll.clamp(0, self.max_scroll);
        self.dirty = true;
    }

    fn reload(&mut self) {
        let mut url = [0u8; 512];
        let n = self.current_len;
        url[..n].copy_from_slice(&self.current[..n]);
        let keep = self.scroll;
        self.load(&url[..n]);
        self.scroll = keep.clamp(0, self.max_scroll);
        self.dirty = true;
    }

    fn load(&mut self, url: &[u8]) {
        let start = crate::uptime();
        let mut status = Buf::<192>::new();
        let mut kind = 0u8;
        let mut err = false;
        let mut tls = false;
        let mut https = false;
        let mut tls_version = 0u8;
        let mut proto = 0u8;
        let mut tls_msg = [0u8; 200];
        let mut tls_msg_len = 0usize;
        let mut http = 0u16;
        let mut final_url = [0u8; 512];
        let mut final_len = 0usize;
        let len: usize;

        if prefix_ci(url, b"file://") {
            let mut path = Buf::<512>::new();
            file_path(url, &mut path);
            let n = {
                let d = bulk();
                crate::fs::read_file(path.as_bytes(), d)
            };
            if n < 0 {
                err = true;
                kind = 3;
                status.push_str("file error");
                len = {
                    let d = bulk();
                    page::put_error(
                        d,
                        b"File not found",
                        b"Could not open that file",
                        vfs_error(n),
                        b"Check the path. The read-only initrd contains /etc/motd, /etc/version and /bin. Use file:///etc/motd for a demo.",
                        path.as_bytes(),
                    )
                };
            } else {
                let n = n as usize;
                kind = 1;
                let is_html = {
                    let d = bulk();
                    looks_html(&d[..n])
                };
                len = if is_html {
                    n
                } else {
                    let mut title = Buf::<96>::new();
                    title_from_path(path.as_bytes(), &mut title);
                    let d = bulk();
                    page::wrap_plain(d, n, title.as_bytes(), n)
                };
                status.push_str("file");
            }
        } else if prefix_ci(url, b"http://") || prefix_ci(url, b"https://") {
            let res = {
                let d = bulk();
                crate::net::http_get(url, d)
            };
            if res.err != 0 || (!res.ok && res.body_len == 0) {
                err = true;
                kind = 3;
                tls = res.err == crate::net::E_TLS;
                https = false; // a failed load is not a secure page
                tls_version = res.tls_version;
                proto = res.proto;
                tls_msg_len = res.tls_len.min(tls_msg.len() - 1);
                tls_msg[..tls_msg_len].copy_from_slice(&res.tls_msg[..tls_msg_len]);
                http = res.status;
                if tls {
                    status.push_str("TLS error");
                } else if res.err == crate::net::E_PROTOCOL && res.tls_len > 0 {
                    status.push_str("HTTP/2 error");
                } else if res.err == crate::net::E_DOWNGRADE {
                    status.push_str("TLS downgrade blocked");
                } else if res.err == crate::net::E_NET
                    || res.err == crate::net::E_RESOLVE
                    || res.err == crate::net::E_CONNECT
                {
                    status.push_str("network error");
                } else {
                    status.push_str("http error");
                }
                len = {
                    let d = bulk();
                    if tls {
                        let reason: &[u8] = if res.tls_len > 0 {
                            res.tls_message()
                        } else {
                            crate::net::err_str(res.err)
                        };
                        page::put_error(
                            d,
                            b"TLS connection failed",
                            b"Secure connection failed",
                            reason,
                            b"The certificate chain, host name and validity period were verified. The browser did not fall back to plaintext.",
                            url,
                        )
                    } else if res.err == crate::net::E_PROTOCOL && res.tls_len > 0 {
                        page::put_error(
                            d,
                            b"HTTP/2 protocol error",
                            b"The HTTP/2 response was rejected",
                            res.tls_message(),
                            b"The TLS connection was authenticated, but a frame, HPACK field or stream rule violated HTTP/2. The browser does not retry HTTP/1.1 on a connection where the server selected h2.",
                            url,
                        )
                    } else if res.err == crate::net::E_DOWNGRADE {
                        page::put_error(
                            d,
                            b"TLS downgrade blocked",
                            b"Refused an insecure redirect",
                            b"A page loaded over https:// tried to redirect to plain http://. The browser refuses this downgrade instead of sending the request in clear text.",
                            b"Use an https:// address on the same site, or a local file.",
                            url,
                        )
                    } else {
                        page::put_error(
                            d,
                            b"Network error",
                            b"Could not load the page",
                            crate::net::err_str(res.err),
                            b"HTTP needs an e1000 NIC and the FerrumOS socket syscalls. The built-in about:ferrum page and file:// URLs work offline.",
                            url,
                        )
                    }
                };
            } else {
                kind = 2;
                http = res.status;
                https = if res.final_len > 0 {
                    prefix_ci(res.final_url(), b"https://")
                } else {
                    prefix_ci(url, b"https://")
                };
                tls_version = res.tls_version;
                proto = res.proto;
                err = res.status >= 400;
                final_len = res.final_len;
                if final_len > 0 {
                    final_url[..final_len].copy_from_slice(&res.final_url[..final_len]);
                }
                let ct = res.content_type();
                let plain = crate::util::find_ci(ct, b"text/plain").is_some();
                let mut n = res.body_len;
                let is_html = if plain {
                    false
                } else {
                    let d = bulk();
                    looks_html(&d[..n])
                };
                if !is_html && n > 0 {
                    let mut title = Buf::<96>::new();
                    if final_len > 0 {
                        title_from_url(&final_url[..final_len], &mut title);
                    } else {
                        title_from_url(url, &mut title);
                    }
                    let d = bulk();
                    n = page::wrap_plain(d, n, title.as_bytes(), n);
                }
                len = n;
                status.push_str("HTTP ");
                status.u64(res.status as u64);
                if res.reason_len > 0 {
                    status.push(b' ');
                    status.push_bytes(&res.reason[..res.reason_len]);
                }
                if res.truncated {
                    status.push_str(" (truncated)");
                }
                if res.proto == crate::net::PROTO_H2 {
                    status.push_str(" (h2)");
                }
            }
        } else if prefix_ci(url, b"about:") {
            if eq_ci(url, b"about:ferrum") || eq_ci(url, b"about:home") || eq_ci(url, b"about:") {
                kind = 0;
                status.push_str("about");
                let d = bulk();
                len = page::put_about(d);
            } else if eq_ci(url, b"about:blank") {
                kind = 0;
                status.push_str("about");
                let d = bulk();
                len = page::put_error(
                    d,
                    b"about:blank",
                    b"about:blank",
                    b"This page is intentionally empty.",
                    b"Navigate with Ctrl+L, or return to about:ferrum.",
                    b"about:blank",
                );
            } else {
                kind = 3;
                err = true;
                status.push_str("unknown about URL");
                let d = bulk();
                len = page::put_error(
                    d,
                    b"Unknown about page",
                    b"No such built-in page",
                    b"Only about:ferrum and about:blank exist in this browser.",
                    b"Use the Home card on about:ferrum.",
                    url,
                );
            }
        } else {
            kind = 3;
            err = true;
            status.push_str("unsupported scheme");
            len = {
                let d = bulk();
                page::put_error(
                    d,
                    b"Unsupported URL scheme",
                    b"Only http, https, file and about are supported",
                    b"Other schemes (ftp, gopher, mailto) are not implemented.",
                    b"Type an http://, https:// or file:// address.",
                    url,
                )
            };
        }

        self.page_kind = kind;
        self.error = err;
        self.tls = tls;
        self.https = https;
        self.tls_version = tls_version;
        self.proto = proto;
        self.tls_msg = tls_msg;
        self.tls_msg_len = tls_msg_len;
        self.http_status = http;
        self.page_bytes = len;

        if final_len > 0 && final_len <= 512 {
            self.current[..final_len].copy_from_slice(&final_url[..final_len]);
            self.current_len = final_len;
            if self.hist_n > 0 {
                let h = &mut self.hist[self.hist_pos];
                h.len = final_len.min(511) as u16;
                h.url[..h.len as usize].copy_from_slice(&final_url[..h.len as usize]);
            }
            self.set_url_display(&final_url[..final_len]);
        }

        self.scroll = 0;
        self.render_page(len);
        self.set_status(status.as_bytes());
        self.load_ms = crate::uptime().saturating_sub(start);
        self.dirty = true;
        self.log_load();
    }

    /// Fetch and inline external `<link rel=stylesheet href>` resources before
    /// scripts and the first cascade.  This browser has no async event loop,
    /// so parse-time synchronous loading is the whole model; `@import` inside
    /// the fetched CSS is not followed.
    fn inline_external_stylesheets(&mut self) {
        let mut base = [0u8; 512];
        let n = self.current_len.min(512);
        base[..n].copy_from_slice(&self.current[..n]);
        let links = match self.dom.as_ref() {
            Some(dom) => dom.external_stylesheets(),
            None => return,
        };
        for (id, href) in links {
            let mut url = Buf::<512>::new();
            if !resolve_image_url(&base[..n], href.as_bytes(), &mut url) {
                crate::write_all(1, b"[css] external stylesheet: invalid URL\n");
                continue;
            }
            let text = if prefix_ci(url.as_bytes(), b"file://") {
                let mut path = Buf::<512>::new();
                file_path(url.as_bytes(), &mut path);
                let len = {
                    let d = bulk();
                    crate::fs::read_file(path.as_bytes(), d)
                };
                if len < 0 {
                    crate::write_all(1, b"[css] external stylesheet: file error\n");
                    continue;
                }
                core::str::from_utf8(&bulk()[..len as usize]).ok().map(|s| s.to_string())
            } else if prefix_ci(url.as_bytes(), b"http://")
                || prefix_ci(url.as_bytes(), b"https://")
            {
                let res = {
                    let d = bulk();
                    crate::net::http_get(url.as_bytes(), d)
                };
                if res.err != 0 || res.body_len == 0 || res.status >= 400 {
                    crate::write_all(1, b"[css] external stylesheet: fetch error\n");
                    continue;
                }
                let d = bulk();
                core::str::from_utf8(&d[..res.body_len]).ok().map(|s| s.to_string())
            } else {
                None
            };
            if let Some(text) = text {
                if let Some(dom) = self.dom.as_mut() {
                    dom.inline_stylesheet(id, &text);
                }
            }
        }
    }

    /// Fetch and inline external `<script src>` resources before the JS
    /// document runs.  This browser has no event loop; parse-time synchronous
    /// loading matches its existing single-shot script model.
    fn inline_external_scripts(&mut self) {
        let mut base = [0u8; 512];
        let n = self.current_len.min(512);
        base[..n].copy_from_slice(&self.current[..n]);
        let scripts = match self.dom.as_ref() {
            Some(dom) => dom.external_scripts(),
            None => return,
        };
        for (id, src) in scripts {
            let mut url = Buf::<512>::new();
            if !resolve_image_url(&base[..n], src.as_bytes(), &mut url) {
                crate::write_all(1, b"[js] external script: invalid URL\n");
                continue;
            }
            let text = if prefix_ci(url.as_bytes(), b"file://") {
                let mut path = Buf::<512>::new();
                file_path(url.as_bytes(), &mut path);
                let len = {
                    let d = bulk();
                    crate::fs::read_file(path.as_bytes(), d)
                };
                if len < 0 {
                    crate::write_all(1, b"[js] external script: file error\n");
                    continue;
                }
                let d = bulk();
                core::str::from_utf8(&d[..len as usize]).ok().map(|s| s.to_string())
            } else if prefix_ci(url.as_bytes(), b"http://")
                || prefix_ci(url.as_bytes(), b"https://")
            {
                let res = {
                    let d = bulk();
                    crate::net::http_get(url.as_bytes(), d)
                };
                if res.err != 0 || res.body_len == 0 || res.status >= 400 {
                    crate::write_all(1, b"[js] external script: fetch error\n");
                    continue;
                }
                let d = bulk();
                core::str::from_utf8(&d[..res.body_len]).ok().map(|s| s.to_string())
            } else {
                None
            };
            if let Some(text) = text {
                if let Some(dom) = self.dom.as_mut() {
                    dom.inline_script(id, &text);
                }
            }
        }
    }

    fn render_page(&mut self, len: usize) {
        let len = len.min(HTML_CAP);
        if self.dom.is_none() {
            self.dom = Some(Dom::new());
        }
        js::reset();
        {
            let dom = self.dom.as_mut().unwrap();
            let _res = {
                let d = bulk();
                html::parse(&d[..len], dom)
            };
        }
        self.inline_external_stylesheets();
        self.inline_external_scripts();
        let stats = {
            let dom = self.dom.as_mut().unwrap();
            // Give getComputedStyle() a real cascade to read.  Scripts may
            // mutate the DOM; the final resolve below recomputes everything.
            {
                let sheet = crate::css::parse_style_blocks(dom);
                sheet.resolve(dom);
            }
            let stats = js::run_document(dom);
            // Run zero-delay timers (a common "run after parse" idiom) before
            // the first style/layout pass.
            let _ = js::run_timers(dom, crate::uptime(), true);
            stats
        };
        self.js_scripts = stats.scripts;
        self.js_writes = stats.writes;
        self.js_mutations = stats.mutations;
        self.js_errors = stats.errors;
        let flat = {
            let dom = self.dom.as_mut().unwrap();
            let sheet = crate::css::parse_style_blocks(dom);
            sheet.resolve(dom);
            dom.flatten(nodes_mut(), texts_mut(), attrs_mut())
        };
        self.page_nodes = flat.count;
        self.page_body = flat.body;
        self.title_from_js = js::title_override();
        let mut title = Buf::<128>::new();
        if let Some(dom) = self.dom.as_ref() {
            let t = dom.title();
            if !t.is_empty() {
                title.push_bytes(t.as_bytes());
            }
        }
        if title.n == 0 {
            title_from_url(&self.current[..self.current_len], &mut title);
        }
        if title.n == 0 {
            title.push_str("FerrumOS Browser");
        }
        self.title_len = title.n.min(127);
        self.title[..self.title_len].copy_from_slice(&title.d[..self.title_len]);
        if wayland::active() {
            wayland::set_title(&title.d[..self.title_len]);
        }

        // Fetch and decode <img> sources before layout: intrinsic dimensions
        // decide the box, and the page is only drawn once the cache is ready.
        image::begin_page();
        self.load_images(flat.count);
        self.layout_flat();
    }

    /// Re-run cascade + flatten + layout after a script/event/timer mutation.
    fn relayout(&mut self) {
        if self.dom.is_none() {
            return;
        }
        let flat = {
            let dom = self.dom.as_mut().unwrap();
            let sheet = crate::css::parse_style_blocks(dom);
            sheet.resolve(dom);
            dom.flatten(nodes_mut(), texts_mut(), attrs_mut())
        };
        self.page_nodes = flat.count;
        self.page_body = flat.body;
        // Do not reset the image cache here: timers often mutate text while
        // the same images stay in place.  New <img> nodes are still fetched.
        self.load_images(flat.count);
        self.layout_flat();
        self.dirty = true;
    }

    fn layout_flat(&mut self) {
        let (_, _, _, vh, left, cw) = self.geometry();
        let h = layout::run(
            nodes_ref(),
            texts(),
            attrs(),
            self.page_body,
            left,
            cw,
        );
        layout::bind_images();
        self.log_images(self.page_nodes);
        self.page_h = h;
        self.max_scroll = (h - vh).max(0);
        self.scroll = self.scroll.clamp(0, self.max_scroll);
        self.log_links();
    }

    /// Resolve and load every `<img src=...>` once for this page.  The number
    /// of fetch attempts and the decoded cache are both bounded; failures are
    /// diagnosed on the serial log and leave the placeholder in place.
    fn load_images(&mut self, count: usize) {
        const MAX_LOADS: usize = 16;
        let nodes = nodes_ref();
        let d = attrs();
        let dlen = d.len();
        let mut any = false;
        let mut probe = 0usize;
        while probe < count && probe < NODE_CAP {
            let n = nodes[probe];
            if n.kind == html::KIND_ELEM && n.tag == html::T_IMG && n.src_len > 0 {
                any = true;
                break;
            }
            probe += 1;
        }
        if !any {
            return;
        }
        if !image::init() {
            crate::write_all(1, b"browser: image cache mmap failed; PNG images will show placeholders\n");
        }
        let mut attempts = 0usize;
        let mut i = 0usize;
        while i < count && i < NODE_CAP {
            let n = nodes[i];
            if n.kind != html::KIND_ELEM || n.tag != html::T_IMG || n.src_len == 0 {
                i += 1;
                continue;
            }
            if attempts >= MAX_LOADS {
                self.log_image_fail(i, b"", "limit");
                i += 1;
                continue;
            }
            attempts += 1;
            let off = n.src_off as usize;
            let len = n.src_len as usize;
            if off >= dlen || off.saturating_add(len) > dlen {
                self.log_image_fail(i, b"", "src");
                i += 1;
                continue;
            }
            let src = &d[off..off + len];
            let mut url = Buf::<512>::new();
            if !resolve_image_url(&self.current[..self.current_len], src, &mut url) {
                self.log_image_fail(i, src, "url");
                i += 1;
                continue;
            }
            let hit = image::cached(url.as_bytes());
            match image::load_url(url.as_bytes()) {
                Ok(id) => {
                    image::set_node(i as u16, id);
                    self.log_image_load(i, url.as_bytes(), "ok", if hit { 1 } else { 0 });
                }
                Err(e) => {
                    self.log_image_load(i, url.as_bytes(), "error", if hit { 1 } else { 0 });
                    self.log_image_fail(i, url.as_bytes(), e);
                }
            }
            i += 1;
        }
    }

    fn log_image_load(&self, idx: usize, url: &[u8], status: &str, cached: u8) {
        let mut b = Buf::<640>::new();
        b.push_str("[browserimg] load idx=");
        b.u64(idx as u64);
        b.push_str(" status=");
        b.push_str(status);
        if cached != 0 {
            b.push_str(" source=cache");
        } else {
            b.push_str(" source=fetch");
        }
        b.push_str(" url=");
        b.push_bytes(url);
        b.push(b'\n');
        crate::write_all(1, b.as_bytes());
    }

    fn log_image_fail(&self, idx: usize, url: &[u8], err: &str) {
        let mut b = Buf::<640>::new();
        b.push_str("[browserimg] error idx=");
        b.u64(idx as u64);
        b.push_str(" err=");
        b.push_str(err);
        if !url.is_empty() {
            b.push_str(" url=");
            b.push_bytes(url);
        }
        b.push(b'\n');
        crate::write_all(1, b.as_bytes());
    }

    fn log_images(&self, count: usize) {
        let cmds = layout::cmds();
        let nodes = nodes_ref();
        let d = attrs();
        let mut shown = 0usize;
        let mut loaded = 0usize;
        for c in cmds {
            if c.kind != C_IMG || shown >= 12 {
                continue;
            }
            let idx = c.link as usize;
            if idx >= count || idx >= NODE_CAP {
                continue;
            }
            let n = nodes[idx];
            let off = n.src_off as usize;
            let len = n.src_len as usize;
            let src: &[u8] = if off < d.len() && off.saturating_add(len) <= d.len() {
                &d[off..off + len]
            } else {
                b""
            };
            let id = image::node_image(c.link);
            let (iw, ih) = image::info(id).unwrap_or((0, 0));
            if id != 0 {
                loaded += 1;
            }
            let mut b = Buf::<700>::new();
            b.push_str("[browserimg] idx=");
            b.u64(idx as u64);
            b.push_str(" x=");
            b.u64(c.x as u64);
            b.push_str(" y=");
            b.u64(c.y as u64);
            b.push_str(" w=");
            b.u64(c.w as u64);
            b.push_str(" h=");
            b.u64(c.h as u64);
            b.push_str(" iw=");
            b.u64(iw as u64);
            b.push_str(" ih=");
            b.u64(ih as u64);
            b.push_str(" img=");
            b.u64(id as u64);
            b.push_str(" inline=");
            b.u64((c.flags & 1) as u64);
            b.push_str(" src=");
            b.push_bytes(src);
            b.push(b'\n');
            crate::write_all(1, b.as_bytes());
            shown += 1;
        }
        let mut s = Buf::<192>::new();
        s.push_str("[browserimg] summary images=");
        s.u64(layout::image_count() as u64);
        s.push_str(" loaded=");
        s.u64(loaded as u64);
        s.push_str(" cache_bytes=");
        s.u64(image::cache_bytes() as u64);
        s.push(b'\n');
        crate::write_all(1, s.as_bytes());
    }

    fn set_url_display(&mut self, url: &[u8]) {
        let n = url.len().min(511);
        self.url[..n].copy_from_slice(&url[..n]);
        self.url_len = n;
        self.url_caret = n;
        // `current` follows the URL that is actually loaded; load() updates it
        // again if an HTTP redirect supplied a final URL.
        self.current[..n].copy_from_slice(&url[..n]);
        self.current_len = n;
    }

    fn set_status(&mut self, s: &[u8]) {
        let n = s.len().min(199);
        self.status[..n].copy_from_slice(&s[..n]);
        self.status_len = n;
    }

    // -----------------------------------------------------------------------
    // serial diagnostics (used by tests/ and humans on the serial console)
    // -----------------------------------------------------------------------

    fn log_geometry(&self) {
        let (_, vy, vw, vh, _, _) = self.geometry();
        let (ux, uy, uw, uh) = self.url_rect(gfx::width());
        let mut b = Buf::<256>::new();
        b.push_str("[browsergeom] ");
        b.u64(gfx::width() as u64);
        b.push(b'x');
        b.u64(gfx::height() as u64);
        b.push_str(" viewport@0,");
        b.u64(vy as u64);
        b.push(b',');
        b.u64(vw as u64);
        b.push(b',');
        b.u64(vh as u64);
        b.push_str(" url@");
        b.u64(ux as u64);
        b.push(b',');
        b.u64(uy as u64);
        b.push(b',');
        b.u64(uw as u64);
        b.push(b',');
        b.u64(uh as u64);
        b.push_str(" toolbar_h=46 status_h=26\n");
        crate::write_all(1, b.as_bytes());
    }

    fn log_compact(&self) {
        // The 16550/serial mirror can drop bytes under heavy TCG load.  Emit
        // a short machine-readable status three times before the long
        // [browser] line so the TLS test can assert on at least one copy
        // without depending on an exact 200-byte line arriving intact.
        let mut b = Buf::<1024>::new();
        b.push_str("[btls] ");
        match self.page_kind {
            0 => b.push_str("status=about"),
            1 => b.push_str("status=file"),
            2 => {
                b.push_str("status=");
                b.u64(self.http_status as u64);
            }
            _ => {
                if self.tls {
                    b.push_str("status=tls");
                } else {
                    b.push_str("status=error");
                }
            }
        }
        if self.https {
            b.push_str(" secure=1");
        }
        if self.tls_version != 0 {
            b.push_str(" tlsver=");
            b.u64(self.tls_version as u64);
        }
        if self.proto != 0 {
            b.push_str(" proto=");
            b.push_bytes(match self.proto {
                crate::net::PROTO_H2 => b"h2",
                crate::net::PROTO_H1 => b"http/1.1",
                _ => b"none",
            });
        }
        if self.current_len > 0 {
            b.push_str(" final=");
            b.push_bytes(&self.current[..self.current_len]);
        }
        b.push_str(" title=");
        b.push_bytes(&self.title[..self.title_len]);
        if self.tls_msg_len > 0 {
            b.push_str(" err=");
            for &c in &self.tls_msg[..self.tls_msg_len] {
                b.push(if c >= 0x20 && c != 0x7f { c } else { b' ' });
            }
        }
        b.push(b'\n');
        for _ in 0..3 {
            crate::write_all(1, b.as_bytes());
        }
    }

    fn log_load(&self) {
        self.log_compact();
        let mut b = Buf::<900>::new();
        b.push_str("[browser] url=");
        b.push_bytes(&self.url[..self.url_len]);
        if self.https {
            b.push_str(" secure=1");
        }
        b.push_str(" status=");
        match self.page_kind {
            0 => b.push_str("about"),
            1 => b.push_str("file"),
            2 => b.u64(self.http_status as u64),
            _ => {
                if self.tls {
                    b.push_str("tls")
                } else {
                    b.push_str("error")
                }
            }
        }
        b.push_str(" bytes=");
        b.u64(self.page_bytes as u64);
        if self.page_kind == 2 && self.https {
            b.push_str(" tlsver=");
            b.u64(self.tls_version as u64);
        }
        if self.proto != 0 {
            b.push_str(" proto=");
            b.push_bytes(match self.proto {
                crate::net::PROTO_H2 => b"h2",
                crate::net::PROTO_H1 => b"http/1.1",
                _ => b"none",
            });
        }
        if self.page_kind == 3 && self.tls_msg_len > 0 {
            b.push_str(" tlsmsg=");
            for &c in &self.tls_msg[..self.tls_msg_len] {
                b.push(if c >= 0x20 && c != 0x7f { c } else { b' ' });
            }
        }
        b.push_str(" title=");
        b.push_bytes(&self.title[..self.title_len]);
        b.push_str(" ms=");
        b.u64(self.load_ms);
        b.push_str(" js=");
        b.u64(self.js_scripts as u64);
        b.push(b'/');
        b.u64(self.js_writes as u64);
        b.push(b'/');
        b.u64(self.js_mutations as u64);
        b.push(b'/');
        b.u64(self.js_errors as u64);
        if self.error {
            b.push_str(" error");
        }
        b.push(b'\n');
        crate::write_all(1, b.as_bytes());

        let mut j = Buf::<256>::new();
        j.push_str("[browserjs] scripts=");
        j.u64(self.js_scripts as u64);
        j.push_str(" writes=");
        j.u64(self.js_writes as u64);
        j.push_str(" mutations=");
        j.u64(self.js_mutations as u64);
        j.push_str(" errors=");
        j.u64(self.js_errors as u64);
        j.push_str(" title_override=");
        if self.title_from_js {
            j.push_str("yes");
        } else {
            j.push_str("no");
        }
        j.push(b'\n');
        crate::write_all(1, j.as_bytes());
    }

    fn log_links(&self) {
        let cmds = layout::cmds();
        let nodes = nodes_ref();
        let d = attrs();
        let mut shown = 0usize;
        let mut id = 0usize;
        while id < self.page_nodes && shown < 8 {
            let n = &nodes[id];
            if n.kind == html::KIND_ELEM && n.tag == html::T_A && n.href_len > 0 {
                let mut found: Option<&Cmd> = None;
                for c in cmds {
                    if c.link as usize == id && c.kind == C_TEXT {
                        found = Some(c);
                        break;
                    }
                }
                if let Some(c) = found {
                    let mut b = Buf::<360>::new();
                    b.push_str("[browserlink] ");
                    b.u64(id as u64);
                    b.push(b' ');
                    b.u64(c.x as u64);
                    b.push(b' ');
                    b.u64(c.y as u64);
                    b.push(b' ');
                    b.u64(c.w as u64);
                    b.push(b' ');
                    b.u64(c.h as u64);
                    b.push_str(" href=");
                    let ho = n.href_off as usize;
                    let hl = n.href_len as usize;
                    if ho < d.len() && ho.saturating_add(hl) <= d.len() {
                        b.push_bytes(&d[ho..ho + hl]);
                    }
                    b.push(b'\n');
                    crate::write_all(1, b.as_bytes());
                    shown += 1;
                }
            }
            id += 1;
        }
    }

    // -----------------------------------------------------------------------
    // layout / chrome geometry
    // -----------------------------------------------------------------------

    fn geometry(&self) -> (i32, i32, i32, i32, i32, i32) {
        let sw = gfx::width();
        let sh = gfx::height();
        let vy = TOOLBAR_H + PAGEBAR_H;
        let vh = (sh - vy - STATUS_H).max(120);
        let cw = (sw - 64).clamp(320, 1060);
        let left = (sw - cw) / 2;
        (0, vy, sw, vh, left, cw)
    }

    fn btn_rect(&self, i: u8) -> (i32, i32, i32, i32) {
        let x = 46 + (i as i32 - 1) * 34;
        (x, 8, 30, 30)
    }

    fn url_rect(&self, sw: i32) -> (i32, i32, i32, i32) {
        (152, 8, (sw - 152 - 74 - 12).max(80), 30)
    }

    fn mode_rect(&self, sw: i32) -> (i32, i32, i32, i32) {
        (sw - 74, 13, 60, 21)
    }

    fn scrollbar_rect(&self) -> Option<(i32, i32, i32, i32)> {
        if self.max_scroll <= 0 || self.page_h <= 0 {
            return None;
        }
        let (_, vy, vw, vh, _, _) = self.geometry();
        let track_h = vh;
        let thumb_h = (vh * vh / self.page_h).max(36).min(vh);
        let travel = (track_h - thumb_h).max(1);
        let ty = vy + (self.scroll * travel / self.max_scroll.max(1)).clamp(0, travel);
        Some((vw - 9, ty, 7, thumb_h))
    }

    fn point_in(&self, x: i32, y: i32, r: (i32, i32, i32, i32)) -> bool {
        x >= r.0 && y >= r.1 && x < r.0 + r.2 && y < r.1 + r.3
    }

    fn link_at(&self, mx: i32, my: i32) -> u16 {
        let (_, vy, vw, vh, _, _) = self.geometry();
        if mx < 0 || mx >= vw || my < vy || my >= vy + vh {
            return 0;
        }
        let cmds = layout::cmds();
        let mut i = cmds.len();
        while i > 0 {
            i -= 1;
            let c = &cmds[i];
            if c.link == 0 || c.kind != C_TEXT {
                continue;
            }
            let sy = vy + c.y - self.scroll;
            if mx >= c.x && mx < c.x + c.w.max(2) && my >= sy && my < sy + c.h.max(8) {
                return c.link;
            }
        }
        0
    }

    // -----------------------------------------------------------------------
    // input
    // -----------------------------------------------------------------------

    fn handle(&mut self, ev: &crate::InputEvent) {
        if ev.kind == crate::EV_MOUSE || ev.kind == crate::EV_MOUSE_ABS {
            let sw = gfx::width();
            let sh = gfx::height();
            if ev.kind == crate::EV_MOUSE {
                self.cx = (self.cx + ev.dx as i32).clamp(0, sw - 1);
                self.cy = (self.cy - ev.dy as i32).clamp(0, sh - 1);
            } else {
                self.cx = (ev.dx as i32).clamp(0, sw - 1);
                self.cy = (ev.dy as i32).clamp(0, sh - 1);
            }
            let left = ev.buttons & 1 != 0;
            let was = self.last_buttons & 1 != 0;
            if left && !was {
                self.press();
            } else if left && was {
                if self.dragging_scroll {
                    self.drag_scroll_to(self.cy);
                }
            } else if !left && was {
                self.dragging_scroll = false;
            }
            self.last_buttons = ev.buttons;
            let hover_changed = self.update_hover();
            // A pure pointer move only changes the cursor sprite; the frame
            // loop keeps the pre-move position and damages both rectangles.
            // Hover, press and scrollbar-drag transitions repaint the scene.
            if left != was || self.dragging_scroll || hover_changed {
                self.dirty = true;
            }
        } else if ev.kind == EV_SCROLL_KIND {
            if ev.dy != 0 {
                self.scroll_by(ev.dy as i32);
            }
        } else if ev.kind == crate::EV_KEY && ev.pressed != 0 {
            self.key(ev.code, ev.scancode);
        }
    }

    fn update_hover(&mut self) -> bool {
        let sw = gfx::width();
        let old_btn = self.hover_btn;
        let old_link = self.hover_link;
        self.hover_btn = 0;
        if self.cy < TOOLBAR_H {
            if self.point_in(self.cx, self.cy, self.btn_rect(1)) {
                self.hover_btn = 1;
            } else if self.point_in(self.cx, self.cy, self.btn_rect(2)) {
                self.hover_btn = 2;
            } else if self.point_in(self.cx, self.cy, self.btn_rect(3)) {
                self.hover_btn = 3;
            } else if self.point_in(self.cx, self.cy, self.url_rect(sw)) {
                self.hover_btn = 4;
            }
        }
        self.hover_link = if self.dragging_scroll {
            0
        } else {
            self.link_at(self.cx, self.cy)
        };
        old_btn != self.hover_btn || old_link != self.hover_link
    }

    fn press(&mut self) {
        let sw = gfx::width();
        if self.point_in(self.cx, self.cy, self.btn_rect(1)) {
            self.go_back();
            return;
        }
        if self.point_in(self.cx, self.cy, self.btn_rect(2)) {
            self.go_forward();
            return;
        }
        if self.point_in(self.cx, self.cy, self.btn_rect(3)) {
            self.reload();
            return;
        }
        if self.point_in(self.cx, self.cy, self.url_rect(sw)) {
            self.focus_url();
            return;
        }
        let (_, vy, vw, vh, _, _) = self.geometry();
        if self.cx >= vw - 11 && self.cy >= vy && self.cy < vy + vh && self.max_scroll > 0 {
            if let Some((_, ty, _, th)) = self.scrollbar_rect() {
                if self.cy >= ty && self.cy < ty + th {
                    self.drag_off = self.cy - ty;
                } else {
                    self.drag_off = th / 2;
                }
                self.dragging_scroll = true;
                self.drag_scroll_to(self.cy);
            }
            return;
        }
        if self.cy >= vy && self.cy < vy + vh {
            let target = self.node_at(self.cx, self.cy);
            let mut prevented = false;
            let mut element = target;
            if let Some(dom) = self.dom.as_mut() {
                if target != u32::MAX {
                    element = dom.parent_element(target);
                    if target_is_control(dom, target) {
                        element = target;
                    }
                    prevented = js::dispatch(dom, target, b"click", b"");
                }
                if !prevented && element != u32::MAX {
                    if target_is_control(dom, element) {
                        self.focused_input = element;
                        let ty = dom.attr(element, "type").unwrap_or("");
                        if ty.eq_ignore_ascii_case("checkbox") {
                            let now = !dom.checked(element);
                            dom.set_checked(element, now);
                        } else if ty.eq_ignore_ascii_case("submit") {
                            if let Some(form) = nearest_form(dom, element) {
                                prevented = js::dispatch(dom, form, b"submit", b"");
                            }
                        }
                    }
                }
            }
            if js::take_dirty() {
                self.relayout();
            }
            if !prevented {
                let link = self.link_at(self.cx, self.cy);
                let control = self
                    .dom
                    .as_ref()
                    .map(|d| target_is_control(d, element))
                    .unwrap_or(false);
                if link != 0 && !control {
                    self.click_link(link);
                } else {
                    self.url_focus = false;
                    self.url_selected = false;
                }
            }
        } else {
            self.url_focus = false;
            self.url_selected = false;
        }
        self.dirty = true;
    }

    fn node_at(&self, mx: i32, my: i32) -> u32 {
        let (_, vy, _, vh, _, _) = self.geometry();
        if my < vy || my >= vy + vh {
            return u32::MAX;
        }
        let cmds = layout::cmds();
        let mut i = cmds.len();
        while i > 0 {
            i -= 1;
            let c = &cmds[i];
            if c.dom == u32::MAX {
                continue;
            }
            let sy = vy + c.y - self.scroll;
            if mx >= c.x && mx < c.x + c.w.max(1) && my >= sy && my < sy + c.h.max(1) {
                return c.dom;
            }
        }
        u32::MAX
    }

    fn drag_scroll_to(&mut self, y: i32) {
        let (_, vy, _, vh, _, _) = self.geometry();
        let thumb_h = (vh * vh / self.page_h.max(1)).max(36).min(vh);
        let travel = (vh - thumb_h).max(1);
        let yy = (y - vy - self.drag_off).clamp(0, travel);
        self.scroll = (yy * self.max_scroll / travel).clamp(0, self.max_scroll);
        self.dirty = true;
    }

    fn click_link(&mut self, id: u16) {
        if id as usize >= self.page_nodes {
            return;
        }
        let node = nodes_ref()[id as usize];
        if node.href_len == 0 {
            return;
        }
        let d = attrs();
        let ho = node.href_off as usize;
        let hl = node.href_len as usize;
        if ho >= d.len() || ho.saturating_add(hl) > d.len() {
            return;
        }
        let href = &d[ho..ho + hl];
        let mut target = Buf::<512>::new();
        if !self.resolve_href(href, &mut target) {
            return;
        }
        let mut url = [0u8; 512];
        let n = target.n.min(511);
        url[..n].copy_from_slice(&target.d[..n]);
        self.navigate(&url[..n], true);
    }

    fn resolve_href(&self, href: &[u8], out: &mut Buf<512>) -> bool {
        let href = trim(href);
        if href.is_empty() || href[0] == b'#' {
            return false;
        }
        let base = &self.current[..self.current_len];
        if href.len() >= 2 && &href[..2] == b"//" {
            if prefix_ci(base, b"https://") {
                out.push_str("https:");
            } else if prefix_ci(base, b"file://") {
                out.push_str("file:");
            } else {
                out.push_str("http:");
            }
            out.push_bytes(href);
            return out.n < 511;
        }
        if prefix_ci(href, b"http://")
            || prefix_ci(href, b"https://")
            || prefix_ci(href, b"file://")
            || prefix_ci(href, b"about:")
        {
            out.push_bytes(href);
            return out.n < 511;
        }
        if prefix_ci(base, b"file://") {
            if href[0] == b'/' {
                out.push_str("file://");
                out.push_bytes(href);
                return true;
            }
            let cut = base.iter().rposition(|&b| b == b'/').map(|i| i + 1).unwrap_or(base.len());
            out.push_bytes(&base[..cut]);
            out.push_bytes(href);
            return out.n < 511;
        }
        if prefix_ci(base, b"http://") || prefix_ci(base, b"https://") {
            if href[0] == b'/' {
                let host_end = http_origin_end(base);
                if host_end == 0 {
                    return false;
                }
                out.push_bytes(&base[..host_end]);
                out.push_bytes(href);
                return out.n < 511;
            }
            let cut = base.iter().rposition(|&b| b == b'/').map(|i| i + 1).unwrap_or(base.len());
            out.push_bytes(&base[..cut]);
            out.push_bytes(href);
            return out.n < 511;
        }
        out.push_bytes(href);
        true
    }

    fn focus_url(&mut self) {
        self.url_focus = true;
        self.url_selected = true;
        self.url_caret = self.url_len;
        self.dirty = true;
    }

    fn key(&mut self, code: u8, scancode: u8) {
        if code == 0x11 {
            // Ctrl+Q (the PS/2 layer maps ctrl+q to 0x11)
            self.quit = true;
            return;
        }
        if code == 0x0c {
            self.focus_url();
            return;
        }
        if code == 0x12 {
            self.reload();
            return;
        }
        if self.url_focus {
            self.url_key(code, scancode);
            return;
        }
        if self.focused_input != u32::MAX && self.input_key(code, scancode) {
            return;
        }
        if code == 0x1b {
            return;
        }
        // Page key listeners are dispatched on the focused control (or body)
        // before the browser's own scroll shortcuts.  preventDefault() keeps
        // the shortcut from running.
        {
            let mut kb = [0u8; 16];
            let kn = key_name(code, scancode, &mut kb);
            let prevented = if let Some(dom) = self.dom.as_mut() {
                let target = if self.focused_input != u32::MAX {
                    self.focused_input
                } else {
                    dom.body_id()
                };
                js::dispatch(dom, target, b"keydown", &kb[..kn])
            } else {
                false
            };
            if js::take_dirty() {
                self.relayout();
            }
            if prevented {
                return;
            }
        }
        match scancode {
            0x49 => self.scroll_by(-(self.geometry().3 as i32) * 4 / 5),
            0x51 => self.scroll_by(self.geometry().3 as i32 * 4 / 5),
            0x47 => self.scroll_to(0),
            0x4f => self.scroll_to(self.max_scroll),
            _ => {}
        }
        match code {
            crate::KEY_UP => self.scroll_by(-56),
            crate::KEY_DOWN => self.scroll_by(56),
            b' ' => self.scroll_by(self.geometry().3 as i32 * 4 / 5),
            b'/' => self.focus_url(),
            0x09 => self.focus_url(),
            _ => {}
        }
    }

    fn input_key(&mut self, code: u8, scancode: u8) -> bool {
        let target = self.focused_input;
        if target == u32::MAX {
            return false;
        }
        let mut val = String::new();
        let mut is_text = false;
        let mut prevented = false;
        if let Some(dom) = self.dom.as_ref() {
            if let Some(n) = dom.node(target) {
                is_text = n.tag == html::T_INPUT || n.tag == html::T_TEXTAREA;
                if let Some(v) = dom.form_value(target) {
                    val.push_str(&v);
                }
            }
        }
        if !is_text {
            self.focused_input = u32::MAX;
            return false;
        }
        let mut kb = [0u8; 16];
        let kn = key_name(code, scancode, &mut kb);
        if let Some(dom) = self.dom.as_mut() {
            prevented = js::dispatch(dom, target, b"keydown", &kb[..kn]);
        }
        if prevented {
            if js::take_dirty() {
                self.relayout();
            }
            return true;
        }
        let mut changed = false;
        if code == 0x0d || code == 0x0a {
            if let Some(dom) = self.dom.as_mut() {
                if let Some(form) = nearest_form(dom, target) {
                    js::dispatch(dom, form, b"submit", b"");
                }
            }
            changed = true;
        } else if code == 0x08 || code == 0x7f {
            if val.pop().is_some() {
                if let Some(dom) = self.dom.as_mut() {
                    dom.set_form_value(target, &val);
                }
                changed = true;
            }
        } else if (0x20..=0x7e).contains(&code) {
            if val.len() < 512 {
                val.push(code as char);
            }
            if let Some(dom) = self.dom.as_mut() {
                dom.set_form_value(target, &val);
            }
            changed = true;
        }
        if changed {
            if let Some(dom) = self.dom.as_mut() {
                js::dispatch(dom, target, b"input", b"");
            }
            if js::take_dirty() {
                self.relayout();
            } else {
                // Form value changes affect layout even when no listener ran.
                self.relayout();
            }
            self.dirty = true;
        }
        changed || prevented
    }

    fn url_key(&mut self, code: u8, scancode: u8) {
        match code {
            0x0d | 0x0a => {
                let mut url = [0u8; 512];
                let n = self.url_len;
                url[..n].copy_from_slice(&self.url[..n]);
                self.url_focus = false;
                self.url_selected = false;
                if n == 0 {
                    self.set_status(b"empty address");
                } else {
                    self.navigate(&url[..n], true);
                }
            }
            0x1b => {
                self.url_focus = false;
                self.url_selected = false;
            }
            0x09 => {
                self.url_focus = false;
                self.url_selected = false;
            }
            0x08 => {
                if self.url_selected {
                    self.url_len = 0;
                    self.url_caret = 0;
                    self.url_selected = false;
                } else if self.url_caret > 0 {
                    let mut i = self.url_caret - 1;
                    while i + 1 < self.url_len {
                        self.url[i] = self.url[i + 1];
                        i += 1;
                    }
                    self.url_len -= 1;
                    self.url_caret -= 1;
                }
            }
            0x7f => {
                if self.url_selected {
                    self.url_len = 0;
                    self.url_caret = 0;
                    self.url_selected = false;
                } else if self.url_caret < self.url_len {
                    let mut i = self.url_caret;
                    while i + 1 < self.url_len {
                        self.url[i] = self.url[i + 1];
                        i += 1;
                    }
                    self.url_len -= 1;
                }
            }
            0x01 => {
                self.url_selected = true;
            }
            0x15 => {
                self.url_len = 0;
                self.url_caret = 0;
                self.url_selected = false;
            }
            0x82 => {
                self.url_selected = false;
                if self.url_caret > 0 {
                    self.url_caret -= 1;
                }
            }
            0x83 => {
                self.url_selected = false;
                if self.url_caret < self.url_len {
                    self.url_caret += 1;
                }
            }
            b if (0x20..=0x7e).contains(&b) => {
                if self.url_selected {
                    self.url_len = 0;
                    self.url_caret = 0;
                    self.url_selected = false;
                }
                if self.url_len < 511 {
                    let mut i = self.url_len;
                    while i > self.url_caret {
                        self.url[i] = self.url[i - 1];
                        i -= 1;
                    }
                    self.url[self.url_caret] = b;
                    self.url_len += 1;
                    self.url_caret += 1;
                }
            }
            _ => {}
        }
        match scancode {
            0x47 => {
                self.url_caret = 0;
                self.url_selected = false;
            }
            0x4f => {
                self.url_caret = self.url_len;
                self.url_selected = false;
            }
            _ => {}
        }
        self.dirty = true;
    }

    fn scroll_by(&mut self, d: i32) {
        self.scroll_to(self.scroll + d);
    }

    fn scroll_to(&mut self, v: i32) {
        self.scroll = v.clamp(0, self.max_scroll);
        self.dirty = true;
    }

    fn clock_rect(&self) -> (i32, i32, i32, i32) {
        let sw = gfx::width();
        let sh = gfx::height();
        let n = self.clock_len.max(8) as i32;
        (sw - 14 - n * 8 - 2, sh - STATUS_H + 3, n * 8 + 4, 20)
    }

    /// Refresh the status-bar clock and caret phase.  Returns the damage
    /// rectangle for whatever actually changed (empty when nothing did).
    fn tick_clock(&mut self, force: bool) -> gfx::Damage {
        let now = crate::uptime();
        let mut dmg = gfx::Damage::NONE;
        if force || now.saturating_sub(self.last_clock) >= 500 {
            self.last_clock = now;
            let mut buf = [0u8; 64];
            let n = crate::time(&mut buf);
            if n > 0 {
                let n = n as usize;
                let end = buf[..n].iter().position(|&b| b == b'\n').unwrap_or(n);
                if end >= 8 {
                    let s = end - 8;
                    self.clock[..8].copy_from_slice(&buf[s..end]);
                    self.clock_len = 8;
                } else {
                    self.clock[..n.min(12)].copy_from_slice(&buf[..n.min(12)]);
                    self.clock_len = n.min(12);
                }
                let (x, y, w, h) = self.clock_rect();
                dmg.add(x, y, w, h);
            }
        }
        let phase = (now / 500) & 1;
        if phase != self.last_blink {
            self.last_blink = phase;
            if self.url_focus && !self.url_selected {
                let sw = gfx::width();
                let (ux, uy, uw, uh) = self.url_rect(sw);
                dmg.add(ux, uy, uw, uh);
            }
        }
        dmg
    }

    // -----------------------------------------------------------------------
    // drawing
    // -----------------------------------------------------------------------

    fn draw(&self, dmg: gfx::Damage) {
        if !gfx::ready() || dmg.is_empty() {
            return;
        }
        let (_, vy, vw, vh, left, cw) = self.geometry();
        gfx::set_clip(dmg.x0, dmg.y0, dmg.w(), dmg.h());
        gfx::fill_rect(0, 0, gfx::width(), gfx::height(), gfx::c(C_BG));

        // page colour (body background when the page declares one)
        let mut page_bg = gfx::c(0x0d1117);
        if self.page_nodes > 0 && (self.page_body as usize) < self.page_nodes {
            let st = nodes_ref()[self.page_body as usize].style;
            if st.bg_set {
                page_bg = gfx::c(st.bg);
            }
        }
        gfx::fill_rect(0, vy, vw, vh, page_bg);
        // The page viewport clips on top of the frame damage, so a partial
        // frame never paints outside the region it will present.
        gfx::clip_with(0, vy, vw, vh);
        let cmds = layout::cmds();
        let text = texts();
        let d = attrs();
        for cmd in cmds {
            let sy = vy + cmd.y - self.scroll;
            if sy + cmd.h < vy || sy > vy + vh {
                continue;
            }
            let x1 = cmd.x + cmd.w.max(2);
            if x1 < dmg.x0 || cmd.x > dmg.x1 {
                continue;
            }
            self.draw_cmd(cmd, cmd.x, sy, text, d);
        }
        gfx::set_clip(dmg.x0, dmg.y0, dmg.w(), dmg.h());
        let _ = (left, cw);

        self.draw_scrollbar();
        self.draw_toolbar();
        self.draw_pagebar();
        self.draw_status();
        if !wayland::active() {
            gfx::cursor(self.cx, self.cy);
        }
        gfx::reset_clip();
        gfx::blit_rect(dmg);
    }

    fn draw_cmd(&self, cmd: &Cmd, x: i32, y: i32, text: &[u8], d: &[u8]) {
        match cmd.kind {
            layout::C_FILL => {
                gfx::fill_rect(x, y, cmd.w, cmd.h, gfx::c(cmd.color));
            }
            layout::C_ROUND => {
                gfx::fill_round(x, y, cmd.w, cmd.h, cmd.radius as i32, gfx::c(cmd.color));
            }
            C_OUTLINE | C_ROUND_OUTLINE => {
                let t = (cmd.flags as i32).max(1);
                let mut k = 0;
                while k < t {
                    if cmd.kind == C_ROUND_OUTLINE {
                        gfx::round_outline(
                            x + k,
                            y + k,
                            cmd.w - 2 * k,
                            cmd.h - 2 * k,
                            (cmd.radius as i32 - k).max(0),
                            gfx::c(cmd.color),
                        );
                    } else {
                        gfx::rect_outline(
                            x + k,
                            y + k,
                            cmd.w - 2 * k,
                            cmd.h - 2 * k,
                            gfx::c(cmd.color),
                        );
                    }
                    k += 1;
                }
            }
            C_TEXT => {
                let off = cmd.off as usize;
                let len = cmd.len as usize;
                if off >= text.len() {
                    return;
                }
                let end = (off + len).min(text.len());
                let s = &text[off..end];
                let hovered = cmd.link != 0 && cmd.link == self.hover_link;
                let color = if hovered {
                    gfx::c(C_AMBER_HI)
                } else {
                    gfx::c(cmd.color)
                };
                let bold = cmd.flags & F_BOLD != 0;
                let italic = cmd.flags & F_ITALIC != 0;
                // `text-transform` changes only the painted glyphs; copy the
                // visible slice into a small stack buffer so the DOM text and
                // the command list stay untouched.
                let mut casebuf = [0u8; 512];
                let mut visible = s;
                if cmd.flags & (F_UPPER | F_LOWER) != 0 && s.len() <= casebuf.len() {
                    for (i, &byte) in s.iter().enumerate() {
                        casebuf[i] = if cmd.flags & F_UPPER != 0 {
                            byte.to_ascii_uppercase()
                        } else {
                            byte.to_ascii_lowercase()
                        };
                    }
                    visible = &casebuf[..s.len()];
                }
                gfx::text_styled(x, y, visible, color, cmd.scale as i32, bold, italic);
                if cmd.flags & F_UNDERLINE != 0 {
                    let uy = y + 16 * cmd.scale as i32 + 1;
                    gfx::fill_rect(x, uy, cmd.w, 1, color);
                    if hovered {
                        gfx::fill_rect(x, uy + 1, cmd.w, 1, color);
                    }
                }
                if cmd.flags & F_STRIKE != 0 {
                    let sy = y + (16 * cmd.scale as i32) / 2;
                    gfx::fill_rect(x, sy, cmd.w, 1, color);
                }
            }
            C_IMG => {
                let id = cmd._pad;
                if id != 0 {
                    if let Some((pixels, iw, ih)) = image::pixels(id) {
                        gfx::blit_rgba(x, y, cmd.w, cmd.h, pixels, iw, ih);
                        return;
                    }
                }
                let off = cmd.off as usize;
                let len = cmd.len as usize;
                let alt = if off < d.len() {
                    &d[off..(off + len).min(d.len())]
                } else {
                    b""
                };
                draw_image_placeholder(x, y, cmd.w, cmd.h, cmd.radius as i32, alt);
            }
            _ => {}
        }
    }

    fn draw_scrollbar(&self) {
        let (_, vy, vw, vh, _, _) = self.geometry();
        if self.max_scroll <= 0 {
            return;
        }
        gfx::fill_rect(vw - 10, vy, 10, vh, gfx::c(0x0a0e15));
        gfx::vline(vw - 10, vy, vh, gfx::c(0x1b2230));
        if let Some((x, y, w, h)) = self.scrollbar_rect() {
            let col = if self.dragging_scroll { C_AMBER_HI } else { 0x39455a };
            gfx::fill_round(x, y, w, h, 3, gfx::c(col));
        }
    }

    fn draw_toolbar(&self) {
        let sw = gfx::width();
        gfx::grad_v(0, 0, sw, TOOLBAR_H, gfx::c(C_TOOL_TOP), gfx::c(C_TOOL_BOT));
        gfx::hline(0, TOOLBAR_H - 1, sw, gfx::c(C_LINE));

        // brand mark
        gfx::fill_round(13, 11, 24, 24, 7, gfx::c(0x2a2012));
        gfx::logo_diamond(25, 23, 9, gfx::c(C_AMBER_HI), gfx::c(0xb37521));

        let back_ok = self.hist_pos > 0;
        let fwd_ok = self.hist_n > 0 && self.hist_pos + 1 < self.hist_n;
        self.draw_nav_btn(1, back_ok, |x, y, c| gfx::icon_back(x, y, c));
        self.draw_nav_btn(2, fwd_ok, |x, y, c| gfx::icon_forward(x, y, c));
        self.draw_nav_btn(3, true, |x, y, c| gfx::icon_reload(x + 7, y + 7, c));

        let (ux, uy, uw, uh) = self.url_rect(sw);
        let border = if self.url_focus {
            gfx::c(C_AMBER)
        } else if self.hover_btn == 4 {
            gfx::c(0x3a4b65)
        } else {
            gfx::c(0x2b3547)
        };
        gfx::fill_round(ux, uy, uw, uh, 7, border);
        let fill = if self.url_focus {
            gfx::c(C_FIELD_FOCUS)
        } else {
            gfx::c(C_FIELD)
        };
        gfx::fill_round(ux + 1, uy + 1, uw - 2, uh - 2, 6, fill);
        if self.url_focus {
            gfx::hline(ux + 8, uy + uh - 2, uw - 16, gfx::c(0x5a3a16));
        }
        gfx::icon_globe(ux + 14, uy + 15, gfx::c(if self.url_focus { C_AMBER } else { C_FAINT }));

        let tx = ux + 28;
        let max_chars = ((uw - 40) / 8).max(1) as usize;
        let mut start = 0usize;
        if self.url_caret >= max_chars {
            start = self.url_caret + 1 - max_chars;
        }
        let show_end = (start + max_chars).min(self.url_len);
        if self.url_selected && self.url_focus {
            let vis = (show_end - start) as i32;
            gfx::fill_rect(tx - 2, uy + 5, vis * 8 + 4, uh - 10, gfx::c(0x233a57));
        }
        let col = if self.url_focus { C_INK } else { 0xaeb9cb };
        gfx::text(tx, uy + 7, &self.url[start..show_end], gfx::c(col), 1);
        if self.url_focus && !self.url_selected {
            if (crate::uptime() / 500) & 1 == 0 {
                let caret_x = tx + ((self.url_caret - start) as i32) * 8;
                gfx::fill_rect(caret_x, uy + 6, 2, uh - 12, gfx::c(C_AMBER_HI));
            }
        }

        // mode chip
        let (mx, my, mw, mh) = self.mode_rect(sw);
        let (label, dot) = match self.page_kind {
            2 => {
                if self.https {
                    (b"HTTPS".as_slice(), C_GREEN)
                } else {
                    (b"HTTP".as_slice(), C_GREEN)
                }
            }
            1 => (b"FILE".as_slice(), C_BLUE),
            3 => {
                if self.tls {
                    (b"TLS".as_slice(), C_RED)
                } else {
                    (b"ERR".as_slice(), C_RED)
                }
            }
            _ => (b"ABOUT".as_slice(), C_AMBER),
        };
        gfx::fill_round(mx, my, mw, mh, 9, gfx::c(0x2a1f16));
        gfx::circle(mx + 10, my + mh / 2, 3, gfx::c(dot));
        gfx::text(mx + 18, my + 3, label, gfx::c(0xc9d2e2), 1);
    }

    fn draw_nav_btn<F: Fn(i32, i32, u32)>(&self, i: u8, enabled: bool, draw_icon: F) {
        let (x, y, w, h) = self.btn_rect(i);
        if self.hover_btn == i && enabled {
            gfx::fill_round(x, y, w, h, 6, gfx::c(C_HOVER));
        }
        let col = if enabled { C_INK } else { 0x4a5467 };
        draw_icon(x + 10, y + 8, gfx::c(col));
    }

    fn draw_pagebar(&self) {
        let sw = gfx::width();
        let y = TOOLBAR_H;
        gfx::fill_rect(0, y, sw, PAGEBAR_H, gfx::c(C_PAGEBAR));
        gfx::hline(0, y + PAGEBAR_H - 1, sw, gfx::c(0x1a2230));
        gfx::fill_rect(10, y + 7, 2, 12, gfx::c(C_AMBER));
        gfx::text_clip(18, y + 5, &self.title[..self.title_len], gfx::c(0xd3dbe8), (sw / 2 - 28).max(120), 1);
        // right side: load status
        let status = &self.status[..self.status_len];
        let maxw = ((sw / 2).max(180)) as usize;
        let mut n = status.len();
        if n * 8 > maxw {
            n = (maxw / 8).max(0);
        }
        let sx = (sw - 14 - n as i32 * 8).max(sw / 2);
        let col = if self.error {
            C_RED
        } else if self.page_kind == 2 {
            C_GREEN
        } else {
            C_MUTED
        };
        gfx::text(sx, y + 5, &status[..n], gfx::c(col), 1);
    }

    fn draw_status(&self) {
        let sw = gfx::width();
        let sh = gfx::height();
        let y = sh - STATUS_H;
        gfx::fill_rect(0, y, sw, STATUS_H, gfx::c(C_PAGEBAR));
        gfx::hline(0, y, sw, gfx::c(0x1a2230));
        let dot = if self.error {
            C_RED
        } else if self.page_kind == 2 {
            C_GREEN
        } else {
            C_AMBER
        };
        gfx::circle(14, y + 13, 3, gfx::c(dot));
        gfx::text(24, y + 5, b"Ferrum Browser", gfx::c(C_AMBER_HI), 1);
        let mode: &[u8] = match self.page_kind {
            0 => b"| built-in demo",
            1 => b"| local file",
            2 => b"| network",
            _ => b"| error page",
        };
        gfx::text(24 + 14 * 8, y + 5, mode, gfx::c(C_MUTED), 1);
        let mut mid = Buf::<64>::new();
        mid.u64(self.page_bytes as u64);
        mid.push_str(" B");
        if self.page_h > 0 {
            mid.push_str(" | ");
            mid.u64(self.page_h as u64);
            mid.push_str(" px page");
        }
        gfx::text(sw / 2 - 24, y + 5, mid.as_bytes(), gfx::c(C_FAINT), 1);
        if self.clock_len > 0 {
            gfx::text(sw - 14 - self.clock_len as i32 * 8, y + 5, &self.clock[..self.clock_len], gfx::c(C_INK), 1);
        }
    }
}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

fn prefix_ci(s: &[u8], p: &[u8]) -> bool {
    s.len() >= p.len() && eq_ci(&s[..p.len()], p)
}

fn http_origin_end(base: &[u8]) -> usize {
    // Skip "http://" (7) or "https://" (8) and return the index just past the
    // authority, i.e. the first '/' of the path (or the end of the URL).
    let scheme = if prefix_ci(base, b"https://") {
        8
    } else if prefix_ci(base, b"http://") {
        7
    } else if prefix_ci(base, b"file://") {
        7
    } else {
        return 0;
    };
    if base.len() <= scheme {
        return 0;
    }
    let rest = &base[scheme..];
    match rest.iter().position(|&b| b == b'/') {
        Some(i) => scheme + i,
        None => base.len(),
    }
}

fn normalize_path(input: &[u8], out: &mut [u8; 512]) -> usize {
    let mut n = 1usize;
    out[0] = b'/';
    for seg in input.split(|&b| b == b'/') {
        if seg.is_empty() || seg == b"." {
            continue;
        }
        if seg == b".." {
            while n > 1 && out[n - 1] != b'/' {
                n -= 1;
            }
            if n > 1 {
                n -= 1;
            }
            continue;
        }
        if n > 1 {
            if n >= out.len() {
                break;
            }
            out[n] = b'/';
            n += 1;
        }
        if n + seg.len() > out.len() {
            break;
        }
        out[n..n + seg.len()].copy_from_slice(seg);
        n += seg.len();
    }
    n
}

fn resolve_image_url(base: &[u8], src: &[u8], out: &mut Buf<512>) -> bool {
    let src = trim(src);
    if src.is_empty() {
        return false;
    }
    if prefix_ci(src, b"http://") || prefix_ci(src, b"https://") || prefix_ci(src, b"file://") {
        out.push_bytes(src);
        return out.n < 512;
    }
    if src.starts_with(b"//") {
        if prefix_ci(base, b"http://") {
            out.push_str("http:");
            out.push_bytes(src);
            return out.n < 512;
        }
        if prefix_ci(base, b"https://") {
            out.push_str("https:");
            out.push_bytes(src);
            return out.n < 512;
        }
        if prefix_ci(base, b"file://") {
            out.push_str("file:");
            out.push_bytes(src);
            return out.n < 512;
        }
        return false;
    }
    if src[0] == b'/' {
        if prefix_ci(base, b"http://") || prefix_ci(base, b"https://") || prefix_ci(base, b"file://") {
            let p = http_origin_end(base);
            out.push_bytes(&base[..p]);
            out.push_bytes(src);
            return out.n < 512;
        }
        return false;
    }
    if prefix_ci(base, b"http://") || prefix_ci(base, b"https://") {
        let mut arr = [0u8; 512];
        let mut tls = false;
        let n = crate::net::resolve_location(base, src, &mut arr, &mut tls);
        let _ = tls;
        if n == 0 {
            return false;
        }
        out.push_bytes(&arr[..n]);
        return out.n < 512;
    }
    if prefix_ci(base, b"file://") {
        let mut bp = Buf::<512>::new();
        file_path(base, &mut bp);
        let path = bp.as_bytes();
        let mut joined = Buf::<1024>::new();
        if src[0] == b'/' {
            joined.push_bytes(src);
        } else {
            let cut = path.iter().rposition(|&b| b == b'/').map(|i| i + 1).unwrap_or(1);
            joined.push_bytes(&path[..cut.min(path.len())]);
            joined.push_bytes(src);
        }
        let mut norm = [0u8; 512];
        let n = normalize_path(joined.as_bytes(), &mut norm);
        out.push_str("file://");
        out.push_bytes(&norm[..n]);
        return out.n < 512;
    }
    false
}

fn normalize_url(input: &[u8], out: &mut Buf<512>) -> bool {
    let s = trim(input);
    if s.is_empty() {
        out.push_str("about:ferrum");
        return true;
    }
    if s.len() >= 512 {
        return false;
    }
    if prefix_ci(s, b"about:") || prefix_ci(s, b"http://") || prefix_ci(s, b"https://") || prefix_ci(s, b"file://") {
        out.push_bytes(s);
        return true;
    }
    if s.len() >= 2 && &s[..2] == b"//" {
        out.push_str("http:");
        out.push_bytes(s);
        return out.n < 511;
    }
    if s[0] == b'/' {
        out.push_str("file://");
        out.push_bytes(s);
        return out.n < 511;
    }
    let mut colon = None;
    let mut i = 0usize;
    while i < s.len() {
        if s[i] == b'/' {
            break;
        }
        if s[i] == b':' {
            colon = Some(i);
            break;
        }
        i += 1;
    }
    if let Some(c) = colon {
        if c > 0 && c + 1 < s.len() && s[c + 1] == b'/' {
            out.push_bytes(s);
            return out.n < 511;
        }
    }
    out.push_str("http://");
    out.push_bytes(s);
    out.n < 511
}

fn file_path(url: &[u8], out: &mut Buf<512>) -> usize {
    let mut rest = if prefix_ci(url, b"file://") { &url[7..] } else { url };
    if rest.starts_with(b"//") {
        // file://host/path: this kernel has no remote file hosts; treat the
        // rest as a local path.
        rest = &rest[1..];
    }
    if rest.is_empty() {
        out.push(b'/');
        return 1;
    }
    if rest[0] != b'/' {
        out.push(b'/');
    }
    out.push_bytes(rest);
    out.n
}

fn looks_html(d: &[u8]) -> bool {
    let mut i = 0usize;
    while i < d.len() && matches!(d[i], b' ' | b'\t' | b'\r' | b'\n' | 0xef | 0xbb | 0xbf) {
        i += 1;
    }
    if i >= d.len() || d[i] != b'<' || i + 1 >= d.len() {
        return false;
    }
    let b = d[i + 1];
    b.is_ascii_alphabetic() || b == b'!' || b == b'/' || b == b'?'
}

fn title_from_path<const N: usize>(path: &[u8], out: &mut Buf<N>) {
    let p = trim(path);
    let mut end = p.len();
    while end > 0 && p[end - 1] == b'/' {
        end -= 1;
    }
    let mut start = end;
    while start > 0 && p[start - 1] != b'/' {
        start -= 1;
    }
    if end > start {
        out.push_bytes(&p[start..end]);
    } else {
        out.push_str("FerrumOS file");
    }
}

fn title_from_url<const N: usize>(url: &[u8], out: &mut Buf<N>) {
    if prefix_ci(url, b"about:") {
        out.push_str("FerrumOS Browser");
        return;
    }
    let mut start = 0usize;
    if let Some(p) = crate::util::find_ci(url, b"://") {
        start = p + 3;
    }
    let rest = &url[start..];
    // host[:port]/path
    let mut path_start = 0usize;
    while path_start < rest.len() && rest[path_start] != b'/' {
        path_start += 1;
    }
    if path_start >= rest.len() {
        let host = &rest[..path_start];
        out.push_bytes(host);
        return;
    }
    title_from_path(&rest[path_start..], out);
    if out.n == 0 {
        out.push_str("FerrumOS Browser");
    }
}

fn vfs_error(n: isize) -> &'static [u8] {
    match n {
        -3 => b"file not found (ENOENT)",
        -4 => b"invalid file descriptor (EBADF)",
        -1 => b"invalid path (EINVAL)",
        -2 => b"out of memory (ENOMEM)",
        _ => b"the VFS could not read this file",
    }
}

fn target_is_control(dom: &Dom, id: u32) -> bool {
    dom.node(id)
        .map(|n| {
            n.kind == dom::KIND_ELEMENT
                && matches!(
                    n.tag,
                    html::T_INPUT
                        | html::T_TEXTAREA
                        | html::T_SELECT
                        | html::T_BUTTON
                        | html::T_OPTION
                )
        })
        .unwrap_or(false)
}

fn nearest_form(dom: &Dom, mut id: u32) -> Option<u32> {
    let mut guard = 0usize;
    while id != dom::NONE_ID && guard < 9000 {
        if let Some(n) = dom.node(id) {
            if n.kind == dom::KIND_ELEMENT && n.tag == html::T_FORM {
                return Some(id);
            }
            id = n.parent;
        } else {
            break;
        }
        guard += 1;
    }
    None
}

fn key_name(code: u8, scancode: u8, out: &mut [u8; 16]) -> usize {
    let s: &[u8] = match code {
        b'\r' | b'\n' => b"Enter",
        0x08 | 0x7f => b"Backspace",
        0x09 => b"Tab",
        0x1b => b"Escape",
        0x20 => b" ",
        crate::KEY_UP => b"ArrowUp",
        crate::KEY_DOWN => b"ArrowDown",
        crate::KEY_LEFT => b"ArrowLeft",
        crate::KEY_RIGHT => b"ArrowRight",
        _ => match scancode {
            0x49 => b"PageUp",
            0x51 => b"PageDown",
            0x47 => b"Home",
            0x4f => b"End",
            _ => {
                out[0] = code;
                return 1;
            }
        },
    };
    let n = s.len().min(out.len());
    out[..n].copy_from_slice(&s[..n]);
    n
}

fn draw_image_placeholder(x: i32, y: i32, w: i32, h: i32, radius: i32, alt: &[u8]) {
    if w <= 0 || h <= 0 {
        return;
    }
    gfx::fill_round(x, y, w, h, radius.max(2), gfx::c(0x0b1119));
    gfx::round_outline(x, y, w, h, radius.max(2), gfx::c(0x2c3a50));
    // subtle grid
    let mut gx = x + 24;
    while gx < x + w - 8 {
        gfx::vline(gx, y + 10, (h - 20).max(1), gfx::c(0x111926));
        gx += 48;
    }
    // sun
    gfx::circle(x + w - 30, y + 24, 7, gfx::c(0xe8a33d));
    // mountains
    let base = y + h - 26;
    gfx::triangle_up(x + w / 4, base, (h / 3).clamp(8, 26), gfx::c(0x2d4762));
    gfx::triangle_up(x + w / 2, base, (h / 2).clamp(10, 34), gfx::c(0x35566f));
    gfx::fill_rect(x + 14, base + 1, w - 28, 2, gfx::c(0x223348));
    gfx::text(x + 14, y + h - 18, b"IMG", gfx::c(C_AMBER), 1);
    if !alt.is_empty() {
        gfx::text_clip(x + 46, y + h - 18, alt, gfx::c(C_MUTED), w - 60, 1);
    }
}

/// Size formatting used by the page bar/status messages.
#[allow(dead_code)]
fn size_str(v: u64) -> Buf<24> {
    let mut b = Buf::new();
    if v < 1024 {
        b.u64(v);
        b.push_str(" B");
    } else if v < 1024 * 1024 {
        let x = v * 10 / 1024;
        b.u64(x / 10);
        b.push(b'.');
        b.u64(x % 10);
        b.push_str(" KiB");
    } else {
        let x = v * 10 / (1024 * 1024);
        b.u64(x / 10);
        b.push(b'.');
        b.u64(x % 10);
        b.push_str(" MiB");
    }
    b
}

// Keep the compiler aware that NONE is part of the HTML contract even though
// traversal uses it implicitly through node fields.
#[allow(dead_code)]
const _NONE: u16 = NONE;

// `starts_with` is used by readers of this module as a utility; reference it
// once so the import stays intentional.
#[allow(dead_code)]
fn _starts(a: &[u8], b: &[u8]) -> bool {
    starts_with(a, b)
}
