//! Minimal, bounded `wl_shm` compositor core.
//!
//! This is deliberately not Weston/Sway/Hyprland/GNOME/KDE/GTK/X11.  It speaks
//! enough of the Wayland wire protocol for an shm client to create one or more
//! xdg toplevels, commits the CPU-composited result to the DRM/KMS scanout and
//! forwards evdev pointer/keyboard events.  The object table, clients, message
//! size, pools, buffers and surfaces all have hard caps.

#![allow(dead_code)]

use crate::drm::{Kms, FORMAT_XRGB8888};
use crate::input::{
    self, DeviceKind, InputDevice, InputEvent, BTN_EXTRA, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT,
    BTN_SIDE, EV_ABS, EV_KEY, EV_REL, EV_SYN, KEY_ESC, SYN_REPORT, ABS_X, ABS_Y,
    REL_WHEEL, REL_X, REL_Y,
};
use crate::logline;
use crate::wire::{self, ProtoError, PResult, Reader, Writer};
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ffi::c_int;

pub const MAX_CLIENTS: usize = 8;
pub const MAX_OBJECTS: usize = 512;
pub const MAX_SHM: usize = 16 * 1024 * 1024;
pub const MAX_BUFFER_DIM: i32 = 4096;
pub const MAX_MESSAGE: usize = wire::MAX_MESSAGE;
const MAX_CLIENT_BUF: usize = MAX_MESSAGE * 2;
const MAX_REGION_RECTS: usize = 64;
const MAX_DATA_MIMES: usize = 16;
const MAX_MIME_LEN: usize = 255;
const MAX_SUBSURFACE_DEPTH: u32 = 16;

const GLOBAL_COMPOSITOR: u32 = 1;
const GLOBAL_SHM: u32 = 2;
const GLOBAL_SEAT: u32 = 3;
const GLOBAL_OUTPUT: u32 = 4;
const GLOBAL_XDG: u32 = 5;
const GLOBAL_DATA_DEVICE: u32 = 6;
const GLOBAL_SUBCOMPOSITOR: u32 = 7;

const COMPOSITOR_VERSION: u32 = 4;
const SHM_VERSION: u32 = 1;
const SEAT_VERSION: u32 = 5;
const OUTPUT_VERSION: u32 = 3;
const XDG_VERSION: u32 = 1;
const SUBCOMPOSITOR_VERSION: u32 = 1;

// wl_display error codes
const DISPLAY_INVALID_OBJECT: u32 = 0;
const DISPLAY_INVALID_METHOD: u32 = 1;
const DISPLAY_IMPLEMENTATION: u32 = 3;

// wl_shm error codes
const SHM_INVALID_FORMAT: u32 = 0;
const SHM_INVALID_STRIDE: u32 = 1;
const SHM_INVALID_FD: u32 = 2;

// wl_surface error codes
const SURFACE_INVALID_SCALE: u32 = 0;
const SURFACE_INVALID_TRANSFORM: u32 = 1;

// xdg_surface error codes
const XDG_INVALID_SERIAL: u32 = 3;

const WL_SHM_FORMAT_ARGB8888: u32 = 0;
const WL_SHM_FORMAT_XRGB8888: u32 = 1;

// wl_seat capability bits
const SEAT_POINTER: u32 = 1;
const SEAT_KEYBOARD: u32 = 2;

// xdg_toplevel state bits
const XDG_STATE_MAXIMIZED: u32 = 1;
const XDG_STATE_FULLSCREEN: u32 = 2;

// wl_data_device_manager dnd_action bits
const DND_ACTION_COPY: u32 = 1;
const DND_ACTION_MOVE: u32 = 2;
const DND_ACTION_ASK: u32 = 4;
const DND_ACTION_ALL: u32 = DND_ACTION_COPY | DND_ACTION_MOVE | DND_ACTION_ASK;

// wl_data_offer / wl_data_source error codes
const DATA_OFFER_INVALID_FINISH: u32 = 0;
const DATA_OFFER_INVALID_ACTION_MASK: u32 = 1;
const DATA_OFFER_INVALID_ACTION: u32 = 2;
const DATA_OFFER_INVALID_OFFER: u32 = 3;
const DATA_SOURCE_INVALID_ACTION_MASK: u32 = 0;
const DATA_SOURCE_INVALID_SOURCE: u32 = 1;

#[derive(Clone)]
struct CachedSurface {
    buffer: Option<u32>,
    attach_x: i32,
    attach_y: i32,
    scale: i32,
    transform: i32,
    frame_callbacks: Vec<u32>,
    input_region: Option<u32>,
    opaque_region: Option<u32>,
    damaged: bool,
}

#[derive(Clone)]
struct SubsurfaceState {
    parent: u32,
    x: i32,
    y: i32,
    sync: bool,
    pending: Option<CachedSurface>,
    pending_pos: Option<(i32, i32)>,
}

#[derive(Clone)]
struct Surface {
    buffer: Option<u32>,
    attach_x: i32,
    attach_y: i32,
    scale: i32,
    transform: i32,
    mapped: bool,
    z: u64,
    pos_x: i32,
    pos_y: i32,
    width: i32,
    height: i32,
    saved_x: i32,
    saved_y: i32,
    saved_valid: bool,
    frame_callbacks: Vec<u32>,
    input_region: Option<u32>,
    opaque_region: Option<u32>,
    xdg_surface: Option<u32>,
    toplevel: Option<u32>,
    dnd_icon: bool,
    damaged: bool,
    subsurface: Option<SubsurfaceState>,
    sub_stack: Vec<u32>,
    sub_stack_pending: Option<Vec<u32>>,
}

impl Default for Surface {
    fn default() -> Self {
        Surface {
            buffer: None,
            attach_x: 0,
            attach_y: 0,
            scale: 1,
            transform: 0,
            mapped: false,
            z: 0,
            pos_x: 0,
            pos_y: 0,
            width: 0,
            height: 0,
            saved_x: 0,
            saved_y: 0,
            saved_valid: false,
            frame_callbacks: Vec::new(),
            input_region: None,
            opaque_region: None,
            xdg_surface: None,
            toplevel: None,
            dnd_icon: false,
            damaged: false,
            subsurface: None,
            sub_stack: Vec::new(),
            sub_stack_pending: None,
        }
    }
}

#[derive(Clone)]
struct Region {
    adds: Vec<(i32, i32, i32, i32)>,
    subs: Vec<(i32, i32, i32, i32)>,
}

impl Region {
    fn contains(&self, x: i32, y: i32) -> bool {
        let inside = |r: &(i32, i32, i32, i32)| {
            x >= r.0 && y >= r.1 && x < r.0.saturating_add(r.2) && y < r.1.saturating_add(r.3)
        };
        self.adds.iter().any(inside) && !self.subs.iter().any(inside)
    }
}

struct ShmMap {
    ptr: core::sync::atomic::AtomicUsize,
    len: core::sync::atomic::AtomicUsize,
    fd: c_int,
}

impl ShmMap {
    fn ptr(&self) -> *mut u8 {
        self.ptr.load(core::sync::atomic::Ordering::Relaxed) as *mut u8
    }
    fn len(&self) -> usize {
        self.len.load(core::sync::atomic::Ordering::Relaxed)
    }
    /// `wl_shm_pool.resize`: remap from the retained pool fd, then publish
    /// the new mapping atomically and drop the old one.  Clients may only
    /// grow a pool below MAX_SHM; a failed mmap leaves the old mapping live.
    unsafe fn resize(&self, size: usize) -> bool {
        let len = (size + 0xfff) & !0xfff;
        let ptr = match crate::sys::mmap_shared(self.fd, len, PROT_READ, 0) {
            Ok(p) => p,
            Err(_) => return false,
        };
        let old_ptr = self.ptr.swap(ptr as usize, core::sync::atomic::Ordering::Relaxed);
        let old_len = self.len.swap(len, core::sync::atomic::Ordering::Relaxed);
        crate::sys::munmap(old_ptr as *mut u8, old_len);
        true
    }
}

impl Drop for ShmMap {
    fn drop(&mut self) {
        crate::sys::munmap(self.ptr(), self.len());
        crate::sys::close(self.fd);
    }
}

struct ShmPool {
    map: Arc<ShmMap>,
    size: u64,
}

#[derive(Clone)]
struct Buffer {
    map: Arc<ShmMap>,
    offset: u64,
    width: i32,
    height: i32,
    stride: i32,
    format: u32,
}

struct XdgSurface {
    surface: u32,
    toplevel: Option<u32>,
    configure_serial: u32,
    pending_serials: Vec<u32>,
    configured: bool,
    acked: bool,
}

struct XdgToplevel {
    surface: u32,
    title: String,
    app_id: String,
    maximized: bool,
    fullscreen: bool,
}

struct SubsurfaceObj {
    surface: u32,
    parent: u32,
}

/// Identity of a `wl_data_source` object.  Slot reuse after a disconnect is
/// safe because every offer holding a source is invalidated when its source
/// client goes away.
#[derive(Clone, Copy, PartialEq, Eq)]
struct SourceKey {
    client: usize,
    object: u32,
}

#[derive(Clone)]
struct DataSource {
    version: u32,
    mimes: Vec<String>,
    actions: u32,
    actions_set: bool,
    used_for_selection: bool,
    used_for_drag: bool,
}

#[derive(Clone)]
struct DataOffer {
    version: u32,
    source: Option<SourceKey>,
    mimes: Vec<String>,
    dnd: bool,
    active: bool,
    finished: bool,
    accepted_mime: Option<String>,
    source_actions: u32,
    selected_action: u32,
    /// `wl_data_device` that introduced this offer (for focus invalidation).
    device: Option<u32>,
}

struct DataDeviceState {
    seat: u32,
    version: u32,
    selection_gen: u32,
    selection_offer: Option<u32>,
}

#[derive(Clone)]
struct Selection {
    source: SourceKey,
    mimes: Vec<String>,
}

#[derive(Clone, Copy)]
struct DndTarget {
    client: usize,
    surface: u32,
    offer: Option<u32>,
}

struct Dnd {
    source: Option<SourceKey>,
    origin: (usize, u32),
    icon: Option<(usize, u32)>,
    actions: u32,
    target: Option<DndTarget>,
    dropped: bool,
}

#[derive(PartialEq, Eq)]
enum ObjKind {
    Display,
    Registry,
    Compositor,
    Surface,
    Region,
    Shm,
    ShmPool,
    Buffer,
    Seat,
    Pointer,
    Keyboard,
    Touch,
    Output,
    XdgWmBase,
    XdgSurface,
    XdgToplevel,
    XdgPositioner,
    Callback,
    DataDeviceManager,
    DataSource,
    DataDevice,
    DataOffer,
    Subcompositor,
    Subsurface,
    Ignored,
}

enum Obj {
    Display,
    Registry,
    Compositor,
    Surface(Surface),
    Region(Region),
    Shm,
    ShmPool(ShmPool),
    Buffer(Buffer),
    Seat { version: u32 },
    Pointer { version: u32 },
    Keyboard,
    Touch,
    Output,
    XdgWmBase,
    XdgSurface(XdgSurface),
    XdgToplevel(XdgToplevel),
    XdgPositioner,
    Callback,
    DataDeviceManager(u32),
    DataSource(DataSource),
    DataDevice(DataDeviceState),
    DataOffer(DataOffer),
    Subcompositor,
    Subsurface(SubsurfaceObj),
    Ignored,
}

impl Obj {
    fn kind(&self) -> ObjKind {
        match self {
            Obj::Display => ObjKind::Display,
            Obj::Registry => ObjKind::Registry,
            Obj::Compositor => ObjKind::Compositor,
            Obj::Surface(_) => ObjKind::Surface,
            Obj::Region(_) => ObjKind::Region,
            Obj::Shm => ObjKind::Shm,
            Obj::ShmPool(_) => ObjKind::ShmPool,
            Obj::Buffer(_) => ObjKind::Buffer,
            Obj::Seat { .. } => ObjKind::Seat,
            Obj::Pointer { .. } => ObjKind::Pointer,
            Obj::Keyboard => ObjKind::Keyboard,
            Obj::Touch => ObjKind::Touch,
            Obj::Output => ObjKind::Output,
            Obj::XdgWmBase => ObjKind::XdgWmBase,
            Obj::XdgSurface(_) => ObjKind::XdgSurface,
            Obj::XdgToplevel(_) => ObjKind::XdgToplevel,
            Obj::XdgPositioner => ObjKind::XdgPositioner,
            Obj::Callback => ObjKind::Callback,
            Obj::DataDeviceManager(_) => ObjKind::DataDeviceManager,
            Obj::DataSource(_) => ObjKind::DataSource,
            Obj::DataDevice(_) => ObjKind::DataDevice,
            Obj::DataOffer(_) => ObjKind::DataOffer,
            Obj::Subcompositor => ObjKind::Subcompositor,
            Obj::Subsurface(_) => ObjKind::Subsurface,
            Obj::Ignored => ObjKind::Ignored,
        }
    }
}

struct Client {
    fd: c_int,
    buf: Vec<u8>,
    pending_fds: Vec<i32>,
    objects: BTreeMap<u32, Obj>,
    pointer: Option<u32>,
    keyboard: Option<u32>,
    dead: bool,
}

#[derive(Clone, Copy)]
struct Focus {
    client: usize,
    surface: u32,
}

struct PointerState {
    x: i32,
    y: i32,
    focus: Option<Focus>,
    abs_x: i32,
    abs_y: i32,
    rel_dx: i32,
    rel_dy: i32,
    dirty: bool,
    buttons: Vec<(u16, bool)>,
    wheel: i32,
    wheel_h: i32,
    button_down: bool,
    last_serial: u32,
    grab: Option<MoveGrab>,
}

#[derive(Clone, Copy)]
struct MoveGrab {
    client: usize,
    surface: u32,
    dx: i32,
    dy: i32,
}

struct KeyboardState {
    focus: Option<Focus>,
    keys: Vec<u16>,
    modifiers: u32,
}

#[derive(Clone)]
struct DrawItem {
    base: usize,
    len: usize,
    offset: usize,
    width: i32,
    height: i32,
    stride: i32,
    format: u32,
    scale: i32,
    x: i32,
    y: i32,
    z: u64,
}

pub struct Server {
    clients: Vec<Option<Client>>,
    kms: Option<Kms>,
    width: i32,
    height: i32,
    serial: u32,
    next_z: u64,
    map_count: u32,
    pointer: PointerState,
    keyboard: KeyboardState,
    inputs: Vec<InputDevice>,
    has_keyboard: bool,
    has_pointer: bool,
    keymap_fd: c_int,
    keymap_size: u32,
    pending_commits: Vec<(usize, u32)>,
    drm_presented: bool,
    headless_reported: bool,
    selection: Option<Selection>,
    selection_gen: u32,
    dnd: Option<Dnd>,
}

use crate::sys::{O_CLOEXEC, O_RDONLY, PROT_READ};

impl Server {
    pub fn new(
        kms: Option<Kms>,
        width: i32,
        height: i32,
        inputs: Vec<InputDevice>,
        has_keyboard: bool,
        has_pointer: bool,
    ) -> Server {
        // GTK3 dereferences the default XKB keymap during init and does not
        // accept NO_KEYMAP with size 0.  Prefer the image's compiled keymap;
        // fall back to the historical /dev/null NO_KEYMAP when absent.
        let mut keymap_fd = crate::sys::open(b"/dev/null", O_RDONLY | O_CLOEXEC).unwrap_or(-1);
        let mut keymap_size = 0u32;
        if let Ok(fd) = crate::sys::open(b"/disk/share/xkb/us.xkb", O_RDONLY | O_CLOEXEC) {
            let n = crate::sys::lseek(fd, 0, 2).unwrap_or(-1);
            if n > 0 && n < 1024 * 1024 {
                let _ = crate::sys::lseek(fd, 0, 0);
                crate::sys::close(keymap_fd);
                keymap_fd = fd;
                keymap_size = n as u32;
                logline!("WAYLAND-KEYMAP-FILE path=/disk/share/xkb/us.xkb size={}", n);
            } else {
                crate::sys::close(fd);
            }
        }
        Server {
            clients: Vec::new(),
            kms,
            width,
            height,
            serial: 1,
            next_z: 1,
            map_count: 0,
            pointer: PointerState {
                x: width / 2,
                y: height / 2,
                focus: None,
                abs_x: width / 2,
                abs_y: height / 2,
                rel_dx: 0,
                rel_dy: 0,
                dirty: false,
                buttons: Vec::new(),
                wheel: 0,
                wheel_h: 0,
                button_down: false,
                last_serial: 0,
                grab: None,
            },
            keyboard: KeyboardState { focus: None, keys: Vec::new(), modifiers: 0 },
            inputs,
            has_keyboard,
            has_pointer,
            keymap_fd,
            keymap_size,
            pending_commits: Vec::new(),
            drm_presented: false,
            headless_reported: false,
            selection: None,
            selection_gen: 0,
            dnd: None,
        }
    }

    fn next_serial(&mut self) -> u32 {
        let s = self.serial;
        self.serial = self.serial.wrapping_add(1).max(1);
        s
    }

    fn emit(&mut self, ci: usize, w: &mut Writer) {
        self.emit_fds(ci, w, &[]);
    }

    fn emit_fds(&mut self, ci: usize, w: &mut Writer, fds: &[i32]) {
        let Some(client) = self.clients.get_mut(ci).and_then(|c| c.as_mut()) else {
            return;
        };
        if client.dead {
            return;
        }
        let (data, _) = w.finish();
        if let Err(e) = wire::send_msg(client.fd, &data, fds) {
            client.dead = true;
            let _ = e;
        }
    }

    fn send_global(&mut self, ci: usize, registry: u32, name: u32, interface: &str, version: u32) {
        let mut w = Writer::new(registry, 0); // wl_registry.global
        w.u32(name).string(interface).u32(version);
        self.emit(ci, &mut w);
    }

    fn send_all_globals(&mut self, ci: usize, registry: u32) {
        self.send_global(ci, registry, GLOBAL_COMPOSITOR, "wl_compositor", COMPOSITOR_VERSION);
        self.send_global(ci, registry, GLOBAL_SHM, "wl_shm", SHM_VERSION);
        self.send_global(ci, registry, GLOBAL_SEAT, "wl_seat", SEAT_VERSION);
        self.send_global(ci, registry, GLOBAL_OUTPUT, "wl_output", OUTPUT_VERSION);
        self.send_global(ci, registry, GLOBAL_XDG, "xdg_wm_base", XDG_VERSION);
        self.send_global(ci, registry, GLOBAL_DATA_DEVICE, "wl_data_device_manager", 3);
        self.send_global(ci, registry, GLOBAL_SUBCOMPOSITOR, "wl_subcompositor", SUBCOMPOSITOR_VERSION);
    }

    fn add_object(&mut self, ci: usize, id: u32, obj: Obj) -> PResult<()> {
        if id < 2 {
            return Err(ProtoError::new(id, DISPLAY_INVALID_OBJECT, "new id below 2"));
        }
        let Some(client) = self.clients.get_mut(ci).and_then(|c| c.as_mut()) else {
            return Err(ProtoError::new(id, DISPLAY_INVALID_OBJECT, "client gone"));
        };
        if client.objects.len() >= MAX_OBJECTS {
            return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "object table full"));
        }
        if client.objects.contains_key(&id) {
            return Err(ProtoError::new(id, DISPLAY_INVALID_OBJECT, "id already in use"));
        }
        client.objects.insert(id, obj);
        Ok(())
    }

    fn object_exists(&self, ci: usize, id: u32) -> bool {
        self.clients
            .get(ci)
            .and_then(|c| c.as_ref())
            .map(|c| c.objects.contains_key(&id))
            .unwrap_or(false)
    }

    pub fn accept(&mut self, fd: c_int) -> bool {
        let slot = match self.clients.iter().position(|c| c.is_none()) {
            Some(i) => i,
            None => {
                if self.clients.len() >= MAX_CLIENTS {
                    crate::sys::close(fd);
                    logline!("WAYLAND-REJECT reason=client-limit");
                    return false;
                }
                self.clients.push(None);
                self.clients.len() - 1
            }
        };
        let mut objects = BTreeMap::new();
        objects.insert(1u32, Obj::Display);
        self.clients[slot] = Some(Client {
            fd,
            buf: Vec::new(),
            pending_fds: Vec::new(),
            objects,
            pointer: None,
            keyboard: None,
            dead: false,
        });
        logline!("WAYLAND-CLIENT id={} fd={}", slot, fd);
        true
    }

    fn disconnect(&mut self, ci: usize, reason: &str, error: Option<ProtoError>) {
        let Some(mut client) = self.clients.get_mut(ci).and_then(|c| c.take()) else {
            return;
        };
        if let Some(e) = error {
            let mut w = Writer::new(1, 0); // wl_display.error
            w.u32(e.object).u32(e.code).string(&e.message);
            let (data, _) = w.finish();
            let _ = wire::send_msg(client.fd, &data, &[]);
            logline!(
                "WAYLAND-ERROR client={} object={} code={} msg=\"{}\"",
                ci,
                e.object,
                e.code,
                e.message
            );
        }
        if self.selection.as_ref().map(|s| s.source.client) == Some(ci) {
            self.clear_selection("client-gone");
        }
        let dnd_source = self.dnd.as_ref().and_then(|d| d.source).map(|s| s.client) == Some(ci);
        let dnd_target = self
            .dnd
            .as_ref()
            .and_then(|d| d.target)
            .map(|t| t.client)
            == Some(ci);
        let dnd_icon = self.dnd.as_ref().and_then(|d| d.icon).map(|i| i.0) == Some(ci);
        if dnd_source {
            self.cancel_dnd("source-client-gone", false);
        } else if dnd_target {
            self.cancel_dnd("target-client-gone", true);
        } else if dnd_icon {
            self.cancel_dnd("icon-client-gone", true);
        }
        self.invalidate_offers_from(ci);
        for fd in client.pending_fds.drain(..) {
            crate::sys::close(fd);
        }
        for (_, obj) in client.objects.iter_mut() {
            if let Obj::ShmPool(p) = obj {
                p.size = 0;
            }
        }
        crate::sys::close(client.fd);
        client.objects.clear();
        if self.pointer.grab.map(|g| g.client) == Some(ci) {
            self.pointer.grab = None;
        }
        if self.pointer.focus.map(|f| f.client) == Some(ci) {
            self.pointer.focus = None;
        }
        if self.keyboard.focus.map(|f| f.client) == Some(ci) {
            self.keyboard.focus = None;
            self.refocus_topmost();
        }
        logline!("WAYLAND-CLIENT-GONE id={} reason={}", ci, reason);
    }

    fn read_client(&mut self, ci: usize) {
        let mut temp = [0u8; 8192];
        loop {
            let Some(client) = self.clients.get(ci).and_then(|c| c.as_ref()) else {
                return;
            };
            if client.dead {
                self.disconnect(ci, "send-failed", None);
                return;
            }
            match wire::recv_msg(client.fd, &mut temp) {
                Ok(Some((0, fds))) => {
                    for fd in fds {
                        crate::sys::close(fd);
                    }
                    self.disconnect(ci, "eof", None);
                    return;
                }
                Ok(Some((n, fds))) => {
                    let Some(client) = self.clients.get_mut(ci).and_then(|c| c.as_mut()) else {
                        return;
                    };
                    if n > 0 {
                        if client.buf.len() + n > MAX_CLIENT_BUF {
                            self.disconnect(ci, "receive-buffer-overflow", None);
                            return;
                        }
                        client.buf.extend_from_slice(&temp[..n]);
                    }
                    for fd in fds {
                        if client.pending_fds.len() >= wire::MAX_FDS {
                            crate::sys::close(fd);
                        } else {
                            client.pending_fds.push(fd);
                        }
                    }
                    if n == 0 {
                        // A control-only message: keep going without spinning.
                        return;
                    }
                }
                Ok(None) => return,
                Err(e) => {
                    let _ = e;
                    self.disconnect(ci, "recv-error", None);
                    return;
                }
            }
            if !self.process_buffer(ci) {
                return;
            }
        }
    }

    /// Parse and dispatch complete messages.  Returns false when the client
    /// was disconnected (protocol error or malformed stream).
    fn process_buffer(&mut self, ci: usize) -> bool {
        loop {
            let (object, opcode, size) = {
                let Some(client) = self.clients.get(ci).and_then(|c| c.as_ref()) else {
                    return false;
                };
                if client.buf.len() < 8 {
                    return true;
                }
                let object = u32::from_le_bytes(client.buf[0..4].try_into().unwrap());
                let opcode = u16::from_le_bytes(client.buf[4..6].try_into().unwrap());
                let size = u16::from_le_bytes(client.buf[6..8].try_into().unwrap()) as usize;
                (object, opcode, size)
            };
            if size < 8 || size % 4 != 0 || size > MAX_MESSAGE {
                let e = ProtoError::new(object, DISPLAY_IMPLEMENTATION, "invalid message size");
                self.disconnect(ci, "bad-size", Some(e));
                return false;
            }
            {
                let Some(client) = self.clients.get(ci).and_then(|c| c.as_ref()) else {
                    return false;
                };
                if client.buf.len() < size {
                    return true;
                }
            }
            let payload = {
                let client = self.clients[ci].as_ref().unwrap();
                client.buf[8..size].to_vec()
            };
            let mut pending = {
                let client = self.clients[ci].as_mut().unwrap();
                core::mem::take(&mut client.pending_fds)
            };
            let result = self.dispatch(ci, object, opcode, &payload, &mut pending);
            if let Some(client) = self.clients[ci].as_mut() {
                if !pending.is_empty() {
                    // Unconsumed descriptors stay queued for a later message.
                    let room = wire::MAX_FDS.saturating_sub(client.pending_fds.len());
                    let keep = pending.len().min(room);
                    for fd in pending.drain(..keep) {
                        client.pending_fds.push(fd);
                    }
                }
            }
            for fd in pending.drain(..) {
                crate::sys::close(fd);
            }
            if let Err(e) = result {
                self.disconnect(ci, "protocol-error", Some(e));
                return false;
            }
            if let Some(client) = self.clients[ci].as_mut() {
                client.buf.drain(..size);
            }
            // A handler may have disconnected the client indirectly.
            if self.clients.get(ci).and_then(|c| c.as_ref()).is_none() {
                return false;
            }
        }
    }

    fn dispatch(
        &mut self,
        ci: usize,
        id: u32,
        opcode: u16,
        payload: &[u8],
        fds: &mut Vec<i32>,
    ) -> PResult<()> {
        let mut obj = {
            let Some(client) = self.clients.get_mut(ci).and_then(|c| c.as_mut()) else {
                return Err(ProtoError::new(id, DISPLAY_INVALID_OBJECT, "client gone"));
            };
            match client.objects.remove(&id) {
                Some(o) => o,
                None => {
                    return Err(ProtoError::new(
                        id,
                        DISPLAY_INVALID_OBJECT,
                        "request for unknown object",
                    ))
                }
            }
        };
        let kind = obj.kind();
        let mut r = Reader::new(payload);
        let result = self.dispatch_obj(ci, id, &kind, &mut obj, opcode, &mut r, fds);
        let keep = match result {
            Ok(keep) => keep,
            Err(e) => {
                // Put the object back only so teardown can drop its resources.
                if let Some(client) = self.clients.get_mut(ci).and_then(|c| c.as_mut()) {
                    client.objects.insert(id, obj);
                }
                return Err(e);
            }
        };
        if keep {
            if let Some(client) = self.clients.get_mut(ci).and_then(|c| c.as_mut()) {
                client.objects.insert(id, obj);
            }
        }
        Ok(())
    }

    fn dispatch_obj(
        &mut self,
        ci: usize,
        id: u32,
        kind: &ObjKind,
        obj: &mut Obj,
        opcode: u16,
        r: &mut Reader,
        fds: &mut Vec<i32>,
    ) -> PResult<bool> {
        match kind {
            ObjKind::Display => self.req_display(ci, id, opcode, r),
            ObjKind::Registry => self.req_registry(ci, id, opcode, r),
            ObjKind::Compositor => self.req_compositor(ci, id, opcode, r),
            ObjKind::Surface => self.req_surface(ci, id, opcode, r, obj),
            ObjKind::Region => self.req_region(ci, id, opcode, r, obj),
            ObjKind::Shm => self.req_shm(ci, id, opcode, r, fds),
            ObjKind::ShmPool => self.req_pool(ci, id, opcode, r, obj),
            ObjKind::Buffer => self.req_buffer(ci, id, opcode, r),
            ObjKind::Seat => self.req_seat(ci, id, opcode, r, obj),
            ObjKind::Pointer => self.req_pointer(ci, id, opcode, r),
            ObjKind::Keyboard => self.req_keyboard(ci, id, opcode, r),
            ObjKind::Touch => self.req_touch(ci, id, opcode, r),
            ObjKind::Output => self.req_output(ci, id, opcode, r),
            ObjKind::XdgWmBase => self.req_xdg_wm_base(ci, id, opcode, r),
            ObjKind::XdgSurface => self.req_xdg_surface(ci, id, opcode, r, obj),
            ObjKind::XdgToplevel => self.req_xdg_toplevel(ci, id, opcode, r, obj),
            ObjKind::XdgPositioner => self.req_xdg_positioner(ci, id, opcode, r),
            ObjKind::Callback => {
                Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "wl_callback has no requests"))
            }
            ObjKind::DataDeviceManager => self.req_data_device_manager(ci, id, opcode, r, obj),
            ObjKind::DataSource => self.req_data_source(ci, id, opcode, r, obj),
            ObjKind::DataDevice => self.req_data_device(ci, id, opcode, r, obj),
            ObjKind::DataOffer => self.req_data_offer(ci, id, opcode, r, fds, obj),
            ObjKind::Subcompositor => self.req_subcompositor(ci, id, opcode, r),
            ObjKind::Subsurface => self.req_subsurface(ci, id, opcode, r, obj),
            ObjKind::Ignored => Ok(true),
        }
    }

    // ---- wl_data_device_manager / selection / drag-and-drop --------------
    //
    // The wire protocol is implemented with real payload fds: a receiving
    // `wl_data_offer.receive` passes the write end of its pipe here and the
    // compositor forwards that descriptor to the source as
    // `wl_data_source.send`.  The compositor never manufactures clipboard
    // bytes and never reads the payload itself.
    fn req_data_device_manager(
        &mut self,
        ci: usize,
        id: u32,
        opcode: u16,
        r: &mut Reader,
        obj: &mut Obj,
    ) -> PResult<bool> {
        let Obj::DataDeviceManager(version) = *obj else {
            return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "object type mismatch"));
        };
        match opcode {
            0 => {
                let new_id = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "create_data_source trailing data"));
                }
                self.add_object(
                    ci,
                    new_id,
                    Obj::DataSource(DataSource {
                        version,
                        mimes: Vec::new(),
                        actions: 0,
                        actions_set: false,
                        used_for_selection: false,
                        used_for_drag: false,
                    }),
                )?;
                logline!("WAYLAND-DATA-SOURCE client={} id={} version={}", ci, new_id, version);
                Ok(true)
            }
            1 => {
                let new_id = r.u32()?;
                let seat = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "get_data_device trailing data"));
                }
                if !matches!(
                    self.clients.get(ci).and_then(|c| c.as_ref()).and_then(|c| c.objects.get(&seat)),
                    Some(Obj::Seat { .. })
                ) {
                    return Err(ProtoError::new(id, DISPLAY_INVALID_OBJECT, "get_data_device without wl_seat"));
                }
                self.add_object(
                    ci,
                    new_id,
                    Obj::DataDevice(DataDeviceState {
                        seat,
                        version,
                        selection_gen: 0,
                        selection_offer: None,
                    }),
                )?;
                if self.keyboard.focus.map(|f| f.client) == Some(ci) {
                    self.send_selection_to_device(ci, new_id);
                }
                logline!("WAYLAND-DATA-DEVICE client={} id={} seat={} version={}", ci, new_id, seat, version);
                Ok(true)
            }
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown wl_data_device_manager request")),
        }
    }

    fn req_data_source(
        &mut self,
        ci: usize,
        id: u32,
        opcode: u16,
        r: &mut Reader,
        obj: &mut Obj,
    ) -> PResult<bool> {
        let Obj::DataSource(ds) = obj else {
            return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "object type mismatch"));
        };
        let key = SourceKey { client: ci, object: id };
        match opcode {
            0 => {
                let mime = r.string(id)?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "data_source.offer trailing data"));
                }
                if mime.is_empty() || mime.len() > MAX_MIME_LEN {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "invalid mime type"));
                }
                if ds.mimes.len() >= MAX_DATA_MIMES {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "data source mime limit"));
                }
                if !ds.mimes.iter().any(|m| m == &mime) {
                    ds.mimes.push(mime.clone());
                }
                logline!("WAYLAND-DATA-OFFER-MIME client={} source={} mime=\"{}\"", ci, id, mime);
                self.data_source_mime_added(key, &mime);
                Ok(true)
            }
            1 => {
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "data_source.destroy trailing data"));
                }
                let selection_owner = self.selection.as_ref().map(|s| s.source) == Some(key);
                let drag_owner = self.dnd.as_ref().and_then(|d| d.source) == Some(key);
                if selection_owner {
                    self.clear_selection("source-destroyed");
                }
                if drag_owner {
                    self.cancel_dnd("source-destroyed", false);
                }
                logline!("WAYLAND-DATA-SOURCE-DESTROY client={} id={}", ci, id);
                Ok(false)
            }
            2 => {
                if ds.version < 3 {
                    return Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown wl_data_source request"));
                }
                let actions = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "data_source.set_actions trailing data"));
                }
                if actions & !DND_ACTION_ALL != 0 {
                    return Err(ProtoError::new(id, DATA_SOURCE_INVALID_ACTION_MASK, "invalid dnd action mask"));
                }
                if ds.actions_set || ds.used_for_selection {
                    return Err(ProtoError::new(id, DATA_SOURCE_INVALID_SOURCE, "source is not usable for drag-and-drop"));
                }
                ds.actions_set = true;
                ds.actions = actions;
                logline!("WAYLAND-DATA-SOURCE-ACTIONS client={} id={} actions={}", ci, id, actions);
                self.data_source_actions_changed(key, actions);
                Ok(true)
            }
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown wl_data_source request")),
        }
    }

    fn req_data_device(
        &mut self,
        ci: usize,
        id: u32,
        opcode: u16,
        r: &mut Reader,
        obj: &mut Obj,
    ) -> PResult<bool> {
        let Obj::DataDevice(dev) = obj else {
            return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "object type mismatch"));
        };
        match opcode {
            0 => {
                let source = r.u32()?;
                let origin = r.u32()?;
                let icon = r.u32()?;
                let serial = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "start_drag trailing data"));
                }
                self.start_drag(ci, id, source, origin, icon, serial)?;
                Ok(true)
            }
            1 => {
                let source = r.u32()?;
                let serial = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "set_selection trailing data"));
                }
                self.set_selection(ci, source, serial)?;
                Ok(true)
            }
            2 => {
                if dev.version < 2 {
                    return Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown wl_data_device request"));
                }
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "data_device.release trailing data"));
                }
                logline!("WAYLAND-DATA-DEVICE-RELEASE client={} id={}", ci, id);
                Ok(false)
            }
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown wl_data_device request")),
        }
    }

    fn req_data_offer(
        &mut self,
        ci: usize,
        id: u32,
        opcode: u16,
        r: &mut Reader,
        fds: &mut Vec<i32>,
        obj: &mut Obj,
    ) -> PResult<bool> {
        let Obj::DataOffer(offer) = obj else {
            return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "object type mismatch"));
        };
        match opcode {
            0 => {
                let _serial = r.u32()?;
                let mime = r.opt_string(id)?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "data_offer.accept trailing data"));
                }
                if !offer.active || offer.finished {
                    return Err(ProtoError::new(id, DATA_OFFER_INVALID_OFFER, "offer is no longer active"));
                }
                if let Some(m) = mime.as_ref() {
                    if !offer.mimes.iter().any(|v| v == m) {
                        return Err(ProtoError::new(id, DATA_OFFER_INVALID_OFFER, "mime type was not offered"));
                    }
                }
                offer.accepted_mime = mime.clone();
                if offer.dnd {
                    if let Some(src) = offer.source {
                        self.send_data_source_target(src, mime.as_deref());
                    }
                    logline!(
                        "WAYLAND-DND-ACCEPT offer={} mime={}",
                        id,
                        mime.as_deref().unwrap_or("(null)")
                    );
                } else {
                    logline!(
                        "WAYLAND-DATA-ACCEPT offer={} mime={}",
                        id,
                        mime.as_deref().unwrap_or("(null)")
                    );
                }
                Ok(true)
            }
            1 => {
                let mime = r.string(id)?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "data_offer.receive trailing data"));
                }
                if !offer.active || offer.finished {
                    return Err(ProtoError::new(id, DATA_OFFER_INVALID_OFFER, "offer is no longer active"));
                }
                if !offer.mimes.iter().any(|m| m == &mime) {
                    return Err(ProtoError::new(id, DATA_OFFER_INVALID_OFFER, "mime type was not offered"));
                }
                let Some(fd) = fds.first().copied() else {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "receive without fd"));
                };
                fds.remove(0);
                let Some(src) = offer.source else {
                    crate::sys::close(fd);
                    logline!("WAYLAND-DATA-RECEIVE-NOSOURCE offer={} mime=\"{}\"", id, mime);
                    return Ok(true);
                };
                let source_ok = matches!(
                    self.clients
                        .get(src.client)
                        .and_then(|c| c.as_ref())
                        .and_then(|c| c.objects.get(&src.object)),
                    Some(Obj::DataSource(_))
                );
                if !source_ok {
                    crate::sys::close(fd);
                    logline!("WAYLAND-DATA-RECEIVE-STALE offer={} source={}", id, src.object);
                    return Ok(true);
                }
                let mut w = Writer::new(src.object, 1); // wl_data_source.send
                w.string(&mime);
                self.emit_fds(src.client, &mut w, &[fd]);
                crate::sys::close(fd);
                logline!(
                    "WAYLAND-DATA-RECEIVE offer={} source_client={} source={} mime=\"{}\"",
                    id,
                    src.client,
                    src.object,
                    mime
                );
                Ok(true)
            }
            2 => {
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "data_offer.destroy trailing data"));
                }
                let target_offer = self.dnd.as_ref().and_then(|d| d.target).and_then(|t| t.offer);
                if target_offer == Some(id) {
                    self.cancel_dnd("offer-destroyed", true);
                }
                let mut del = Writer::new(1, 1); // wl_display.delete_id
                del.u32(id);
                self.emit(ci, &mut del);
                logline!("WAYLAND-DATA-OFFER-DESTROY client={} id={}", ci, id);
                Ok(false)
            }
            3 => {
                if offer.version < 3 {
                    return Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown wl_data_offer request"));
                }
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "data_offer.finish trailing data"));
                }
                let dropped = self
                    .dnd
                    .as_ref()
                    .map(|d| d.dropped && d.target.and_then(|t| t.offer) == Some(id))
                    .unwrap_or(false);
                if !offer.dnd
                    || !offer.active
                    || offer.finished
                    || !dropped
                    || offer.accepted_mime.is_none()
                    || offer.selected_action == 0
                {
                    return Err(ProtoError::new(id, DATA_OFFER_INVALID_FINISH, "finish is not valid for this offer"));
                }
                if let Some(src) = offer.source {
                    if offer.version >= 3 {
                        let action = offer.selected_action;
                        self.send_data_source_action(src, action, true);
                    }
                }
                offer.finished = true;
                offer.active = false;
                if let Some(d) = self.dnd.take() {
                    self.clear_dnd_icon(&d);
                }
                logline!("WAYLAND-DND-FINISH offer={} action={}", id, offer.selected_action);
                Ok(true)
            }
            4 => {
                if offer.version < 3 {
                    return Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown wl_data_offer request"));
                }
                let actions = r.u32()?;
                let preferred = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "data_offer.set_actions trailing data"));
                }
                if actions & !DND_ACTION_ALL != 0 {
                    return Err(ProtoError::new(id, DATA_OFFER_INVALID_ACTION_MASK, "invalid dnd action mask"));
                }
                if preferred != 0 && (preferred & (preferred.wrapping_sub(1)) != 0 || preferred & !DND_ACTION_ALL != 0) {
                    return Err(ProtoError::new(id, DATA_OFFER_INVALID_ACTION, "preferred action must be one bit"));
                }
                if preferred != 0 && preferred & actions == 0 {
                    return Err(ProtoError::new(id, DATA_OFFER_INVALID_ACTION, "preferred action is not in the mask"));
                }
                if !offer.dnd || !offer.active || offer.finished {
                    return Err(ProtoError::new(id, DATA_OFFER_INVALID_OFFER, "offer is not an active drag-and-drop offer"));
                }
                if preferred != 0 && offer.source_actions != 0 && preferred & offer.source_actions == 0 {
                    return Err(ProtoError::new(id, DATA_OFFER_INVALID_ACTION, "preferred action is not offered by the source"));
                }
                offer.selected_action = preferred;
                if let Some(src) = offer.source {
                    self.send_data_source_action(src, preferred, false);
                }
                let mut w = Writer::new(id, 2); // wl_data_offer.action
                w.u32(preferred);
                self.emit(ci, &mut w);
                logline!("WAYLAND-DND-ACTIONS offer={} mask={} preferred={}", id, actions, preferred);
                Ok(true)
            }
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown wl_data_offer request")),
        }
    }

    fn alloc_server_id(&mut self, ci: usize) -> Option<u32> {
        let client = self.clients.get(ci).and_then(|c| c.as_ref())?;
        // Server-created Wayland ids live in the 0xff000000.. range so they
        // cannot collide with the client's own low ids.
        for n in 0..(MAX_OBJECTS as u32 + 32) {
            let id = 0xff00_0000u32.wrapping_add(n);
            if !client.objects.contains_key(&id) {
                return Some(id);
            }
        }
        None
    }

    fn data_device_ids(&self, ci: usize) -> Vec<u32> {
        let mut out = Vec::new();
        if let Some(client) = self.clients.get(ci).and_then(|c| c.as_ref()) {
            for (id, obj) in client.objects.iter() {
                if matches!(obj, Obj::DataDevice(_)) {
                    out.push(*id);
                }
            }
        }
        out
    }

    fn send_selection_to_device(&mut self, ci: usize, dev_id: u32) {
        let (version, old_gen, old_offer) = match self
            .clients
            .get(ci)
            .and_then(|c| c.as_ref())
            .and_then(|c| c.objects.get(&dev_id))
        {
            Some(Obj::DataDevice(d)) => (d.version, d.selection_gen, d.selection_offer),
            _ => return,
        };
        if old_gen == self.selection_gen {
            return;
        }
        if let Some(oid) = old_offer {
            if let Some(Obj::DataOffer(o)) = self
                .clients
                .get_mut(ci)
                .and_then(|c| c.as_mut())
                .and_then(|c| c.objects.get_mut(&oid))
            {
                o.active = false;
            }
        }
        let selection = self.selection.clone();
        match selection {
            Some(sel) => {
                let Some(offer_id) = self.alloc_server_id(ci) else {
                    logline!("WAYLAND-DATA-OFFER-LIMIT client={} device={}", ci, dev_id);
                    return;
                };
                let offer = DataOffer {
                    version,
                    source: Some(sel.source),
                    mimes: sel.mimes.clone(),
                    dnd: false,
                    active: true,
                    finished: false,
                    accepted_mime: None,
                    source_actions: 0,
                    selected_action: 0,
                    device: Some(dev_id),
                };
                if self.add_object(ci, offer_id, Obj::DataOffer(offer)).is_err() {
                    return;
                }
                let mut w = Writer::new(dev_id, 0); // wl_data_device.data_offer
                w.u32(offer_id);
                self.emit(ci, &mut w);
                for mime in sel.mimes.iter() {
                    let mut m = Writer::new(offer_id, 0); // wl_data_offer.offer
                    m.string(mime);
                    self.emit(ci, &mut m);
                }
                let mut s = Writer::new(dev_id, 5); // wl_data_device.selection
                s.u32(offer_id);
                self.emit(ci, &mut s);
                if let Some(Obj::DataDevice(d)) = self
                    .clients
                    .get_mut(ci)
                    .and_then(|c| c.as_mut())
                    .and_then(|c| c.objects.get_mut(&dev_id))
                {
                    d.selection_gen = self.selection_gen;
                    d.selection_offer = Some(offer_id);
                }
                logline!(
                    "WAYLAND-SELECTION-SEND client={} device={} offer={} mimes={} gen={}",
                    ci,
                    dev_id,
                    offer_id,
                    sel.mimes.len(),
                    self.selection_gen
                );
            }
            None => {
                let mut s = Writer::new(dev_id, 5); // wl_data_device.selection(NULL)
                s.u32(0);
                self.emit(ci, &mut s);
                if let Some(Obj::DataDevice(d)) = self
                    .clients
                    .get_mut(ci)
                    .and_then(|c| c.as_mut())
                    .and_then(|c| c.objects.get_mut(&dev_id))
                {
                    d.selection_gen = self.selection_gen;
                    d.selection_offer = None;
                }
                logline!(
                    "WAYLAND-SELECTION-NULL client={} device={} gen={}",
                    ci,
                    dev_id,
                    self.selection_gen
                );
            }
        }
    }

    fn send_selection_for_client(&mut self, ci: usize) {
        for dev in self.data_device_ids(ci) {
            self.send_selection_to_device(ci, dev);
        }
    }

    fn invalidate_selection_for_client(&mut self, ci: usize) {
        let Some(client) = self.clients.get_mut(ci).and_then(|c| c.as_mut()) else {
            return;
        };
        for obj in client.objects.values_mut() {
            match obj {
                Obj::DataDevice(d) => {
                    d.selection_gen = 0;
                    d.selection_offer = None;
                }
                Obj::DataOffer(o) if !o.dnd => o.active = false,
                _ => {}
            }
        }
    }

    fn bump_selection_gen(&mut self) {
        self.selection_gen = self.selection_gen.wrapping_add(1).max(1);
    }

    fn broadcast_selection_null(&mut self) {
        let gen = self.selection_gen;
        for slot in self.clients.iter_mut() {
            let Some(client) = slot.as_mut() else { continue };
            for obj in client.objects.values_mut() {
                if let Obj::DataOffer(o) = obj {
                    if !o.dnd {
                        o.active = false;
                    }
                }
            }
        }
        for ci in 0..self.clients.len() {
            for dev in self.data_device_ids(ci) {
                let version = match self
                    .clients
                    .get(ci)
                    .and_then(|c| c.as_ref())
                    .and_then(|c| c.objects.get(&dev))
                {
                    Some(Obj::DataDevice(d)) => d.version,
                    _ => continue,
                };
                if let Some(Obj::DataDevice(d)) = self
                    .clients
                    .get_mut(ci)
                    .and_then(|c| c.as_mut())
                    .and_then(|c| c.objects.get_mut(&dev))
                {
                    d.selection_gen = gen;
                    d.selection_offer = None;
                }
                let _ = version;
                let mut s = Writer::new(dev, 5); // wl_data_device.selection(NULL)
                s.u32(0);
                self.emit(ci, &mut s);
            }
        }
    }

    fn clear_selection(&mut self, reason: &str) {
        if self.selection.take().is_none() {
            return;
        }
        self.bump_selection_gen();
        self.broadcast_selection_null();
        logline!("WAYLAND-SELECTION-CLEAR reason={}", reason);
    }

    fn set_selection(&mut self, ci: usize, source: u32, serial: u32) -> PResult<()> {
        if source == 0 {
            logline!("WAYLAND-SELECTION-SET client={} source=null serial={}", ci, serial);
            self.clear_selection("null");
            return Ok(());
        }
        let mimes = match self
            .clients
            .get(ci)
            .and_then(|c| c.as_ref())
            .and_then(|c| c.objects.get(&source))
        {
            Some(Obj::DataSource(ds)) => ds.mimes.clone(),
            Some(_) => return Err(ProtoError::new(source, DISPLAY_INVALID_OBJECT, "set_selection source is not a data source")),
            None => return Err(ProtoError::new(source, DISPLAY_INVALID_OBJECT, "set_selection source is unknown")),
        };
        if let Some(Obj::DataSource(ds)) = self
            .clients
            .get_mut(ci)
            .and_then(|c| c.as_mut())
            .and_then(|c| c.objects.get_mut(&source))
        {
            ds.used_for_selection = true;
        }
        self.selection = Some(Selection { source: SourceKey { client: ci, object: source }, mimes });
        self.bump_selection_gen();
        if let Some(f) = self.keyboard.focus {
            self.send_selection_for_client(f.client);
        }
        logline!(
            "WAYLAND-SELECTION-SET client={} source={} serial={} gen={}",
            ci,
            source,
            serial,
            self.selection_gen
        );
        Ok(())
    }

    fn data_source_mime_added(&mut self, key: SourceKey, mime: &str) {
        let mut selection_changed = false;
        if let Some(sel) = self.selection.as_mut() {
            if sel.source == key && !sel.mimes.iter().any(|m| m == mime) && sel.mimes.len() < MAX_DATA_MIMES {
                sel.mimes.push(String::from(mime));
                selection_changed = true;
            }
        }
        if selection_changed {
            self.bump_selection_gen();
            if let Some(f) = self.keyboard.focus {
                self.send_selection_for_client(f.client);
            }
        }
        let target = self.dnd.as_ref().and_then(|d| {
            if d.source == Some(key) {
                Some((d.target, d.actions))
            } else {
                None
            }
        });
        if let Some((Some(t), _actions)) = target {
            if let Some(offer_id) = t.offer {
                let add = match self
                    .clients
                    .get_mut(t.client)
                    .and_then(|c| c.as_mut())
                    .and_then(|c| c.objects.get_mut(&offer_id))
                {
                    Some(Obj::DataOffer(o)) if !o.mimes.iter().any(|m| m == mime) && o.mimes.len() < MAX_DATA_MIMES => {
                        o.mimes.push(String::from(mime));
                        true
                    }
                    _ => false,
                };
                if add {
                    let mut w = Writer::new(offer_id, 0); // wl_data_offer.offer
                    w.string(mime);
                    self.emit(t.client, &mut w);
                }
            }
        }
    }

    fn data_source_actions_changed(&mut self, key: SourceKey, actions: u32) {
        let target = self.dnd.as_ref().and_then(|d| {
            if d.source == Some(key) {
                d.target
            } else {
                None
            }
        });
        let Some(t) = target else { return };
        if let Some(d) = self.dnd.as_mut() {
            d.actions = actions;
        }
        let version = match t
            .offer
            .and_then(|oid| self.clients.get(t.client).and_then(|c| c.as_ref()).and_then(|c| c.objects.get(&oid)))
        {
            Some(Obj::DataOffer(o)) => o.version,
            _ => return,
        };
        if version >= 3 {
            if let Some(oid) = t.offer {
                if let Some(Obj::DataOffer(o)) = self
                    .clients
                    .get_mut(t.client)
                    .and_then(|c| c.as_mut())
                    .and_then(|c| c.objects.get_mut(&oid))
                {
                    o.source_actions = actions;
                }
                let mut w = Writer::new(oid, 1); // wl_data_offer.source_actions
                w.u32(actions);
                self.emit(t.client, &mut w);
            }
        }
    }

    fn send_data_source_target(&mut self, key: SourceKey, mime: Option<&str>) {
        let version = match self
            .clients
            .get(key.client)
            .and_then(|c| c.as_ref())
            .and_then(|c| c.objects.get(&key.object))
        {
            Some(Obj::DataSource(ds)) => ds.version,
            _ => return,
        };
        let _ = version;
        let mut w = Writer::new(key.object, 0); // wl_data_source.target
        w.opt_string(mime);
        self.emit(key.client, &mut w);
        logline!(
            "WAYLAND-DATA-TARGET source_client={} source={} mime={}",
            key.client,
            key.object,
            mime.unwrap_or("(null)")
        );
    }

    fn send_data_source_action(&mut self, key: SourceKey, action: u32, finished: bool) {
        let version = match self
            .clients
            .get(key.client)
            .and_then(|c| c.as_ref())
            .and_then(|c| c.objects.get(&key.object))
        {
            Some(Obj::DataSource(ds)) => ds.version,
            _ => return,
        };
        if version >= 3 {
            let mut w = Writer::new(key.object, 5); // wl_data_source.action
            w.u32(action);
            self.emit(key.client, &mut w);
        }
        if finished && version >= 3 {
            let mut f = Writer::new(key.object, 4); // wl_data_source.dnd_finished
            self.emit(key.client, &mut f);
            logline!("WAYLAND-DND-FINISHED source_client={} source={}", key.client, key.object);
        }
    }

    fn start_drag(
        &mut self,
        ci: usize,
        dev_id: u32,
        source: u32,
        origin: u32,
        icon: u32,
        serial: u32,
    ) -> PResult<()> {
        if !matches!(
            self.clients.get(ci).and_then(|c| c.as_ref()).and_then(|c| c.objects.get(&origin)),
            Some(Obj::Surface(_))
        ) {
            return Err(ProtoError::new(dev_id, DISPLAY_INVALID_OBJECT, "start_drag origin is not a wl_surface"));
        }
        if icon != 0 {
            match self.clients.get(ci).and_then(|c| c.as_ref()).and_then(|c| c.objects.get(&icon)) {
                Some(Obj::Surface(s)) if s.xdg_surface.is_none() && s.toplevel.is_none() && !s.dnd_icon => {}
                Some(Obj::Surface(_)) => {
                    return Err(ProtoError::new(dev_id, 0, "drag icon surface already has a role"))
                }
                _ => return Err(ProtoError::new(dev_id, DISPLAY_INVALID_OBJECT, "start_drag icon is not a wl_surface")),
            }
        }
        let source_key = if source == 0 {
            None
        } else {
            match self.clients.get(ci).and_then(|c| c.as_ref()).and_then(|c| c.objects.get(&source)) {
                Some(Obj::DataSource(ds)) if !ds.mimes.is_empty() => Some(SourceKey { client: ci, object: source }),
                Some(Obj::DataSource(_)) => {
                    logline!("WAYLAND-DND-START-NO-MIMES client={} source={}", ci, source);
                    None
                }
                Some(_) => return Err(ProtoError::new(source, DISPLAY_INVALID_OBJECT, "start_drag source is not a data source")),
                None => return Err(ProtoError::new(source, DISPLAY_INVALID_OBJECT, "start_drag source is unknown")),
            }
        };
        let actions = if let Some(key) = source_key {
            match self.clients.get(ci).and_then(|c| c.as_ref()).and_then(|c| c.objects.get(&key.object)) {
                Some(Obj::DataSource(ds)) => ds.actions,
                _ => 0,
            }
        } else {
            0
        };
        if serial == 0 || (self.pointer.last_serial != 0 && serial != self.pointer.last_serial) {
            logline!(
                "WAYLAND-DND-START-REJECT client={} serial={} grab={} reason=serial",
                ci,
                serial,
                self.pointer.last_serial
            );
            return Ok(());
        }
        if !self.pointer.button_down {
            logline!("WAYLAND-DND-START-REJECT client={} serial={} reason=no-button", ci, serial);
            return Ok(());
        }
        if self.dnd.is_some() {
            self.cancel_dnd("replaced", true);
        }
        if let Some(key) = source_key {
            if let Some(Obj::DataSource(ds)) = self
                .clients
                .get_mut(ci)
                .and_then(|c| c.as_mut())
                .and_then(|c| c.objects.get_mut(&key.object))
            {
                ds.used_for_drag = true;
            }
        }
        let mut icon_surface = None;
        if icon != 0 {
            icon_surface = Some((ci, icon));
        }
        self.dnd = Some(Dnd {
            source: source_key,
            origin: (ci, origin),
            icon: icon_surface,
            actions,
            target: None,
            dropped: false,
        });
        if let Some((ici, iid)) = icon_surface {
            self.place_dnd_icon(ici, iid);
        }
        self.dnd_update_target();
        logline!(
            "WAYLAND-DND-START client={} device={} source={} origin={} icon={} serial={} actions={}",
            ci,
            dev_id,
            source,
            origin,
            icon,
            serial,
            actions
        );
        Ok(())
    }

    fn place_dnd_icon(&mut self, ci: usize, sid: u32) {
        let (x, y, z) = (self.pointer.x, self.pointer.y, self.next_z);
        let placed = {
            let Some(Obj::Surface(s)) = self
                .clients
                .get_mut(ci)
                .and_then(|c| c.as_mut())
                .and_then(|c| c.objects.get_mut(&sid))
            else {
                return;
            };
            s.dnd_icon = true;
            s.pos_x = x;
            s.pos_y = y;
            s.z = z;
            true
        };
        if placed {
            self.next_z = self.next_z.wrapping_add(1);
            self.redraw();
            logline!("WAYLAND-DND-ICON client={} surface={} x={} y={}", ci, sid, x, y);
        }
    }

    fn clear_dnd_icon(&mut self, dnd: &Dnd) {
        let Some((ci, sid)) = dnd.icon else { return };
        let mut unmapped = false;
        if let Some(Obj::Surface(s)) = self
            .clients
            .get_mut(ci)
            .and_then(|c| c.as_mut())
            .and_then(|c| c.objects.get_mut(&sid))
        {
            s.dnd_icon = false;
            if s.mapped {
                s.mapped = false;
                unmapped = true;
            }
        }
        if unmapped {
            self.redraw();
        }
    }

    fn move_dnd_icon(&mut self) {
        let Some((ci, sid)) = self.dnd.as_ref().and_then(|d| d.icon) else { return };
        let (x, y) = (self.pointer.x, self.pointer.y);
        let moved = {
            let Some(Obj::Surface(s)) = self
                .clients
                .get_mut(ci)
                .and_then(|c| c.as_mut())
                .and_then(|c| c.objects.get_mut(&sid))
            else {
                return;
            };
            if s.pos_x == x && s.pos_y == y {
                false
            } else {
                s.pos_x = x;
                s.pos_y = y;
                true
            }
        };
        if moved {
            self.redraw();
        }
    }

    fn dnd_current_target(&self) -> Option<Focus> {
        self.hit_test(self.pointer.x, self.pointer.y)
    }

    fn dnd_update_target(&mut self) {
        let Some(dnd) = self.dnd.as_ref() else { return };
        if dnd.dropped {
            self.move_dnd_icon();
            return;
        }
        let source = dnd.source;
        let actions = dnd.actions;
        let current = dnd.target;
        let hit = self.dnd_current_target();
        let same = match (current, hit) {
            (Some(t), Some(f)) => t.client == f.client && t.surface == f.surface,
            (None, None) => true,
            _ => false,
        };
        if same {
            if let Some(t) = current {
                if let Some(dev) = self.data_device_id(t.client) {
                    let (x, y) = self
                        .surface_local(t.client, t.surface, self.pointer.x, self.pointer.y)
                        .unwrap_or((0, 0));
                    let time = self.now_ms();
                    let mut w = Writer::new(dev, 3); // wl_data_device.motion
                    w.u32(time)
                        .fixed(crate::wire::fixed_from_int(x))
                        .fixed(crate::wire::fixed_from_int(y));
                    self.emit(t.client, &mut w);
                    logline!("WAYLAND-DND-MOTION client={} surface={} x={} y={}", t.client, t.surface, x, y);
                }
            }
            self.move_dnd_icon();
            return;
        }
        if let Some(t) = current {
            self.dnd_leave_target(t, source);
        }
        if let Some(f) = hit {
            self.dnd_enter_target(f, source, actions);
        }
        self.move_dnd_icon();
    }

    fn data_device_id(&self, ci: usize) -> Option<u32> {
        self.data_device_ids(ci).into_iter().next()
    }

    fn dnd_enter_target(&mut self, f: Focus, source: Option<SourceKey>, actions: u32) {
        let Some(dev) = self.data_device_id(f.client) else {
            logline!("WAYLAND-DND-TARGET-NODEVICE client={} surface={}", f.client, f.surface);
            return;
        };
        let version = match self
            .clients
            .get(f.client)
            .and_then(|c| c.as_ref())
            .and_then(|c| c.objects.get(&dev))
        {
            Some(Obj::DataDevice(d)) => d.version,
            _ => return,
        };
        let mimes = match source {
            Some(key) => match self
                .clients
                .get(key.client)
                .and_then(|c| c.as_ref())
                .and_then(|c| c.objects.get(&key.object))
            {
                Some(Obj::DataSource(ds)) => ds.mimes.clone(),
                _ => Vec::new(),
            },
            None => Vec::new(),
        };
        let offer_id = if source.is_some() {
            let Some(oid) = self.alloc_server_id(f.client) else {
                logline!("WAYLAND-DND-OFFER-LIMIT client={}", f.client);
                return;
            };
            let offer = DataOffer {
                version,
                source,
                mimes: mimes.clone(),
                dnd: true,
                active: true,
                finished: false,
                accepted_mime: None,
                source_actions: actions,
                selected_action: 0,
                device: Some(dev),
            };
            if self.add_object(f.client, oid, Obj::DataOffer(offer)).is_err() {
                return;
            }
            let mut w = Writer::new(dev, 0); // wl_data_device.data_offer
            w.u32(oid);
            self.emit(f.client, &mut w);
            for mime in mimes.iter() {
                let mut m = Writer::new(oid, 0); // wl_data_offer.offer
                m.string(mime);
                self.emit(f.client, &mut m);
            }
            if version >= 3 {
                let mut a = Writer::new(oid, 1); // wl_data_offer.source_actions
                a.u32(actions);
                self.emit(f.client, &mut a);
            }
            Some(oid)
        } else {
            None
        };
        let serial = self.next_serial();
        let (x, y) = self
            .surface_local(f.client, f.surface, self.pointer.x, self.pointer.y)
            .unwrap_or((0, 0));
        let mut w = Writer::new(dev, 1); // wl_data_device.enter
        w.u32(serial).u32(f.surface);
        w.fixed(crate::wire::fixed_from_int(x));
        w.fixed(crate::wire::fixed_from_int(y));
        w.u32(offer_id.unwrap_or(0));
        self.emit(f.client, &mut w);
        if let Some(d) = self.dnd.as_mut() {
            d.target = Some(DndTarget { client: f.client, surface: f.surface, offer: offer_id });
        }
        logline!(
            "WAYLAND-DND-ENTER client={} surface={} offer={} x={} y={} mimes={} actions={}",
            f.client,
            f.surface,
            offer_id.unwrap_or(0),
            x,
            y,
            mimes.len(),
            actions
        );
    }

    fn dnd_leave_target(&mut self, t: DndTarget, source: Option<SourceKey>) {
        if let Some(dev) = self.data_device_id(t.client) {
            let mut w = Writer::new(dev, 2); // wl_data_device.leave
            self.emit(t.client, &mut w);
        }
        if let Some(oid) = t.offer {
            if let Some(Obj::DataOffer(o)) = self
                .clients
                .get_mut(t.client)
                .and_then(|c| c.as_mut())
                .and_then(|c| c.objects.get_mut(&oid))
            {
                o.active = false;
            }
        }
        if let Some(key) = source {
            self.send_data_source_target(key, None);
        }
        if let Some(d) = self.dnd.as_mut() {
            if d.target.map(|x| x.client == t.client && x.surface == t.surface) == Some(true) {
                d.target = None;
            }
        }
        logline!("WAYLAND-DND-LEAVE client={} surface={}", t.client, t.surface);
    }

    fn dnd_drop(&mut self) {
        let Some(dnd) = self.dnd.as_ref() else { return };
        if dnd.dropped {
            return;
        }
        let source = dnd.source;
        let target = dnd.target;
        if let Some(t) = target {
            if let Some(dev) = self.data_device_id(t.client) {
                let mut w = Writer::new(dev, 4); // wl_data_device.drop
                self.emit(t.client, &mut w);
            }
            if let Some(d) = self.dnd.as_mut() {
                d.dropped = true;
            }
            if let Some(src) = source {
                let version = match self
                    .clients
                    .get(src.client)
                    .and_then(|c| c.as_ref())
                    .and_then(|c| c.objects.get(&src.object))
                {
                    Some(Obj::DataSource(ds)) => ds.version,
                    _ => 0,
                };
                if version >= 3 {
                    let mut w = Writer::new(src.object, 3); // wl_data_source.dnd_drop_performed
                    self.emit(src.client, &mut w);
                }
            }
            logline!("WAYLAND-DND-DROP client={} surface={}", t.client, t.surface);
        } else {
            self.cancel_dnd("no-target", true);
        }
    }

    fn cancel_dnd(&mut self, reason: &str, notify_source: bool) {
        let Some(dnd) = self.dnd.take() else { return };
        if let Some(t) = dnd.target {
            if !dnd.dropped {
                if let Some(dev) = self.data_device_id(t.client) {
                    let mut w = Writer::new(dev, 2); // wl_data_device.leave
                    self.emit(t.client, &mut w);
                }
            }
            if let Some(oid) = t.offer {
                if let Some(Obj::DataOffer(o)) = self
                    .clients
                    .get_mut(t.client)
                    .and_then(|c| c.as_mut())
                    .and_then(|c| c.objects.get_mut(&oid))
                {
                    o.active = false;
                }
            }
        }
        if notify_source {
            if let Some(src) = dnd.source {
                let exists = matches!(
                    self.clients
                        .get(src.client)
                        .and_then(|c| c.as_ref())
                        .and_then(|c| c.objects.get(&src.object)),
                    Some(Obj::DataSource(_))
                );
                if exists {
                    let mut w = Writer::new(src.object, 2); // wl_data_source.cancelled
                    self.emit(src.client, &mut w);
                    logline!(
                        "WAYLAND-DND-CANCELLED source_client={} source={} reason={}",
                        src.client,
                        src.object,
                        reason
                    );
                }
            }
        }
        self.clear_dnd_icon(&dnd);
        logline!("WAYLAND-DND-CANCEL reason={}", reason);
    }

    fn invalidate_offers_from(&mut self, gone: usize) {
        for slot in self.clients.iter_mut() {
            let Some(client) = slot.as_mut() else { continue };
            for obj in client.objects.values_mut() {
                if let Obj::DataOffer(o) = obj {
                    if o.source.map(|s| s.client) == Some(gone) {
                        o.active = false;
                        o.source = None;
                    }
                }
            }
        }
    }

    // ---- wl_subcompositor / wl_subsurface --------------------------------
    fn req_subcompositor(&mut self, ci: usize, id: u32, opcode: u16, r: &mut Reader) -> PResult<bool> {
        match opcode {
            0 => {
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "subcompositor.destroy trailing data"));
                }
                Ok(false)
            }
            1 => {
                let new_id = r.u32()?;
                let surface = r.u32()?;
                let parent = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "get_subsurface trailing data"));
                }
                let (child_role, parent_ok) = {
                    let Some(client) = self.clients.get(ci).and_then(|c| c.as_ref()) else {
                        return Err(ProtoError::new(id, DISPLAY_INVALID_OBJECT, "client gone"));
                    };
                    let child_role = match client.objects.get(&surface) {
                        Some(Obj::Surface(s)) => Some((
                            s.xdg_surface.is_some(),
                            s.toplevel.is_some(),
                            s.subsurface.is_some(),
                            s.dnd_icon,
                        )),
                        _ => None,
                    };
                    let parent_ok = matches!(client.objects.get(&parent), Some(Obj::Surface(_)));
                    (child_role, parent_ok)
                };
                let Some((has_xdg, has_toplevel, has_sub, is_icon)) = child_role else {
                    return Err(ProtoError::new(id, 0, "get_subsurface child is not a wl_surface"));
                };
                if !parent_ok {
                    return Err(ProtoError::new(id, 1, "get_subsurface parent is not a wl_surface"));
                }
                if surface == parent {
                    return Err(ProtoError::new(id, 1, "get_subsurface parent equals child"));
                }
                if has_xdg || has_toplevel || has_sub || is_icon {
                    return Err(ProtoError::new(id, 0, "get_subsurface child already has a role"));
                }
                // Reject cycles before touching either surface.
                let mut cur = parent;
                for _ in 0..=MAX_SUBSURFACE_DEPTH {
                    let next = match self
                        .clients
                        .get(ci)
                        .and_then(|c| c.as_ref())
                        .and_then(|c| c.objects.get(&cur))
                    {
                        Some(Obj::Surface(s)) => s.subsurface.as_ref().map(|sub| sub.parent),
                        _ => None,
                    };
                    if cur == surface {
                        return Err(ProtoError::new(id, 1, "get_subsurface would create a cycle"));
                    }
                    match next {
                        Some(p) => cur = p,
                        None => break,
                    }
                }
                let parent_depth = self.surface_depth(ci, parent);
                let child_height = self.subtree_height(ci, surface, MAX_SUBSURFACE_DEPTH);
                if parent_depth.saturating_add(child_height) > MAX_SUBSURFACE_DEPTH {
                    return Err(ProtoError::new(id, 1, "subsurface tree depth limit"));
                }
                self.add_object(ci, new_id, Obj::Subsurface(SubsurfaceObj { surface, parent }))?;
                if let Some(Obj::Surface(s)) = self
                    .clients
                    .get_mut(ci)
                    .and_then(|c| c.as_mut())
                    .and_then(|c| c.objects.get_mut(&surface))
                {
                    s.subsurface = Some(SubsurfaceState {
                        parent,
                        x: 0,
                        y: 0,
                        sync: true,
                        pending: None,
                        pending_pos: None,
                    });
                    // The association is double-buffered with the parent.
                    // New children start top-most; keep them pending until
                    // the next parent commit.
                }
                self.sub_stack_add_pending(ci, parent, surface);
                logline!(
                    "WAYLAND-SUBSURFACE client={} id={} surface={} parent={} depth={}",
                    ci,
                    new_id,
                    surface,
                    parent,
                    parent_depth
                );
                Ok(true)
            }
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown wl_subcompositor request")),
        }
    }

    fn req_subsurface(
        &mut self,
        ci: usize,
        id: u32,
        opcode: u16,
        r: &mut Reader,
        obj: &mut Obj,
    ) -> PResult<bool> {
        let Obj::Subsurface(sub) = obj else {
            return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "object type mismatch"));
        };
        let (surface, parent) = (sub.surface, sub.parent);
        let role_ok = matches!(
            self.clients
                .get(ci)
                .and_then(|c| c.as_ref())
                .and_then(|c| c.objects.get(&surface)),
            Some(Obj::Surface(s))
                if s.subsurface.as_ref().map(|x| x.parent) == Some(parent)
        );
        if !role_ok {
            return Err(ProtoError::new(id, DISPLAY_INVALID_OBJECT, "subsurface surface or role is gone"));
        }
        match opcode {
            0 => {
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "subsurface.destroy trailing data"));
                }
                self.detach_subsurface_from_table(ci, surface, parent);
                logline!("WAYLAND-SUBSURFACE-DESTROY client={} id={} surface={} parent={}", ci, id, surface, parent);
                Ok(false)
            }
            1 => {
                let x = r.i32()?;
                let y = r.i32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "set_position trailing data"));
                }
                if let Some(Obj::Surface(s)) = self
                    .clients
                    .get_mut(ci)
                    .and_then(|c| c.as_mut())
                    .and_then(|c| c.objects.get_mut(&surface))
                {
                    if let Some(sub) = s.subsurface.as_mut() {
                        sub.pending_pos = Some((x, y));
                    }
                }
                logline!("WAYLAND-SUBSURFACE-POS client={} surface={} x={} y={}", ci, surface, x, y);
                Ok(true)
            }
            2 | 3 => {
                let sibling = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "place sibling trailing data"));
                }
                if sibling == surface {
                    return Err(ProtoError::new(id, 0, "subsurface cannot be placed relative to itself"));
                }
                let valid = sibling == parent
                    || matches!(
                        self.clients
                            .get(ci)
                            .and_then(|c| c.as_ref())
                            .and_then(|c| c.objects.get(&sibling)),
                        Some(Obj::Surface(s))
                            if s.subsurface.as_ref().map(|x| x.parent) == Some(parent)
                    );
                if !valid {
                    return Err(ProtoError::new(id, 0, "sibling is not the parent or a sibling"));
                }
                let above = opcode == 2;
                let mut stack = match self
                    .clients
                    .get(ci)
                    .and_then(|c| c.as_ref())
                    .and_then(|c| c.objects.get(&parent))
                {
                    Some(Obj::Surface(s)) => s
                        .sub_stack_pending
                        .clone()
                        .unwrap_or_else(|| {
                            let mut v = s.sub_stack.clone();
                            if v.is_empty() {
                                v.push(parent);
                            }
                            v
                        }),
                    _ => return Err(ProtoError::new(id, DISPLAY_INVALID_OBJECT, "subsurface parent is gone")),
                };
                if !stack.contains(&parent) {
                    stack.insert(0, parent);
                }
                stack.retain(|v| *v != surface);
                let Some(pos) = stack.iter().position(|v| *v == sibling) else {
                    return Err(ProtoError::new(id, 0, "sibling is not in the parent stack"));
                };
                let at = if above { pos + 1 } else { pos };
                stack.insert(at, surface);
                if let Some(Obj::Surface(s)) = self
                    .clients
                    .get_mut(ci)
                    .and_then(|c| c.as_mut())
                    .and_then(|c| c.objects.get_mut(&parent))
                {
                    s.sub_stack_pending = Some(stack);
                }
                logline!(
                    "WAYLAND-SUBSURFACE-STACK client={} surface={} sibling={} above={}",
                    ci,
                    surface,
                    sibling,
                    above as u8
                );
                Ok(true)
            }
            4 => {
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "set_sync trailing data"));
                }
                if let Some(Obj::Surface(s)) = self
                    .clients
                    .get_mut(ci)
                    .and_then(|c| c.as_mut())
                    .and_then(|c| c.objects.get_mut(&surface))
                {
                    if let Some(sub) = s.subsurface.as_mut() {
                        sub.sync = true;
                    }
                }
                logline!("WAYLAND-SUBSURFACE-SYNC client={} surface={} sync=1", ci, surface);
                Ok(true)
            }
            5 => {
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "set_desync trailing data"));
                }
                let parent_sync = self.effective_sync(ci, parent);
                let mut cached = None;
                if let Some(Obj::Surface(s)) = self
                    .clients
                    .get_mut(ci)
                    .and_then(|c| c.as_mut())
                    .and_then(|c| c.objects.get_mut(&surface))
                {
                    if let Some(sub) = s.subsurface.as_mut() {
                        sub.sync = false;
                        if !parent_sync {
                            cached = sub.pending.take();
                        }
                    }
                }
                if let Some(cached) = cached {
                    self.apply_cached_to_table_surface(ci, surface, cached);
                    self.commit_surface(ci, surface);
                }
                logline!(
                    "WAYLAND-SUBSURFACE-SYNC client={} surface={} sync=0 parent_sync={}",
                    ci,
                    surface,
                    parent_sync as u8
                );
                Ok(true)
            }
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown wl_subsurface request")),
        }
    }

    fn surface_depth(&self, ci: usize, mut sid: u32) -> u32 {
        for depth in 0..=MAX_SUBSURFACE_DEPTH {
            let next = match self
                .clients
                .get(ci)
                .and_then(|c| c.as_ref())
                .and_then(|c| c.objects.get(&sid))
            {
                Some(Obj::Surface(s)) => s.subsurface.as_ref().map(|sub| sub.parent),
                _ => None,
            };
            match next {
                Some(p) => sid = p,
                None => return depth,
            }
        }
        MAX_SUBSURFACE_DEPTH
    }

    fn subtree_height(&self, ci: usize, sid: u32, limit: u32) -> u32 {
        if limit == 0 {
            return 0;
        }
        let mut best = 1u32;
        if let Some(client) = self.clients.get(ci).and_then(|c| c.as_ref()) {
            for (oid, obj) in client.objects.iter() {
                if let Obj::Surface(s) = obj {
                    if s.subsurface.as_ref().map(|sub| sub.parent) == Some(sid) {
                        let h = self.subtree_height(ci, *oid, limit - 1);
                        best = best.max(h.saturating_add(1));
                    }
                }
            }
        }
        best
    }

    fn effective_sync_parent(&self, ci: usize, mut sid: u32) -> bool {
        for _ in 0..=MAX_SUBSURFACE_DEPTH {
            let Some(Obj::Surface(s)) = self
                .clients
                .get(ci)
                .and_then(|c| c.as_ref())
                .and_then(|c| c.objects.get(&sid))
            else {
                return false;
            };
            match s.subsurface.as_ref() {
                Some(sub) => {
                    if sub.sync {
                        return true;
                    }
                    sid = sub.parent;
                }
                None => return false,
            }
        }
        true
    }

    fn effective_sync(&self, ci: usize, sid: u32) -> bool {
        match self
            .clients
            .get(ci)
            .and_then(|c| c.as_ref())
            .and_then(|c| c.objects.get(&sid))
        {
            Some(Obj::Surface(s)) => match s.subsurface.as_ref() {
                Some(sub) => sub.sync || self.effective_sync_parent(ci, sub.parent),
                None => false,
            },
            _ => false,
        }
    }

    fn cache_surface_commit(&mut self, ci: usize, sid: u32, surface: &mut Surface) -> bool {
        let sync = match surface.subsurface.as_ref() {
            Some(sub) => sub.sync || self.effective_sync_parent(ci, sub.parent),
            None => false,
        };
        if !sync {
            return false;
        }
        let mut callbacks = core::mem::take(&mut surface.frame_callbacks);
        if let Some(sub) = surface.subsurface.as_mut() {
            if let Some(mut old) = sub.pending.take() {
                old.frame_callbacks.append(&mut callbacks);
                callbacks = old.frame_callbacks;
            }
            sub.pending = Some(CachedSurface {
                buffer: surface.buffer,
                attach_x: surface.attach_x,
                attach_y: surface.attach_y,
                scale: surface.scale,
                transform: surface.transform,
                frame_callbacks: callbacks,
                input_region: surface.input_region,
                opaque_region: surface.opaque_region,
                damaged: surface.damaged,
            });
            logline!(
                "WAYLAND-SUBSURFACE-CACHE client={} surface={} buffer={} callbacks={}",
                ci,
                sid,
                surface.buffer.unwrap_or(0),
                sub.pending.as_ref().map(|c| c.frame_callbacks.len()).unwrap_or(0)
            );
            return true;
        }
        false
    }

    fn apply_cached_to_table_surface(&mut self, ci: usize, sid: u32, cached: CachedSurface) -> bool {
        if let Some(Obj::Surface(s)) = self
            .clients
            .get_mut(ci)
            .and_then(|c| c.as_mut())
            .and_then(|c| c.objects.get_mut(&sid))
        {
            s.buffer = cached.buffer;
            s.attach_x = cached.attach_x;
            s.attach_y = cached.attach_y;
            s.scale = cached.scale;
            s.transform = cached.transform;
            s.frame_callbacks = cached.frame_callbacks;
            s.input_region = cached.input_region;
            s.opaque_region = cached.opaque_region;
            s.damaged = cached.damaged;
            true
        } else {
            false
        }
    }

    /// Adopt a pending stack entry for a new child and keep it double-buffered
    /// until the parent's next commit.
    fn sub_stack_add_pending(&mut self, ci: usize, parent: u32, child: u32) {
        if let Some(Obj::Surface(s)) = self
            .clients
            .get_mut(ci)
            .and_then(|c| c.as_mut())
            .and_then(|c| c.objects.get_mut(&parent))
        {
            let mut stack = s
                .sub_stack_pending
                .clone()
                .unwrap_or_else(|| {
                    let mut v = s.sub_stack.clone();
                    if v.is_empty() {
                        v.push(parent);
                    }
                    v
                });
            if !stack.contains(&parent) {
                stack.insert(0, parent);
            }
            if !stack.contains(&child) {
                stack.push(child);
            }
            s.sub_stack_pending = Some(stack);
        }
    }

    fn detach_subsurface_from_table(&mut self, ci: usize, surface: u32, parent: u32) {
        let abs = self.surface_abs_origin(ci, surface);
        let mut was_mapped = false;
        if let Some(Obj::Surface(s)) = self
            .clients
            .get_mut(ci)
            .and_then(|c| c.as_mut())
            .and_then(|c| c.objects.get_mut(&surface))
        {
            was_mapped = s.mapped;
            s.subsurface = None;
            s.mapped = false;
            if let Some((x, y)) = abs {
                s.pos_x = x;
                s.pos_y = y;
            }
        }
        if let Some(Obj::Surface(p)) = self
            .clients
            .get_mut(ci)
            .and_then(|c| c.as_mut())
            .and_then(|c| c.objects.get_mut(&parent))
        {
            p.sub_stack.retain(|v| *v != surface);
            if let Some(stack) = p.sub_stack_pending.as_mut() {
                stack.retain(|v| *v != surface);
            }
        }
        if was_mapped {
            self.redraw();
        }
    }

    fn detach_subsurface_surface_obj(&mut self, ci: usize, sid: u32, surface: &mut Surface) {
        let Some(parent) = surface.subsurface.as_ref().map(|s| s.parent) else {
            return;
        };
        let parent_abs = self.surface_abs_origin(ci, parent).unwrap_or((0, 0));
        let (x, y) = surface
            .subsurface
            .as_ref()
            .map(|s| (parent_abs.0 + s.x, parent_abs.1 + s.y))
            .unwrap_or((surface.pos_x, surface.pos_y));
        let was_mapped = surface.mapped;
        surface.subsurface = None;
        surface.mapped = false;
        surface.pos_x = x;
        surface.pos_y = y;
        if let Some(Obj::Surface(p)) = self
            .clients
            .get_mut(ci)
            .and_then(|c| c.as_mut())
            .and_then(|c| c.objects.get_mut(&parent))
        {
            p.sub_stack.retain(|v| *v != sid);
            if let Some(stack) = p.sub_stack_pending.as_mut() {
                stack.retain(|v| *v != sid);
            }
        }
        if was_mapped {
            self.redraw();
        }
    }

    fn apply_pending_subsurface_state(&mut self, ci: usize, parent: u32, depth: u32) {
        if depth > MAX_SUBSURFACE_DEPTH {
            logline!("WAYLAND-SUBSURFACE-DEPTH-LIMIT client={} parent={}", ci, parent);
            return;
        }
        let (stack, adopted) = {
            let Some(Obj::Surface(s)) = self
                .clients
                .get(ci)
                .and_then(|c| c.as_ref())
                .and_then(|c| c.objects.get(&parent))
            else {
                return;
            };
            match s.sub_stack_pending.clone() {
                Some(st) => (st, true),
                None => (s.sub_stack.clone(), false),
            }
        };
        if adopted {
            if let Some(Obj::Surface(s)) = self
                .clients
                .get_mut(ci)
                .and_then(|c| c.as_mut())
                .and_then(|c| c.objects.get_mut(&parent))
            {
                s.sub_stack = stack.clone();
                s.sub_stack_pending = None;
            }
        }
        let mut changed = adopted;
        for sid in stack {
            if sid == parent {
                continue;
            }
            let (pending_pos, cached) = match self
                .clients
                .get_mut(ci)
                .and_then(|c| c.as_mut())
                .and_then(|c| c.objects.get_mut(&sid))
            {
                Some(Obj::Surface(s)) => match s.subsurface.as_mut() {
                    Some(sub) => (sub.pending_pos.take(), sub.pending.take()),
                    None => (None, None),
                },
                _ => (None, None),
            };
            if let Some((x, y)) = pending_pos {
                if let Some(Obj::Surface(s)) = self
                    .clients
                    .get_mut(ci)
                    .and_then(|c| c.as_mut())
                    .and_then(|c| c.objects.get_mut(&sid))
                {
                    if let Some(sub) = s.subsurface.as_mut() {
                        sub.x = x;
                        sub.y = y;
                    }
                }
                changed = true;
            }
            if let Some(cached) = cached {
                if self.apply_cached_to_table_surface(ci, sid, cached) {
                    self.commit_surface(ci, sid);
                }
            }
        }
        if changed {
            self.redraw();
        }
    }

    /// Root (main) surface of a compound window.  Keyboard focus and
    /// `xdg_toplevel.close` operate on this surface, not a child.
    fn root_surface(&self, ci: usize, mut sid: u32) -> u32 {
        for _ in 0..=MAX_SUBSURFACE_DEPTH {
            let next = match self
                .clients
                .get(ci)
                .and_then(|c| c.as_ref())
                .and_then(|c| c.objects.get(&sid))
            {
                Some(Obj::Surface(s)) => s.subsurface.as_ref().map(|sub| sub.parent),
                _ => None,
            };
            match next {
                Some(p) => sid = p,
                None => return sid,
            }
        }
        sid
    }

    /// Absolute origin of a surface, walking subsurface parents.  `None` means
    /// the parent chain is broken (e.g. the parent surface was destroyed).
    fn surface_abs_origin(&self, ci: usize, sid: u32) -> Option<(i32, i32)> {
        self.surface_abs_origin_depth(ci, sid, 0)
    }

    fn surface_abs_origin_depth(&self, ci: usize, sid: u32, depth: u32) -> Option<(i32, i32)> {
        if depth > MAX_SUBSURFACE_DEPTH {
            return None;
        }
        match self
            .clients
            .get(ci)
            .and_then(|c| c.as_ref())
            .and_then(|c| c.objects.get(&sid))
        {
            Some(Obj::Surface(s)) => match s.subsurface.as_ref() {
                Some(sub) => {
                    let (px, py) = self.surface_abs_origin_depth(ci, sub.parent, depth + 1)?;
                    Some((px.saturating_add(sub.x), py.saturating_add(sub.y)))
                }
                None => Some((s.pos_x, s.pos_y)),
            },
            _ => None,
        }
    }

    /// Bottom-to-top visual order of mapped surfaces, following the
    /// subsurface stack of every compound window.
    fn render_order(&self) -> Vec<(usize, u32)> {
        let mut roots: Vec<(u64, usize, u32)> = Vec::new();
        for (ci, slot) in self.clients.iter().enumerate() {
            let Some(client) = slot.as_ref() else { continue };
            for (sid, obj) in client.objects.iter() {
                if let Obj::Surface(s) = obj {
                    if s.mapped && s.subsurface.is_none() {
                        roots.push((s.z, ci, *sid));
                    }
                }
            }
        }
        roots.sort_by_key(|(z, _, _)| *z);
        let mut out = Vec::new();
        for (_, ci, sid) in roots {
            self.push_render_subtree(ci, sid, 0, &mut out);
        }
        out
    }

    fn push_render_subtree(&self, ci: usize, sid: u32, depth: u32, out: &mut Vec<(usize, u32)>) {
        if depth > MAX_SUBSURFACE_DEPTH {
            return;
        }
        let Some(Obj::Surface(s)) = self
            .clients
            .get(ci)
            .and_then(|c| c.as_ref())
            .and_then(|c| c.objects.get(&sid))
        else {
            return;
        };
        if !s.mapped {
            return;
        }
        if s.sub_stack.is_empty() {
            out.push((ci, sid));
            return;
        }
        let stack = s.sub_stack.clone();
        let mut saw_self = false;
        for entry in stack {
            if entry == sid {
                saw_self = true;
                out.push((ci, sid));
            } else {
                let valid = matches!(
                    self.clients
                        .get(ci)
                        .and_then(|c| c.as_ref())
                        .and_then(|c| c.objects.get(&entry)),
                    Some(Obj::Surface(cs))
                        if cs.subsurface.as_ref().map(|sub| sub.parent) == Some(sid)
                );
                if valid {
                    self.push_render_subtree(ci, entry, depth + 1, out);
                }
            }
        }
        if !saw_self {
            out.push((ci, sid));
        }
    }

    // ---- wl_display ------------------------------------------------------
    fn req_display(&mut self, ci: usize, id: u32, opcode: u16, r: &mut Reader) -> PResult<bool> {
        match opcode {
            0 => {
                let new_id = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "sync trailing data"));
                }
                if new_id < 2 || self.object_exists(ci, new_id) {
                    return Err(ProtoError::new(new_id, DISPLAY_INVALID_OBJECT, "bad callback id"));
                }
                // Surface commits are coalesced per poll iteration; a sync
                // must observe their presentation before its done event.
                self.process_commits();
                let serial = self.next_serial();
                let mut w = Writer::new(new_id, 0); // wl_callback.done
                w.u32(serial);
                self.emit(ci, &mut w);
                let mut d = Writer::new(1, 1); // wl_display.delete_id
                d.u32(new_id);
                self.emit(ci, &mut d);
                Ok(true)
            }
            1 => {
                let new_id = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "get_registry trailing data"));
                }
                self.add_object(ci, new_id, Obj::Registry)?;
                self.send_all_globals(ci, new_id);
                Ok(true)
            }
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown wl_display request")),
        }
    }

    // ---- wl_registry -----------------------------------------------------
    fn req_registry(&mut self, ci: usize, id: u32, opcode: u16, r: &mut Reader) -> PResult<bool> {
        if opcode != 0 {
            return Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown wl_registry request"));
        }
        let name = r.u32()?;
        let interface = r.string(id)?;
        let version = r.u32()?;
        let new_id = r.u32()?;
        if !r.done() {
            return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "bind trailing data"));
        }
        if version == 0 {
            return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "bind version 0"));
        }
        match name {
            GLOBAL_COMPOSITOR if interface == "wl_compositor" => {
                if version > COMPOSITOR_VERSION {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "wl_compositor version too high"));
                }
                self.add_object(ci, new_id, Obj::Compositor)?;
            }
            GLOBAL_SHM if interface == "wl_shm" => {
                if version > SHM_VERSION {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "wl_shm version too high"));
                }
                self.add_object(ci, new_id, Obj::Shm)?;
                for fmt in [WL_SHM_FORMAT_ARGB8888, WL_SHM_FORMAT_XRGB8888] {
                    let mut w = Writer::new(new_id, 0); // wl_shm.format
                    w.u32(fmt);
                    self.emit(ci, &mut w);
                }
            }
            GLOBAL_SEAT if interface == "wl_seat" => {
                if version > SEAT_VERSION {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "wl_seat version too high"));
                }
                self.add_object(ci, new_id, Obj::Seat { version })?;
                self.send_seat_info(ci, new_id, version);
            }
            GLOBAL_OUTPUT if interface == "wl_output" => {
                if version > OUTPUT_VERSION {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "wl_output version too high"));
                }
                self.add_object(ci, new_id, Obj::Output)?;
                self.send_output_info(ci, new_id, version);
            }
            GLOBAL_DATA_DEVICE if interface == "wl_data_device_manager" => {
                if version > 3 {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "wl_data_device_manager version too high"));
                }
                self.add_object(ci, new_id, Obj::DataDeviceManager(version))?;
            }
            GLOBAL_XDG if interface == "xdg_wm_base" => {
                if version > XDG_VERSION {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "xdg_wm_base version too high"));
                }
                self.add_object(ci, new_id, Obj::XdgWmBase)?;
            }
            GLOBAL_SUBCOMPOSITOR if interface == "wl_subcompositor" => {
                if version > SUBCOMPOSITOR_VERSION {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "wl_subcompositor version too high"));
                }
                self.add_object(ci, new_id, Obj::Subcompositor)?;
            }
            _ => {
                return Err(ProtoError::new(
                    id,
                    DISPLAY_IMPLEMENTATION,
                    format!("unknown global {} {}", name, interface),
                ))
            }
        }
        logline!(
            "WAYLAND-BIND client={} name={} interface={} version={} id={}",
            ci,
            name,
            interface,
            version,
            new_id
        );
        Ok(true)
    }

    fn send_seat_info(&mut self, ci: usize, id: u32, version: u32) {
        let mut caps = 0u32;
        if self.has_pointer {
            caps |= SEAT_POINTER;
        }
        if self.has_keyboard {
            caps |= SEAT_KEYBOARD;
        }
        let mut w = Writer::new(id, 0); // wl_seat.capabilities
        w.u32(caps);
        self.emit(ci, &mut w);
        if version >= 2 {
            let mut n = Writer::new(id, 1); // wl_seat.name
            n.string("seat0");
            self.emit(ci, &mut n);
        }
        logline!("WAYLAND-SEAT client={} caps={} pointer={} keyboard={}", ci, caps, self.has_pointer, self.has_keyboard);
    }

    fn send_output_info(&mut self, ci: usize, id: u32, version: u32) {
        let mut g = Writer::new(id, 0); // wl_output.geometry
        g.i32(0).i32(0).i32(340).i32(190).i32(0);
        g.string("Ferrum").string("Virtual").i32(0);
        self.emit(ci, &mut g);
        let mut m = Writer::new(id, 1); // wl_output.mode
        m.u32(3).i32(self.width).i32(self.height).i32(60000);
        self.emit(ci, &mut m);
        let mut s = Writer::new(id, 3); // wl_output.scale
        s.i32(1);
        self.emit(ci, &mut s);
        if version >= 4 {
            let mut n = Writer::new(id, 4); // wl_output.name
            n.string("HEADLESS-1");
            self.emit(ci, &mut n);
        }
        let mut d = Writer::new(id, 2); // wl_output.done
        self.emit(ci, &mut d);
        logline!("WAYLAND-OUTPUT client={} mode={}x{}", ci, self.width, self.height);
    }

    // ---- wl_compositor ---------------------------------------------------
    fn req_compositor(&mut self, ci: usize, id: u32, opcode: u16, r: &mut Reader) -> PResult<bool> {
        match opcode {
            0 => {
                let new_id = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "create_surface trailing data"));
                }
                self.add_object(ci, new_id, Obj::Surface(Surface::default()))?;
                Ok(true)
            }
            1 => {
                let new_id = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "create_region trailing data"));
                }
                self.add_object(
                    ci,
                    new_id,
                    Obj::Region(Region { adds: Vec::new(), subs: Vec::new() }),
                )?;
                Ok(true)
            }
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown wl_compositor request")),
        }
    }

    // ---- wl_surface ------------------------------------------------------
    fn req_surface(
        &mut self,
        ci: usize,
        id: u32,
        opcode: u16,
        r: &mut Reader,
        obj: &mut Obj,
    ) -> PResult<bool> {
        let Obj::Surface(surface) = obj else {
            return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "object type mismatch"));
        };
        match opcode {
            0 => {
                let dnd_icon = self.dnd.as_ref().and_then(|d| d.icon) == Some((ci, id));
                let dnd_origin = self.dnd.as_ref().map(|d| d.origin) == Some((ci, id));
                let dnd_target = self
                    .dnd
                    .as_ref()
                    .and_then(|d| d.target)
                    .map(|t| (t.client, t.surface))
                    == Some((ci, id));
                if dnd_icon {
                    if let Some(d) = self.dnd.as_mut() {
                        d.icon = None;
                    }
                }
                if dnd_origin || dnd_target {
                    self.cancel_dnd("surface-destroyed", true);
                }
                self.detach_subsurface_surface_obj(ci, id, surface);
                if self.pointer.focus.map(|f| (f.client, f.surface)) == Some((ci, id)) {
                    self.pointer.focus = None;
                }
                if self.keyboard.focus.map(|f| (f.client, f.surface)) == Some((ci, id)) {
                    self.keyboard.focus = None;
                    self.refocus_topmost();
                }
                if self.pointer.grab.map(|g| (g.client, g.surface)) == Some((ci, id)) {
                    self.pointer.grab = None;
                }
                logline!("WAYLAND-SURFACE-DESTROY client={} surface={}", ci, id);
                Ok(false)
            }
            1 => {
                let buffer = r.u32()?;
                let x = r.i32()?;
                let y = r.i32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "attach trailing data"));
                }
                if buffer != 0 {
                    match self.buffer_meta(ci, buffer) {
                        Some(_) => {}
                        None => {
                            return Err(ProtoError::new(id, DISPLAY_INVALID_OBJECT, "attach to unknown buffer"))
                        }
                    }
                }
                surface.buffer = if buffer == 0 { None } else { Some(buffer) };
                surface.attach_x = x;
                surface.attach_y = y;
                Ok(true)
            }
            2 | 9 => {
                let _x = r.i32()?;
                let _y = r.i32()?;
                let w = r.i32()?;
                let h = r.i32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "damage trailing data"));
                }
                if w < 0 || h < 0 {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "negative damage"));
                }
                surface.damaged = true;
                Ok(true)
            }
            3 => {
                let new_id = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "frame trailing data"));
                }
                self.add_object(ci, new_id, Obj::Callback)?;
                surface.frame_callbacks.push(new_id);
                Ok(true)
            }
            4 => {
                let region = r.u32()?;
                if region != 0 && !self.region_exists(ci, region) {
                    return Err(ProtoError::new(id, DISPLAY_INVALID_OBJECT, "opaque region unknown"));
                }
                surface.opaque_region = if region == 0 { None } else { Some(region) };
                Ok(true)
            }
            5 => {
                let region = r.u32()?;
                if region != 0 && !self.region_exists(ci, region) {
                    return Err(ProtoError::new(id, DISPLAY_INVALID_OBJECT, "input region unknown"));
                }
                surface.input_region = if region == 0 { None } else { Some(region) };
                Ok(true)
            }
            6 => {
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "commit trailing data"));
                }
                // A synchronized subsurface caches its committed state until
                // the parent's next commit applies it.
                if self.cache_surface_commit(ci, id, surface) {
                    return Ok(true);
                }
                // Coalesce repeated commits of the same surface and bound the
                // per-poll backlog.  Surface state is already applied above,
                // so one presentation of the final state is sufficient.
                if !self.pending_commits.contains(&(ci, id)) {
                    if self.pending_commits.len() >= 64 {
                        return Err(ProtoError::new(
                            id,
                            DISPLAY_IMPLEMENTATION,
                            "commit backlog exceeded",
                        ));
                    }
                    self.pending_commits.push((ci, id));
                }
                Ok(true)
            }
            7 => {
                let transform = r.i32()?;
                if !(0..=7).contains(&transform) {
                    return Err(ProtoError::new(id, SURFACE_INVALID_TRANSFORM, "invalid buffer transform"));
                }
                surface.transform = transform;
                Ok(true)
            }
            8 => {
                let scale = r.i32()?;
                if !(1..=8).contains(&scale) {
                    return Err(ProtoError::new(id, SURFACE_INVALID_SCALE, "invalid buffer scale"));
                }
                surface.scale = scale;
                Ok(true)
            }
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown wl_surface request")),
        }
    }

    fn region_exists(&self, ci: usize, id: u32) -> bool {
        matches!(
            self.clients.get(ci).and_then(|c| c.as_ref()).and_then(|c| c.objects.get(&id)),
            Some(Obj::Region(_))
        )
    }

    fn buffer_meta(&self, ci: usize, id: u32) -> Option<Buffer> {
        match self.clients.get(ci).and_then(|c| c.as_ref()).and_then(|c| c.objects.get(&id)) {
            Some(Obj::Buffer(b)) => Some(b.clone()),
            _ => None,
        }
    }

    // ---- wl_region -------------------------------------------------------
    fn req_region(
        &mut self,
        _ci: usize,
        id: u32,
        opcode: u16,
        r: &mut Reader,
        obj: &mut Obj,
    ) -> PResult<bool> {
        let Obj::Region(region) = obj else {
            return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "object type mismatch"));
        };
        match opcode {
            0 => Ok(false),
            1 | 2 => {
                let x = r.i32()?;
                let y = r.i32()?;
                let w = r.i32()?;
                let h = r.i32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "region rect trailing data"));
                }
                if region.adds.len() + region.subs.len() >= MAX_REGION_RECTS {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "region rect limit"));
                }
                if opcode == 1 {
                    region.adds.push((x, y, w, h));
                } else {
                    region.subs.push((x, y, w, h));
                }
                Ok(true)
            }
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown wl_region request")),
        }
    }

    // ---- wl_shm ----------------------------------------------------------
    fn req_shm(
        &mut self,
        ci: usize,
        id: u32,
        opcode: u16,
        r: &mut Reader,
        fds: &mut Vec<i32>,
    ) -> PResult<bool> {
        if opcode != 0 {
            return Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown wl_shm request"));
        }
        let new_id = r.u32()?;
        let size = r.u32()? as u64;
        if !r.done() {
            return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "create_pool trailing data"));
        }
        if size == 0 || size > MAX_SHM as u64 {
            for fd in fds.drain(..) {
                crate::sys::close(fd);
            }
            return Err(ProtoError::new(id, SHM_INVALID_FD, "pool size outside 1..16 MiB"));
        }
        let Some(fd) = fds.first().copied() else {
            return Err(ProtoError::new(id, SHM_INVALID_FD, "create_pool without fd"));
        };
        fds.remove(0);
        let len = ((size as usize) + 0xfff) & !0xfff;
        let ptr = match crate::sys::mmap_shared(fd, len, PROT_READ, 0) {
            Ok(p) => p,
            Err(_) => {
                crate::sys::close(fd);
                return Err(ProtoError::new(id, SHM_INVALID_FD, "mmap of shm pool failed"));
            }
        };
        let map = Arc::new(ShmMap {
            ptr: core::sync::atomic::AtomicUsize::new(ptr as usize),
            len: core::sync::atomic::AtomicUsize::new(len),
            fd,
        });
        self.add_object(ci, new_id, Obj::ShmPool(ShmPool { map, size }))?;
        logline!("WAYLAND-POOL client={} id={} size={} mmap={}", ci, new_id, size, len);
        Ok(true)
    }

    fn req_pool(
        &mut self,
        ci: usize,
        id: u32,
        opcode: u16,
        r: &mut Reader,
        obj: &mut Obj,
    ) -> PResult<bool> {
        let Obj::ShmPool(pool) = obj else {
            return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "object type mismatch"));
        };
        match opcode {
            0 => {
                let new_id = r.u32()?;
                let offset = r.u32()? as u64;
                let width = r.i32()?;
                let height = r.i32()?;
                let stride = r.i32()?;
                let format = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "create_buffer trailing data"));
                }
                if width <= 0 || height <= 0 || width > MAX_BUFFER_DIM || height > MAX_BUFFER_DIM {
                    return Err(ProtoError::new(id, SHM_INVALID_STRIDE, "buffer dimensions out of range"));
                }
                if stride <= 0 || stride % 4 != 0 || stride < width.saturating_mul(4) {
                    return Err(ProtoError::new(id, SHM_INVALID_STRIDE, "stride smaller than width*4 or unaligned"));
                }
                if format != WL_SHM_FORMAT_ARGB8888 && format != WL_SHM_FORMAT_XRGB8888 {
                    return Err(ProtoError::new(id, SHM_INVALID_FORMAT, "unsupported shm format"));
                }
                if offset % 4 != 0 {
                    return Err(ProtoError::new(id, SHM_INVALID_STRIDE, "offset is not 4-byte aligned"));
                }
                let row = stride as u64;
                let need = match row
                    .checked_mul(height as u64)
                    .and_then(|v| v.checked_add(offset))
                {
                    Some(v) => v,
                    None => return Err(ProtoError::new(id, SHM_INVALID_FD, "buffer size overflow")),
                };
                if need > pool.size || need > pool.map.len() as u64 {
                    return Err(ProtoError::new(id, SHM_INVALID_FD, "buffer exceeds shm pool"));
                }
                self.add_object(
                    ci,
                    new_id,
                    Obj::Buffer(Buffer {
                        map: pool.map.clone(),
                        offset,
                        width,
                        height,
                        stride,
                        format,
                    }),
                )?;
                logline!(
                    "WAYLAND-BUFFER client={} id={} pool={} offset={} {}x{} stride={} format={}",
                    ci,
                    new_id,
                    id,
                    offset,
                    width,
                    height,
                    stride,
                    format
                );
                Ok(true)
            }
            1 => Ok(false),
            2 => {
                let size = r.u32()? as u64;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "resize trailing data"));
                }
                if size == 0 || size > MAX_SHM as u64 {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "pool resize out of range"));
                }
                if size > pool.map.len() as u64
                    && !unsafe { pool.map.resize(size as usize) }
                {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "pool resize remap failed"));
                }
                pool.size = size;
                Ok(true)
            }
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown wl_shm_pool request")),
        }
    }

    fn req_buffer(&mut self, ci: usize, id: u32, opcode: u16, r: &mut Reader) -> PResult<bool> {
        if opcode != 0 {
            return Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown wl_buffer request"));
        }
        if !r.done() {
            return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "buffer destroy trailing data"));
        }
        self.drop_buffer_references(ci, id);
        Ok(false)
    }

    fn drop_buffer_references(&mut self, ci: usize, buffer: u32) {
        let mut redraw = false;
        let Some(client) = self.clients.get_mut(ci).and_then(|c| c.as_mut()) else {
            return;
        };
        for (_, obj) in client.objects.iter_mut() {
            if let Obj::Surface(s) = obj {
                if s.buffer == Some(buffer) {
                    s.buffer = None;
                    if s.mapped {
                        s.mapped = false;
                        redraw = true;
                    }
                }
            }
        }
        if redraw {
            self.redraw();
        }
    }

    // ---- wl_seat / pointer / keyboard -----------------------------------
    fn req_seat(
        &mut self,
        ci: usize,
        id: u32,
        opcode: u16,
        r: &mut Reader,
        obj: &mut Obj,
    ) -> PResult<bool> {
        let Obj::Seat { version } = *obj else {
            return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "object type mismatch"));
        };
        match opcode {
            0 | 1 => {
                let new_id = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "get device trailing data"));
                }
                if opcode == 0 {
                    self.add_object(ci, new_id, Obj::Pointer { version })?;
                    if let Some(client) = self.clients.get_mut(ci).and_then(|c| c.as_mut()) {
                        client.pointer = Some(new_id);
                    }
                } else {
                    self.add_object(ci, new_id, Obj::Keyboard)?;
                    if let Some(client) = self.clients.get_mut(ci).and_then(|c| c.as_mut()) {
                        client.keyboard = Some(new_id);
                    }
                    self.send_keymap(ci, new_id, version);
                }
                Ok(true)
            }
            2 => {
                let new_id = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "get_touch trailing data"));
                }
                self.add_object(ci, new_id, Obj::Touch)?;
                Ok(true)
            }
            3 => Ok(false),
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown wl_seat request")),
        }
    }

    fn send_keymap(&mut self, ci: usize, kb: u32, version: u32) {
        let mut w = Writer::new(kb, 0); // wl_keyboard.keymap
        w.u32(if self.keymap_size > 0 { 1 } else { 0 }); // XKB_V1 / NO_KEYMAP
        w.u32(self.keymap_size);
        if self.keymap_fd >= 0 {
            self.emit_fds(ci, &mut w, &[self.keymap_fd]);
        } else {
            // A client that requires an ancillary fd will treat this as a
            // protocol error; /dev/null is normally always present.
            self.emit(ci, &mut w);
        }
        logline!(
            "WAYLAND-KEYMAP client={} format={} size={} fd={}",
            ci,
            if self.keymap_size > 0 { 1 } else { 0 },
            self.keymap_size,
            self.keymap_fd
        );
        if version >= 4 {
            let mut r = Writer::new(kb, 5); // wl_keyboard.repeat_info
            r.i32(25).i32(250);
            self.emit(ci, &mut r);
        }
        let serial = self.next_serial();
        let mut m = Writer::new(kb, 4); // wl_keyboard.modifiers
        m.u32(serial).u32(0).u32(0).u32(0).u32(0);
        self.emit(ci, &mut m);
    }

    fn req_pointer(&mut self, ci: usize, id: u32, opcode: u16, r: &mut Reader) -> PResult<bool> {
        match opcode {
            0 => {
                let _serial = r.u32()?;
                let surface = r.u32()?;
                let _hx = r.i32()?;
                let _hy = r.i32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "set_cursor trailing data"));
                }
                if surface != 0 && !self.object_exists(ci, surface) {
                    return Err(ProtoError::new(id, DISPLAY_INVALID_OBJECT, "cursor surface unknown"));
                }
                // No cursor plane in M1; the request is accepted and ignored.
                Ok(true)
            }
            1 => Ok(false),
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown wl_pointer request")),
        }
    }

    fn req_keyboard(&mut self, ci: usize, id: u32, opcode: u16, r: &mut Reader) -> PResult<bool> {
        match opcode {
            0 => {
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "keyboard release trailing data"));
                }
                if let Some(client) = self.clients.get_mut(ci).and_then(|c| c.as_mut()) {
                    if client.keyboard == Some(id) {
                        client.keyboard = None;
                    }
                }
                Ok(false)
            }
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown wl_keyboard request")),
        }
    }

    fn req_touch(&mut self, _ci: usize, id: u32, opcode: u16, r: &mut Reader) -> PResult<bool> {
        // wl_touch is advertised indirectly through seat v5, but this build
        // has no touch device.  Clients may bind it and release it; no events
        // are ever sent.
        if opcode == 0 && r.done() {
            Ok(false)
        } else {
            Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "wl_touch is not implemented"))
        }
    }

    fn req_output(&mut self, _ci: usize, id: u32, opcode: u16, r: &mut Reader) -> PResult<bool> {
        if opcode != 0 {
            return Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown wl_output request"));
        }
        if !r.done() {
            return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "output release trailing data"));
        }
        Ok(false)
    }

    // ---- xdg_wm_base -----------------------------------------------------
    fn req_xdg_wm_base(&mut self, ci: usize, id: u32, opcode: u16, r: &mut Reader) -> PResult<bool> {
        match opcode {
            0 => Ok(false),
            1 => {
                let new_id = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "create_positioner trailing data"));
                }
                self.add_object(ci, new_id, Obj::XdgPositioner)?;
                Ok(true)
            }
            2 => {
                let new_id = r.u32()?;
                let surface = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "get_xdg_surface trailing data"));
                }
                let role_free = matches!(
                    self.clients.get(ci).and_then(|c| c.as_ref()).and_then(|c| c.objects.get(&surface)),
                    Some(Obj::Surface(s))
                        if s.xdg_surface.is_none() && s.subsurface.is_none() && !s.dnd_icon
                );
                if !role_free {
                    return Err(ProtoError::new(id, DISPLAY_INVALID_OBJECT, "xdg_surface without a role-free wl_surface"));
                }
                self.add_object(
                    ci,
                    new_id,
                    Obj::XdgSurface(XdgSurface {
                        surface,
                        toplevel: None,
                        configure_serial: 0,
                        pending_serials: Vec::new(),
                        configured: false,
                        acked: false,
                    }),
                )?;
                if let Some(Obj::Surface(s)) = self
                    .clients
                    .get_mut(ci)
                    .and_then(|c| c.as_mut())
                    .and_then(|c| c.objects.get_mut(&surface))
                {
                    s.xdg_surface = Some(new_id);
                }
                Ok(true)
            }
            3 => {
                let _serial = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "pong trailing data"));
                }
                Ok(true)
            }
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown xdg_wm_base request")),
        }
    }

    fn req_xdg_surface(
        &mut self,
        ci: usize,
        id: u32,
        opcode: u16,
        r: &mut Reader,
        obj: &mut Obj,
    ) -> PResult<bool> {
        let Obj::XdgSurface(xs) = obj else {
            return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "object type mismatch"));
        };
        match opcode {
            0 => {
                if let Some(Obj::Surface(s)) = self
                    .clients
                    .get_mut(ci)
                    .and_then(|c| c.as_mut())
                    .and_then(|c| c.objects.get_mut(&xs.surface))
                {
                    s.xdg_surface = None;
                    s.toplevel = None;
                }
                Ok(false)
            }
            1 => {
                if xs.toplevel.is_some() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "xdg_surface already has a role"));
                }
                let surface_role_free = matches!(
                    self.clients
                        .get(ci)
                        .and_then(|c| c.as_ref())
                        .and_then(|c| c.objects.get(&xs.surface)),
                    Some(Obj::Surface(s)) if s.subsurface.is_none() && !s.dnd_icon
                );
                if !surface_role_free {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "wl_surface already has a role"));
                }
                let new_id = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "get_toplevel trailing data"));
                }
                let index = self.map_count;
                self.map_count = self.map_count.wrapping_add(1);
                // Desktop M1 placement policy: reserve the top 48 logical
                // pixels for a shell panel and cascade toplevels below it.
                // xdg-shell has no client-positioned toplevels; interactive
                // movement is the standard xdg_toplevel.move grab.
                let (px, py) = (16 + (index % 4) as i32 * 32, 48 + (index % 4) as i32 * 32);
                xs.toplevel = Some(new_id);
                self.add_object(
                    ci,
                    new_id,
                    Obj::XdgToplevel(XdgToplevel {
                        surface: xs.surface,
                        title: String::new(),
                        app_id: String::new(),
                        maximized: false,
                        fullscreen: false,
                    }),
                )?;
                if let Some(Obj::Surface(s)) = self
                    .clients
                    .get_mut(ci)
                    .and_then(|c| c.as_mut())
                    .and_then(|c| c.objects.get_mut(&xs.surface))
                {
                    s.toplevel = Some(new_id);
                    s.pos_x = px;
                    s.pos_y = py;
                }
                logline!("WAYLAND-TOPLEVEL client={} id={} surface={} x={} y={}", ci, new_id, xs.surface, px, py);
                Ok(true)
            }
            2 => Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "xdg popups are not implemented")),
            3 => {
                let _x = r.i32()?;
                let _y = r.i32()?;
                let _w = r.i32()?;
                let _h = r.i32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "window geometry trailing data"));
                }
                Ok(true)
            }
            4 => {
                let serial = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "ack_configure trailing data"));
                }
                if serial == 0 {
                    return Err(ProtoError::new(id, XDG_INVALID_SERIAL, "ack_configure serial 0"));
                }
                if let Some(pos) = xs.pending_serials.iter().position(|s| *s == serial) {
                    xs.pending_serials.remove(pos);
                } else if serial != xs.configure_serial {
                    return Err(ProtoError::new(id, XDG_INVALID_SERIAL, "ack_configure serial mismatch"));
                }
                xs.acked = true;
                logline!("WAYLAND-ACK client={} xdg={} serial={}", ci, id, serial);
                Ok(true)
            }
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown xdg_surface request")),
        }
    }

    fn req_xdg_toplevel(
        &mut self,
        ci: usize,
        id: u32,
        opcode: u16,
        r: &mut Reader,
        obj: &mut Obj,
    ) -> PResult<bool> {
        let Obj::XdgToplevel(top) = obj else {
            return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "object type mismatch"));
        };
        match opcode {
            0 => {
                if let Some(Obj::Surface(s)) = self
                    .clients
                    .get_mut(ci)
                    .and_then(|c| c.as_mut())
                    .and_then(|c| c.objects.get_mut(&top.surface))
                {
                    s.toplevel = None;
                }
                if let Some(client) = self.clients.get_mut(ci).and_then(|c| c.as_mut()) {
                    for (_, o) in client.objects.iter_mut() {
                        if let Obj::XdgSurface(xs) = o {
                            if xs.toplevel == Some(id) {
                                xs.toplevel = None;
                            }
                        }
                    }
                }
                Ok(false)
            }
            1 => {
                let _parent = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "set_parent trailing data"));
                }
                Ok(true)
            }
            2 => {
                let title = r.string(id)?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "set_title trailing data"));
                }
                top.title = title;
                logline!("WAYLAND-TITLE client={} id={} title=\"{}\"", ci, id, top.title);
                Ok(true)
            }
            3 => {
                let app_id = r.string(id)?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "set_app_id trailing data"));
                }
                top.app_id = app_id;
                logline!("WAYLAND-APPID client={} id={} app_id=\"{}\"", ci, id, top.app_id);
                Ok(true)
            }
            4 => {
                let _seat = r.u32()?;
                let _serial = r.u32()?;
                let _x = r.i32()?;
                let _y = r.i32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "show_window_menu trailing data"));
                }
                Ok(true)
            }
            5 => {
                let _seat = r.u32()?;
                let _serial = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "move trailing data"));
                }
                // Minimal interactive move grab: the press that triggered the
                // request must still be down on this toplevel.  The surface
                // follows the pointer until the left button is released.
                let Some(f) = self.pointer.focus else {
                    logline!("WAYLAND-GRAB-MOVE client={} toplevel={} rejected=no-focus", ci, id);
                    return Ok(true);
                };
                if !self.pointer.button_down {
                    logline!("WAYLAND-GRAB-MOVE client={} toplevel={} rejected=no-button", ci, id);
                    return Ok(true);
                }
                let Some(Obj::Surface(s)) = self
                    .clients
                    .get(ci)
                    .and_then(|c| c.as_ref())
                    .and_then(|c| c.objects.get(&top.surface))
                else {
                    return Ok(true);
                };
                if s.toplevel != Some(id) {
                    logline!("WAYLAND-GRAB-MOVE client={} toplevel={} rejected=role", ci, id);
                    return Ok(true);
                }
                let (sx, sy) = (s.pos_x, s.pos_y);
                if (f.client, f.surface) != (ci, top.surface) {
                    logline!("WAYLAND-GRAB-MOVE client={} toplevel={} rejected=pointer", ci, id);
                    return Ok(true);
                }
                self.pointer.grab = Some(MoveGrab {
                    client: ci,
                    surface: top.surface,
                    dx: self.pointer.x - sx,
                    dy: self.pointer.y - sy,
                });
                logline!(
                    "WAYLAND-GRAB-MOVE client={} toplevel={} surface={} anchor={},{} offset={},{}",
                    ci,
                    id,
                    top.surface,
                    sx,
                    sy,
                    self.pointer.x - sx,
                    self.pointer.y - sy
                );
                Ok(true)
            }
            6 => {
                let _seat = r.u32()?;
                let _serial = r.u32()?;
                let _edges = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "resize trailing data"));
                }
                Ok(true)
            }
            7 | 8 => {
                let _w = r.i32()?;
                let _h = r.i32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "size hint trailing data"));
                }
                Ok(true)
            }
            9 | 10 | 11 | 12 => {
                if opcode == 11 {
                    let _output = r.u32()?;
                }
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "state request trailing data"));
                }
                match opcode {
                    9 => {
                        if !top.maximized {
                            self.save_and_place(top.surface, 0, 0);
                        }
                        top.maximized = true;
                    }
                    10 => {
                        if top.maximized && !top.fullscreen {
                            self.restore_position(top.surface);
                        }
                        top.maximized = false;
                    }
                    11 => {
                        if !top.fullscreen {
                            self.save_and_place(top.surface, 0, 0);
                        }
                        top.fullscreen = true;
                    }
                    12 => {
                        if top.fullscreen && !top.maximized {
                            self.restore_position(top.surface);
                        }
                        top.fullscreen = false;
                    }
                    _ => {}
                }
                let (w, h, states) = if top.fullscreen || top.maximized {
                    let mut st = Vec::new();
                    if top.maximized {
                        st.push(XDG_STATE_MAXIMIZED);
                    }
                    if top.fullscreen {
                        st.push(XDG_STATE_FULLSCREEN);
                    }
                    (self.width, self.height, st)
                } else {
                    (0, 0, Vec::new())
                };
                self.send_configure_for_toplevel(ci, id, w, h, &states);
                self.redraw();
                Ok(true)
            }
            13 => {
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "set_minimized trailing data"));
                }
                Ok(true)
            }
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown xdg_toplevel request")),
        }
    }

    fn req_xdg_positioner(&mut self, _ci: usize, id: u32, opcode: u16, r: &mut Reader) -> PResult<bool> {
        match opcode {
            0 => return Ok(false),
            1 => {
                let _w = r.i32()?;
                let _h = r.i32()?;
            }
            2 => {
                let _x = r.i32()?;
                let _y = r.i32()?;
                let _w = r.i32()?;
                let _h = r.i32()?;
            }
            3 | 4 | 5 => {
                let _v = r.u32()?;
            }
            6 => {
                let _x = r.i32()?;
                let _y = r.i32()?;
            }
            7 => {}
            8 => {
                let _w = r.i32()?;
                let _h = r.i32()?;
            }
            9 => {
                let _serial = r.u32()?;
            }
            _ => {
                return Err(ProtoError::new(
                    id,
                    DISPLAY_INVALID_METHOD,
                    "unknown xdg_positioner request",
                ))
            }
        }
        if !r.done() {
            return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "positioner trailing data"));
        }
        Ok(true)
    }

    fn send_configure_for_toplevel(
        &mut self,
        ci: usize,
        toplevel: u32,
        width: i32,
        height: i32,
        states: &[u32],
    ) {
        let mut xdg_id = None;
        if let Some(client) = self.clients.get(ci).and_then(|c| c.as_ref()) {
            for (oid, obj) in client.objects.iter() {
                if let Obj::XdgSurface(xs) = obj {
                    if xs.toplevel == Some(toplevel) {
                        xdg_id = Some(*oid);
                        break;
                    }
                }
            }
        }
        let Some(xdg_id) = xdg_id else { return };
        let serial = self.next_serial();
        let mut w = Writer::new(toplevel, 0); // xdg_toplevel.configure
        w.i32(width).i32(height);
        let mut bytes = Vec::new();
        for s in states {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        w.array(&bytes);
        self.emit(ci, &mut w);
        let mut x = Writer::new(xdg_id, 0); // xdg_surface.configure
        x.u32(serial);
        self.emit(ci, &mut x);
        if let Some(Obj::XdgSurface(xs)) = self
            .clients
            .get_mut(ci)
            .and_then(|c| c.as_mut())
            .and_then(|c| c.objects.get_mut(&xdg_id))
        {
            xs.configure_serial = serial;
            if xs.pending_serials.len() >= 8 {
                xs.pending_serials.remove(0);
            }
            xs.pending_serials.push(serial);
            xs.configured = true;
            xs.acked = false;
        }
        logline!(
            "WAYLAND-CONFIGURE client={} toplevel={} xdg={} serial={} {}x{} states={:?}",
            ci,
            toplevel,
            xdg_id,
            serial,
            width,
            height,
            states
        );
    }

    fn maybe_configure_surface(&mut self, ci: usize, surface: u32) {
        let mut xdg = None;
        if let Some(client) = self.clients.get(ci).and_then(|c| c.as_ref()) {
            if let Some(Obj::Surface(s)) = client.objects.get(&surface) {
                xdg = s.xdg_surface;
            }
        }
        let Some(xdg_id) = xdg else { return };
        let (configured, toplevel) = match self
            .clients
            .get(ci)
            .and_then(|c| c.as_ref())
            .and_then(|c| c.objects.get(&xdg_id))
        {
            Some(Obj::XdgSurface(xs)) => (xs.configured, xs.toplevel),
            _ => return,
        };
        if configured {
            return;
        }
        let Some(top_id) = toplevel else { return };
        let mut states = Vec::new();
        if let Some(Obj::XdgToplevel(t)) = self
            .clients
            .get(ci)
            .and_then(|c| c.as_ref())
            .and_then(|c| c.objects.get(&top_id))
        {
            if t.maximized {
                states.push(XDG_STATE_MAXIMIZED);
            }
            if t.fullscreen {
                states.push(XDG_STATE_FULLSCREEN);
            }
        }
        let (w, h) = if states.is_empty() {
            (0, 0)
        } else {
            (self.width, self.height)
        };
        self.send_configure_for_toplevel(ci, top_id, w, h, &states);
    }

    // ---- commit / presentation ------------------------------------------
    pub fn process_commits(&mut self) {
        let pending = core::mem::take(&mut self.pending_commits);
        for (ci, sid) in pending {
            self.commit_surface(ci, sid);
        }
    }

    fn commit_surface(&mut self, ci: usize, sid: u32) {
        let surface = match self
            .clients
            .get(ci)
            .and_then(|c| c.as_ref())
            .and_then(|c| c.objects.get(&sid))
        {
            Some(Obj::Surface(s)) => s.clone(),
            _ => return,
        };
        let Some(buffer_id) = surface.buffer else {
            let was_mapped = surface.mapped;
            if let Some(Obj::Surface(s)) = self
                .clients
                .get_mut(ci)
                .and_then(|c| c.as_mut())
                .and_then(|c| c.objects.get_mut(&sid))
            {
                s.mapped = false;
            }
            if was_mapped {
                // An unmap (attach NULL + commit, or a closed menu layer)
                // must remove the old pixels immediately.
                self.redraw();
            }
            if surface.xdg_surface.is_some() {
                self.maybe_configure_surface(ci, sid);
            }
            self.apply_pending_subsurface_state(ci, sid, 0);
            return;
        };
        let Some(buf) = self.buffer_meta(ci, buffer_id) else {
            return;
        };
        let abs = match surface.subsurface.as_ref() {
            Some(sub) => self
                .surface_abs_origin(ci, sub.parent)
                .map(|(px, py)| (px.saturating_add(sub.x), py.saturating_add(sub.y)))
                .unwrap_or((surface.pos_x, surface.pos_y)),
            None => (surface.pos_x, surface.pos_y),
        };
        let scale = surface.scale.max(1);
        let new_width = (buf.width / scale).max(1);
        let new_height = (buf.height / scale).max(1);
        let was_mapped = surface.mapped;
        // z is stable across ordinary commits: a clock tick or panel redraw
        // must not raise a surface above application windows.  New maps and
        // explicit click-to-raise assign a fresh z.
        let z = if was_mapped {
            surface.z
        } else {
            let z = self.next_z;
            self.next_z = self.next_z.wrapping_add(1);
            z
        };
        let callbacks = if let Some(Obj::Surface(s)) = self
            .clients
            .get_mut(ci)
            .and_then(|c| c.as_mut())
            .and_then(|c| c.objects.get_mut(&sid))
        {
            s.width = new_width;
            s.height = new_height;
            s.mapped = true;
            s.z = z;
            s.damaged = false;
            core::mem::take(&mut s.frame_callbacks)
        } else {
            return;
        };
        if surface.xdg_surface.is_some() {
            self.maybe_configure_surface(ci, sid);
        }
        if !was_mapped && surface.toplevel.is_some() {
            // A newly mapped toplevel receives keyboard focus.  The shell
            // uses wl_keyboard.enter for its active-window highlight.
            self.set_keyboard_focus(Focus { client: ci, surface: sid });
        }
        self.redraw();
        let serial = self.next_serial();
        let mut rel = Writer::new(buffer_id, 0); // wl_buffer.release
        self.emit(ci, &mut rel);
        logline!(
            "WAYLAND-COMMIT client={} surface={} buffer={} {}x{} attach={},{} pos={},{} z={} serial={}",
            ci,
            sid,
            buffer_id,
            new_width,
            new_height,
            surface.attach_x,
            surface.attach_y,
            abs.0,
            abs.1,
            z,
            serial
        );
        if !was_mapped {
            logline!(
                "WAYLAND-MAP client={} surface={} x={} y={} w={} h={} scale={}",
                ci,
                sid,
                abs.0.saturating_add(surface.attach_x),
                abs.1.saturating_add(surface.attach_y),
                new_width,
                new_height,
                scale
            );
        }
        for cb in callbacks {
            let mut done = Writer::new(cb, 0); // wl_callback.done
            done.u32(serial);
            self.emit(ci, &mut done);
            let mut del = Writer::new(1, 1); // wl_display.delete_id
            del.u32(cb);
            self.emit(ci, &mut del);
            if let Some(client) = self.clients.get_mut(ci).and_then(|c| c.as_mut()) {
                client.objects.remove(&cb);
            }
        }
        logline!("WAYLAND-RELEASE client={} buffer={} serial={}", ci, buffer_id, serial);
        self.apply_pending_subsurface_state(ci, sid, 0);
    }

    fn redraw(&mut self) {
        // Build the composite list in bottom-to-top compound-window order
        // before borrowing the scanout buffer.
        let order = self.render_order();
        let mut items = Vec::new();
        for (ci, sid) in order {
            let Some(Obj::Surface(s)) = self
                .clients
                .get(ci)
                .and_then(|c| c.as_ref())
                .and_then(|c| c.objects.get(&sid))
            else {
                continue;
            };
            if !s.mapped {
                continue;
            }
            let Some(bid) = s.buffer else { continue };
            let Some(buf) = self
                .clients
                .get(ci)
                .and_then(|c| c.as_ref())
                .and_then(|c| c.objects.get(&bid))
                .and_then(|o| match o {
                    Obj::Buffer(b) => Some(b.clone()),
                    _ => None,
                })
            else {
                continue;
            };
            let Some((ax, ay)) = self.surface_abs_origin(ci, sid) else {
                continue;
            };
            items.push(DrawItem {
                base: buf.map.ptr() as usize,
                len: buf.map.len(),
                offset: buf.offset as usize,
                width: buf.width,
                height: buf.height,
                stride: buf.stride,
                format: buf.format,
                scale: s.scale.max(1),
                x: ax.saturating_add(s.attach_x),
                y: ay.saturating_add(s.attach_y),
                z: s.z,
            });
        }
        let Some(kms) = self.kms.as_mut() else {
            if !self.headless_reported {
                self.headless_reported = true;
                logline!("WAYLAND-HEADLESS-COMMIT scanout=absent");
            }
            return;
        };
        let width = self.width;
        let height = self.height;
        let pitch = kms.pitch as usize;
        let pixels = kms.pixels();
        // Opaque desktop background.
        for y in 0..height as usize {
            let row = (y * pitch) as usize;
            if row + width as usize * 4 > pixels.len() {
                break;
            }
            let out = &mut pixels[row..row + width as usize * 4];
            for (x, px) in out.chunks_exact_mut(4).enumerate() {
                let c = if y < 20 {
                    0x0038_5068u32
                } else if ((x / 32) + (y / 32)) & 1 == 0 {
                    0x0018_2028
                } else {
                    0x0020_2830
                };
                px.copy_from_slice(&c.to_le_bytes());
            }
        }
        for d in items {
            Self::draw_item(pixels, pitch, width, height, &d);
        }
        if !self.drm_presented {
            self.drm_presented = true;
            logline!("WAYLAND-PRESENT mode=dirtyfb {}x{}", width, height);
        }
        if let Err(e) = kms.dirty() {
            logline!("WAYLAND-PRESENT-ERROR {}", e);
        }
    }

    fn draw_item(pixels: &mut [u8], pitch: usize, width: i32, height: i32, d: &DrawItem) {
        if d.width <= 0 || d.height <= 0 || d.stride <= 0 || d.scale <= 0 {
            return;
        }
        let src_stride = d.stride as usize;
        let src_row = d.width as usize * 4;
        if src_stride < src_row {
            return;
        }
        let last = match (d.height as usize - 1)
            .checked_mul(src_stride)
            .and_then(|v| v.checked_add(src_row))
            .and_then(|v| v.checked_add(d.offset))
        {
            Some(v) => v,
            None => return,
        };
        if last > d.len {
            return;
        }
        let dest_w = (d.width / d.scale).max(1);
        let dest_h = (d.height / d.scale).max(1);
        for dy in 0..dest_h {
            let gy = d.y + dy;
            if gy < 0 || gy >= height {
                continue;
            }
            let sy = (dy * d.scale) as usize;
            let srow = d.base + d.offset + sy * src_stride;
            let drow = (gy as usize) * pitch;
            if drow + width as usize * 4 > pixels.len() {
                continue;
            }
            for dx in 0..dest_w {
                let gx = d.x + dx;
                if gx < 0 || gx >= width {
                    continue;
                }
                let sx = (dx * d.scale) as usize;
                let so = srow + sx * 4;
                if so + 4 > d.base + d.len {
                    continue;
                }
                let src = unsafe { *(so as *const u32) };
                let dst_off = drow + (gx as usize) * 4;
                let dst = unsafe { *(pixels.as_ptr().add(dst_off) as *const u32) };
                let out = if d.format == FORMAT_XRGB8888 {
                    src & 0x00ff_ffff
                } else {
                    let a = (src >> 24) & 0xff;
                    if a == 0 {
                        dst
                    } else if a == 255 {
                        src & 0x00ff_ffff
                    } else {
                        let blend = |s: u32, d: u32| {
                            ((s * a + d * (255 - a)) / 255) & 0xff
                        };
                        let r = blend((src >> 16) & 0xff, (dst >> 16) & 0xff);
                        let g = blend((src >> 8) & 0xff, (dst >> 8) & 0xff);
                        let b = blend(src & 0xff, dst & 0xff);
                        (r << 16) | (g << 8) | b
                    }
                };
                pixels[dst_off..dst_off + 4].copy_from_slice(&out.to_le_bytes());
            }
        }
    }

    // ---- input ----------------------------------------------------------
    pub fn poll_inputs(&mut self) {
        for i in 0..self.inputs.len() {
            let mut events = [InputEvent::default(); 32];
            let plen = events.len();
            let n = self.inputs[i].read_events(&mut events, plen);
            for ev in events.iter().take(n) {
                self.handle_input(i, *ev);
            }
        }
        self.flush_pointer();
    }

    fn handle_input(&mut self, index: usize, ev: InputEvent) {
        let kind = self.inputs[index].kind;
        match ev.type_ {
            EV_SYN => {
                if ev.code == SYN_REPORT {
                    self.flush_pointer();
                }
            }
            EV_ABS if kind == DeviceKind::AbsolutePointer => {
                if ev.code == ABS_X || ev.code == ABS_Y {
                    let (nx, ny) = {
                        let d = &self.inputs[index];
                        d.map_abs(
                            if ev.code == ABS_X { ev.value } else { self.pointer.abs_x },
                            if ev.code == ABS_Y { ev.value } else { self.pointer.abs_y },
                            self.width,
                            self.height,
                        )
                    };
                    if ev.code == ABS_X {
                        self.pointer.abs_x = ev.value;
                    } else {
                        self.pointer.abs_y = ev.value;
                    }
                    self.pointer.x = nx;
                    self.pointer.y = ny;
                    self.pointer.dirty = true;
                }
            }
            EV_REL if kind != DeviceKind::Keyboard => {
                match ev.code {
                    REL_X => self.pointer.rel_dx = self.pointer.rel_dx.saturating_add(ev.value),
                    REL_Y => self.pointer.rel_dy = self.pointer.rel_dy.saturating_add(ev.value),
                    REL_WHEEL => self.pointer.wheel = self.pointer.wheel.saturating_add(ev.value),
                    input::REL_HWHEEL => {
                        self.pointer.wheel_h = self.pointer.wheel_h.saturating_add(ev.value)
                    }
                    _ => {}
                }
                if ev.code == REL_X || ev.code == REL_Y {
                    self.pointer.dirty = true;
                }
            }
            EV_KEY => {
                if kind == DeviceKind::Keyboard {
                    self.keyboard_event(ev.code, ev.value);
                } else if is_button(ev.code) {
                    self.pointer.buttons.push((ev.code, ev.value == 1 || ev.value == 2));
                }
            }
            _ => {}
        }
    }

    fn flush_pointer(&mut self) {
        let have_buttons = !self.pointer.buttons.is_empty();
        let have_wheel = self.pointer.wheel != 0 || self.pointer.wheel_h != 0;
        if !self.pointer.dirty && !have_buttons && !have_wheel {
            return;
        }
        if self.pointer.dirty {
            self.pointer.dirty = false;
            let dx = core::mem::take(&mut self.pointer.rel_dx);
            let dy = core::mem::take(&mut self.pointer.rel_dy);
            if dx != 0 || dy != 0 {
                self.pointer.x = (self.pointer.x + dx).clamp(0, self.width - 1);
                self.pointer.y = (self.pointer.y + dy).clamp(0, self.height - 1);
            }
            self.pointer_motion();
        }
        for (button, pressed) in core::mem::take(&mut self.pointer.buttons) {
            self.pointer_button(button, pressed);
        }
        let wheel = core::mem::take(&mut self.pointer.wheel);
        if wheel != 0 {
            self.pointer_axis(0, -wheel);
        }
        let wheel_h = core::mem::take(&mut self.pointer.wheel_h);
        if wheel_h != 0 {
            self.pointer_axis(1, wheel_h);
        }
    }

    fn hit_test(&self, x: i32, y: i32) -> Option<Focus> {
        for (ci, sid) in self.render_order().into_iter().rev() {
            let Some(client) = self.clients.get(ci).and_then(|c| c.as_ref()) else {
                continue;
            };
            let Some(Obj::Surface(s)) = client.objects.get(&sid) else {
                continue;
            };
            if !s.mapped || s.dnd_icon {
                continue;
            }
            let Some((ax, ay)) = self.surface_abs_origin(ci, sid) else {
                continue;
            };
            let lx = x - ax.saturating_add(s.attach_x);
            let ly = y - ay.saturating_add(s.attach_y);
            if lx < 0 || ly < 0 || lx >= s.width || ly >= s.height {
                continue;
            }
            let mut allowed = true;
            if let Some(rid) = s.input_region {
                allowed = match client.objects.get(&rid) {
                    Some(Obj::Region(r)) => r.contains(lx, ly),
                    _ => true,
                };
            }
            if !allowed {
                continue;
            }
            return Some(Focus { client: ci, surface: sid });
        }
        None
    }

    fn pointer_motion(&mut self) {
        let x = self.pointer.x;
        let y = self.pointer.y;
        if let Some(g) = self.pointer.grab {
            // Interactive move: the grabbed toplevel follows the pointer and
            // keeps pointer focus until the button is released.
            let nx = (x - g.dx).clamp(0, (self.width - 64).max(0));
            let ny = (y - g.dy).clamp(0, (self.height - 32).max(0));
            self.set_surface_pos(g.client, g.surface, nx, ny);
            self.pointer.focus = Some(Focus { client: g.client, surface: g.surface });
            let (lx, ly) = self.surface_local(g.client, g.surface, x, y).unwrap_or((x, y));
            if let Some(p) = self.pointer_id(g.client) {
                let time = self.now_ms();
                let mut w = Writer::new(p, 2); // wl_pointer.motion
                w.u32(time)
                    .fixed(crate::wire::fixed_from_int(lx))
                    .fixed(crate::wire::fixed_from_int(ly));
                self.emit(g.client, &mut w);
                self.pointer_frame(g.client, p);
            }
            return;
        }
        if self.dnd.is_some() {
            self.dnd_update_target();
        }
        let hit = self.hit_test(x, y);
        let old = self.pointer.focus;
        if old.map(|f| (f.client, f.surface)) != hit.map(|f| (f.client, f.surface)) {
            if let Some(f) = old {
                if let Some((sx, sy, sw, sh)) = self.surface_rect(f.client, f.surface) {
                    let _ = (sx, sy, sw, sh);
                    let sid = f.surface;
                    let serial = self.next_serial();
                    if let Some(p) = self.pointer_id(f.client) {
                        let mut w = Writer::new(p, 1); // wl_pointer.leave
                        w.u32(serial).u32(sid);
                        self.emit(f.client, &mut w);
                        self.pointer_frame(f.client, p);
                    }
                }
            }
            if let Some(f) = hit {
                let serial = self.next_serial();
                let (lx, ly) = self.surface_local(f.client, f.surface, x, y).unwrap_or((x, y));
                if let Some(p) = self.pointer_id(f.client) {
                    let mut w = Writer::new(p, 0); // wl_pointer.enter
                    w.u32(serial).u32(f.surface);
                    w.fixed(crate::wire::fixed_from_int(lx));
                    w.fixed(crate::wire::fixed_from_int(ly));
                    self.emit(f.client, &mut w);
                    self.pointer_frame(f.client, p);
                }
                logline!(
                    "WAYLAND-INPUT pointer-enter client={} surface={} x={} y={}",
                    f.client,
                    f.surface,
                    lx,
                    ly
                );
            }
            self.pointer.focus = hit;
        }
        if let Some(f) = self.pointer.focus {
            let (lx, ly) = self.surface_local(f.client, f.surface, x, y).unwrap_or((x, y));
            if let Some(p) = self.pointer_id(f.client) {
                let time = self.now_ms();
                let mut w = Writer::new(p, 2); // wl_pointer.motion
                w.u32(time).fixed(crate::wire::fixed_from_int(lx)).fixed(crate::wire::fixed_from_int(ly));
                self.emit(f.client, &mut w);
                self.pointer_frame(f.client, p);
            }
        }
    }

    fn pointer_button(&mut self, button: u16, pressed: bool) {
        let serial = self.next_serial();
        let hit = self.hit_test(self.pointer.x, self.pointer.y);
        if pressed {
            if button == BTN_LEFT {
                self.pointer.button_down = true;
                self.pointer.last_serial = serial;
            }
            if let Some(f) = hit {
                // Keyboard focus belongs to the compound window's root, not a
                // subsurface child; pointer focus stays on the hit surface.
                let root = self.root_surface(f.client, f.surface);
                self.set_keyboard_focus(Focus { client: f.client, surface: root });
                // Click-to-raise is the compositor's minimal window policy;
                // only xdg toplevels are raised, so clicking the shell's
                // wallpaper/panel layers cannot hide application windows.
                self.raise_surface(f.client, f.surface);
            }
        } else if button == BTN_LEFT {
            self.pointer.button_down = false;
            self.dnd_drop();
            if let Some(g) = self.pointer.grab.take() {
                logline!(
                    "WAYLAND-GRAB-END client={} surface={} button={}",
                    g.client,
                    g.surface,
                    button
                );
            }
        }
        let focus = self.pointer.focus;
        if let Some(f) = focus {
            if let Some(p) = self.pointer_id(f.client) {
                let time = self.now_ms();
                let mut w = Writer::new(p, 3); // wl_pointer.button
                w.u32(serial).u32(time).u32(button as u32).u32(if pressed { 1 } else { 0 });
                self.emit(f.client, &mut w);
                self.pointer_frame(f.client, p);
            }
            logline!(
                "WAYLAND-INPUT button client={} button={} state={}",
                f.client,
                button,
                if pressed { 1 } else { 0 }
            );
        }
    }

    /// Raise one mapped xdg toplevel and leave role-less shell layers at their
    /// fixed z.  This is a policy decision, not a protocol extension.
    fn raise_surface(&mut self, ci: usize, sid: u32) -> bool {
        let sid = self.root_surface(ci, sid);
        let z = self.next_z;
        let raised = {
            let Some(Obj::Surface(s)) = self
                .clients
                .get_mut(ci)
                .and_then(|c| c.as_mut())
                .and_then(|c| c.objects.get_mut(&sid))
            else {
                return false;
            };
            if s.mapped && s.toplevel.is_some() {
                s.z = z;
                true
            } else {
                false
            }
        };
        if raised {
            self.next_z = self.next_z.wrapping_add(1);
            logline!("WAYLAND-RAISE client={} surface={} z={}", ci, sid, z);
            self.redraw();
        }
        raised
    }

    fn set_surface_pos(&mut self, ci: usize, sid: u32, x: i32, y: i32) {
        let moved = {
            let Some(Obj::Surface(s)) = self
                .clients
                .get_mut(ci)
                .and_then(|c| c.as_mut())
                .and_then(|c| c.objects.get_mut(&sid))
            else {
                return;
            };
            if s.pos_x == x && s.pos_y == y {
                false
            } else {
                s.pos_x = x;
                s.pos_y = y;
                true
            }
        };
        if moved {
            logline!("WAYLAND-MOVE client={} surface={} x={} y={}", ci, sid, x, y);
            self.redraw();
        }
    }

    fn save_and_place(&mut self, sid: u32, x: i32, y: i32) {
        for slot in self.clients.iter_mut() {
            let Some(client) = slot.as_mut() else { continue };
            if let Some(Obj::Surface(s)) = client.objects.get_mut(&sid) {
                if !s.saved_valid {
                    s.saved_x = s.pos_x;
                    s.saved_y = s.pos_y;
                    s.saved_valid = true;
                }
                s.pos_x = x;
                s.pos_y = y;
                return;
            }
        }
    }

    fn restore_position(&mut self, sid: u32) {
        for slot in self.clients.iter_mut() {
            let Some(client) = slot.as_mut() else { continue };
            if let Some(Obj::Surface(s)) = client.objects.get_mut(&sid) {
                if s.saved_valid {
                    s.pos_x = s.saved_x;
                    s.pos_y = s.saved_y;
                    s.saved_valid = false;
                }
                return;
            }
        }
    }

    /// Focus the highest mapped surface after the focused surface vanished.
    /// This keeps keyboard shortcuts usable with only the panel/background
    /// left, and is deterministic because z is stable between explicit raises.
    fn refocus_topmost(&mut self) {
        let mut best: Option<(u64, Focus)> = None;
        for (ci, slot) in self.clients.iter().enumerate() {
            let Some(client) = slot.as_ref() else { continue };
            for (sid, obj) in client.objects.iter() {
                let Obj::Surface(s) = obj else { continue };
                if !s.mapped || s.subsurface.is_some() {
                    continue;
                }
                if best.map(|(z, _)| s.z > z).unwrap_or(true) {
                    best = Some((s.z, Focus { client: ci, surface: *sid }));
                }
            }
        }
        if let Some((_, f)) = best {
            self.set_keyboard_focus(f);
        }
    }

    fn pointer_axis(&mut self, axis: u32, steps: i32) {
        let Some(f) = self.pointer.focus else { return };
        if let Some(p) = self.pointer_id(f.client) {
            let time = self.now_ms();
            let mut w = Writer::new(p, 4); // wl_pointer.axis
            w.u32(time).u32(axis).fixed(steps.saturating_mul(15 * 256));
            self.emit(f.client, &mut w);
            self.pointer_frame(f.client, p);
        }
    }

    fn pointer_frame(&mut self, ci: usize, pointer: u32) {
        let version = match self
            .clients
            .get(ci)
            .and_then(|c| c.as_ref())
            .and_then(|c| c.objects.get(&pointer))
        {
            Some(Obj::Pointer { version }) => *version,
            _ => 0,
        };
        if version >= 5 {
            let mut w = Writer::new(pointer, 5); // wl_pointer.frame
            self.emit(ci, &mut w);
        }
    }

    fn pointer_id(&self, ci: usize) -> Option<u32> {
        self.clients.get(ci).and_then(|c| c.as_ref()).and_then(|c| c.pointer)
    }

    fn keyboard_id(&self, ci: usize) -> Option<u32> {
        self.clients.get(ci).and_then(|c| c.as_ref()).and_then(|c| c.keyboard)
    }

    fn surface_rect(&self, ci: usize, sid: u32) -> Option<(i32, i32, i32, i32)> {
        match self
            .clients
            .get(ci)
            .and_then(|c| c.as_ref())
            .and_then(|c| c.objects.get(&sid))
        {
            Some(Obj::Surface(s)) => {
                let (ax, ay) = self.surface_abs_origin(ci, sid)?;
                Some((
                    ax.saturating_add(s.attach_x),
                    ay.saturating_add(s.attach_y),
                    s.width,
                    s.height,
                ))
            }
            _ => None,
        }
    }

    fn surface_local(&self, ci: usize, sid: u32, x: i32, y: i32) -> Option<(i32, i32)> {
        let (sx, sy, sw, sh) = self.surface_rect(ci, sid)?;
        let lx = x - sx;
        let ly = y - sy;
        if lx < 0 || ly < 0 || lx >= sw || ly >= sh {
            None
        } else {
            Some((lx, ly))
        }
    }

    fn set_keyboard_focus(&mut self, f: Focus) {
        if self
            .keyboard
            .focus
            .map(|o| (o.client, o.surface))
            == Some((f.client, f.surface))
        {
            return;
        }
        if let Some(old) = self.keyboard.focus {
            if let Some(kb) = self.keyboard_id(old.client) {
                let serial = self.next_serial();
                let mut w = Writer::new(kb, 2); // wl_keyboard.leave
                w.u32(serial).u32(old.surface);
                self.emit(old.client, &mut w);
            }
            self.invalidate_selection_for_client(old.client);
        }
        self.keyboard.focus = Some(f);
        let serial = self.next_serial();
        let mut keys = Vec::new();
        for k in self.keyboard.keys.iter() {
            keys.extend_from_slice(&(*k as u32).to_le_bytes());
        }
        // wl_data_device.selection is delivered immediately before keyboard
        // focus, as required for clipboard offers to become valid.
        self.send_selection_for_client(f.client);
        if let Some(kb) = self.keyboard_id(f.client) {
            let mut w = Writer::new(kb, 1); // wl_keyboard.enter
            w.u32(serial).u32(f.surface).array(&keys);
            self.emit(f.client, &mut w);
            let mods = self.keyboard.modifiers;
            let mut m = Writer::new(kb, 4); // wl_keyboard.modifiers
            m.u32(serial).u32(mods).u32(0).u32(0).u32(0);
            self.emit(f.client, &mut m);
        }
        logline!(
            "WAYLAND-INPUT keyboard-focus client={} surface={}",
            f.client,
            f.surface
        );
    }

    fn keyboard_event(&mut self, code: u16, value: i32) {
        let pressed = value == 1 || value == 2;
        if pressed {
            if !self.keyboard.keys.contains(&code) {
                self.keyboard.keys.push(code);
            }
        } else {
            self.keyboard.keys.retain(|k| *k != code);
        }
        let mut new_mods = 0u32;
        for k in self.keyboard.keys.iter() {
            new_mods |= modifier_bit(*k);
        }
        let mods_changed = new_mods != self.keyboard.modifiers;
        self.keyboard.modifiers = new_mods;
        if code == KEY_ESC && pressed {
            if let Some(f) = self.keyboard.focus {
                self.close_toplevel_for_surface(f.client, f.surface);
            }
        }
        let Some(f) = self.keyboard.focus else {
            return;
        };
        if let Some(kb) = self.keyboard_id(f.client) {
            let serial = self.next_serial();
            let time = self.now_ms();
            let mut w = Writer::new(kb, 3); // wl_keyboard.key
            w.u32(serial)
                .u32(time)
                .u32(code as u32)
                .u32(if pressed { 1 } else { 0 });
            self.emit(f.client, &mut w);
            if mods_changed {
                let m = self.keyboard.modifiers;
                let mut mw = Writer::new(kb, 4); // wl_keyboard.modifiers
                mw.u32(serial).u32(m).u32(0).u32(0).u32(0);
                self.emit(f.client, &mut mw);
            }
            logline!(
                "WAYLAND-INPUT key client={} code={} state={} mods={}",
                f.client,
                code,
                if pressed { 1 } else { 0 },
                self.keyboard.modifiers
            );
        }
    }

    fn close_toplevel_for_surface(&mut self, ci: usize, sid: u32) {
        let sid = self.root_surface(ci, sid);
        let Some(client) = self.clients.get(ci).and_then(|c| c.as_ref()) else {
            return;
        };
        let mut top = None;
        for (id, obj) in client.objects.iter() {
            if let Obj::XdgToplevel(t) = obj {
                if t.surface == sid {
                    top = Some(*id);
                    break;
                }
            }
        }
        if let Some(top) = top {
            let mut w = Writer::new(top, 1); // xdg_toplevel.close
            self.emit(ci, &mut w);
            logline!("WAYLAND-CLOSE client={} toplevel={} surface={}", ci, top, sid);
        }
    }

    fn now_ms(&self) -> u32 {
        crate::sys::now_ms()
    }

    pub fn poll_fds(&self) -> Vec<c_int> {
        let mut v = Vec::new();
        for c in self.clients.iter().flatten() {
            if !c.dead {
                v.push(c.fd);
            }
        }
        for d in &self.inputs {
            v.push(d.fd);
        }
        v
    }

    pub fn client_slot_for_fd(&self, fd: c_int) -> Option<usize> {
        self.clients
            .iter()
            .enumerate()
            .find(|(_, c)| c.as_ref().map(|c| c.fd == fd).unwrap_or(false))
            .map(|(i, _)| i)
    }

    pub fn read_client_fd(&mut self, ci: usize) {
        self.read_client(ci);
    }

    pub fn disconnect_fd(&mut self, ci: usize, reason: &str) {
        self.disconnect(ci, reason, None);
    }

    /// Close clients whose peer stopped accepting events.  Called once per
    /// poll iteration so a failed `sendmsg` cannot leak a slot forever.
    pub fn reap_dead(&mut self) {
        let dead: Vec<usize> = self
            .clients
            .iter()
            .enumerate()
            .filter(|(_, c)| c.as_ref().map(|c| c.dead).unwrap_or(false))
            .map(|(i, _)| i)
            .collect();
        for ci in dead {
            self.disconnect(ci, "send-failed", None);
        }
    }

    pub fn has_drm(&self) -> bool {
        self.kms.is_some()
    }

    pub fn client_count(&self) -> usize {
        self.clients.iter().filter(|c| c.is_some()).count()
    }
}

fn is_button(code: u16) -> bool {
    matches!(code, BTN_LEFT | BTN_RIGHT | BTN_MIDDLE | BTN_SIDE | BTN_EXTRA)
}

fn modifier_bit(code: u16) -> u32 {
    match code {
        input::KEY_LEFTSHIFT | input::KEY_RIGHTSHIFT => 1,
        input::KEY_LEFTCTRL | input::KEY_RIGHTCTRL => 4,
        input::KEY_LEFTALT | input::KEY_RIGHTALT => 8,
        input::KEY_LEFTMETA | input::KEY_RIGHTMETA => 64,
        _ => 0,
    }
}
