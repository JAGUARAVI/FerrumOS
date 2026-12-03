//! A bounded native Wayland toolkit for the FerrumOS desktop.
//!
//! This is deliberately small and explicit: a `no_std` + `alloc` client for
//! `wl_display`/`wl_registry`/`wl_compositor`/`wl_shm`/`wl_seat`/`wl_output`
//! and `xdg_wm_base`.  It provides:
//!
//!   * per-window xdg toplevel lifecycle, initial configure/ack, resize
//!     configure handling and `xdg_toplevel.close`;
//!   * memfd `wl_shm` buffers with `SCM_RIGHTS`, XRGB8888 windows/layers and
//!     ARGB8888 overlay layers;
//!   * pointer enter/leave/motion/button with local hit testing, titlebar
//!     drag through the standard `xdg_toplevel.move` request, close box and
//!     content dispatch;
//!   * keyboard enter/leave/key events with modifier state;
//!   * damage + commit, buffer release, and an explicit focus-raise policy
//!     implemented with compositor click-to-raise.
//!
//! The toolkit is not GTK, Qt, libwayland, wlroots, smithay or a toolkit
//! compatibility layer.  Every object, widget and buffer count is bounded.

#![allow(dead_code)]

use alloc::string::String;
use alloc::vec::Vec;
use core::ffi::c_int;

use crate::theme;
use crate::ui::{Canvas, Rect};
use crate::wire::{Reader, Writer};

pub const MAX_OBJECTS: usize = 256;
pub const MAX_GLOBALS: usize = 16;
pub const MAX_FDS: usize = 8;
pub const RX_CAP: usize = 256 * 1024;
pub const MAX_WINDOWS: usize = 6;
pub const MAX_LAYERS: usize = 6;
pub const MAX_EVENTS: usize = 256;
pub const MAX_SHM_POOL: usize = 16 * 1024 * 1024;
pub const MAX_DIM: i32 = 4096;

pub const FORMAT_ARGB8888: u32 = 0;
pub const FORMAT_XRGB8888: u32 = 1;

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
const OT_REGION: u8 = 14;
const OT_DATA_MGR: u8 = 15;
const OT_DATA_SOURCE: u8 = 16;
const OT_DATA_DEVICE: u8 = 17;
const OT_DATA_OFFER: u8 = 18;

const BTN_LEFT: u32 = 0x110;
const XDG_STATE_MAXIMIZED: u32 = 1;

/// One text clipboard MIME type is the whole supported selection surface.
/// The charset parameter is the xdg/GTK convention; `text/plain` is accepted
/// as a fallback for clients that do not advertise the parameter.
pub const CLIPBOARD_MIME: &str = "text/plain;charset=utf-8";
const CLIPBOARD_MIME_PLAIN: &str = "text/plain";
const MAX_CLIPBOARD_TEXT: usize = 2048;
const MAX_CLIPBOARD_OFFER_MIMES: usize = 8;
const MAX_CLIPBOARD_SOURCES: usize = 8;
const CLIPBOARD_TIMEOUT_MS: u32 = 15000;

pub const TITLE_H: i32 = theme::chrome::TITLE_H;

/// `SYS_MMAP_INFO` (108).  The payload and the number are local to this
/// client: `user/userlib.rs` is shared by every in-tree program and must not
/// grow desktop-only surface.
const SYS_MMAP_INFO: usize = 108;

/// Native anonymous `mmap` arena occupancy.  One granule is 4 KiB;
/// `used + free == total` for the caller's address space.
#[repr(C)]
#[derive(Clone, Copy)]
struct MmapArenaInfo {
    version: u32,
    granule_size: u32,
    total: u32,
    used: u32,
    free: u32,
    reserved: u32,
    base: u64,
    limit: u64,
}

impl MmapArenaInfo {
    const fn zeroed() -> Self {
        MmapArenaInfo {
            version: 0,
            granule_size: 0,
            total: 0,
            used: 0,
            free: 0,
            reserved: 0,
            base: 0,
            limit: 0,
        }
    }
}

unsafe fn mmap_arena_info(out: &mut MmapArenaInfo) -> isize {
    crate::syscall2(
        SYS_MMAP_INFO,
        out as *mut MmapArenaInfo as usize,
        core::mem::size_of::<MmapArenaInfo>(),
    )
}

/// Emit one `DESKTOP-ARENA` line with the native arena occupancy of this
/// process.  `tag` identifies the allocation edge so the launcher-cycle
/// regression can prove the counter returns to its baseline after a
/// close instead of growing without bound.
pub(crate) fn log_arena(tag: &str) {
    let mut a = MmapArenaInfo::zeroed();
    if unsafe { mmap_arena_info(&mut a) } != 0 {
        crate::dlog!("DESKTOP-ARENA tag={} error=1", tag);
        return;
    }
    crate::dlog!(
        "DESKTOP-ARENA tag={} used={} free={} total={} granule={}",
        tag,
        a.used,
        a.free,
        a.total,
        a.granule_size
    );
}

fn now_ms() -> u32 {
    (crate::uptime() & 0xffff_ffff) as u32
}

fn fail(what: &str, code: i32) -> i32 {
    crate::dlog!("DESKTOP-FAIL {} code={}", what, code);
    code
}

// ---------------------------------------------------------------------------
// wire connection
// ---------------------------------------------------------------------------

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

pub enum RawEvent {
    Output { width: i32, height: i32 },
    PointerEnter { surface: u32, x: i32, y: i32 },
    PointerLeave { surface: u32 },
    PointerMotion { surface: u32, x: i32, y: i32 },
    PointerButton { surface: u32, surface_local_x: i32, surface_local_y: i32, button: u32, serial: u32, pressed: bool },
    /// `wl_pointer.axis` vertical wheel notification, in input steps with the
    /// Wayland sign (positive = content up / wheel down).  The shell uses it
    /// for terminal scrollback; ordinary apps do not consume it.
    PointerAxis { surface: u32, steps: i32 },
    Key { key: u32, pressed: bool, mods: u32, serial: u32 },
    KeyboardEnter { surface: u32 },
    KeyboardLeave { surface: u32 },
    ToplevelConfigure { toplevel: u32, width: i32, height: i32, states: u32 },
    XdgConfigure { xdg_surface: u32, serial: u32 },
    CloseToplevel { toplevel: u32 },
    BufferRelease { buffer: u32 },
    Error { object: u32, code: u32, message: String },
}

struct ClipboardSource {
    id: u32,
    payload: String,
}

pub(crate) struct Conn {
    fd: c_int,
    next_id: u32,
    objects: Vec<Object>,
    globals: Vec<Global>,
    rx: Vec<u8>,
    pending_fds: Vec<i32>,
    events: Vec<RawEvent>,
    compositor: u32,
    shm: u32,
    seat: u32,
    output: u32,
    xdg: u32,
    pointer: u32,
    keyboard: u32,
    pointer_surface: u32,
    output_w: i32,
    output_h: i32,
    mods: u32,
    sync_cb: u32,
    sync_done: bool,
    failed: bool,
    closed: bool,
    data_mgr: u32,
    data_device: u32,
    data_offer: u32,
    offer_mimes: Vec<String>,
    pending_offer: u32,
    pending_mimes: Vec<String>,
    sources: Vec<ClipboardSource>,
}

impl Conn {
    fn connect(path: &[u8]) -> Option<Conn> {
        let fd = crate::socket(
            crate::AF_UNIX,
            crate::SOCK_STREAM | crate::SOCK_CLOEXEC,
            0,
        );
        if fd < 0 {
            crate::dlog!("DESKTOP-FAIL socket errno={}", fd);
            return None;
        }
        let fd = fd as c_int;
        let sa = crate::SockAddrUn::path_name(path);
        let r = crate::connect_unix(fd as usize, sa.as_bytes());
        if r < 0 {
            crate::dlog!("DESKTOP-FAIL connect errno={}", r);
            crate::close(fd as usize);
            return None;
        }
        let mut c = Conn {
            fd,
            next_id: 2,
            objects: Vec::new(),
            globals: Vec::new(),
            rx: Vec::new(),
            pending_fds: Vec::new(),
            events: Vec::new(),
            compositor: 0,
            shm: 0,
            seat: 0,
            output: 0,
            xdg: 0,
            pointer: 0,
            keyboard: 0,
            pointer_surface: 0,
            output_w: 0,
            output_h: 0,
            mods: 0,
            sync_cb: 0,
            sync_done: false,
            failed: false,
            closed: false,
            data_mgr: 0,
            data_device: 0,
            data_offer: 0,
            offer_mimes: Vec::new(),
            pending_offer: 0,
            pending_mimes: Vec::new(),
            sources: Vec::new(),
        };
        crate::dlog!(
            "DESKTOP-CONNECTED socket={}",
            core::str::from_utf8(path).unwrap_or("?")
        );
        c.bootstrap()?;
        Some(c)
    }

    fn bootstrap(&mut self) -> Option<()> {
        let reg = self.alloc_id()?;
        let mut w = Writer::new(1, 1); // wl_display.get_registry
        w.u32(reg);
        if !self.send(&mut w) {
            return None;
        }
        self.add_object(reg, OT_REGISTRY)?;
        if !self.sync_wait(8000) {
            crate::dlog!("DESKTOP-FAIL initial-sync");
            return None;
        }
        self.compositor = self.bind_global("wl_compositor", 4, OT_COMPOSITOR)?;
        self.shm = self.bind_global("wl_shm", 1, OT_SHM)?;
        self.seat = self.bind_global("wl_seat", 5, OT_SEAT)?;
        self.output = self.bind_global("wl_output", 3, OT_OUTPUT)?;
        self.xdg = self.bind_global("xdg_wm_base", 1, OT_XDG_BASE)?;

        // Clipboard/selection is optional: a compositor without
        // wl_data_device_manager still gets a working desktop, with the
        // copy/paste shortcuts disabled and logged.
        if let Some(mgr) = self.bind_global("wl_data_device_manager", 3, OT_DATA_MGR) {
            self.data_mgr = mgr;
            let dd = self.alloc_id()?;
            let mut w = Writer::new(mgr, 1); // get_data_device
            w.u32(dd).u32(self.seat);
            if self.send(&mut w) && self.add_object(dd, OT_DATA_DEVICE).is_some() {
                self.data_device = dd;
            }
        } else {
            crate::dlog!("DESKTOP-CLIPBOARD-UNAVAILABLE no wl_data_device_manager");
        }

        let p = self.alloc_id()?;
        let mut w = Writer::new(self.seat, 0); // wl_seat.get_pointer
        w.u32(p);
        if !self.send(&mut w) {
            return None;
        }
        self.add_object(p, OT_POINTER)?;
        self.pointer = p;

        let k = self.alloc_id()?;
        let mut w = Writer::new(self.seat, 1); // wl_seat.get_keyboard
        w.u32(k);
        if !self.send(&mut w) {
            return None;
        }
        self.add_object(k, OT_KEYBOARD)?;
        self.keyboard = k;

        if !self.sync_wait(8000) {
            crate::dlog!("DESKTOP-FAIL bind-sync");
            return None;
        }
        crate::dlog!(
            "DESKTOP-REGISTRY globals={} pointer={} keyboard={}",
            self.globals.len(),
            self.pointer,
            self.keyboard
        );
        Some(())
    }

    fn alloc_id(&mut self) -> Option<u32> {
        if self.next_id == 0 || self.next_id >= 0xfe00_0000 {
            crate::dlog!("DESKTOP-FAIL object-id-exhausted");
            return None;
        }
        let id = self.next_id;
        self.next_id += 1;
        Some(id)
    }

    fn add_object(&mut self, id: u32, kind: u8) -> Option<()> {
        if self.objects.len() >= MAX_OBJECTS {
            crate::dlog!("DESKTOP-FAIL object-table-full");
            return None;
        }
        if self.objects.iter().any(|o| o.id == id) {
            crate::dlog!("DESKTOP-FAIL duplicate-object id={}", id);
            return None;
        }
        self.objects.push(Object { id, kind });
        Some(())
    }

    fn remove_object(&mut self, id: u32) {
        if let Some(pos) = self.objects.iter().position(|o| o.id == id) {
            self.objects.remove(pos);
        }
    }

    fn kind(&self, id: u32) -> Option<u8> {
        self.objects.iter().find(|o| o.id == id).map(|o| o.kind)
    }

    fn send(&self, w: &mut Writer) -> bool {
        let (data, _) = w.finish();
        match crate::wire::send_msg(self.fd, &data, &[]) {
            Ok(()) => true,
            Err(e) => {
                crate::dlog!("DESKTOP-SEND-FAIL errno={}", e);
                false
            }
        }
    }

    fn send_fd(&self, w: &mut Writer, fd: i32) -> bool {
        let (data, _) = w.finish();
        match crate::wire::send_msg(self.fd, &data, &[fd]) {
            Ok(()) => true,
            Err(e) => {
                crate::dlog!("DESKTOP-SEND-FAIL errno={}", e);
                false
            }
        }
    }

    fn request(&mut self, object: u32, opcode: u16, args: &[u32]) -> bool {
        let mut w = Writer::new(object, opcode);
        for a in args {
            w.u32(*a);
        }
        self.send(&mut w)
    }

    fn request_str(&mut self, object: u32, opcode: u16, s: &str) -> bool {
        let mut w = Writer::new(object, opcode);
        w.string(s);
        self.send(&mut w)
    }

    fn find_global(&self, iface: &str) -> Option<Global> {
        self.globals.iter().find(|g| g.interface == iface).cloned()
    }

    fn bind_global(&mut self, iface: &str, want: u32, kind: u8) -> Option<u32> {
        let g = self.find_global(iface)?;
        let version = g.version.min(want);
        let id = self.alloc_id()?;
        let mut w = Writer::new(2, 0); // wl_registry.bind
        w.u32(g.name).string(iface).u32(version).u32(id);
        if !self.send(&mut w) {
            return None;
        }
        self.add_object(id, kind)?;
        Some(id)
    }

    fn sync_wait(&mut self, timeout_ms: u32) -> bool {
        let Some(cb) = self.alloc_id() else { return false };
        let mut w = Writer::new(1, 0); // wl_display.sync
        w.u32(cb);
        if !self.send(&mut w) {
            return false;
        }
        if self.add_object(cb, OT_CALLBACK).is_none() {
            return false;
        }
        self.sync_cb = cb;
        self.sync_done = false;
        let deadline = now_ms().wrapping_add(timeout_ms);
        while !self.sync_done {
            if (deadline.wrapping_sub(now_ms()) as i32) <= 0 {
                return false;
            }
            if !self.pump(50) {
                return false;
            }
        }
        true
    }

    /// Poll once and parse every complete event.  Returns false on EOF,
    /// protocol error, or a poll failure.
    fn pump(&mut self, timeout_ms: i32) -> bool {
        if self.failed || self.closed {
            return false;
        }
        let mut pfd = [crate::PollFd::new(self.fd, crate::POLLIN)];
        let n = crate::poll(&mut pfd, timeout_ms as i64);
        if n < 0 {
            if n == crate::EINTR {
                return true;
            }
            crate::dlog!("DESKTOP-POLL-ERROR errno={}", n);
            return false;
        }
        if n == 0 {
            return true;
        }
        if pfd[0].revents & (crate::POLLERR | crate::POLLHUP | crate::POLLNVAL) != 0
            && pfd[0].revents & crate::POLLIN == 0
        {
            return false;
        }
        let mut buf = [0u8; 8192];
        loop {
            match crate::wire::recv_msg(self.fd, &mut buf) {
                Ok(Some((0, fds))) => {
                    for fd in fds {
                        crate::sys::close(fd);
                    }
                    return false;
                }
                Ok(Some((n, fds))) => {
                    if self.rx.len() + n > RX_CAP {
                        crate::dlog!("DESKTOP-FAIL rx-overflow");
                        self.failed = true;
                        return false;
                    }
                    self.rx.extend_from_slice(&buf[..n]);
                    for fd in fds {
                        if self.pending_fds.len() >= MAX_FDS {
                            crate::sys::close(fd);
                        } else {
                            self.pending_fds.push(fd);
                        }
                    }
                    if n == 0 {
                        self.parse();
                        return !self.failed;
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    if e == crate::EAGAIN as c_int {
                        break;
                    }
                    crate::dlog!("DESKTOP-RECV-FAIL errno={}", e);
                    return false;
                }
            }
        }
        self.parse();
        !self.failed
    }

    fn parse(&mut self) {
        let mut off = 0usize;
        while self.rx.len().saturating_sub(off) >= 8 {
            let object = u32::from_le_bytes(self.rx[off..off + 4].try_into().unwrap());
            let opcode = u16::from_le_bytes(self.rx[off + 4..off + 6].try_into().unwrap());
            let size = u16::from_le_bytes(self.rx[off + 6..off + 8].try_into().unwrap()) as usize;
            if size < 8 || size % 4 != 0 || off + size > self.rx.len() {
                break;
            }
            let payload = self.rx[off + 8..off + size].to_vec();
            self.handle_event(object, opcode, &payload);
            off += size;
            if self.failed {
                self.rx.clear();
                return;
            }
        }
        if off > 0 {
            self.rx.drain(..off);
        }
    }

    fn take_fd(&mut self) -> i32 {
        if self.pending_fds.is_empty() {
            -1
        } else {
            self.pending_fds.remove(0)
        }
    }

    fn push_event(&mut self, ev: RawEvent) {
        if self.events.len() < MAX_EVENTS {
            self.events.push(ev);
        }
    }

    fn handle_event(&mut self, object: u32, opcode: u16, payload: &[u8]) {
        let mut r = Reader::new(payload);
        if object == 1 {
            match opcode {
                0 => {
                    if let (Ok(o), Ok(c), Ok(m)) = (r.u32(), r.u32(), r.string(object)) {
                        crate::dlog!("DESKTOP-PROTOCOL-ERROR object={} code={} msg=\"{}\"", o, c, m);
                        self.failed = true;
                        self.push_event(RawEvent::Error { object: o, code: c, message: m });
                    }
                }
                1 => {
                    if let Ok(id) = r.u32() {
                        self.remove_object(id);
                    }
                }
                _ => {}
            }
            return;
        }
        let Some(kind) = self.kind(object) else { return };
        match kind {
            OT_REGISTRY => {
                if opcode == 0 {
                    if let (Ok(name), Ok(iface), Ok(version)) =
                        (r.u32(), r.string(object), r.u32())
                    {
                        if self.globals.len() < MAX_GLOBALS {
                            self.globals.push(Global { name, interface: iface, version });
                        }
                    }
                }
            }
            OT_CALLBACK => {
                if opcode == 0 {
                    if r.u32().is_ok() && object == self.sync_cb {
                        self.sync_done = true;
                    }
                }
            }
            OT_SEAT => match opcode {
                0 => {
                    let _ = r.u32();
                }
                1 => {
                    let _ = r.string(object);
                }
                _ => {}
            },
            OT_OUTPUT => match opcode {
                0 => {
                    let _ = (r.i32(), r.i32(), r.i32(), r.i32(), r.i32());
                    let _ = (r.string(object), r.string(object));
                    let _ = r.u32();
                }
                1 => {
                    let _ = r.u32();
                    if let (Ok(w), Ok(h), Ok(_)) = (r.i32(), r.i32(), r.u32()) {
                        if w > 0 && h > 0 {
                            self.output_w = w;
                            self.output_h = h;
                            self.push_event(RawEvent::Output { width: w, height: h });
                        }
                    }
                }
                _ => {}
            },
            OT_POINTER => match opcode {
                0 => {
                    if let (Ok(_serial), Ok(surface), Ok(x), Ok(y)) =
                        (r.u32(), r.u32(), r.i32(), r.i32())
                    {
                        self.pointer_surface = surface;
                        self.push_event(RawEvent::PointerEnter { surface, x: x / 256, y: y / 256 });
                    }
                }
                1 => {
                    if let (Ok(_serial), Ok(surface)) = (r.u32(), r.u32()) {
                        if self.pointer_surface == surface {
                            self.pointer_surface = 0;
                        }
                        self.push_event(RawEvent::PointerLeave { surface });
                    }
                }
                2 => {
                    if let (Ok(_time), Ok(x), Ok(y)) = (r.u32(), r.i32(), r.i32()) {
                        self.push_event(RawEvent::PointerMotion {
                            surface: self.pointer_surface,
                            x: x / 256,
                            y: y / 256,
                        });
                    }
                }
                3 => {
                    if let (Ok(serial), Ok(_time), Ok(button), Ok(state)) =
                        (r.u32(), r.u32(), r.u32(), r.u32())
                    {
                        self.push_event(RawEvent::PointerButton {
                            surface: self.pointer_surface,
                            surface_local_x: 0,
                            surface_local_y: 0,
                            button,
                            serial,
                            pressed: state == 1,
                        });
                    }
                }
                4 => {
                    // wl_pointer.axis(time, axis, value).  Value is fixed
                    // point 1/256; positive is the conventional "wheel down"
                    // (content moves up).  Convert to whole steps here and let
                    // the shell decide whether the terminal consumes it.
                    if let (Ok(_time), Ok(_axis), Ok(value)) = (r.u32(), r.u32(), r.i32()) {
                        let steps = value / 256;
                        if steps != 0 {
                            self.push_event(RawEvent::PointerAxis {
                                surface: self.pointer_surface,
                                steps,
                            });
                        }
                    }
                }
                _ => {}
            },
            OT_KEYBOARD => match opcode {
                0 => {
                    let fd = self.take_fd();
                    if fd >= 0 {
                        crate::sys::close(fd);
                    }
                }
                1 => {
                    if let Ok(_serial) = r.u32() {
                        if let Ok(surface) = r.u32() {
                            let _ = r.skip_array(object);
                            self.push_event(RawEvent::KeyboardEnter { surface });
                        }
                    }
                }
                2 => {
                    if let (Ok(_serial), Ok(surface)) = (r.u32(), r.u32()) {
                        self.push_event(RawEvent::KeyboardLeave { surface });
                    }
                }
                3 => {
                    if let (Ok(serial), Ok(_time), Ok(key), Ok(state)) =
                        (r.u32(), r.u32(), r.u32(), r.u32())
                    {
                        self.push_event(RawEvent::Key {
                            key,
                            pressed: state == 1,
                            mods: self.mods,
                            serial,
                        });
                    }
                }
                4 => {
                    if let (Ok(_serial), Ok(mods), Ok(_a), Ok(_b), Ok(_c)) =
                        (r.u32(), r.u32(), r.u32(), r.u32(), r.u32())
                    {
                        self.mods = mods;
                    }
                }
                _ => {}
            },
            OT_XDG_BASE => {
                if opcode == 0 {
                    if let Ok(serial) = r.u32() {
                        let _ = self.request(object, 3, &[serial]); // pong
                    }
                }
            }
            OT_XDG_SURFACE => {
                if opcode == 0 {
                    if let Ok(serial) = r.u32() {
                        self.push_event(RawEvent::XdgConfigure {
                            xdg_surface: object,
                            serial,
                        });
                    }
                }
            }
            OT_XDG_TOPLEVEL => match opcode {
                0 => {
                    if let (Ok(w), Ok(h), Ok(states)) = (r.i32(), r.i32(), r.array(object)) {
                        let mut st = 0u32;
                        for c in states.chunks_exact(4) {
                            st |= u32::from_le_bytes(c.try_into().unwrap());
                        }
                        self.push_event(RawEvent::ToplevelConfigure {
                            toplevel: object,
                            width: w,
                            height: h,
                            states: st,
                        });
                    }
                }
                1 => {
                    self.push_event(RawEvent::CloseToplevel { toplevel: object });
                }
                _ => {}
            },
            OT_BUFFER => {
                if opcode == 0 {
                    // wl_buffer.release has no arguments; the event's object
                    // id is the released buffer.
                    self.push_event(RawEvent::BufferRelease { buffer: object });
                }
            }
            OT_DATA_MGR => {}
            OT_DATA_SOURCE => match opcode {
                0 => {
                    // wl_data_source.target is drag-and-drop only; the
                    // desktop has no DnD source.
                    let _ = r.opt_string(object);
                }
                1 => {
                    // wl_data_source.send(mime, fd): the compositor forwards
                    // the receiver's pipe write end here.  Write the payload
                    // and close it so the receiver sees EOF.
                    let fd = self.take_fd();
                    let mime = r.string(object).unwrap_or_default();
                    let payload = self
                        .sources
                        .iter()
                        .find(|s| s.id == object)
                        .map(|s| s.payload.clone());
                    let mut wrote = -1i64;
                    if let Some(payload) = payload {
                        if mime == CLIPBOARD_MIME || mime == CLIPBOARD_MIME_PLAIN {
                            if fd >= 0 {
                                wrote = write_all_fd(fd, payload.as_bytes());
                            }
                        }
                    }
                    if fd >= 0 {
                        crate::sys::close(fd);
                    }
                    crate::dlog!(
                        "DESKTOP-CLIPBOARD-SEND source={} mime=\"{}\" bytes={}",
                        object,
                        mime,
                        wrote
                    );
                }
                2 => {
                    crate::dlog!("DESKTOP-CLIPBOARD-CANCELLED source={}", object);
                    // A cancelled source is no longer valid.  Destroy the
                    // protocol object and drop its payload.
                    self.destroy_source(object);
                }
                _ => {}
            },
            OT_DATA_DEVICE => match opcode {
                0 => {
                    // data_offer: a server-created offer precedes its MIME
                    // list and either a selection or DnD enter event.
                    if let Ok(id) = r.u32() {
                        if self.pending_offer != 0 && self.pending_offer != id {
                            self.destroy_offer(self.pending_offer);
                        }
                        self.pending_offer = id;
                        self.pending_mimes.clear();
                        if self.kind(id).is_none() {
                            let _ = self.add_object(id, OT_DATA_OFFER);
                        }
                        crate::dlog!("DESKTOP-CLIPBOARD-DATA-OFFER id={}", id);
                    }
                }
                1 | 3 => {
                    // enter/motion: DnD is not implemented by the desktop.
                    // Drop the transient offer; a later selection offer is
                    // independent and will create a fresh object.
                    self.discard_pending_offer("dnd-ignored");
                }
                2 | 4 => {}
                5 => {
                    if let Ok(id) = r.u32() {
                        if id == 0 {
                            self.clear_offer("selection-null");
                        } else {
                            let mimes = core::mem::take(&mut self.pending_mimes);
                            if self.pending_offer != id {
                                // A well-formed selection always follows its
                                // data_offer event.  Accept the id but start
                                // with no MIME list rather than trusting an
                                // out-of-order offer.
                                crate::dlog!(
                                    "DESKTOP-CLIPBOARD-UNPAIRED-OFFER id={} pending={}",
                                    id,
                                    self.pending_offer
                                );
                                self.discard_pending_offer("unpaired-selection");
                                if self.kind(id).is_none() {
                                    let _ = self.add_object(id, OT_DATA_OFFER);
                                }
                            }
                            self.destroy_offer(self.data_offer);
                            self.data_offer = id;
                            self.offer_mimes = mimes;
                            self.pending_offer = 0;
                            crate::dlog!(
                                "DESKTOP-CLIPBOARD-OFFER id={} mimes={}",
                                id,
                                self.offer_mimes.len()
                            );
                        }
                    }
                }
                _ => {}
            },
            OT_DATA_OFFER => {
                if opcode == 0 {
                    if let Ok(mime) = r.string(object) {
                        if object == self.pending_offer
                            && self.pending_mimes.len() < MAX_CLIPBOARD_OFFER_MIMES
                            && !self.pending_mimes.iter().any(|m| m == &mime)
                        {
                            self.pending_mimes.push(mime.clone());
                        }
                        crate::dlog!("DESKTOP-CLIPBOARD-OFFER-MIME mime=\"{}\"", mime);
                    }
                }
            }
            _ => {}
        }
    }

    fn destroy_offer(&mut self, id: u32) {
        if id == 0 {
            return;
        }
        self.request(id, 2, &[]); // wl_data_offer.destroy
        self.remove_object(id);
    }

    fn discard_pending_offer(&mut self, reason: &str) {
        if self.pending_offer != 0 {
            crate::dlog!(
                "DESKTOP-CLIPBOARD-DISCARD id={} reason={}",
                self.pending_offer,
                reason
            );
            self.destroy_offer(self.pending_offer);
            self.pending_offer = 0;
            self.pending_mimes.clear();
        }
    }

    fn clear_offer(&mut self, reason: &str) {
        self.discard_pending_offer(reason);
        self.destroy_offer(self.data_offer);
        self.data_offer = 0;
        self.offer_mimes.clear();
        crate::dlog!("DESKTOP-CLIPBOARD-CLEAR reason={}", reason);
    }

    fn destroy_source(&mut self, id: u32) {
        self.request(id, 1, &[]); // wl_data_source.destroy
        self.remove_object(id);
        if let Some(pos) = self.sources.iter().position(|s| s.id == id) {
            self.sources.remove(pos);
        }
    }

    /// Replace the compositor selection with a new text data source.  The
    /// previous source stays alive until the compositor's `cancelled` event,
    /// because an in-flight `send` may still target it.
    fn set_clipboard_text(&mut self, text: &str, serial: u32) -> bool {
        if self.data_mgr == 0 || self.data_device == 0 {
            crate::dlog!("DESKTOP-CLIPBOARD-SET-FAIL no-data-device");
            return false;
        }
        if text.is_empty() {
            let mut w = Writer::new(self.data_device, 1); // set_selection(NULL)
            w.u32(0).u32(serial);
            let ok = self.send(&mut w);
            crate::dlog!("DESKTOP-CLIPBOARD-CLEAR-REQUEST ok={}", ok as u8);
            return ok;
        }
        if text.len() > MAX_CLIPBOARD_TEXT {
            crate::dlog!(
                "DESKTOP-CLIPBOARD-SET-FAIL text-too-large len={} max={}",
                text.len(),
                MAX_CLIPBOARD_TEXT
            );
            return false;
        }
        // Reap sources that the compositor already cancelled.
        while self.sources.len() >= MAX_CLIPBOARD_SOURCES {
            let Some(id) = self.sources.first().map(|s| s.id) else { break };
            crate::dlog!("DESKTOP-CLIPBOARD-SOURCE-LIMIT evict={}", id);
            self.destroy_source(id);
        }
        let Some(source) = self.alloc_id() else { return false };
        let mut w = Writer::new(self.data_mgr, 0); // create_data_source
        w.u32(source);
        if !self.send(&mut w) || self.add_object(source, OT_DATA_SOURCE).is_none() {
            return false;
        }
        self.sources.push(ClipboardSource {
            id: source,
            payload: String::from(text),
        });
        for mime in [CLIPBOARD_MIME, CLIPBOARD_MIME_PLAIN] {
            let mut w = Writer::new(source, 0); // wl_data_source.offer
            w.string(mime);
            if !self.send(&mut w) {
                return false;
            }
        }
        let mut w = Writer::new(self.data_device, 1); // set_selection
        w.u32(source).u32(serial);
        if !self.send(&mut w) {
            return false;
        }
        crate::dlog!(
            "DESKTOP-CLIPBOARD-SET source={} len={} serial={} mimes=2",
            source,
            text.len(),
            serial
        );
        true
    }

    fn clipboard_mime(&self) -> Option<String> {
        for want in [CLIPBOARD_MIME, CLIPBOARD_MIME_PLAIN, "UTF8_STRING"] {
            if self.offer_mimes.iter().any(|m| m == want) {
                return Some(String::from(want));
            }
        }
        // Accept another textual MIME (for example text/html from a foreign
        // client) as plain bytes, but never request image/* or binary data.
        self.offer_mimes
            .iter()
            .find(|m| m.starts_with("text/"))
            .cloned()
    }

    /// Ask the current selection owner for its bytes.  The compositor
    /// forwards the pipe write end to the owner as `wl_data_source.send`;
    /// both the source service (when this process owns the selection) and the
    /// pipe read run inside this bounded wait.
    fn get_clipboard_text(&mut self, serial: u32) -> Option<String> {
        let offer = self.data_offer;
        if offer == 0 || self.offer_mimes.is_empty() {
            crate::dlog!("DESKTOP-CLIPBOARD-GET-FAIL no-offer");
            return None;
        }
        let Some(mime) = self.clipboard_mime() else {
            return None;
        };
        let mut accept = Writer::new(offer, 0); // wl_data_offer.accept
        accept.u32(serial).string(&mime);
        if !self.send(&mut accept) {
            return None;
        }
        let mut fds = [0i32; 2];
        if crate::pipe(&mut fds) < 0 {
            crate::dlog!("DESKTOP-CLIPBOARD-GET-FAIL pipe");
            return None;
        }
        let (read_fd, write_fd) = (fds[0], fds[1]);
        let mut recv = Writer::new(offer, 1); // wl_data_offer.receive
        recv.string(&mime);
        let sent = self.send_fd(&mut recv, write_fd);
        crate::sys::close(write_fd);
        if !sent {
            crate::sys::close(read_fd);
            return None;
        }
        let deadline = now_ms().wrapping_add(CLIPBOARD_TIMEOUT_MS);
        let mut out: Vec<u8> = Vec::new();
        let mut eof = false;
        while !eof {
            if self.failed || self.closed {
                crate::sys::close(read_fd);
                return None;
            }
            if (deadline.wrapping_sub(now_ms()) as i32) <= 0 {
                crate::dlog!(
                    "DESKTOP-CLIPBOARD-GET-TIMEOUT offer={} bytes={} source_sends={}",
                    offer,
                    out.len(),
                    self.sources.len()
                );
                break;
            }
            // Process our own `wl_data_source.send` if this process owns the
            // selection; external owners write from their own event loop.
            self.pump(2);
            let mut pfd = [crate::PollFd::new(read_fd, crate::POLLIN)];
            let n = crate::poll(&mut pfd, 5);
            if n > 0
                && pfd[0].revents & (crate::POLLIN | crate::POLLHUP | crate::POLLERR | crate::POLLNVAL)
                    != 0
            {
                let mut buf = [0u8; 256];
                let r = crate::read(read_fd as usize, &mut buf);
                if r > 0 {
                    let take = (r as usize).min(MAX_CLIPBOARD_TEXT.saturating_sub(out.len()));
                    out.extend_from_slice(&buf[..take]);
                    if take < r as usize {
                        crate::dlog!(
                            "DESKTOP-CLIPBOARD-GET-TRUNCATED offer={} limit={}",
                            offer,
                            MAX_CLIPBOARD_TEXT
                        );
                        break;
                    }
                } else if r == 0 {
                    eof = true;
                } else if r != crate::EAGAIN && r != crate::EINTR {
                    crate::dlog!("DESKTOP-CLIPBOARD-GET-FAIL read={}", r);
                    break;
                }
            }
        }
        crate::sys::close(read_fd);
        if !eof {
            crate::dlog!(
                "DESKTOP-CLIPBOARD-GET-INCOMPLETE offer={} bytes={}",
                offer,
                out.len()
            );
        }
        let text = core::str::from_utf8(&out).ok().map(String::from);
        if text.is_none() {
            crate::dlog!("DESKTOP-CLIPBOARD-GET-FAIL utf8 bytes={}", out.len());
        } else {
            crate::dlog!(
                "DESKTOP-CLIPBOARD-GET offer={} mime=\"{}\" bytes={} eof={}",
                offer,
                mime,
                out.len(),
                eof as u8
            );
        }
        text
    }

    fn close(&mut self) {
        if !self.closed {
            self.closed = true;
            for fd in self.pending_fds.drain(..) {
                crate::sys::close(fd);
            }
            crate::sys::close(self.fd);
        }
    }
}

fn write_all_fd(fd: i32, mut buf: &[u8]) -> i64 {
    let mut total = 0i64;
    while !buf.is_empty() {
        let n = crate::write(fd as usize, buf);
        if n <= 0 {
            return if total == 0 { n as i64 } else { total };
        }
        total += n as i64;
        buf = &buf[n as usize..];
    }
    total
}

// ---------------------------------------------------------------------------
// shm buffers
// ---------------------------------------------------------------------------

pub(crate) struct SurfaceBuffer {
    pool: u32,
    buffer: u32,
    map: *mut u32,
    map_len: usize,
    width: i32,
    height: i32,
    stride: i32,
    format: u32,
}

impl SurfaceBuffer {
    fn alloc(conn: &mut Conn, width: i32, height: i32, format: u32) -> Option<SurfaceBuffer> {
        if width <= 0 || height <= 0 || width > MAX_DIM || height > MAX_DIM {
            crate::dlog!("DESKTOP-FAIL bad-buffer-size {}x{}", width, height);
            return None;
        }
        let stride = width * 4;
        let size = (stride as i64 * height as i64) as usize;
        if size == 0 || size > MAX_SHM_POOL {
            crate::dlog!("DESKTOP-FAIL buffer-too-large {}", size);
            return None;
        }
        let mfd = crate::memfd_create(b"ferrum-desktop-shm", crate::MFD_CLOEXEC);
        if mfd < 0 {
            crate::dlog!("DESKTOP-FAIL memfd errno={}", mfd);
            return None;
        }
        let mfd = mfd as i32;
        if crate::ftruncate(mfd as usize, size as u64) < 0 {
            crate::dlog!("DESKTOP-FAIL ftruncate");
            crate::sys::close(mfd);
            return None;
        }
        let map = crate::mmap_fd(
            mfd as usize,
            size,
            crate::PROT_READ | crate::PROT_WRITE,
            crate::MAP_SHARED,
            0,
        );
        if map < 0 {
            crate::dlog!("DESKTOP-FAIL mmap-shm errno={}", map);
            crate::sys::close(mfd);
            return None;
        }
        let map = map as *mut u32;

        let Some(pool) = conn.alloc_id() else {
            crate::sys::munmap(map as *mut u8, size);
            crate::sys::close(mfd);
            return None;
        };
        let mut w = Writer::new(conn.shm, 0); // wl_shm.create_pool
        w.u32(pool).u32(size as u32);
        if !conn.send_fd(&mut w, mfd) || conn.add_object(pool, OT_POOL).is_none() {
            crate::sys::munmap(map as *mut u8, size);
            crate::sys::close(mfd);
            return None;
        }
        crate::sys::close(mfd);

        let Some(buffer) = conn.alloc_id() else {
            conn.request(pool, 1, &[]);
            conn.remove_object(pool);
            crate::sys::munmap(map as *mut u8, size);
            return None;
        };
        let mut w = Writer::new(pool, 0); // wl_shm_pool.create_buffer
        w.u32(buffer)
            .u32(0)
            .u32(width as u32)
            .u32(height as u32)
            .u32(stride as u32)
            .u32(format);
        if !conn.send(&mut w) || conn.add_object(buffer, OT_BUFFER).is_none() {
            conn.request(pool, 1, &[]);
            conn.remove_object(pool);
            crate::sys::munmap(map as *mut u8, size);
            return None;
        }
        Some(SurfaceBuffer {
            pool,
            buffer,
            map,
            map_len: size,
            width,
            height,
            stride,
            format,
        })
    }

    fn pixels(&mut self) -> &mut [u32] {
        let n = (self.stride as usize * self.height as usize) / 4;
        unsafe { core::slice::from_raw_parts_mut(self.map, n) }
    }

    /// Re-point this buffer at a smaller rectangle of the same pool.  A new
    /// `wl_shm_pool.create_buffer` object is cheap (no new memfd, no new
    /// mapping, no new arena granule): the compositor sizes a surface from the
    /// `wl_buffer`, so a plain canvas shrink would keep presenting the old
    /// dimensions.  Returns the superseded buffer id, which the caller must
    /// destroy only after the new buffer has been committed (destroying a
    /// buffer that is still attached to a surface is a protocol error).
    /// Returns `None` when the requested geometry does not fit the mapping.
    fn rebind(&mut self, conn: &mut Conn, width: i32, height: i32) -> Option<u32> {
        if width <= 0 || height <= 0 || width > MAX_DIM || height > MAX_DIM {
            return None;
        }
        let stride = width * 4;
        let need = (stride as i64 * height as i64) as usize;
        if need == 0 || need > self.map_len {
            return None;
        }
        let buffer = conn.alloc_id()?;
        let mut w = Writer::new(self.pool, 0); // wl_shm_pool.create_buffer
        w.u32(buffer)
            .u32(0)
            .u32(width as u32)
            .u32(height as u32)
            .u32(stride as u32)
            .u32(self.format);
        if !conn.send(&mut w) || conn.add_object(buffer, OT_BUFFER).is_none() {
            return None;
        }
        let old = self.buffer;
        self.buffer = buffer;
        self.width = width;
        self.height = height;
        self.stride = stride;
        Some(old)
    }

    fn px_stride(&self) -> i32 {
        self.stride / 4
    }

    fn destroy(&mut self, conn: &mut Conn) {
        conn.request(self.buffer, 0, &[]);
        conn.remove_object(self.buffer);
        conn.request(self.pool, 1, &[]);
        conn.remove_object(self.pool);
        if !self.map.is_null() {
            crate::sys::munmap(self.map as *mut u8, self.map_len);
            self.map = core::ptr::null_mut();
        }
    }
}

// ---------------------------------------------------------------------------
// windows and layers
// ---------------------------------------------------------------------------

pub struct Window {
    pub id: usize,
    pub title: String,
    pub app_id: String,
    pub surface: u32,
    pub xdg_surface: u32,
    pub toplevel: u32,
    pub buf: Option<SurfaceBuffer>,
    /// Buffer objects superseded by an in-place `wl_shm_pool` rebind.  Their
    /// storage is the same pool mapping, so only the object must be destroyed,
    /// and only after the replacement buffer has been committed (a buffer that
    /// is still attached to a surface must not be destroyed).
    pub retired_ids: Vec<u32>,
    pub w: i32,
    pub h: i32,
    pub base_w: i32,
    pub base_h: i32,
    pub configured: bool,
    pub cfg_serial: u32,
    pub cfg_w: i32,
    pub cfg_h: i32,
    pub cfg_states: u32,
    pub ready: bool,
    pub focused: bool,
    pub dragging: bool,
    pub released: bool,
    pub released_once: bool,
    pub close_requested: bool,
    pub mapped: bool,
    pub maximized: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Hit {
    Title,
    Close,
    Max,
    Content,
}

impl Window {
    pub fn frame(&self) -> i32 {
        if self.maximized {
            0
        } else {
            theme::chrome::FRAME
        }
    }

    pub fn body_rect(&self) -> Rect {
        let f = self.frame();
        Rect::new(f, f, (self.w - f * 2).max(0), (self.h - f * 2).max(0))
    }

    pub fn content_rect(&self) -> Rect {
        let body = self.body_rect();
        let inner = body.inset(1);
        if self.maximized {
            // No title bar is drawn for a maximized window, so the client
            // owns the full body (this is what lets GNOME Shell's own panel
            // receive pointer input at the top edge).
            return inner;
        }
        Rect::new(
            inner.x,
            inner.y + TITLE_H,
            inner.w.max(0),
            (inner.h - TITLE_H).max(0),
        )
    }

    fn button_center(&self, which: u8) -> (i32, i32) {
        let body = self.body_rect();
        let inner = body.inset(1);
        let y = inner.y + TITLE_H / 2;
        let close_x = inner.right() - 16;
        let max_x = close_x - 22;
        if which == 0 {
            (close_x, y)
        } else {
            (max_x, y)
        }
    }

    pub fn close_rect(&self) -> Rect {
        let (cx, cy) = self.button_center(0);
        Rect::new(cx - 9, cy - 9, 20, 20)
    }

    pub fn max_rect(&self) -> Rect {
        let (cx, cy) = self.button_center(1);
        Rect::new(cx - 9, cy - 9, 20, 20)
    }

    pub fn hit(&self, x: i32, y: i32) -> Hit {
        if self.close_rect().contains(x, y) {
            Hit::Close
        } else if self.max_rect().contains(x, y) {
            Hit::Max
        } else {
            let f = self.frame();
            if x >= f
                && x < self.w - f
                && y >= f
                && y < f + TITLE_H
            {
                Hit::Title
            } else {
                Hit::Content
            }
        }
    }

    fn draw_chrome(
        canvas: &mut Canvas,
        title: &str,
        w: i32,
        h: i32,
        focused: bool,
        accent: u32,
        maximized: bool,
    ) {
        let f = if maximized { 0 } else { theme::chrome::FRAME };
        let rad = if maximized { 0 } else { theme::chrome::RADIUS };
        let body = Rect::new(f, f, (w - f * 2).max(0), (h - f * 2).max(0));
        // The ARGB surface carries a transparent shadow margin around a
        // rounded body.  The compositor blends it over wallpaper and any
        // window below; no compositor-side shadow protocol is involved.
        if f > 0 {
            for i in 0..5 {
                let spread = 7 - i;
                let alpha = 60 + i as u32 * 30;
                let rr = Rect::new(
                    body.x - spread,
                    body.y - spread + 2,
                    body.w + spread * 2,
                    body.h + spread * 2,
                );
                canvas.round_rect(
                    rr,
                    rad + spread,
                    crate::ui::with_alpha(theme::color::SHADOW, alpha as u8),
                );
            }
        }
        let border = if focused {
            theme::color::ACCENT_DIM
        } else {
            theme::color::BORDER_SOFT
        };
        canvas.round_rect(body, rad, border);
        let inner = body.inset(1);
        canvas.round_rect(inner, (rad - 1).max(0), theme::color::WINDOW);

        let title_fill = if focused {
            theme::color::TITLE_ON
        } else {
            theme::color::TITLE_OFF
        };
        canvas.round_rect(
            Rect::new(inner.x, inner.y, inner.w, TITLE_H + (rad - 1).max(0)),
            (rad - 1).max(0),
            title_fill,
        );
        canvas.fill(
            Rect::new(
                inner.x,
                inner.y + (rad - 1).max(0),
                inner.w,
                TITLE_H - (rad - 1).max(0),
            ),
            title_fill,
        );
        canvas.fill(
            Rect::new(inner.x, inner.y + TITLE_H - 1, inner.w, 1),
            if focused { accent } else { theme::color::BORDER_SOFT },
        );
        if focused {
            canvas.fill(Rect::new(inner.x + 12, inner.y + 9, 3, 12), accent);
        }
        canvas.text_clipped(
            inner.x + 22,
            inner.y + 7,
            title,
            (inner.w - 100).max(16),
            if focused { theme::color::TEXT } else { theme::color::SUBTEXT },
            1,
        );

        let (ccx, ccy) = (
            inner.right() - 16,
            inner.y + TITLE_H / 2,
        );
        canvas.circle(ccx, ccy, 8, theme::color::CLOSE_BG);
        canvas.line(ccx - 3, ccy - 3, ccx + 3, ccy + 3, theme::color::RED);
        canvas.line(ccx + 3, ccy - 3, ccx - 3, ccy + 3, theme::color::RED);
        let (mcx, mcy) = (ccx - 22, ccy);
        canvas.circle(mcx, mcy, 8, theme::color::MAX_BG);
        canvas.stroke(
            Rect::new(mcx - 3, mcy - 3, 7, 7),
            if focused { accent } else { theme::color::MUTED },
            1,
        );
    }

    fn render<F>(&mut self, f: F) -> bool
    where
        F: FnOnce(&mut Canvas),
    {
        let (w, h, focused, title, app, maximized) = (
            self.w,
            self.h,
            self.focused,
            self.title.clone(),
            self.app_id.clone(),
            self.maximized,
        );
        let content = self.content_rect();
        let accent = theme::app_accent(&app);
        let Some(buf) = self.buf.as_mut() else { return false };
        let stride = buf.px_stride();
        let pixels = buf.pixels();
        let mut canvas = Canvas::new_argb(pixels, w, h, stride);
        canvas.clear(0);
        // A maximized client owns the whole surface.  The toolkit's 32 px
        // title bar would cover the client's own top bar (GNOME Shell's
        // Activities/panel strip), so draw no chrome and no title there.
        if !maximized {
            Window::draw_chrome(&mut canvas, &title, w, h, focused, accent, maximized);
        }
        canvas.set_clip(content);
        f(&mut canvas);
        if !maximized {
            canvas.set_clip(Rect::new(0, 0, w, h));
            let body = Rect::new(
                theme::chrome::FRAME,
                theme::chrome::FRAME,
                (w - theme::chrome::FRAME * 2).max(0),
                (h - theme::chrome::FRAME * 2).max(0),
            );
            canvas.mask_round_corners(
                body.inset(1),
                (theme::chrome::RADIUS - 1).max(0),
            );
        }
        true
    }
}


pub struct Layer {
    pub surface: u32,
    pub buf: SurfaceBuffer,
    pub region: u32,
    pub w: i32,
    pub h: i32,
    /// wl_surface.attach offset (surface-local placement for role-less shell
    /// layers; there is no layer-shell protocol).
    pub x: i32,
    pub y: i32,
}

impl Layer {
    fn render<F>(&mut self, f: F)
    where
        F: FnOnce(&mut Canvas),
    {
        let (w, h) = (self.w, self.h);
        let stride = self.buf.px_stride();
        let argb = self.buf.format == FORMAT_ARGB8888;
        let pixels = self.buf.pixels();
        let mut canvas = if argb {
            Canvas::new_argb(pixels, w, h, stride)
        } else {
            Canvas::new(pixels, w, h, stride)
        };
        f(&mut canvas);
    }
}

// ---------------------------------------------------------------------------
// desktop client
// ---------------------------------------------------------------------------

pub enum Event {
    Output { width: i32, height: i32 },
    PointerEnter { window: Option<usize>, x: i32, y: i32 },
    Motion { window: Option<usize>, x: i32, y: i32 },
    Button { window: Option<usize>, x: i32, y: i32, button: u32, pressed: bool },
    PanelButton { x: i32, y: i32, pressed: bool },
    DockButton { x: i32, y: i32, pressed: bool },
    MenuButton { x: i32, y: i32, pressed: bool },
    BackgroundButton { x: i32, y: i32, pressed: bool },
    Key { key: u32, pressed: bool, mods: u32 },
    /// Vertical wheel steps over a surface; positive means "wheel down"
    /// (towards newer content), matching `wl_pointer.axis`.
    Axis { window: Option<usize>, steps: i32 },
    Focus { window: Option<usize> },
    Configure { window: usize, width: i32, height: i32, states: u32 },
    Maximize { window: usize },
    Close { window: usize },
    Drag { window: usize },
    DragEnd { window: usize },
    Error,
}

pub struct Desktop {
    pub conn: Conn,
    pub width: i32,
    pub height: i32,
    pub background: Option<Layer>,
    pub panel: Option<Layer>,
    pub dock: Option<Layer>,
    /// The launcher overlay layer.  It is allocated once (full-screen ARGB)
    /// and reused for every open/close cycle: opening re-renders and commits
    /// it, closing attaches NULL and commits.  Allocating a fresh 4 MiB shm
    /// buffer per toggle is what exhausted the native arena before the kernel
    /// returned `munmap` ranges to it.
    pub menu: Option<Layer>,
    /// Whether the launcher is currently mapped.  The layer itself outlives
    /// the toggle, so `menu.is_some()` no longer means "open".
    pub menu_shown: bool,
    pub menu_rect: Rect,
    pub windows: Vec<Window>,
    pub events: Vec<Event>,
    pub xdg_surfaces: Vec<(u32, u32)>,
    next_window_id: usize,
    pointer_surface: u32,
    pointer_window: Option<usize>,
    pointer_x: i32,
    pointer_y: i32,
    left_down: bool,
    pub mods: u32,
    keyboard_surface: u32,
    last_serial: u32,
    pub failed: bool,
    pub closed: bool,
}

impl Desktop {
    pub fn new(path: &[u8]) -> Option<Desktop> {
        let conn = Conn::connect(path)?;
        let width = if conn.output_w >= 64 { conn.output_w } else { 1024 };
        let height = if conn.output_h >= 64 { conn.output_h } else { 768 };
        crate::dlog!("DESKTOP-OUTPUT {}x{}", width, height);
        let desktop = Desktop {
            conn,
            width,
            height,
            background: None,
            panel: None,
            dock: None,
            menu: None,
            menu_shown: false,
            menu_rect: Rect::empty(),
            windows: Vec::new(),
            events: Vec::new(),
            xdg_surfaces: Vec::new(),
            next_window_id: 0,
            pointer_surface: 0,
            pointer_window: None,
            pointer_x: 0,
            pointer_y: 0,
            left_down: false,
            mods: 0,
            keyboard_surface: 0,
            last_serial: 0,
            failed: false,
            closed: false,
        };
        log_arena("startup");
        Some(desktop)
    }

    pub fn window(&self, id: usize) -> Option<&Window> {
        self.windows.iter().find(|w| w.id == id)
    }

    pub fn window_mut(&mut self, id: usize) -> Option<&mut Window> {
        self.windows.iter_mut().find(|w| w.id == id)
    }

    pub fn focused_window(&self) -> Option<usize> {
        self.windows.iter().find(|w| w.focused).map(|w| w.id)
    }

    pub fn focused_surface(&self) -> u32 {
        self.keyboard_surface
    }

    fn window_index_for_surface(&self, surface: u32) -> Option<usize> {
        self.windows.iter().position(|w| w.surface == surface)
    }

    fn window_index_for_xdg(&self, xdg: u32) -> Option<usize> {
        self.windows.iter().position(|w| w.xdg_surface == xdg)
    }

    fn push(&mut self, ev: Event) {
        if self.events.len() < MAX_EVENTS {
            self.events.push(ev);
        }
    }

    pub fn take_events(&mut self) -> Vec<Event> {
        core::mem::take(&mut self.events)
    }

    pub fn clipboard_available(&self) -> bool {
        self.conn.data_device != 0
    }

    pub fn clipboard_has_offer(&self) -> bool {
        self.conn.data_offer != 0 && !self.conn.offer_mimes.is_empty()
    }

    /// Publish `text` as the compositor selection (or clear it when empty).
    /// The serial is the most recent keyboard event serial, as required by
    /// wl_data_device.set_selection.
    pub fn copy_text(&mut self, text: &str) -> bool {
        let serial = self.last_serial.max(1);
        self.conn.set_clipboard_text(text, serial)
    }

    /// Request and read the current selection, bounded by CLIPBOARD_TIMEOUT_MS
    /// and MAX_CLIPBOARD_TEXT.  Returns None for no offer, unsupported MIME,
    /// timeout, invalid UTF-8 or protocol failure.
    pub fn paste_text(&mut self) -> Option<String> {
        let serial = self.last_serial.max(1);
        self.conn.get_clipboard_text(serial)
    }

    pub fn create_layer(&mut self, w: i32, h: i32, format: u32) -> Option<Layer> {
        if w <= 0 || h <= 0 || w > MAX_DIM || h > MAX_DIM {
            return None;
        }
        let Some(surface) = self.conn.alloc_id() else { return None };
        let mut wr = Writer::new(self.conn.compositor, 0); // create_surface
        wr.u32(surface);
        if !self.conn.send(&mut wr) || self.conn.add_object(surface, OT_SURFACE).is_none() {
            return None;
        }
        let buf = SurfaceBuffer::alloc(&mut self.conn, w, h, format)?;
        Some(Layer { surface, buf, region: 0, w, h, x: 0, y: 0 })
    }

    pub fn create_background(&mut self, format: u32) -> bool {
        let Some(layer) = self.create_layer(self.width, self.height, format) else {
            return false;
        };
        self.background = Some(layer);
        true
    }

    pub fn create_panel(&mut self, h: i32, format: u32) -> bool {
        let Some(layer) = self.create_layer(self.width, h, format) else {
            return false;
        };
        self.panel = Some(layer);
        true
    }

    /// A bottom dock is an ARGB role-less shell layer attached at the bottom
    /// edge with the standard `wl_surface.attach` offset.  No layer-shell or
    /// compositor-specific placement request is used.
    pub fn create_dock(&mut self, h: i32, format: u32) -> bool {
        let Some(mut layer) = self.create_layer(self.width, h, format) else {
            return false;
        };
        layer.x = 0;
        layer.y = self.height - h;
        self.dock = Some(layer);
        true
    }

    pub fn render_background<F>(&mut self, f: F) -> bool
    where
        F: FnOnce(&mut Canvas),
    {
        let (surface, buffer, w, h, x, y) = {
            let Some(layer) = self.background.as_mut() else { return false };
            layer.render(f);
            (layer.surface, layer.buf.buffer, layer.w, layer.h, layer.x, layer.y)
        };
        self.present_layer_surface(surface, buffer, x, y, w, h);
        true
    }

    pub fn render_panel<F>(&mut self, f: F) -> bool
    where
        F: FnOnce(&mut Canvas),
    {
        let (surface, buffer, w, h, x, y) = {
            let Some(layer) = self.panel.as_mut() else { return false };
            layer.render(f);
            (layer.surface, layer.buf.buffer, layer.w, layer.h, layer.x, layer.y)
        };
        self.present_layer_surface(surface, buffer, x, y, w, h);
        true
    }

    pub fn render_dock<F>(&mut self, f: F) -> bool
    where
        F: FnOnce(&mut Canvas),
    {
        let (surface, buffer, w, h, x, y) = {
            let Some(layer) = self.dock.as_mut() else { return false };
            layer.render(f);
            (layer.surface, layer.buf.buffer, layer.w, layer.h, layer.x, layer.y)
        };
        self.present_layer_surface(surface, buffer, x, y, w, h);
        true
    }

    fn present_layer_surface(&mut self, surface: u32, buffer: u32, x: i32, y: i32, w: i32, h: i32) {
        self.conn.request(surface, 1, &[buffer, x as u32, y as u32]); // attach
        self.conn.request(surface, 9, &[0, 0, w as u32, h as u32]); // damage_buffer
        self.conn.request(surface, 6, &[]); // commit
    }

    pub fn new_window(&mut self, title: &str, app_id: &str, w: i32, h: i32) -> Option<usize> {
        if self.windows.len() >= MAX_WINDOWS {
            crate::dlog!("DESKTOP-FAIL window-limit {}", MAX_WINDOWS);
            return None;
        }
        // `w`/`h` are the application's logical body size; the surface adds a
        // transparent shadow margin on every side.
        let f = theme::chrome::FRAME;
        let total_w = w + f * 2;
        let total_h = h + f * 2;
        if w <= 0 || h <= 0 || total_w > MAX_DIM || total_h > MAX_DIM {
            return None;
        }
        let id = self.next_window_id;
        self.next_window_id += 1;

        let Some(surface) = self.conn.alloc_id() else { return None };
        let mut wr = Writer::new(self.conn.compositor, 0);
        wr.u32(surface);
        if !self.conn.send(&mut wr) || self.conn.add_object(surface, OT_SURFACE).is_none() {
            return None;
        }
        let Some(xdg_surface) = self.conn.alloc_id() else { return None };
        let mut wr = Writer::new(self.conn.xdg, 2); // get_xdg_surface
        wr.u32(xdg_surface).u32(surface);
        if !self.conn.send(&mut wr)
            || self.conn.add_object(xdg_surface, OT_XDG_SURFACE).is_none()
        {
            return None;
        }
        let Some(toplevel) = self.conn.alloc_id() else { return None };
        let mut wr = Writer::new(xdg_surface, 1); // get_toplevel
        wr.u32(toplevel);
        if !self.conn.send(&mut wr)
            || self.conn.add_object(toplevel, OT_XDG_TOPLEVEL).is_none()
        {
            return None;
        }
        self.conn.request_str(toplevel, 2, title);
        self.conn.request_str(toplevel, 3, app_id);
        self.xdg_surfaces.push((xdg_surface, surface));

        let win = Window {
            id,
            title: String::from(title),
            app_id: String::from(app_id),
            surface,
            xdg_surface,
            toplevel,
            buf: None,
            retired_ids: Vec::new(),
            w: total_w,
            h: total_h,
            base_w: total_w,
            base_h: total_h,
            configured: false,
            cfg_serial: 0,
            cfg_w: 0,
            cfg_h: 0,
            cfg_states: 0,
            ready: false,
            focused: false,
            dragging: false,
            released: false,
            released_once: false,
            close_requested: false,
            mapped: false,
            maximized: false,
        };
        self.windows.push(win);

        // First commit without a buffer asks xdg-shell for the initial
        // configure.  The server answers with xdg_toplevel.configure then
        // xdg_surface.configure(serial); pump translates both.
        self.conn.request(surface, 6, &[]);
        let idx = self.windows.len() - 1;
        let deadline = now_ms().wrapping_add(5000);
        while !self.windows[idx].configured {
            if (deadline.wrapping_sub(now_ms()) as i32) <= 0 {
                crate::dlog!("DESKTOP-FAIL configure-timeout id={}", id);
                return None;
            }
            if !self.pump(50) {
                crate::dlog!("DESKTOP-FAIL configure-pump id={}", id);
                return None;
            }
        }

        let cfg_w = self.windows[idx].cfg_w;
        let cfg_h = self.windows[idx].cfg_h;
        let serial = self.windows[idx].cfg_serial;
        self.conn.request(xdg_surface, 4, &[serial]); // ack_configure

        let want_w = if cfg_w > 0 { cfg_w } else { total_w };
        let want_h = if cfg_h > 0 { cfg_h } else { total_h };
        let Some(buf) = SurfaceBuffer::alloc(&mut self.conn, want_w, want_h, FORMAT_ARGB8888)
        else {
            crate::dlog!("DESKTOP-FAIL window-buffer id={}", id);
            return None;
        };
        {
            let win = &mut self.windows[idx];
            win.w = want_w;
            win.h = want_h;
            win.buf = Some(buf);
            win.ready = true;
            win.mapped = false;
        }
        let close = self.windows[idx].close_rect();
        let max = self.windows[idx].max_rect();
        crate::dlog!(
            "DESKTOP-WINDOW id={} name=\"{}\" surface={} w={} h={} logical={}x{} frame={} serial={}",
            id, title, surface, self.windows[idx].w, self.windows[idx].h,
            w, h, f, serial
        );
        crate::dlog!(
            "DESKTOP-CHROME id={} frame={} title_h={} close={},{},{},{} max={},{},{},{}",
            id, f, TITLE_H, close.x, close.y, close.w, close.h, max.x, max.y, max.w, max.h
        );
        // Drop the synthetic Configure event that arrived during creation;
        // the window already has its final initial size.
        self.events.retain(|e| !matches!(e, Event::Configure { window, .. } if *window == id));
        Some(id)
    }

    pub fn render_window<F>(&mut self, id: usize, f: F) -> bool
    where
        F: FnOnce(&mut Canvas),
    {
        let Some(idx) = self.windows.iter().position(|w| w.id == id) else { return false };
        let ok = self.windows[idx].render(f);
        if !ok {
            return false;
        }
        self.present_window_idx(idx);
        true
    }

    fn present_window_idx(&mut self, idx: usize) {
        let (surface, buffer, w, h) = {
            let win = &self.windows[idx];
            let Some(buf) = win.buf.as_ref() else { return };
            (win.surface, buf.buffer, win.w, win.h)
        };
        self.conn.request(surface, 1, &[buffer, 0, 0]);
        self.conn.request(surface, 9, &[0, 0, w as u32, h as u32]);
        self.conn.request(surface, 6, &[]);
        let retired = {
            let Some(win) = self.windows.iter_mut().find(|w| w.surface == surface) else {
                return;
            };
            win.released = false;
            win.mapped = true;
            core::mem::take(&mut win.retired_ids)
        };
        // The new buffer is attached and committed, so the superseded objects
        // are no longer any surface's current buffer.
        for old in retired {
            self.conn.request(old, 0, &[]);
            self.conn.remove_object(old);
        }
    }

    pub fn present_window(&mut self, id: usize) -> bool {
        let Some(idx) = self.windows.iter().position(|w| w.id == id) else { return false };
        self.present_window_idx(idx);
        true
    }

    pub fn resize_window(&mut self, id: usize, width: i32, height: i32) -> bool {
        let Some(idx) = self.windows.iter().position(|w| w.id == id) else { return false };
        let (bw, bh) = {
            let w = &self.windows[idx];
            if width > 0 && height > 0 {
                (width, height)
            } else {
                (w.base_w, w.base_h)
            }
        };
        if bw <= 0 || bh <= 0 || bw > MAX_DIM || bh > MAX_DIM {
            return false;
        }
        if self.windows[idx].w == bw && self.windows[idx].h == bh {
            return true;
        }
        // Reuse the live pool mapping when the new geometry fits inside it.
        // A shrink is the common case (unmaximize, snap) and used to allocate
        // a second full-size buffer before the old one was dropped, doubling
        // the peak arena footprint on every configure.
        let rebind_old = {
            let win = &mut self.windows[idx];
            let fits = match win.buf.as_ref() {
                Some(buf) => {
                    let need = (bw as i64 * 4 * bh as i64) as usize;
                    need > 0 && need <= buf.map_len
                }
                None => false,
            };
            if fits {
                let conn = &mut self.conn;
                win.buf.as_mut().and_then(|buf| buf.rebind(conn, bw, bh))
            } else {
                None
            }
        };
        if let Some(old) = rebind_old {
            let win = &mut self.windows[idx];
            win.retired_ids.push(old);
            win.w = bw;
            win.h = bh;
            return true;
        }
        // A grow cannot reuse the pool, so the old buffer must leave the arena
        // before the replacement is allocated: taking it out of `buf` and
        // destroying it returns the shm mapping immediately, which halves the
        // peak footprint compared with the old "allocate new, then retire old"
        // order.  If the allocation fails the untouched old buffer is put
        // back, so a rejected configure does not blank the window.
        let old = {
            let win = &mut self.windows[idx];
            win.buf.take()
        };
        let Some(buf) = SurfaceBuffer::alloc(&mut self.conn, bw, bh, FORMAT_ARGB8888) else {
            self.windows[idx].buf = old;
            crate::dlog!("DESKTOP-FAIL resize-buffer id={} {}x{}", id, bw, bh);
            return false;
        };
        let win = &mut self.windows[idx];
        if let Some(mut old) = old {
            old.destroy(&mut self.conn);
        }
        win.buf = Some(buf);
        win.w = bw;
        win.h = bh;
        true
    }

    pub fn toggle_maximize(&mut self, id: usize) -> bool {
        let Some(idx) = self.windows.iter().position(|w| w.id == id) else { return false };
        let (toplevel, maximized) = {
            let w = &self.windows[idx];
            (w.toplevel, w.cfg_states & XDG_STATE_MAXIMIZED != 0)
        };
        // xdg_toplevel.set_maximized (9) / unset_maximized (10).  The
        // compositor answers with xdg_toplevel.configure(w,h,states) followed
        // by xdg_surface.configure(serial); the shell acks and resizes its
        // shm buffer in the Configure event.
        let opcode = if maximized { 10 } else { 9 };
        self.conn.request(toplevel, opcode, &[])
    }

    pub fn raise_window(&mut self, id: usize) -> bool {        let Some(idx) = self.windows.iter().position(|w| w.id == id) else { return false };
        let (surface, buffer, w, h) = {
            let win = &self.windows[idx];
            let Some(buf) = win.buf.as_ref() else { return false };
            (win.surface, buf.buffer, win.w, win.h)
        };
        // Unmap first, wait until the compositor has processed that commit,
        // then map again.  The compositor assigns z/focus on map, so this is
        // a protocol-clean raise built only from xdg-shell + wl_surface.
        self.conn.request(surface, 1, &[0, 0, 0]); // attach NULL
        self.conn.request(surface, 6, &[]); // commit (unmap)
        if !self.conn.sync_wait(2000) {
            return false;
        }
        crate::dlog!("DESKTOP-RAISE-STEP id={} phase=remap", id);
        self.conn.request(surface, 1, &[buffer, 0, 0]);
        self.conn.request(surface, 9, &[0, 0, w as u32, h as u32]);
        self.conn.request(surface, 6, &[]);
        if let Some(win) = self.windows.iter_mut().find(|w| w.id == id) {
            win.mapped = true;
        }
        true
    }

    /// Client-side workspace visibility: unmap a toplevel with an attach-NULL
    /// commit and wait for the compositor to consume it, so the old pixels do
    /// not linger.  The surface and its buffer stay alive for a later remap.
    pub fn unmap_window(&mut self, id: usize) -> bool {
        let Some(idx) = self.windows.iter().position(|w| w.id == id) else {
            return false;
        };
        if !self.windows[idx].mapped {
            return true;
        }
        let surface = self.windows[idx].surface;
        self.conn.request(surface, 1, &[0, 0, 0]); // attach NULL
        self.conn.request(surface, 6, &[]); // commit
        if !self.conn.sync_wait(2000) {
            return false;
        }
        self.windows[idx].mapped = false;
        true
    }

    /// Remap a hidden toplevel using its existing shm buffer.  The compositor
    /// treats this as a normal new map (raise + keyboard focus).
    pub fn map_window(&mut self, id: usize) -> bool {
        let Some(idx) = self.windows.iter().position(|w| w.id == id) else {
            return false;
        };
        if self.windows[idx].mapped {
            return true;
        }
        let (surface, buffer, w, h) = {
            let win = &self.windows[idx];
            let Some(buf) = win.buf.as_ref() else { return false };
            (win.surface, buf.buffer, win.w, win.h)
        };
        self.conn.request(surface, 1, &[buffer, 0, 0]);
        self.conn.request(surface, 9, &[0, 0, w as u32, h as u32]);
        self.conn.request(surface, 6, &[]);
        self.windows[idx].mapped = true;
        true
    }

    pub fn window_mapped(&self, id: usize) -> bool {
        self.window(id).map(|w| w.mapped).unwrap_or(false)
    }

    pub fn close_window(&mut self, id: usize) -> bool {
        let Some(idx) = self.windows.iter().position(|w| w.id == id) else { return false };
        let (surface, xdg_surface, toplevel) = {
            let win = &self.windows[idx];
            (win.surface, win.xdg_surface, win.toplevel)
        };
        self.conn.request(surface, 1, &[0, 0, 0]); // attach NULL
        self.conn.request(surface, 6, &[]); // commit (unmap)
        let _ = self.conn.sync_wait(2000);
        self.conn.request(toplevel, 0, &[]); // xdg_toplevel.destroy
        self.conn.remove_object(toplevel);
        self.conn.request(xdg_surface, 0, &[]); // xdg_surface.destroy
        self.conn.remove_object(xdg_surface);
        self.conn.request(surface, 0, &[]); // wl_surface.destroy
        self.conn.remove_object(surface);
        self.xdg_surfaces.retain(|(x, _)| *x != xdg_surface);
        let mut win = self.windows.remove(idx);
        if let Some(mut buf) = win.buf.take() {
            buf.destroy(&mut self.conn);
        }
        for old in win.retired_ids.drain(..) {
            self.conn.request(old, 0, &[]);
            self.conn.remove_object(old);
        }
        if self.pointer_window == Some(id) {
            self.pointer_window = None;
        }
        if self.keyboard_surface == surface {
            self.keyboard_surface = 0;
        }
        true
    }

    /// Ensure the launcher overlay layer exists.  The full-screen ARGB buffer
    /// is allocated once per desktop session; open/close only re-render and
    /// attach/unmap it, so the toggle costs no arena VA after the first open.
    fn ensure_menu_layer(&mut self) -> bool {
        if self.menu.is_some() {
            return true;
        }
        let Some(layer) = self.create_layer(self.width, self.height, FORMAT_ARGB8888) else {
            return false;
        };
        self.menu = Some(layer);
        true
    }

    /// Open (or re-open) the launcher: render the caller's frame into the
    /// persistent layer, map it with the launcher panel as the input region
    /// and commit.
    pub fn open_menu(&mut self, rect: Rect) -> bool {
        if !self.ensure_menu_layer() {
            return false;
        }
        let Some(layer) = self.menu.as_mut() else { return false };
        // The input region changes with the launcher rect.  Replace the old
        // region object rather than accumulating one per cycle.
        if layer.region != 0 {
            self.conn.request(layer.region, 0, &[]);
            self.conn.remove_object(layer.region);
            layer.region = 0;
        }
        let Some(region) = self.conn.alloc_id() else { return false };
        let mut wr = Writer::new(self.conn.compositor, 1); // create_region
        wr.u32(region);
        if !self.conn.send(&mut wr) || self.conn.add_object(region, OT_REGION).is_none() {
            return false;
        }
        let mut wr = Writer::new(region, 1); // wl_region.add
        wr.i32(rect.x).i32(rect.y).i32(rect.w).i32(rect.h);
        if !self.conn.send(&mut wr) {
            return false;
        }
        self.conn.request(layer.surface, 5, &[region]); // set_input_region
        layer.region = region;
        self.menu_rect = rect;
        self.menu_shown = true;
        log_arena("menu-open");
        true
    }

    pub fn render_menu<F>(&mut self, f: F) -> bool
    where
        F: FnOnce(&mut Canvas),
    {
        let (surface, buffer, w, h, x, y) = {
            let Some(layer) = self.menu.as_mut() else { return false };
            layer.render(f);
            (layer.surface, layer.buf.buffer, layer.w, layer.h, layer.x, layer.y)
        };
        self.present_layer_surface(surface, buffer, x, y, w, h);
        true
    }

    /// Hide the launcher without destroying its layer: the next open reuses
    /// the same surface, buffer and mapping.
    pub fn close_menu(&mut self) {
        let Some(layer) = self.menu.as_ref() else { return };
        self.conn.request(layer.surface, 1, &[0, 0, 0]); // attach NULL
        self.conn.request(layer.surface, 6, &[]); // commit (unmap)
        self.menu_rect = Rect::empty();
        self.menu_shown = false;
        log_arena("menu-close");
    }

    pub fn menu_open(&self) -> bool {
        self.menu_shown
    }

    pub fn pump(&mut self, timeout_ms: i32) -> bool {
        if self.failed || self.closed {
            return false;
        }
        if !self.conn.pump(timeout_ms) {
            self.failed = true;
            return false;
        }
        let raw = core::mem::take(&mut self.conn.events);
        for ev in raw {
            self.translate(ev);
        }
        true
    }

    fn pointer_surface(&self) -> u32 {
        self.pointer_surface
    }

    fn translate(&mut self, ev: RawEvent) {
        match ev {
            RawEvent::Output { width, height } => {
                self.width = width;
                self.height = height;
                self.push(Event::Output { width, height });
            }
            RawEvent::PointerEnter { surface, x, y } => {
                self.pointer_surface = surface;
                self.pointer_x = x;
                self.pointer_y = y;
                let wid = self
                    .window_index_for_surface(surface)
                    .map(|i| self.windows[i].id);
                self.pointer_window = wid;
                self.push(Event::PointerEnter { window: wid, x, y });
            }
            RawEvent::PointerLeave { surface } => {
                if self.pointer_surface == surface {
                    self.pointer_surface = 0;
                    self.pointer_window = None;
                }
            }
            RawEvent::PointerMotion { x, y, .. } => {
                self.pointer_x = x;
                self.pointer_y = y;
                self.push(Event::Motion { window: self.pointer_window, x, y });
            }
            RawEvent::PointerButton { surface, button, serial, pressed, .. } => {
                let x = self.pointer_x;
                let y = self.pointer_y;
                if pressed {
                    self.left_down = button == BTN_LEFT;
                    if let Some(wi) = self.window_index_for_surface(surface) {
                        let id = self.windows[wi].id;
                        let hit = self.windows[wi].hit(x, y);
                        match hit {
                            Hit::Close => {
                                if button == BTN_LEFT {
                                    self.push(Event::Close { window: id });
                                }
                            }
                            Hit::Max => {
                                if button == BTN_LEFT {
                                    self.push(Event::Maximize { window: id });
                                }
                            }
                            Hit::Title => {
                                if button == BTN_LEFT {
                                    let toplevel = self.windows[wi].toplevel;
                                    self.conn.request(toplevel, 5, &[self.conn.seat, serial]);
                                    self.windows[wi].dragging = true;
                                    self.push(Event::Drag { window: id });
                                }
                            }
                            Hit::Content => {
                                self.push(Event::Button {
                                    window: Some(id),
                                    x,
                                    y,
                                    button,
                                    pressed: true,
                                });
                            }
                        }
                    } else if Some(surface) == self.panel.as_ref().map(|l| l.surface) {
                        self.push(Event::PanelButton { x, y, pressed: true });
                    } else if Some(surface) == self.dock.as_ref().map(|l| l.surface) {
                        self.push(Event::DockButton { x, y, pressed: true });
                    } else if Some(surface) == self.menu.as_ref().map(|l| l.surface) {
                        self.push(Event::MenuButton { x, y, pressed: true });
                    } else {
                        self.push(Event::BackgroundButton { x, y, pressed: true });
                    }
                } else {
                    self.left_down = false;
                    let mut ended = None;
                    if let Some(wi) = self.windows.iter().position(|w| w.dragging) {
                        let id = self.windows[wi].id;
                        self.windows[wi].dragging = false;
                        ended = Some(id);
                    }
                    if let Some(id) = ended {
                        self.push(Event::DragEnd { window: id });
                    }
                    if let Some(wi) = self.window_index_for_surface(surface) {
                        let id = self.windows[wi].id;
                        self.push(Event::Button {
                            window: Some(id),
                            x,
                            y,
                            button,
                            pressed: false,
                        });
                    }
                }
            }
            RawEvent::PointerAxis { surface, steps } => {
                let wid = self.window_index_for_surface(surface).map(|i| self.windows[i].id);
                self.push(Event::Axis { window: wid, steps });
            }
            RawEvent::Key { key, pressed, mods, serial } => {
                self.mods = mods;
                if pressed && serial != 0 {
                    self.last_serial = serial;
                }
                self.push(Event::Key { key, pressed, mods });
            }
            RawEvent::KeyboardEnter { surface } => {
                self.keyboard_surface = surface;
                for w in self.windows.iter_mut() {
                    w.focused = w.surface == surface;
                }
                // Events carry stable window ids, never Vec indices: windows
                // can be removed/reopened, so an index is not a shell model id.
                let wid = self
                    .window_index_for_surface(surface)
                    .map(|i| self.windows[i].id);
                self.push(Event::Focus { window: wid });
            }
            RawEvent::KeyboardLeave { surface } => {
                if self.keyboard_surface == surface {
                    self.keyboard_surface = 0;
                }
                for w in self.windows.iter_mut() {
                    w.focused = false;
                }
                self.push(Event::Focus { window: None });
            }
            RawEvent::ToplevelConfigure { toplevel, width, height, states } => {
                if let Some(wi) = self.windows.iter().position(|w| w.toplevel == toplevel) {
                    self.windows[wi].cfg_w = width;
                    self.windows[wi].cfg_h = height;
                    self.windows[wi].cfg_states = states;
                    // The compositor may restore a snap with an explicit
                    // floating size as well as the historical 0,0
                    // unmaximize configure.  State is authoritative: a
                    // configure without the maximized bit returns the
                    // client-side square/shadows chrome to floating chrome.
                    self.windows[wi].maximized = states & XDG_STATE_MAXIMIZED != 0;
                }
            }
            RawEvent::XdgConfigure { xdg_surface, serial } => {
                if let Some(wi) = self.window_index_for_xdg(xdg_surface) {
                    let (ready, id, width, height, states) = {
                        let win = &mut self.windows[wi];
                        win.configured = true;
                        win.cfg_serial = serial;
                        (win.ready, win.id, win.cfg_w, win.cfg_h, win.cfg_states)
                    };
                    // Ack immediately; the shell resizes and redraws when it
                    // sees the high-level Configure event.
                    self.conn.request(xdg_surface, 4, &[serial]);
                    if ready {
                        self.push(Event::Configure { window: id, width, height, states });
                    }
                }
            }
            RawEvent::CloseToplevel { toplevel } => {
                if let Some(wi) = self.windows.iter().position(|w| w.toplevel == toplevel) {
                    let id = self.windows[wi].id;
                    self.windows[wi].close_requested = true;
                    self.push(Event::Close { window: id });
                }
            }
            RawEvent::BufferRelease { buffer } => {
                for w in self.windows.iter_mut() {
                    if let Some(b) = w.buf.as_ref() {
                        if b.buffer == buffer {
                            w.released = true;
                            w.released_once = true;
                        }
                    }
                }
            }
            RawEvent::Error { .. } => {
                self.failed = true;
                self.push(Event::Error);
            }
        }
    }

    pub fn quit(&mut self) {
        self.close_menu();
        self.windows.clear();
        for layer in [
            self.menu.take(),
            self.dock.take(),
            self.panel.take(),
            self.background.take(),
        ] {
            if let Some(mut l) = layer {
                if l.region != 0 {
                    self.conn.request(l.region, 0, &[]);
                    self.conn.remove_object(l.region);
                }
                l.buf.destroy(&mut self.conn);
                self.conn.request(l.surface, 0, &[]);
                self.conn.remove_object(l.surface);
            }
        }
        log_arena("quit");
        self.conn.close();
        self.closed = true;
    }

    pub fn layering_stats(&self) -> (usize, usize, usize) {
        (
            self.windows.len(),
            if self.background.is_some() { 1 } else { 0 },
            if self.panel.is_some() { 1 } else { 0 },
        )
    }

    pub fn has_dock(&self) -> bool {
        self.dock.is_some()
    }

    /// Translate a screen point through the compositor's placement policy?
    /// The toolkit does not know global toplevel positions (xdg-shell does not
    /// expose them); tests read WAYLAND-MAP from the compositor log instead.
    pub fn menu_rect(&self) -> Rect {
        self.menu_rect
    }

    pub fn surface_for_window(&self, id: usize) -> Option<u32> {
        self.window(id).map(|w| w.surface)
    }
}
