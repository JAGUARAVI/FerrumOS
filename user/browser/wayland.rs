//! Native Wayland toplevel backend for the FerrumOS browser.
//!
//! This is a bounded client for the in-tree compositor: `wl_compositor`,
//! `wl_shm`, `wl_seat`, `wl_output` and `xdg_wm_base`.  It uses one memfd
//! pool with two XRGB8888 buffers, ack/configure resizing and software ARGB.
//! Input is wl_pointer/wl_keyboard; there is no libwayland, libxkbcommon,
//! libinput, GTK, EGL/GBM/dmabuf, X11 or Linux ABI.  The kernel console and
//! the framebuffer are not touched on this path.
//!
//! The compositor owns window placement, focus, click-to-raise and the
//! software cursor.  The browser draws its normal chrome/UI into the shm
//! buffer; maximised windows are configured by xdg_toplevel.

#![allow(dead_code)]

use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::ffi::c_int;

use crate::wire::{Reader, Writer};

const MAX_OBJECTS: usize = 96;
const MAX_GLOBALS: usize = 16;
const RX_CAP: usize = 64 * 1024;
const MAX_DIM: i32 = 1600;
const MAX_DIM_H: i32 = 1000;
const POOL_BYTES_CAP: usize = MAX_DIM as usize * MAX_DIM_H as usize * 4 * 2;

const OT_REGISTRY: u8 = 0;
const OT_CALLBACK: u8 = 1;
const OT_COMPOSITOR: u8 = 2;
const OT_SHM: u8 = 3;
const OT_POOL: u8 = 4;
const OT_BUFFER: u8 = 5;
const OT_SURFACE: u8 = 6;
const OT_SEAT: u8 = 7;
const OT_POINTER: u8 = 8;
const OT_KEYBOARD: u8 = 9;
const OT_OUTPUT: u8 = 10;
const OT_XDG_BASE: u8 = 11;
const OT_XDG_SURFACE: u8 = 12;
const OT_XDG_TOPLEVEL: u8 = 13;

const FORMAT_XRGB8888: u32 = 1;

const BTN_LEFT: u32 = 0x110;

const XDG_STATE_MAXIMIZED: u32 = 1;

const MOD_SHIFT: u32 = 1;
const MOD_CTRL: u32 = 4;
const MOD_ALT: u32 = 8;
const MOD_META: u32 = 64;

#[derive(Clone)]
struct Global {
    name: u32,
    interface: String,
    version: u32,
}

struct Object {
    id: u32,
    kind: u8,
}

struct Client {
    fd: c_int,
    next_id: u32,
    objects: Vec<Object>,
    globals: Vec<Global>,

    registry: u32,
    registry_id: u32,
    compositor: u32,
    shm: u32,
    seat: u32,
    output: u32,
    xdg: u32,
    pointer: u32,
    keyboard: u32,

    surface: u32,
    xdg_surface: u32,
    toplevel: u32,
    pool: u32,
    pool_fd: c_int,
    pool_map: usize,
    pool_size: usize,
    buffer: [u32; 2],
    busy: [bool; 2],
    stale: [bool; 2],
    initialized: [bool; 2],
    current: usize,
    in_frame: bool,
    frame_full: bool,
    blocked: bool,

    width: i32,
    height: i32,
    max_w: i32,
    max_h: i32,
    base_w: i32,
    base_h: i32,
    output_w: i32,
    output_h: i32,
    maximized: bool,
    pending_size: Option<(i32, i32)>,
    resized: Option<(i32, i32)>,

    configured: bool,
    configure_serial: u32,
    cfg_w: i32,
    cfg_h: i32,

    sync_cb: u32,
    sync_done: bool,

    close_requested: bool,
    ready_logged: bool,
    first_commit: bool,
    commits: u32,
    title: String,
    app_id: String,

    pointer_x: i32,
    pointer_y: i32,
    pointer_buttons: u32,
    pointer_inside: bool,
    keyboard_focus: bool,
    mods: u32,
    last_button_serial: u32,

    events: Vec<crate::InputEvent>,
    rx: Vec<u8>,
}

static mut CLIENT: Option<Client> = None;
static mut LOG_TAG: &[u8] = b"browserwl";
static mut READY_MARKER: &[u8] = b"BROWSER-WAYLAND-READY";

fn client() -> &'static mut Client {
    unsafe { (*core::ptr::addr_of_mut!(CLIENT)).as_mut().unwrap() }
}

fn log(s: &[u8]) {
    let tag = unsafe { *core::ptr::addr_of!(LOG_TAG) };
    let mut out = String::new();
    out.push('[');
    out.push_str(core::str::from_utf8(tag).unwrap_or("browserwl"));
    out.push_str("] ");
    out.push_str(core::str::from_utf8(s).unwrap_or(""));
    out.push('\n');
    crate::write_all(1, out.as_bytes());
}

fn log_kv(k: &str, a: i32, b: i32) {
    let mut s = String::new();
    s.push_str(k);
    s.push('=');
    push_i32(&mut s, a);
    s.push(' ');
    push_i32(&mut s, b);
    log(s.as_bytes());
}

fn push_u32(s: &mut String, mut v: u32) {
    let mut buf = [0u8; 10];
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    s.push_str(core::str::from_utf8(&buf[i..]).unwrap_or(""));
}

fn push_i32(s: &mut String, v: i32) {
    if v < 0 {
        s.push('-');
        push_u32(s, v.unsigned_abs());
    } else {
        push_u32(s, v as u32);
    }
}

impl Client {
    fn alloc_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(2);
        id
    }

    fn add(&mut self, id: u32, kind: u8) {
        if self.objects.len() < MAX_OBJECTS {
            self.objects.push(Object { id, kind });
        }
    }

    fn kind(&self, id: u32) -> Option<u8> {
        self.objects.iter().find(|o| o.id == id).map(|o| o.kind)
    }

    fn remove(&mut self, id: u32) {
        self.objects.retain(|o| o.id != id);
    }

    fn send(&mut self, object: u32, opcode: u16, args: &[u32]) -> bool {
        let mut w = Writer::new(object, opcode);
        for a in args {
            w.u32(*a);
        }
        let (data, _) = w.finish();
        crate::wire::send_msg(self.fd, &data, &[]).is_ok()
    }

    fn send_str(&mut self, object: u32, opcode: u16, s: &str) -> bool {
        let mut w = Writer::new(object, opcode);
        w.string(s);
        let (data, _) = w.finish();
        crate::wire::send_msg(self.fd, &data, &[]).is_ok()
    }

    fn sync(&mut self) -> bool {
        if self.sync_cb != 0 {
            return false;
        }
        let id = self.alloc_id();
        self.add(id, OT_CALLBACK);
        self.sync_cb = id;
        self.sync_done = false;
        self.send(1, 0, &[id])
    }

    fn find_global(&self, iface: &str) -> Option<&Global> {
        self.globals.iter().find(|g| g.interface == iface)
    }
}

// The registry id is fixed at allocation time (wl_display is 1, the registry
// is the first client object).
impl Client {
    fn bind_all(&mut self) {
        let reg = self.registry_id;
        let want = [
            ("wl_compositor", 4u32, OT_COMPOSITOR),
            ("wl_shm", 1, OT_SHM),
            ("wl_seat", 5, OT_SEAT),
            ("wl_output", 3, OT_OUTPUT),
            ("xdg_wm_base", 1, OT_XDG_BASE),
        ];
        for (iface, ver, kind) in want {
            let Some(g) = self.globals.iter().find(|g| g.interface == iface) else { continue };
            let name = g.name;
            let version = g.version.min(ver);
            let id = self.alloc_id();
            self.add(id, kind);
            let mut w = Writer::new(reg, 0);
            w.u32(name).string(iface).u32(version).u32(id);
            let (data, _) = w.finish();
            if crate::wire::send_msg(self.fd, &data, &[]).is_err() {
                self.remove(id);
                continue;
            }
            match kind {
                OT_COMPOSITOR => self.compositor = id,
                OT_SHM => self.shm = id,
                OT_SEAT => self.seat = id,
                OT_OUTPUT => self.output = id,
                OT_XDG_BASE => self.xdg = id,
                _ => {}
            }
        }
    }

    fn pump(&mut self, timeout_ms: i32) -> bool {
        if self.fd < 0 {
            return false;
        }
        let mut pfd = [crate::PollFd::new(self.fd, crate::POLLIN)];
        let r = crate::poll(&mut pfd, timeout_ms as i64);
        if r < 0 && r != crate::EINTR {
            log(b"poll-error");
            self.close_requested = true;
            return false;
        }
        if r > 0 && pfd[0].revents & (crate::POLLERR | crate::POLLHUP | crate::POLLNVAL) != 0
            && pfd[0].revents & crate::POLLIN == 0
        {
            log(b"peer-closed");
            self.close_requested = true;
            return false;
        }
        if r > 0 && pfd[0].revents & crate::POLLIN != 0 {
            let mut rx = core::mem::take(&mut self.rx);
            let mut rc = true;
            for _ in 0..64 {
                match crate::wire::recv_msg(self.fd, &mut rx) {
                    Ok(Some((0, fds))) => {
                        for fd in fds {
                            let _ = crate::close(fd as usize);
                        }
                        self.close_requested = true;
                        rc = false;
                        break;
                    }
                    Ok(Some((n, fds))) => {
                        self.parse(&rx[..n], fds);
                    }
                    Ok(None) => break,
                    Err(_) => {
                        log(b"recv-error");
                        self.close_requested = true;
                        rc = false;
                        break;
                    }
                }
            }
            self.rx = rx;
            return rc;
        }
        false
    }

    fn parse(&mut self, data: &[u8], mut fds: Vec<i32>) {
        let mut off = 0usize;
        while off + 8 <= data.len() {
            let id = u32::from_le_bytes(data[off..off + 4].try_into().unwrap());
            let opcode = u16::from_le_bytes(data[off + 4..off + 6].try_into().unwrap());
            let size = u16::from_le_bytes(data[off + 6..off + 8].try_into().unwrap()) as usize;
            if size < 8 || off + size > data.len() {
                log(b"bad-message-size");
                self.close_requested = true;
                return;
            }
            self.event(id, opcode, &data[off + 8..off + size], &mut fds);
            off += size;
        }
        for fd in fds {
            let _ = crate::close(fd as usize);
        }
    }

    fn event(&mut self, id: u32, opcode: u16, payload: &[u8], fds: &mut Vec<i32>) {
        match (id, opcode) {
            (1, 0) => {
                // wl_display.error: fatal.
                log(b"display-error");
                self.close_requested = true;
            }
            (1, 1) => {}
            _ => {}
        }
        let Some(kind) = self.kind(id) else { return };
        match (kind, opcode) {
            (OT_REGISTRY, 0) => {
                let mut r = Reader::new(payload);
                let Ok(name) = r.u32() else { return };
                let Ok(iface) = r.string(id) else { return };
                let Ok(version) = r.u32() else { return };
                if self.globals.len() < MAX_GLOBALS {
                    self.globals.push(Global { name, interface: iface, version });
                }
            }
            (OT_REGISTRY, 1) => {}
            (OT_CALLBACK, 0) => {
                if id == self.sync_cb {
                    self.sync_done = true;
                    self.sync_cb = 0;
                }
                self.remove(id);
            }
            (OT_SEAT, 0) => {
                let mut r = Reader::new(payload);
                let Ok(caps) = r.u32() else { return };
                if caps & 1 != 0 && self.pointer == 0 && self.seat != 0 {
                    let pid = self.alloc_id();
                    self.add(pid, OT_POINTER);
                    if self.send(self.seat, 0, &[pid]) {
                        self.pointer = pid;
                    } else {
                        self.remove(pid);
                    }
                }
                if caps & 2 != 0 && self.keyboard == 0 && self.seat != 0 {
                    let kid = self.alloc_id();
                    self.add(kid, OT_KEYBOARD);
                    if self.send(self.seat, 1, &[kid]) {
                        self.keyboard = kid;
                    } else {
                        self.remove(kid);
                    }
                }
            }
            (OT_OUTPUT, 1) => {
                let mut r = Reader::new(payload);
                let Ok(_flags) = r.u32() else { return };
                let Ok(w) = r.i32() else { return };
                let Ok(h) = r.i32() else { return };
                let _ = r.i32();
                if w > 0 && h > 0 {
                    self.output_w = w;
                    self.output_h = h;
                }
            }
            (OT_POINTER, 0) => {
                // enter(serial,surface,x,y)
                let mut r = Reader::new(payload);
                let Ok(_serial) = r.u32() else { return };
                let Ok(surface) = r.u32() else { return };
                let Ok(x) = r.i32() else { return };
                let Ok(y) = r.i32() else { return };
                if surface == self.surface {
                    self.pointer_inside = true;
                    self.pointer_x = x / 256;
                    self.pointer_y = y / 256;
                    self.queue_mouse();
                }
            }
            (OT_POINTER, 1) => {
                self.pointer_inside = false;
            }
            (OT_POINTER, 2) => {
                let mut r = Reader::new(payload);
                let Ok(_time) = r.u32() else { return };
                let Ok(x) = r.i32() else { return };
                let Ok(y) = r.i32() else { return };
                self.pointer_x = x / 256;
                self.pointer_y = y / 256;
                self.queue_mouse();
            }
            (OT_POINTER, 3) => {
                let mut r = Reader::new(payload);
                let Ok(serial) = r.u32() else { return };
                let Ok(_time) = r.u32() else { return };
                let Ok(button) = r.u32() else { return };
                let Ok(state) = r.u32() else { return };
                if button == BTN_LEFT {
                    if state == 1 {
                        self.pointer_buttons |= 1;
                        self.last_button_serial = serial;
                    } else {
                        self.pointer_buttons &= !1;
                    }
                }
                log(&{
                    let mut s = String::from("pointer button=");
                    push_u32(&mut s, button);
                    s.push_str(" state=");
                    push_u32(&mut s, state);
                    s.push_str(" x=");
                    push_i32(&mut s, self.pointer_x);
                    s.push_str(" y=");
                    push_i32(&mut s, self.pointer_y);
                    s
                }.into_bytes());
                self.queue_mouse();
            }
            (OT_POINTER, 4) => {
                let mut r = Reader::new(payload);
                let Ok(_time) = r.u32() else { return };
                let Ok(_axis) = r.u32() else { return };
                let Ok(value) = r.i32() else { return };
                let steps = value / 256;
                let mut dy = steps.saturating_mul(56);
                if dy == 0 {
                    dy = if value > 0 { 24 } else if value < 0 { -24 } else { 0 };
                }
                if dy != 0 {
                    log(&{
                        let mut s = String::from("scroll dy=");
                        push_i32(&mut s, dy);
                        s
                    }.into_bytes());
                    self.queue_scroll(dy as i16);
                }
            }
            (OT_KEYBOARD, 0) => {
                // keymap(format, fd, size): no xkb use; close the fd.
                if let Some(fd) = fds.pop() {
                    let _ = crate::close(fd as usize);
                }
            }
            (OT_KEYBOARD, 1) => {
                let mut r = Reader::new(payload);
                let Ok(_serial) = r.u32() else { return };
                let Ok(surface) = r.u32() else { return };
                if surface == self.surface {
                    self.keyboard_focus = true;
                    log(b"focus=enter");
                }
            }
            (OT_KEYBOARD, 2) => {
                if self.keyboard_focus {
                    log(b"focus=leave");
                }
                self.keyboard_focus = false;
            }
            (OT_KEYBOARD, 3) => {
                let mut r = Reader::new(payload);
                let Ok(_serial) = r.u32() else { return };
                let Ok(_time) = r.u32() else { return };
                let Ok(key) = r.u32() else { return };
                let Ok(state) = r.u32() else { return };
                if state != 1 || !self.keyboard_focus {
                    return;
                }
                if key == 87 {
                    // F11 toggles xdg_toplevel maximize; the compositor's
                    // configure is the resize path the browser acknowledges.
                    self.toggle_maximize();
                    return;
                }
                if let Some(ev) = self.translate_key(key as u8) {
                    self.events.push(ev);
                }
            }
            (OT_KEYBOARD, 4) => {
                let mut r = Reader::new(payload);
                let Ok(_serial) = r.u32() else { return };
                let Ok(dep) = r.u32() else { return };
                let Ok(latched) = r.u32() else { return };
                let Ok(locked) = r.u32() else { return };
                let Ok(_group) = r.u32() else { return };
                self.mods = dep | latched | locked;
            }
            (OT_XDG_BASE, 0) => {
                let mut r = Reader::new(payload);
                if let Ok(serial) = r.u32() {
                    let _ = self.send(self.xdg, 3, &[serial]);
                }
            }
            (OT_XDG_SURFACE, 0) => {
                let mut r = Reader::new(payload);
                let Ok(serial) = r.u32() else { return };
                self.configure_serial = serial;
                self.configured = true;
                let _ = self.send(self.xdg_surface, 4, &[serial]);
                self.apply_configure();
            }
            (OT_XDG_TOPLEVEL, 0) => {
                let mut r = Reader::new(payload);
                let Ok(w) = r.i32() else { return };
                let Ok(h) = r.i32() else { return };
                let Ok(states) = r.array(id) else { return };
                self.maximized = false;
                let mut i = 0;
                while i + 4 <= states.len() {
                    let st = u32::from_le_bytes(states[i..i + 4].try_into().unwrap());
                    if st == XDG_STATE_MAXIMIZED {
                        self.maximized = true;
                    }
                    i += 4;
                }
                self.cfg_w = w;
                self.cfg_h = h;
            }
            (OT_XDG_TOPLEVEL, 1) => {
                log(b"close=request");
                self.close_requested = true;
            }
            (OT_BUFFER, 0) => {
                if let Some(i) = self.buffer.iter().position(|b| *b == id) {
                    self.busy[i] = false;
                    if self.stale[i] {
                        self.stale[i] = false;
                        if !self.recreate_slot(i) {
                            self.close_requested = true;
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn queue_mouse(&mut self) {
        if !self.pointer_inside {
            return;
        }
        self.events.push(crate::InputEvent {
            kind: crate::EV_MOUSE_ABS,
            code: 0,
            scancode: 0,
            pressed: 0,
            buttons: self.pointer_buttons as u8,
            _pad: 0,
            dx: self.pointer_x.clamp(0, self.width.saturating_sub(1)) as i16,
            dy: self.pointer_y.clamp(0, self.height.saturating_sub(1)) as i16,
        });
    }

    fn queue_scroll(&mut self, dy: i16) {
        self.events.push(crate::InputEvent {
            kind: crate::EV_SCROLL,
            code: 0,
            scancode: 0,
            pressed: 0,
            buttons: self.pointer_buttons as u8,
            _pad: 0,
            dx: 0,
            dy,
        });
    }

    /// Translate one `wl_keyboard.key` value into the browser's internal
    /// `InputEvent`.
    ///
    /// Convention: the Wayland protocol defines `wl_keyboard.key` as the
    /// **evdev keycode**, the value the kernel reports in `struct
    /// input_event.code` -- *not* the X11/XKB `keycode`, which is evdev + 8.
    /// `user/wayland/compositor.rs` (`keyboard_event`, the `wl_keyboard.key`
    /// writer) forwards the kernel evdev code unchanged and logs it as
    /// `WAYLAND-INPUT key ... code=`, and the kernel produces those values in
    /// `kernel/src/evdev.rs` (`ps2_keycode`/`hid_keycode`).  So there is no
    /// offset to remove here; what was wrong was the letter table below,
    /// which assumed contiguous evdev ranges that do not exist:
    ///   * the q-row really is 16..=25 (q w e r t y u i o p);
    ///   * the a-row really is 30..=38 (a s d f g h j k l), but it stops at
    ///     `l`; `; ' \`` are 39/40/41 and must not be shifted into it;
    ///   * the z-row is **not** contiguous: z=44, x=45, c=46, v=47, b=48,
    ///     n=49, m=50.  `44 + (k - 44)` produced `x`->`{`, `c`->`|`,
    ///     `v`->`}`, `b`->`~`, `n`->DEL, `m`->0x80 (an internal arrow code),
    ///     which is the reported "mistyped letters".
    fn translate_key(&mut self, evdev: u8) -> Option<crate::InputEvent> {
        let shift = self.mods & MOD_SHIFT != 0;
        let ctrl = self.mods & MOD_CTRL != 0;
        let mut code: u8;
        let mut scancode: u8 = 0;
        match evdev {
            1 => code = 0x1b,                     // Escape
            14 => code = 0x08,                    // Backspace
            15 => code = 0x09,                    // Tab
            28 | 96 => code = 0x0d,               // Enter / keypad enter
            57 => code = b' ',                    // Space
            103 => code = crate::KEY_UP,
            108 => code = crate::KEY_DOWN,
            105 => code = crate::KEY_LEFT,
            106 => code = crate::KEY_RIGHT,
            104 => { code = 0; scancode = 0x49; } // PageUp
            109 => { code = 0; scancode = 0x51; } // PageDown
            102 => { code = 0; scancode = 0x47; } // Home
            107 => { code = 0; scancode = 0x4f; } // End
            k => {
                // Explicit per-key evdev -> US-layout character table.  Only
                // the letters/digits/punctuation a URL or form field needs are
                // listed; anything else (F-keys, keypad, media keys) returns
                // None rather than inventing a character.
                let (plain, shifted) = match k {
                    2 => ('1', '!'), 3 => ('2', '@'), 4 => ('3', '#'), 5 => ('4', '$'),
                    6 => ('5', '%'), 7 => ('6', '^'), 8 => ('7', '&'), 9 => ('8', '*'),
                    10 => ('9', '('), 11 => ('0', ')'),
                    12 => ('-', '_'), 13 => ('=', '+'),
                    16 => ('q', 'Q'), 17 => ('w', 'W'), 18 => ('e', 'E'), 19 => ('r', 'R'),
                    20 => ('t', 'T'), 21 => ('y', 'Y'), 22 => ('u', 'U'), 23 => ('i', 'I'),
                    24 => ('o', 'O'), 25 => ('p', 'P'),
                    26 => ('[', '{'), 27 => (']', '}'),
                    30 => ('a', 'A'), 31 => ('s', 'S'), 32 => ('d', 'D'), 33 => ('f', 'F'),
                    34 => ('g', 'G'), 35 => ('h', 'H'), 36 => ('j', 'J'), 37 => ('k', 'K'),
                    38 => ('l', 'L'),
                    39 => (';', ':'), 40 => ('\'', '"'), 41 => ('`', '~'), 43 => ('\\', '|'),
                    44 => ('z', 'Z'), 45 => ('x', 'X'), 46 => ('c', 'C'), 47 => ('v', 'V'),
                    48 => ('b', 'B'), 49 => ('n', 'N'), 50 => ('m', 'M'),
                    51 => (',', '<'), 52 => ('.', '>'), 53 => ('/', '?'),
                    _ => return None,
                };
                let ch = if shift { shifted } else { plain };
                code = ch as u8;
                if ctrl && ch.is_ascii_alphabetic() {
                    code = (ch.to_ascii_lowercase() as u8) & 0x1f;
                }
            }
        }
        log(&{
            let mut s = String::from("key evdev=");
            push_u32(&mut s, evdev as u32);
            s.push_str(" code=");
            push_u32(&mut s, code as u32);
            s.push_str(" mods=");
            push_u32(&mut s, self.mods);
            s.push_str(" conv=evdev");
            s
        }.into_bytes());
        Some(crate::InputEvent {
            kind: crate::EV_KEY,
            code,
            scancode,
            pressed: 1,
            buttons: self.pointer_buttons as u8,
            _pad: 0,
            dx: 0,
            dy: 0,
        })
    }

    fn toggle_maximize(&mut self) {
        if self.toplevel == 0 {
            return;
        }
        let op = if self.maximized { 10 } else { 9 };
        let _ = self.send(self.toplevel, op, &[]);
        log(if self.maximized { b"maximize=unset" } else { b"maximize=set" });
    }

    fn target_size(&self, w: i32, h: i32) -> (i32, i32) {
        let (mut tw, mut th) = if w > 0 && h > 0 { (w, h) } else { (self.base_w, self.base_h) };
        tw = tw.clamp(320, self.max_w.max(320));
        th = th.clamp(240, self.max_h.max(240));
        (tw, th)
    }

    fn apply_configure(&mut self) {
        if !self.configured {
            return;
        }
        let (w, h) = self.target_size(self.cfg_w, self.cfg_h);
        if self.width == 0 || self.height == 0 {
            self.width = w;
            self.height = h;
        } else if w != self.width || h != self.height {
            self.pending_size = Some((w, h));
        }
    }

    fn recreate_slot(&mut self, slot: usize) -> bool {
        if slot >= 2 {
            return false;
        }
        if self.buffer[slot] != 0 {
            let _ = self.send(self.buffer[slot], 0, &[]);
            self.remove(self.buffer[slot]);
            self.buffer[slot] = 0;
        }
        self.busy[slot] = false;
        self.stale[slot] = false;
        self.create_buffer_at(slot)
    }

    fn maybe_apply_pending(&mut self) -> bool {
        let Some((w, h)) = self.pending_size else { return false };
        // At least one buffer must be free to receive the new size.  A busy
        // buffer is marked stale and recreated when the compositor releases
        // it; requiring both to be free deadlocks a continuously composing
        // client, where the displayed buffer is always the busy one.
        if !(0..2).any(|i| !self.busy[i] && !self.stale[i]) {
            return false;
        }
        self.pending_size = None;
        if w == self.width && h == self.height {
            return false;
        }
        self.width = w;
        self.height = h;
        for i in 0..2 {
            if self.busy[i] {
                self.stale[i] = true;
            } else if !self.recreate_slot(i) {
                self.close_requested = true;
                return false;
            }
        }
        self.resized = Some((w, h));
        log(&{
            let mut s = String::from("resize=");
            push_i32(&mut s, w);
            s.push('x');
            push_i32(&mut s, h);
            s
        }.into_bytes());
        true
    }

    fn allocate_pool(&mut self) -> bool {
        let max_w = self.max_w.max(1);
        let max_h = self.max_h.max(1);
        let max_bytes = max_w as usize * max_h as usize * 4;
        let pool_size = max_bytes * 2;
        if pool_size == 0 || pool_size > POOL_BYTES_CAP {
            return false;
        }
        let fd = crate::memfd_create(b"ferrum-browser", crate::MFD_CLOEXEC) as c_int;
        if fd < 0 {
            return false;
        }
        if crate::ftruncate(fd as usize, pool_size as u64) < 0 {
            let _ = crate::close(fd as usize);
            return false;
        }
        let map = crate::mmap_fd(
            fd as usize,
            pool_size,
            crate::PROT_READ | crate::PROT_WRITE,
            crate::MAP_SHARED,
            0,
        );
        if map < 0 {
            let _ = crate::close(fd as usize);
            return false;
        }
        let pool = self.alloc_id();
        self.add(pool, OT_POOL);
        let mut w = Writer::new(self.shm, 0);
        w.u32(pool).u32(pool_size as u32);
        let (data, _) = w.finish();
        if crate::wire::send_msg(self.fd, &data, &[fd]).is_err() {
            let _ = crate::munmap(map as usize, pool_size);
            let _ = crate::close(fd as usize);
            self.remove(pool);
            return false;
        }
        self.pool = pool;
        self.pool_fd = fd;
        self.pool_map = map as usize;
        self.pool_size = pool_size;
        true
    }

    fn create_buffer_at(&mut self, slot: usize) -> bool {
        let w = self.width.max(1);
        let h = self.height.max(1);
        let stride = w as u32 * 4;
        let size = stride as usize * h as usize;
        let max_bytes = self.max_w as usize * self.max_h as usize * 4;
        if size == 0 || size > max_bytes || (slot == 1 && self.pool_size < max_bytes * 2) {
            return false;
        }
        let offset = slot * max_bytes;
        let id = self.alloc_id();
        self.add(id, OT_BUFFER);
        let mut wtr = Writer::new(self.pool, 0);
        wtr.u32(id)
            .u32(offset as u32)
            .i32(w)
            .i32(h)
            .i32(stride as i32)
            .u32(FORMAT_XRGB8888);
        let (data, _) = wtr.finish();
        if crate::wire::send_msg(self.fd, &data, &[]).is_err() {
            self.remove(id);
            return false;
        }
        self.buffer[slot] = id;
        self.busy[slot] = false;
        self.initialized[slot] = false;
        true
    }

    fn recreate_buffers(&mut self) -> bool {
        for i in 0..2 {
            if self.buffer[i] != 0 {
                let _ = self.send(self.buffer[i], 0, &[]);
                self.remove(self.buffer[i]);
                self.buffer[i] = 0;
                self.busy[i] = false;
            }
            self.stale[i] = false;
        }
        self.create_buffer_at(0) && self.create_buffer_at(1)
    }
}

pub fn active() -> bool {
    unsafe { (*core::ptr::addr_of!(CLIENT)).is_some() }
}

pub fn init(socket_path: &[u8]) -> bool {
    init_app(
        socket_path,
        b"ferrum.browser",
        b"Ferrum Browser",
        b"browserwl",
        b"BROWSER-WAYLAND-READY",
    )
}

/// Initialise the same bounded xdg_toplevel backend for an embedding app.
/// `log_tag` is the diagnostic prefix and `ready_marker` is the single line the
/// harness waits for; both are fixed literals so no allocation is needed on
/// the pre-Client path.
pub fn init_app(
    socket_path: &[u8],
    app_id: &[u8],
    title: &[u8],
    log_tag: &'static [u8],
    ready_marker: &'static [u8],
) -> bool {
    unsafe {
        LOG_TAG = log_tag;
        READY_MARKER = ready_marker;
    }
    if socket_path.is_empty() || socket_path.len() > 107 {
        return false;
    }
    let fd = crate::socket(crate::AF_UNIX, crate::SOCK_STREAM | crate::SOCK_CLOEXEC, 0) as c_int;
    if fd < 0 {
        log(b"connect-socket-failed");
        return false;
    }
    let sa = crate::SockAddrUn::path_name(socket_path);
    if crate::connect_unix(fd as usize, sa.as_bytes()) < 0 {
        let _ = crate::close(fd as usize);
        log(b"connect-failed");
        return false;
    }
    let mut c = Client {
        fd,
        next_id: 2,
        objects: Vec::new(),
        globals: Vec::new(),
        compositor: 0,
        shm: 0,
        seat: 0,
        output: 0,
        xdg: 0,
        pointer: 0,
        keyboard: 0,
        surface: 0,
        xdg_surface: 0,
        toplevel: 0,
        pool: 0,
        pool_fd: -1,
        pool_map: 0,
        pool_size: 0,
        buffer: [0; 2],
        busy: [false; 2],
        stale: [false; 2],
        initialized: [false; 2],
        current: 0,
        in_frame: false,
        frame_full: true,
        blocked: false,
        width: 0,
        height: 0,
        max_w: MAX_DIM,
        max_h: MAX_DIM_H,
        base_w: 960,
        base_h: 640,
        output_w: 0,
        output_h: 0,
        maximized: false,
        pending_size: None,
        resized: None,
        configured: false,
        configure_serial: 0,
        cfg_w: 0,
        cfg_h: 0,
        sync_cb: 0,
        sync_done: false,
        close_requested: false,
        ready_logged: false,
        first_commit: false,
        commits: 0,
        title: String::from(core::str::from_utf8(title).unwrap_or("Ferrum Browser")),
        app_id: String::from(core::str::from_utf8(app_id).unwrap_or("ferrum.browser")),
        pointer_x: 0,
        pointer_y: 0,
        pointer_buttons: 0,
        pointer_inside: false,
        keyboard_focus: false,
        mods: 0,
        last_button_serial: 0,
        events: Vec::new(),
        rx: alloc::vec![0u8; RX_CAP],
        registry: 0,
        registry_id: 0,
    };
    unsafe {
        *core::ptr::addr_of_mut!(CLIENT) = Some(c);
    }
    let c = client();
    let reg = c.alloc_id();
    c.add(reg, OT_REGISTRY);
    c.registry = reg;
    c.registry_id = reg;
    if !c.send(1, 1, &[reg]) {
        log(b"get-registry-failed");
        return false;
    }
    if !c.sync() {
        return false;
    }
    // First roundtrip: global advertisements.
    let mut waited = 0;
    while !c.sync_done && waited < 5000 {
        c.pump(20);
        waited += 20;
        if c.close_requested {
            return false;
        }
    }
    if !c.sync_done {
        log(b"registry-timeout");
        return false;
    }
    c.bind_all();
    if c.compositor == 0 || c.shm == 0 || c.seat == 0 || c.xdg == 0 {
        log(b"missing-globals");
        return false;
    }
    // Second roundtrip: output mode and seat capabilities.
    if !c.sync() {
        return false;
    }
    waited = 0;
    while !c.sync_done && waited < 5000 {
        c.pump(20);
        waited += 20;
        if c.close_requested {
            return false;
        }
    }
    if !c.sync_done {
        log(b"seat-timeout");
        return false;
    }
    if c.output_w > 0 && c.output_h > 0 {
        c.max_w = c.output_w.clamp(640, MAX_DIM);
        c.max_h = c.output_h.clamp(480, MAX_DIM_H);
        c.base_w = (c.output_w - 64).clamp(560, 960).min(c.max_w);
        c.base_h = (c.output_h - 96).clamp(420, 640).min(c.max_h);
    } else {
        c.max_w = 1024;
        c.max_h = 768;
        c.base_w = 960;
        c.base_h = 640;
    }
    c.base_w = c.base_w.max(320);
    c.base_h = c.base_h.max(240);

    let surface = c.alloc_id();
    c.add(surface, OT_SURFACE);
    c.surface = surface;
    if !c.send(c.compositor, 0, &[surface]) {
        log(b"create-surface-failed");
        return false;
    }
    let xdg_surface = c.alloc_id();
    c.add(xdg_surface, OT_XDG_SURFACE);
    c.xdg_surface = xdg_surface;
    if !c.send(c.xdg, 2, &[xdg_surface, surface]) {
        log(b"get-xdg-surface-failed");
        return false;
    }
    let toplevel = c.alloc_id();
    c.add(toplevel, OT_XDG_TOPLEVEL);
    c.toplevel = toplevel;
    if !c.send(xdg_surface, 1, &[toplevel]) {
        log(b"get-toplevel-failed");
        return false;
    }
    let app_id = c.app_id.clone();
    let title = c.title.clone();
    let _ = c.send_str(toplevel, 3, &app_id);
    let _ = c.send_str(toplevel, 2, &title);
    let _ = c.send(surface, 6, &[]);
    // Wait for the initial configure.
    waited = 0;
    while !c.configured && waited < 5000 {
        c.pump(20);
        waited += 20;
        if c.close_requested {
            return false;
        }
    }
    if !c.configured {
        log(b"configure-timeout");
        return false;
    }
    c.apply_configure();
    if !c.allocate_pool() || !c.recreate_buffers() {
        log(b"shm-failed");
        return false;
    }
    if !crate::gfx::init_external(c.width, c.height, c.max_w, c.max_h) {
        log(b"gfx-init-failed");
        return false;
    }
    let bytes = (c.max_w as usize) * (c.max_h as usize) * 4;
    let _ = bytes;
    log(&{
        let mut s = String::from("ready ");
        push_i32(&mut s, c.width);
        s.push('x');
        push_i32(&mut s, c.height);
        s.push_str(" max=");
        push_i32(&mut s, c.max_w);
        s.push('x');
        push_i32(&mut s, c.max_h);
        s.push_str(" app_id=");
        s.push_str(&c.app_id);
        s.push_str(" abi=native shm=xrgb8888");
        s
    }.into_bytes());
    true
}

pub fn shutdown() {
    if !active() {
        return;
    }
    let c = client();
    if c.fd >= 0 {
        let _ = c.send(c.surface, 0, &[]);
        let _ = c.send(c.xdg_surface, 0, &[]);
        let _ = c.send(c.toplevel, 0, &[]);
        let _ = crate::close(c.fd as usize);
        c.fd = -1;
    }
    log(b"exit");
}

pub fn size() -> (i32, i32) {
    let c = client();
    (c.width, c.height)
}

pub fn close_requested() -> bool {
    active() && client().close_requested
}

pub fn take_resized() -> Option<(i32, i32)> {
    if !active() {
        return None;
    }
    client().resized.take()
}

/// Apply a configured size when both shm buffers are free and return the new
/// logical size.  Embedding apps that idle without a clock/caret use this to
/// drain a pending configure; the browser's frame loop can use `take_resized`.
pub fn pump_resize() -> Option<(i32, i32)> {
    if !active() {
        return None;
    }
    let c = client();
    let _ = c.maybe_apply_pending();
    c.resized.take()
}

pub fn frame_needs_full() -> bool {
    active() && client().frame_full
}

pub fn present_blocked() -> bool {
    active() && client().blocked
}

pub fn set_title(text: &[u8]) {
    if !active() {
        return;
    }
    let c = client();
    let s = core::str::from_utf8(text).unwrap_or("Ferrum Browser");
    if c.title == s {
        return;
    }
    c.title.clear();
    c.title.push_str(s);
    let _ = c.send_str(c.toplevel, 2, s);
}

pub fn begin_frame() -> bool {
    if !active() {
        return false;
    }
    let c = client();
    let _ = c.maybe_apply_pending();
    let slot = match (0..2).find(|i| !c.busy[*i] && !c.stale[*i] && c.buffer[*i] != 0) {
        Some(i) => i,
        None => {
            c.blocked = true;
            return false;
        }
    };
    c.blocked = false;
    c.current = slot;
    let max_bytes = c.max_w as usize * c.max_h as usize * 4;
    let addr = c.pool_map + slot * max_bytes;
    let pitch = c.width as usize * 4;
    c.frame_full = !c.initialized[slot];
    c.initialized[slot] = true;
    c.in_frame = true;
    crate::gfx::set_target(addr, pitch);
    true
}

pub fn present(dmg: crate::gfx::Damage) {
    if !active() {
        return;
    }
    let c = client();
    if !c.in_frame || c.dmg_empty(dmg) {
        return;
    }
    let slot = c.current;
    let buf = c.buffer[slot];
    let _ = c.send(c.surface, 1, &[buf, 0, 0]);
    let x0 = dmg.x0.max(0);
    let y0 = dmg.y0.max(0);
    let x1 = dmg.x1.min(c.width).max(x0);
    let y1 = dmg.y1.min(c.height).max(y0);
    let mut w = Writer::new(c.surface, 9);
    w.i32(x0).i32(y0).i32(x1 - x0).i32(y1 - y0);
    let (data, _) = w.finish();
    let _ = crate::wire::send_msg(c.fd, &data, &[]);
    let _ = c.send(c.surface, 6, &[]);
    c.busy[slot] = true;
    c.in_frame = false;
    c.commits = c.commits.wrapping_add(1);
    if !c.ready_logged {
        c.ready_logged = true;
        log(&{
            let mut s = String::from("ready first-commit ");
            push_i32(&mut s, c.width);
            s.push('x');
            push_i32(&mut s, c.height);
            s.push_str(" surface=");
            push_u32(&mut s, c.surface);
            s.push_str(" app_id=");
            s.push_str(&c.app_id);
            s.push_str(" shm=xrgb8888 abi=native");
            s
        }.into_bytes());
        let marker = unsafe { *core::ptr::addr_of!(READY_MARKER) };
        crate::write_all(1, marker);
        crate::write_all(1, b"\n");
    }
}

impl Client {
    fn dmg_empty(&self, d: crate::gfx::Damage) -> bool {
        d.is_empty()
    }
}

/// Drain browser input events.  Returns the number written to `out`.
pub fn poll(out: &mut [crate::InputEvent], timeout_ms: u64) -> isize {
    if !active() {
        return 0;
    }
    let c = client();
    let mut n = 0usize;
    while n < out.len() && !c.events.is_empty() {
        out[n] = c.events.remove(0);
        n += 1;
    }
    if n > 0 {
        return n as isize;
    }
    let t = if c.pending_size.is_some() { 2 } else { timeout_ms.min(1000) as i32 };
    let _ = c.pump(t);
    let _ = c.maybe_apply_pending();
    while n < out.len() && !c.events.is_empty() {
        out[n] = c.events.remove(0);
        n += 1;
    }
    n as isize
}

pub fn focused() -> bool {
    active() && client().keyboard_focus
}