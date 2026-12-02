// The native webview host component.
//
// One chrome-less xdg_toplevel view backed by the browser engine modules
// (`html`, `dom`, `css`, `layout`, `boajs`, `image`, `net`, `tls`).  This file
// owns only application-host concerns: page loading and history, input
// routing, the system text clipboard, the bounded JS<->native bridge, the
// error page and shutdown.  It intentionally has no tabs, address bar,
// bookmarks or browser chrome.

use alloc::string::{String, ToString};

use crate::dom::{self, Dom};
use crate::gfx;
use crate::html::{self, Node};
use crate::image;
use crate::js;
use crate::layout::{self, Cmd, C_IMG, C_OUTLINE, C_ROUND_OUTLINE, C_TEXT, F_BOLD, F_ITALIC, F_UNDERLINE};
use crate::page;
use crate::util::{find_ci, trim, Buf};
use crate::wayland;

const HTML_CAP: usize = 1_200_000;
const TEXT_CAP: usize = 512_000;
const ATTR_CAP: usize = 512_000;
const NODE_CAP: usize = 8192;
const HISTORY_MAX: usize = 16;
const NATIVE_MESSAGE: &[u8] = b"hello-from-native";

const C_PAGE: u32 = 0xffffff;
const C_HOVER: u32 = 0x0b6bcb;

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

#[derive(Clone, Copy)]
struct Hist {
    url: [u8; 512],
    len: u16,
    scroll: i32,
}

impl Hist {
    const fn new() -> Self {
        Hist { url: [0; 512], len: 0, scroll: 0 }
    }
}

pub struct Webview {
    cx: i32,
    cy: i32,
    last_buttons: u8,

    current: [u8; 512],
    current_len: usize,
    title: [u8; 128],
    title_len: usize,

    hist: [Hist; HISTORY_MAX],
    hist_n: usize,
    hist_pos: usize,

    scroll: i32,
    max_scroll: i32,
    page_h: i32,
    page_nodes: usize,
    page_body: u16,

    dom: Option<Dom>,
    focused_input: u32,
    select_all: bool,
    hover_link: u16,

    dirty: bool,
    pub quit: bool,
}

impl Webview {
    pub const fn new() -> Self {
        Webview {
            cx: 0,
            cy: 0,
            last_buttons: 0,
            current: [0; 512],
            current_len: 0,
            title: [0; 128],
            title_len: 0,
            hist: [Hist::new(); HISTORY_MAX],
            hist_n: 0,
            hist_pos: 0,
            scroll: 0,
            max_scroll: 0,
            page_h: 0,
            page_nodes: 0,
            page_body: 0,
            dom: None,
            focused_input: u32::MAX,
            select_all: false,
            hover_link: 0,
            dirty: true,
            quit: false,
        }
    }

    pub fn start(&mut self, initial: &[u8]) {
        self.cx = gfx::width() / 2;
        self.cy = gfx::height() / 2;
        self.dom = Some(Dom::new());
        let url: &[u8] = if initial.is_empty() { b"about:blank" } else { initial };
        self.navigate(url, true);
        log(&{
            let mut b = Buf::<160>::new();
            b.push_str("start viewport=");
            b.i64(gfx::width() as i64);
            b.push(b'x');
            b.i64(gfx::height() as i64);
            b
        }.as_bytes());
    }

    pub fn on_resize(&mut self, w: i32, h: i32) {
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
        log(&{
            let mut b = Buf::<96>::new();
            b.push_str("resize=");
            b.i64(w as i64);
            b.push(b'x');
            b.i64(h as i64);
            b
        }.as_bytes());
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
        }; 32];
        loop {
            if let Some((w, h)) = wayland::pump_resize() {
                self.on_resize(w, h);
            }
            if wayland::resize_pending() {
                let n = wayland::poll(&mut events, 2);
                for ev in events.iter().take(n.max(0) as usize) {
                    self.handle(ev);
                }
                if wayland::close_requested() {
                    self.quit = true;
                }
                if let Some((w, h)) = wayland::pump_resize() {
                    self.on_resize(w, h);
                }
                if self.quit {
                    log(b"exit status=0");
                    return 0;
                }
                continue;
            }
            let mut wait = if self.dirty { 0 } else { self.next_wait_ms() };
            if wayland::present_blocked() {
                wait = wait.min(2);
            }
            let n = wayland::poll(&mut events, wait);
            for ev in events.iter().take(n.max(0) as usize) {
                self.handle(ev);
            }
            if wayland::close_requested() {
                self.quit = true;
            }
            if let Some((w, h)) = wayland::pump_resize() {
                self.on_resize(w, h);
            }
            if self.quit {
                log(b"exit status=0");
                return 0;
            }

            if let Some(dom) = self.dom.as_mut() {
                let _ = js::tick(dom, crate::uptime());
            }
            if js::take_dirty() {
                self.relayout();
            }
            if self.drain_bridge() {
                self.dirty = true;
            }
            if self.dirty && wayland::begin_frame() {
                let dmg = gfx::Damage::full();
                self.draw(dmg);
                wayland::present(dmg);
                self.dirty = false;
            }
        }
    }

    fn next_wait_ms(&self) -> u64 {
        let now = crate::uptime();
        let mut wait = 500u64;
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
            self.show_error(
                b"Invalid URL",
                b"Could not open that address",
                b"The address is empty or longer than 511 bytes.",
                b"Pass a file:// or http(s):// URL to /bin/webview.",
                input,
            );
            log(b"load error kind=url title=Invalid URL");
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
        self.load(norm.as_bytes());
    }

    fn go_back(&mut self) -> bool {
        if self.hist_pos == 0 || self.hist_n == 0 {
            log(b"history back none");
            return false;
        }
        log(&{
            let mut b = Buf::<96>::new();
            b.push_str("history back begin pos=");
            b.i64(self.hist_pos as i64);
            b.push_str(" n=");
            b.i64(self.hist_n as i64);
            b
        }.as_bytes());
        self.hist[self.hist_pos].scroll = self.scroll;
        self.hist_pos -= 1;
        let h = self.hist[self.hist_pos];
        let n = h.len as usize;
        let mut url = [0u8; 512];
        url[..n].copy_from_slice(&h.url[..n]);
        self.load(&url[..n]);
        self.scroll = h.scroll.clamp(0, self.max_scroll);
        self.dirty = true;
        log(b"back");
        true
    }

    fn set_current(&mut self, url: &[u8]) {
        let n = url.len().min(511);
        self.current[..n].copy_from_slice(&url[..n]);
        self.current_len = n;
        if self.hist_n > 0 {
            let h = &mut self.hist[self.hist_pos];
            h.len = n as u16;
            h.url[..n].copy_from_slice(&url[..n]);
        }
    }

    fn load(&mut self, url: &[u8]) {
        self.set_current(url);
        self.scroll = 0;
        self.focused_input = u32::MAX;
        self.select_all = false;
        let mut kind = 0u8;
        let mut err = false;
        let mut status = 0u16;
        let len: usize;

        if prefix_ci(url, b"file://") {
            let mut path = Buf::<512>::new();
            file_path(url, &mut path);
            let n = {
                let d = bulk();
                crate::fs::read_file(path.as_bytes(), d)
            };
            kind = 1;
            if n < 0 {
                err = true;
                len = page::put_app_error(
                    bulk(),
                    b"FERRUM WEBVIEW",
                    b"File not found",
                    b"Could not open this file",
                    vfs_error(n),
                    b"Check the path. This view can open files under the read-only initrd or the writable /disk mount.",
                    url,
                );
                self.log_load_error("file", b"File not found", vfs_error(n), url);
            } else {
                let n = n as usize;
                if looks_html(&bulk()[..n]) {
                    len = n;
                } else {
                    let mut title = Buf::<96>::new();
                    title_from_path(path.as_bytes(), &mut title);
                    len = page::wrap_plain(bulk(), n, title.as_bytes(), n);
                }
            }
        } else if prefix_ci(url, b"http://") || prefix_ci(url, b"https://") {
            let res = {
                let d = bulk();
                crate::net::http_get(url, d)
            };
            kind = 2;
            status = res.status;
            if res.err != 0 || res.body_len == 0 {
                err = true;
                let (title, heading, detail) = if res.err == crate::net::E_TLS {
                    (b"TLS connection failed".as_slice(), b"Secure connection failed".as_slice(), res.tls_message())
                } else {
                    (b"Network error".as_slice(), b"Could not load the page".as_slice(), crate::net::err_str(res.err))
                };
                len = page::put_app_error(
                    bulk(),
                    b"FERRUM WEBVIEW",
                    title,
                    heading,
                    detail,
                    b"The view stayed on the requested URL and did not invent or cache page content. Check the network and try again.",
                    url,
                );
                self.log_load_error("http", title, detail, url);
            } else if res.status >= 400 {
                err = true;
                let mut detail = Buf::<96>::new();
                detail.push_str("The server returned HTTP ");
                detail.u64(res.status as u64);
                if res.reason_len > 0 {
                    detail.push(b' ');
                    detail.push_bytes(&res.reason[..res.reason_len]);
                }
                len = page::put_app_error(
                    bulk(),
                    b"FERRUM WEBVIEW",
                    b"HTTP error",
                    b"The server rejected the request",
                    detail.as_bytes(),
                    b"The response body was replaced by this bounded error page.",
                    url,
                );
                self.log_load_error("http", b"HTTP error", detail.as_bytes(), url);
            } else {
                let final_len = res.final_len;
                if final_len > 0 && final_len <= 512 {
                    self.set_current(res.final_url());
                }
                let ct = res.content_type();
                let plain = find_ci(ct, b"text/plain").is_some();
                let mut n = res.body_len;
                if !plain && !looks_html(&bulk()[..n]) {
                    let mut title = Buf::<96>::new();
                    title_from_url(&self.current[..self.current_len], &mut title);
                    n = page::wrap_plain(bulk(), n, title.as_bytes(), n);
                }
                len = n;
            }
        } else if eq_ci(url, b"about:blank") {
            kind = 0;
            const BLANK: &[u8] = b"<!doctype html><html><head><title>about:blank</title><style>body{background-color:#ffffff;color:#1b1f24;margin:0;}</style></head><body></body></html>";
            let d = bulk();
            let n = BLANK.len().min(d.len());
            d[..n].copy_from_slice(&BLANK[..n]);
            len = n;
        } else {
            err = true;
            len = page::put_app_error(
                bulk(),
                b"FERRUM WEBVIEW",
                b"Unsupported URL scheme",
                b"Only file, http and https are supported",
                b"This component is not a general scheme handler.",
                b"Use a file:// document or an http(s):// page.",
                url,
            );
            self.log_load_error("url", b"Unsupported URL scheme", b"unsupported scheme", url);
        }

        self.render_page(len);
        if !err {
            self.log_load_ok(kind, status, len, url);
        }
        self.dirty = true;
    }

    fn log_load_ok(&self, kind: u8, status: u16, len: usize, url: &[u8]) {
        let mut b = Buf::<768>::new();
        b.push_str("load ok kind=");
        b.push_str(match kind {
            0 => "about",
            1 => "file",
            _ => "http",
        });
        if kind == 2 {
            b.push_str(" status=");
            b.u64(status as u64);
        }
        b.push_str(" bytes=");
        b.u64(len as u64);
        b.push_str(" title=");
        b.push_bytes(&self.title[..self.title_len]);
        b.push_str(" url=");
        b.push_bytes(url);
        emit(b.as_bytes());
    }

    fn log_load_error(&self, kind: &str, title: &[u8], detail: &[u8], url: &[u8]) {
        let mut b = Buf::<768>::new();
        b.push_str("load error kind=");
        b.push_str(kind);
        b.push_str(" title=");
        b.push_bytes(title);
        b.push_str(" detail=");
        b.push_bytes(detail);
        b.push_str(" url=");
        b.push_bytes(url);
        emit(b.as_bytes());
    }

    fn show_error(&mut self, title: &[u8], heading: &[u8], detail: &[u8], hint: &[u8], url: &[u8]) {
        let len = page::put_app_error(
            bulk(),
            b"FERRUM WEBVIEW",
            title,
            heading,
            detail,
            hint,
            url,
        );
        self.render_page(len);
        self.dirty = true;
    }

    // -----------------------------------------------------------------------
    // page pipeline
    // -----------------------------------------------------------------------

    fn render_page(&mut self, len: usize) {
        let len = len.min(HTML_CAP);
        if self.dom.is_none() {
            self.dom = Some(Dom::new());
        }
        js::reset();
        {
            let dom = self.dom.as_mut().unwrap();
            let _ = {
                let d = bulk();
                html::parse(&d[..len], dom)
            };
        }
        self.inline_external_stylesheets();
        self.inline_external_scripts();
        let stats = {
            let dom = self.dom.as_mut().unwrap();
            {
                let sheet = crate::css::parse_style_blocks(dom);
                sheet.resolve(dom);
            }
            let stats = js::run_document(dom);
            let _ = js::run_timers(dom, crate::uptime(), true);
            let delivered = js::deliver_native_message(dom, core::str::from_utf8(NATIVE_MESSAGE).unwrap_or(""));
            if delivered {
                log(b"bridge native->js msg=hello-from-native");
            } else {
                log(b"bridge native->js no-handler");
            }
            let _ = js::take_dirty();
            stats
        };
        let flat = {
            let dom = self.dom.as_mut().unwrap();
            let sheet = crate::css::parse_style_blocks(dom);
            sheet.resolve(dom);
            dom.flatten(nodes_mut(), texts_mut(), attrs_mut())
        };
        self.page_nodes = flat.count;
        self.page_body = flat.body;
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
            title.push_str("Ferrum Webview");
        }
        self.title_len = title.n.min(127);
        self.title[..self.title_len].copy_from_slice(&title.d[..self.title_len]);
        wayland::set_title(&self.title[..self.title_len]);

        image::begin_page();
        self.load_images(flat.count);
        self.layout_flat();
        log(&{
            let mut b = Buf::<160>::new();
            b.push_str("js scripts=");
            b.u64(stats.scripts as u64);
            b.push_str(" mutations=");
            b.u64(stats.mutations as u64);
            b.push_str(" errors=");
            b.u64(stats.errors as u64);
            b.push_str(" nodes=");
            b.u64(self.page_nodes as u64);
            b.push_str(" page_h=");
            b.i64(self.page_h as i64);
            b
        }.as_bytes());
        self.log_targets();
    }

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
        self.layout_flat();
        self.dirty = true;
    }

    fn layout_flat(&mut self) {
        let sw = gfx::width();
        let cw = (sw - 64).clamp(320, 1060);
        let left = (sw - cw) / 2;
        let h = layout::run(
            nodes_ref(),
            texts(),
            attrs(),
            self.page_body,
            left,
            cw,
        );
        layout::bind_images();
        self.page_h = h;
        self.max_scroll = (h - gfx::height()).max(0);
        self.scroll = self.scroll.clamp(0, self.max_scroll);
    }

    fn load_images(&mut self, count: usize) {
        const MAX_LOADS: usize = 16;
        let nodes = nodes_ref();
        let d = attrs();
        let mut any = false;
        let mut i = 0usize;
        while i < count && i < NODE_CAP {
            let n = nodes[i];
            if n.kind == html::KIND_ELEM && n.tag == html::T_IMG && n.src_len > 0 {
                any = true;
                break;
            }
            i += 1;
        }
        if !any {
            return;
        }
        if !image::init() {
            log(b"image cache mmap failed; placeholders only");
            return;
        }
        let mut attempts = 0usize;
        i = 0;
        while i < count && i < NODE_CAP {
            let n = nodes[i];
            if n.kind != html::KIND_ELEM || n.tag != html::T_IMG || n.src_len == 0 {
                i += 1;
                continue;
            }
            if attempts >= MAX_LOADS {
                i += 1;
                continue;
            }
            attempts += 1;
            let off = n.src_off as usize;
            let len = n.src_len as usize;
            if off >= d.len() || off.saturating_add(len) > d.len() {
                i += 1;
                continue;
            }
            let src = &d[off..off + len];
            let mut url = Buf::<512>::new();
            if !resolve_resource_url(&self.current[..self.current_len], src, &mut url) {
                i += 1;
                continue;
            }
            match image::load_url(url.as_bytes()) {
                Ok(id) => image::set_node(i as u16, id),
                Err(_) => {}
            }
            i += 1;
        }
    }

    fn inline_external_stylesheets(&mut self) {
        let base_n = self.current_len.min(512);
        let mut base = [0u8; 512];
        base[..base_n].copy_from_slice(&self.current[..base_n]);
        let links = match self.dom.as_ref() {
            Some(dom) => dom.external_stylesheets(),
            None => return,
        };
        for (id, href) in links {
            let mut url = Buf::<512>::new();
            if !resolve_resource_url(&base[..base_n], href.as_bytes(), &mut url) {
                continue;
            }
            let text = if prefix_ci(url.as_bytes(), b"file://") {
                let mut path = Buf::<512>::new();
                file_path(url.as_bytes(), &mut path);
                let n = {
                    let d = bulk();
                    crate::fs::read_file(path.as_bytes(), d)
                };
                if n < 0 {
                    continue;
                }
                core::str::from_utf8(&bulk()[..n as usize]).ok().map(|s| s.to_string())
            } else if prefix_ci(url.as_bytes(), b"http://")
                || prefix_ci(url.as_bytes(), b"https://")
            {
                let res = {
                    let d = bulk();
                    crate::net::http_get(url.as_bytes(), d)
                };
                if res.err != 0 || res.body_len == 0 || res.status >= 400 {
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

    fn inline_external_scripts(&mut self) {
        let base_n = self.current_len.min(512);
        let mut base = [0u8; 512];
        base[..base_n].copy_from_slice(&self.current[..base_n]);
        let scripts = match self.dom.as_ref() {
            Some(dom) => dom.external_scripts(),
            None => return,
        };
        for (id, src) in scripts {
            let mut url = Buf::<512>::new();
            if !resolve_resource_url(&base[..base_n], src.as_bytes(), &mut url) {
                continue;
            }
            let text = if prefix_ci(url.as_bytes(), b"file://") {
                let mut path = Buf::<512>::new();
                file_path(url.as_bytes(), &mut path);
                let n = {
                    let d = bulk();
                    crate::fs::read_file(path.as_bytes(), d)
                };
                if n < 0 {
                    continue;
                }
                let d = bulk();
                core::str::from_utf8(&d[..n as usize]).ok().map(|s| s.to_string())
            } else if prefix_ci(url.as_bytes(), b"http://")
                || prefix_ci(url.as_bytes(), b"https://")
            {
                let res = {
                    let d = bulk();
                    crate::net::http_get(url.as_bytes(), d)
                };
                if res.err != 0 || res.body_len == 0 || res.status >= 400 {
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

    fn log_targets(&self) {
        let cmds = layout::cmds();
        let nodes = nodes_ref();
        let d = attrs();
        let mut shown = 0usize;
        let mut i = 0usize;
        while i < self.page_nodes && i < NODE_CAP && shown < 12 {
            let n = nodes[i];
            let is_link = n.kind == html::KIND_ELEM && n.tag == html::T_A && n.href_len > 0;
            let is_control = n.kind == html::KIND_ELEM
                && matches!(n.tag, html::T_INPUT | html::T_TEXTAREA | html::T_BUTTON);
            if !is_link && !is_control {
                i += 1;
                continue;
            }
            let mut found: Option<&Cmd> = None;
            for c in cmds {
                if is_link {
                    if c.link as usize == i && (c.kind == C_TEXT || c.w > 0) {
                        found = Some(c);
                        break;
                    }
                } else if c.dom == n.dom_id {
                    found = Some(c);
                    break;
                }
            }
            if found.is_none() && is_control {
                // A <button> is laid out as one control box now, but keep a
                // descendant fallback for custom controls that paint only text.
                for c in cmds {
                    if c.dom == u32::MAX {
                        continue;
                    }
                    let mut j = 0usize;
                    while j < self.page_nodes && j < NODE_CAP {
                        if nodes[j].dom_id == c.dom {
                            let mut p = nodes[j].parent;
                            let mut guard = 0usize;
                            while p != html::NONE && guard < 64 {
                                if p as usize == i {
                                    found = Some(c);
                                    break;
                                }
                                p = nodes[p as usize].parent;
                                guard += 1;
                            }
                            break;
                        }
                        j += 1;
                    }
                    if found.is_some() {
                        break;
                    }
                }
            }
            let Some(c) = found else {
                i += 1;
                continue;
            };
            let mut b = Buf::<360>::new();
            b.push_str("target tag=");
            b.push_str(match n.tag {
                html::T_A => "a",
                html::T_INPUT => "input",
                html::T_TEXTAREA => "textarea",
                html::T_BUTTON => "button",
                _ => "?",
            });
            b.push_str(" x=");
            b.i64(c.x as i64);
            b.push_str(" y=");
            b.i64(c.y as i64);
            b.push_str(" w=");
            b.i64(c.w as i64);
            b.push_str(" h=");
            b.i64(c.h as i64);
            if is_link {
                b.push_str(" href=");
                let off = n.href_off as usize;
                let len = n.href_len as usize;
                if off < d.len() && off.saturating_add(len) <= d.len() {
                    b.push_bytes(&d[off..off + len]);
                }
            }
            emit(b.as_bytes());
            shown += 1;
            i += 1;
        }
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
            }
            self.last_buttons = ev.buttons;
            let hover = if left { 0 } else { self.link_at(self.cx, self.cy) };
            if hover != self.hover_link {
                self.hover_link = hover;
                self.dirty = true;
            }
        } else if ev.kind == crate::EV_SCROLL {
            if ev.dy != 0 {
                self.scroll_by(ev.dy as i32);
            }
        } else if ev.kind == crate::EV_KEY && ev.pressed != 0 {
            self.key(ev.code, ev.scancode);
        }
    }

    fn press(&mut self) {
        let target = self.node_at(self.cx, self.cy);
        let mut prevented = false;
        let mut element = u32::MAX;
        if let Some(dom) = self.dom.as_mut() {
            if target != u32::MAX {
                element = dom.parent_element(target);
                if target_is_control(dom, target) {
                    element = target;
                }
                prevented = js::dispatch(dom, target, b"click", b"");
            }
            if !prevented && element != u32::MAX && target_is_control(dom, element) {
                self.focused_input = element;
                self.select_all = false;
                let ty = dom.attr(element, "type").unwrap_or("");
                if ty.eq_ignore_ascii_case("checkbox") {
                    let now = !dom.checked(element);
                    dom.set_checked(element, now);
                } else if ty.eq_ignore_ascii_case("submit") {
                    if let Some(form) = nearest_form(dom, element) {
                        prevented = js::dispatch(dom, form, b"submit", b"");
                    }
                }
            } else {
                self.focused_input = u32::MAX;
                self.select_all = false;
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
            }
        }
        self.dirty = true;
    }

    fn node_at(&self, mx: i32, my: i32) -> u32 {
        let cmds = layout::cmds();
        let mut i = cmds.len();
        while i > 0 {
            i -= 1;
            let c = &cmds[i];
            if c.dom == u32::MAX {
                continue;
            }
            let sy = c.y - self.scroll;
            if mx >= c.x && mx < c.x + c.w.max(1) && my >= sy && my < sy + c.h.max(1) {
                return c.dom;
            }
        }
        u32::MAX
    }

    fn link_at(&self, mx: i32, my: i32) -> u16 {
        let cmds = layout::cmds();
        let mut i = cmds.len();
        while i > 0 {
            i -= 1;
            let c = &cmds[i];
            if c.link == 0 || c.kind != C_TEXT {
                continue;
            }
            let sy = c.y - self.scroll;
            if mx >= c.x && mx < c.x + c.w.max(2) && my >= sy && my < sy + c.h.max(8) {
                return c.link;
            }
        }
        0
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
        if !resolve_href(&self.current[..self.current_len], href, &mut target) {
            return;
        }
        let mut url = [0u8; 512];
        let n = target.n.min(511);
        url[..n].copy_from_slice(&target.d[..n]);
        self.navigate(&url[..n], true);
    }

    fn key(&mut self, code: u8, scancode: u8) {
        if code == 0x11 {
            self.quit = true;
            return;
        }
        if code == 0x03 {
            self.copy_clipboard();
            return;
        }
        if code == 0x16 {
            self.paste_clipboard();
            return;
        }
        if code == 0x01 {
            if self.focused_input != u32::MAX {
                self.select_all = true;
            }
            return;
        }
        if self.focused_input != u32::MAX && self.input_key(code, scancode) {
            return;
        }
        if code == 0x1b {
            self.quit = true;
            return;
        }
        if code == 0x08 || code == 0x7f {
            log(&{
                let mut b = Buf::<96>::new();
                b.push_str("key backspace pos=");
                b.i64(self.hist_pos as i64);
                b.push_str(" n=");
                b.i64(self.hist_n as i64);
                b.push_str(" focus=");
                b.i64(self.focused_input as i64);
                b
            }.as_bytes());
            if self.go_back() {
                return;
            }
        }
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
            0x49 => self.scroll_by(-(gfx::height() as i32) * 4 / 5),
            0x51 => self.scroll_by(gfx::height() as i32 * 4 / 5),
            0x47 => self.scroll_to(0),
            0x4f => self.scroll_to(self.max_scroll),
            _ => match code {
                crate::KEY_UP => self.scroll_by(-56),
                crate::KEY_DOWN => self.scroll_by(56),
                b' ' => self.scroll_by(gfx::height() as i32 * 4 / 5),
                _ => {}
            },
        }
    }

    fn input_key(&mut self, code: u8, scancode: u8) -> bool {
        let target = self.focused_input;
        if target == u32::MAX {
            return false;
        }
        let mut val = String::new();
        let mut is_text = false;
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
            let prevented = js::dispatch(dom, target, b"keydown", &kb[..kn]);
            if prevented {
                if js::take_dirty() {
                    self.relayout();
                }
                return true;
            }
        }
        let mut changed = false;
        if code == 0x0d || code == 0x0a {
            if let Some(dom) = self.dom.as_mut() {
                if let Some(form) = nearest_form(dom, target) {
                    let _ = js::dispatch(dom, form, b"submit", b"");
                }
            }
            changed = true;
        } else if code == 0x08 || code == 0x7f {
            if self.select_all {
                val.clear();
                self.select_all = false;
            } else {
                let _ = val.pop();
            }
            changed = true;
        } else if (0x20..=0x7e).contains(&code) {
            if self.select_all || val.len() >= 512 {
                val.clear();
                self.select_all = false;
            }
            val.push(code as char);
            changed = true;
        }
        if changed {
            if let Some(dom) = self.dom.as_mut() {
                dom.set_form_value(target, &val);
                let _ = js::dispatch(dom, target, b"input", b"");
            }
            let _ = js::take_dirty();
            self.relayout();
            self.dirty = true;
        }
        changed
    }

    fn scroll_by(&mut self, d: i32) {
        self.scroll_to(self.scroll + d);
    }

    fn scroll_to(&mut self, v: i32) {
        let v = v.clamp(0, self.max_scroll);
        if v == self.scroll {
            return;
        }
        self.scroll = v;
        self.dirty = true;
        log(&{
            let mut b = Buf::<64>::new();
            b.push_str("scroll=");
            b.i64(v as i64);
            b.push_str(" max=");
            b.i64(self.max_scroll as i64);
            b
        }.as_bytes());
    }

    // -----------------------------------------------------------------------
    // clipboard and JS bridge
    // -----------------------------------------------------------------------

    fn copy_clipboard(&mut self) {
        let mut text = String::new();
        let mut source = "page";
        if let Some(dom) = self.dom.as_ref() {
            if self.focused_input != u32::MAX {
                if let Some(v) = dom.form_value(self.focused_input) {
                    text.push_str(&v);
                    source = "input";
                }
            }
            if text.is_empty() {
                text.push_str(&dom.text_content(dom.body_id()));
            }
        }
        let bytes = text.as_bytes();
        let take = bytes.len().min(4096);
        let rc = crate::clipboard_set(&bytes[..take]);
        log(&{
            let mut b = Buf::<160>::new();
            b.push_str("clipboard copy source=");
            b.push_str(source);
            b.push_str(" bytes=");
            b.i64(rc.max(0) as i64);
            b.push_str(" text=");
            preview(&mut b, &bytes[..take]);
            b
        }.as_bytes());
    }

    fn paste_clipboard(&mut self) {
        let target = self.focused_input;
        if target == u32::MAX {
            log(b"clipboard paste ignored=no-text-control");
            return;
        }
        let mut buf = [0u8; 4096];
        let n = crate::clipboard_get(&mut buf);
        if n <= 0 {
            log(b"clipboard paste bytes=0");
            return;
        }
        let n = n as usize;
        let Ok(text) = core::str::from_utf8(&buf[..n]) else {
            log(b"clipboard paste rejected=not-utf8");
            return;
        };
        let mut val = String::new();
        let mut is_text = false;
        if let Some(dom) = self.dom.as_ref() {
            if let Some(node) = dom.node(target) {
                is_text = node.tag == html::T_INPUT || node.tag == html::T_TEXTAREA;
            }
        }
        if !is_text {
            log(b"clipboard paste ignored=no-text-control");
            return;
        }
        val.push_str(text);
        self.select_all = false;
        if let Some(dom) = self.dom.as_mut() {
            dom.set_form_value(target, &val);
            let _ = js::dispatch(dom, target, b"input", b"");
        }
        let _ = js::take_dirty();
        self.relayout();
        log(&{
            let mut b = Buf::<160>::new();
            b.push_str("clipboard paste bytes=");
            b.i64(n as i64);
            b.push_str(" text=");
            preview(&mut b, &buf[..n]);
            b
        }.as_bytes());
    }

    fn drain_bridge(&mut self) -> bool {
        let mut any = false;
        while let Some(msg) = js::take_host_message() {
            any = true;
            log(&{
                let mut b = Buf::<256>::new();
                b.push_str("bridge js->native msg=");
                b.push_bytes(msg.as_bytes());
                b
            }.as_bytes());
        }
        any
    }

    // -----------------------------------------------------------------------
    // drawing
    // -----------------------------------------------------------------------

    fn draw(&self, dmg: gfx::Damage) {
        if !gfx::ready() || dmg.is_empty() {
            return;
        }
        gfx::set_clip(dmg.x0, dmg.y0, dmg.w(), dmg.h());
        let mut page_bg = gfx::c(C_PAGE);
        if self.page_nodes > 0 && (self.page_body as usize) < self.page_nodes {
            let st = nodes_ref()[self.page_body as usize].style;
            if st.bg_set {
                page_bg = gfx::c(st.bg);
            }
        }
        gfx::fill_rect(0, 0, gfx::width(), gfx::height(), page_bg);
        gfx::clip_with(0, 0, gfx::width(), gfx::height());
        let cmds = layout::cmds();
        let text = texts();
        let d = attrs();
        for cmd in cmds {
            let sy = cmd.y - self.scroll;
            if sy + cmd.h < 0 || sy > gfx::height() {
                continue;
            }
            let x1 = cmd.x + cmd.w.max(2);
            if x1 < dmg.x0 || cmd.x > dmg.x1 {
                continue;
            }
            self.draw_cmd(cmd, cmd.x, sy, text, d);
        }
        gfx::set_clip(dmg.x0, dmg.y0, dmg.w(), dmg.h());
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
                    gfx::c(C_HOVER)
                } else {
                    gfx::c(cmd.color)
                };
                let bold = cmd.flags & F_BOLD != 0;
                let italic = cmd.flags & F_ITALIC != 0;
                gfx::text_styled(x, y, s, color, cmd.scale as i32, bold, italic);
                if cmd.flags & F_UNDERLINE != 0 {
                    let uy = y + 16 * cmd.scale as i32 + 1;
                    gfx::fill_rect(x, uy, cmd.w, 1, color);
                    if hovered {
                        gfx::fill_rect(x, uy + 1, cmd.w, 1, color);
                    }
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
}

fn preview(out: &mut Buf<160>, data: &[u8]) {
    for &b in data.iter().take(64) {
        if b >= 0x20 && b < 0x7f {
            out.push(b);
        } else {
            out.push(b'.');
        }
    }
}

fn log(s: &[u8]) {
    let mut out = Buf::<1200>::new();
    out.push_str("[webview] ");
    out.push_bytes(s);
    out.push(b'\n');
    crate::write_all(1, out.as_bytes());
}

fn emit(line: &[u8]) {
    let mut out = Buf::<1200>::new();
    out.push_str("[webview] ");
    out.push_bytes(line);
    out.push(b'\n');
    crate::write_all(1, out.as_bytes());
}

fn draw_image_placeholder(x: i32, y: i32, w: i32, h: i32, radius: i32, alt: &[u8]) {
    if w <= 0 || h <= 0 {
        return;
    }
    gfx::fill_round(x, y, w, h, radius.max(2), gfx::c(0xf1f4f8));
    gfx::round_outline(x, y, w, h, radius.max(2), gfx::c(0xc9d3df));
    gfx::text(x + 8, y + (h - 16).max(2) / 2, alt, gfx::c(0x657184), 1);
}

// ---------------------------------------------------------------------------
// URL and page helpers (the browser's bounded scheme rules)
// ---------------------------------------------------------------------------

fn normalize_url(input: &[u8], out: &mut Buf<512>) -> bool {
    let s = trim(input);
    if s.is_empty() {
        out.push_str("about:blank");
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
    out.push_str("http://");
    out.push_bytes(s);
    out.n < 511
}

fn file_path(url: &[u8], out: &mut Buf<512>) -> usize {
    let mut rest = if prefix_ci(url, b"file://") { &url[7..] } else { url };
    if rest.starts_with(b"//") {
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
        out.push_str("Ferrum Webview");
    }
}

fn title_from_url<const N: usize>(url: &[u8], out: &mut Buf<N>) {
    if prefix_ci(url, b"about:") {
        out.push_str("Ferrum Webview");
        return;
    }
    let mut start = 0usize;
    if let Some(p) = find_ci(url, b"://") {
        start = p + 3;
    }
    let rest = &url[start..];
    let mut path_start = 0usize;
    while path_start < rest.len() && rest[path_start] != b'/' {
        path_start += 1;
    }
    if path_start >= rest.len() {
        out.push_bytes(&rest[..path_start]);
        return;
    }
    title_from_path(&rest[path_start..], out);
    if out.n == 0 {
        out.push_str("Ferrum Webview");
    }
}

fn prefix_ci(s: &[u8], p: &[u8]) -> bool {
    s.len() >= p.len() && s[..p.len()].eq_ignore_ascii_case(p)
}

fn eq_ci(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.eq_ignore_ascii_case(b)
}

fn http_origin_end(base: &[u8]) -> usize {
    let mut i = 0usize;
    while i < base.len() && base[i] != b':' {
        i += 1;
    }
    if i + 2 >= base.len() || base[i + 1] != b'/' || base[i + 2] != b'/' {
        return 0;
    }
    i += 3;
    while i < base.len() && base[i] != b'/' {
        i += 1;
    }
    i
}

fn normalize_path(path: &[u8], out: &mut [u8]) -> usize {
    let mut n = 0usize;
    let mut i = 0usize;
    while i < path.len() {
        while i < path.len() && path[i] == b'/' {
            i += 1;
        }
        let start = i;
        while i < path.len() && path[i] != b'/' {
            i += 1;
        }
        let seg = &path[start..i];
        if seg.is_empty() || seg == b"." {
            continue;
        }
        if seg == b".." {
            while n > 0 && out[n - 1] != b'/' {
                n -= 1;
            }
            if n > 0 {
                n -= 1;
            }
            continue;
        }
        if n > 0 || (!path.is_empty() && path[0] == b'/') {
            if n + 1 > out.len() {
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

fn resolve_resource_url(base: &[u8], src: &[u8], out: &mut Buf<512>) -> bool {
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

fn resolve_href(base: &[u8], href: &[u8], out: &mut Buf<512>) -> bool {
    let href = trim(href);
    if href.is_empty() || href[0] == b'#' {
        return false;
    }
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

fn vfs_error(n: isize) -> &'static [u8] {
    match n {
        // The native VFS open path folds NotFound into the native ENOMEM
        // value (-2); -3 is the dedicated ENOENT used by other native paths.
        -2 => b"file not found or out of memory (native errno -2)",
        -3 => b"file not found (ENOENT)",
        -4 => b"invalid file descriptor (EBADF)",
        -1 => b"invalid path (EINVAL)",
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
