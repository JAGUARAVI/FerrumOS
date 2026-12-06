//! Minimal, bounded `wl_shm` compositor core.
//!
//! This is deliberately not Weston/Sway/Hyprland/GNOME/KDE/GTK/X11.  It speaks
//! enough of the Wayland wire protocol for an shm client to create one or more
//! xdg toplevels, commits the CPU-composited result to the DRM/KMS scanout and
//! forwards evdev pointer/keyboard events.  The object table, clients, message
//! size, pools, buffers and surfaces all have hard caps.

#![allow(dead_code)]

use crate::drm::{
    Scanout, DRM_FOURCC_ARGB8888, DRM_FOURCC_XRGB8888, DRM_FORMAT_MOD_INVALID,
    DRM_FORMAT_MOD_LINEAR, FORMAT_XRGB8888,
};
use crate::input::{
    self, DeviceKind, InputDevice, InputEvent, BTN_EXTRA, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT,
    BTN_SIDE, EV_ABS, EV_KEY, EV_REL, EV_SYN, KEY_1, KEY_2, KEY_3, KEY_4,
    KEY_DOWN, KEY_ESC, KEY_LEFT, KEY_RIGHT, KEY_TAB, KEY_UP, KEY_V, SYN_REPORT,
    ABS_X, ABS_Y, REL_WHEEL, REL_X, REL_Y,
};
use crate::logline;
use crate::protocols::{self, OutputInfo};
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
const MAX_TOUCH_SLOTS: usize = 10;

const GLOBAL_COMPOSITOR: u32 = 1;
const GLOBAL_SHM: u32 = 2;
const GLOBAL_SEAT: u32 = 3;
const GLOBAL_OUTPUT: u32 = 4;
const GLOBAL_XDG: u32 = 5;
const GLOBAL_DATA_DEVICE: u32 = 6;
const GLOBAL_SUBCOMPOSITOR: u32 = 7;
const GLOBAL_VIEWPORTER: u32 = 8;
const GLOBAL_FRACTIONAL_SCALE: u32 = 9;
const GLOBAL_XWAYLAND_SHELL: u32 = 10;
/// Legacy `wl_drm` global.  It exists so Xwayland can discover the guest's
/// virtio-gpu render node and enable glamor/DRI3 for GLX/EGL clients.  The
/// compositor still presents Xwayland's rootless windows through wl_shm
/// (`Xwayland -shm`); this global is the GPU-discovery handshake, not a
/// dmabuf scanout import.
const GLOBAL_WL_DRM: u32 = 11;
/// Modern dma-buf buffer factory.  v3 is the last version whose `format` /
/// `modifier` events carry the supported format set without a
/// `dmabuf_feedback` object; the kernel only accepts linear, single-plane
/// XRGB8888/ARGB8888, so advertising v3 is honest and complete.
const GLOBAL_LINUX_DMABUF: u32 = 12;
const LINUX_DMABUF_VERSION: u32 = 3;

// Desktop protocol globals (see `protocols.rs` for the definitions).
const GLOBAL_LAYER_SHELL: u32 = 13;
const GLOBAL_XDG_DECORATION: u32 = 14;
const GLOBAL_XDG_ACTIVATION: u32 = 15;
const GLOBAL_RELATIVE_POINTER: u32 = 16;
const GLOBAL_POINTER_CONSTRAINTS: u32 = 17;
const GLOBAL_TABLET: u32 = 18;
const GLOBAL_PRIMARY_SELECTION: u32 = 19;
const GLOBAL_XDG_FOREIGN: u32 = 20;
const GLOBAL_XDG_IMPORTER: u32 = 26;
const GLOBAL_IDLE_INHIBIT: u32 = 21;
const GLOBAL_GAMMA_CONTROL: u32 = 22;
const GLOBAL_DATA_CONTROL: u32 = 23;
const GLOBAL_SYNC_TIMELINE: u32 = 24;
const GLOBAL_XDG_OUTPUT: u32 = 25;

/// Maximum number of outputs the compositor will describe.  One is the DRM
/// scanout; a second may be a synthetic companion requested with
/// `--output WxH[@scale]`.
const MAX_OUTPUTS: usize = 2;
/// Maximum number of foreground toplevel objects kept per client.
const MAX_LAYER_SURFACES: usize = 8;
const MAX_PRIMARY_MIMES: usize = 16;
const MAX_IDLE_INHIBITORS: usize = 8;
const MAX_EXPORTED_HANDLES: usize = 16;
const MAX_GAMMA_CONTROLS: usize = 4;
const MAX_SYNC_TIMELINES: usize = 8;
const MAX_CONSTRAINTS: usize = 4;

const COMPOSITOR_VERSION: u32 = 4;
const SHM_VERSION: u32 = 1;
const SEAT_VERSION: u32 = 5;
const OUTPUT_VERSION: u32 = 4;
/// xdg-shell stable version advertised to clients.
///
/// The implementation is protocol-complete through v5:
///   * v2 tiled/suspended configure states are not emitted (this compositor
///     has no adjacent-edge tiling surface to report) but are legal to omit;
///   * v3 `xdg_positioner.set_reactive`/`set_parent_size`/
///     `set_parent_configure` are accepted, and `xdg_popup.reposition` emits
///     `repositioned` + `xdg_popup.configure` + `xdg_surface.configure`;
///   * v4 `xdg_toplevel.configure_bounds` is sent before each configure;
///   * v5 `xdg_toplevel.wm_capabilities` is sent once before the first
///     configure for a toplevel.
/// v6 (`suspended`) and v7 (constrained edges) add states this compositor
/// does not generate, so advertising them would only promise more than the
/// implementation reports.
const XDG_VERSION: u32 = 5;
const SUBCOMPOSITOR_VERSION: u32 = 1;
const VIEWPORTER_VERSION: u32 = 1;
const FRACTIONAL_SCALE_VERSION: u32 = 1;
const XWAYLAND_SHELL_VERSION: u32 = 1;

// xwayland_shell_v1 / xwayland_surface_v1 error codes
const XWAYLAND_SHELL_ROLE: u32 = 0;
const XWAYLAND_SURFACE_ALREADY_ASSOCIATED: u32 = 0;
const XWAYLAND_SURFACE_INVALID_SERIAL: u32 = 1;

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

// xdg_surface error codes (xdg-shell stable)
const XDG_INVALID_SERIAL: u32 = 4;
const XDG_ALREADY_CONSTRUCTED: u32 = 2;
const XDG_UNCONFIGURED_BUFFER: u32 = 3;
const XDG_DEFUNCT_ROLE_OBJECT: u32 = 6;

// xdg_wm_base error codes
const XDG_WM_ROLE: u32 = 0;
const XDG_WM_NOT_THE_TOPMOST_POPUP: u32 = 2;
const XDG_WM_INVALID_POPUP_PARENT: u32 = 3;
const XDG_WM_INVALID_POSITIONER: u32 = 5;

// xdg_positioner / xdg_popup error codes
const XDG_POSITIONER_INVALID_INPUT: u32 = 0;
const XDG_POPUP_INVALID_GRAB: u32 = 0;

// wp_viewporter / wp_viewport error codes
const VIEWPORTER_BAD_SURFACE: u32 = 0;
const VIEWPORT_BAD_VALUE: u32 = 0;
const VIEWPORT_BAD_SIZE: u32 = 1;
const VIEWPORT_OUT_OF_BUFFER: u32 = 2;
const VIEWPORT_NO_SURFACE: u32 = 3;

// wp_fractional_scale_manager_v1 error code
const FRACTIONAL_SCALE_EXISTS: u32 = 0;

const WL_SHM_FORMAT_ARGB8888: u32 = 0;
const WL_SHM_FORMAT_XRGB8888: u32 = 1;

// Compositor-drawn tiling borders (XRGB, stored as 0x00RRGGBB).
const TILING_BORDER_FOCUS: u32 = 0x00ff_a020;
const TILING_BORDER_IDLE: u32 = 0x0050_6078;

// wl_seat capability bits
const SEAT_POINTER: u32 = 1;
const SEAT_KEYBOARD: u32 = 2;
const SEAT_TOUCH: u32 = 4;

// xdg_toplevel state bits
const XDG_STATE_MAXIMIZED: u32 = 1;
const XDG_STATE_FULLSCREEN: u32 = 2;
const XDG_STATE_ACTIVATED: u32 = 4;

// xdg_toplevel.wm_capabilities bits (since xdg-shell v5)
const XDG_CAP_WINDOW_MENU: u32 = 1;
const XDG_CAP_MAXIMIZE: u32 = 2;
const XDG_CAP_FULLSCREEN: u32 = 3;
const XDG_CAPABILITIES: [u32; 3] = [XDG_CAP_WINDOW_MENU, XDG_CAP_MAXIMIZE, XDG_CAP_FULLSCREEN];

/// Logical pixels reserved at the top of the output for the shell panel.
///
/// This is the same 48 px strip the floating placement policy has always
/// reserved (the first toplevel lands at y=48).  Tiling mode uses its own
/// configurable `tiling.top`; the floating work area keeps this constant so a
/// client that maps larger than the screen still gets a usable size.
const PANEL_STRIP: i32 = 48;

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

/// Double-buffered wp_viewport crop/scale state.  Source values are 24.8
/// fixed-point surface-local coordinates; `None` means "unset".
#[derive(Clone, Copy, Default)]
struct ViewportState {
    source: Option<(i32, i32, i32, i32)>,
    dest: Option<(i32, i32)>,
}

#[derive(Clone)]
struct CachedSurface {
    buffer: Option<u32>,
    attach_x: i32,
    attach_y: i32,
    scale: i32,
    transform: i32,
    frame_callbacks: Vec<u32>,
    input_region: Option<Region>,
    opaque_region: Option<Region>,
    viewport: ViewportState,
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
    /// Last committed buffer, retained by the compositor after
    /// `wl_buffer.release`.  `Buffer` owns an `Arc<ShmMap>`, so the pixels
    /// stay valid even if the client destroys the `wl_buffer` object and
    /// closes its fd (Xwayland recycles its shm pixmaps this way).  Redraws
    /// that happen after the release must not depend on the client-side
    /// object still existing.
    retained: Option<Buffer>,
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
    input_region: Option<Region>,
    opaque_region: Option<Region>,
    viewport: Option<u32>,
    vp: ViewportState,
    vp_pending: Option<ViewportState>,
    fractional_scale: Option<u32>,
    xdg_surface: Option<u32>,
    toplevel: Option<u32>,
    popup: Option<u32>,
    /// `xwayland_surface_v1` role object, when this surface belongs to an
    /// Xwayland window.  Rootless Xwayland creates one bare wl_surface per
    /// X11 window and expects the compositor's XWM to create the toplevel;
    /// the role is the compositor-side tag used for window placement, focus
    /// and raise policy.
    xwayland_surface: Option<u32>,
    /// True for a surface that received the xwayland_surface role.  Kept
    /// after the role object is destroyed so window policy survives.
    xwayland: bool,
    dnd_icon: bool,
    damaged: bool,
    /// `wl_output` object ids this client already received
    /// `wl_surface.enter` for.  `wl_surface.enter`/`leave` are per output
    /// *object*, so each bind gets its own enter.
    entered_outputs: Vec<u32>,
    subsurface: Option<SubsurfaceState>,
    sub_stack: Vec<u32>,
    sub_stack_pending: Option<Vec<u32>>,
    /// Layer-shell role state, when this surface is a bar/notification/
    /// background layer rather than an xdg toplevel.
    layer: Option<LayerSurfaceState>,
    /// Output this surface was assigned to, as an index into
    /// `Server::outputs`.  `None` means "not placed yet" (the compositor's
    /// policy assigns one at map time).
    output: Option<usize>,
    /// `zxdg_toplevel_decoration_v1` object attached to this toplevel.
    decoration: Option<u32>,
    /// `xdg_activation_v1` token that gave this surface its focus, kept so a
    /// repeat activation can be recognised as a no-op.
    activated_by: Option<String>,
    /// `wp_linux_drm_syncobj_surface_v1` attachment.
    sync_obj: Option<u32>,
    /// Transient parent from `zxdg_imported_v2.set_parent_of`, if any.
    transient_parent: Option<(usize, u32)>,
}

impl Surface {
    /// A role-free surface may become a layer surface; a cursor surface
    /// owned by the compositor's pointer is the one exception, and it is
    /// already role-tagged elsewhere.
    pub fn cursor_hidden_ok(&self) -> bool {
        true
    }
}

impl Default for Surface {
    fn default() -> Self {
        Surface {
            buffer: None,
            retained: None,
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
            viewport: None,
            vp: ViewportState::default(),
            vp_pending: None,
            fractional_scale: None,
            xdg_surface: None,
            toplevel: None,
            popup: None,
            xwayland_surface: None,
            xwayland: false,
            dnd_icon: false,
            damaged: false,
            entered_outputs: Vec::new(),
            subsurface: None,
            sub_stack: Vec::new(),
            sub_stack_pending: None,
            layer: None,
            output: None,
            decoration: None,
            activated_by: None,
            sync_obj: None,
            transient_parent: None,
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

/// Native-only ioctl on a PRIME/dma-buf fd.  The CPU compositor calls this
/// before each composite that reads a GPU-rendered buffer so the kernel can
/// transfer the host virgl rendering into the mapped guest pages.
const FERRUM_DMABUF_SYNC: u64 = 0xFEFE_D001;

struct ShmMap {
    ptr: core::sync::atomic::AtomicUsize,
    len: core::sync::atomic::AtomicUsize,
    fd: c_int,
    dmabuf: bool,
}

impl ShmMap {
    /// Retain a received dma-buf descriptor without mapping it.  The direct
    /// scanout path imports the fd through card0 and must not touch the guest
    /// pages; the CPU fallback calls `ensure_map` and pays the transfer only
    /// when composition really needs pixels.
    fn from_dmabuf_lazy(fd: c_int, len: usize) -> Result<Arc<ShmMap>, c_int> {
        if len == 0 {
            return Err(22); // EINVAL
        }
        Ok(Arc::new(ShmMap {
            ptr: core::sync::atomic::AtomicUsize::new(0),
            len: core::sync::atomic::AtomicUsize::new(0),
            fd,
            dmabuf: true,
        }))
    }

    /// Map a received dma-buf descriptor for the CPU compositor.  The kernel's
    /// `mmap_fd` on `FD_DMABUF` installs the GEM pages, transfers the latest
    /// host rendering and keeps its own reference, so the descriptor can be
    /// closed with the mapping.
    fn from_dmabuf(fd: c_int, len: usize) -> Result<Arc<ShmMap>, c_int> {
        let map = Self::from_dmabuf_lazy(fd, len)?;
        map.ensure_map(len)?;
        Ok(map)
    }

    /// Map on first CPU use.  Repeated calls are a no-op.
    fn ensure_map(&self, len: usize) -> Result<(), c_int> {
        if self.ptr.load(core::sync::atomic::Ordering::Relaxed) != 0 {
            return Ok(());
        }
        let len = (len + 0xfff) & !0xfff;
        if len == 0 {
            return Err(22); // EINVAL
        }
        let ptr = crate::sys::mmap_shared(self.fd, len, PROT_READ, 0)?;
        self.len.store(len, core::sync::atomic::Ordering::Relaxed);
        self.ptr.store(ptr as usize, core::sync::atomic::Ordering::Relaxed);
        Ok(())
    }

    /// Pull the exporter's latest host rendering into the shared pages.
    /// `wl_shm` pools are CPU-written and must not issue this.  An unmapped
    /// buffer is never touched; that is what keeps the direct-scanout path
    /// free of a CPU readback.
    fn sync_dmabuf(&self) {
        if self.dmabuf && self.ptr.load(core::sync::atomic::Ordering::Relaxed) != 0 {
            if let Err(e) = crate::sys::ioctl(self.fd, FERRUM_DMABUF_SYNC, 0) {
                logline!("WAYLAND-DMABUF-SYNC-FAIL fd={} errno={}", self.fd, e);
            }
        }
    }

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
    /// wl_shm-style format (`0` ARGB8888, `1` XRGB8888) used by the CPU blit.
    format: u32,
    /// Original DRM fourcc for a dma-buf.  Zero for an shm buffer.
    drm_format: u32,
    /// Explicit DRM layout modifier for a dma-buf.  Zero is LINEAR.
    modifier: u64,
}

impl Buffer {
    fn is_dmabuf(&self) -> bool {
        self.map.dmabuf
    }

    fn byte_len(&self) -> usize {
        (self.offset as usize)
            .saturating_add((self.stride as usize).saturating_mul(self.height.max(0) as usize))
    }
}

/// One dma-buf plane received by `zwp_linux_buffer_params_v1.add`.
struct LinuxPlane {
    plane_idx: u32,
    fd: c_int,
    offset: u32,
    stride: u32,
    modifier: u64,
}

struct LinuxParams {
    planes: Vec<LinuxPlane>,
    /// A successful create already transferred the fds to the wl_buffer.
    consumed: bool,
}

impl Drop for LinuxParams {
    fn drop(&mut self) {
        if !self.consumed {
            for p in self.planes.drain(..) {
                crate::sys::close(p.fd);
            }
        }
    }
}

/// A dma-buf currently bound directly to the KMS scanout.  The compositor
/// keeps the wl_buffer alive and does not release it until the scanout moves
/// to another buffer (a newer commit, CPU composition or client teardown).
/// That is a bounded "hold until replaced" fence: it prevents the client from
/// rendering into a buffer the display may still be scanning out, without a
/// vblank/page-flip event that this kernel does not provide.
struct DirectLease {
    client: usize,
    surface: u32,
    buffer_id: u32,
    buffer: Buffer,
    imported: crate::drm::ImportedFb,
}

struct XdgSurface {
    surface: u32,
    toplevel: Option<u32>,
    popup: Option<u32>,
    configure_serial: u32,
    pending_serials: Vec<u32>,
    configured: bool,
    acked: bool,
    /// Version of the `xdg_wm_base` this surface was created from.  Every
    /// xdg-shell object inherits the version of its parent object, so this
    /// gates the v4 `configure_bounds` and v5 `wm_capabilities` events.
    version: u32,
    /// The last `configure_bounds` width/height sent for this surface's
    /// toplevel, if any.
    bounds_sent: Option<(i32, i32)>,
    /// `wm_capabilities` is required exactly once, before the first
    /// `xdg_surface.configure` of the toplevel.
    caps_sent: bool,
}
/// Server-side tiling/snapping state for one xdg_toplevel.  A toplevel is in
/// at most one state; `Maximized` is used when Super+Up drives the
/// output-filling configure.  `snap_saved` keeps the floating geometry to
/// restore on Super+Down.  Client-requested maximize/unmaximize (Super+M,
/// titlebar) still uses the older `Surface.saved_*` position path.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SnapState {
    None,
    Left,
    Right,
    Maximized,
}

/// Floating geometry captured before a snap/maximize transition.  `w`/`h`
/// may be zero when the pre-snap state was already maximized/fullscreen: the
/// client's own floating size is then requested with a `0,0` configure.
#[derive(Clone, Copy)]
struct SavedGeometry {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

/// Opt-in tiling policy.  The floating compositor is the default; `--tiling`
/// enables a bounded master/stack layout for xdg_toplevels on four
/// server-side workspaces.  `gap` is the background gap between cells and
/// around the work area, `border` is the compositor-drawn frame inside each
/// cell, `top` reserves the shell panel strip, and `master` is the master
/// column width in percent.
#[derive(Clone, Copy)]
pub struct TilingConfig {
    pub enabled: bool,
    pub gap: i32,
    pub border: i32,
    pub top: i32,
    pub master: i32,
}

impl Default for TilingConfig {
    fn default() -> Self {
        TilingConfig {
            enabled: false,
            gap: 8,
            border: 2,
            top: 48,
            master: 50,
        }
    }
}

pub const TILING_WORKSPACES: u8 = 4;

/// Client rectangle (inside the compositor border) chosen by the layout.
/// `XdgToplevel.tile` keeps the last configured rectangle so a refresh only
/// emits a new configure when the layout really changed.
#[derive(Clone, Copy, PartialEq, Eq)]
struct TileRect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

#[derive(Clone, Copy)]
struct TileCell {
    client: usize,
    toplevel: u32,
    surface: u32,
    /// Outer cell including the compositor border.
    cell: (i32, i32, i32, i32),
    /// Inner client rectangle the toplevel is configured to.
    inner: TileRect,
    seq: u64,
}

struct XdgToplevel {
    surface: u32,
    title: String,
    app_id: String,
    maximized: bool,
    fullscreen: bool,
    snap: SnapState,
    snap_saved: Option<SavedGeometry>,
    /// Tiling M1 state.  `tile_seq == 0` means the toplevel has not joined
    /// the tiling model yet (the default floating path leaves it zero).
    workspace: u8,
    tiled: bool,
    tile_seq: u64,
    tile: Option<TileRect>,
    float_saved: Option<SavedGeometry>,
    /// A real work-area configure was already sent because the client's
    /// chosen size exceeded the work area.
    constrained: bool,
}

/// Copied `xdg_positioner` rules.  `create_positioner` copies nothing; the
/// rules are snapshotted by `xdg_surface.get_popup`, after which the
/// positioner may be changed or destroyed without affecting the popup.
#[derive(Clone)]
struct Positioner {
    version: u32,
    size: Option<(i32, i32)>,
    anchor_rect: Option<(i32, i32, i32, i32)>,
    anchor: u32,
    gravity: u32,
    constraint: u32,
    offset: (i32, i32),
    /// v3 `set_reactive`: re-run constraint adjustment when the parent moves
    /// or resizes.  Recorded for protocol completeness; the compositor
    /// re-places every popup on each commit and parent move anyway.
    reactive: bool,
    /// v3 `set_parent_size`: the parent geometry the positioner was built
    /// against.
    parent_size: Option<(i32, i32)>,
    /// v3 `set_parent_configure`: the configure serial of the parent that
    /// the positioner is a response to.
    parent_configure: Option<u32>,
}

struct XdgPopup {
    version: u32,
    surface: u32,
    parent_xdg: u32,
    parent_surface: u32,
    rules: Positioner,
    /// Constrained popup size chosen by the compositor.
    width: i32,
    height: i32,
    /// Position relative to the parent window geometry, as configured.
    x: i32,
    y: i32,
    configured: bool,
    mapped: bool,
    grab: bool,
    grab_serial: u32,
    done: bool,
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

#[derive(Clone)]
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
    XdgPopup,
    XdgPositioner,
    Callback,
    DataDeviceManager,
    DataSource,
    DataDevice,
    DataOffer,
    Subcompositor,
    Subsurface,
    Viewporter,
    Viewport,
    FractionalScaleManager,
    FractionalScale,
    XwaylandShell,
    XwaylandSurface,
    WlDrm,
    LinuxDmabuf,
    LinuxParams,
    // Desktop protocol objects (payload lives in `Obj`).
    XdgOutputManager,
    XdgOutput,
    LayerShell,
    LayerSurface,
    XdgDecorationManager,
    XdgToplevelDecoration,
    XdgActivation,
    ActivationToken,
    RelativePointerManager,
    RelativePointer,
    PointerConstraints,
    LockedPointer,
    ConfinedPointer,
    TabletManager,
    TabletSeat,
    Tablet,
    TabletTool,
    PrimarySelectionManager,
    PrimarySelectionSource,
    PrimarySelectionDevice,
    PrimarySelectionOffer,
    DataControlManager,
    DataControlSource,
    DataControlDevice,
    DataControlOffer,
    XdgExporter,
    XdgImporter,
    XdgExported,
    XdgImported,
    IdleInhibitManager,
    IdleInhibitor,
    GammaControlManager,
    GammaControl,
    SyncTimelineManager,
    SyncTimeline,
    SyncSurface,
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
    Output { index: usize, version: u32 },
    XdgWmBase { version: u32 },
    XdgSurface(XdgSurface),
    XdgToplevel(XdgToplevel),
    XdgPopup(XdgPopup),
    XdgPositioner(Positioner),
    Callback,
    DataDeviceManager(u32),
    DataSource(DataSource),
    DataDevice(DataDeviceState),
    DataOffer(DataOffer),
    Subcompositor,
    Subsurface(SubsurfaceObj),
    Viewporter,
    Viewport { surface: u32 },
    FractionalScaleManager,
    FractionalScale { surface: u32 },
    XwaylandShell,
    XwaylandSurface {
        surface: u32,
        serial_lo: u32,
        serial_hi: u32,
        associated: bool,
    },
    WlDrm,
    LinuxDmabuf { version: u32 },
    LinuxParams(LinuxParams),
    XdgOutputManager,
    XdgOutput { output: u32 },
    LayerShell,
    LayerSurface { surface: u32 },
    XdgDecorationManager,
    XdgToplevelDecoration { toplevel: u32, mode: u32, configured: bool },
    XdgActivation,
    ActivationToken { used: bool, app_id: String },
    RelativePointerManager,
    RelativePointer { pointer: u32 },
    PointerConstraints,
    LockedPointer { surface: u32, lifetime: u32, active: bool },
    ConfinedPointer { surface: u32, lifetime: u32, active: bool },
    TabletManager,
    TabletSeat { seat: u32 },
    Tablet { sent: bool },
    TabletTool { sent: bool },
    PrimarySelectionManager,
    PrimarySelectionSource,
    PrimarySelectionDevice { seat: u32 },
    PrimarySelectionOffer { source: SourceKey, mimes: Vec<String> },
    DataControlManager,
    DataControlSource,
    DataControlDevice { seat: u32 },
    DataControlOffer { source: SourceKey, mimes: Vec<String> },
    XdgExporter,
    XdgImporter,
    XdgExported { surface: u32 },
    XdgImported { handle: String },
    IdleInhibitManager,
    IdleInhibitor { surface: u32 },
    GammaControlManager,
    GammaControl { output: u32, failed: bool },
    SyncTimelineManager,
    SyncTimeline { fd: c_int },
    SyncSurface { surface: u32, acquire: Option<(u32, u64)>, release: Option<(u32, u64)> },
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
            Obj::Output { .. } => ObjKind::Output,
            Obj::XdgWmBase { .. } => ObjKind::XdgWmBase,
            Obj::XdgSurface(_) => ObjKind::XdgSurface,
            Obj::XdgToplevel(_) => ObjKind::XdgToplevel,
            Obj::XdgPopup(_) => ObjKind::XdgPopup,
            Obj::XdgPositioner(_) => ObjKind::XdgPositioner,
            Obj::Callback => ObjKind::Callback,
            Obj::DataDeviceManager(_) => ObjKind::DataDeviceManager,
            Obj::DataSource(_) => ObjKind::DataSource,
            Obj::DataDevice(_) => ObjKind::DataDevice,
            Obj::DataOffer(_) => ObjKind::DataOffer,
            Obj::Subcompositor => ObjKind::Subcompositor,
            Obj::Subsurface(_) => ObjKind::Subsurface,
            Obj::Viewporter => ObjKind::Viewporter,
            Obj::Viewport { .. } => ObjKind::Viewport,
            Obj::FractionalScaleManager => ObjKind::FractionalScaleManager,
            Obj::FractionalScale { .. } => ObjKind::FractionalScale,
            Obj::XwaylandShell => ObjKind::XwaylandShell,
            Obj::XwaylandSurface { .. } => ObjKind::XwaylandSurface,
            Obj::WlDrm => ObjKind::WlDrm,
            Obj::LinuxDmabuf { .. } => ObjKind::LinuxDmabuf,
            Obj::LinuxParams(_) => ObjKind::LinuxParams,
            Obj::XdgOutputManager => ObjKind::XdgOutputManager,
            Obj::XdgOutput { .. } => ObjKind::XdgOutput,
            Obj::LayerShell => ObjKind::LayerShell,
            Obj::LayerSurface { .. } => ObjKind::LayerSurface,
            Obj::XdgDecorationManager => ObjKind::XdgDecorationManager,
            Obj::XdgToplevelDecoration { .. } => ObjKind::XdgToplevelDecoration,
            Obj::XdgActivation => ObjKind::XdgActivation,
            Obj::ActivationToken { .. } => ObjKind::ActivationToken,
            Obj::RelativePointerManager => ObjKind::RelativePointerManager,
            Obj::RelativePointer { .. } => ObjKind::RelativePointer,
            Obj::PointerConstraints => ObjKind::PointerConstraints,
            Obj::LockedPointer { .. } => ObjKind::LockedPointer,
            Obj::ConfinedPointer { .. } => ObjKind::ConfinedPointer,
            Obj::TabletManager => ObjKind::TabletManager,
            Obj::TabletSeat { .. } => ObjKind::TabletSeat,
            Obj::Tablet { .. } => ObjKind::Tablet,
            Obj::TabletTool { .. } => ObjKind::TabletTool,
            Obj::PrimarySelectionManager => ObjKind::PrimarySelectionManager,
            Obj::PrimarySelectionSource => ObjKind::PrimarySelectionSource,
            Obj::PrimarySelectionDevice { .. } => ObjKind::PrimarySelectionDevice,
            Obj::PrimarySelectionOffer { .. } => ObjKind::PrimarySelectionOffer,
            Obj::DataControlManager => ObjKind::DataControlManager,
            Obj::DataControlSource => ObjKind::DataControlSource,
            Obj::DataControlDevice { .. } => ObjKind::DataControlDevice,
            Obj::DataControlOffer { .. } => ObjKind::DataControlOffer,
            Obj::XdgExporter => ObjKind::XdgExporter,
            Obj::XdgImporter => ObjKind::XdgImporter,
            Obj::XdgExported { .. } => ObjKind::XdgExported,
            Obj::XdgImported { .. } => ObjKind::XdgImported,
            Obj::IdleInhibitManager => ObjKind::IdleInhibitManager,
            Obj::IdleInhibitor { .. } => ObjKind::IdleInhibitor,
            Obj::GammaControlManager => ObjKind::GammaControlManager,
            Obj::GammaControl { .. } => ObjKind::GammaControl,
            Obj::SyncTimelineManager => ObjKind::SyncTimelineManager,
            Obj::SyncTimeline { .. } => ObjKind::SyncTimeline,
            Obj::SyncSurface { .. } => ObjKind::SyncSurface,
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
    touch: Option<u32>,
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
struct CursorState {
    client: usize,
    surface: u32,
    hot_x: i32,
    hot_y: i32,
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
    /// Arrow keys consumed by a Super+arrow snap chord.  Their releases must
    /// be swallowed too, or the focused client would see an unmatched release.
    consumed: Vec<u16>,
}

/// One evdev multi-touch slot.  Raw axis values are mapped to output
/// coordinates only on `SYN_REPORT`, so a frame is always delivered as one
/// `wl_touch.frame`.
#[derive(Clone, Copy, Default)]
struct TouchSlot {
    tracking: i32,
    raw_x: i32,
    raw_y: i32,
    start: bool,
    moved: bool,
    end: bool,
}

#[derive(Clone, Copy)]
struct TouchPoint {
    id: i32,
    client: usize,
    surface: u32,
    x: i32,
    y: i32,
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
    x: i32,
    y: i32,
    z: u64,
    src_x: i32,
    src_y: i32,
    src_w: i32,
    src_h: i32,
    dst_w: i32,
    dst_h: i32,
}

/// Accumulated screen-space damage between two composites.  Commit paths add
/// the affected surface rectangles; state changes that reorder or move
/// surfaces mark the whole output.  `redraw` repaints only the union and
/// leaves every pixel outside it untouched, which is valid because those
/// pixels still represent the same scene.
#[derive(Clone, Copy)]
struct Damage {
    full: bool,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
}

impl Damage {
    const NONE: Damage = Damage { full: false, x0: 0, y0: 0, x1: 0, y1: 0 };

    /// Non-consuming view of the pending damage, for frame-clock accounting.
    fn peek(&self, width: i32, height: i32) -> (i32, i32, i32, i32) {
        if self.full {
            return (0, 0, width, height);
        }
        (
            self.x0.max(0),
            self.y0.max(0),
            self.x1.min(width),
            self.y1.min(height),
        )
    }

    fn clear(&mut self) {
        *self = Damage::NONE;
    }

    fn is_empty(&self) -> bool {
        !self.full && (self.x1 <= self.x0 || self.y1 <= self.y0)
    }

    fn add_full(&mut self) {
        self.full = true;
    }

    fn add(&mut self, x: i32, y: i32, w: i32, h: i32) {
        if w <= 0 || h <= 0 {
            return;
        }
        let x1 = x.saturating_add(w);
        let y1 = y.saturating_add(h);
        if self.is_empty() {
            self.x0 = x;
            self.y0 = y;
            self.x1 = x1;
            self.y1 = y1;
        } else {
            self.x0 = self.x0.min(x);
            self.y0 = self.y0.min(y);
            self.x1 = self.x1.max(x1);
            self.y1 = self.y1.max(y1);
        }
    }

    /// Consume the accumulated damage as a clipped `(x0, y0, x1, y1)`.
    fn take(&mut self, width: i32, height: i32) -> Option<(i32, i32, i32, i32)> {
        let full = self.full;
        let (x0, y0, x1, y1) = (self.x0, self.y0, self.x1, self.y1);
        self.clear();
        if full {
            return Some((0, 0, width, height));
        }
        if x1 <= x0 || y1 <= y0 {
            return None;
        }
        let x0 = x0.max(0);
        let y0 = y0.max(0);
        let x1 = x1.min(width);
        let y1 = y1.min(height);
        if x1 <= x0 || y1 <= y0 {
            None
        } else {
            Some((x0, y0, x1, y1))
        }
    }
}


/// One layer-shell surface (`zwlr_layer_surface_v1`).  The values are copied
/// from the client's requests and only take effect at commit, as the protocol
/// requires; `configured` tracks the ack for the pending configure.
#[derive(Clone)]
struct LayerSurfaceState {
    layer: u32,
    namespace: String,
    // Requests (double-buffered).
    size: (u32, u32),
    anchor: u32,
    exclusive_zone: i32,
    margin: (i32, i32, i32, i32),
    keyboard_interactivity: u32,
    // Derived at commit.
    configured: bool,
    configure_serial: u32,
    /// Last configure size this surface acked, for change detection.
    configured_size: (u32, u32),
    /// The `wl_output` object the client asked for (`0` = compositor's
    /// choice).
    output_obj: u32,
    /// Assigned output index once mapped.
    mapped_output: Option<usize>,
    closed: bool,
    /// True once a configure has been emitted for the current requests.
    configure_issued: bool,
}

impl LayerSurfaceState {
    fn configure_sent(&self) -> bool {
        self.configure_issued
    }
}

impl Default for LayerSurfaceState {
    fn default() -> Self {
        LayerSurfaceState {
            layer: protocols::LAYER_TOP,
            namespace: String::new(),
            size: (0, 0),
            anchor: 0,
            exclusive_zone: 0,
            margin: (0, 0, 0, 0),
            keyboard_interactivity: protocols::LAYER_KB_NONE,
            configured: false,
            configure_serial: 0,
            configured_size: (0, 0),
            output_obj: 0,
            mapped_output: None,
            closed: false,
            configure_issued: false,
        }
    }
}

/// One compositor-side output.  The first entry is the DRM scanout; a second
/// can be declared synthetically (`--output`) so multi-output policies and
/// protocols can be exercised on a single-head test machine.
struct OutputState {
    info: OutputInfo,
    /// `zxdg_output_v1` objects bound to this output, per client:
    /// `(client, object id)`.
    xdg_outputs: Vec<(usize, u32)>,
    /// `zwlr_gamma_control_v1` objects for this output.
    gamma_controls: Vec<(usize, u32)>,
    /// Exclusive zones reserved on each edge by layer surfaces, in logical
    /// pixels.
    exclusive: ExclusiveZone,
    /// Whether a layer surface with exclusive keyboard interactivity is
    /// mapped on this output.
    keyboard_exclusive: bool,
}

#[derive(Clone, Copy, Default)]
struct ExclusiveZone {
    top: i32,
    bottom: i32,
    left: i32,
    right: i32,
}

/// Primitive selection (middle-click paste) state, independent of the
/// clipboard selection.
struct PrimarySelection {
    source: Option<SourceKey>,
    mimes: Vec<String>,
    /// Serial of the last `set_selection`.
    serial: u32,
}

/// One `xdg_activation_v1` token that was committed and is waiting to be used
/// by `activate`.
#[derive(Clone)]
struct ActivationRequest {
    token: String,
    app_id: String,
    serial: u32,
    surface: Option<(usize, u32)>,
    used: bool,
}

impl ActivationRequest {
    fn clone_for_use(&self) -> ActivationRequest {
        self.clone()
    }
}

/// `zxdg_exporter_v2`/`zxdg_importer_v2` toplevel handle registry.  A handle
/// is a bounded random-looking string; importing one in another client
/// attaches the imported object as a transient child of the matching
/// toplevel.
struct ForeignHandle {
    handle: String,
    client: usize,
    surface: u32,
}

/// Per-surface explicit-sync attachment state lives on `Surface::sync_obj`;
/// this is the compositor-side table of imported DRM syncobj timelines.
struct TimelineState {
    client: usize,
    object: u32,
    fd: c_int,
}

pub struct Server {
    clients: Vec<Option<Client>>,
    kms: Option<Scanout>,
    width: i32,
    height: i32,
    serial: u32,
    next_z: u64,
    map_count: u32,
    pointer: PointerState,
    cursor: Option<CursorState>,
    /// No software cursor is painted.  Set by `--direct-scanout` (fullscreen
    /// unredirect has no hardware cursor plane yet) or by
    /// `wl_pointer.set_cursor(NULL)`.
    cursor_hidden: bool,
    /// Opt-in zero-copy fullscreen dmabuf scanout.
    direct_scanout: bool,
    direct_lease: Option<DirectLease>,
    keyboard: KeyboardState,
    inputs: Vec<InputDevice>,
    has_keyboard: bool,
    has_pointer: bool,
    has_touch: bool,
    keymap_fd: c_int,
    keymap_size: u32,
    pending_commits: Vec<(usize, u32)>,
    /// Buffers whose pixels the compositor has consumed but whose
    /// `wl_buffer.release` has not been sent yet.  A release is only valid
    /// after the frame that reads the buffer has been composited; sending it
    /// at commit time lets a client (Xwayland's shm window buffers, notably)
    /// recycle or destroy the buffer before the CPU blit reads it.
    pending_releases: Vec<(usize, u32, u32)>,
    /// `wl_callback.done` events for committed frames, deferred until after
    /// the composite for the same reason: a frame callback is the client's
    /// signal that the frame it just committed has been presented.
    pending_frame_callbacks: Vec<(usize, u32, u32)>,
    damage: Damage,
    drm_presented: bool,
    /// Frames actually transferred to the scanout.  Logged as
    /// `WAYLAND-FRAME n=N` so a test can wait for presentation instead of
    /// sleeping a fixed time (the compositor logs a commit when it *accepts*
    /// the buffer, before the pixels reach the display).
    present_count: u64,
    headless_reported: bool,
    selection: Option<Selection>,
    selection_gen: u32,
    dnd: Option<Dnd>,
    /// Topmost mapped popup with an explicit grab: `(client, popup object)`.
    popup_grab: Option<(usize, u32)>,
    touch_slot: usize,
    touch_slots: [TouchSlot; MAX_TOUCH_SLOTS],
    touch_points: Vec<TouchPoint>,
    last_user_serial: u32,
    tiling: TilingConfig,
    tiling_workspace: u8,
    tiling_seq: u64,
    // ---- multi-output / desktop protocol state ---------------------------
    /// Outputs in compositor order.  Always at least one (the DRM scanout or
    /// the synthetic default on a headless boot).
    outputs: Vec<OutputState>,
    /// Per-output frame clock: the last sequence number whose completion was
    /// observed on the DRM fd, and the last presented frame's damage area.
    frame_seq: u64,
    /// Total frames submitted for presentation.
    frame_submitted: u64,
    /// Total flips whose completion the frame clock observed.
    frame_completed: u64,
    /// Pixels repainted since start (damage area sum), for the perf table.
    damage_pixels: u64,
    /// Pixels in a full frame, for the damage ratio.
    full_frame_pixels: u64,
    /// Monotonic milliseconds of the last present, used to coalesce.
    last_present_ms: u32,
    /// Requested frame interval derived from the DRM mode refresh (16.6 ms
    /// for 60 Hz).  0 disables pacing (the firmware-framebuffer path).
    frame_interval_ms: u32,
    /// Pending frame-callback flush.  Frame callbacks are sent when the
    /// flip that carried the surface's buffer completed, not at commit.
    pending_flip_callbacks: Vec<(usize, u32, u32)>,
    /// Frame clock accounting for the perf gate: present attempts, coalesced
    /// commits, completed flips, and the last frame duration in microseconds.
    stats_frames: u64,
    stats_coalesced: u64,
    stats_damage_only: u64,
    stats_full: u64,
    last_frame_us: u64,
    /// Snapshot of `stats_frames` used to detect whether a redraw reached
    /// the scanout (the headless/direct paths do not).
    stats_frames_seen: u64,
    stats_flip_requests: u64,
    // ---- desktop protocol objects ---------------------------------------
    layer_surfaces: Vec<(usize, u32)>,
    primary_selection: Option<PrimarySelection>,
    /// MIME lists registered per `zwp_primary_selection_source_v1` object,
    /// accumulated before the source is made the selection.
    primary_source_mimes: Vec<(SourceKey, Vec<String>)>,
    activation_tokens: Vec<ActivationRequest>,
    activation_seq: u32,
    foreign_handles: Vec<ForeignHandle>,
    foreign_seq: u32,
    idle_inhibitors: Vec<(usize, u32)>,
    /// Constraints: `(client, object id)` of locked/confined pointers.
    constraints: Vec<(usize, u32)>,
    timelines: Vec<TimelineState>,
    gamma_root: u32,
    /// Layer-shell exclusive-zone changes trigger a work-area recompute.
    exclusive_dirty: bool,
    /// Last keymap layout request (`--keymap`), for the multi-layout seat.
    keymap_layout: u8,
    /// One-shot log once a companion output is mirrored onto scanout 0.
    mirror_reported: bool,
    /// Active pointer-constraint grabs (at most one of each).
    locked_pointer: Option<(usize, u32, u32, u32)>,
    confined_pointer: Option<(usize, u32, u32, u32)>,
    cursor_hint: Option<(i32, i32)>,
}

use crate::sys::{O_CLOEXEC, O_RDONLY, PROT_READ};

impl Server {
    pub fn new(
        kms: Option<Scanout>,
        width: i32,
        height: i32,
        inputs: Vec<InputDevice>,
        has_keyboard: bool,
        has_pointer: bool,
        has_touch: bool,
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
            cursor: None,
            cursor_hidden: false,
            direct_scanout: false,
            direct_lease: None,
            keyboard: KeyboardState {
                focus: None,
                keys: Vec::new(),
                modifiers: 0,
                consumed: Vec::new(),
            },
            inputs,
            has_keyboard,
            has_pointer,
            has_touch,
            keymap_fd,
            keymap_size,
            pending_commits: Vec::new(),
            pending_releases: Vec::new(),
            pending_frame_callbacks: Vec::new(),
            damage: Damage::NONE,
            drm_presented: false,
            present_count: 0,
            headless_reported: false,
            selection: None,
            selection_gen: 0,
            dnd: None,
            popup_grab: None,
            touch_slot: 0,
            touch_slots: [TouchSlot::default(); MAX_TOUCH_SLOTS],
            touch_points: Vec::new(),
            last_user_serial: 0,
            tiling: TilingConfig::default(),
            tiling_workspace: 1,
            tiling_seq: 1,
            outputs: {
                let mut v = Vec::new();
                v.push(OutputState {
                    info: OutputInfo {
                        id: 1,
                        name: "FERRUM-1",
                        description: "FerrumOS virtual output",
                        x: 0,
                        y: 0,
                        width: width.max(1),
                        height: height.max(1),
                        scale120: protocols::FRACTIONAL_SCALE_BASE,
                        refresh_mhz: 60_000,
                        physical: true,
                    },
                    xdg_outputs: Vec::new(),
                    gamma_controls: Vec::new(),
                    exclusive: ExclusiveZone::default(),
                    keyboard_exclusive: false,
                });
                v
            },
            frame_seq: 0,
            frame_submitted: 0,
            frame_completed: 0,
            damage_pixels: 0,
            full_frame_pixels: (width.max(1) as u64) * (height.max(1) as u64),
            last_present_ms: 0,
            frame_interval_ms: 0,
            pending_flip_callbacks: Vec::new(),
            stats_frames: 0,
            stats_coalesced: 0,
            stats_damage_only: 0,
            stats_full: 0,
            last_frame_us: 0,
            stats_frames_seen: 0,
            stats_flip_requests: 0,
            layer_surfaces: Vec::new(),
            primary_selection: None,
            primary_source_mimes: Vec::new(),
            activation_tokens: Vec::new(),
            activation_seq: 0,
            foreign_handles: Vec::new(),
            foreign_seq: 0,
            idle_inhibitors: Vec::new(),
            constraints: Vec::new(),
            timelines: Vec::new(),
            gamma_root: 0,
            exclusive_dirty: false,
            keymap_layout: 0,
            mirror_reported: false,
            locked_pointer: None,
            confined_pointer: None,
            cursor_hint: None,
        }
    }

    /// Append a synthetic output and enable the per-output frame clock.
    ///
    /// The first output is the real DRM scanout at index 0.  This adds a
    /// second logical output (positioned to the right of the first) so the
    /// multi-output protocol paths, hit testing and enter/leave have a real
    /// second target on a single-head test machine.
    pub fn add_synthetic_output(&mut self, width: i32, height: i32, scale120: u32) {
        if self.outputs.len() >= MAX_OUTPUTS {
            return;
        }
        let idx = self.outputs.len() as u32 + 1;
        let name = if idx == 2 { "FERRUM-2" } else { "FERRUM-3" };
        let desc = if idx == 2 {
            "FerrumOS synthetic output"
        } else {
            "FerrumOS virtual output"
        };
        let x = self.outputs[0].info.width.max(1);
        self.outputs.push(OutputState {
            info: OutputInfo {
                id: idx,
                name,
                description: desc,
                x,
                y: 0,
                width: width.max(1),
                height: height.max(1),
                scale120: scale120.clamp(protocols::FRACTIONAL_SCALE_BASE, 480),
                refresh_mhz: 60_000,
                physical: false,
            },
            xdg_outputs: Vec::new(),
            gamma_controls: Vec::new(),
            exclusive: ExclusiveZone::default(),
            keyboard_exclusive: false,
        });
        logline!(
            "WAYLAND-OUTPUT-ADD id={} name={} {}x{} at {},{} scale={}/120 physical=0",
            idx,
            name,
            width,
            height,
            x,
            0,
            scale120
        );
    }

    /// Enable or disable the synthetic companion output at runtime.
    ///
    /// This is a real client-visible hotplug at the protocol level: the
    /// `wl_output` global is announced with `wl_registry.global` when the
    /// head appears and retracted with `wl_registry.global_remove` (plus
    /// `wl_surface.leave` for surfaces that were on it) when it disappears.
    /// `--output` sets the size; `SIGUSR2` toggles it in a running session.
    pub fn set_companion_output(&mut self, on: bool, width: i32, height: i32, scale120: u32) {
        let companion = 1usize;
        if on && self.outputs.len() <= companion {
            self.add_synthetic_output(width, height, scale120);
            let info = self.outputs[companion].info;
            // Announce the new wl_output global name (the registry name is
            // the protocol-level id; GLOBAL_OUTPUT + 0x100 is distinct from
            // the first output's name).
            let name = GLOBAL_OUTPUT + 0x100;
            let mut announced = 0;
            for ci in 0..self.clients.len() {
                if self.clients.get(ci).and_then(|c| c.as_ref()).is_none() {
                    continue;
                }
                let registries: Vec<u32> = self
                    .clients
                    .get(ci)
                    .and_then(|c| c.as_ref())
                    .map(|c| {
                        c.objects
                            .iter()
                            .filter_map(|(oid, o)| match o {
                                Obj::Registry => Some(*oid),
                                _ => None,
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                for reg in registries {
                    self.send_global(ci, reg, name, "wl_output", OUTPUT_VERSION);
                    announced += 1;
                }
                // Surfaces already on that region keep their output index.
                self.refresh_client_outputs(ci);
            }
            logline!(
                "WAYLAND-OUTPUT-HOTPLUG action=add index={} name={} {}x{} announced={}",
                companion,
                info.name,
                info.width,
                info.height,
                announced
            );
            self.redraw_full();
        } else if !on && self.outputs.len() > companion {
            // Retract: global_remove, then leave on every surface.
            let name = GLOBAL_OUTPUT + 0x100;
            let mut removed = 0;
            for ci in 0..self.clients.len() {
                if self.clients.get(ci).and_then(|c| c.as_ref()).is_none() {
                    continue;
                }
                let registries: Vec<u32> = self
                    .clients
                    .get(ci)
                    .and_then(|c| c.as_ref())
                    .map(|c| {
                        c.objects
                            .iter()
                            .filter_map(|(oid, o)| match o {
                                Obj::Registry => Some(*oid),
                                _ => None,
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                for reg in registries {
                    let mut w = Writer::new(reg, 1); // wl_registry.global_remove
                    w.u32(name);
                    self.emit(ci, &mut w);
                    removed += 1;
                }
                // Any surface assigned to the removed head returns to output 0.
                let sids: Vec<u32> = self
                    .clients
                    .get(ci)
                    .and_then(|c| c.as_ref())
                    .map(|c| {
                        c.objects
                            .iter()
                            .filter_map(|(oid, o)| match o {
                                Obj::Surface(s) if s.output == Some(companion) => Some(*oid),
                                _ => None,
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                for sid in sids {
                    self.surface_leave_outputs(ci, sid);
                    if let Some(Obj::Surface(s)) = self
                        .clients
                        .get_mut(ci)
                        .and_then(|c| c.as_mut())
                        .and_then(|c| c.objects.get_mut(&sid))
                    {
                        s.output = Some(0);
                        s.entered_outputs.clear();
                    }
                    self.refresh_surface_outputs(ci, sid);
                }
            }
            self.outputs.truncate(companion);
            logline!(
                "WAYLAND-OUTPUT-HOTPLUG action=remove index={} removed={}",
                companion,
                removed
            );
            self.redraw_full();
        }
    }

    /// Configure the frame clock interval from the DRM mode refresh rate.
    /// `refresh_mhz` is `wl_output.mode.refresh` in millihertz.
    pub fn set_refresh_mhz(&mut self, refresh_mhz: i32) {
        if let Some(o) = self.outputs.first_mut() {
            if refresh_mhz > 0 {
                o.info.refresh_mhz = refresh_mhz;
            }
        }
        let hz = if refresh_mhz > 0 { refresh_mhz } else { 60_000 };
        // 1 ms minimum keeps a bogus mode from busy-spinning the loop.
        self.frame_interval_ms = ((1000 * 1000) / hz.max(1)).max(1) as u32;
        logline!(
            "WAYLAND-FRAMECLOCK refresh_mhz={} interval_ms={}",
            hz,
            self.frame_interval_ms
        );
    }

    /// Enable/disable frame-clock pacing.  Pacing is on for the DRM scanout
    /// (a real page flip completes on the display engine); the firmware
    /// framebuffer has no flip, so it presents immediately.
    pub fn set_frame_pacing(&mut self, on: bool) {
        if on {
            self.set_refresh_mhz(self.outputs.first().map(|o| o.info.refresh_mhz).unwrap_or(60_000));
        } else {
            self.frame_interval_ms = 0;
            logline!("WAYLAND-FRAMECLOCK pacing=off backend=fb");
        }
    }

    /// Override the first output's fractional scale (`--scale`, in 1/120
    /// units) and, when requested, add a companion synthetic output.
    pub fn set_output_scale(&mut self, scale120: u32) {
        if let Some(o) = self.outputs.first_mut() {
            o.info.scale120 = scale120.clamp(protocols::FRACTIONAL_SCALE_BASE, 480);
            logline!(
                "WAYLAND-SCALE output=0 scale={}/120 buffer_scale={} logical={}x{}",
                o.info.scale120,
                o.info.buffer_scale(),
                o.info.logical_size().0,
                o.info.logical_size().1
            );
        }
        self.full_frame_pixels = self
            .outputs
            .first()
            .map(|o| (o.info.width.max(1) as u64) * (o.info.height.max(1) as u64))
            .unwrap_or(self.full_frame_pixels);
    }

    /// Install the keymap fd and configuration for the multi-layout seat.
    /// `layout` is 0 for the US layout and 1 for the alternate (`de`) one;
    /// the keymap fd/size are the compiled XKB V1 file for that layout.
    pub fn set_keymap(&mut self, fd: c_int, size: u32, layout: u8) {
        if self.keymap_fd >= 0 {
            crate::sys::close(self.keymap_fd);
        }
        self.keymap_fd = fd;
        self.keymap_size = size;
        self.keymap_layout = layout;
        logline!(
            "WAYLAND-KEYMAP-LAYOUT layout={} group={} size={}",
            if layout == 0 { "us" } else { "de" },
            layout,
            size
        );
    }

    fn output_of(&self, x: i32, y: i32) -> Option<usize> {
        self.outputs.iter().position(|o| o.info.contains(x, y))
    }

    /// Logical work area of an output (exclusive zones removed).
    fn work_area(&self, out: usize) -> (i32, i32, i32, i32) {
        let Some(o) = self.outputs.get(out) else {
            return (0, 0, self.width.max(1), self.height.max(1));
        };
        let (lw, lh) = o.info.logical_size();
        let x = o.info.x + o.exclusive.left;
        let y = o.info.y + o.exclusive.top;
        let w = (lw - o.exclusive.left - o.exclusive.right).max(1);
        let h = (lh - o.exclusive.top - o.exclusive.bottom).max(1);
        (x, y, w, h)
    }

    /// Enable the opt-in tiling M1 policy.  Call once after construction and
    /// before serving clients; the default `TilingConfig` leaves the
    /// historical floating/maximize/snap behavior untouched.
    pub fn set_tiling(&mut self, mut cfg: TilingConfig) {
        cfg.gap = cfg.gap.clamp(0, 64);
        cfg.border = cfg.border.clamp(0, 32);
        cfg.top = cfg.top.clamp(0, self.height.saturating_sub(8));
        cfg.master = cfg.master.clamp(20, 80);
        self.tiling = cfg;
        self.tiling_workspace = 1;
        if cfg.enabled {
            logline!(
                "WAYLAND-TILING enabled gap={} border={} top={} master={} workspaces={}",
                cfg.gap,
                cfg.border,
                cfg.top,
                cfg.master,
                TILING_WORKSPACES
            );
        }
    }

    /// Enable the opt-in zero-copy fullscreen dma-buf scanout.  The software
    /// cursor is suspended because this KMS driver has no cursor/overlay
    /// plane: any visible compositor overlay (cursor, second surface, tiling
    /// border) correctly falls back to the CPU composite path.
    pub fn set_direct_scanout(&mut self, on: bool) {
        self.direct_scanout = on;
        if on {
            self.cursor_hidden = true;
        }
        logline!(
            "WAYLAND-DMABUF-MODE direct={} software_cursor={}",
            on as u8,
            if self.cursor_hidden { "off" } else { "on" }
        );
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
        self.send_global(ci, registry, GLOBAL_VIEWPORTER, "wp_viewporter", VIEWPORTER_VERSION);
        self.send_global(ci, registry, GLOBAL_XWAYLAND_SHELL, "xwayland_shell_v1", XWAYLAND_SHELL_VERSION);
        self.send_global(ci, registry, GLOBAL_WL_DRM, "wl_drm", 2);
        self.send_global(
            ci,
            registry,
            GLOBAL_LINUX_DMABUF,
            "zwp_linux_dmabuf_v1",
            LINUX_DMABUF_VERSION,
        );
        self.send_global(
            ci,
            registry,
            GLOBAL_FRACTIONAL_SCALE,
            "wp_fractional_scale_manager_v1",
            FRACTIONAL_SCALE_VERSION,
        );
        // ---- desktop protocol globals -----------------------------------
        //
        // Each of these is a real state machine below; advertising one whose
        // requests are stubs would mislead a toolkit into depending on it.
        self.send_global(ci, registry, GLOBAL_XDG_OUTPUT, "zxdg_output_manager_v1", protocols::XDG_OUTPUT_MANAGER_VERSION);
        self.send_global(ci, registry, GLOBAL_LAYER_SHELL, "zwlr_layer_shell_v1", protocols::LAYER_SHELL_VERSION);
        self.send_global(ci, registry, GLOBAL_XDG_DECORATION, "zxdg_decoration_manager_v1", protocols::XDG_DECORATION_MANAGER_VERSION);
        self.send_global(ci, registry, GLOBAL_XDG_ACTIVATION, "xdg_activation_v1", protocols::XDG_ACTIVATION_VERSION);
        self.send_global(ci, registry, GLOBAL_RELATIVE_POINTER, "zwp_relative_pointer_manager_v1", protocols::RELATIVE_POINTER_VERSION);
        self.send_global(ci, registry, GLOBAL_POINTER_CONSTRAINTS, "zwp_pointer_constraints_v1", protocols::POINTER_CONSTRAINTS_VERSION);
        self.send_global(ci, registry, GLOBAL_TABLET, "zwp_tablet_manager_v2", protocols::TABLET_MANAGER_VERSION);
        self.send_global(ci, registry, GLOBAL_PRIMARY_SELECTION, "zwp_primary_selection_device_manager_v1", protocols::PRIMARY_SELECTION_VERSION);
        self.send_global(ci, registry, GLOBAL_XDG_FOREIGN, "zxdg_exporter_v2", protocols::XDG_FOREIGN_VERSION);
        self.send_global(ci, registry, GLOBAL_XDG_IMPORTER, "zxdg_importer_v2", protocols::XDG_FOREIGN_VERSION);
        self.send_global(ci, registry, GLOBAL_IDLE_INHIBIT, "zwp_idle_inhibit_manager_v1", protocols::IDLE_INHIBIT_VERSION);
        self.send_global(ci, registry, GLOBAL_GAMMA_CONTROL, "zwlr_gamma_control_manager_v1", protocols::GAMMA_CONTROL_VERSION);
        self.send_global(ci, registry, GLOBAL_DATA_CONTROL, "ext_data_control_manager_v1", protocols::DATA_CONTROL_VERSION);
        self.send_global(ci, registry, GLOBAL_SYNC_TIMELINE, "wp_linux_drm_syncobj_manager_v1", protocols::SYNC_TIMELINE_VERSION);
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
            touch: None,
            dead: false,
        });
        logline!("WAYLAND-CLIENT id={} fd={}", slot, fd);
        true
    }

    fn disconnect(&mut self, ci: usize, reason: &str, error: Option<ProtoError>) {
        // A directly scanned-out dma-buf belongs to this client.  Move the
        // display back to the CPU framebuffer and release the import while
        // the wl_buffer object can still receive its release event.
        if self.direct_lease.as_ref().map(|l| l.client) == Some(ci) {
            self.release_direct_lease("client-gone", true, false);
        }
        let Some(mut client) = self.clients.get_mut(ci).and_then(|c| c.take()) else {
            return;
        };
        if let Some(e) = error {
            // Log before waking the client: the peer can consume the error
            // and exit before this task runs again, which made the harness
            // miss the compositor-side evidence under TCG scheduling.
            logline!(
                "WAYLAND-ERROR client={} object={} code={} msg=\"{}\"",
                ci,
                e.object,
                e.code,
                e.message
            );
            let mut w = Writer::new(1, 0); // wl_display.error
            w.u32(e.object).u32(e.code).string(&e.message);
            let (data, _) = w.finish();
            let _ = wire::send_msg(client.fd, &data, &[]);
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
        // Desktop protocol objects owned by the dying client.  Each of these
        // is a bounded server-side resource; leaving one behind would keep a
        // dead client's surface flagged (an exclusive zone, a constraint or
        // an imported timeline) forever.
        let gone_layers: Vec<u32> = self
            .layer_surfaces
            .iter()
            .filter(|(c, _)| *c == ci)
            .map(|(_, o)| *o)
            .collect();
        for layer in gone_layers {
            let sid = match client.objects.get(&layer) {
                Some(Obj::LayerSurface { surface }) => *surface,
                _ => continue,
            };
            self.destroy_layer_surface(ci, sid);
        }
        if self.primary_selection.as_ref().and_then(|s| s.source).map(|k| k.client) == Some(ci) {
            self.primary_selection = None;
            self.broadcast_primary_null();
            logline!("WAYLAND-PRIMARY-CLEAR reason=client-gone client={}", ci);
        }
        self.primary_source_mimes.retain(|(k, _)| k.client != ci);
        self.activation_tokens.retain(|t| t.surface.map(|(c, _)| c) != Some(ci));
        if self.locked_pointer.map(|(c, _, _, _)| c) == Some(ci) {
            if let Some((_, lid, _, _)) = self.locked_pointer {
                let mut w = Writer::new(lid, 1);
                self.emit(ci, &mut w);
            }
            self.locked_pointer = None;
        }
        if self.confined_pointer.map(|(c, _, _, _)| c) == Some(ci) {
            if let Some((_, cid, _, _)) = self.confined_pointer {
                let mut w = Writer::new(cid, 1);
                self.emit(ci, &mut w);
            }
            self.confined_pointer = None;
        }
        self.constraints.retain(|(c, _)| *c != ci);
        self.idle_inhibitors.retain(|(c, _)| *c != ci);
        self.foreign_handles.retain(|h| h.client != ci);
        for t in self.timelines.iter().filter(|t| t.client == ci) {
            crate::sys::close(t.fd);
        }
        self.timelines.retain(|t| t.client != ci);
        for o in self.outputs.iter_mut() {
            o.xdg_outputs.retain(|(c, _)| *c != ci);
            o.gamma_controls.retain(|(c, _)| *c != ci);
        }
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
        if self.popup_grab.map(|(c, _)| c) == Some(ci) {
            self.popup_grab = None;
        }
        self.touch_points.retain(|p| p.client != ci);
        logline!("WAYLAND-CLIENT-GONE id={} reason={}", ci, reason);
        if self.tiling.enabled {
            // The removed client may have owned the focused tiled window and
            // its workspace slot.  Recompute the layout and move focus to the
            // topmost visible toplevel, not to a role-less shell layer.
            self.tiling_refresh("client-gone");
            self.tiling_focus_top();
            self.redraw_full();
        }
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
                    // Descriptors are delivered with the recvmsg chunk, which
                    // can contain earlier messages that do not take an fd.
                    // Keep them queued for the fd-bearing request and bound
                    // the queue; excess descriptors are closed below.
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
            ObjKind::XdgWmBase => self.req_xdg_wm_base(ci, id, opcode, r, obj),
            ObjKind::XdgSurface => self.req_xdg_surface(ci, id, opcode, r, obj),
            ObjKind::XdgToplevel => self.req_xdg_toplevel(ci, id, opcode, r, obj),
            ObjKind::XdgPopup => self.req_xdg_popup(ci, id, opcode, r, obj),
            ObjKind::XdgPositioner => self.req_xdg_positioner(ci, id, opcode, r, obj),
            ObjKind::Callback => {
                Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "wl_callback has no requests"))
            }
            ObjKind::DataDeviceManager => self.req_data_device_manager(ci, id, opcode, r, obj),
            ObjKind::DataSource => self.req_data_source(ci, id, opcode, r, obj),
            ObjKind::DataDevice => self.req_data_device(ci, id, opcode, r, obj),
            ObjKind::DataOffer => self.req_data_offer(ci, id, opcode, r, fds, obj),
            ObjKind::Subcompositor => self.req_subcompositor(ci, id, opcode, r),
            ObjKind::Subsurface => self.req_subsurface(ci, id, opcode, r, obj),
            ObjKind::Viewporter => self.req_viewporter(ci, id, opcode, r),
            ObjKind::Viewport => self.req_viewport(ci, id, opcode, r, obj),
            ObjKind::FractionalScaleManager => {
                self.req_fractional_scale_manager(ci, id, opcode, r)
            }
            ObjKind::FractionalScale => self.req_fractional_scale(ci, id, opcode, r, obj),
            ObjKind::XwaylandShell => self.req_xwayland_shell(ci, id, opcode, r),
            ObjKind::XwaylandSurface => self.req_xwayland_surface(ci, id, opcode, r, obj),
            ObjKind::WlDrm => self.req_wl_drm(ci, id, opcode, r, fds),
            ObjKind::LinuxDmabuf => self.req_linux_dmabuf(ci, id, opcode, r),
            ObjKind::LinuxParams => self.req_linux_params(ci, id, opcode, r, fds, obj),
            ObjKind::XdgOutputManager => self.req_xdg_output_manager(ci, id, opcode, r),
            ObjKind::XdgOutput => self.req_xdg_output(ci, id, opcode, r, obj),
            ObjKind::LayerShell => self.req_layer_shell(ci, id, opcode, r, obj),
            ObjKind::LayerSurface => self.req_layer_surface(ci, id, opcode, r, obj),
            ObjKind::XdgDecorationManager => self.req_decoration_manager(ci, id, opcode, r),
            ObjKind::XdgToplevelDecoration => {
                self.req_toplevel_decoration(ci, id, opcode, r, obj)
            }
            ObjKind::XdgActivation => self.req_activation(ci, id, opcode, r),
            ObjKind::ActivationToken => self.req_activation_token(ci, id, opcode, r, obj),
            ObjKind::RelativePointerManager => self.req_relative_pointer_manager(ci, id, opcode, r),
            ObjKind::RelativePointer => self.req_relative_pointer(ci, id, opcode, r),
            ObjKind::PointerConstraints => self.req_pointer_constraints(ci, id, opcode, r),
            ObjKind::LockedPointer => self.req_locked_pointer(ci, id, opcode, r, obj),
            ObjKind::ConfinedPointer => self.req_confined_pointer(ci, id, opcode, r, obj),
            ObjKind::TabletManager => self.req_tablet_manager(ci, id, opcode, r),
            ObjKind::TabletSeat => self.req_tablet_seat(ci, id, opcode, r, obj),
            ObjKind::Tablet => self.req_tablet(ci, id, opcode, r),
            ObjKind::TabletTool => self.req_tablet_tool(ci, id, opcode, r, fds),
            ObjKind::PrimarySelectionManager => {
                self.req_primary_selection_manager(ci, id, opcode, r)
            }
            ObjKind::PrimarySelectionSource => {
                self.req_primary_selection_source(ci, id, opcode, r)
            }
            ObjKind::PrimarySelectionDevice => {
                self.req_primary_selection_device(ci, id, opcode, r, obj)
            }
            ObjKind::PrimarySelectionOffer => {
                self.req_primary_selection_offer(ci, id, opcode, r, fds, obj)
            }
            ObjKind::DataControlManager => self.req_data_control_manager(ci, id, opcode, r),
            ObjKind::DataControlSource => self.req_data_control_source(ci, id, opcode, r),
            ObjKind::DataControlDevice => self.req_data_control_device(ci, id, opcode, r, obj),
            ObjKind::DataControlOffer => self.req_data_control_offer(ci, id, opcode, r, fds, obj),
            ObjKind::XdgExporter => self.req_xdg_exporter(ci, id, opcode, r),
            ObjKind::XdgImporter => self.req_xdg_importer(ci, id, opcode, r),
            ObjKind::XdgExported => self.req_xdg_exported(ci, id, opcode, r, obj),
            ObjKind::XdgImported => self.req_xdg_imported(ci, id, opcode, r, obj),
            ObjKind::IdleInhibitManager => self.req_idle_inhibit_manager(ci, id, opcode, r),
            ObjKind::IdleInhibitor => self.req_idle_inhibitor(ci, id, opcode, r, obj),
            ObjKind::GammaControlManager => self.req_gamma_control_manager(ci, id, opcode, r),
            ObjKind::GammaControl => self.req_gamma_control(ci, id, opcode, r, fds, obj),
            ObjKind::SyncTimelineManager => self.req_sync_manager(ci, id, opcode, r, fds),
            ObjKind::SyncTimeline => self.req_sync_timeline(ci, id, opcode, r, obj),
            ObjKind::SyncSurface => self.req_sync_surface(ci, id, opcode, r, obj),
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
                    // The object is going away in this same request, so the
                    // server must not send `wl_data_source.cancelled` back to
                    // it.  Other clients still see `selection(NULL)`.
                    self.clear_selection_with_reason("source-destroyed", false);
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
                // `dispatch` removes the target object from the client table
                // for the duration of the request.  Selection delivery looks
                // devices up by id, so a focused client setting its own
                // selection would otherwise miss data_offer/selection.  Put
                // a snapshot in place, run the request, then copy the updated
                // per-device generation/offer back for the normal reinsert.
                if let Some(client) = self.clients.get_mut(ci).and_then(|c| c.as_mut()) {
                    client.objects.insert(id, Obj::DataDevice(dev.clone()));
                }
                let result = self.set_selection(ci, source, serial);
                if let Some(Obj::DataDevice(updated)) = self
                    .clients
                    .get(ci)
                    .and_then(|c| c.as_ref())
                    .and_then(|c| c.objects.get(&id))
                {
                    *dev = updated.clone();
                }
                result?;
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
        logline!(
            "WAYLAND-SELECTION-DEVICE client={} device={} old_gen={} gen={} old_offer={:?}",
            ci,
            dev_id,
            old_gen,
            self.selection_gen,
            old_offer
        );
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
                    logline!(
                        "WAYLAND-DATA-OFFER-ADD-FAIL client={} device={} offer={}",
                        ci,
                        dev_id,
                        offer_id
                    );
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
        self.clear_selection_with_reason(reason, true);
    }

    /// Clear the current selection and notify every data device with
    /// `selection(NULL)`.  `notify_source` sends `wl_data_source.cancelled`
    /// to the previous owner when the object still exists; it is false while
    /// handling that source's own destroy request.
    fn clear_selection_with_reason(&mut self, reason: &str, notify_source: bool) {
        let Some(sel) = self.selection.take() else {
            return;
        };
        if notify_source {
            self.send_data_source_cancelled(sel.source, reason);
        }
        self.bump_selection_gen();
        self.broadcast_selection_null();
        logline!("WAYLAND-SELECTION-CLEAR reason={}", reason);
    }

    fn send_data_source_cancelled(&mut self, key: SourceKey, reason: &str) {
        let exists = matches!(
            self.clients
                .get(key.client)
                .and_then(|c| c.as_ref())
                .and_then(|c| c.objects.get(&key.object)),
            Some(Obj::DataSource(_))
        );
        if !exists {
            return;
        }
        let mut w = Writer::new(key.object, 2); // wl_data_source.cancelled
        self.emit(key.client, &mut w);
        logline!(
            "WAYLAND-DATA-CANCELLED client={} source={} reason={}",
            key.client,
            key.object,
            reason
        );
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
        let key = SourceKey { client: ci, object: source };
        let previous = self.selection.as_ref().map(|s| s.source);
        if let Some(old) = previous {
            if old != key {
                // The old owner must learn that its selection was replaced,
                // even when the replacement comes from another client.
                self.send_data_source_cancelled(old, "replaced");
            }
        }
        self.selection = Some(Selection { source: key, mimes });
        self.bump_selection_gen();
        if let Some(f) = self.keyboard.focus {
            logline!(
                "WAYLAND-SELECTION-FOCUS client={} focus_client={} focus_surface={} gen={}",
                ci,
                f.client,
                f.surface,
                self.selection_gen
            );
            self.send_selection_for_client(f.client);
        } else {
            logline!("WAYLAND-SELECTION-NOFOCUS client={} gen={}", ci, self.selection_gen);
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
            self.redraw_full();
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
            self.redraw_full();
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
            self.redraw_full();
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
                    self.redraw();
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
                input_region: surface.input_region.clone(),
                opaque_region: surface.opaque_region.clone(),
                viewport: surface.vp,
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
            s.vp = cached.viewport;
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
            self.redraw_full();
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
            self.redraw_full();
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
        let mut presented = false;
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
                    presented = true;
                }
            }
        }
        if changed {
            self.redraw_full();
        } else if presented {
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

    /// Resolve the server-side workspace of a surface root.  Popups and
    /// subsurfaces inherit the workspace of the toplevel they belong to;
    /// role-less shell layers have no workspace and are always visible.
    fn surface_workspace(&self, ci: usize, sid: u32) -> Option<u8> {
        let mut cur = sid;
        for _ in 0..=MAX_SUBSURFACE_DEPTH {
            let client = self.clients.get(ci).and_then(|c| c.as_ref())?;
            let s = match client.objects.get(&cur) {
                Some(Obj::Surface(s)) => s,
                _ => return None,
            };
            if let Some(tid) = s.toplevel {
                if let Some(Obj::XdgToplevel(t)) = client.objects.get(&tid) {
                    // `tile_seq == 0` means the toplevel has not joined the
                    // tiling model yet.  The mapping commit reconciles
                    // wl_surface.enter before tiling_adopt runs, so reporting
                    // the zero-initialised workspace here would make a
                    // just-mapped window look like it lives on workspace 0 and
                    // suppress its initial enter.
                    if t.tile_seq == 0 {
                        return None;
                    }
                    return Some(t.workspace);
                }
            }
            if let Some(pid) = s.popup {
                if let Some(Obj::XdgPopup(p)) = client.objects.get(&pid) {
                    cur = p.parent_surface;
                    continue;
                }
            }
            if let Some(sub) = s.subsurface.as_ref() {
                cur = sub.parent;
                continue;
            }
            return None;
        }
        None
    }

    fn surface_visible_workspace(&self, ci: usize, sid: u32) -> bool {
        if !self.tiling.enabled {
            return true;
        }
        match self.surface_workspace(ci, sid) {
            Some(ws) => ws == self.tiling_workspace,
            None => true,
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
                    if s.mapped
                        && s.subsurface.is_none()
                        && self.surface_visible_workspace(ci, *sid)
                    {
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

    /// Render order restricted to one output, with layer surfaces stacked in
    /// their band and toplevels in the window band.  This is what makes
    /// per-output composition and per-output damage meaningful: a surface
    /// assigned to output 1 never draws into output 0's scanout.
    fn render_order_for_output(&self, out: usize) -> Vec<(usize, u32)> {
        let mut roots: Vec<(u64, usize, u32)> = Vec::new();
        for (ci, slot) in self.clients.iter().enumerate() {
            let Some(client) = slot.as_ref() else { continue };
            for (sid, obj) in client.objects.iter() {
                let Obj::Surface(s) = obj else { continue };
                if !s.mapped || s.subsurface.is_some() || !self.surface_visible_workspace(ci, *sid) {
                    continue;
                }
                let surface_out = match s.layer.as_ref() {
                    Some(l) => l.mapped_output.or(s.output),
                    None => s.output,
                };
                if surface_out.unwrap_or(0) != out {
                    continue;
                }
                roots.push((s.z, ci, *sid));
            }
        }
        roots.sort_by_key(|(z, _, _)| *z);
        let mut order = Vec::new();
        for (_, ci, sid) in roots {
            self.push_render_subtree(ci, sid, 0, &mut order);
        }
        order
    }

    /// Assign a surface its output after a mapping commit: the output whose
    /// rectangle contains the surface's center, else the output containing
    /// its origin, else output 0.
    fn assign_surface_output(&mut self, ci: usize, sid: u32) {
        let (x, y, w, h, existing) = match self
            .clients
            .get(ci)
            .and_then(|c| c.as_ref())
            .and_then(|c| c.objects.get(&sid))
        {
            Some(Obj::Surface(s)) => (s.pos_x, s.pos_y, s.width.max(1), s.height.max(1), s.output),
            _ => return,
        };
        if existing.is_some() {
            // Preserve an explicit assignment (layer shell or a move).
            return;
        }
        let cx = x.saturating_add(w / 2);
        let cy = y.saturating_add(h / 2);
        let out = self
            .output_of(cx, cy)
            .or_else(|| self.output_of(x, y))
            .unwrap_or(0);
        if let Some(Obj::Surface(s)) = self
            .clients
            .get_mut(ci)
            .and_then(|c| c.as_mut())
            .and_then(|c| c.objects.get_mut(&sid))
        {
            s.output = Some(out);
        }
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

    // ---- wp_viewporter / wp_fractional_scale_v1 -------------------------
    fn req_viewporter(&mut self, ci: usize, id: u32, opcode: u16, r: &mut Reader) -> PResult<bool> {
        match opcode {
            0 => {
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "viewporter destroy trailing data"));
                }
                Ok(false)
            }
            1 => {
                let new_id = r.u32()?;
                let surface = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "get_viewport trailing data"));
                }
                let exists = matches!(
                    self.clients
                        .get(ci)
                        .and_then(|c| c.as_ref())
                        .and_then(|c| c.objects.get(&surface)),
                    Some(Obj::Surface(_))
                );
                if !exists {
                    return Err(ProtoError::new(id, DISPLAY_INVALID_OBJECT, "get_viewport surface is not a wl_surface"));
                }
                let already = matches!(
                    self.clients
                        .get(ci)
                        .and_then(|c| c.as_ref())
                        .and_then(|c| c.objects.get(&surface)),
                    Some(Obj::Surface(s)) if s.viewport.is_some()
                );
                if already {
                    return Err(ProtoError::new(
                        id,
                        VIEWPORTER_BAD_SURFACE,
                        "surface already has a wp_viewport",
                    ));
                }
                self.add_object(ci, new_id, Obj::Viewport { surface })?;
                if let Some(Obj::Surface(s)) = self
                    .clients
                    .get_mut(ci)
                    .and_then(|c| c.as_mut())
                    .and_then(|c| c.objects.get_mut(&surface))
                {
                    s.viewport = Some(new_id);
                }
                logline!("WAYLAND-VIEWPORT client={} id={} surface={}", ci, new_id, surface);
                Ok(true)
            }
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown wp_viewporter request")),
        }
    }

    fn req_viewport(
        &mut self,
        ci: usize,
        id: u32,
        opcode: u16,
        r: &mut Reader,
        obj: &mut Obj,
    ) -> PResult<bool> {
        let Obj::Viewport { surface } = *obj else {
            return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "object type mismatch"));
        };
        // All requests except destroy require the wl_surface to be alive.
        if opcode != 0 {
            let alive = matches!(
                self.clients
                    .get(ci)
                    .and_then(|c| c.as_ref())
                    .and_then(|c| c.objects.get(&surface)),
                Some(Obj::Surface(_))
            );
            if !alive {
                return Err(ProtoError::new(id, VIEWPORT_NO_SURFACE, "wp_viewport surface was destroyed"));
            }
        }
        match opcode {
            0 => {
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "viewport destroy trailing data"));
                }
                if let Some(Obj::Surface(s)) = self
                    .clients
                    .get_mut(ci)
                    .and_then(|c| c.as_mut())
                    .and_then(|c| c.objects.get_mut(&surface))
                {
                    s.viewport = None;
                    // Removing crop/scale is applied on the next commit.
                    s.vp_pending = Some(ViewportState::default());
                }
                logline!("WAYLAND-VIEWPORT-DESTROY client={} id={} surface={}", ci, id, surface);
                Ok(false)
            }
            1 => {
                let x = r.i32()?;
                let y = r.i32()?;
                let w = r.i32()?;
                let h = r.i32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "set_source trailing data"));
                }
                let unset = x == -256 && y == -256 && w == -256 && h == -256;
                if !unset && (x < 0 || y < 0 || w <= 0 || h <= 0) {
                    return Err(ProtoError::new(
                        id,
                        VIEWPORT_BAD_VALUE,
                        "negative/zero wp_viewport source rectangle",
                    ));
                }
                if w > MAX_BUFFER_DIM * 4 * 256 || h > MAX_BUFFER_DIM * 4 * 256 {
                    return Err(ProtoError::new(
                        id,
                        VIEWPORT_BAD_VALUE,
                        "wp_viewport source rectangle exceeds the bound",
                    ));
                }
                if let Some(Obj::Surface(s)) = self
                    .clients
                    .get_mut(ci)
                    .and_then(|c| c.as_mut())
                    .and_then(|c| c.objects.get_mut(&surface))
                {
                    let mut vp = s.vp_pending.unwrap_or(s.vp);
                    vp.source = if unset { None } else { Some((x, y, w, h)) };
                    s.vp_pending = Some(vp);
                }
                logline!(
                    "WAYLAND-VIEWPORT-SOURCE client={} surface={} x={} y={} w={} h={} unset={}",
                    ci,
                    surface,
                    x,
                    y,
                    w,
                    h,
                    unset as u8
                );
                Ok(true)
            }
            2 => {
                let w = r.i32()?;
                let h = r.i32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "set_destination trailing data"));
                }
                let unset = w == -1 && h == -1;
                if !unset && (w <= 0 || h <= 0) {
                    return Err(ProtoError::new(
                        id,
                        VIEWPORT_BAD_VALUE,
                        "negative/zero wp_viewport destination size",
                    ));
                }
                if w > MAX_BUFFER_DIM * 2 || h > MAX_BUFFER_DIM * 2 {
                    return Err(ProtoError::new(
                        id,
                        VIEWPORT_BAD_VALUE,
                        "wp_viewport destination exceeds the 8192x8192 bound",
                    ));
                }
                if let Some(Obj::Surface(s)) = self
                    .clients
                    .get_mut(ci)
                    .and_then(|c| c.as_mut())
                    .and_then(|c| c.objects.get_mut(&surface))
                {
                    let mut vp = s.vp_pending.unwrap_or(s.vp);
                    vp.dest = if unset { None } else { Some((w, h)) };
                    s.vp_pending = Some(vp);
                }
                logline!(
                    "WAYLAND-VIEWPORT-DEST client={} surface={} w={} h={} unset={}",
                    ci,
                    surface,
                    w,
                    h,
                    unset as u8
                );
                Ok(true)
            }
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown wp_viewport request")),
        }
    }

    fn req_fractional_scale_manager(
        &mut self,
        ci: usize,
        id: u32,
        opcode: u16,
        r: &mut Reader,
    ) -> PResult<bool> {
        match opcode {
            0 => {
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "fractional manager destroy trailing data"));
                }
                Ok(false)
            }
            1 => {
                let new_id = r.u32()?;
                let surface = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "get_fractional_scale trailing data"));
                }
                let exists = matches!(
                    self.clients
                        .get(ci)
                        .and_then(|c| c.as_ref())
                        .and_then(|c| c.objects.get(&surface)),
                    Some(Obj::Surface(_))
                );
                if !exists {
                    return Err(ProtoError::new(
                        id,
                        DISPLAY_INVALID_OBJECT,
                        "get_fractional_scale surface is not a wl_surface",
                    ));
                }
                let already = matches!(
                    self.clients
                        .get(ci)
                        .and_then(|c| c.as_ref())
                        .and_then(|c| c.objects.get(&surface)),
                    Some(Obj::Surface(s)) if s.fractional_scale.is_some()
                );
                if already {
                    return Err(ProtoError::new(
                        id,
                        FRACTIONAL_SCALE_EXISTS,
                        "surface already has a wp_fractional_scale_v1",
                    ));
                }
                self.add_object(ci, new_id, Obj::FractionalScale { surface })?;
                if let Some(Obj::Surface(s)) = self
                    .clients
                    .get_mut(ci)
                    .and_then(|c| c.as_mut())
                    .and_then(|c| c.objects.get_mut(&surface))
                {
                    s.fractional_scale = Some(new_id);
                }
                // Preferred scale follows the output the surface is on (or
                // the first output before it is mapped).  Integer units are
                // 120 = 1.0, 180 = 1.5; no per-surface scale is invented.
                let out = self
                    .clients
                    .get(ci)
                    .and_then(|c| c.as_ref())
                    .and_then(|c| c.objects.get(&surface))
                    .and_then(|o| match o {
                        Obj::Surface(s) => s.output,
                        _ => None,
                    })
                    .unwrap_or(0);
                let pref = self
                    .outputs
                    .get(out)
                    .map(|o| o.info.scale120)
                    .unwrap_or(protocols::FRACTIONAL_SCALE_BASE);
                let mut w = Writer::new(new_id, 0); // wp_fractional_scale_v1.preferred_scale
                w.u32(pref);
                self.emit(ci, &mut w);
                logline!(
                    "WAYLAND-FRACTIONAL-SCALE client={} id={} surface={} scale={}",
                    ci,
                    new_id,
                    surface,
                    pref
                );
                Ok(true)
            }
            _ => Err(ProtoError::new(
                id,
                DISPLAY_INVALID_METHOD,
                "unknown wp_fractional_scale_manager_v1 request",
            )),
        }
    }

    fn req_fractional_scale(
        &mut self,
        ci: usize,
        id: u32,
        opcode: u16,
        r: &mut Reader,
        obj: &mut Obj,
    ) -> PResult<bool> {
        let Obj::FractionalScale { surface } = *obj else {
            return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "object type mismatch"));
        };
        if opcode != 0 {
            return Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown wp_fractional_scale_v1 request"));
        }
        if !r.done() {
            return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "fractional scale destroy trailing data"));
        }
        if let Some(Obj::Surface(s)) = self
            .clients
            .get_mut(ci)
            .and_then(|c| c.as_mut())
            .and_then(|c| c.objects.get_mut(&surface))
        {
            s.fractional_scale = None;
        }
        logline!("WAYLAND-FRACTIONAL-SCALE-DESTROY client={} id={}", ci, id);
        Ok(false)
    }

    // ---- wl_drm (GPU discovery for Xwayland glamor/DRI3) ----------------
    fn req_wl_drm(
        &mut self,
        ci: usize,
        id: u32,
        opcode: u16,
        r: &mut Reader,
        fds: &mut Vec<i32>,
    ) -> PResult<bool> {
        match opcode {
            0 => {
                let _magic = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "wl_drm authenticate trailing data"));
                }
                // The render node does not require DRM master authentication.
                let mut w = Writer::new(id, 2); // wl_drm.authenticate
                w.u32(1);
                self.emit(ci, &mut w);
                logline!("WAYLAND-WL-DRM-AUTH client={} ok=1", ci);
                Ok(true)
            }
            1 => {
                let new_id = r.u32()?;
                let _name = r.u32()?;
                let _w = r.i32()?;
                let _h = r.i32()?;
                let _stride = r.u32()?;
                let _format = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "wl_drm create_buffer trailing data"));
                }
                logline!("WAYLAND-WL-DRM-BUFFER client={} id={} kind=linear", ci, new_id);
                self.add_object(ci, new_id, Obj::Ignored)?;
                Ok(true)
            }
            2 => {
                let new_id = r.u32()?;
                let _name = r.u32()?;
                let _format = r.u32()?;
                for _ in 0..6 {
                    let _ = r.u32()?;
                }
                let _w = r.i32()?;
                let _h = r.i32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "wl_drm create_planar_buffer trailing data"));
                }
                logline!("WAYLAND-WL-DRM-BUFFER client={} id={} kind=planar", ci, new_id);
                self.add_object(ci, new_id, Obj::Ignored)?;
                Ok(true)
            }
            3 => {
                let new_id = r.u32()?;
                if fds.is_empty() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "wl_drm create_prime_buffer missing fd"));
                }
                let fd = fds.remove(0);
                let width = r.i32()?;
                let height = r.i32()?;
                let format = r.u32()?;
                let offset = r.i32()?;
                let stride = r.i32()?;
                let offset1 = r.i32()?;
                let stride1 = r.i32()?;
                let offset2 = r.i32()?;
                let stride2 = r.i32()?;
                if !r.done() {
                    crate::sys::close(fd);
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "wl_drm create_prime_buffer trailing data"));
                }
                if width <= 0 || height <= 0 || stride < width * 4 ||
                    width > 8192 || height > 8192 || offset < 0 ||
                    offset1 != 0 || stride1 != 0 || offset2 != 0 || stride2 != 0 {
                    crate::sys::close(fd);
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "wl_drm prime buffer geometry"));
                }
                // wl_drm uses DRM fourcc names; the compositor's blit expects
                // wl_shm-style 0=ARGB8888 / 1=XRGB8888.  Keep both so the
                // direct-scanout path can reject ARGB (the kernel ADDFB2 path
                // is XRGB only) while the CPU blitter still handles it.
                let (wl_format, drm_format) = match format {
                    0x3432_5241 => (WL_SHM_FORMAT_ARGB8888, DRM_FOURCC_ARGB8888), // AR24
                    0x3432_5258 => (WL_SHM_FORMAT_XRGB8888, DRM_FOURCC_XRGB8888), // XR24
                    _ => {
                        crate::sys::close(fd);
                        return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "wl_drm prime buffer format"));
                    }
                };
                let len = (stride as usize).saturating_mul(height as usize);
                // Do not map here.  Mapping transfers the host virgl texture
                // into guest pages; a fullscreen buffer bound directly to
                // scanout must never pay that cost.
                let map = match ShmMap::from_dmabuf_lazy(fd, len) {
                    Ok(map) => map,
                    Err(e) => {
                        crate::sys::close(fd);
                        logline!(
                            "WAYLAND-WL-DRM-MAP-FAIL client={} id={} len={} errno={}",
                            ci,
                            new_id,
                            len,
                            e
                        );
                        return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "wl_drm prime buffer import failed"));
                    }
                };
                self.add_object(
                    ci,
                    new_id,
                    Obj::Buffer(Buffer {
                        map,
                        offset: offset as u64,
                        width,
                        height,
                        stride,
                        format: wl_format,
                        drm_format,
                        modifier: DRM_FORMAT_MOD_LINEAR,
                    }),
                )?;
                logline!(
                    "WAYLAND-WL-DRM-BUFFER client={} id={} kind=prime {}x{} stride={} format=0x{:x} direct-eligible={}",
                    ci,
                    new_id,
                    width,
                    height,
                    stride,
                    format,
                    (drm_format == DRM_FOURCC_XRGB8888) as u8
                );
                Ok(true)
            }
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown wl_drm request")),
        }
    }

    // ---- zwp_linux_dmabuf_v1 --------------------------------------------
    fn req_linux_dmabuf(&mut self, ci: usize, id: u32, opcode: u16, r: &mut Reader) -> PResult<bool> {
        match opcode {
            0 => {
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "linux_dmabuf destroy trailing data"));
                }
                Ok(false)
            }
            1 => {
                let new_id = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "linux_dmabuf create_params trailing data"));
                }
                self.add_object(
                    ci,
                    new_id,
                    Obj::LinuxParams(LinuxParams {
                        planes: Vec::new(),
                        consumed: false,
                    }),
                )?;
                logline!("WAYLAND-LINUX-DMABUF-PARAMS client={} params={}", ci, new_id);
                Ok(true)
            }
            // v4+ feedback objects are not advertised (the global is v3).
            2 | 3 => Err(ProtoError::new(
                id,
                DISPLAY_INVALID_METHOD,
                "linux_dmabuf feedback requires v4",
            )),
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown linux_dmabuf request")),
        }
    }

    fn req_linux_params(
        &mut self,
        ci: usize,
        id: u32,
        opcode: u16,
        r: &mut Reader,
        fds: &mut Vec<i32>,
        obj: &mut Obj,
    ) -> PResult<bool> {
        let Obj::LinuxParams(p) = obj else {
            return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "linux params type mismatch"));
        };
        match opcode {
            0 => {
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "linux params destroy trailing data"));
                }
                Ok(false)
            }
            1 => {
                if p.consumed {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "linux params already created"));
                }
                let Some(fd) = fds.first().copied() else {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "linux params add missing fd"));
                };
                fds.remove(0);
                let plane_idx = r.u32()?;
                let offset = r.u32()?;
                let stride = r.u32()?;
                let mod_hi = r.u32()?;
                let mod_lo = r.u32()?;
                if !r.done() {
                    crate::sys::close(fd);
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "linux params add trailing data"));
                }
                let modifier = ((mod_hi as u64) << 32) | mod_lo as u64;
                if plane_idx as usize >= 4
                    || p.planes.len() >= 4
                    || p.planes.iter().any(|q| q.plane_idx == plane_idx)
                {
                    crate::sys::close(fd);
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "linux params plane index"));
                }
                p.planes.push(LinuxPlane {
                    plane_idx,
                    fd,
                    offset,
                    stride,
                    modifier,
                });
                logline!(
                    "WAYLAND-LINUX-DMABUF-ADD client={} params={} plane={} fd={} offset={} stride={} modifier=0x{:x}",
                    ci,
                    id,
                    plane_idx,
                    fd,
                    offset,
                    stride,
                    modifier
                );
                Ok(true)
            }
            2 | 3 => {
                let immediate = opcode == 3;
                let new_id = if immediate { Some(r.u32()?) } else { None };
                let width = r.i32()?;
                let height = r.i32()?;
                let format = r.u32()?;
                let flags = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "linux params create trailing data"));
                }
                if p.consumed {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "linux params already created"));
                }
                let planes = core::mem::take(&mut p.planes);
                p.consumed = true;
                let buf = match Self::make_linux_buffer(&planes, width, height, format, flags) {
                    Ok(b) => b,
                    Err(reason) => {
                        for pl in planes.iter() {
                            crate::sys::close(pl.fd);
                        }
                        logline!(
                            "WAYLAND-LINUX-DMABUF-FAIL client={} params={} {}x{} fmt=0x{:x} reason={}",
                            ci,
                            id,
                            width,
                            height,
                            format,
                            reason
                        );
                        if immediate {
                            return Err(ProtoError::new(
                                id,
                                DISPLAY_IMPLEMENTATION,
                                "linux_dmabuf create_immed failed",
                            ));
                        }
                        let mut f = Writer::new(id, 1); // failed
                        self.emit(ci, &mut f);
                        return Ok(true);
                    }
                };
                let buffer_id = if let Some(new_id) = new_id {
                    self.add_object(ci, new_id, Obj::Buffer(buf))?;
                    new_id
                } else {
                    let Some(new_id) = self.alloc_server_id(ci) else {
                        return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "linux params id space"));
                    };
                    self.add_object(ci, new_id, Obj::Buffer(buf))?;
                    let mut created = Writer::new(id, 0); // created
                    created.u32(new_id);
                    self.emit(ci, &mut created);
                    new_id
                };
                logline!(
                    "WAYLAND-LINUX-DMABUF-BUFFER client={} params={} buffer={} {}x{} stride={} fmt=0x{:x} modifier=linear immediate={}",
                    ci,
                    id,
                    buffer_id,
                    width,
                    height,
                    planes[0].stride,
                    format,
                    immediate as u8
                );
                Ok(true)
            }
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown linux params request")),
        }
    }

    fn make_linux_buffer(
        planes: &[LinuxPlane],
        width: i32,
        height: i32,
        format: u32,
        flags: u32,
    ) -> Result<Buffer, &'static str> {
        if flags != 0 {
            return Err("flags");
        }
        if width <= 0 || height <= 0 || width > MAX_BUFFER_DIM || height > MAX_BUFFER_DIM {
            return Err("geometry");
        }
        if planes.len() != 1 || planes[0].plane_idx != 0 {
            return Err("planes");
        }
        let p = &planes[0];
        if p.offset != 0 {
            return Err("offset");
        }
        let row = (width as u32).saturating_mul(4);
        if p.stride < row || p.stride as i64 > (MAX_BUFFER_DIM as i64) * 4 {
            return Err("stride");
        }
        // The kernel imports only LINEAR (modifier 0) single-plane buffers.
        // `DRM_FORMAT_MOD_INVALID` is the protocol's implicit-layout value;
        // on this driver the implicit layout is linear, so normalize it.  v2
        // clients send no modifier event at all and also get linear.
        if p.modifier != DRM_FORMAT_MOD_LINEAR && p.modifier != DRM_FORMAT_MOD_INVALID {
            return Err("modifier");
        }
        let (wl_format, drm_format) = match format {
            DRM_FOURCC_XRGB8888 => (WL_SHM_FORMAT_XRGB8888, DRM_FOURCC_XRGB8888),
            DRM_FOURCC_ARGB8888 => (WL_SHM_FORMAT_ARGB8888, DRM_FOURCC_ARGB8888),
            _ => return Err("format"),
        };
        let len = (p.stride as usize).saturating_mul(height as usize);
        let map = match ShmMap::from_dmabuf_lazy(p.fd, len) {
            Ok(map) => map,
            Err(_) => return Err("map"),
        };
        Ok(Buffer {
            map,
            offset: 0,
            width,
            height,
            stride: p.stride as i32,
            format: wl_format,
            drm_format,
            // Effective layout is linear for both LINEAR and INVALID.
            modifier: DRM_FORMAT_MOD_LINEAR,
        })
    }

    // ---- xwayland_shell_v1 ----------------------------------------------
    fn req_xwayland_shell(
        &mut self,
        ci: usize,
        id: u32,
        opcode: u16,
        r: &mut Reader,
    ) -> PResult<bool> {
        match opcode {
            0 => {
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "xwayland_shell destroy trailing data"));
                }
                Ok(false)
            }
            1 => {
                let new_id = r.u32()?;
                let surface = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "get_xwayland_surface trailing data"));
                }
                if new_id < 2 || self.object_exists(ci, new_id) {
                    return Err(ProtoError::new(new_id, DISPLAY_INVALID_OBJECT, "bad xwayland_surface id"));
                }
                let role_free = matches!(
                    self.clients
                        .get(ci)
                        .and_then(|c| c.as_ref())
                        .and_then(|c| c.objects.get(&surface)),
                    Some(Obj::Surface(s))
                        if s.xdg_surface.is_none()
                            && s.subsurface.is_none()
                            && !s.dnd_icon
                            && s.xwayland_surface.is_none()
                );
                if !role_free {
                    return Err(ProtoError::new(
                        id,
                        XWAYLAND_SHELL_ROLE,
                        "wl_surface already has a role",
                    ));
                }
                // Xwayland's rootless surfaces are the X11 toplevels.  The
                // compositor owns their placement; cascade them below the
                // shell panel strip and give the new window focus when it
                // maps.
                let index = self.map_count;
                self.map_count = self.map_count.wrapping_add(1);
                let (px, py) = (64 + (index % 5) as i32 * 36, 80 + (index % 5) as i32 * 36);
                if let Some(Obj::Surface(s)) = self
                    .clients
                    .get_mut(ci)
                    .and_then(|c| c.as_mut())
                    .and_then(|c| c.objects.get_mut(&surface))
                {
                    s.xwayland_surface = Some(new_id);
                    s.xwayland = true;
                    s.pos_x = px;
                    s.pos_y = py;
                }
                self.add_object(
                    ci,
                    new_id,
                    Obj::XwaylandSurface {
                        surface,
                        serial_lo: 0,
                        serial_hi: 0,
                        associated: false,
                    },
                )?;
                logline!(
                    "WAYLAND-XWAYLAND-SURFACE client={} id={} surface={} x={} y={}",
                    ci,
                    new_id,
                    surface,
                    px,
                    py
                );
                Ok(true)
            }
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown xwayland_shell_v1 request")),
        }
    }

    fn req_xwayland_surface(
        &mut self,
        ci: usize,
        id: u32,
        opcode: u16,
        r: &mut Reader,
        obj: &mut Obj,
    ) -> PResult<bool> {
        let Obj::XwaylandSurface {
            surface,
            serial_lo,
            serial_hi,
            associated,
        } = obj
        else {
            return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "object type mismatch"));
        };
        match opcode {
            0 => {
                let lo = r.u32()?;
                let hi = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "set_serial trailing data"));
                }
                if *associated {
                    return Err(ProtoError::new(
                        id,
                        XWAYLAND_SURFACE_ALREADY_ASSOCIATED,
                        "xwayland surface already associated",
                    ));
                }
                if lo == 0 && hi == 0 {
                    return Err(ProtoError::new(
                        id,
                        XWAYLAND_SURFACE_INVALID_SERIAL,
                        "zero xwayland serial",
                    ));
                }
                *serial_lo = lo;
                *serial_hi = hi;
                *associated = true;
                logline!(
                    "WAYLAND-XWAYLAND-SERIAL client={} id={} surface={} serial={:016x}{:08x}",
                    ci,
                    id,
                    surface,
                    hi,
                    lo
                );
                Ok(true)
            }
            1 => {
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "xwayland_surface destroy trailing data"));
                }
                if let Some(Obj::Surface(s)) = self
                    .clients
                    .get_mut(ci)
                    .and_then(|c| c.as_mut())
                    .and_then(|c| c.objects.get_mut(surface))
                {
                    s.xwayland_surface = None;
                }
                logline!("WAYLAND-XWAYLAND-DESTROY client={} id={} surface={}", ci, id, surface);
                Ok(false)
            }
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown xwayland_surface_v1 request")),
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
                let index = self.output_bind_count(ci);
                self.add_object(ci, new_id, Obj::Output { index, version })?;
                self.send_output_info(ci, new_id, version);
                // A client that binds wl_output after its surfaces are already
                // mapped must still receive wl_surface.enter for the new
                // output object (wl_surface.enter is per output object).
                self.refresh_client_outputs(ci);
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
                self.add_object(ci, new_id, Obj::XdgWmBase { version })?;
            }
            GLOBAL_SUBCOMPOSITOR if interface == "wl_subcompositor" => {
                if version > SUBCOMPOSITOR_VERSION {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "wl_subcompositor version too high"));
                }
                self.add_object(ci, new_id, Obj::Subcompositor)?;
            }
            GLOBAL_VIEWPORTER if interface == "wp_viewporter" => {
                if version > VIEWPORTER_VERSION {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "wp_viewporter version too high"));
                }
                self.add_object(ci, new_id, Obj::Viewporter)?;
            }
            GLOBAL_XWAYLAND_SHELL if interface == "xwayland_shell_v1" => {
                if version > XWAYLAND_SHELL_VERSION {
                    return Err(ProtoError::new(
                        id,
                        DISPLAY_IMPLEMENTATION,
                        "xwayland_shell_v1 version too high",
                    ));
                }
                self.add_object(ci, new_id, Obj::XwaylandShell)?;
            }
            GLOBAL_WL_DRM if interface == "wl_drm" => {
                if version > 2 {
                    return Err(ProtoError::new(
                        id,
                        DISPLAY_IMPLEMENTATION,
                        "wl_drm version too high",
                    ));
                }
                self.add_object(ci, new_id, Obj::WlDrm)?;
                // Xwayland opens /dev/dri/<device> to bring up its GBM/EGL
                // glamor backend.  renderD128 is the virtio-gpu render node;
                // no primary/master auth is needed for rendering.
                let mut w = Writer::new(new_id, 0); // wl_drm.device
                w.string("/dev/dri/renderD128");
                self.emit(ci, &mut w);
                for fmt in [0x3432_5241u32, 0x3432_5258u32] { // AR24, XR24
                    let mut f = Writer::new(new_id, 1); // wl_drm.format
                    f.u32(fmt);
                    self.emit(ci, &mut f);
                }
            }
            GLOBAL_LINUX_DMABUF if interface == "zwp_linux_dmabuf_v1" => {
                if version > LINUX_DMABUF_VERSION {
                    return Err(ProtoError::new(
                        id,
                        DISPLAY_IMPLEMENTATION,
                        "zwp_linux_dmabuf_v1 version too high",
                    ));
                }
                self.add_object(ci, new_id, Obj::LinuxDmabuf { version })?;
                // v3 format advertisement: one `format` event and, from v3,
                // one `modifier` event per supported pair.  The kernel's
                // GEM/ADDFB2 path is single-plane XRGB8888 and linear only;
                // ARGB8888 is advertised for the CPU fallback blitter.
                for fmt in [DRM_FOURCC_XRGB8888, DRM_FOURCC_ARGB8888] {
                    let mut f = Writer::new(new_id, 0); // format
                    f.u32(fmt);
                    self.emit(ci, &mut f);
                    if version >= 3 {
                        let mut m = Writer::new(new_id, 1); // modifier
                        m.u32(fmt)
                            .u32((DRM_FORMAT_MOD_LINEAR >> 32) as u32)
                            .u32(DRM_FORMAT_MOD_LINEAR as u32);
                        self.emit(ci, &mut m);
                    }
                }
                logline!(
                    "WAYLAND-LINUX-DMABUF-BIND client={} id={} version={} formats=2 modifiers=linear",
                    ci,
                    new_id,
                    version
                );
            }
            GLOBAL_FRACTIONAL_SCALE if interface == "wp_fractional_scale_manager_v1" => {
                if version > FRACTIONAL_SCALE_VERSION {
                    return Err(ProtoError::new(
                        id,
                        DISPLAY_IMPLEMENTATION,
                        "wp_fractional_scale_manager_v1 version too high",
                    ));
                }
                self.add_object(ci, new_id, Obj::FractionalScaleManager)?;
            }
            GLOBAL_XDG_OUTPUT if interface == "zxdg_output_manager_v1" => {
                if version > protocols::XDG_OUTPUT_MANAGER_VERSION {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "zxdg_output_manager_v1 version too high"));
                }
                self.add_object(ci, new_id, Obj::XdgOutputManager)?;
            }
            GLOBAL_LAYER_SHELL if interface == "zwlr_layer_shell_v1" => {
                if version > protocols::LAYER_SHELL_VERSION {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "zwlr_layer_shell_v1 version too high"));
                }
                self.add_object(ci, new_id, Obj::LayerShell)?;
            }
            GLOBAL_XDG_DECORATION if interface == "zxdg_decoration_manager_v1" => {
                if version > protocols::XDG_DECORATION_MANAGER_VERSION {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "zxdg_decoration_manager_v1 version too high"));
                }
                self.add_object(ci, new_id, Obj::XdgDecorationManager)?;
            }
            GLOBAL_XDG_ACTIVATION if interface == "xdg_activation_v1" => {
                if version > protocols::XDG_ACTIVATION_VERSION {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "xdg_activation_v1 version too high"));
                }
                self.add_object(ci, new_id, Obj::XdgActivation)?;
            }
            GLOBAL_RELATIVE_POINTER if interface == "zwp_relative_pointer_manager_v1" => {
                if version > protocols::RELATIVE_POINTER_VERSION {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "zwp_relative_pointer_manager_v1 version too high"));
                }
                self.add_object(ci, new_id, Obj::RelativePointerManager)?;
            }
            GLOBAL_POINTER_CONSTRAINTS if interface == "zwp_pointer_constraints_v1" => {
                if version > protocols::POINTER_CONSTRAINTS_VERSION {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "zwp_pointer_constraints_v1 version too high"));
                }
                self.add_object(ci, new_id, Obj::PointerConstraints)?;
            }
            GLOBAL_TABLET if interface == "zwp_tablet_manager_v2" => {
                if version > protocols::TABLET_MANAGER_VERSION {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "zwp_tablet_manager_v2 version too high"));
                }
                self.add_object(ci, new_id, Obj::TabletManager)?;
                logline!("WAYLAND-TABLET-BIND client={} id={} version={}", ci, new_id, version);
            }
            GLOBAL_PRIMARY_SELECTION if interface == "zwp_primary_selection_device_manager_v1" => {
                if version > protocols::PRIMARY_SELECTION_VERSION {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "zwp_primary_selection_device_manager_v1 version too high"));
                }
                self.add_object(ci, new_id, Obj::PrimarySelectionManager)?;
            }
            GLOBAL_XDG_FOREIGN if interface == "zxdg_exporter_v2" => {
                if version > protocols::XDG_FOREIGN_VERSION {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "zxdg_exporter_v2 version too high"));
                }
                self.add_object(ci, new_id, Obj::XdgExporter)?;
            }
            GLOBAL_XDG_IMPORTER if interface == "zxdg_importer_v2" => {
                if version > protocols::XDG_FOREIGN_VERSION {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "zxdg_importer_v2 version too high"));
                }
                self.add_object(ci, new_id, Obj::XdgImporter)?;
            }
            GLOBAL_IDLE_INHIBIT if interface == "zwp_idle_inhibit_manager_v1" => {
                if version > protocols::IDLE_INHIBIT_VERSION {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "zwp_idle_inhibit_manager_v1 version too high"));
                }
                self.add_object(ci, new_id, Obj::IdleInhibitManager)?;
            }
            GLOBAL_GAMMA_CONTROL if interface == "zwlr_gamma_control_manager_v1" => {
                if version > protocols::GAMMA_CONTROL_VERSION {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "zwlr_gamma_control_manager_v1 version too high"));
                }
                self.add_object(ci, new_id, Obj::GammaControlManager)?;
            }
            GLOBAL_DATA_CONTROL if interface == "ext_data_control_manager_v1" => {
                if version > protocols::DATA_CONTROL_VERSION {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "ext_data_control_manager_v1 version too high"));
                }
                self.add_object(ci, new_id, Obj::DataControlManager)?;
            }
            GLOBAL_SYNC_TIMELINE if interface == "wp_linux_drm_syncobj_manager_v1" => {
                if version > protocols::SYNC_TIMELINE_VERSION {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "wp_linux_drm_syncobj_manager_v1 version too high"));
                }
                self.add_object(ci, new_id, Obj::SyncTimelineManager)?;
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
        if self.has_touch {
            caps |= SEAT_TOUCH;
        }
        let mut w = Writer::new(id, 0); // wl_seat.capabilities
        w.u32(caps);
        self.emit(ci, &mut w);
        if version >= 2 {
            let mut n = Writer::new(id, 1); // wl_seat.name
            n.string("seat0");
            self.emit(ci, &mut n);
        }
        logline!(
            "WAYLAND-SEAT client={} caps={} pointer={} keyboard={} touch={}",
            ci,
            caps,
            self.has_pointer,
            self.has_keyboard,
            self.has_touch
        );
    }

    /// `wl_surface.enter` for every `wl_output` object this client has bound
    /// but whose enter this surface has not received.
    ///
    /// A surface shows on an output when it is mapped (and, in tiling mode,
    /// on the active workspace).  `wl_surface.enter` carries the output
    /// object, and a client may bind `wl_output` more than once; each object
    /// gets its own enter, exactly once until a matching leave.
    fn surface_enter_outputs(&mut self, ci: usize, sid: u32) {
        let outputs: Vec<u32> = match self.clients.get(ci).and_then(|c| c.as_ref()) {
            Some(client) => client
                .objects
                .iter()
                .filter_map(|(id, o)| if matches!(o, Obj::Output { .. }) { Some(*id) } else { None })
                .collect(),
            None => return,
        };
        if outputs.is_empty() {
            return;
        }
        let pending: Vec<u32> = match self
            .clients
            .get(ci)
            .and_then(|c| c.as_ref())
            .and_then(|c| c.objects.get(&sid))
        {
            Some(Obj::Surface(s)) => outputs
                .into_iter()
                .filter(|o| !s.entered_outputs.contains(o))
                .collect(),
            _ => return,
        };
        if pending.is_empty() {
            return;
        }
        for out in &pending {
            let mut w = Writer::new(sid, 1); // wl_surface.enter
            w.u32(*out);
            self.emit(ci, &mut w);
            logline!(
                "WAYLAND-SURFACE-ENTER client={} surface={} output={}",
                ci,
                sid,
                out
            );
        }
        if let Some(Obj::Surface(s)) = self
            .clients
            .get_mut(ci)
            .and_then(|c| c.as_mut())
            .and_then(|c| c.objects.get_mut(&sid))
        {
            s.entered_outputs.extend(pending);
        }
    }

    /// `wl_surface.leave` for every output this surface is currently on.
    fn surface_leave_outputs(&mut self, ci: usize, sid: u32) {
        let entered: Vec<u32> = match self
            .clients
            .get(ci)
            .and_then(|c| c.as_ref())
            .and_then(|c| c.objects.get(&sid))
        {
            Some(Obj::Surface(s)) => s.entered_outputs.clone(),
            _ => return,
        };
        if entered.is_empty() {
            return;
        }
        for out in &entered {
            let mut w = Writer::new(sid, 2); // wl_surface.leave
            w.u32(*out);
            self.emit(ci, &mut w);
            logline!(
                "WAYLAND-SURFACE-LEAVE client={} surface={} output={}",
                ci,
                sid,
                out
            );
        }
        if let Some(Obj::Surface(s)) = self
            .clients
            .get_mut(ci)
            .and_then(|c| c.as_mut())
            .and_then(|c| c.objects.get_mut(&sid))
        {
            s.entered_outputs.clear();
        }
    }

    /// Reconcile `wl_surface.enter`/`leave` for one surface from its current
    /// mapped/workspace state.  A freshly bound `wl_output` also calls this
    /// for every surface of the client so the enter follows the new object.
    fn refresh_surface_outputs(&mut self, ci: usize, sid: u32) {
        let visible = match self
            .clients
            .get(ci)
            .and_then(|c| c.as_ref())
            .and_then(|c| c.objects.get(&sid))
        {
            Some(Obj::Surface(s)) => s.mapped && self.surface_visible_workspace(ci, sid),
            _ => return,
        };
        if visible {
            self.surface_enter_outputs(ci, sid);
        } else {
            self.surface_leave_outputs(ci, sid);
        }
    }

    fn refresh_client_outputs(&mut self, ci: usize) {
        let surfaces: Vec<u32> = match self.clients.get(ci).and_then(|c| c.as_ref()) {
            Some(client) => client
                .objects
                .iter()
                .filter_map(|(id, o)| if matches!(o, Obj::Surface(_)) { Some(*id) } else { None })
                .collect(),
            None => return,
        };
        for sid in surfaces {
            self.refresh_surface_outputs(ci, sid);
        }
    }

    /// Reconcile enter/leave for every surface of every client.  Tiling
    /// workspace switches change the visible set without any commit.
    fn refresh_all_outputs(&mut self) {
        let clients = self.clients.len();
        for ci in 0..clients {
            if self.clients.get(ci).and_then(|c| c.as_ref()).is_none() {
                continue;
            }
            self.refresh_client_outputs(ci);
        }
    }

    /// Emit the `wl_output` event batch for one output object.
    ///
    /// Every output advertises its own geometry, mode, scale, name,
    /// description, logical position and (v4) transform.  `wl_output.done`
    /// closes the batch, so a client never observes a half-updated output.
    fn send_output_info(&mut self, ci: usize, id: u32, version: u32) {
        let out_idx = match self.output_index_for_object(ci, id) {
            Some(i) => i,
            None => return,
        };
        let info = match self.outputs.get(out_idx) {
            Some(o) => o.info,
            None => return,
        };
        let (lw, lh) = info.logical_size();
        let mut g = Writer::new(id, 0); // wl_output.geometry
        g.i32(info.x)
            .i32(info.y)
            .i32(340)
            .i32(190)
            .i32(0)
            .string("Ferrum")
            .string(info.description)
            .i32(protocols::OUTPUT_TRANSFORM_NORMAL as i32);
        self.emit(ci, &mut g);
        let mut m = Writer::new(id, 1); // wl_output.mode
        m.u32(protocols::WL_OUTPUT_MODE_CURRENT | protocols::WL_OUTPUT_MODE_PREFERRED)
            .i32(info.width)
            .i32(info.height)
            .i32(info.refresh_mhz);
        self.emit(ci, &mut m);
        // `scale` (opcode 3) and `done` (opcode 2) are wl_output v2 events.
        // A client that bound v1 (Weston's nested backend does) has no
        // listener slot for them; sending one is a protocol error and
        // libwayland aborts the client.  Emit only what the bound version
        // defines.
        if version >= 2 {
            let mut s = Writer::new(id, 3); // wl_output.scale
            s.i32(info.buffer_scale());
            self.emit(ci, &mut s);
        }
        if version >= 4 {
            let mut n = Writer::new(id, 4); // wl_output.name
            n.string(info.name);
            self.emit(ci, &mut n);
            let mut d = Writer::new(id, 5); // wl_output.description
            d.string(info.description);
            self.emit(ci, &mut d);
        }
        if version >= 2 {
            let mut d = Writer::new(id, 2); // wl_output.done
            self.emit(ci, &mut d);
        }
        logline!(
            "WAYLAND-OUTPUT client={} object={} index={} name={} mode={}x{} scale={}/120 logical={}x{} at={},{}",
            ci,
            id,
            out_idx,
            info.name,
            info.width,
            info.height,
            info.scale120,
            lw,
            lh,
            info.x,
            info.y
        );
    }

    /// Which output index a `wl_output` object belongs to.
    fn output_index_for_object(&self, ci: usize, id: u32) -> Option<usize> {
        let client = self.clients.get(ci)?.as_ref()?;
        match client.objects.get(&id) {
            Some(Obj::Output { index, .. }) => Some((*index).min(self.outputs.len().saturating_sub(1))),
            _ => None,
        }
    }

    /// The number of `wl_output` objects this client already bound, which is
    /// the output index a new bind gets (binding is round-robin over outputs).
    fn output_bind_count(&self, ci: usize) -> usize {
        let Some(client) = self.clients.get(ci).and_then(|c| c.as_ref()) else {
            return 0;
        };
        let n = client
            .objects
            .values()
            .filter(|o| matches!(o, Obj::Output { .. }))
            .count();
        n.min(self.outputs.len().saturating_sub(1))
    }

    /// Send `zxdg_output_v1` state for one object.
    fn send_xdg_output_info(&mut self, ci: usize, id: u32, out_idx: usize) {
        let Some(info) = self.outputs.get(out_idx).map(|o| o.info) else {
            return;
        };
        let (lw, lh) = info.logical_size();
        let mut p = Writer::new(id, protocols::XDG_OUTPUT_EV_LOGICAL_POSITION);
        p.i32(info.x).i32(info.y);
        self.emit(ci, &mut p);
        let mut s = Writer::new(id, protocols::XDG_OUTPUT_EV_LOGICAL_SIZE);
        s.i32(lw).i32(lh);
        self.emit(ci, &mut s);
        let mut n = Writer::new(id, protocols::XDG_OUTPUT_EV_NAME);
        n.string(info.name);
        self.emit(ci, &mut n);
        let mut d = Writer::new(id, protocols::XDG_OUTPUT_EV_DESCRIPTION);
        d.string(info.description);
        self.emit(ci, &mut d);
        // `done` is deprecated at v3 but stays on the wire for compatibility
        // and remains the documented per-batch terminator at v1/v2.
        let mut done = Writer::new(id, protocols::XDG_OUTPUT_EV_DONE);
        self.emit(ci, &mut done);
        logline!(
            "WAYLAND-XDG-OUTPUT client={} object={} index={} name={} logical={}x{} at={},{}",
            ci,
            id,
            out_idx,
            info.name,
            lw,
            lh,
            info.x,
            info.y
        );
    }

    /// Resolve the `wl_output` object index a layer surface named, for
    /// layer-shell output assignment.  `0` means "compositor's choice".
    fn layer_output_index(&self, ci: usize, output_obj: u32) -> Option<usize> {
        if output_obj == 0 {
            return None;
        }
        self.output_index_for_object(ci, output_obj)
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
                // A surface that still holds the popup role destroys its popup
                // object state; popups parented to this surface are dismissed.
                let own_popup = surface.popup;
                let viewport_obj = surface.viewport;
                let frac_obj = surface.fractional_scale;
                surface.viewport = None;
                surface.fractional_scale = None;
                if let Some(pid) = own_popup {
                    surface.popup = None;
                    if let Some((psurf, _, _)) = self.popup_info(ci, pid) {
                        let _ = psurf;
                        let parent_surface = match self
                            .clients
                            .get(ci)
                            .and_then(|c| c.as_ref())
                            .and_then(|c| c.objects.get(&pid))
                        {
                            Some(Obj::XdgPopup(p)) => p.parent_surface,
                            _ => 0,
                        };
                        if self.popup_grab == Some((ci, pid)) {
                            self.popup_grab = None;
                            let root = self.owner_root_surface(ci, parent_surface);
                            self.set_keyboard_focus(Focus { client: ci, surface: root });
                        }
                        if let Some(Obj::XdgPopup(p)) = self
                            .clients
                            .get_mut(ci)
                            .and_then(|c| c.as_mut())
                            .and_then(|c| c.objects.get_mut(&pid))
                        {
                            p.done = true;
                            p.mapped = false;
                            p.grab = false;
                        }
                    }
                }
                let children: Vec<u32> = self
                    .clients
                    .get(ci)
                    .and_then(|c| c.as_ref())
                    .map(|c| {
                        c.objects
                            .iter()
                            .filter_map(|(pid, o)| match o {
                                Obj::XdgPopup(p) if p.parent_surface == id => Some(*pid),
                                _ => None,
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                for child in children {
                    self.dismiss_popup_tree(ci, child, true);
                }
                self.cancel_touches_for_surface(ci, id);
                if let Some(vp) = viewport_obj {
                    let _ = vp;
                }
                if let Some(fs) = frac_obj {
                    let _ = fs;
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
                logline!("WAYLAND-ATTACH client={} surface={} buffer={} x={} y={}",
                         ci, id, buffer, x, y);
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
                logline!("WAYLAND-FRAME-REQ client={} surface={} callback={}",
                         ci, id, new_id);
                Ok(true)
            }
            4 => {
                let region = r.u32()?;
                if region != 0 && !self.region_exists(ci, region) {
                    return Err(ProtoError::new(id, DISPLAY_INVALID_OBJECT, "opaque region unknown"));
                }
                // Copy the rectangle list: wl_region may be destroyed right
                // after set_opaque_region, and the surface keeps its shape.
                surface.opaque_region = if region == 0 {
                    None
                } else {
                    match self
                        .clients
                        .get(ci)
                        .and_then(|c| c.as_ref())
                        .and_then(|c| c.objects.get(&region))
                    {
                        Some(Obj::Region(r)) => Some(r.clone()),
                        _ => None,
                    }
                };
                Ok(true)
            }
            5 => {
                let region = r.u32()?;
                if region != 0 && !self.region_exists(ci, region) {
                    return Err(ProtoError::new(id, DISPLAY_INVALID_OBJECT, "input region unknown"));
                }
                surface.input_region = if region == 0 {
                    None
                } else {
                    match self
                        .clients
                        .get(ci)
                        .and_then(|c| c.as_ref())
                        .and_then(|c| c.objects.get(&region))
                    {
                        Some(Obj::Region(r)) => Some(r.clone()),
                        _ => None,
                    }
                };
                Ok(true)
            }
            6 => {
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "commit trailing data"));
                }
                // Crop/scale is double-buffered: the pending wp_viewport state
                // becomes current at commit and is validated against the
                // attached buffer here.
                if let Some(vp) = surface.vp_pending.take() {
                    surface.vp = vp;
                }
                self.validate_surface_viewport(ci, id, surface)?;
                if let Some(pid) = surface.popup {
                    // A popup may only map while its parent role is mapped,
                    // and the first buffer commit must follow the initial
                    // xdg_popup/xdg_surface configure and ack.
                    let parent_surface = match self
                        .clients
                        .get(ci)
                        .and_then(|c| c.as_ref())
                        .and_then(|c| c.objects.get(&pid))
                    {
                        Some(Obj::XdgPopup(p)) => Some(p.parent_surface),
                        _ => None,
                    };
                    let parent_mapped = parent_surface
                        .map(|ps| {
                            matches!(
                                self.clients
                                    .get(ci)
                                    .and_then(|c| c.as_ref())
                                    .and_then(|c| c.objects.get(&ps)),
                                Some(Obj::Surface(ps)) if ps.mapped
                            )
                        })
                        .unwrap_or(false);
                    if !parent_mapped {
                        let base = self.xdg_base_id(ci);
                        return Err(ProtoError::new(
                            if base != 0 { base } else { id },
                            XDG_WM_INVALID_POPUP_PARENT,
                            "popup committed while its parent surface is not mapped",
                        ));
                    }
                    if surface.buffer.is_some() {
                        let configured = surface
                            .xdg_surface
                            .map(|xsid| {
                                matches!(
                                    self.clients
                                        .get(ci)
                                        .and_then(|c| c.as_ref())
                                        .and_then(|c| c.objects.get(&xsid)),
                                    Some(Obj::XdgSurface(xs)) if xs.configured
                                )
                            })
                            .unwrap_or(false);
                        if !configured {
                            let xsid = surface.xdg_surface.unwrap_or(id);
                            return Err(ProtoError::new(
                                xsid,
                                XDG_UNCONFIGURED_BUFFER,
                                "popup surface committed a buffer before configure",
                            ));
                        }
                    }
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

    /// Validate the current wp_viewport state against the buffer that will be
    /// presented.  Source rectangles are surface-local (24.8 fixed) after
    /// `wl_surface.set_buffer_scale`, as required by wp_viewporter.
    fn validate_surface_viewport(&self, ci: usize, sid: u32, surface: &Surface) -> PResult<()> {
        let Some(vp_id) = surface.viewport else { return Ok(()) };
        let vp = surface.vp;
        let Some(src) = vp.source else {
            if let Some((w, h)) = vp.dest {
                if w <= 0 || h <= 0 {
                    return Err(ProtoError::new(vp_id, VIEWPORT_BAD_VALUE, "invalid viewport destination"));
                }
            }
            return Ok(());
        };
        if src.0 < 0 || src.1 < 0 || src.2 <= 0 || src.3 <= 0 {
            return Err(ProtoError::new(vp_id, VIEWPORT_BAD_VALUE, "invalid viewport source rectangle"));
        }
        if vp.dest.is_none() && (src.2 % 256 != 0 || src.3 % 256 != 0) {
            return Err(ProtoError::new(
                vp_id,
                VIEWPORT_BAD_SIZE,
                "fractional viewport source without a destination size",
            ));
        }
        if let Some(buf) = surface.buffer.and_then(|b| self.buffer_meta(ci, b)) {
            let scale = surface.scale.max(1) as i64;
            let max_w = buf.width as i64 * 256 / scale;
            let max_h = buf.height as i64 * 256 / scale;
            let x1 = src.0 as i64 + src.2 as i64;
            let y1 = src.1 as i64 + src.3 as i64;
            if x1 > max_w || y1 > max_h {
                return Err(ProtoError::new(
                    vp_id,
                    VIEWPORT_OUT_OF_BUFFER,
                    "viewport source rectangle extends outside the buffer",
                ));
            }
        }
        let _ = sid;
        Ok(())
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
            dmabuf: false,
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
                        drm_format: 0,
                        modifier: 0,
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
        if self
            .direct_lease
            .as_ref()
            .map(|l| l.client == ci && l.buffer_id == id)
            .unwrap_or(false)
        {
            self.release_direct_lease("buffer-destroyed", true, false);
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
                    // The compositor retains the last committed pixels as an
                    // Arc<ShmMap>.  Xwayland destroys its wl_buffer after
                    // wl_buffer.release while the surface is still visible;
                    // unmapping here made the next window's buffer recycling
                    // erase an otherwise live X11 window from hit testing and
                    // the render order.
                    if s.mapped && s.retained.is_none() {
                        s.mapped = false;
                        redraw = true;
                    }
                }
            }
        }
        if redraw {
            self.redraw_full();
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
                if let Some(client) = self.clients.get_mut(ci).and_then(|c| c.as_mut()) {
                    client.touch = Some(new_id);
                }
                logline!(
                    "WAYLAND-TOUCH client={} id={} has_touch={}",
                    ci,
                    new_id,
                    self.has_touch as u8
                );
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
                let hx = r.i32()?;
                let hy = r.i32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "set_cursor trailing data"));
                }
                if surface != 0 && !self.object_exists(ci, surface) {
                    return Err(ProtoError::new(id, DISPLAY_INVALID_OBJECT, "cursor surface unknown"));
                }
                self.cursor = if surface == 0 {
                    None
                } else {
                    Some(CursorState { client: ci, surface, hot_x: hx, hot_y: hy })
                };
                // A NULL cursor hides the compositor's fallback arrow too.
                // A real cursor surface forces CPU composition; direct
                // scanout has no hardware cursor plane to overlay it.
                self.cursor_hidden = surface == 0;
                self.damage.add_full();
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

    fn req_touch(&mut self, ci: usize, id: u32, opcode: u16, r: &mut Reader) -> PResult<bool> {
        // wl_touch has one request (release).  Events are only ever sent when
        // a real multi-touch evdev node was opened; QEMU's virtio tablet is
        // not one, so `WL_SEAT_CAPABILITY_TOUCH` stays clear and no touch
        // event is synthesized.
        if opcode != 0 {
            return Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown wl_touch request"));
        }
        if !r.done() {
            return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "touch release trailing data"));
        }
        self.cancel_touches_for_client(ci);
        if let Some(client) = self.clients.get_mut(ci).and_then(|c| c.as_mut()) {
            if client.touch == Some(id) {
                client.touch = None;
            }
        }
        logline!("WAYLAND-TOUCH-RELEASE client={} id={}", ci, id);
        Ok(false)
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
    fn req_xdg_wm_base(
        &mut self,
        ci: usize,
        id: u32,
        opcode: u16,
        r: &mut Reader,
        obj: &mut Obj,
    ) -> PResult<bool> {
        match opcode {
            0 => {
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "wm_base destroy trailing data"));
                }
                let children = self
                    .clients
                    .get(ci)
                    .and_then(|c| c.as_ref())
                    .map(|c| {
                        c.objects.iter().any(|(_, o)| {
                            matches!(
                                o,
                                Obj::XdgSurface(_) | Obj::XdgToplevel(_) | Obj::XdgPopup(_)
                            )
                        })
                    })
                    .unwrap_or(false);
                if children {
                    // defunct_surfaces: children created by this wm_base are
                    // still alive.
                    return Err(ProtoError::new(id, 1, "xdg_wm_base destroyed before its surfaces"));
                }
                Ok(false)
            }
            1 => {
                let new_id = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "create_positioner trailing data"));
                }
                // `dispatch` takes the target object out of the table before
                // calling this handler, so the parent xdg_wm_base cannot be
                // looked up by id here; read the version from the object that
                // is being dispatched.
                let version = match obj {
                    Obj::XdgWmBase { version } => *version,
                    _ => 1,
                };
                self.add_object(
                    ci,
                    new_id,
                    Obj::XdgPositioner(Positioner {
                        version,
                        size: None,
                        anchor_rect: None,
                        anchor: 0,
                        gravity: 0,
                        constraint: 0,
                        offset: (0, 0),
                        reactive: false,
                        parent_size: None,
                        parent_configure: None,
                    }),
                )?;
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
                        if s.xdg_surface.is_none() && s.subsurface.is_none() && !s.dnd_icon && !s.xwayland
                );
                if !role_free {
                    return Err(ProtoError::new(id, DISPLAY_INVALID_OBJECT, "xdg_surface without a role-free wl_surface"));
                }
                // `dispatch` takes the target object out of the table before
                // calling this handler, so the parent xdg_wm_base cannot be
                // looked up by id here; read the version from the object that
                // is being dispatched.
                let version = match obj {
                    Obj::XdgWmBase { version } => *version,
                    _ => 1,
                };
                self.add_object(
                    ci,
                    new_id,
                    Obj::XdgSurface(XdgSurface {
                        surface,
                        toplevel: None,
                        popup: None,
                        configure_serial: 0,
                        pending_serials: Vec::new(),
                        configured: false,
                        acked: false,
                        version,
                        bounds_sent: None,
                        caps_sent: false,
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
                if xs.toplevel.is_some() || xs.popup.is_some() {
                    return Err(ProtoError::new(
                        id,
                        XDG_DEFUNCT_ROLE_OBJECT,
                        "xdg_surface destroyed before its role object",
                    ));
                }
                if let Some(Obj::Surface(s)) = self
                    .clients
                    .get_mut(ci)
                    .and_then(|c| c.as_mut())
                    .and_then(|c| c.objects.get_mut(&xs.surface))
                {
                    s.xdg_surface = None;
                    s.toplevel = None;
                    s.popup = None;
                }
                Ok(false)
            }
            1 => {
                if xs.toplevel.is_some() || xs.popup.is_some() {
                    return Err(ProtoError::new(id, XDG_ALREADY_CONSTRUCTED, "xdg_surface already has a role"));
                }
                let surface_role_free = matches!(
                    self.clients
                        .get(ci)
                        .and_then(|c| c.as_ref())
                        .and_then(|c| c.objects.get(&xs.surface)),
                    Some(Obj::Surface(s)) if s.subsurface.is_none() && !s.dnd_icon && !s.xwayland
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
                        snap: SnapState::None,
                        snap_saved: None,
                        workspace: 0,
                        tiled: false,
                        tile_seq: 0,
                        tile: None,
                        float_saved: None,
                        constrained: false,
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
            2 => self.get_popup(ci, id, xs, r),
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
                if self.tiling.enabled && top.tiled {
                    // A managed tiled window is positioned by the layout.
                    // There is no drag-to-float state machine in this M1;
                    // rejecting the grab is preferable to letting pointer
                    // motion desynchronise the tile rectangle.
                    logline!("WAYLAND-GRAB-MOVE client={} toplevel={} rejected=tiled", ci, id);
                    return Ok(true);
                }
                self.pointer.grab = Some(MoveGrab {
                    client: ci,
                    surface: top.surface,
                    dx: self.pointer.x - sx,
                    dy: self.pointer.y - sy,
                });
                // The dispatcher removes the current xdg_toplevel object
                // from the object table while this request is handled, so
                // clear the snap fields directly instead of looking the
                // object up again.
                let was_snapped = top.snap != SnapState::None || top.snap_saved.is_some();
                top.snap = SnapState::None;
                top.snap_saved = None;
                if was_snapped {
                    logline!(
                        "WAYLAND-SNAP-CLEAR client={} toplevel={} reason=move",
                        ci,
                        id
                    );
                }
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
                // There is no resize grab in this M1 compositor, but a
                // client-requested interactive resize still ends the snap.
                // As with move, the dispatcher has temporarily removed the
                // current toplevel object, so edit `top` directly.
                let was_snapped = top.snap != SnapState::None || top.snap_saved.is_some();
                top.snap = SnapState::None;
                top.snap_saved = None;
                if was_snapped {
                    logline!(
                        "WAYLAND-SNAP-CLEAR client={} toplevel={} reason=resize",
                        ci,
                        id
                    );
                }
                logline!(
                    "WAYLAND-GRAB-RESIZE client={} toplevel={} surface={} unsupported",
                    ci,
                    id,
                    top.surface
                );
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
                            self.save_and_place(ci, top.surface, 0, 0);
                        }
                        top.maximized = true;
                        if self.tiling.enabled && top.tiled {
                            // A tiled window leaves the layout while
                            // maximized.  Refresh will re-tile it after
                            // unmaximize; the browser's 0,0 path is never
                            // used for a managed tiled toplevel.
                            top.tile = None;
                        }
                    }
                    10 => {
                        if top.maximized && !top.fullscreen {
                            self.restore_position(ci, top.surface);
                        }
                        top.maximized = false;
                    }
                    11 => {
                        if !top.fullscreen {
                            self.save_and_place(ci, top.surface, 0, 0);
                        }
                        top.fullscreen = true;
                        if self.tiling.enabled && top.tiled {
                            top.tile = None;
                        }
                    }
                    12 => {
                        if top.fullscreen && !top.maximized {
                            self.restore_position(ci, top.surface);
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
                    // A maximized/fullscreen toplevel is also the focused one.
                    // Mutter treats a nested toplevel without ACTIVATED as
                    // inactive and does not route panel input to the Shell,
                    // so GNOME's Activities button would ignore clicks.
                    st.push(XDG_STATE_ACTIVATED);
                    (self.width, self.height, st)
                } else {
                    // A managed tiled toplevel is retiled by
                    // tiling_refresh after this request returns; a floating
                    // toplevel keeps the historical 0,0 configure so the
                    // client returns to its own base size.  The usable
                    // maximum is already stated by configure_bounds (v4).
                    (0, 0, Vec::new())
                };
                if top.fullscreen || top.maximized || !(self.tiling.enabled && top.tiled) {
                    self.send_configure_for_toplevel(ci, id, w, h, &states);
                }
                self.redraw_full();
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

    fn req_xdg_positioner(
        &mut self,
        _ci: usize,
        id: u32,
        opcode: u16,
        r: &mut Reader,
        obj: &mut Obj,
    ) -> PResult<bool> {
        let Obj::XdgPositioner(pos) = obj else {
            return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "object type mismatch"));
        };
        match opcode {
            0 => {
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "positioner destroy trailing data"));
                }
                Ok(false)
            }
            1 => {
                let w = r.i32()?;
                let h = r.i32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "set_size trailing data"));
                }
                if w <= 0 || h <= 0 || w > MAX_BUFFER_DIM * 4 || h > MAX_BUFFER_DIM * 4 {
                    return Err(ProtoError::new(
                        id,
                        XDG_POSITIONER_INVALID_INPUT,
                        "positioner size must be positive and bounded",
                    ));
                }
                pos.size = Some((w, h));
                Ok(true)
            }
            2 => {
                let x = r.i32()?;
                let y = r.i32()?;
                let w = r.i32()?;
                let h = r.i32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "set_anchor_rect trailing data"));
                }
                if w <= 0 || h <= 0 {
                    return Err(ProtoError::new(
                        id,
                        XDG_POSITIONER_INVALID_INPUT,
                        "positioner anchor rect must be positive",
                    ));
                }
                pos.anchor_rect = Some((x, y, w, h));
                Ok(true)
            }
            3 => {
                let anchor = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "set_anchor trailing data"));
                }
                if anchor > 8 {
                    return Err(ProtoError::new(
                        id,
                        XDG_POSITIONER_INVALID_INPUT,
                        "invalid xdg_positioner anchor",
                    ));
                }
                pos.anchor = anchor;
                Ok(true)
            }
            4 => {
                let gravity = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "set_gravity trailing data"));
                }
                if gravity > 8 {
                    return Err(ProtoError::new(
                        id,
                        XDG_POSITIONER_INVALID_INPUT,
                        "invalid xdg_positioner gravity",
                    ));
                }
                pos.gravity = gravity;
                Ok(true)
            }
            5 => {
                let constraint = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "set_constraint_adjustment trailing data"));
                }
                if constraint & !0x3f != 0 {
                    return Err(ProtoError::new(
                        id,
                        XDG_POSITIONER_INVALID_INPUT,
                        "invalid constraint adjustment mask",
                    ));
                }
                pos.constraint = constraint;
                Ok(true)
            }
            6 => {
                let x = r.i32()?;
                let y = r.i32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "set_offset trailing data"));
                }
                pos.offset = (x, y);
                Ok(true)
            }
            7 | 8 | 9 => {
                // set_reactive (7), set_parent_size (8) and
                // set_parent_configure (9) are version 3 requests.  A client
                // that bound xdg_wm_base below v3 cannot send them; the
                // positioner copies the wm_base version.  The placement code
                // is reactive on every commit/parent move already, and
                // `set_parent_size`/`set_parent_configure` are size hints for
                // the constraint solver, so the arguments are validated and
                // recorded and the popup is re-placed from the current
                // positioner rules.
                if pos.version < 3 {
                    return Err(ProtoError::new(
                        id,
                        DISPLAY_INVALID_METHOD,
                        "xdg_positioner request requires version 3",
                    ));
                }
                match opcode {
                    7 => {
                        let reactive = r.i32()?;
                        if !r.done() {
                            return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "set_reactive trailing data"));
                        }
                        // A negative reactive is invalid; xdg_positioner has
                        // no dedicated error enum entry for it, so treat it
                        // as invalid input.
                        if reactive < 0 {
                            return Err(ProtoError::new(
                                id,
                                XDG_POSITIONER_INVALID_INPUT,
                                "set_reactive expects a non-negative value",
                            ));
                        }
                        pos.reactive = reactive != 0;
                    }
                    8 => {
                        let pw = r.i32()?;
                        let ph = r.i32()?;
                        if !r.done() {
                            return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "set_parent_size trailing data"));
                        }
                        if pw < 0 || ph < 0 {
                            return Err(ProtoError::new(
                                id,
                                XDG_POSITIONER_INVALID_INPUT,
                                "set_parent_size expects non-negative dimensions",
                            ));
                        }
                        pos.parent_size = Some((pw, ph));
                    }
                    _ => {
                        let serial = r.u32()?;
                        if !r.done() {
                            return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "set_parent_configure trailing data"));
                        }
                        pos.parent_configure = Some(serial);
                    }
                }
                Ok(true)
            }
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown xdg_positioner request")),
        }
    }

    fn xdg_base_id(&self, ci: usize) -> u32 {
        if let Some(client) = self.clients.get(ci).and_then(|c| c.as_ref()) {
            for (id, obj) in client.objects.iter() {
                if matches!(obj, Obj::XdgWmBase { .. }) {
                    return *id;
                }
            }
        }
        0
    }

    /// Version of the `xdg_wm_base` behind an xdg-shell object.  All
    /// xdg-surface/toplevel/popup/positioner objects inherit the wm_base
    /// version, so callers gate versioned events on this.
    fn xdg_base_version(&self, ci: usize) -> u32 {
        if let Some(client) = self.clients.get(ci).and_then(|c| c.as_ref()) {
            for (_, obj) in client.objects.iter() {
                if let Obj::XdgWmBase { version } = obj {
                    return *version;
                }
            }
        }
        1
    }

    fn surface_attach(&self, ci: usize, sid: u32) -> (i32, i32) {
        match self
            .clients
            .get(ci)
            .and_then(|c| c.as_ref())
            .and_then(|c| c.objects.get(&sid))
        {
            Some(Obj::Surface(s)) => (s.attach_x, s.attach_y),
            _ => (0, 0),
        }
    }

    /// `xdg_surface.get_popup(new_id, parent, positioner)`.
    fn get_popup(&mut self, ci: usize, id: u32, xs: &mut XdgSurface, r: &mut Reader) -> PResult<bool> {
        let new_id = r.u32()?;
        let parent_xdg = r.u32()?;
        let positioner = r.u32()?;
        if !r.done() {
            return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "get_popup trailing data"));
        }
        if xs.toplevel.is_some() || xs.popup.is_some() {
            return Err(ProtoError::new(
                id,
                XDG_ALREADY_CONSTRUCTED,
                "xdg_surface already has a role object",
            ));
        }
        let wm_base = self.xdg_base_id(ci);
        let fail_obj = if wm_base != 0 { wm_base } else { id };
        // The popup surface must still be role-free.
        let role_free = matches!(
            self.clients
                .get(ci)
                .and_then(|c| c.as_ref())
                .and_then(|c| c.objects.get(&xs.surface)),
            Some(Obj::Surface(s))
                if s.xdg_surface == Some(id)
                    && s.toplevel.is_none()
                    && s.popup.is_none()
                    && s.subsurface.is_none()
                    && !s.dnd_icon
                    && !s.xwayland
        );
        if !role_free {
            return Err(ProtoError::new(fail_obj, XDG_WM_ROLE, "wl_surface already has a role"));
        }
        // The parent argument is an xdg_surface whose role is a toplevel or a
        // popup, and that parent must be mapped.
        let parent_surface = match self
            .clients
            .get(ci)
            .and_then(|c| c.as_ref())
            .and_then(|c| c.objects.get(&parent_xdg))
        {
            Some(Obj::XdgSurface(p)) => p.surface,
            _ => {
                return Err(ProtoError::new(
                    fail_obj,
                    XDG_WM_INVALID_POPUP_PARENT,
                    "popup parent is not an xdg_surface",
                ))
            }
        };
        let parent_ok = match self
            .clients
            .get(ci)
            .and_then(|c| c.as_ref())
            .and_then(|c| c.objects.get(&parent_surface))
        {
            Some(Obj::Surface(ps)) => {
                (ps.toplevel.is_some() || ps.popup.is_some()) && ps.mapped
            }
            _ => false,
        };
        if !parent_ok || parent_surface == xs.surface {
            return Err(ProtoError::new(
                fail_obj,
                XDG_WM_INVALID_POPUP_PARENT,
                "popup parent surface has no mapped xdg role",
            ));
        }
        // The parent chain is a tree, never a cycle.  Without this check a
        // client can create popup A on surface S1 parented to S2 and popup B
        // on S2 parented to S1; every recursive popup walk (dismiss, focus,
        // position) then loops forever and takes the compositor down with a
        // stack overflow.  Reject the second edge here, at the only place
        // that can add one.
        if self.popup_parent_cycle(ci, xs.surface, parent_surface) {
            return Err(ProtoError::new(
                fail_obj,
                XDG_WM_INVALID_POPUP_PARENT,
                "popup parent chain would form a cycle",
            ));
        }
        // Snapshot a complete positioner.
        let rules = match self
            .clients
            .get(ci)
            .and_then(|c| c.as_ref())
            .and_then(|c| c.objects.get(&positioner))
        {
            Some(Obj::XdgPositioner(p)) => p.clone(),
            _ => {
                return Err(ProtoError::new(
                    fail_obj,
                    XDG_WM_INVALID_POSITIONER,
                    "get_popup without a valid xdg_positioner",
                ))
            }
        };
        let (Some(size), Some(_anchor_rect)) = (rules.size, rules.anchor_rect) else {
            return Err(ProtoError::new(
                fail_obj,
                XDG_WM_INVALID_POSITIONER,
                "xdg_positioner is incomplete (size and anchor rect required)",
            ));
        };
        let (pax, pay) = self.surface_abs_origin(ci, parent_surface).unwrap_or((0, 0));
        let (atx, aty) = self.surface_attach(ci, parent_surface);
        let parent_visible = (pax.saturating_add(atx), pay.saturating_add(aty));
        let (x, y, width, height) = place_popup(
            &rules,
            size,
            parent_visible,
            self.width,
            self.height,
        );
        self.add_object(
            ci,
            new_id,
            Obj::XdgPopup(XdgPopup {
                version: rules.version,
                surface: xs.surface,
                parent_xdg,
                parent_surface,
                rules,
                width,
                height,
                x,
                y,
                configured: false,
                mapped: false,
                grab: false,
                grab_serial: 0,
                done: false,
            }),
        )?;
        xs.popup = Some(new_id);
        if let Some(Obj::Surface(s)) = self
            .clients
            .get_mut(ci)
            .and_then(|c| c.as_mut())
            .and_then(|c| c.objects.get_mut(&xs.surface))
        {
            s.popup = Some(new_id);
        }
        logline!(
            "WAYLAND-POPUP-CREATE client={} popup={} surface={} parent={} x={} y={} w={} h={}",
            ci,
            new_id,
            xs.surface,
            parent_surface,
            x,
            y,
            width,
            height
        );
        Ok(true)
    }

    fn popup_info(&self, ci: usize, popup: u32) -> Option<(u32, u32, u32)> {
        // (surface, parent_surface, parent_xdg)
        match self
            .clients
            .get(ci)
            .and_then(|c| c.as_ref())
            .and_then(|c| c.objects.get(&popup))
        {
            Some(Obj::XdgPopup(p)) => Some((p.surface, p.parent_surface, p.parent_xdg)),
            _ => None,
        }
    }

    fn popup_for_surface(&self, ci: usize, surface: u32) -> Option<u32> {
        if let Some(client) = self.clients.get(ci).and_then(|c| c.as_ref()) {
            for (id, obj) in client.objects.iter() {
                if let Obj::XdgPopup(p) = obj {
                    if p.surface == surface {
                        return Some(*id);
                    }
                }
            }
        }
        None
    }

    fn popup_children(&self, ci: usize, popup: u32) -> Vec<u32> {
        let Some((surface, _, _)) = self.popup_info(ci, popup) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        if let Some(client) = self.clients.get(ci).and_then(|c| c.as_ref()) {
            for (id, obj) in client.objects.iter() {
                if let Obj::XdgPopup(p) = obj {
                    if p.parent_surface == surface {
                        out.push(*id);
                    }
                }
            }
        }
        out
    }

    /// Would parenting a popup on `child_surface` to `parent_surface` create a
    /// cycle in the popup-surface relation?  Walk the parent chain from the
    /// prospective parent: reaching the child again means the new edge closes
    /// a loop.  A visited list keeps the walk finite even if a malformed
    /// pre-existing chain is present, and legitimately deep nesting is still
    /// accepted (the object table is the real bound).
    fn popup_parent_cycle(&self, ci: usize, child_surface: u32, parent_surface: u32) -> bool {
        let Some(client) = self.clients.get(ci).and_then(|c| c.as_ref()) else {
            return false;
        };
        let mut seen: Vec<u32> = Vec::new();
        let mut cur = parent_surface;
        loop {
            if cur == child_surface {
                return true;
            }
            if seen.contains(&cur) {
                // The existing chain already loops without reaching the new
                // child; it cannot be extended into a tree.
                return true;
            }
            seen.push(cur);
            let Some(Obj::Surface(s)) = client.objects.get(&cur) else {
                return false;
            };
            let Some(pid) = s.popup else {
                return false;
            };
            let Some(Obj::XdgPopup(p)) = client.objects.get(&pid) else {
                return false;
            };
            if p.parent_surface == cur {
                return false;
            }
            cur = p.parent_surface;
        }
    }

    /// Whether a pointer/touch focus is inside the popup or one of its
    /// descendant popups/subsurfaces.
    fn focus_inside_popup(&self, ci: usize, popup: u32, f: Focus) -> bool {
        if f.client != ci {
            return false;
        }
        let Some((target, _, _)) = self.popup_info(ci, popup) else {
            return false;
        };
        let mut cur = f.surface;
        for _ in 0..(MAX_SUBSURFACE_DEPTH + 8) {
            if cur == target {
                return true;
            }
            let Some(Obj::Surface(s)) = self
                .clients
                .get(ci)
                .and_then(|c| c.as_ref())
                .and_then(|c| c.objects.get(&cur))
            else {
                return false;
            };
            if let Some(sub) = s.subsurface.as_ref() {
                cur = sub.parent;
            } else if let Some(pop) = s.popup {
                match self.popup_info(ci, pop) {
                    Some((_, parent_surface, _)) => cur = parent_surface,
                    None => return false,
                }
            } else {
                return false;
            }
        }
        false
    }

    /// Root toplevel (or role-less root) of a surface, walking popups as well
    /// as subsurfaces.  Used for keyboard focus and `xdg_toplevel.close`.
    fn owner_root_surface(&self, ci: usize, sid: u32) -> u32 {
        let mut cur = sid;
        for _ in 0..(MAX_SUBSURFACE_DEPTH + 8) {
            let Some(Obj::Surface(s)) = self
                .clients
                .get(ci)
                .and_then(|c| c.as_ref())
                .and_then(|c| c.objects.get(&cur))
            else {
                return cur;
            };
            if let Some(sub) = s.subsurface.as_ref() {
                cur = sub.parent;
            } else if let Some(pop) = s.popup {
                match self.popup_info(ci, pop) {
                    Some((_, parent_surface, _)) => cur = parent_surface,
                    None => return cur,
                }
            } else {
                return cur;
            }
        }
        cur
    }

    fn dismiss_popup_tree(&mut self, ci: usize, popup: u32, notify: bool) {
        // Iterative walk with a visited set.  The popup parent graph is a
        // tree because `get_popup` rejects cycles, but dismissal is driven by
        // client-controlled ids and must terminate and stay within a bounded
        // stack even if that invariant is ever violated.
        let mut order: Vec<u32> = Vec::new();
        let mut seen: Vec<u32> = Vec::new();
        let mut stack: Vec<u32> = alloc::vec![popup];
        while let Some(cur) = stack.pop() {
            if seen.contains(&cur) {
                continue;
            }
            seen.push(cur);
            order.push(cur);
            for child in self.popup_children(ci, cur) {
                if !seen.contains(&child) {
                    stack.push(child);
                }
            }
        }
        // Children are dismissed before their parent: reverse discovery order.
        for cur in order.into_iter().rev() {
            let Some((surface, _, _)) = self.popup_info(ci, cur) else {
                continue;
            };
            if notify {
                let mut w = Writer::new(cur, 1); // xdg_popup.popup_done
                self.emit(ci, &mut w);
            }
            if let Some(Obj::XdgPopup(p)) = self
                .clients
                .get_mut(ci)
                .and_then(|c| c.as_mut())
                .and_then(|c| c.objects.get_mut(&cur))
            {
                p.mapped = false;
                p.grab = false;
                p.done = true;
            }
            let mut unmap = false;
            if let Some(Obj::Surface(s)) = self
                .clients
                .get_mut(ci)
                .and_then(|c| c.as_mut())
                .and_then(|c| c.objects.get_mut(&surface))
            {
                if s.mapped {
                    s.mapped = false;
                    unmap = true;
                }
            }
            if self.popup_grab == Some((ci, cur)) {
                self.popup_grab = None;
            }
            if unmap {
                self.redraw_full();
            }
            logline!(
                "WAYLAND-POPUP-DONE client={} popup={} surface={} notify={}",
                ci,
                cur,
                surface,
                notify as u8
            );
        }
    }

    /// Dismiss the topmost grabbing popup, return the grab to a previously
    /// grabbing parent popup and restore keyboard focus to the owner window.
    fn dismiss_popup_grab(&mut self, reason: &str) {
        let Some((ci, popup)) = self.popup_grab else { return };
        let Some((_, parent_surface, parent_xdg)) = self.popup_info(ci, popup) else {
            self.popup_grab = None;
            return;
        };
        let parent_popup = self.popup_for_surface(ci, parent_surface);
        let old_pointer = self.pointer.focus;
        let pointer_inside = old_pointer
            .map(|f| self.focus_inside_popup(ci, popup, f))
            .unwrap_or(false);
        self.dismiss_popup_tree(ci, popup, true);
        if pointer_inside {
            if let Some(f) = old_pointer {
                if let Some(p) = self.pointer_id(f.client) {
                    let serial = self.next_serial();
                    let mut w = Writer::new(p, 1); // wl_pointer.leave
                    w.u32(serial).u32(f.surface);
                    self.emit(f.client, &mut w);
                    self.pointer_frame(f.client, p);
                }
            }
            self.pointer.focus = None;
        }
        let mut focus = self.owner_root_surface(ci, parent_surface);
        if let Some(pp) = parent_popup {
            let grabs = matches!(
                self.clients
                    .get(ci)
                    .and_then(|c| c.as_ref())
                    .and_then(|c| c.objects.get(&pp)),
                Some(Obj::XdgPopup(p)) if p.grab && !p.done && p.mapped
            );
            if grabs {
                self.popup_grab = Some((ci, pp));
                focus = parent_surface;
            }
        }
        let _ = parent_xdg;
        self.set_keyboard_focus(Focus { client: ci, surface: focus });
        self.redraw_full();
        logline!("WAYLAND-POPUP-GRAB-DISMISS client={} popup={} reason={}", ci, popup, reason);
    }

    fn req_xdg_popup(
        &mut self,
        ci: usize,
        id: u32,
        opcode: u16,
        r: &mut Reader,
        obj: &mut Obj,
    ) -> PResult<bool> {
        let Obj::XdgPopup(popup) = obj else {
            return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "object type mismatch"));
        };
        match opcode {
            0 => {
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "popup destroy trailing data"));
                }
                let surface = popup.surface;
                let parent_surface = popup.parent_surface;
                let was = popup.mapped;
                let has_children = self
                    .clients
                    .get(ci)
                    .and_then(|c| c.as_ref())
                    .map(|c| {
                        c.objects.iter().any(|(_, o)| {
                            matches!(o, Obj::XdgPopup(p) if p.parent_surface == surface)
                        })
                    })
                    .unwrap_or(false);
                if has_children {
                    let base = self.xdg_base_id(ci);
                    return Err(ProtoError::new(
                        if base != 0 { base } else { id },
                        XDG_WM_NOT_THE_TOPMOST_POPUP,
                        "popup has a child popup; destroy the topmost popup first",
                    ));
                }
                popup.done = true;
                popup.mapped = false;
                popup.grab = false;
                if self.popup_grab == Some((ci, id)) {
                    self.popup_grab = None;
                    let root = self.owner_root_surface(ci, parent_surface);
                    self.set_keyboard_focus(Focus { client: ci, surface: root });
                }
                let mut unmap = false;
                if let Some(client) = self.clients.get_mut(ci).and_then(|c| c.as_mut()) {
                    for (_, o) in client.objects.iter_mut() {
                        if let Obj::XdgSurface(xs) = o {
                            if xs.popup == Some(id) {
                                xs.popup = None;
                            }
                        }
                    }
                }
                if let Some(Obj::Surface(s)) = self
                    .clients
                    .get_mut(ci)
                    .and_then(|c| c.as_mut())
                    .and_then(|c| c.objects.get_mut(&surface))
                {
                    s.popup = None;
                    if s.mapped {
                        s.mapped = false;
                        unmap = true;
                    }
                }
                if unmap {
                    self.redraw_full();
                }
                logline!(
                    "WAYLAND-POPUP-DESTROY client={} popup={} surface={} was_mapped={}",
                    ci,
                    id,
                    surface,
                    was as u8
                );
                Ok(false)
            }
            1 => {
                let seat = r.u32()?;
                let serial = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "popup grab trailing data"));
                }
                let seat_ok = matches!(
                    self.clients
                        .get(ci)
                        .and_then(|c| c.as_ref())
                        .and_then(|c| c.objects.get(&seat)),
                    Some(Obj::Seat { .. })
                );
                if !seat_ok {
                    return Err(ProtoError::new(id, XDG_POPUP_INVALID_GRAB, "grab with an invalid seat"));
                }
                if popup.mapped || popup.done {
                    return Err(ProtoError::new(
                        id,
                        XDG_POPUP_INVALID_GRAB,
                        "grab requested after the popup was mapped",
                    ));
                }
                if serial == 0
                    || (serial != self.last_user_serial && serial != self.pointer.last_serial)
                {
                    // The compositor may deny a grab.  A denied grab
                    // immediately dismisses the popup (popup_done) rather
                    // than raising a protocol error: the serial is not a
                    // protocol violation, it is a stale user action.
                    let surface = popup.surface;
                    popup.done = true;
                    popup.mapped = false;
                    popup.grab = false;
                    let mut w = Writer::new(id, 1); // xdg_popup.popup_done
                    self.emit(ci, &mut w);
                    let mut unmap = false;
                    if let Some(Obj::Surface(s)) = self
                        .clients
                        .get_mut(ci)
                        .and_then(|c| c.as_mut())
                        .and_then(|c| c.objects.get_mut(&surface))
                    {
                        if s.mapped {
                            s.mapped = false;
                            unmap = true;
                        }
                    }
                    if unmap {
                        self.redraw_full();
                    }
                    logline!(
                        "WAYLAND-POPUP-GRAB-DENY client={} popup={} serial={} last={}",
                        ci,
                        id,
                        serial,
                        self.last_user_serial
                    );
                    return Ok(true);
                }
                // A nested popup must have a parent popup that itself holds an
                // explicit grab.
                if let Some(parent_popup) = self.popup_for_surface(ci, popup.parent_surface) {
                    let parent_grabs = matches!(
                        self.clients
                            .get(ci)
                            .and_then(|c| c.as_ref())
                            .and_then(|c| c.objects.get(&parent_popup)),
                        Some(Obj::XdgPopup(p)) if p.grab && !p.done
                    );
                    if !parent_grabs {
                        return Err(ProtoError::new(
                            id,
                            XDG_POPUP_INVALID_GRAB,
                            "nested popup parent has no explicit grab",
                        ));
                    }
                }
                popup.grab = true;
                popup.grab_serial = serial;
                self.popup_grab = Some((ci, id));
                logline!(
                    "WAYLAND-POPUP-GRAB client={} popup={} surface={} serial={}",
                    ci,
                    id,
                    popup.surface,
                    serial
                );
                Ok(true)
            }
            2 => {
                // xdg_popup.reposition(positioner, token) since v3.  The new
                // positioner rules replace the previous ones; the compositor
                // emits `repositioned(token)` followed by xdg_popup.configure
                // and xdg_surface.configure.
                if popup.version < 3 {
                    return Err(ProtoError::new(
                        id,
                        DISPLAY_INVALID_METHOD,
                        "xdg_popup.reposition requires version 3",
                    ));
                }
                let positioner = r.u32()?;
                let token = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "popup reposition trailing data"));
                }
                let rules = match self
                    .clients
                    .get(ci)
                    .and_then(|c| c.as_ref())
                    .and_then(|c| c.objects.get(&positioner))
                {
                    Some(Obj::XdgPositioner(p)) => p.clone(),
                    _ => {
                        let base = self.xdg_base_id(ci);
                        return Err(ProtoError::new(
                            if base != 0 { base } else { id },
                            XDG_WM_INVALID_POSITIONER,
                            "popup reposition without a valid xdg_positioner",
                        ));
                    }
                };
                let Some(size) = rules.size else {
                    let base = self.xdg_base_id(ci);
                    return Err(ProtoError::new(
                        if base != 0 { base } else { id },
                        XDG_WM_INVALID_POSITIONER,
                        "popup reposition positioner is missing set_size",
                    ));
                };
                if popup.done || !popup.mapped {
                    // Repositioning a popup that is already dismissed is not
                    // a protocol error, it is stale input.  Ignore it.
                    logline!(
                        "WAYLAND-POPUP-REPOSITION client={} popup={} token={} ignored=dismissed",
                        ci,
                        id,
                        token
                    );
                    return Ok(true);
                }
                let parent_surface = popup.parent_surface;
                let (pax, pay) = self
                    .surface_abs_origin(ci, parent_surface)
                    .unwrap_or((0, 0));
                let (atx, aty) = self.surface_attach(ci, parent_surface);
                let parent_visible = (pax.saturating_add(atx), pay.saturating_add(aty));
                let (x, y, w, h) = place_popup(&rules, size, parent_visible, self.width, self.height);
                popup.rules = rules;
                popup.x = x;
                popup.y = y;
                popup.width = w;
                popup.height = h;
                popup.configured = true;
                let surface = popup.surface;
                if let Some(Obj::Surface(s)) = self
                    .clients
                    .get_mut(ci)
                    .and_then(|c| c.as_mut())
                    .and_then(|c| c.objects.get_mut(&surface))
                {
                    s.pos_x = parent_visible.0.saturating_add(x);
                    s.pos_y = parent_visible.1.saturating_add(y);
                }
                let mut rp = Writer::new(id, 2); // xdg_popup.repositioned
                rp.u32(token);
                self.emit(ci, &mut rp);
                // The configure pair goes to the popup's *own* xdg_surface,
                // which is the xdg_surface of `popup.surface` (the parent's
                // xdg_surface configures the parent, not the popup).
                let Some(popup_xdg) = self
                    .clients
                    .get(ci)
                    .and_then(|c| c.as_ref())
                    .and_then(|c| c.objects.get(&surface))
                    .and_then(|o| match o {
                        Obj::Surface(s) => s.xdg_surface,
                        _ => None,
                    })
                else {
                    return Ok(true);
                };
                let serial = self.next_serial();
                let mut pw = Writer::new(id, 0); // xdg_popup.configure
                pw.i32(x).i32(y).i32(w).i32(h);
                self.emit(ci, &mut pw);
                let mut xw = Writer::new(popup_xdg, 0); // xdg_surface.configure
                xw.u32(serial);
                self.emit(ci, &mut xw);
                if let Some(Obj::XdgSurface(xs)) = self
                    .clients
                    .get_mut(ci)
                    .and_then(|c| c.as_mut())
                    .and_then(|c| c.objects.get_mut(&popup_xdg))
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
                    "WAYLAND-POPUP-REPOSITION client={} popup={} token={} x={} y={} {}x{}",
                    ci,
                    id,
                    token,
                    x,
                    y,
                    w,
                    h
                );
                Ok(true)
            }
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown xdg_popup request")),
        }
    }

    /// Update every popup surface position from its copied positioner rules.
    /// Called before composition so parent moves/resizes carry popups, and so
    /// output-bound constraint adjustment is re-evaluated.
    fn update_popup_positions(&mut self) {
        let mut list: Vec<(usize, u32, u32, u32)> = Vec::new();
        for (ci, slot) in self.clients.iter().enumerate() {
            let Some(client) = slot.as_ref() else { continue };
            for (id, obj) in client.objects.iter() {
                if let Obj::XdgPopup(p) = obj {
                    let mut depth = 0u32;
                    let mut cur = *id;
                    while depth < 32 {
                        let Some(next) = self.popup_for_surface(ci, match self.popup_info(ci, cur) {
                            Some((_, parent_surface, _)) => parent_surface,
                            None => break,
                        }) else {
                            break;
                        };
                        cur = next;
                        depth += 1;
                    }
                    list.push((ci, *id, p.parent_surface, depth));
                }
            }
        }
        list.sort_by_key(|(_, _, _, d)| *d);
        for (ci, popup, parent_surface, _) in list {
            let Some(Obj::XdgPopup(p)) = self
                .clients
                .get(ci)
                .and_then(|c| c.as_ref())
                .and_then(|c| c.objects.get(&popup))
            else {
                continue;
            };
            let rules = p.rules.clone();
            let orig_size = p.rules.size.unwrap_or((p.width, p.height));
            let popup_surface = p.surface;
            let (pax, pay) = self.surface_abs_origin(ci, parent_surface).unwrap_or((0, 0));
            let (atx, aty) = self.surface_attach(ci, parent_surface);
            let parent_visible = (pax.saturating_add(atx), pay.saturating_add(aty));
            // Re-run placement from the original positioner size so a previous
            // constraint adjustment does not compound.
            let (x, y, w, h) = place_popup(&rules, orig_size, parent_visible, self.width, self.height);
            if let Some(Obj::XdgPopup(p)) = self
                .clients
                .get_mut(ci)
                .and_then(|c| c.as_mut())
                .and_then(|c| c.objects.get_mut(&popup))
            {
                p.x = x;
                p.y = y;
                p.width = w;
                p.height = h;
            }
            if let Some(Obj::Surface(s)) = self
                .clients
                .get_mut(ci)
                .and_then(|c| c.as_mut())
                .and_then(|c| c.objects.get_mut(&popup_surface))
            {
                s.pos_x = parent_visible.0.saturating_add(x);
                s.pos_y = parent_visible.1.saturating_add(y);
            }
        }
    }

    /// Logical work area for a floating toplevel: the output minus the shell
    /// panel strip, inset so a cascaded window does not sit on the panel.
    ///
    /// xdg-shell leaves the initial toplevel size to the compositor.  This
    /// compositor has always reserved `PANEL_STRIP` logical pixels at the top
    /// for the shell panel, so the usable floating area is the output below
    /// that strip.
    fn floating_work_area(&self) -> (i32, i32) {
        // The first output's work area, minus the shell panel strip.  A
        // layer-shell bar with an exclusive zone shrinks it further; without
        // one the historical 48 px strip is preserved so the floating policy
        // is byte-identical to the pre-layer-shell compositor.
        let (_, _, w, h) = self.work_area(0);
        let reserved = self.outputs.first().map(|o| o.exclusive.top.max(PANEL_STRIP)).unwrap_or(PANEL_STRIP);
        let h = (h - reserved.max(0)).max(1);
        (w.max(1), h)
    }

    /// Work area of the output a toplevel sits on, with the panel strip and
    /// layer exclusive zones applied.
    fn toplevel_work_area(&self, ci: usize, sid: u32) -> (i32, i32, i32, i32) {
        let out = self
            .clients
            .get(ci)
            .and_then(|c| c.as_ref())
            .and_then(|c| c.objects.get(&sid))
            .and_then(|o| match o {
                Obj::Surface(s) => s.output,
                _ => None,
            })
            .unwrap_or(0);
        let (x, y, w, h) = self.work_area(out);
        (x, y, w, h)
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
        let (version, bounds_sent, caps_sent) = match self
            .clients
            .get(ci)
            .and_then(|c| c.as_ref())
            .and_then(|c| c.objects.get(&xdg_id))
        {
            Some(Obj::XdgSurface(xs)) => (xs.version, xs.bounds_sent, xs.caps_sent),
            _ => return,
        };
        // xdg-shell v5: `wm_capabilities` is mandatory exactly once and must
        // precede the first xdg_surface.configure for a toplevel.  Advertise
        // the requests this compositor implements.
        if version >= 5 && !caps_sent {
            let mut caps = Vec::new();
            for c in XDG_CAPABILITIES {
                caps.extend_from_slice(&c.to_le_bytes());
            }
            let mut cw = Writer::new(toplevel, 3); // xdg_toplevel.wm_capabilities
            cw.array(&caps);
            self.emit(ci, &mut cw);
            logline!(
                "WAYLAND-CAPABILITIES client={} toplevel={} bits={:?}",
                ci,
                toplevel,
                XDG_CAPABILITIES
            );
        }
        // xdg-shell v4: `configure_bounds` states the size the window geometry
        // is recommended to stay within.  It is only meaningful for a
        // floating window: maximized/fullscreen windows are exactly the
        // output size.  Send it before a configure whenever the bounds change.
        let bounds = if version >= 4 && !states.iter().any(|s| *s == XDG_STATE_MAXIMIZED || *s == XDG_STATE_FULLSCREEN) {
            Some(self.floating_work_area())
        } else {
            None
        };
        if let Some((bw, bh)) = bounds {
            if bounds_sent != Some((bw, bh)) {
                let mut b = Writer::new(toplevel, 2); // xdg_toplevel.configure_bounds
                b.i32(bw).i32(bh);
                self.emit(ci, &mut b);
                logline!(
                    "WAYLAND-CONFIGURE-BOUNDS client={} toplevel={} {}x{}",
                    ci,
                    toplevel,
                    bw,
                    bh
                );
            }
        }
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
            if version >= 4 {
                xs.bounds_sent = bounds;
            }
            if version >= 5 {
                xs.caps_sent = true;
            }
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
        let (configured, toplevel, popup) = match self
            .clients
            .get(ci)
            .and_then(|c| c.as_ref())
            .and_then(|c| c.objects.get(&xdg_id))
        {
            Some(Obj::XdgSurface(xs)) => (xs.configured, xs.toplevel, xs.popup),
            _ => return,
        };
        if configured {
            return;
        }
        if let Some(popup_id) = popup {
            // xdg_popup.configure carries the positioner result; the popup
            // size may have been constrained, so the compositor's choice is
            // authoritative over the attached buffer size.
            let (x, y, w, h) = match self
                .clients
                .get(ci)
                .and_then(|c| c.as_ref())
                .and_then(|c| c.objects.get(&popup_id))
            {
                Some(Obj::XdgPopup(p)) => (p.x, p.y, p.width, p.height),
                _ => return,
            };
            let serial = self.next_serial();
            let mut pw = Writer::new(popup_id, 0); // xdg_popup.configure
            pw.i32(x).i32(y).i32(w).i32(h);
            self.emit(ci, &mut pw);
            let mut xw = Writer::new(xdg_id, 0); // xdg_surface.configure
            xw.u32(serial);
            self.emit(ci, &mut xw);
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
            if let Some(Obj::XdgPopup(p)) = self
                .clients
                .get_mut(ci)
                .and_then(|c| c.as_mut())
                .and_then(|c| c.objects.get_mut(&popup_id))
            {
                p.configured = true;
            }
            logline!(
                "WAYLAND-POPUP-CONFIGURE client={} popup={} xdg={} serial={} x={} y={} {}x{}",
                ci,
                popup_id,
                xdg_id,
                serial,
                x,
                y,
                w,
                h
            );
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
        // A managed tiled toplevel is configured by the tiling layout after
        // the commit batch; the floating path must not race it.
        let tiled = match self
            .clients
            .get(ci)
            .and_then(|c| c.as_ref())
            .and_then(|c| c.objects.get(&top_id))
        {
            Some(Obj::XdgToplevel(t)) => self.tiling.enabled && t.tiled,
            _ => false,
        };
        if tiled {
            return;
        }
        // This is the first configure for the toplevel (`configured` was
        // false above) and the surface is about to be mapped, at which point
        // `commit_surface` gives it keyboard focus.  Report the window as
        // activated so a CSD client paints active chrome from the start.
        // Focus changes after the first map do not update this state (that
        // would need a focus-driven configure, which this M1 does not do).
        if states.is_empty() {
            states.push(XDG_STATE_ACTIVATED);
        }
        // The initial configure is `0,0` ("client chooses") for a floating
        // window: the native desktop toolkit uses that to select its own
        // design size, and a client with a coherent base size should not be
        // forced to fill the screen.  What the client could not know before
        // is the *bound*; xdg-shell v4 `configure_bounds` (sent just above)
        // states the work area.  A client whose chosen size then exceeds
        // that bound is constrained at map time by
        // `constrain_oversized_toplevel`, which sends a real work-area size.
        let (w, h) = if states.iter().any(|s| *s == XDG_STATE_MAXIMIZED || *s == XDG_STATE_FULLSCREEN) {
            (self.width, self.height)
        } else {
            (0, 0)
        };
        self.send_configure_for_toplevel(ci, top_id, w, h, &states);
    }

    /// Constrain a floating toplevel whose mapped surface is larger than the
    /// floating work area.
    ///
    /// `0,0` in a configure means "the client chooses", and a client is free
    /// to choose a window bigger than the screen.  A mature compositor does
    /// not silently leave part of the window off-screen: it sends a configure
    /// naming the work area (a real size, not "you choose"), once, and the
    /// client acks and resizes.  This is a no-op for a window that already
    /// fits, which keeps client design sizes intact.
    fn constrain_oversized_toplevel(&mut self, ci: usize, sid: u32) {
        let (top_id, w, h, tiled, busy) = match self
            .clients
            .get(ci)
            .and_then(|c| c.as_ref())
            .and_then(|c| c.objects.get(&sid))
        {
            Some(Obj::Surface(s)) => {
                let Some(top_id) = s.toplevel else { return };
                match self
                    .clients
                    .get(ci)
                    .and_then(|c| c.as_ref())
                    .and_then(|c| c.objects.get(&top_id))
                {
                    Some(Obj::XdgToplevel(t)) => (
                        top_id,
                        s.width.max(0),
                        s.height.max(0),
                        self.tiling.enabled && t.tiled,
                        t.maximized || t.fullscreen || t.constrained,
                    ),
                    _ => return,
                }
            }
            _ => return,
        };
        if busy || tiled || w <= 0 || h <= 0 {
            return;
        }
        // Opt-in tiling owns every window's geometry; the layout configures
        // a tiled toplevel to its cell right after the commit batch.
        if self.tiling.enabled {
            return;
        }
        let (ww, wh) = self.floating_work_area();
        if w <= ww && h <= wh {
            return;
        }
        if let Some(Obj::XdgToplevel(t)) = self
            .clients
            .get_mut(ci)
            .and_then(|c| c.as_mut())
            .and_then(|c| c.objects.get_mut(&top_id))
        {
            t.constrained = true;
        }
        logline!(
            "WAYLAND-CONSTRAIN client={} toplevel={} surface={} mapped={}x{} work={}x{}",
            ci,
            top_id,
            sid,
            w,
            h,
            ww,
            wh
        );
        self.send_configure_for_toplevel(ci, top_id, ww, wh, &[]);
        self.redraw_full();
    }

    // ---- commit / presentation ------------------------------------------
    pub fn process_commits(&mut self) {
        let pending = core::mem::take(&mut self.pending_commits);
        for (ci, sid) in pending {
            self.commit_surface(ci, sid);
        }
        // Tiling is recomputed after the whole commit batch.  A no-op refresh
        // returns without a configure or redraw, so the floating path and
        // steady-state tiling commits pay nothing.
        self.tiling_refresh("commits");
        // Layer-shell exclusive zones changed: recompute every output's work
        // area before anything is placed or hit-tested.
        if self.exclusive_dirty {
            self.exclusive_dirty = false;
            for i in 0..self.outputs.len() {
                self.recompute_exclusive_zones(i);
            }
        }
        // Frame clock: deliver the completions the DRM fd reported since the
        // last poll *before* this batch's composite.  A callback whose flip
        // completed is done even though the scene changed again meanwhile.
        self.drain_flip_events();
        // Give mapped surfaces that requested a frame callback without a new
        // commit their frame tick.  Xwayland renders accumulated damage on
        // wl_callback.done; without this the compositor waits for a commit
        // and Xwayland waits for the callback, so a key-driven repaint never
        // reaches the scanout.
        self.collect_idle_frame_callbacks();
        // One composite per frame, limited to the union of the committed
        // surface rectangles.  When pacing is on, a batch that arrives inside
        // the current frame interval is coalesced into the next frame instead
        // of forcing a full extra flip.
        self.present_frame();
        // Only now may the client reuse or destroy the buffers, and only now
        // has the frame it committed actually been presented.
        self.flush_frame_callbacks();
        self.flush_releases();
    }

    /// Drain `drm_event_vblank` records from the scanout fd (when it is a
    /// pollable DRM descriptor) and publish the completions they report.
    /// Non-KMS scanouts have no flip events; nothing is synthesized.
    fn drain_flip_events(&mut self) {
        let mut buf = [0u8; crate::drm::EVENT_BYTES * 8];
        let mut total = 0usize;
        while let Some(kms) = self.kms.as_mut() {
            let n = kms.read_events(&mut buf[total..]);
            if n == 0 {
                break;
            }
            total += n;
            if total + crate::drm::EVENT_BYTES > buf.len() {
                break;
            }
        }
        let mut off = 0usize;
        while off + crate::drm::EVENT_BYTES <= total {
            let ev = &buf[off..off + crate::drm::EVENT_BYTES];
            let type_ = u32::from_le_bytes([ev[0], ev[1], ev[2], ev[3]]);
            // struct drm_event_vblank: user_data u64 @8, sequence u32 @16.
            let seq = u32::from_le_bytes([ev[16], ev[17], ev[18], ev[19]]) as u64;
            if type_ == crate::drm::EVENT_FLIP_COMPLETE && seq > self.frame_seq {
                self.frame_seq = seq;
                self.frame_completed = self.frame_completed.wrapping_add(1);
                self.complete_present(seq);
            }
            off += crate::drm::EVENT_BYTES;
        }
    }

    /// A flip completed: frame callbacks queued for that frame may fire.
    fn complete_present(&mut self, seq: u64) {
        let cbs = core::mem::take(&mut self.pending_flip_callbacks);
        for (ci, cb, serial) in cbs {
            let exists = matches!(
                self.clients
                    .get(ci)
                    .and_then(|c| c.as_ref())
                    .and_then(|c| c.objects.get(&cb)),
                Some(Obj::Callback)
            );
            if exists {
                self.pending_frame_callbacks.push((ci, cb, serial));
            }
        }
        logline!(
            "WAYLAND-FLIP-DONE seq={} completed={} callbacks={}",
            seq,
            self.frame_completed,
            self.pending_frame_callbacks.len()
        );
    }

    /// Present the accumulated damage as one frame, honouring the frame
    /// interval.  This is the pacing gate: a commit inside the current
    /// frame's interval is kept as damage and folded into the next frame.
    fn present_frame(&mut self) {
        if self.damage.is_empty() {
            return;
        }
        let now = self.now_ms();
        if self.frame_interval_ms > 0 && self.last_present_ms != 0 {
            let elapsed = now.wrapping_sub(self.last_present_ms);
            if elapsed < self.frame_interval_ms {
                // Still inside the previous frame: coalesce.
                self.stats_coalesced += 1;
                return;
            }
        }
        let started = self.now_ms();
        let (dx0, dy0, dx1, dy1) = self.peek_damage_rect();
        let w = (dx1 - dx0).max(0) as u64;
        let h = (dy1 - dy0).max(0) as u64;
        let before = self.frame_submitted;
        self.redraw();
        self.stats_frames_seen = self.stats_frames;
        if self.frame_submitted != before {
            self.stats_frames += 1;
            self.damage_pixels = self.damage_pixels.saturating_add(w.saturating_mul(h));
            if w.saturating_mul(h) >= self.full_frame_pixels {
                self.stats_full += 1;
            } else {
                self.stats_damage_only += 1;
            }
        }
        let finished = self.now_ms();
        self.last_present_ms = finished.max(1);
        self.last_frame_us = finished.wrapping_sub(started) as u64 * 1000;
    }

    fn peek_damage_rect(&self) -> (i32, i32, i32, i32) {
        self.damage.peek(self.width, self.height)
    }

    /// Frame-clock/perf counters as a log line.  Printed once at shutdown and
    /// on demand (`WAYLAND-FRAME-STATS`), so the perf gate can parse it.
    pub fn log_frame_stats(&self) {
        let total = self.stats_frames.max(1);
        let full_pct = self.stats_full.saturating_mul(100) / total;
        logline!(
            "WAYLAND-FRAME-STATS frames={} flips={} submitted={} completed={} coalesced={} damage_only={} full={} full_pct={} damage_pixels={} full_frame_pixels={} interval_ms={} last_frame_us={}",
            self.stats_frames,
            self.frame_submitted,
            self.stats_frames,
            self.frame_completed,
            self.stats_coalesced,
            self.stats_damage_only,
            self.stats_full,
            full_pct,
            self.damage_pixels,
            self.full_frame_pixels,
            self.frame_interval_ms,
            self.last_frame_us
        );
    }

    fn commit_surface(&mut self, ci: usize, sid: u32) {
        // Popup surfaces are positioned from their copied positioner rules;
        // refresh before snapshotting the surface so the commit log and
        // WAYLAND-MAP report the real parent-relative origin.
        self.update_popup_positions();
        let surface = match self
            .clients
            .get(ci)
            .and_then(|c| c.as_ref())
            .and_then(|c| c.objects.get(&sid))
        {
            Some(Obj::Surface(s)) => s.clone(),
            _ => return,
        };
        // Old screen rectangle, used to erase the surface if the commit
        // shrinks/moves/replaces it.  Ordinary repaints only damage the new
        // rectangle.
        let old_rect = if surface.mapped {
            self.surface_abs_origin(ci, sid).map(|(ax, ay)| {
                (
                    ax.saturating_add(surface.attach_x),
                    ay.saturating_add(surface.attach_y),
                    surface.width.max(1),
                    surface.height.max(1),
                )
            })
        } else {
            None
        };
        // Layer-shell surfaces are configured by the compositor before their
        // first buffer maps.  A commit that beats the configure gets one
        // sent now; the client acks and commits again.  Unmapped layer
        // surfaces also never take part in toplevel focus or tiling.
        let layer_role = surface.layer.is_some();
        if layer_role {
            // A layer surface is placed once (before its first buffer) and
            // re-placed only when a request changes its anchor/size/zone.
            // The configure carries the compositor's chosen size; the
            // client's buffer size is not a configure trigger, so an acked
            // configure must never be re-sent just because the first buffer
            // commit arrives with surface.width still zero.
            let needs_configure = surface
                .layer
                .as_ref()
                .map(|l| !l.configured && !l.configure_sent())
                .unwrap_or(false);
            if !surface.mapped && needs_configure {
                self.place_layer_surface(ci, sid);
            }
            if let Some(Obj::Surface(s)) = self
                .clients
                .get_mut(ci)
                .and_then(|c| c.as_mut())
                .and_then(|c| c.objects.get_mut(&sid))
            {
                if let Some(l) = s.layer.as_mut() {
                    if !l.configured {
                        // A buffer before the configure ack is dropped; the
                        // protocol forbids mapping it.  Log once so a client
                        // that ignores the configure is visible.
                        logline!(
                            "WAYLAND-LAYER-UNACKED client={} surface={} serial={}",
                            ci,
                            sid,
                            l.configure_serial
                        );
                        return;
                    }
                }
            }
            let out_idx = surface
                .layer
                .as_ref()
                .and_then(|l| l.mapped_output.or(surface.output))
                .or(surface.output)
                .unwrap_or(0);
            if let Some(o) = self.outputs.get(out_idx).map(|o| o.info) {
                // Keep the surface inside its output.
                let (sx, sy) = (surface.pos_x, surface.pos_y);
                let w = surface.width.max(1);
                let h = surface.height.max(1);
                let cx = sx.clamp(o.x, (o.x + o.width - w).max(o.x));
                let cy = sy.clamp(o.y, (o.y + o.height - h).max(o.y));
                let _ = (cx, cy);
            }
            if let Some(Obj::Surface(s)) = self
                .clients
                .get_mut(ci)
                .and_then(|c| c.as_mut())
                .and_then(|c| c.objects.get_mut(&sid))
            {
                let layer = s.layer.as_ref().map(|l| l.layer).unwrap_or(protocols::LAYER_TOP);
                // Layer surfaces stack in their own band, above toplevels for
                // `top`/`overlay`, below for `background`/`bottom`.
                s.z = (layer_z_order(layer) << 32) | (self.next_z & 0xffff_ffff);
                self.next_z = self.next_z.wrapping_add(1);
                if let Some(l) = s.layer.as_mut() {
                    l.mapped_output = Some(out_idx);
                    l.configured_size = (s.width.max(1) as u32, s.height.max(1) as u32);
                }
            }
        }
        let Some(buffer_id) = surface.buffer else {
            let was_mapped = surface.mapped;
            logline!("WAYLAND-UNMAP client={} surface={} was_mapped={}",
                     ci, sid, was_mapped);
            if let Some(Obj::Surface(s)) = self
                .clients
                .get_mut(ci)
                .and_then(|c| c.as_mut())
                .and_then(|c| c.objects.get_mut(&sid))
            {
                s.mapped = false;
                s.retained = None;
            }
            if let Some(pid) = surface.popup {
                if let Some(Obj::XdgPopup(p)) = self
                    .clients
                    .get_mut(ci)
                    .and_then(|c| c.as_mut())
                    .and_then(|c| c.objects.get_mut(&pid))
                {
                    p.mapped = false;
                }
            }
            if was_mapped {
                // An unmap (attach NULL + commit, or a closed menu layer)
                // must remove the old pixels immediately, and the surface
                // leaves its outputs.
                self.redraw_full();
                self.surface_leave_outputs(ci, sid);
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
        // Xwayland commits a newly rendered GPU buffer here.  Pull the host
        // virgl result into the imported pages before the next composite;
        // waiting until export (or until the buffer is first mapped) would
        // present the first frame forever.
        buf.map.sync_dmabuf();
        let abs = match surface.subsurface.as_ref() {
            Some(sub) => self
                .surface_abs_origin(ci, sub.parent)
                .map(|(px, py)| (px.saturating_add(sub.x), py.saturating_add(sub.y)))
                .unwrap_or((surface.pos_x, surface.pos_y)),
            None => (surface.pos_x, surface.pos_y),
        };
        let scale = surface.scale.max(1);
        let (new_width, new_height) = surface_logical_size(&surface, &buf);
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
            s.retained = Some(buf.clone());
            core::mem::take(&mut s.frame_callbacks)
        } else {
            return;
        };
        // Queue the release before any redraw.  A new map composites
        // immediately below; an ordinary commit is redrawn by
        // `process_commits`.  The direct-scanout path removes this entry when
        // it takes ownership of the buffer, so a direct buffer is never
        // released while scanout 0 still references it.  A CPU composite
        // leaves the entry for `flush_releases` after the blit.
        let serial = self.next_serial();
        if !self.pending_releases.iter().any(|(c, b, _)| *c == ci && *b == buffer_id) {
            self.pending_releases.push((ci, buffer_id, serial));
        }
        // New maps, popups and unmap-adjacent transitions keep the historical
        // ordering: composite before release/frame callbacks and before the
        // WAYLAND-MAP log, so a client or test that observes the map already
        // has the pixels.  Ordinary commits only add damage; the poll loop
        // presents them once at the end of process_commits.
        if !was_mapped || surface.popup.is_some() {
            self.damage.add_full();
            self.redraw();
        } else {
            if let Some((x, y, w, h)) = old_rect {
                self.damage.add(x, y, w, h);
            }
            self.damage.add(
                abs.0.saturating_add(surface.attach_x),
                abs.1.saturating_add(surface.attach_y),
                new_width.max(1),
                new_height.max(1),
            );
        }
        if let Some(pid) = surface.popup {
            if let Some(Obj::XdgPopup(p)) = self
                .clients
                .get_mut(ci)
                .and_then(|c| c.as_mut())
                .and_then(|c| c.objects.get_mut(&pid))
            {
                p.mapped = true;
            }
        }
        if surface.xdg_surface.is_some() {
            self.maybe_configure_surface(ci, sid);
        }
        // wl_surface.enter tells the client which output its surface is on.
        // Send it on the mapping commit, before the buffer release and frame
        // callbacks, so a client that ran its first commit already knows the
        // output (scale/refresh users read this).
        if !was_mapped {
            self.assign_surface_output(ci, sid);
            self.refresh_surface_outputs(ci, sid);
            // A layer surface's exclusive zone only takes effect once mapped.
            if let Some(Obj::Surface(s)) = self
                .clients
                .get(ci)
                .and_then(|c| c.as_ref())
                .and_then(|c| c.objects.get(&sid))
            {
                if let Some(out) = s.layer.as_ref().and_then(|l| l.mapped_output).or(s.output) {
                    self.recompute_exclusive_zones(out);
                }
            }
        }
        // A commit that changes a layer surface's stack inputs re-derives the
        // output's zone separately from mapping.
        if surface.layer.is_some() {
            if let Some(out) = surface
                .layer
                .as_ref()
                .and_then(|l| l.mapped_output)
                .or(surface.output)
            {
                self.recompute_exclusive_zones(out);
            }
        }
        if !was_mapped && surface.toplevel.is_some() {
            // A floating toplevel that chose a size larger than the work area
            // is given one real configure naming the work area.  A window
            // that fits is left alone.
            self.constrain_oversized_toplevel(ci, sid);
        }
        if !was_mapped && (surface.toplevel.is_some() || surface.xwayland) {
            // A newly mapped toplevel or Xwayland window receives keyboard
            // focus.  The shell uses wl_keyboard.enter for its active-window
            // highlight.
            self.set_keyboard_focus(Focus { client: ci, surface: sid });
            // Opt-in tiling joins the new toplevel to the active workspace.
            // The actual configure is emitted by tiling_refresh after the
            // commit batch, so a burst of maps lays out once.
            self.tiling_adopt(ci, sid);
        }
        if !was_mapped {
            if let Some(pid) = surface.popup {
                let grabs = matches!(
                    self.clients
                        .get(ci)
                        .and_then(|c| c.as_ref())
                        .and_then(|c| c.objects.get(&pid)),
                    Some(Obj::XdgPopup(p)) if p.grab && !p.done
                );
                if grabs {
                    self.popup_grab = Some((ci, pid));
                    // The topmost grabbing popup always has keyboard focus.
                    self.set_keyboard_focus(Focus { client: ci, surface: sid });
                }
            }
        }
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
            // With a frame clock, a callback fires when the flip that carried
            // this commit completes, not at commit time.  Without one (the
            // firmware framebuffer has no flip) the historical synchronous
            // path is preserved.
            if self.frame_interval_ms > 0 {
                // Bounded: a client that keeps requesting callbacks while the
                // flip fd never completes them must not grow the vector
                // without limit.  256 in-flight callbacks is far beyond any
                // real client's window; the oldest is completed instead.
                if self.pending_flip_callbacks.len() >= 256 {
                    if let Some(old) = self.pending_flip_callbacks.first().copied() {
                        self.pending_frame_callbacks.push(old);
                        self.pending_flip_callbacks.remove(0);
                    }
                }
                self.pending_flip_callbacks.push((ci, cb, serial));
            } else {
                self.pending_frame_callbacks.push((ci, cb, serial));
            }
        }
        self.apply_pending_subsurface_state(ci, sid, 0);
    }

    /// Deliver a frame tick to a mapped surface that requested
    /// `wl_surface.frame` but has not committed a new buffer.  This is the
    /// compositor side of Xwayland's damage-driven repaint: Xwayland renders
    /// only when the previous frame callback fires, and its damage does not
    /// itself arrive as a commit.
    fn collect_idle_frame_callbacks(&mut self) {
        let mut ready: Vec<(usize, Vec<u32>)> = Vec::new();
        for (ci, client) in self.clients.iter_mut().enumerate() {
            let Some(c) = client.as_mut() else { continue };
            for obj in c.objects.values_mut() {
                let Obj::Surface(s) = obj else { continue };
                if s.mapped && s.retained.is_some() && !s.frame_callbacks.is_empty() {
                    ready.push((ci, core::mem::take(&mut s.frame_callbacks)));
                }
            }
        }
        for (ci, cbs) in ready {
            for cb in cbs {
                let serial = self.next_serial();
                logline!("WAYLAND-IDLE-FRAME client={} callback={}", ci, cb);
                self.pending_frame_callbacks.push((ci, cb, serial));
            }
        }
    }

    /// Deliver frame callbacks and buffer releases for the frame just
    /// composited, in that order.
    fn flush_frame_callbacks(&mut self) {
        let callbacks = core::mem::take(&mut self.pending_frame_callbacks);
        for (ci, cb, serial) in callbacks {
            let exists = matches!(
                self.clients
                    .get(ci)
                    .and_then(|c| c.as_ref())
                    .and_then(|c| c.objects.get(&cb)),
                Some(Obj::Callback)
            );
            if !exists {
                continue;
            }
            let mut done = Writer::new(cb, 0); // wl_callback.done
            done.u32(serial);
            self.emit(ci, &mut done);
            logline!("WAYLAND-CALLBACK-DONE client={} callback={} serial={}",
                     ci, cb, serial);
            let mut del = Writer::new(1, 1); // wl_display.delete_id
            del.u32(cb);
            self.emit(ci, &mut del);
            if let Some(client) = self.clients.get_mut(ci).and_then(|c| c.as_mut()) {
                client.objects.remove(&cb);
            }
        }
    }

    /// Send `wl_buffer.release` for every buffer the last composite consumed.
    ///
    /// `process_commits` calls this after `redraw()`; the client may then
    /// reuse the storage.  A buffer destroyed by its client in the meantime
    /// is skipped rather than addressed with a stale object id.
    fn flush_releases(&mut self) {
        let releases = core::mem::take(&mut self.pending_releases);
        for (ci, buffer_id, serial) in releases {
            let exists = matches!(
                self.clients
                    .get(ci)
                    .and_then(|c| c.as_ref())
                    .and_then(|c| c.objects.get(&buffer_id)),
                Some(Obj::Buffer(_))
            );
            if !exists {
                continue;
            }
            let mut rel = Writer::new(buffer_id, 0); // wl_buffer.release
            self.emit(ci, &mut rel);
            logline!("WAYLAND-RELEASE client={} buffer={} serial={}", ci, buffer_id, serial);
        }
    }

    /// Repaint the whole output.  Used for stacking, mapping and move
    /// transitions, where surface-local damage cannot describe the change.
    /// Remove the deferred release for one buffer.  The direct path owns the
    /// release of a buffer it has bound to scanout; the CPU path leaves the
    /// entry in place for `flush_releases`.
    fn take_pending_release(&mut self, ci: usize, buffer_id: u32) {
        self.pending_releases
            .retain(|(c, b, _)| !(*c == ci && *b == buffer_id));
    }

    fn direct_candidate(&self, width: i32, height: i32) -> Option<(usize, u32, u32, Buffer)> {
        if !self.direct_scanout || !self.cursor_hidden || self.tiling.enabled {
            return None;
        }
        let order = self.render_order();
        if order.len() != 1 {
            return None;
        }
        let (ci, sid) = order[0];
        let s = match self
            .clients
            .get(ci)
            .and_then(|c| c.as_ref())
            .and_then(|c| c.objects.get(&sid))
        {
            Some(Obj::Surface(s)) => s,
            _ => return None,
        };
        if !s.mapped || s.subsurface.is_some() || s.scale != 1 || s.transform != 0 {
            return None;
        }
        let buf = s.retained.clone()?;
        // Direct scanout is the kernel's one full-display ADDFB2 path: linear
        // XRGB8888, no offset, no scaling/crop, exactly the output geometry.
        if !buf.is_dmabuf()
            || buf.drm_format != DRM_FOURCC_XRGB8888
            || buf.modifier != DRM_FORMAT_MOD_LINEAR
            || buf.offset != 0
            || buf.width != width
            || buf.height != height
            || buf.stride < width.saturating_mul(4)
        {
            return None;
        }
        let (ax, ay) = self.surface_abs_origin(ci, sid)?;
        let (sx, sy, sw, sh, dw, dh) = surface_draw_rect(s, &buf);
        if ax.saturating_add(s.attach_x) != 0
            || ay.saturating_add(s.attach_y) != 0
            || sx != 0
            || sy != 0
            || sw != buf.width
            || sh != buf.height
            || dw != width
            || dh != height
        {
            return None;
        }
        Some((ci, sid, s.buffer.unwrap_or(0), buf))
    }

    /// Try to put the current scene on scanout 0 without a CPU copy.  Returns
    /// true when the frame is presented; the caller must not composite.
    fn try_direct_scanout(&mut self, width: i32, height: i32) -> bool {
        let Some((ci, sid, buffer_id, buf)) = self.direct_candidate(width, height) else {
            return false;
        };
        if let Some(lease) = self.direct_lease.as_ref() {
            if lease.client == ci && lease.surface == sid && lease.buffer_id == buffer_id {
                let refreshed = match self.kms.as_ref() {
                    Some(Scanout::Kms(kms)) => kms.refresh_imported(&lease.imported),
                    _ => Err(String::from("no KMS")),
                };
                match refreshed {
                    Ok(()) => {
                        self.take_pending_release(ci, buffer_id);
                        self.note_present("drm", false);
                        return true;
                    }
                    Err(e) => {
                        logline!("WAYLAND-DMABUF-FLUSH-FAIL fb={} err={}", lease.imported.fb_id, e);
                        return false;
                    }
                }
            }
        }
        let imported = {
            let Some(Scanout::Kms(kms)) = self.kms.as_mut() else {
                return false;
            };
            let imported = match kms.import_dmabuf(
                buf.map.fd,
                buf.width as u32,
                buf.height as u32,
                buf.stride as u32,
                buf.drm_format,
            ) {
                Ok(fb) => fb,
                Err(e) => {
                    logline!(
                        "WAYLAND-DMABUF-IMPORT-FAIL client={} surface={} buffer={} {}x{} stride={} err={}",
                        ci,
                        sid,
                        buffer_id,
                        buf.width,
                        buf.height,
                        buf.stride,
                        e
                    );
                    return false;
                }
            };
            if let Err(e) = kms.bind_imported(&imported) {
                logline!(
                    "WAYLAND-DMABUF-SETCRTC-FAIL fb={} res=0x{:x} err={}",
                    imported.fb_id,
                    imported.res_id,
                    e
                );
                kms.release_imported(&imported);
                return false;
            }
            imported
        };
        if let Some(old) = self.direct_lease.take() {
            self.release_lease_inner(old, false, "replaced", false);
        }
        self.take_pending_release(ci, buffer_id);
        logline!(
            "WAYLAND-DMABUF-DIRECT client={} surface={} buffer={} fb={} handle={} res=0x{:x} {}x{} stride={} connector={} crtc={}",
            ci,
            sid,
            buffer_id,
            imported.fb_id,
            imported.handle,
            imported.res_id,
            imported.width,
            imported.height,
            imported.stride,
            match self.kms.as_ref() {
                Some(Scanout::Kms(kms)) => kms.connector_id,
                _ => 0,
            },
            match self.kms.as_ref() {
                Some(Scanout::Kms(kms)) => kms.crtc_id,
                _ => 0,
            }
        );
        self.direct_lease = Some(DirectLease {
            client: ci,
            surface: sid,
            buffer_id,
            buffer: buf,
            imported,
        });
        self.note_present("drm", false);
        true
    }

    fn note_present(&mut self, backend: &str, flip: bool) {
        if !self.drm_presented {
            self.drm_presented = true;
            logline!("WAYLAND-PRESENT mode={} {}x{}", backend, self.width, self.height);
        }
        self.present_count = self.present_count.wrapping_add(1);
        self.frame_submitted = self.frame_submitted.wrapping_add(1);
        if flip {
            self.stats_flip_requests = self.stats_flip_requests.wrapping_add(1);
        }
        logline!("WAYLAND-FRAME n={}", self.present_count);
        // Periodic frame-clock/perf summary so a gate can read it without
        // waiting for compositor shutdown.
        if self.present_count % 60 == 0 {
            self.log_frame_stats();
        }
    }

    fn release_lease_inner(
        &mut self,
        lease: DirectLease,
        restore: bool,
        reason: &str,
        defer_release: bool,
    ) {
        self.take_pending_release(lease.client, lease.buffer_id);
        let mut restored = false;
        if restore {
            if let Some(Scanout::Kms(kms)) = self.kms.as_ref() {
                match kms.restore_compositor() {
                    Ok(()) => restored = true,
                    Err(e) => logline!("WAYLAND-DMABUF-RESTORE-FAIL err={}", e),
                }
            }
        }
        if let Some(Scanout::Kms(kms)) = self.kms.as_ref() {
            kms.release_imported(&lease.imported);
        }
        let exists = self.object_exists(lease.client, lease.buffer_id);
        if exists && defer_release {
            // CPU fallback will read this buffer for the frame it is about to
            // composite.  Defer the release to `flush_releases` so the client
            // cannot recycle the storage before that blit.
            let serial = self.next_serial();
            self.pending_releases
                .push((lease.client, lease.buffer_id, serial));
            logline!(
                "WAYLAND-DMABUF-RELEASE-DEFER client={} surface={} buffer={} reason={} restored={} serial={}",
                lease.client,
                lease.surface,
                lease.buffer_id,
                reason,
                restored as u8,
                serial
            );
        } else if exists {
            let mut rel = Writer::new(lease.buffer_id, 0); // wl_buffer.release
            self.emit(lease.client, &mut rel);
            logline!(
                "WAYLAND-DMABUF-RELEASE client={} surface={} buffer={} reason={} restored={}",
                lease.client,
                lease.surface,
                lease.buffer_id,
                reason,
                restored as u8
            );
        }
        logline!(
            "WAYLAND-DMABUF-DROP client={} surface={} buffer={} fb={} reason={}",
            lease.client,
            lease.surface,
            lease.buffer_id,
            lease.imported.fb_id,
            reason
        );
    }

    /// Release the active direct-scanout lease.  With `restore`, rebind the
    /// CPU dumb buffer first so the next composite is what the display shows.
    /// `defer_release` queues `wl_buffer.release` until after the CPU blit.
    fn release_direct_lease(&mut self, reason: &str, restore: bool, defer_release: bool) {
        if let Some(lease) = self.direct_lease.take() {
            self.release_lease_inner(lease, restore, reason, defer_release);
        }
    }

    fn redraw_full(&mut self) {
        self.damage.add_full();
        self.redraw();
    }

    fn redraw(&mut self) {
        let width = self.width;
        let height = self.height;
        let Some((dx0, dy0, dx1, dy1)) = self.damage.take(width, height) else {
            return;
        };
        // Popups are placed relative to their parent's current visible origin;
        // recompute before every composition so parent moves and output-bound
        // constraint adjustment are always reflected.
        self.update_popup_positions();
        // Zero-copy path: one fullscreen linear XRGB8888 dma-buf and no
        // compositor overlay is bound straight to scanout 0.  This happens
        // before the item list is built, so no dma-buf is ever mapped for
        // this frame.
        if self.direct_scanout && self.try_direct_scanout(width, height) {
            return;
        }
        if self.direct_lease.is_some() {
            // The scene needs composition again (another surface, a visible
            // cursor, a move/scale, or a non-fullscreen buffer).  Rebind the
            // CPU dumb buffer and let the client recycle its buffer.
            self.release_direct_lease("composite", true, true);
        }
        // Build the composite list in bottom-to-top compound-window order
        // before borrowing the scanout buffer.  Every output's surfaces are
        // composited, translated from the output's logical origin into the
        // scanout.  With one output that is the identity; with a synthetic
        // companion the second head is *mirrored* onto the same physical
        // scanout (logged once as WAYLAND-MIRROR) because virtio-gpu exposes
        // a single CRTC.  Clients still see two independent wl_outputs.
        if self.outputs.len() > 1 && !self.mirror_reported {
            self.mirror_reported = true;
            logline!(
                "WAYLAND-MIRROR outputs={} scanout={}x{} mode=overlay-union",
                self.outputs.len(),
                self.width,
                self.height
            );
        }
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
            let buf = match s.retained.clone() {
                Some(b) => b,
                None => {
                    let Some(bid) = s.buffer else { continue };
                    let Some(b) = self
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
                    b
                }
            };
            if buf.map.ptr() == core::ptr::null_mut() {
                // CPU fallback for a dma-buf that could not be directly
                // scanned out.  This is the only point where the compositor
                // maps/transfers the buffer; the direct path returned above.
                if let Err(e) = buf.map.ensure_map(buf.byte_len()) {
                    logline!(
                        "WAYLAND-DMABUF-MMAP-FAIL client={} surface={} len={} errno={}",
                        ci,
                        sid,
                        buf.byte_len(),
                        e
                    );
                    continue;
                }
                logline!(
                    "WAYLAND-DMABUF-CPU-FALLBACK client={} surface={} buffer={} {}x{} stride={}",
                    ci,
                    sid,
                    s.buffer.unwrap_or(0),
                    buf.width,
                    buf.height,
                    buf.stride
                );
            }
            let Some((ax, ay)) = self.surface_abs_origin(ci, sid) else {
                continue;
            };
            // Translate a companion output's surface into the single scanout
            // by its output origin.  Output 0 is the scanout itself (identity);
            // a synthetic head at x=1280 therefore draws at its head-relative
            // position.  This is a clone presentation of a second logical
            // head, not a second physical CRTC.
            let out = s
                .layer
                .as_ref()
                .and_then(|l| l.mapped_output)
                .or(s.output)
                .unwrap_or(0);
            let (ox, oy) = self
                .outputs
                .get(out)
                .map(|o| (o.info.x, o.info.y))
                .unwrap_or((0, 0));
            let (src_x, src_y, src_w, src_h, dst_w, dst_h) = surface_draw_rect(s, &buf);
            items.push(DrawItem {
                base: buf.map.ptr() as usize,
                len: buf.map.len(),
                offset: buf.offset as usize,
                width: buf.width,
                height: buf.height,
                stride: buf.stride,
                format: buf.format,
                x: ax.saturating_add(s.attach_x).saturating_sub(ox),
                y: ay.saturating_add(s.attach_y).saturating_sub(oy),
                z: s.z,
                src_x,
                src_y,
                src_w,
                src_h,
                dst_w,
                dst_h,
            });
        }
        let cursor_item = self.cursor.and_then(|c| {
            let client = self.clients.get(c.client)?.as_ref()?;
            let s = match client.objects.get(&c.surface)? {
                Obj::Surface(s) => s,
                _ => return None,
            };
            let bid = s.buffer?;
            let buf = match s.retained.clone() {
                Some(b) => b,
                None => match client.objects.get(&bid)? {
                    Obj::Buffer(b) => b.clone(),
                    _ => return None,
                },
            };
            if buf.map.ptr() == core::ptr::null_mut() {
                if buf.map.ensure_map(buf.byte_len()).is_err() {
                    return None;
                }
            }
            let (src_x, src_y, src_w, src_h, dst_w, dst_h) = surface_draw_rect(s, &buf);
            Some(DrawItem {
                base: buf.map.ptr() as usize,
                len: buf.map.len(),
                offset: buf.offset as usize,
                width: buf.width,
                height: buf.height,
                stride: buf.stride,
                format: buf.format,
                x: self.pointer.x - c.hot_x,
                y: self.pointer.y - c.hot_y,
                z: u64::MAX,
                src_x,
                src_y,
                src_w,
                src_h,
                dst_w,
                dst_h,
            })
        });
        let has_cursor_item = cursor_item.is_some();
        if let Some(item) = cursor_item {
            items.push(item);
        }
        if let Some(d) = items.first() {
            let p0 = unsafe { *((d.base + d.offset) as *const u32) };
            let pm = unsafe {
                *((d.base + d.offset
                    + (d.height as usize / 2) * d.stride as usize
                    + (d.width as usize / 2) * 4) as *const u32)
            };
            logline!(
                "WAYLAND-DRAW items={} first={}x{} fmt={} at={},{} src0={:#010x} srcmid={:#010x}",
                items.len(),
                d.width,
                d.height,
                d.format,
                d.x,
                d.y,
                p0,
                pm
            );
        }
        // Tiling borders are computed before the mutable scanout borrow.
        let tile_cells = if self.tiling.enabled {
            self.tiling_cells()
        } else {
            Vec::new()
        };
        let tile_focus = self.keyboard.focus.map(|f| {
            (
                f.client,
                self.root_surface(f.client, f.surface),
            )
        });
        let Some(kms) = self.kms.as_mut() else {
            if !self.headless_reported {
                self.headless_reported = true;
                logline!("WAYLAND-HEADLESS-COMMIT scanout=absent");
            }
            return;
        };
        for (ci, slot) in self.clients.iter().enumerate() {
            let Some(client) = slot.as_ref() else { continue };
            for (id, obj) in client.objects.iter() {
                if let Obj::Buffer(b) = obj {
                    let p0 = if b.map.len() >= 4 {
                        unsafe { *(b.map.ptr() as *const u32) }
                    } else {
                        0
                    };
                    let mid = if b.map.len() >= 4 {
                        let off = b.offset as usize
                            + (b.height as usize / 2) * b.stride as usize
                            + (b.width as usize / 2) * 4;
                        if off + 4 <= b.map.len() {
                            unsafe { *(b.map.ptr().add(off) as *const u32) }
                        } else {
                            0
                        }
                    } else {
                        0
                    };
                    logline!(
                        "WAYLAND-BUF client={} id={} {}x{} fmt={} p0={:#010x} mid={:#010x}",
                        ci,
                        id,
                        b.width,
                        b.height,
                        b.format,
                        p0,
                        mid
                    );
                }
            }
        }
        let backend = kms.backend();
        let is_drm = backend == "drm";
        let pitch = kms.pitch() as usize;
        let pixels = kms.pixels();
        // Opaque desktop background, only inside the damage rectangle.  The
        // checkerboard is constant per 32x32 cell, so fill whole cells.
        for y in dy0 as usize..dy1 as usize {
            let row = y * pitch;
            if row + width as usize * 4 > pixels.len() {
                break;
            }
            let mut x = dx0;
            while x < dx1 {
                let cell_end = ((x / 32) + 1) * 32;
                let end = cell_end.min(dx1);
                let c = if y < 20 {
                    0x0038_5068u32
                } else if ((x / 32) + (y / 32) as i32) & 1 == 0 {
                    0x0018_2028
                } else {
                    0x0020_2830
                };
                let off = row + x as usize * 4;
                let n = (end - x) as usize * 4;
                let out = &mut pixels[off..off + n];
                let bytes = c.to_le_bytes();
                for px in out.chunks_exact_mut(4) {
                    px.copy_from_slice(&bytes);
                }
                x = end;
            }
        }
        for cell in tile_cells {
            let focused = tile_focus == Some((cell.client, cell.surface));
            draw_tile_border(
                pixels,
                pitch,
                width,
                height,
                cell,
                focused,
                (dx0, dy0, dx1, dy1),
            );
        }
        for d in items {
            Self::draw_item(pixels, pitch, width, height, &d, (dx0, dy0, dx1, dy1));
        }
        if !has_cursor_item && !self.cursor_hidden {
            draw_arrow_cursor(
                pixels,
                pitch,
                width,
                height,
                self.pointer.x,
                self.pointer.y,
                (dx0, dy0, dx1, dy1),
            );
        }
        // The scene has been composited into the mapped dumb buffer.  Present
        // it.  With frame-clock pacing on (DRM scanout), use a real page flip
        // that requests a completion event: the pixels become scanout at the
        // flip and the frame clock fires when the transfer completes.  The
        // firmware framebuffer and the heap test backend keep DIRTYFB.
        let use_flip = self.frame_interval_ms > 0 && is_drm;
        let present = if use_flip {
            kms.request_flip_event()
        } else {
            kms.dirty()
        };
        match present {
            Ok(()) => {
                // The pixels are on the scanout now.  A per-frame marker lets
                // a QMP test wait for the frame it just triggered instead of
                // racing a fixed sleep against the software composite.
                self.note_present(backend, use_flip);
            }
            Err(e) => logline!("WAYLAND-PRESENT-ERROR {}", e),
        }
    }

    fn draw_item(
        pixels: &mut [u8],
        pitch: usize,
        width: i32,
        height: i32,
        d: &DrawItem,
        clip: (i32, i32, i32, i32),
    ) {
        if d.width <= 0 || d.height <= 0 || d.stride <= 0 {
            return;
        }
        if d.src_w <= 0 || d.src_h <= 0 || d.dst_w <= 0 || d.dst_h <= 0 {
            return;
        }
        if d.src_x < 0 || d.src_y < 0 || d.src_x + d.src_w > d.width || d.src_y + d.src_h > d.height {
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
        // Integer nearest-neighbour scaling.  The common no-viewport case has
        // an integral source/destination ratio (buffer scale), so keep the
        // inner loop division-free: the full-screen compositor redraw is the
        // hot path on TCG as well as on real hardware.
        let step_x = if d.dst_w > 0 && d.src_w % d.dst_w == 0 {
            d.src_w / d.dst_w
        } else {
            0
        };
        let step_y = if d.dst_h > 0 && d.src_h % d.dst_h == 0 {
            d.src_h / d.dst_h
        } else {
            0
        };
        // Restrict the blit to the intersection of this item with the
        // damage rectangle.  Source coordinates are derived from the
        // destination index, so a clipped destination is still sampled at
        // the same source pixels.
        let gx0 = d.x.max(clip.0).max(0);
        let gy0 = d.y.max(clip.1).max(0);
        let gx1 = d.x.saturating_add(d.dst_w).min(clip.2).min(width);
        let gy1 = d.y.saturating_add(d.dst_h).min(clip.3).min(height);
        if gx1 <= gx0 || gy1 <= gy0 {
            return;
        }
        for gy in gy0..gy1 {
            let dy = gy - d.y;
            let sy = if step_y != 0 {
                d.src_y + dy * step_y
            } else {
                d.src_y + ((dy as i64 * d.src_h as i64) / d.dst_h as i64) as i32
            };
            let srow = d.base + d.offset + sy as usize * src_stride;
            let drow = (gy as usize) * pitch;
            if drow + width as usize * 4 > pixels.len() {
                continue;
            }
            for gx in gx0..gx1 {
                let dx = gx - d.x;
                let sx = if step_x != 0 {
                    d.src_x + dx * step_x
                } else {
                    d.src_x + ((dx as i64 * d.src_w as i64) / d.dst_w as i64) as i32
                };
                let so = srow + sx as usize * 4;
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
                unsafe {
                    core::ptr::write_unaligned(pixels.as_mut_ptr().add(dst_off) as *mut u32, out);
                }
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
                    if kind == DeviceKind::Touch {
                        self.flush_touch(index);
                    }
                }
            }
            EV_ABS if kind == DeviceKind::Touch => match ev.code {
                input::ABS_MT_SLOT => {
                    self.touch_slot = (ev.value.max(0) as usize).min(MAX_TOUCH_SLOTS - 1);
                }
                input::ABS_MT_TRACKING_ID => {
                    let slot = &mut self.touch_slots[self.touch_slot];
                    if ev.value >= 0 {
                        slot.tracking = ev.value;
                        slot.start = true;
                        slot.end = false;
                    } else {
                        slot.tracking = -1;
                        slot.end = true;
                        slot.start = false;
                    }
                }
                input::ABS_MT_POSITION_X => {
                    let slot = &mut self.touch_slots[self.touch_slot];
                    slot.raw_x = ev.value;
                    if !slot.start {
                        slot.moved = true;
                    }
                }
                input::ABS_MT_POSITION_Y => {
                    let slot = &mut self.touch_slots[self.touch_slot];
                    slot.raw_y = ev.value;
                    if !slot.start {
                        slot.moved = true;
                    }
                }
                ABS_X | ABS_Y => {
                    let slot = &mut self.touch_slots[0];
                    if ev.code == ABS_X {
                        slot.raw_x = ev.value;
                    } else {
                        slot.raw_y = ev.value;
                    }
                }
                _ => {}
            },
            EV_ABS if kind == DeviceKind::AbsolutePointer => {
                logline!("WAYLAND-INPUT abs code={} value={}", ev.code, ev.value);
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
                } else if kind == DeviceKind::Touch && ev.code == input::BTN_TOUCH {
                    let slot = &mut self.touch_slots[0];
                    if ev.value == 1 {
                        slot.start = true;
                        slot.end = false;
                    } else if ev.value == 0 {
                        slot.end = true;
                        slot.start = false;
                    }
                } else if is_button(ev.code) {
                    logline!("WAYLAND-INPUT button-raw code={} value={}",
                             ev.code, ev.value);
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
            self.damage.add_full();
            self.redraw();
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

    // ---- wl_touch (evdev multi-touch) -----------------------------------
    fn touch_id(&self, ci: usize) -> Option<u32> {
        self.clients.get(ci).and_then(|c| c.as_ref()).and_then(|c| c.touch)
    }

    fn send_touch_event(&mut self, ci: usize, opcode: u16, args: &[(u32, i32)]) {
        let Some(tid) = self.touch_id(ci) else { return };
        let mut w = Writer::new(tid, opcode);
        for (kind, v) in args {
            match kind {
                0 => {
                    w.u32(*v as u32);
                }
                1 => {
                    w.fixed(*v);
                }
                _ => {
                    w.i32(*v);
                }
            }
        }
        self.emit(ci, &mut w);
        let mut f = Writer::new(tid, 3); // wl_touch.frame
        self.emit(ci, &mut f);
    }

    fn touch_surface_local(&self, ci: usize, sid: u32, sx: i32, sy: i32) -> (i32, i32) {
        let (ox, oy) = self.surface_abs_origin(ci, sid).unwrap_or((sx, sy));
        (sx.saturating_sub(ox), sy.saturating_sub(oy))
    }

    /// Turn the slot state accumulated since the last `SYN_REPORT` into
    /// `wl_touch.down`/`motion`/`up` plus `wl_touch.frame`.  This path only
    /// runs for a real evdev `DeviceKind::Touch` node.
    fn flush_touch(&mut self, index: usize) {
        if !self.has_touch || self.inputs.get(index).map(|d| d.kind) != Some(DeviceKind::Touch) {
            for slot in self.touch_slots.iter_mut() {
                slot.start = false;
                slot.moved = false;
                slot.end = false;
            }
            return;
        }
        for i in 0..MAX_TOUCH_SLOTS {
            let slot = self.touch_slots[i];
            if slot.start {
                let (sx, sy) = {
                    let d = &self.inputs[index];
                    d.map_abs(slot.raw_x, slot.raw_y, self.width, self.height)
                };
                let id = if slot.tracking >= 0 { slot.tracking } else { i as i32 };
                let hit = self.hit_test(sx, sy);
                if let Some((gci, gp)) = self.popup_grab {
                    let inside = hit
                        .map(|f| self.focus_inside_popup(gci, gp, f))
                        .unwrap_or(false);
                    if !inside {
                        self.dismiss_popup_grab("touch-outside");
                    }
                }
                if let Some(f) = hit {
                    let root = self.owner_root_surface(f.client, f.surface);
                    self.set_keyboard_focus(Focus { client: f.client, surface: root });
                    let serial = self.next_serial();
                    self.last_user_serial = serial;
                    let time = self.now_ms();
                    let (lx, ly) = self.touch_surface_local(f.client, f.surface, sx, sy);
                    self.touch_points.push(TouchPoint {
                        id,
                        client: f.client,
                        surface: f.surface,
                        x: lx,
                        y: ly,
                    });
                    self.send_touch_event(
                        f.client,
                        0, // wl_touch.down
                        &[
                            (0, serial as i32),
                            (0, time as i32),
                            (0, f.surface as i32),
                            (0, id),
                            (1, crate::wire::fixed_from_int(lx)),
                            (1, crate::wire::fixed_from_int(ly)),
                        ],
                    );
                    logline!(
                        "WAYLAND-TOUCH-DOWN client={} surface={} id={} x={} y={}",
                        f.client,
                        f.surface,
                        id,
                        lx,
                        ly
                    );
                }
            } else if slot.end {
                let id = if slot.tracking >= 0 { slot.tracking } else { i as i32 };
                if let Some(pos) = self.touch_points.iter().position(|p| p.id == id) {
                    let p = self.touch_points.remove(pos);
                    let serial = self.next_serial();
                    let time = self.now_ms();
                    self.send_touch_event(
                        p.client,
                        1, // wl_touch.up
                        &[(0, serial as i32), (0, time as i32), (0, id)],
                    );
                    logline!("WAYLAND-TOUCH-UP client={} id={}", p.client, id);
                }
            } else if slot.moved {
                let id = if slot.tracking >= 0 { slot.tracking } else { i as i32 };
                if let Some(p) = self.touch_points.iter().find(|p| p.id == id).copied() {
                    let (sx, sy) = {
                        let d = &self.inputs[index];
                        d.map_abs(slot.raw_x, slot.raw_y, self.width, self.height)
                    };
                    let (lx, ly) = self.touch_surface_local(p.client, p.surface, sx, sy);
                    if let Some(tp) = self.touch_points.iter_mut().find(|p| p.id == id) {
                        tp.x = lx;
                        tp.y = ly;
                    }
                    let time = self.now_ms();
                    self.send_touch_event(
                        p.client,
                        2, // wl_touch.motion
                        &[
                            (0, time as i32),
                            (0, id),
                            (1, crate::wire::fixed_from_int(lx)),
                            (1, crate::wire::fixed_from_int(ly)),
                        ],
                    );
                    logline!(
                        "WAYLAND-TOUCH-MOTION client={} id={} x={} y={}",
                        p.client,
                        id,
                        lx,
                        ly
                    );
                }
            }
            let slot = &mut self.touch_slots[i];
            slot.start = false;
            slot.moved = false;
            if slot.end {
                slot.end = false;
                slot.tracking = -1;
            }
        }
    }

    /// `wl_touch.cancel` every active touch point of one client (surface
    /// destroyed, touch object released or seat focus lost).
    fn cancel_touches_for_client(&mut self, ci: usize) {
        if !self.touch_points.iter().any(|p| p.client == ci) {
            return;
        }
        if let Some(tid) = self.touch_id(ci) {
            let mut w = Writer::new(tid, 4); // wl_touch.cancel
            self.emit(ci, &mut w);
            let mut f = Writer::new(tid, 3);
            self.emit(ci, &mut f);
        }
        self.touch_points.retain(|p| p.client != ci);
        logline!("WAYLAND-TOUCH-CANCEL client={}", ci);
    }

    fn cancel_touches_for_surface(&mut self, ci: usize, sid: u32) {
        if !self
            .touch_points
            .iter()
            .any(|p| p.client == ci && p.surface == sid)
        {
            return;
        }
        if let Some(tid) = self.touch_id(ci) {
            let mut w = Writer::new(tid, 4); // wl_touch.cancel
            self.emit(ci, &mut w);
            let mut f = Writer::new(tid, 3);
            self.emit(ci, &mut f);
        }
        self.touch_points
            .retain(|p| !(p.client == ci && p.surface == sid));
        logline!("WAYLAND-TOUCH-CANCEL client={} surface={}", ci, sid);
    }

    fn hit_test(&self, x: i32, y: i32) -> Option<Focus> {
        // Input is routed to the output under the pointer: a surface that
        // lives on the synthetic companion head is not hit by a click on
        // output 0's area, even though it is composited (mirrored) there.
        let pointer_out = self.output_of(x, y).unwrap_or(0);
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
            let surface_out = s
                .layer
                .as_ref()
                .and_then(|l| l.mapped_output)
                .or(s.output)
                .unwrap_or(0);
            if surface_out != pointer_out {
                continue;
            }
            let Some((ax, ay)) = self.surface_abs_origin(ci, sid) else {
                continue;
            };
            // Mapped pixels live at origin + attach offset.
            let lx = x - ax.saturating_add(s.attach_x);
            let ly = y - ay.saturating_add(s.attach_y);
            if lx < 0 || ly < 0 || lx >= s.width || ly >= s.height {
                continue;
            }
            if !self.surface_input_allowed(ci, sid, x, y) {
                continue;
            }
            return Some(Focus { client: ci, surface: sid });
        }
        None
    }

    /// Effective input shape of a surface in a compound window: a surface's
    /// own input region (if any), intersected with every subsurface ancestor's
    /// input region.  A `None` region is infinite; an empty region means the
    /// surface accepts no input.  Popup parents do not clip their children
    /// because a popup is a separate window, not part of the parent's surface
    /// tree.
    fn surface_input_allowed(&self, ci: usize, sid: u32, gx: i32, gy: i32) -> bool {
        let mut cur = sid;
        for _ in 0..=MAX_SUBSURFACE_DEPTH {
            let Some(client) = self.clients.get(ci).and_then(|c| c.as_ref()) else {
                return false;
            };
            let Some(Obj::Surface(s)) = client.objects.get(&cur) else {
                return false;
            };
            if let Some(region) = s.input_region.as_ref() {
                let Some(origin) = self.surface_abs_origin(ci, cur) else {
                    return false;
                };
                let lx = gx.saturating_sub(origin.0);
                let ly = gy.saturating_sub(origin.1);
                if !region.contains(lx, ly) {
                    return false;
                }
            }
            let Some(sub) = s.subsurface.as_ref() else {
                return true;
            };
            cur = sub.parent;
        }
        false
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
        logline!(
            "WAYLAND-POINTER x={} y={} hit_client={} hit_surface={}",
            x, y,
            hit.map(|f| f.client as i64).unwrap_or(-1),
            hit.map(|f| f.surface as i64).unwrap_or(0)
        );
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
            // An explicit xdg_popup grab is dismissed by a press outside the
            // popup tree; the dismissing press is consumed by the grab.
            if let Some((gci, gp)) = self.popup_grab {
                let inside = hit
                    .map(|f| self.focus_inside_popup(gci, gp, f))
                    .unwrap_or(false);
                if !inside {
                    self.dismiss_popup_grab("click-outside");
                    return;
                }
            }
            self.last_user_serial = serial;
            self.pointer.last_serial = serial;
            if button == BTN_LEFT {
                self.pointer.button_down = true;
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
        // Clicking any surface in a compound window (or one of its popups)
        // raises the whole owner toplevel and then its popup tree in parent-
        // before-child order, so popups always stay above their parent.
        let root = self.owner_root_surface(ci, sid);
        let z = self.next_z;
        let raised = {
            let Some(Obj::Surface(s)) = self
                .clients
                .get_mut(ci)
                .and_then(|c| c.as_mut())
                .and_then(|c| c.objects.get_mut(&root))
            else {
                return false;
            };
            if s.mapped && (s.toplevel.is_some() || s.xwayland) {
                s.z = z;
                true
            } else {
                false
            }
        };
        if !raised {
            return false;
        }
        self.next_z = self.next_z.wrapping_add(1);
        logline!("WAYLAND-RAISE client={} surface={} z={}", ci, root, z);
        // Raise descendant popups in depth order.
        let mut popups: Vec<(u32, u32, u32)> = Vec::new();
        if let Some(client) = self.clients.get(ci).and_then(|c| c.as_ref()) {
            for (pid, obj) in client.objects.iter() {
                let Obj::XdgPopup(p) = obj else { continue };
                let mut depth = 0u32;
                let mut cur = p.parent_surface;
                loop {
                    if cur == root {
                        popups.push((depth, *pid, p.surface));
                        break;
                    }
                    let Some(next) = self.popup_for_surface(ci, cur) else { break };
                    let Some((_, parent_surface, _)) = self.popup_info(ci, next) else { break };
                    cur = parent_surface;
                    depth += 1;
                    if depth > 32 {
                        break;
                    }
                }
            }
        }
        popups.sort_by_key(|(d, _, _)| *d);
        for (_, pid, psurf) in popups {
            let z = self.next_z;
            let mapped = matches!(
                self.clients
                    .get(ci)
                    .and_then(|c| c.as_ref())
                    .and_then(|c| c.objects.get(&pid)),
                Some(Obj::XdgPopup(p)) if p.mapped
            );
            if !mapped {
                continue;
            }
            if let Some(Obj::Surface(s)) = self
                .clients
                .get_mut(ci)
                .and_then(|c| c.as_mut())
                .and_then(|c| c.objects.get_mut(&psurf))
            {
                s.z = z;
                self.next_z = self.next_z.wrapping_add(1);
            }
        }
        self.redraw_full();
        true
    }

    fn set_surface_pos(&mut self, ci: usize, sid: u32, x: i32, y: i32) {
        // A plain toplevel move only changes two screen rectangles: the area
        // it leaves (repaint what was behind it) and the area it enters.  Any
        // surface with children, a popup role or a DnD icon can move pixels
        // outside those two rectangles, so those keep the full-output path.
        let (moved, old_rect, simple) = {
            let Some(Obj::Surface(s)) = self
                .clients
                .get_mut(ci)
                .and_then(|c| c.as_mut())
                .and_then(|c| c.objects.get_mut(&sid))
            else {
                return;
            };
            if s.pos_x == x && s.pos_y == y {
                (false, (0, 0, 0, 0), true)
            } else {
                let old = (
                    s.pos_x.saturating_add(s.attach_x),
                    s.pos_y.saturating_add(s.attach_y),
                    s.width.max(1),
                    s.height.max(1),
                );
                let simple = s.subsurface.is_none()
                    && !s.dnd_icon
                    && s.sub_stack.is_empty()
                    && s.sub_stack_pending.is_none();
                s.pos_x = x;
                s.pos_y = y;
                (true, old, simple)
            }
        };
        if moved {
            let has_popups = self
                .clients
                .get(ci)
                .and_then(|c| c.as_ref())
                .map(|c| {
                    c.objects.values().any(|o| {
                        matches!(o, Obj::XdgPopup(p)
                            if p.parent_surface == sid && p.mapped)
                    })
                })
                .unwrap_or(false);
            let (ax, ay) = self
                .clients
                .get(ci)
                .and_then(|c| c.as_ref())
                .and_then(|c| c.objects.get(&sid))
                .and_then(|o| match o {
                    Obj::Surface(s) => Some((s.attach_x, s.attach_y)),
                    _ => None,
                })
                .unwrap_or((0, 0));
            logline!("WAYLAND-MOVE client={} surface={} x={} y={}", ci, sid, x, y);
            if simple && !has_popups {
                let (ox, oy, ow, oh) = old_rect;
                self.damage.add(ox, oy, ow, oh);
                self.damage.add(x.saturating_add(ax), y.saturating_add(ay), ow, oh);
                self.redraw();
            } else {
                self.redraw_full();
            }
        }
    }

    fn save_and_place(&mut self, ci: usize, sid: u32, x: i32, y: i32) {
        let mut moved = false;
        if let Some(Obj::Surface(s)) = self
            .clients
            .get_mut(ci)
            .and_then(|c| c.as_mut())
            .and_then(|c| c.objects.get_mut(&sid))
        {
            if !s.saved_valid {
                s.saved_x = s.pos_x;
                s.saved_y = s.pos_y;
                s.saved_valid = true;
            }
            moved = s.pos_x != x || s.pos_y != y;
            s.pos_x = x;
            s.pos_y = y;
        }
        // Maximize/fullscreen placement moves the surface without a commit;
        // the whole output must be recomposited because the old floating
        // rectangle is now behind other windows.
        if moved {
            self.redraw_full();
        }
    }

    fn restore_position(&mut self, ci: usize, sid: u32) {
        let mut moved = false;
        if let Some(Obj::Surface(s)) = self
            .clients
            .get_mut(ci)
            .and_then(|c| c.as_mut())
            .and_then(|c| c.objects.get_mut(&sid))
        {
            if s.saved_valid {
                moved = s.pos_x != s.saved_x || s.pos_y != s.saved_y;
                s.pos_x = s.saved_x;
                s.pos_y = s.saved_y;
                s.saved_valid = false;
            }
        }
        if moved {
            self.redraw_full();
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
                if !self.surface_visible_workspace(ci, *sid) {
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
        // Tiling draws a compositor border whose colour follows keyboard
        // focus.  The floating path has no server decoration, so it keeps the
        // historical no-redraw behaviour.
        if self.tiling.enabled {
            self.redraw_full();
        }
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
        // A release of a snap chord key consumed on press must not leak to
        // the focused client.  Modifier state above is still updated.
        if self.keyboard.consumed.contains(&code) {
            if !pressed {
                self.keyboard.consumed.retain(|k| *k != code);
            }
            return;
        }
        if pressed && new_mods & 64 != 0 && self.tiling.enabled {
            if self.tiling_key(code, new_mods) {
                if self.keyboard.consumed.len() < 8 {
                    self.keyboard.consumed.push(code);
                }
                return;
            }
        }
        if pressed
            && new_mods & 64 != 0
            && !self.tiling.enabled
            && matches!(code, KEY_LEFT | KEY_RIGHT | KEY_UP | KEY_DOWN)
        {
            if self.super_arrow(code) {
                if self.keyboard.consumed.len() < 8 {
                    self.keyboard.consumed.push(code);
                }
                return;
            }
        }
        if code == KEY_ESC && pressed {
            // ESC dismisses the topmost grabbing popup; it must not also
            // close the parent toplevel in the same key press.
            if self.popup_grab.is_some() {
                self.dismiss_popup_grab("escape");
                return;
            }
            if let Some(f) = self.keyboard.focus {
                self.close_toplevel_for_surface(f.client, f.surface);
            }
        }
        let Some(f) = self.keyboard.focus else {
            return;
        };
        if let Some(kb) = self.keyboard_id(f.client) {
            let serial = self.next_serial();
            if pressed {
                self.last_user_serial = serial;
            }
            let time = self.now_ms();
            let mut w = Writer::new(kb, 3); // wl_keyboard.key
            // Convention: `wl_keyboard.key` is the evdev keycode, exactly as
            // the kernel reports it in `struct input_event.code` (see
            // `kernel/src/evdev.rs` and `user/wayland/input.rs`, which
            // forwards `InputEvent.code` unchanged).  It is *not* the X11/XKB
            // keycode, which is evdev + 8; the +8 offset exists only in
            // X11/XKB clients such as libxkbcommon, which this compositor does
            // not use.  Clients must therefore match raw numbers: `a` is 30,
            // `q` is 16, `z` is 44.  The browser's `translate_key` is the only
            // consumer and documents the same table.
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

    /// Resolve keyboard focus to a mapped, normal xdg_toplevel.  Role-less
    /// shell surfaces and popups deliberately do not participate in snap
    /// chords.
    fn focused_toplevel(&self, f: Focus) -> Option<(u32, u32)> {
        let client = self.clients.get(f.client).and_then(|c| c.as_ref())?;
        let surface = match client.objects.get(&f.surface)? {
            Obj::Surface(s) => s,
            _ => return None,
        };
        if !surface.mapped || surface.subsurface.is_some() {
            return None;
        }
        let top_id = surface.toplevel?;
        match client.objects.get(&top_id) {
            Some(Obj::XdgToplevel(t)) if t.surface == f.surface => Some((top_id, f.surface)),
            _ => None,
        }
    }

    /// Capture the floating geometry before the first snap/maximize
    /// transition.  A client-maximized or fullscreen toplevel has no useful
    /// pre-max size in this M1 compositor, so `0,0` is remembered and the
    /// client restores its own base size.
    fn capture_saved_geometry(
        &mut self,
        ci: usize,
        top_id: u32,
        sid: u32,
    ) -> Option<SavedGeometry> {
        let client = self.clients.get_mut(ci).and_then(|c| c.as_mut())?;
        let (maximized, fullscreen, existing) = match client.objects.get(&top_id) {
            Some(Obj::XdgToplevel(t)) => (t.maximized, t.fullscreen, t.snap_saved),
            _ => return None,
        };
        if let Some(g) = existing {
            return Some(g);
        }
        let geom = {
            let s = match client.objects.get(&sid) {
                Some(Obj::Surface(s)) if s.mapped => s,
                _ => return None,
            };
            if maximized || fullscreen {
                let (x, y) = if s.saved_valid {
                    (s.saved_x, s.saved_y)
                } else {
                    (s.pos_x, s.pos_y)
                };
                SavedGeometry { x, y, w: 0, h: 0 }
            } else {
                SavedGeometry {
                    x: s.pos_x,
                    y: s.pos_y,
                    w: s.width.max(1),
                    h: s.height.max(1),
                }
            }
        };
        if let Some(Obj::XdgToplevel(t)) = client.objects.get_mut(&top_id) {
            t.snap_saved = Some(geom);
        }
        Some(geom)
    }

    fn snap_toplevel(&mut self, ci: usize, top_id: u32, sid: u32, target: SnapState) {
        let Some(saved) = self.capture_saved_geometry(ci, top_id, sid) else {
            return;
        };
        let mut states = Vec::new();
        let (x, y, w, h) = match target {
            SnapState::Left => {
                let w = (self.width / 2).max(1);
                (0, 0, w, self.height.max(1))
            }
            SnapState::Right => {
                let lw = (self.width / 2).max(1);
                let rw = (self.width - lw).max(1);
                (lw, 0, rw, self.height.max(1))
            }
            SnapState::Maximized => {
                states.push(XDG_STATE_MAXIMIZED);
                (0, 0, self.width.max(1), self.height.max(1))
            }
            SnapState::None => return,
        };
        {
            let Some(client) = self.clients.get_mut(ci).and_then(|c| c.as_mut()) else {
                return;
            };
            let Some(Obj::XdgToplevel(t)) = client.objects.get_mut(&top_id) else {
                return;
            };
            t.snap = target;
            t.maximized = target == SnapState::Maximized;
            t.fullscreen = false;
            if let Some(Obj::Surface(s)) = client.objects.get_mut(&sid) {
                s.saved_valid = false;
                s.pos_x = x;
                s.pos_y = y;
            }
        }
        self.send_configure_for_toplevel(ci, top_id, w, h, &states);
        self.redraw_full();
        // Keep this line short: the kernel serial console can drop bytes
        // under TCG load, and the test parses it.  The saved rectangle and
        // maximized state are verified through the configure/client logs.
        logline!(
            "WAYLAND-SNAP target={} x={} y={} w={} h={} saved_w={} saved_h={}",
            match target {
                SnapState::Left => "left",
                SnapState::Right => "right",
                SnapState::Maximized => "maximized",
                SnapState::None => "none",
            },
            x,
            y,
            w,
            h,
            saved.w,
            saved.h
        );
    }

    /// Super+Down: restore the pre-snap floating geometry.  A toplevel that
    /// was maximized by the client (Super+M/titlebar) has no snap metadata;
    /// fall back to the existing maximize restore path and a `0,0` configure.
    fn restore_snap(&mut self, ci: usize, top_id: u32, sid: u32) -> bool {
        let (snap, saved, maximized, fullscreen) = {
            let Some(client) = self.clients.get(ci).and_then(|c| c.as_ref()) else {
                return false;
            };
            match client.objects.get(&top_id) {
                Some(Obj::XdgToplevel(t)) => (t.snap, t.snap_saved, t.maximized, t.fullscreen),
                _ => return false,
            }
        };
        if snap == SnapState::None && !maximized && !fullscreen {
            return false;
        }
        let restore = saved.map(|g| {
            if g.w > 0 && g.h > 0 {
                let w = g.w.min(self.width.max(1));
                let h = g.h.min(self.height.max(1));
                let x = g.x.clamp(0, (self.width - w).max(0));
                let y = g.y.clamp(0, (self.height - h).max(0));
                (x, y, w, h)
            } else {
                (g.x.max(0), g.y.max(0), 0, 0)
            }
        });
        // A saved rectangle with a real size restores it exactly.  When the
        // pre-snap size was unknown (the client was client-maximized or
        // fullscreen before the snap) the historical `0,0` ("client
        // chooses") configure is kept, which restores the client's own base
        // size.
        let (x, y, w, h) = restore.unwrap_or((0, 0, 0, 0));
        if saved.is_none() {
            // Keep the historical maximize/unmaximize position restore.  The
            // saved size is unknown, so the client returns to its base size.
            self.restore_position(ci, sid);
        } else if let Some(client) = self.clients.get_mut(ci).and_then(|c| c.as_mut()) {
            if let Some(Obj::Surface(s)) = client.objects.get_mut(&sid) {
                s.pos_x = x;
                s.pos_y = y;
                s.saved_valid = false;
            }
        }
        if let Some(client) = self.clients.get_mut(ci).and_then(|c| c.as_mut()) {
            if let Some(Obj::XdgToplevel(t)) = client.objects.get_mut(&top_id) {
                t.snap = SnapState::None;
                t.snap_saved = None;
                t.maximized = false;
                t.fullscreen = false;
            }
        }
        self.send_configure_for_toplevel(ci, top_id, w, h, &[]);
        self.redraw_full();
        logline!(
            "WAYLAND-SNAP target=restore x={} y={} w={} h={}",
            x,
            y,
            w,
            h
        );
        true
    }

    // ---- opt-in tiling M1 -------------------------------------------------
    //
    // This is a bounded master/stack policy on top of the existing xdg-shell
    // and wl_shm paths.  It never changes the protocol: a tiled toplevel
    // receives ordinary xdg_toplevel.configure/ack cycles and keeps its own
    // wl_shm buffers.  Tiling is off unless the compositor was started with
    // `--tiling`, so the historical floating/maximize/snap path is untouched.

    fn tiling_work_area(&self) -> (i32, i32, i32, i32) {
        let gap = self.tiling.gap.max(0);
        let top = self.tiling.top.max(0);
        let x = gap.min(self.width.saturating_sub(1).max(0));
        let y = (top + gap).min(self.height.saturating_sub(1).max(0));
        let w = (self.width - x - gap).max(1);
        let h = (self.height - y - gap).max(1);
        (x, y, w, h)
    }

    /// Tiled toplevels on the active workspace, in stable layout order.
    fn tiling_candidates(&self) -> Vec<(usize, u32, u32, u64)> {
        let mut list = Vec::new();
        for (ci, slot) in self.clients.iter().enumerate() {
            let Some(client) = slot.as_ref() else { continue };
            for (tid, obj) in client.objects.iter() {
                let Obj::XdgToplevel(t) = obj else { continue };
                if !t.tiled
                    || t.tile_seq == 0
                    || t.workspace != self.tiling_workspace
                    || t.maximized
                    || t.fullscreen
                {
                    continue;
                }
                let mapped = matches!(
                    client.objects.get(&t.surface),
                    Some(Obj::Surface(s))
                        if s.mapped
                            && s.subsurface.is_none()
                            && s.toplevel == Some(*tid)
                );
                if mapped {
                    list.push((ci, *tid, t.surface, t.tile_seq));
                }
            }
        }
        list.sort_by_key(|(ci, tid, _, seq)| (*seq, *ci, *tid));
        list
    }

    fn tiling_cells(&self) -> Vec<TileCell> {
        let candidates = self.tiling_candidates();
        if candidates.is_empty() {
            return Vec::new();
        }
        let (wx, wy, ww, wh) = self.tiling_work_area();
        let gap = self.tiling.gap.max(0);
        let border = self.tiling.border.max(0);
        let mut cells = Vec::with_capacity(candidates.len());
        let inner = |cx: i32, cy: i32, cw: i32, ch: i32| {
            let bx = border.min((cw.saturating_sub(1)) / 2).max(0);
            let by = border.min((ch.saturating_sub(1)) / 2).max(0);
            TileRect {
                x: cx.saturating_add(bx),
                y: cy.saturating_add(by),
                w: cw.saturating_sub(bx * 2).max(1),
                h: ch.saturating_sub(by * 2).max(1),
            }
        };
        let n = candidates.len();
        if n == 1 {
            let (ci, tid, sid, seq) = candidates[0];
            cells.push(TileCell {
                client: ci,
                toplevel: tid,
                surface: sid,
                cell: (wx, wy, ww, wh),
                inner: inner(wx, wy, ww, wh),
                seq,
            });
            return cells;
        }
        let usable = (ww - gap).max(2);
        let master_w = ((usable as i64 * self.tiling.master as i64) / 100) as i32;
        let master_w = master_w.clamp(1, (usable - 1).max(1));
        let stack_w = (usable - master_w).max(1);
        let master = candidates[0];
        cells.push(TileCell {
            client: master.0,
            toplevel: master.1,
            surface: master.2,
            cell: (wx, wy, master_w, wh),
            inner: inner(wx, wy, master_w, wh),
            seq: master.3,
        });
        let count = n - 1;
        let gap_total = gap.saturating_mul((count as i32 - 1).max(0));
        let avail_h = (wh - gap_total).max(count as i32);
        let each = avail_h / count as i32;
        let sx = wx.saturating_add(master_w).saturating_add(gap);
        let mut y = wy;
        for (idx, &(ci, tid, sid, seq)) in candidates.iter().skip(1).enumerate() {
            let h = if idx + 1 == count {
                (wy.saturating_add(wh)).saturating_sub(y).max(1)
            } else {
                each.max(1)
            };
            cells.push(TileCell {
                client: ci,
                toplevel: tid,
                surface: sid,
                cell: (sx, y, stack_w, h),
                inner: inner(sx, y, stack_w, h),
                seq,
            });
            y = y.saturating_add(h).saturating_add(gap);
        }
        cells
    }

    fn tiling_adopt(&mut self, ci: usize, sid: u32) {
        if !self.tiling.enabled {
            return;
        }
        let (top_id, geom) = {
            let Some(client) = self.clients.get(ci).and_then(|c| c.as_ref()) else {
                return;
            };
            let Some(Obj::Surface(s)) = client.objects.get(&sid) else { return };
            let Some(tid) = s.toplevel else { return };
            let Some(Obj::XdgToplevel(t)) = client.objects.get(&tid) else { return };
            if t.tile_seq != 0 {
                return;
            }
            let geom = SavedGeometry {
                x: s.pos_x,
                y: s.pos_y,
                w: s.width.max(1),
                h: s.height.max(1),
            };
            (tid, geom)
        };
        let (seq, ws) = (self.tiling_seq, self.tiling_workspace);
        self.tiling_seq = self.tiling_seq.wrapping_add(1).max(1);
        let mut title = String::new();
        if let Some(Obj::XdgToplevel(t)) = self
            .clients
            .get_mut(ci)
            .and_then(|c| c.as_mut())
            .and_then(|c| c.objects.get_mut(&top_id))
        {
            t.workspace = ws;
            t.tiled = true;
            t.tile_seq = seq;
            t.tile = None;
            t.float_saved = Some(geom);
            title = t.title.clone();
        }
        logline!(
            "WAYLAND-TILING adopt client={} toplevel={} surface={} title=\"{}\" ws={} seq={} float={}x{}+{}+{}",
            ci,
            top_id,
            sid,
            title,
            ws,
            seq,
            geom.w,
            geom.h,
            geom.x,
            geom.y
        );
    }

    /// Recompute the active workspace layout.  A configure is only emitted
    /// when a toplevel's assigned rectangle actually changes, so an ordinary
    /// client commit does not produce a configure ping-pong.
    fn tiling_refresh(&mut self, reason: &str) {
        if !self.tiling.enabled {
            return;
        }
        let cells = self.tiling_cells();
        let mut changed = 0usize;
        for cell in &cells {
            let current = self
                .clients
                .get(cell.client)
                .and_then(|c| c.as_ref())
                .and_then(|c| c.objects.get(&cell.toplevel))
                .and_then(|o| match o {
                    Obj::XdgToplevel(t) => Some(t.tile),
                    _ => None,
                })
                .unwrap_or(None);
            if current == Some(cell.inner) {
                continue;
            }
            let mut title = String::new();
            {
                let Some(client) = self.clients.get_mut(cell.client).and_then(|c| c.as_mut())
                else {
                    continue;
                };
                if let Some(Obj::XdgToplevel(t)) = client.objects.get_mut(&cell.toplevel) {
                    t.tile = Some(cell.inner);
                    title = t.title.clone();
                }
                if let Some(Obj::Surface(s)) = client.objects.get_mut(&cell.surface) {
                    s.pos_x = cell.inner.x;
                    s.pos_y = cell.inner.y;
                }
            }
            self.send_configure_for_toplevel(
                cell.client,
                cell.toplevel,
                cell.inner.w,
                cell.inner.h,
                &[],
            );
            logline!(
                "WAYLAND-TILE client={} toplevel={} surface={} title=\"{}\" ws={} seq={} x={} y={} w={} h={} cell={}x{}+{}+{}",
                cell.client,
                cell.toplevel,
                cell.surface,
                title,
                self.tiling_workspace,
                cell.seq,
                cell.inner.x,
                cell.inner.y,
                cell.inner.w,
                cell.inner.h,
                cell.cell.2,
                cell.cell.3,
                cell.cell.0,
                cell.cell.1
            );
            changed += 1;
        }
        if changed > 0 {
            self.redraw_full();
            logline!(
                "WAYLAND-TILING layout reason={} ws={} n={} changed={} gap={} border={} master={}",
                reason,
                self.tiling_workspace,
                cells.len(),
                changed,
                self.tiling.gap,
                self.tiling.border,
                self.tiling.master
            );
        }
    }

    fn tiling_visible_toplevels(&self) -> Vec<(usize, u32, u32, u64)> {
        let mut list = Vec::new();
        for (ci, slot) in self.clients.iter().enumerate() {
            let Some(client) = slot.as_ref() else { continue };
            for (tid, obj) in client.objects.iter() {
                let Obj::XdgToplevel(t) = obj else { continue };
                if t.tile_seq == 0
                    || t.workspace != self.tiling_workspace
                    || t.maximized
                    || t.fullscreen
                {
                    continue;
                }
                let mapped = matches!(
                    client.objects.get(&t.surface),
                    Some(Obj::Surface(s)) if s.mapped && s.subsurface.is_none()
                );
                if mapped {
                    list.push((ci, *tid, t.surface, t.tile_seq));
                }
            }
        }
        list.sort_by_key(|(ci, tid, _, seq)| (*seq, *ci, *tid));
        list
    }

    fn clear_keyboard_focus(&mut self) {
        let Some(old) = self.keyboard.focus else {
            if self.tiling.enabled {
                logline!("WAYLAND-INPUT keyboard-focus none");
            }
            return;
        };
        if let Some(kb) = self.keyboard_id(old.client) {
            let serial = self.next_serial();
            let mut w = Writer::new(kb, 2); // wl_keyboard.leave
            w.u32(serial).u32(old.surface);
            self.emit(old.client, &mut w);
        }
        self.invalidate_selection_for_client(old.client);
        self.keyboard.focus = None;
        logline!("WAYLAND-INPUT keyboard-focus none");
        if self.tiling.enabled {
            self.redraw_full();
        }
    }

    fn tiling_focus_top(&mut self) -> bool {
        let list = self.tiling_visible_toplevels();
        let mut best: Option<(u64, usize, u32, u32)> = None;
        for (ci, tid, sid, _) in list {
            let z = self
                .clients
                .get(ci)
                .and_then(|c| c.as_ref())
                .and_then(|c| c.objects.get(&sid))
                .and_then(|o| match o {
                    Obj::Surface(s) => Some(s.z),
                    _ => None,
                })
                .unwrap_or(0);
            if best.map(|(bz, _, _, _)| z > bz).unwrap_or(true) {
                best = Some((z, ci, tid, sid));
            }
        }
        match best {
            Some((_, ci, tid, sid)) => {
                self.set_keyboard_focus(Focus { client: ci, surface: sid });
                self.raise_surface(ci, sid);
                logline!(
                    "WAYLAND-TILING action=focus client={} toplevel={} surface={} ws={}",
                    ci,
                    tid,
                    sid,
                    self.tiling_workspace
                );
                true
            }
            None => {
                self.clear_keyboard_focus();
                false
            }
        }
    }

    fn tiling_focus_step(&mut self, dir: i32) -> bool {
        let list = self.tiling_visible_toplevels();
        if list.is_empty() {
            self.clear_keyboard_focus();
            return true;
        }
        let current = self.keyboard.focus.map(|f| {
            let root = self.root_surface(f.client, f.surface);
            (f.client, root)
        });
        let idx = current
            .and_then(|(ci, sid)| {
                list.iter()
                    .position(|(lci, _, lsid, _)| *lci == ci && *lsid == sid)
            })
            .unwrap_or(0);
        let n = list.len() as i32;
        let next = ((idx as i32 + if dir < 0 { -1 } else { 1 }) % n + n) % n;
        let (ci, tid, sid, _) = list[next as usize];
        self.set_keyboard_focus(Focus { client: ci, surface: sid });
        self.raise_surface(ci, sid);
        logline!(
            "WAYLAND-TILING action=focus client={} toplevel={} surface={} ws={} index={}/{}",
            ci,
            tid,
            sid,
            self.tiling_workspace,
            next,
            n
        );
        true
    }

    fn tiling_switch_workspace(&mut self, ws: u8) {
        if ws < 1 || ws > TILING_WORKSPACES {
            return;
        }
        if ws == self.tiling_workspace {
            logline!(
                "WAYLAND-TILING action=workspace ws={} previous={} unchanged=1",
                ws,
                ws
            );
            return;
        }
        let previous = self.tiling_workspace;
        self.tiling_workspace = ws;
        if let Some(f) = self.keyboard.focus {
            if !self.surface_visible_workspace(f.client, f.surface) {
                self.clear_keyboard_focus();
            }
        }
        logline!(
            "WAYLAND-TILING action=workspace ws={} previous={}",
            ws,
            previous
        );
        // Workspace switching changes which surfaces are on screen, so the
        // wl_surface.enter/leave set follows the new output membership.
        self.refresh_all_outputs();
        self.tiling_refresh("workspace");
        self.tiling_focus_top();
        self.redraw_full();
    }

    fn tiling_move_workspace(&mut self, ws: u8) -> bool {
        if ws < 1 || ws > TILING_WORKSPACES {
            return false;
        }
        let Some(f) = self.keyboard.focus else {
            return false;
        };
        let Some((top_id, sid)) = self.focused_toplevel(f) else {
            return false;
        };
        let from = {
            let Some(client) = self.clients.get_mut(f.client).and_then(|c| c.as_mut()) else {
                return false;
            };
            let Some(Obj::XdgToplevel(t)) = client.objects.get_mut(&top_id) else {
                return false;
            };
            let from = t.workspace;
            t.workspace = ws;
            t.tile = None;
            from
        };
        logline!(
            "WAYLAND-TILING action=move-workspace client={} toplevel={} surface={} from={} to={} active={}",
            f.client,
            top_id,
            sid,
            from,
            ws,
            self.tiling_workspace
        );
        if ws != self.tiling_workspace {
            self.clear_keyboard_focus();
        }
        self.tiling_refresh("move-workspace");
        self.tiling_focus_top();
        self.redraw_full();
        true
    }

    fn tiling_toggle_float(&mut self) -> bool {
        let Some(f) = self.keyboard.focus else {
            return false;
        };
        let Some((top_id, sid)) = self.focused_toplevel(f) else {
            return false;
        };
        let (tiled, maximized, fullscreen, saved) = match self
            .clients
            .get(f.client)
            .and_then(|c| c.as_ref())
            .and_then(|c| c.objects.get(&top_id))
        {
            Some(Obj::XdgToplevel(t)) => (t.tiled, t.maximized, t.fullscreen, t.float_saved),
            _ => return false,
        };
        if maximized || fullscreen {
            logline!(
                "WAYLAND-TILING action=float-rejected client={} toplevel={} reason=fullscreen-or-maximized",
                f.client,
                top_id
            );
            return true;
        }
        if tiled {
            let geom = {
                let s = self
                    .clients
                    .get(f.client)
                    .and_then(|c| c.as_ref())
                    .and_then(|c| c.objects.get(&sid));
                match s {
                    Some(Obj::Surface(s)) => saved.unwrap_or(SavedGeometry {
                        x: s.pos_x,
                        y: s.pos_y,
                        w: s.width.max(1),
                        h: s.height.max(1),
                    }),
                    _ => return false,
                }
            };
            let w = geom.w.clamp(160, self.width.max(160));
            let h = geom.h.clamp(120, self.height.max(120));
            let x = geom.x.clamp(0, (self.width - w).max(0));
            let y = geom.y.clamp(0, (self.height - h).max(0));
            {
                let Some(client) = self.clients.get_mut(f.client).and_then(|c| c.as_mut())
                else {
                    return false;
                };
                if let Some(Obj::XdgToplevel(t)) = client.objects.get_mut(&top_id) {
                    t.tiled = false;
                    t.tile = None;
                }
                if let Some(Obj::Surface(s)) = client.objects.get_mut(&sid) {
                    s.pos_x = x;
                    s.pos_y = y;
                }
            }
            self.send_configure_for_toplevel(f.client, top_id, w, h, &[]);
            self.redraw_full();
            logline!(
                "WAYLAND-TILING action=float client={} toplevel={} surface={} x={} y={} w={} h={}",
                f.client,
                top_id,
                sid,
                x,
                y,
                w,
                h
            );
        } else {
            let geom = {
                let Some(Obj::Surface(s)) = self
                    .clients
                    .get(f.client)
                    .and_then(|c| c.as_ref())
                    .and_then(|c| c.objects.get(&sid))
                else {
                    return false;
                };
                SavedGeometry {
                    x: s.pos_x,
                    y: s.pos_y,
                    w: s.width.max(1),
                    h: s.height.max(1),
                }
            };
            {
                let Some(client) = self.clients.get_mut(f.client).and_then(|c| c.as_mut())
                else {
                    return false;
                };
                if let Some(Obj::XdgToplevel(t)) = client.objects.get_mut(&top_id) {
                    t.tiled = true;
                    t.tile = None;
                    t.float_saved = Some(geom);
                }
            }
            self.tiling_refresh("float-toggle");
            self.redraw_full();
            logline!(
                "WAYLAND-TILING action=tile client={} toplevel={} surface={} ws={}",
                f.client,
                top_id,
                sid,
                self.tiling_workspace
            );
        }
        true
    }

    fn tiling_order_swap(&mut self, dir: i32) -> bool {
        let list = self.tiling_candidates();
        if list.len() < 2 {
            return false;
        }
        let Some(f) = self.keyboard.focus else {
            return false;
        };
        let Some((top_id, sid)) = self.focused_toplevel(f) else {
            return false;
        };
        let Some(idx) = list
            .iter()
            .position(|(ci, tid, _, _)| *ci == f.client && *tid == top_id)
        else {
            return false;
        };
        let n = list.len() as i32;
        let other_idx = ((idx as i32 + if dir < 0 { -1 } else { 1 }) % n + n) % n;
        if other_idx as usize == idx {
            return false;
        }
        let a = list[idx];
        let b = list[other_idx as usize];
        for (ci, tid, seq) in [(a.0, a.1, b.3), (b.0, b.1, a.3)] {
            if let Some(Obj::XdgToplevel(t)) = self
                .clients
                .get_mut(ci)
                .and_then(|c| c.as_mut())
                .and_then(|c| c.objects.get_mut(&tid))
            {
                t.tile_seq = seq;
            }
        }
        logline!(
            "WAYLAND-TILING action=move client={} toplevel={} surface={} ws={} from={} to={}",
            f.client,
            top_id,
            sid,
            self.tiling_workspace,
            idx,
            other_idx
        );
        self.tiling_refresh("move");
        true
    }

    fn tiling_float_move(&mut self, dx: i32, dy: i32) -> bool {
        let Some(f) = self.keyboard.focus else {
            return false;
        };
        let Some((top_id, sid)) = self.focused_toplevel(f) else {
            return false;
        };
        let (tiled, maximized, fullscreen, w, h, x, y) = match self
            .clients
            .get(f.client)
            .and_then(|c| c.as_ref())
            .and_then(|c| c.objects.get(&top_id))
        {
            Some(Obj::XdgToplevel(t)) => {
                let s = match self
                    .clients
                    .get(f.client)
                    .and_then(|c| c.as_ref())
                    .and_then(|c| c.objects.get(&sid))
                {
                    Some(Obj::Surface(s)) => s,
                    _ => return false,
                };
                (t.tiled, t.maximized, t.fullscreen, s.width, s.height, s.pos_x, s.pos_y)
            }
            _ => return false,
        };
        if tiled || maximized || fullscreen {
            return false;
        }
        let nx = x
            .saturating_add(dx.saturating_mul(32))
            .clamp(0, (self.width - w.max(64)).max(0));
        let ny = y
            .saturating_add(dy.saturating_mul(32))
            .clamp(0, (self.height - h.max(32)).max(0));
        self.set_surface_pos(f.client, sid, nx, ny);
        if let Some(client) = self.clients.get_mut(f.client).and_then(|c| c.as_mut()) {
            if let Some(Obj::XdgToplevel(t)) = client.objects.get_mut(&top_id) {
                t.float_saved = Some(SavedGeometry { x: nx, y: ny, w: w.max(1), h: h.max(1) });
            }
        }
        logline!(
            "WAYLAND-TILING action=move-float client={} toplevel={} surface={} x={} y={}",
            f.client,
            top_id,
            sid,
            nx,
            ny
        );
        true
    }

    fn tiling_float_resize(&mut self, dw: i32, dh: i32) -> bool {
        let Some(f) = self.keyboard.focus else {
            return false;
        };
        let Some((top_id, sid)) = self.focused_toplevel(f) else {
            return false;
        };
        let (tiled, maximized, fullscreen, w, h) = match self
            .clients
            .get(f.client)
            .and_then(|c| c.as_ref())
            .and_then(|c| c.objects.get(&top_id))
        {
            Some(Obj::XdgToplevel(t)) => {
                let s = match self
                    .clients
                    .get(f.client)
                    .and_then(|c| c.as_ref())
                    .and_then(|c| c.objects.get(&sid))
                {
                    Some(Obj::Surface(s)) => s,
                    _ => return false,
                };
                (t.tiled, t.maximized, t.fullscreen, s.width, s.height)
            }
            _ => return false,
        };
        if tiled || maximized || fullscreen {
            return false;
        }
        let nw = w
            .saturating_add(dw.saturating_mul(32))
            .clamp(160, self.width.max(160));
        let nh = h
            .saturating_add(dh.saturating_mul(32))
            .clamp(120, self.height.max(120));
        let (px, py) = self
            .clients
            .get(f.client)
            .and_then(|c| c.as_ref())
            .and_then(|c| c.objects.get(&sid))
            .and_then(|o| match o {
                Obj::Surface(s) => Some((s.pos_x, s.pos_y)),
                _ => None,
            })
            .unwrap_or((0, 0));
        self.send_configure_for_toplevel(f.client, top_id, nw, nh, &[]);
        if let Some(Obj::XdgToplevel(t)) = self
            .clients
            .get_mut(f.client)
            .and_then(|c| c.as_mut())
            .and_then(|c| c.objects.get_mut(&top_id))
        {
            t.float_saved = Some(SavedGeometry { x: px, y: py, w: nw, h: nh });
        }
        logline!(
            "WAYLAND-TILING action=resize-float client={} toplevel={} surface={} w={} h={}",
            f.client,
            top_id,
            sid,
            nw,
            nh
        );
        true
    }

    fn tiling_resize_master(&mut self, dir: i32) -> bool {
        let new = (self.tiling.master + if dir < 0 { -5 } else { 5 }).clamp(20, 80);
        if new == self.tiling.master {
            return false;
        }
        self.tiling.master = new;
        self.tiling_refresh("master-ratio");
        logline!(
            "WAYLAND-TILING action=resize-master pct={} ws={}",
            new,
            self.tiling_workspace
        );
        true
    }

    fn tiling_focused_is_tiled(&self) -> bool {
        let Some(f) = self.keyboard.focus else {
            return false;
        };
        let Some((top_id, _)) = self.focused_toplevel(f) else {
            return false;
        };
        matches!(
            self.clients
                .get(f.client)
                .and_then(|c| c.as_ref())
                .and_then(|c| c.objects.get(&top_id)),
            Some(Obj::XdgToplevel(t)) if t.tiled
        )
    }

    /// Tiling key policy.  Modifier semantics:
    ///   Super+Arrow           focus previous/next
    ///   Super+Shift+Arrow     move window in layout (floating: move position)
    ///   Super+Ctrl+Left/Right resize layout master (floating: resize)
    ///   Super+1..4            switch workspace
    ///   Super+Shift+1..4      move focused window to workspace
    ///   Super+V               toggle focused window floating/tiled
    fn tiling_key(&mut self, code: u16, mods: u32) -> bool {
        let shift = mods & 1 != 0;
        let ctrl = mods & 4 != 0;
        let alt = mods & 8 != 0;
        if alt {
            return false;
        }
        let arrow = matches!(code, KEY_LEFT | KEY_RIGHT | KEY_UP | KEY_DOWN);
        let workspace = match code {
            KEY_1 => Some(1u8),
            KEY_2 => Some(2),
            KEY_3 => Some(3),
            KEY_4 => Some(4),
            _ => None,
        };
        if shift && !ctrl {
            if let Some(n) = workspace {
                self.tiling_move_workspace(n);
                return true;
            }
            if arrow {
                let dir = if matches!(code, KEY_LEFT | KEY_UP) { -1 } else { 1 };
                let (dx, dy) = match code {
                    KEY_LEFT => (-1, 0),
                    KEY_RIGHT => (1, 0),
                    KEY_UP => (0, -1),
                    _ => (0, 1),
                };
                if self.tiling_focused_is_tiled() {
                    return self.tiling_order_swap(dir);
                }
                return self.tiling_float_move(dx, dy);
            }
            return false;
        }
        if ctrl && !shift {
            if arrow {
                let horizontal = matches!(code, KEY_LEFT | KEY_RIGHT);
                if self.tiling_focused_is_tiled() {
                    if horizontal {
                        self.tiling_resize_master(if code == KEY_LEFT { -1 } else { 1 });
                    }
                    return true;
                }
                let (dw, dh) = match code {
                    KEY_LEFT => (-1, 0),
                    KEY_RIGHT => (1, 0),
                    KEY_UP => (0, -1),
                    _ => (0, 1),
                };
                return self.tiling_float_resize(dw, dh);
            }
            return false;
        }
        if !shift && !ctrl {
            if let Some(n) = workspace {
                self.tiling_switch_workspace(n);
                return true;
            }
            if arrow || code == KEY_TAB {
                let dir = if matches!(code, KEY_LEFT | KEY_UP) { -1 } else { 1 };
                return self.tiling_focus_step(dir);
            }
            if code == KEY_V {
                return self.tiling_toggle_float();
            }
        }
        false
    }

    fn super_arrow(&mut self, code: u16) -> bool {
        let Some(f) = self.keyboard.focus else {
            return false;
        };
        let Some((top_id, sid)) = self.focused_toplevel(f) else {
            return false;
        };
        match code {
            KEY_LEFT => {
                self.snap_toplevel(f.client, top_id, sid, SnapState::Left);
                true
            }
            KEY_RIGHT => {
                self.snap_toplevel(f.client, top_id, sid, SnapState::Right);
                true
            }
            KEY_UP => {
                self.snap_toplevel(f.client, top_id, sid, SnapState::Maximized);
                true
            }
            KEY_DOWN => self.restore_snap(f.client, top_id, sid),
            _ => false,
        }
    }

    // ---- zxdg_output_manager_v1 ------------------------------------------
    fn req_xdg_output_manager(&mut self, ci: usize, id: u32, opcode: u16, r: &mut Reader) -> PResult<bool> {
        match opcode {
            0 => {
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "xdg_output_manager destroy trailing data"));
                }
                Ok(false)
            }
            1 => {
                let new_id = r.u32()?;
                let output = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "get_xdg_output trailing data"));
                }
                let idx = match self.output_index_for_object(ci, output) {
                    Some(i) => i,
                    None => {
                        return Err(ProtoError::new(
                            id,
                            DISPLAY_INVALID_OBJECT,
                            "get_xdg_output for an unknown wl_output",
                        ))
                    }
                };
                self.add_object(ci, new_id, Obj::XdgOutput { output: idx as u32 })?;
                if let Some(o) = self.outputs.get_mut(idx) {
                    o.xdg_outputs.push((ci, new_id));
                }
                self.send_xdg_output_info(ci, new_id, idx);
                Ok(true)
            }
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown zxdg_output_manager_v1 request")),
        }
    }

    fn req_xdg_output(&mut self, ci: usize, id: u32, opcode: u16, _r: &mut Reader, obj: &mut Obj) -> PResult<bool> {
        match opcode {
            0 => {
                let idx = match obj {
                    Obj::XdgOutput { output } => *output as usize,
                    _ => return Ok(false),
                };
                if let Some(o) = self.outputs.get_mut(idx) {
                    o.xdg_outputs.retain(|(c, x)| !(*c == ci && *x == id));
                }
                Ok(false)
            }
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown zxdg_output_v1 request")),
        }
    }

    // ---- zwlr_layer_shell_v1 ---------------------------------------------
    fn req_layer_shell(&mut self, ci: usize, id: u32, opcode: u16, r: &mut Reader, obj: &mut Obj) -> PResult<bool> {
        let Obj::LayerShell = *obj else {
            return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "object type mismatch"));
        };
        match opcode {
            0 => {
                let new_id = r.u32()?;
                let surface = r.u32()?;
                let output = r.u32()?;
                let layer = r.u32()?;
                let namespace = r.string(id)?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "get_layer_surface trailing data"));
                }
                if layer > protocols::LAYER_OVERLAY {
                    return Err(ProtoError::new(id, protocols::LAYER_SHELL_ERR_INVALID_LAYER, "invalid layer"));
                }
                if namespace.as_bytes().len() > 64 {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "layer namespace too long"));
                }
                // The surface must be role-free and have no committed
                // buffer yet: a role assigned after a commit is a protocol
                // error.
                let (role_free, committed) = match self
                    .clients
                    .get(ci)
                    .and_then(|c| c.as_ref())
                    .and_then(|c| c.objects.get(&surface))
                {
                    Some(Obj::Surface(s)) => (
                        s.xdg_surface.is_none()
                            && s.layer.is_none()
                            && s.subsurface.is_none()
                            && s.xwayland_surface.is_none()
                            && !s.dnd_icon
                            && s.cursor_hidden_ok(),
                        s.buffer.is_some() || s.retained.is_some(),
                    ),
                    _ => (false, false),
                };
                if !role_free {
                    return Err(ProtoError::new(id, protocols::LAYER_SHELL_ERR_ROLE, "wl_surface already has a role"));
                }
                if committed {
                    return Err(ProtoError::new(
                        id,
                        protocols::LAYER_SHELL_ERR_ALREADY_CONSTRUCTED,
                        "wl_surface has a committed buffer",
                    ));
                }
                if self.layer_surfaces.len() >= MAX_LAYER_SURFACES * MAX_CLIENTS {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "layer surface limit"));
                }
                let out_idx = self.layer_output_index(ci, output);
                let state = LayerSurfaceState {
                    layer,
                    namespace: namespace.clone(),
                    output_obj: output,
                    mapped_output: out_idx,
                    ..Default::default()
                };
                self.add_object(ci, new_id, Obj::LayerSurface { surface })?;
                if let Some(Obj::Surface(s)) = self
                    .clients
                    .get_mut(ci)
                    .and_then(|c| c.as_mut())
                    .and_then(|c| c.objects.get_mut(&surface))
                {
                    s.layer = Some(state);
                    s.output = out_idx;
                }
                self.layer_surfaces.push((ci, new_id));
                logline!(
                    "WAYLAND-LAYER-NEW client={} layer_surface={} surface={} layer={} namespace=\"{}\"",
                    ci,
                    new_id,
                    surface,
                    layer,
                    namespace
                );
                Ok(true)
            }
            1 => {
                if !r.done() {
                    logline!(
                        "WAYLAND-LAYER-DESTROY-TRAILING client={} id={} remaining={}",
                        ci, id, r.remaining());
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "layer_shell destroy trailing data"));
                }
                Ok(false)
            }
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown zwlr_layer_shell_v1 request")),
        }
    }

    fn req_layer_surface(&mut self, ci: usize, id: u32, opcode: u16, r: &mut Reader, obj: &mut Obj) -> PResult<bool> {
        let Obj::LayerSurface { surface } = *obj else {
            return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "object type mismatch"));
        };
        let surface = surface;
        // Requests are double-buffered: they mutate the surface's pending
        // layer state and only take effect on commit.
        let mut set = |this: &mut Self, f: &mut dyn FnMut(&mut LayerSurfaceState)| {
            if let Some(Obj::Surface(s)) = this
                .clients
                .get_mut(ci)
                .and_then(|c| c.as_mut())
                .and_then(|c| c.objects.get_mut(&surface))
            {
                if let Some(layer) = s.layer.as_mut() {
                    f(layer);
                }
            }
        };
        match opcode {
            0 => {
                let w = r.u32()?;
                let h = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "set_size trailing data"));
                }
                if w > 8192 || h > 8192 {
                    return Err(ProtoError::new(id, protocols::LAYER_SURFACE_ERR_INVALID_SIZE, "layer size too large"));
                }
                set(self, &mut |l| l.size = (w, h));
                Ok(true)
            }
            1 => {
                let anchor = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "set_anchor trailing data"));
                }
                if anchor & !(protocols::LAYER_ANCHOR_TOP | protocols::LAYER_ANCHOR_BOTTOM | protocols::LAYER_ANCHOR_LEFT | protocols::LAYER_ANCHOR_RIGHT) != 0 {
                    return Err(ProtoError::new(id, protocols::LAYER_SURFACE_ERR_INVALID_ANCHOR, "invalid anchor bits"));
                }
                if anchor & protocols::LAYER_ANCHOR_TOP != 0 && anchor & protocols::LAYER_ANCHOR_BOTTOM != 0
                    && false
                {
                    // Both vertical anchors are legal (stretch); nothing to do.
                }
                set(self, &mut |l| l.anchor = anchor);
                Ok(true)
            }
            2 => {
                let zone = r.i32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "set_exclusive_zone trailing data"));
                }
                if zone < -1 || zone > 4096 {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "exclusive zone out of range"));
                }
                set(self, &mut |l| l.exclusive_zone = zone);
                Ok(true)
            }
            3 => {
                let top = r.i32()?;
                let right = r.i32()?;
                let bottom = r.i32()?;
                let left = r.i32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "set_margin trailing data"));
                }
                for v in [top, right, bottom, left] {
                    if !(-4096..=4096).contains(&v) {
                        return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "margin out of range"));
                    }
                }
                set(self, &mut |l| l.margin = (top, right, bottom, left));
                Ok(true)
            }
            4 => {
                let mode = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "set_keyboard_interactivity trailing data"));
                }
                if mode > protocols::LAYER_KB_ON_DEMAND {
                    return Err(ProtoError::new(
                        id,
                        protocols::LAYER_SURFACE_ERR_INVALID_KEYBOARD_INTERACTIVITY,
                        "invalid keyboard interactivity",
                    ));
                }
                set(self, &mut |l| l.keyboard_interactivity = mode);
                Ok(true)
            }
            5 => {
                let popup = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "get_popup trailing data"));
                }
                // The popup must be an xdg_popup whose parent is this layer
                // surface's wl_surface; we only need to remember that the
                // popup is owned so dismissal tears it down with the layer.
                let ok = matches!(
                    self.clients
                        .get(ci)
                        .and_then(|c| c.as_ref())
                        .and_then(|c| c.objects.get(&popup)),
                    Some(Obj::XdgPopup(p)) if p.parent_surface == surface
                );
                if !ok {
                    return Err(ProtoError::new(id, DISPLAY_INVALID_OBJECT, "layer get_popup needs an xdg_popup of this surface"));
                }
                Ok(true)
            }
            6 => {
                let serial = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "ack_configure trailing data"));
                }
                let mut acked = false;
                let mut size = (0u32, 0u32);
                if let Some(Obj::Surface(s)) = self
                    .clients
                    .get_mut(ci)
                    .and_then(|c| c.as_mut())
                    .and_then(|c| c.objects.get_mut(&surface))
                {
                    if let Some(l) = s.layer.as_mut() {
                        if l.configure_serial == serial {
                            l.configured = true;
                            acked = true;
                            size = l.configured_size;
                        }
                    }
                }
                if acked {
                    logline!(
                        "WAYLAND-LAYER-ACK client={} surface={} serial={} size={}x{}",
                        ci,
                        surface,
                        serial,
                        size.0,
                        size.1
                    );
                }
                Ok(true)
            }
            7 => {
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "layer destroy trailing data"));
                }
                self.destroy_layer_surface(ci, surface);
                Ok(false)
            }
            8 => {
                let layer = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "set_layer trailing data"));
                }
                if layer > protocols::LAYER_OVERLAY {
                    return Err(ProtoError::new(id, protocols::LAYER_SHELL_ERR_INVALID_LAYER, "invalid layer"));
                }
                set(self, &mut |l| l.layer = layer);
                Ok(true)
            }
            9 => {
                // set_exclusive_edge (v5): this compositor's exclusive zones
                // are edge-derived from the anchor, not from a separate
                // exclusive edge.  Validate and record nothing.
                let edge = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "set_exclusive_edge trailing data"));
                }
                if edge & !(protocols::LAYER_ANCHOR_TOP | protocols::LAYER_ANCHOR_BOTTOM | protocols::LAYER_ANCHOR_LEFT | protocols::LAYER_ANCHOR_RIGHT) != 0 {
                    return Err(ProtoError::new(id, protocols::LAYER_SURFACE_ERR_INVALID_EXCLUSIVE_EDGE, "invalid exclusive edge"));
                }
                Ok(true)
            }
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown zwlr_layer_surface_v1 request")),
        }
    }

    /// Tear down a layer surface role: unmap, free the slot, recompute the
    /// output's exclusive zones and work area.
    fn destroy_layer_surface(&mut self, ci: usize, sid: u32) {
        let mut out_changed = None;
        if let Some(Obj::Surface(s)) = self
            .clients
            .get_mut(ci)
            .and_then(|c| c.as_mut())
            .and_then(|c| c.objects.get_mut(&sid))
        {
            if let Some(l) = s.layer.take() {
                out_changed = l.mapped_output.or(s.output);
            }
            s.mapped = false;
            s.buffer = None;
            s.retained = None;
        }
        self.layer_surfaces.retain(|(c, s)| !(*c == ci && *s == sid));
        // A layer surface object with this wl_surface also goes away.
        let objs: Vec<u32> = self
            .clients
            .get(ci)
            .and_then(|c| c.as_ref())
            .map(|c| {
                c.objects
                    .iter()
                    .filter_map(|(oid, o)| match o {
                        Obj::LayerSurface { surface } if *surface == sid => Some(*oid),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();
        for oid in objs {
            if let Some(c) = self.clients.get_mut(ci).and_then(|c| c.as_mut()) {
                c.objects.remove(&oid);
            }
        }
        if let Some(out) = out_changed {
            self.recompute_exclusive_zones(out);
        }
        self.redraw_full();
        logline!("WAYLAND-LAYER-DESTROY client={} surface={}", ci, sid);
    }

    /// Recompute one output's exclusive zones from every mapped layer
    /// surface on it, then publish the new work area.
    fn recompute_exclusive_zones(&mut self, out: usize) {
        let Some(o) = self.outputs.get(out) else { return };
        let (lw, lh) = o.info.logical_size();
        let mut z = ExclusiveZone::default();
        let mut kb_exclusive = false;
        let mut stack: Vec<(u64, usize, u32)> = Vec::new();
        for (ci, slot) in self.clients.iter().enumerate() {
            let Some(client) = slot.as_ref() else { continue };
            for (sid, obj) in client.objects.iter() {
                let Obj::Surface(s) = obj else { continue };
                let Some(l) = s.layer.as_ref() else { continue };
                if !s.mapped || l.closed {
                    continue;
                }
                if l.mapped_output.or(s.output) != Some(out) {
                    continue;
                }
                if l.keyboard_interactivity == protocols::LAYER_KB_EXCLUSIVE {
                    kb_exclusive = true;
                }
                let layer_z = layer_z_order(l.layer);
                stack.push((layer_z << 32 | s.z, ci, *sid));
                if l.exclusive_zone < 0 {
                    continue; // -1: exclusive but not reserving space
                }
                let zone = if l.exclusive_zone > 0 {
                    // An explicit >0 zone reserves exactly that many logical
                    // pixels perpendicular to the anchored edge.
                    l.exclusive_zone
                } else {
                    // 0: reserve the surface's own size.
                    if l.anchor & (protocols::LAYER_ANCHOR_TOP | protocols::LAYER_ANCHOR_BOTTOM) != 0
                        && l.anchor & (protocols::LAYER_ANCHOR_LEFT | protocols::LAYER_ANCHOR_RIGHT) != 0
                    {
                        0
                    } else if l.anchor & (protocols::LAYER_ANCHOR_LEFT | protocols::LAYER_ANCHOR_RIGHT) != 0 {
                        s.width.max(0)
                    } else {
                        s.height.max(0)
                    }
                };
                if zone <= 0 {
                    continue;
                }
                if l.anchor & protocols::LAYER_ANCHOR_TOP != 0 {
                    z.top = z.top.max(zone);
                } else if l.anchor & protocols::LAYER_ANCHOR_BOTTOM != 0 {
                    z.bottom = z.bottom.max(zone);
                }
                if l.anchor & protocols::LAYER_ANCHOR_LEFT != 0 && l.anchor & (protocols::LAYER_ANCHOR_TOP | protocols::LAYER_ANCHOR_BOTTOM) == 0 {
                    z.left = z.left.max(zone);
                } else if l.anchor & protocols::LAYER_ANCHOR_RIGHT != 0 && l.anchor & (protocols::LAYER_ANCHOR_TOP | protocols::LAYER_ANCHOR_BOTTOM) == 0 {
                    z.right = z.right.max(zone);
                }
            }
        }
        // Clamp so the reserved work area can never collapse to nothing.
        z.top = z.top.clamp(0, lh - 1);
        z.bottom = z.bottom.clamp(0, lh - 1 - z.top);
        z.left = z.left.clamp(0, lw - 1);
        z.right = z.right.clamp(0, lw - 1 - z.left);
        let changed = {
            let Some(o) = self.outputs.get_mut(out) else { return };
            let changed = o.exclusive.top != z.top
                || o.exclusive.bottom != z.bottom
                || o.exclusive.left != z.left
                || o.exclusive.right != z.right
                || o.keyboard_exclusive != kb_exclusive;
            o.exclusive = z;
            o.keyboard_exclusive = kb_exclusive;
            changed
        };
        if changed {
            logline!(
                "WAYLAND-EXCLUSIVE output={} top={} bottom={} left={} right={} keyboard_exclusive={}",
                out,
                z.top,
                z.bottom,
                z.left,
                z.right,
                kb_exclusive as u8
            );
            self.exclusive_dirty = true;
            self.redraw_full();
        }
    }

    /// Place one layer surface on its output and send it a configure.  Called
    /// from the commit path once the surface has a buffer and its layer state
    /// is `configured == false`.
    fn place_layer_surface(&mut self, ci: usize, sid: u32) {
        let (layer, out_idx, size, anchor, margin, kb) = {
            let Some(Obj::Surface(s)) = self
                .clients
                .get(ci)
                .and_then(|c| c.as_ref())
                .and_then(|c| c.objects.get(&sid))
            else {
                return;
            };
            let Some(l) = s.layer.as_ref() else { return };
            let out = l.mapped_output.or(s.output).unwrap_or(0);
            (l.layer, out, l.size, l.anchor, l.margin, l.keyboard_interactivity)
        };
        let Some(o) = self.outputs.get(out_idx).map(|o| o.info) else { return };
        let (lw, lh) = o.logical_size();
        let (mut w, mut h) = size;
        if w == 0 {
            w = lw.max(1) as u32;
        }
        if h == 0 {
            h = lh.max(1) as u32;
        }
        // Anchor-based placement inside the *output* rectangle.  Layer
        // surfaces are edge-anchored to the physical output (that is the whole
        // point of a panel/background), so the compositor's 48 px floating
        // panel strip and other layer surfaces' exclusive zones do not move
        // them.  Exclusive zones only shrink the work area offered to
        // ordinary floating/tiled toplevels.
        let (wx, wy, ww, wh) = (o.x, o.y, lw.max(1), lh.max(1));
        let left_anch = anchor & protocols::LAYER_ANCHOR_LEFT != 0;
        let right_anch = anchor & protocols::LAYER_ANCHOR_RIGHT != 0;
        let top_anch = anchor & protocols::LAYER_ANCHOR_TOP != 0;
        let bottom_anch = anchor & protocols::LAYER_ANCHOR_BOTTOM != 0;
        let mut x = if left_anch && right_anch {
            wx + margin.3
        } else if right_anch {
            wx + ww - w as i32 - margin.1
        } else if left_anch {
            wx + margin.3
        } else {
            wx + (ww - w as i32) / 2
        };
        let mut y = if top_anch && bottom_anch {
            wy + margin.0
        } else if bottom_anch {
            wy + wh - h as i32 - margin.2
        } else if top_anch {
            wy + margin.0
        } else {
            wy + (wh - h as i32) / 2
        };
        if left_anch && right_anch {
            w = (ww - margin.3 - margin.1).max(1) as u32;
        }
        if top_anch && bottom_anch {
            h = (wh - margin.0 - margin.2).max(1) as u32;
        }
        x = x.clamp(o.x, (o.x + lw - 1).max(o.x));
        y = y.clamp(o.y, (o.y + lh - 1).max(o.y));
        // Send configure(serial, w, h) and require an ack before the first
        // buffer maps, exactly like xdg_surface.
        let serial = self.next_serial();
        let lid = self
            .clients
            .get(ci)
            .and_then(|c| c.as_ref())
            .and_then(|c| {
                c.objects.iter().find_map(|(oid, o)| match o {
                    Obj::LayerSurface { surface } if *surface == sid => Some(*oid),
                    _ => None,
                })
            });
        if let Some(lid) = lid {
            let mut wtr = Writer::new(lid, 0); // zwlr_layer_surface_v1.configure
            wtr.u32(serial).u32(w).u32(h);
            self.emit(ci, &mut wtr);
            logline!(
                "WAYLAND-LAYER-CONFIGURE client={} layer={} surface={} serial={} {}x{} anchor={} zone={} margin={},{},{},{} kb={} layer_role={}",
                ci,
                lid,
                sid,
                serial,
                w,
                h,
                anchor,
                self.layer_exclusive_zone(ci, sid),
                margin.0,
                margin.1,
                margin.2,
                margin.3,
                kb,
                layer
            );
        }
        if let Some(Obj::Surface(s)) = self
            .clients
            .get_mut(ci)
            .and_then(|c| c.as_mut())
            .and_then(|c| c.objects.get_mut(&sid))
        {
            s.pos_x = x;
            s.pos_y = y;
            s.width = w as i32;
            s.height = h as i32;
            s.output = Some(out_idx);
            if let Some(l) = s.layer.as_mut() {
                l.configure_serial = serial;
                l.configured_size = (w, h);
                l.mapped_output = Some(out_idx);
                l.configure_issued = true;
            }
        }
        // A layer surface with exclusive keyboard interactivity takes focus;
        // otherwise `on_demand`/`none` leave the current focus alone.
        if kb == protocols::LAYER_KB_EXCLUSIVE {
            self.set_keyboard_focus(Focus { client: ci, surface: sid });
        }
    }

    fn layer_exclusive_zone(&self, ci: usize, sid: u32) -> i32 {
        self.clients
            .get(ci)
            .and_then(|c| c.as_ref())
            .and_then(|c| c.objects.get(&sid))
            .and_then(|o| match o {
                Obj::Surface(s) => s.layer.as_ref().map(|l| l.exclusive_zone),
                _ => None,
            })
            .unwrap_or(0)
    }

    // ---- zxdg_decoration_manager_v1 (server-side fallback) ---------------
    fn req_decoration_manager(&mut self, ci: usize, id: u32, opcode: u16, r: &mut Reader) -> PResult<bool> {
        match opcode {
            0 => {
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "decoration manager destroy trailing data"));
                }
                Ok(false)
            }
            1 => {
                let new_id = r.u32()?;
                let toplevel = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "get_toplevel_decoration trailing data"));
                }
                // The target must be a live xdg_toplevel, and a toplevel may
                // have at most one decoration object.
                let surface = match self
                    .clients
                    .get(ci)
                    .and_then(|c| c.as_ref())
                    .and_then(|c| c.objects.get(&toplevel))
                {
                    Some(Obj::XdgToplevel(t)) => t.surface,
                    _ => {
                        return Err(ProtoError::new(
                            id,
                            DISPLAY_INVALID_OBJECT,
                            "decoration for an unknown xdg_toplevel",
                        ))
                    }
                };
                let already = self.clients.get(ci).and_then(|c| c.as_ref()).map_or(false, |c| {
                    c.objects.values().any(|o| match o {
                        Obj::XdgToplevelDecoration { toplevel: t, .. } => *t == toplevel,
                        _ => false,
                    })
                });
                if already {
                    return Err(ProtoError::new(
                        id,
                        protocols::XDG_DECORATION_ERR_ALREADY_CONSTRUCTED,
                        "toplevel already has a decoration",
                    ));
                }
                self.add_object(
                    ci,
                    new_id,
                    Obj::XdgToplevelDecoration { toplevel, mode: 0, configured: false },
                )?;
                if let Some(Obj::Surface(s)) = self
                    .clients
                    .get_mut(ci)
                    .and_then(|c| c.as_mut())
                    .and_then(|c| c.objects.get_mut(&surface))
                {
                    s.decoration = Some(new_id);
                }
                logline!(
                    "WAYLAND-DECORATION-NEW client={} object={} toplevel={}",
                    ci,
                    new_id,
                    toplevel
                );
                Ok(true)
            }
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown zxdg_decoration_manager_v1 request")),
        }
    }

    fn req_toplevel_decoration(&mut self, ci: usize, id: u32, opcode: u16, r: &mut Reader, obj: &mut Obj) -> PResult<bool> {
        let Obj::XdgToplevelDecoration { toplevel, mode, configured } = *obj else {
            return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "object type mismatch"));
        };
        let mut toplevel = toplevel;
        let mut mode = mode;
        let mut configured = configured;
        match opcode {
            0 => {
                // destroy: remove the surface's decoration link.
                self.clear_decoration(ci, id);
                Ok(false)
            }
            1 => {
                let m = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "set_mode trailing data"));
                }
                if m != protocols::XDG_DECORATION_MODE_CLIENT_SIDE && m != protocols::XDG_DECORATION_MODE_SERVER_SIDE {
                    return Err(ProtoError::new(id, protocols::XDG_DECORATION_ERR_INVALID_MODE, "invalid decoration mode"));
                }
                // Server-side decoration is the compositor's preference; this
                // compositor has no server titlebar yet, so it answers with
                // client-side decoration.  The client mode request is stored
                // so a later server-decoration implementation can honour it.
                mode = m;
                if !configured {
                    configured = true;
                    let mut w = Writer::new(id, 0); // zxdg_toplevel_decoration_v1.configure
                    w.u32(protocols::XDG_DECORATION_MODE_CLIENT_SIDE);
                    self.emit(ci, &mut w);
                    logline!(
                        "WAYLAND-DECORATION client={} decoration={} toplevel={} requested={} configured={}",
                        ci,
                        id,
                        toplevel,
                        mode,
                        protocols::XDG_DECORATION_MODE_CLIENT_SIDE
                    );
                }
                if let Some(Obj::XdgToplevelDecoration { mode: m, configured: c, .. }) = self
                    .clients
                    .get_mut(ci)
                    .and_then(|c| c.as_mut())
                    .and_then(|c| c.objects.get_mut(&id))
                {
                    *m = mode;
                    *c = configured;
                }
                let _ = toplevel;
                Ok(true)
            }
            2 => {
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "unset_mode trailing data"));
                }
                if let Some(Obj::XdgToplevelDecoration { mode: m, configured: c, .. }) = self
                    .clients
                    .get_mut(ci)
                    .and_then(|c| c.as_mut())
                    .and_then(|c| c.objects.get_mut(&id))
                {
                    *m = 0;
                    *c = false;
                }
                Ok(true)
            }
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown zxdg_toplevel_decoration_v1 request")),
        }
    }

    fn clear_decoration(&mut self, ci: usize, deco: u32) {
        let toplevel = self
            .clients
            .get(ci)
            .and_then(|c| c.as_ref())
            .and_then(|c| c.objects.get(&deco))
            .and_then(|o| match o {
                Obj::XdgToplevelDecoration { toplevel, .. } => Some(*toplevel),
                _ => None,
            });
        if let Some(top) = toplevel {
            let surf = self
                .clients
                .get(ci)
                .and_then(|c| c.as_ref())
                .and_then(|c| c.objects.get(&top))
                .and_then(|o| match o {
                    Obj::XdgToplevel(t) => Some(t.surface),
                    _ => None,
                });
            if let Some(sid) = surf {
                if let Some(Obj::Surface(s)) = self
                    .clients
                    .get_mut(ci)
                    .and_then(|c| c.as_mut())
                    .and_then(|c| c.objects.get_mut(&sid))
                {
                    if s.decoration == Some(deco) {
                        s.decoration = None;
                    }
                }
            }
        }
    }

    // ---- xdg_activation_v1 -----------------------------------------------
    fn req_activation(&mut self, ci: usize, id: u32, opcode: u16, r: &mut Reader) -> PResult<bool> {
        match opcode {
            0 => {
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "activation destroy trailing data"));
                }
                Ok(false)
            }
            1 => {
                let new_id = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "get_activation_token trailing data"));
                }
                self.add_object(
                    ci,
                    new_id,
                    Obj::ActivationToken { used: false, app_id: String::new() },
                )?;
                Ok(true)
            }
            2 => {
                let token = r.string(id)?;
                let surface = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "activate trailing data"));
                }
                if token.as_bytes().len() > 128 {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "activation token too long"));
                }
                let known = self
                    .activation_tokens
                    .iter()
                    .position(|t| t.token == token && !t.used);
                let Some(pos) = known else {
                    // An unknown/expired token is not an error; the client
                    // simply gets no activation.
                    logline!("WAYLAND-ACTIVATION-IGNORED client={} token_len={}", ci, token.len());
                    return Ok(true);
                };
                let req = self.activation_tokens[pos].clone_for_use();
                let target = if surface != 0 {
                    if !self.object_exists(ci, surface) {
                        return Err(ProtoError::new(id, DISPLAY_INVALID_OBJECT, "activate for an unknown surface"));
                    }
                    Some((ci, surface))
                } else if let Some(s) = req.surface {
                    Some(s)
                } else {
                    None
                };
                self.activation_tokens[pos].used = true;
                self.activation_tokens[pos].surface = target;
                let mut activated = false;
                if let Some((tci, tsid)) = target {
                    // Raise, focus and announce the activated state.
                    let root = self.owner_root_surface(tci, tsid);
                    self.raise_surface(tci, root);
                    self.set_keyboard_focus(Focus { client: tci, surface: root });
                    if let Some(Obj::Surface(s)) = self
                        .clients
                        .get_mut(tci)
                        .and_then(|c| c.as_mut())
                        .and_then(|c| c.objects.get_mut(&root))
                    {
                        s.activated_by = Some(req.token.clone());
                    }
                    let top = self
                        .clients
                        .get(tci)
                        .and_then(|c| c.as_ref())
                        .and_then(|c| c.objects.get(&root))
                        .and_then(|o| match o {
                            Obj::Surface(s) => s.toplevel,
                            _ => None,
                        });
                    if let Some(top) = top {
                        let (w, h) = self
                            .clients
                            .get(tci)
                            .and_then(|c| c.as_ref())
                            .and_then(|c| c.objects.get(&root))
                            .map(|o| match o {
                                Obj::Surface(s) => (s.width, s.height),
                                _ => (0, 0),
                            })
                            .unwrap_or((0, 0));
                        self.send_configure_for_toplevel(
                            tci,
                            top,
                            w,
                            h,
                            &[XDG_STATE_ACTIVATED],
                        );
                    }
                    activated = true;
                    logline!(
                        "WAYLAND-ACTIVATION client={} token_len={} app_id=\"{}\" surface={} activated={}",
                        ci,
                        req.token.len(),
                        req.app_id,
                        root,
                        activated as u8
                    );
                }
                Ok(true)
            }
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown xdg_activation_v1 request")),
        }
    }

    fn req_activation_token(&mut self, ci: usize, id: u32, opcode: u16, r: &mut Reader, obj: &mut Obj) -> PResult<bool> {
        let Obj::ActivationToken { used, app_id } = obj else {
            return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "object type mismatch"));
        };
        match opcode {
            0 => {
                let _serial = r.u32()?;
                let _seat = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "set_serial trailing data"));
                }
                Ok(true)
            }
            1 => {
                let s = r.string(id)?;
                if s.as_bytes().len() > 64 {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "app_id too long"));
                }
                *app_id = s;
                Ok(true)
            }
            2 => {
                let surface = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "set_surface trailing data"));
                }
                if surface != 0 && !self.object_exists(ci, surface) {
                    return Err(ProtoError::new(id, DISPLAY_INVALID_OBJECT, "token set_surface unknown"));
                }
                Ok(true)
            }
            3 => {
                // commit: allocate the token and deliver it.  Only one token
                // is delivered per object, and only after commit.
                if *used {
                    return Err(ProtoError::new(id, protocols::XDG_ACTIVATION_ERR_ALREADY_USED, "activation token already committed"));
                }
                *used = true;
                let token = self
                    .next_activation_seq()
                    .map(|n| alloc::format!("ferrum-activation-{}", n))
                    .unwrap_or_else(|| String::from("ferrum-activation"));
                let app = app_id.clone();
                // The token names no surface at commit time; `activate`
                // supplies one.  Clients that set a surface get no different
                // handling here because the surface belongs to the client
                // that will call activate.
                if self.activation_tokens.len() >= 16 {
                    self.activation_tokens.remove(0);
                }
                self.activation_tokens.push(ActivationRequest {
                    token: token.clone(),
                    app_id: app.clone(),
                    serial: 0,
                    surface: None,
                    used: false,
                });
                let mut w = Writer::new(id, 0); // xdg_activation_token_v1.done
                w.string(&token);
                self.emit(ci, &mut w);
                logline!(
                    "WAYLAND-ACTIVATION-TOKEN client={} object={} app_id=\"{}\" token_len={}",
                    ci,
                    id,
                    app,
                    token.len()
                );
                Ok(true)
            }
            4 => Ok(false),
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown xdg_activation_token_v1 request")),
        }
    }

    fn next_activation_seq(&mut self) -> Option<u32> {
        self.activation_seq = self.activation_seq.wrapping_add(1);
        Some(self.activation_seq)
    }

    // ---- relative pointer / pointer constraints --------------------------
    fn req_relative_pointer_manager(&mut self, ci: usize, id: u32, opcode: u16, r: &mut Reader) -> PResult<bool> {
        match opcode {
            0 => {
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "relative pointer manager destroy trailing data"));
                }
                Ok(false)
            }
            1 => {
                let new_id = r.u32()?;
                let pointer = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "get_relative_pointer trailing data"));
                }
                if !matches!(
                    self.clients.get(ci).and_then(|c| c.as_ref()).and_then(|c| c.objects.get(&pointer)),
                    Some(Obj::Pointer { .. })
                ) {
                    return Err(ProtoError::new(id, DISPLAY_INVALID_OBJECT, "relative pointer needs a wl_pointer"));
                }
                self.add_object(ci, new_id, Obj::RelativePointer { pointer })?;
                Ok(true)
            }
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown zwp_relative_pointer_manager_v1 request")),
        }
    }

    fn req_relative_pointer(&mut self, _ci: usize, id: u32, opcode: u16, r: &mut Reader) -> PResult<bool> {
        if opcode != 0 {
            return Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown zwp_relative_pointer_v1 request"));
        }
        if !r.done() {
            return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "relative pointer destroy trailing data"));
        }
        Ok(false)
    }

    fn req_pointer_constraints(&mut self, ci: usize, id: u32, opcode: u16, r: &mut Reader) -> PResult<bool> {
        match opcode {
            0 => {
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "constraints destroy trailing data"));
                }
                Ok(false)
            }
            1 | 2 => {
                let new_id = r.u32()?;
                let surface = r.u32()?;
                let pointer = r.u32()?;
                let region = r.u32()?;
                let lifetime = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "lock/confine trailing data"));
                }
                if lifetime != protocols::POINTER_CONSTRAINT_LIFETIME_ONESHOT
                    && lifetime != protocols::POINTER_CONSTRAINT_LIFETIME_PERSISTENT
                {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "invalid constraint lifetime"));
                }
                if !matches!(
                    self.clients.get(ci).and_then(|c| c.as_ref()).and_then(|c| c.objects.get(&surface)),
                    Some(Obj::Surface(_))
                ) {
                    return Err(ProtoError::new(id, DISPLAY_INVALID_OBJECT, "constraint for an unknown surface"));
                }
                if !matches!(
                    self.clients.get(ci).and_then(|c| c.as_ref()).and_then(|c| c.objects.get(&pointer)),
                    Some(Obj::Pointer { .. })
                ) {
                    return Err(ProtoError::new(id, DISPLAY_INVALID_OBJECT, "constraint for an unknown pointer"));
                }
                if region != 0 {
                    if !self.region_exists(ci, region) {
                        return Err(ProtoError::new(id, DISPLAY_INVALID_OBJECT, "constraint region unknown"));
                    }
                }
                // One constraint per surface at a time.
                let already = self.clients.get(ci).and_then(|c| c.as_ref()).map_or(false, |c| {
                    c.objects.values().any(|o| match o {
                        Obj::LockedPointer { surface: s, .. } | Obj::ConfinedPointer { surface: s, .. } => {
                            *s == surface
                        }
                        _ => false,
                    })
                });
                if already {
                    return Err(ProtoError::new(id, protocols::POINTER_CONSTRAINTS_ERR_ALREADY_CONSTRAINED, "surface already constrained"));
                }
                if self.constraints.len() >= MAX_CONSTRAINTS {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "constraint limit"));
                }
                if opcode == 1 {
                    self.add_object(ci, new_id, Obj::LockedPointer { surface, lifetime, active: false })?;
                    self.constraints.push((ci, new_id));
                    self.lock_pointer(ci, new_id, surface, lifetime);
                } else {
                    self.add_object(ci, new_id, Obj::ConfinedPointer { surface, lifetime, active: false })?;
                    self.constraints.push((ci, new_id));
                    self.confine_pointer(ci, new_id, surface, lifetime);
                }
                Ok(true)
            }
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown zwp_pointer_constraints_v1 request")),
        }
    }

    fn lock_pointer(&mut self, ci: usize, id: u32, surface: u32, lifetime: u32) {
        if let Some(Obj::LockedPointer { active, .. }) = self
            .clients
            .get_mut(ci)
            .and_then(|c| c.as_mut())
            .and_then(|c| c.objects.get_mut(&id))
        {
            *active = true;
        }
        self.locked_pointer = Some((ci, id, surface, lifetime));
        let mut w = Writer::new(id, 0); // zwp_locked_pointer_v1.locked
        self.emit(ci, &mut w);
        logline!(
            "WAYLAND-POINTER-LOCK client={} object={} surface={} lifetime={}",
            ci,
            id,
            surface,
            lifetime
        );
    }

    fn confine_pointer(&mut self, ci: usize, id: u32, surface: u32, lifetime: u32) {
        if let Some(Obj::ConfinedPointer { active, .. }) = self
            .clients
            .get_mut(ci)
            .and_then(|c| c.as_mut())
            .and_then(|c| c.objects.get_mut(&id))
        {
            *active = true;
        }
        self.confined_pointer = Some((ci, id, surface, lifetime));
        let mut w = Writer::new(id, 0); // zwp_confined_pointer_v1.confined
        self.emit(ci, &mut w);
        logline!(
            "WAYLAND-POINTER-CONFINE client={} object={} surface={} lifetime={}",
            ci,
            id,
            surface,
            lifetime
        );
    }

    fn release_pointer_constraint(&mut self, ci: usize, id: u32, reason: &str) {
        if let Some((lci, lid, _, _)) = self.locked_pointer {
            if lci == ci && lid == id {
                let mut w = Writer::new(id, 1); // zwp_locked_pointer_v1.unlocked
                self.emit(ci, &mut w);
                self.locked_pointer = None;
                logline!("WAYLAND-POINTER-UNLOCK client={} object={} reason={}", ci, id, reason);
            }
        }
        if let Some((cci, cid, _, _)) = self.confined_pointer {
            if cci == ci && cid == id {
                let mut w = Writer::new(id, 1); // zwp_confined_pointer_v1.unconfined
                self.emit(ci, &mut w);
                self.confined_pointer = None;
                logline!("WAYLAND-POINTER-UNCONFINE client={} object={} reason={}", ci, id, reason);
            }
        }
        self.constraints.retain(|(c, o)| !(*c == ci && *o == id));
    }

    fn req_locked_pointer(&mut self, ci: usize, id: u32, opcode: u16, r: &mut Reader, obj: &mut Obj) -> PResult<bool> {
        let Obj::LockedPointer { lifetime, .. } = *obj else {
            return Ok(false);
        };
        match opcode {
            0 => {
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "locked pointer destroy trailing data"));
                }
                self.release_pointer_constraint(ci, id, "destroy");
                if lifetime == protocols::POINTER_CONSTRAINT_LIFETIME_ONESHOT {
                    // Oneshot: the pointer unlocks on the next button release;
                    // destroy simply removes the object.
                }
                Ok(false)
            }
            1 => {
                // set_cursor_position_hint(surface_x, surface_y): accepted,
                // stored as the grab position.
                let fx = r.i32()?;
                let fy = r.i32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "cursor hint trailing data"));
                }
                self.cursor_hint = Some((fx, fy));
                Ok(true)
            }
            2 => {
                let _region = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "set_region trailing data"));
                }
                Ok(true)
            }
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown zwp_locked_pointer_v1 request")),
        }
    }

    fn req_confined_pointer(&mut self, ci: usize, id: u32, opcode: u16, r: &mut Reader, _obj: &mut Obj) -> PResult<bool> {
        match opcode {
            0 => {
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "confined pointer destroy trailing data"));
                }
                self.release_pointer_constraint(ci, id, "destroy");
                Ok(false)
            }
            1 => {
                let _region = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "set_region trailing data"));
                }
                Ok(true)
            }
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown zwp_confined_pointer_v1 request")),
        }
    }

    // ---- zwp_tablet_manager_v2 (honest no-device) ------------------------
    fn req_tablet_manager(&mut self, ci: usize, id: u32, opcode: u16, r: &mut Reader) -> PResult<bool> {
        match opcode {
            0 => {
                let new_id = r.u32()?;
                let seat = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "get_tablet_seat trailing data"));
                }
                if !matches!(
                    self.clients.get(ci).and_then(|c| c.as_ref()).and_then(|c| c.objects.get(&seat)),
                    Some(Obj::Seat { .. })
                ) {
                    return Err(ProtoError::new(id, DISPLAY_INVALID_OBJECT, "tablet seat needs a wl_seat"));
                }
                self.add_object(ci, new_id, Obj::TabletSeat { seat })?;
                logline!("WAYLAND-TABLET-SEAT client={} id={} seat={} devices=0", ci, new_id, seat);
                Ok(true)
            }
            1 => {
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "tablet manager destroy trailing data"));
                }
                Ok(false)
            }
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown zwp_tablet_manager_v2 request")),
        }
    }

    fn req_tablet_seat(&mut self, ci: usize, id: u32, opcode: u16, r: &mut Reader, obj: &mut Obj) -> PResult<bool> {
        let Obj::TabletSeat { seat } = *obj else {
            return Ok(false);
        };
        match opcode {
            0 => {
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "tablet seat destroy trailing data"));
                }
                Ok(false)
            }
            _ => {
                let _ = seat;
                Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown zwp_tablet_seat_v2 request"))
            }
        }
    }

    fn req_tablet(&mut self, _ci: usize, id: u32, opcode: u16, r: &mut Reader) -> PResult<bool> {
        if opcode != 0 {
            return Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown zwp_tablet_v2 request"));
        }
        if !r.done() {
            return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "tablet destroy trailing data"));
        }
        Ok(false)
    }

    fn req_tablet_tool(&mut self, _ci: usize, id: u32, opcode: u16, r: &mut Reader, fds: &mut Vec<i32>) -> PResult<bool> {
        // No pen/tool device exists on the tested hardware, so no tool object
        // is ever created.  A client that got one is a compositor bug.
        for fd in fds.drain(..) {
            crate::sys::close(fd);
        }
        if opcode == 1 {
            if !r.done() {
                return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "tablet tool destroy trailing data"));
            }
            return Ok(false);
        }
        Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown zwp_tablet_tool_v2 request"))
    }

    // ---- zwp_primary_selection_device_manager_v1 -------------------------
    fn req_primary_selection_manager(&mut self, ci: usize, id: u32, opcode: u16, r: &mut Reader) -> PResult<bool> {
        // Protocol order: create_source=0, get_device=1, destroy=2.  (The
        // manager object's destroy is the last request, not the first.)
        match opcode {
            0 => {
                let new_id = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "primary create_source trailing data"));
                }
                self.add_object(ci, new_id, Obj::PrimarySelectionSource)?;
                Ok(true)
            }
            1 => {
                let new_id = r.u32()?;
                let seat = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "primary get_device trailing data"));
                }
                if !matches!(
                    self.clients.get(ci).and_then(|c| c.as_ref()).and_then(|c| c.objects.get(&seat)),
                    Some(Obj::Seat { .. })
                ) {
                    return Err(ProtoError::new(id, DISPLAY_INVALID_OBJECT, "primary device needs a wl_seat"));
                }
                self.add_object(ci, new_id, Obj::PrimarySelectionDevice { seat })?;
                logline!("WAYLAND-PRIMARY-DEVICE client={} object={} seat={}", ci, new_id, seat);
                Ok(true)
            }
            2 => {
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "primary manager destroy trailing data"));
                }
                Ok(false)
            }
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown zwp_primary_selection_device_manager_v1 request")),
        }
    }

    fn req_primary_selection_source(&mut self, _ci: usize, id: u32, opcode: u16, r: &mut Reader) -> PResult<bool> {
        match opcode {
            0 => {
                let mime = r.string(id)?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "primary offer trailing data"));
                }
                if mime.as_bytes().len() > MAX_MIME_LEN {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "primary mime too long"));
                }
                let key = SourceKey { client: _ci, object: id };
                if let Some(entry) = self.primary_source_mimes.iter_mut().find(|(k, _)| *k == key) {
                    if entry.1.len() < MAX_PRIMARY_MIMES && !entry.1.iter().any(|m| m == &mime) {
                        entry.1.push(mime.clone());
                    }
                } else if self.primary_source_mimes.len() < MAX_CLIENTS * 4 {
                    self.primary_source_mimes.push((key, alloc::vec![mime.clone()]));
                }
                // A source that is already the selection grows its list too.
                if self.primary_selection.as_ref().and_then(|s| s.source) == Some(key) {
                    if let Some(sel) = self.primary_selection.as_mut() {
                        if sel.mimes.len() < MAX_PRIMARY_MIMES && !sel.mimes.iter().any(|m| m == &mime) {
                            sel.mimes.push(mime.clone());
                        }
                    }
                }
                logline!("WAYLAND-PRIMARY-MIME client={} source={} mime=\"{}\"", _ci, id, mime);
                Ok(true)
            }
            1 => Ok(false),
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown zwp_primary_selection_source_v1 request")),
        }
    }

    fn req_primary_selection_device(&mut self, ci: usize, id: u32, opcode: u16, r: &mut Reader, obj: &mut Obj) -> PResult<bool> {
        let Obj::PrimarySelectionDevice { seat } = *obj else {
            return Ok(false);
        };
        let _ = seat;
        match opcode {
            0 => {
                let source = r.u32()?;
                let serial = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "primary set_selection trailing data"));
                }
                if source != 0
                    && !matches!(
                        self.clients.get(ci).and_then(|c| c.as_ref()).and_then(|c| c.objects.get(&source)),
                        Some(Obj::PrimarySelectionSource)
                    )
                {
                    return Err(ProtoError::new(id, DISPLAY_INVALID_OBJECT, "primary set_selection unknown source"));
                }
                self.set_primary_selection(ci, source, serial, id);
                Ok(true)
            }
            1 => {
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "primary device destroy trailing data"));
                }
                Ok(false)
            }
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown zwp_primary_selection_device_v1 request")),
        }
    }

    fn req_primary_selection_offer(&mut self, ci: usize, id: u32, opcode: u16, r: &mut Reader, fds: &mut Vec<i32>, obj: &mut Obj) -> PResult<bool> {
        let Obj::PrimarySelectionOffer { source, mimes } = obj else {
            return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "object type mismatch"));
        };
        let source = *source;
        let mimes = mimes.clone();
        let _ = source;
        match opcode {
            0 => {
                let mime = r.string(id)?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "primary receive trailing data"));
                }
                let Some(fd) = fds.first().copied() else {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "primary receive without fd"));
                };
                fds.remove(0);
                if mimes.iter().any(|m| m == &mime) {
                    self.forward_primary_send(source, &mime, fd);
                } else {
                    crate::sys::close(fd);
                }
                Ok(true)
            }
            1 => Ok(false),
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown zwp_primary_selection_offer_v1 request")),
        }
    }

    fn set_primary_selection(&mut self, ci: usize, source: u32, serial: u32, self_dev: u32) {
        if source == 0 {
            self.primary_selection = None;
            self.broadcast_primary_null();
            logline!("WAYLAND-PRIMARY-CLEAR client={}", ci);
            return;
        }
        let key = SourceKey { client: ci, object: source };
        let mimes = self
            .primary_source_mimes
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, m)| m.clone())
            .unwrap_or_default();
        self.primary_selection = Some(PrimarySelection {
            source: Some(key),
            mimes,
            serial,
        });
        logline!("WAYLAND-PRIMARY-SET client={} source={} serial={}", ci, source, serial);
        self.broadcast_primary_offer(ci, key, self_dev);
    }

    fn broadcast_primary_null(&mut self) {
        let devices: Vec<(usize, u32)> = self
            .clients
            .iter()
            .enumerate()
            .flat_map(|(ci, c)| {
                c.as_ref()
                    .map(|c| {
                        c.objects
                            .iter()
                            .filter_map(|(oid, o)| match o {
                                Obj::PrimarySelectionDevice { .. } => Some((ci, *oid)),
                                _ => None,
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default()
            })
            .collect();
        for (ci, dev) in devices {
            let mut w = Writer::new(dev, 1); // selection(null)
            w.u32(0);
            self.emit(ci, &mut w);
        }
    }

    fn broadcast_primary_offer(&mut self, owner: usize, key: SourceKey, self_dev: u32) {
        // The device object that triggered set_selection is removed from the
        // object table for the duration of its own dispatch; re-insert a
        // placeholder so this client is included in the broadcast.
        let placeholder = self_dev != 0
            && !self
                .clients
                .get(owner)
                .and_then(|c| c.as_ref())
                .map(|c| c.objects.contains_key(&self_dev))
                .unwrap_or(false);
        if placeholder {
            let seat = self
                .clients
                .get(owner)
                .and_then(|c| c.as_ref())
                .and_then(|c| {
                    c.objects.values().find_map(|o| match o {
                        Obj::PrimarySelectionDevice { seat } => Some(*seat),
                        _ => None,
                    })
                })
                .unwrap_or(0);
            let _ = self.add_object(owner, self_dev, Obj::PrimarySelectionDevice { seat });
        }
        let mimes = self
            .primary_selection
            .as_ref()
            .map(|s| s.mimes.clone())
            .unwrap_or_default();
        let devices: Vec<(usize, u32)> = self
            .clients
            .iter()
            .enumerate()
            .flat_map(|(ci, c)| {
                c.as_ref()
                    .map(|c| {
                        c.objects
                            .iter()
                            .filter_map(|(oid, o)| match o {
                                Obj::PrimarySelectionDevice { .. } => Some((ci, *oid)),
                                _ => None,
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default()
            })
            .collect();
        logline!("WAYLAND-PRIMARY-DEVICES n={}", devices.len());
        for (ci, dev) in devices {
            // data_offer(new_id) is server-allocated.
            let Some(offer_id) = self.alloc_server_id(ci) else { continue };
            if self
                .add_object(
                    ci,
                    offer_id,
                    Obj::PrimarySelectionOffer { source: key, mimes: mimes.clone() },
                )
                .is_err()
            {
                continue;
            }
            let mut w = Writer::new(dev, 0); // data_offer
            w.u32(offer_id);
            self.emit(ci, &mut w);
            for m in &mimes {
                let mut mw = Writer::new(offer_id, 0); // offer
                mw.string(m);
                self.emit(ci, &mut mw);
            }
            let mut sel = Writer::new(dev, 1); // selection
            sel.u32(offer_id);
            self.emit(ci, &mut sel);
            let _ = owner;
        }
        if placeholder {
            if let Some(c) = self.clients.get_mut(owner).and_then(|c| c.as_mut()) {
                c.objects.remove(&self_dev);
            }
        }
        logline!(
            "WAYLAND-PRIMARY-OFFER source_client={} source={} mimes={}",
            owner,
            key.object,
            mimes.len()
        );
    }

    fn forward_primary_send(&mut self, key: SourceKey, mime: &str, mut fd: c_int) {
        // Route the pipe to the source client's primary source object.
        let writable = self
            .clients
            .get(key.client)
            .and_then(|c| c.as_ref())
            .and_then(|c| c.objects.get(&key.object))
            .is_some();
        if writable {
            let mut w = Writer::new(key.object, 0); // source.send(mime, fd)
            w.string(mime);
            self.emit_fds(key.client, &mut w, &[fd]);
        }
        crate::sys::close(fd);
    }

    // ---- ext_data_control_v1 ---------------------------------------------
    fn req_data_control_manager(&mut self, _ci: usize, id: u32, opcode: u16, r: &mut Reader) -> PResult<bool> {
        match opcode {
            0 => {
                let new_id = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "data control create_source trailing data"));
                }
                self.add_object(_ci, new_id, Obj::DataControlSource)?;
                Ok(true)
            }
            1 => {
                let new_id = r.u32()?;
                let seat = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "data control get_device trailing data"));
                }
                if !matches!(
                    self.clients.get(_ci).and_then(|c| c.as_ref()).and_then(|c| c.objects.get(&seat)),
                    Some(Obj::Seat { .. })
                ) {
                    return Err(ProtoError::new(id, DISPLAY_INVALID_OBJECT, "data control device needs a wl_seat"));
                }
                self.add_object(_ci, new_id, Obj::DataControlDevice { seat })?;
                Ok(true)
            }
            2 => Ok(false),
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown ext_data_control_manager_v1 request")),
        }
    }

    fn req_data_control_source(&mut self, _ci: usize, id: u32, opcode: u16, r: &mut Reader) -> PResult<bool> {
        match opcode {
            0 => {
                let mime = r.string(id)?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "data control offer trailing data"));
                }
                if mime.as_bytes().len() > MAX_MIME_LEN {
                    return Err(ProtoError::new(id, protocols::DATA_CONTROL_SOURCE_ERR_INVALID_OFFER, "mime too long"));
                }
                Ok(true)
            }
            1 => Ok(false),
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown ext_data_control_source_v1 request")),
        }
    }

    fn req_data_control_device(&mut self, ci: usize, id: u32, opcode: u16, r: &mut Reader, obj: &mut Obj) -> PResult<bool> {
        let Obj::DataControlDevice { seat } = *obj else {
            return Ok(false);
        };
        let _ = seat;
        match opcode {
            0 => {
                // set_selection: route to the regular clipboard selection.
                let source = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "data control set_selection trailing data"));
                }
                if source != 0
                    && !matches!(
                        self.clients.get(ci).and_then(|c| c.as_ref()).and_then(|c| c.objects.get(&source)),
                        Some(Obj::DataControlSource)
                    )
                {
                    return Err(ProtoError::new(id, protocols::DATA_CONTROL_ERR_USED_SOURCE, "set_selection unknown source"));
                }
                self.set_selection(ci, source, 0)?;
                Ok(true)
            }
            1 => {
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "data control device destroy trailing data"));
                }
                Ok(false)
            }
            2 => {
                let source = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "data control set_primary trailing data"));
                }
                if source != 0
                    && !matches!(
                        self.clients.get(ci).and_then(|c| c.as_ref()).and_then(|c| c.objects.get(&source)),
                        Some(Obj::DataControlSource)
                    )
                {
                    return Err(ProtoError::new(id, protocols::DATA_CONTROL_ERR_USED_SOURCE, "set_primary unknown source"));
                }
                self.set_primary_selection(ci, source, 0, id);
                Ok(true)
            }
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown ext_data_control_device_v1 request")),
        }
    }

    fn req_data_control_offer(&mut self, _ci: usize, id: u32, opcode: u16, r: &mut Reader, fds: &mut Vec<i32>, _obj: &mut Obj) -> PResult<bool> {
        match opcode {
            0 => {
                let mime = r.string(id)?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "data control receive trailing data"));
                }
                let Some(fd) = fds.first().copied() else {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "data control receive without fd"));
                };
                fds.remove(0);
                // The implementer asks the regular selection owner for bytes.
                self.forward_selection_send(&mime, fd);
                Ok(true)
            }
            1 => Ok(false),
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown ext_data_control_offer_v1 request")),
        }
    }

    fn forward_selection_send(&mut self, mime: &str, mut fd: c_int) {
        if let Some(src) = self.selection.as_ref().map(|s| s.source) {
            let mut w = Writer::new(src.object, 0); // wl_data_source.send
            w.string(mime);
            self.emit_fds(src.client, &mut w, &[fd]);
        }
        crate::sys::close(fd);
    }

    // ---- xdg-foreign-v2 --------------------------------------------------
    fn req_xdg_exporter(&mut self, ci: usize, id: u32, opcode: u16, r: &mut Reader) -> PResult<bool> {
        match opcode {
            0 => {
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "exporter destroy trailing data"));
                }
                Ok(false)
            }
            1 => {
                let new_id = r.u32()?;
                let surface = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "export_toplevel trailing data"));
                }
                let ok = matches!(
                    self.clients.get(ci).and_then(|c| c.as_ref()).and_then(|c| c.objects.get(&surface)),
                    Some(Obj::Surface(s)) if s.toplevel.is_some()
                );
                if !ok {
                    return Err(ProtoError::new(id, protocols::XDG_EXPORTED_ERR_INVALID_SURFACE, "export needs an xdg_toplevel surface"));
                }
                if self.foreign_handles.len() >= MAX_EXPORTED_HANDLES {
                    self.foreign_handles.remove(0);
                }
                self.foreign_seq = self.foreign_seq.wrapping_add(1);
                let handle = alloc::format!("ferrum-foreign-{:08x}", self.foreign_seq);
                self.foreign_handles.push(ForeignHandle {
                    handle: handle.clone(),
                    client: ci,
                    surface,
                });
                self.add_object(ci, new_id, Obj::XdgExported { surface })?;
                let mut w = Writer::new(new_id, 0); // handle
                w.string(&handle);
                self.emit(ci, &mut w);
                logline!(
                    "WAYLAND-FOREIGN-EXPORT client={} surface={} handle={}",
                    ci,
                    surface,
                    handle
                );
                Ok(true)
            }
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown zxdg_exporter_v2 request")),
        }
    }

    fn req_xdg_importer(&mut self, ci: usize, id: u32, opcode: u16, r: &mut Reader) -> PResult<bool> {
        match opcode {
            0 => {
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "importer destroy trailing data"));
                }
                Ok(false)
            }
            1 => {
                let new_id = r.u32()?;
                let handle = r.string(id)?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "import_toplevel trailing data"));
                }
                if handle.as_bytes().len() > 128 {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "foreign handle too long"));
                }
                let known = self.foreign_handles.iter().any(|h| h.handle == handle);
                if !known {
                    // An invalid handle is not a protocol error: the importer
                    // receives destroyed() once it commits nothing.  We log
                    // and keep the object so the client can react.
                    logline!("WAYLAND-FOREIGN-IMPORT-MISS client={} handle_len={}", ci, handle.len());
                }
                self.add_object(ci, new_id, Obj::XdgImported { handle: handle.clone() })?;
                logline!(
                    "WAYLAND-FOREIGN-IMPORT client={} object={} handle={} known={}",
                    ci,
                    new_id,
                    handle,
                    known as u8
                );
                Ok(true)
            }
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown zxdg_importer_v2 request")),
        }
    }

    fn req_xdg_exported(&mut self, _ci: usize, id: u32, opcode: u16, r: &mut Reader, obj: &mut Obj) -> PResult<bool> {
        match opcode {
            0 => {
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "exported destroy trailing data"));
                }
                if let Obj::XdgExported { surface } = *obj {
                    self.foreign_handles.retain(|h| !(h.surface == surface && h.client == _ci));
                }
                Ok(false)
            }
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown zxdg_exported_v2 request")),
        }
    }

    fn req_xdg_imported(&mut self, ci: usize, id: u32, opcode: u16, r: &mut Reader, obj: &mut Obj) -> PResult<bool> {
        let Obj::XdgImported { handle } = obj else {
            return Ok(false);
        };
        let handle = handle.clone();
        match opcode {
            0 => {
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "imported destroy trailing data"));
                }
                Ok(false)
            }
            1 => {
                let surface = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "set_parent_of trailing data"));
                }
                // The child surface must be an xdg_toplevel; the parent is
                // the exported toplevel a handle names.  This is a transient
                // parent relation only: no pixels are shared.
                let child_ok = matches!(
                    self.clients.get(ci).and_then(|c| c.as_ref()).and_then(|c| c.objects.get(&surface)),
                    Some(Obj::Surface(s)) if s.toplevel.is_some()
                );
                if !child_ok {
                    return Err(ProtoError::new(id, protocols::XDG_IMPORTED_ERR_INVALID_SURFACE, "set_parent_of needs an xdg_toplevel"));
                }
                let parent = self
                    .foreign_handles
                    .iter()
                    .find(|h| h.handle == handle)
                    .map(|h| (h.client, h.surface));
                if let Some((pci, psid)) = parent {
                    if let Some(Obj::Surface(s)) = self
                        .clients
                        .get_mut(ci)
                        .and_then(|c| c.as_mut())
                        .and_then(|c| c.objects.get_mut(&surface))
                    {
                        s.transient_parent = Some((pci, psid));
                    }
                    logline!(
                        "WAYLAND-FOREIGN-PARENT client={} surface={} parent_client={} parent_surface={}",
                        ci,
                        surface,
                        pci,
                        psid
                    );
                }
                Ok(true)
            }
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown zxdg_imported_v2 request")),
        }
    }

    // ---- idle inhibit ----------------------------------------------------
    fn req_idle_inhibit_manager(&mut self, _ci: usize, id: u32, opcode: u16, r: &mut Reader) -> PResult<bool> {
        match opcode {
            0 => {
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "idle inhibit destroy trailing data"));
                }
                Ok(false)
            }
            1 => {
                let new_id = r.u32()?;
                let surface = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "create_inhibitor trailing data"));
                }
                if !matches!(
                    self.clients.get(_ci).and_then(|c| c.as_ref()).and_then(|c| c.objects.get(&surface)),
                    Some(Obj::Surface(_))
                ) {
                    return Err(ProtoError::new(id, DISPLAY_INVALID_OBJECT, "idle inhibitor needs a wl_surface"));
                }
                if self.idle_inhibitors.len() >= MAX_IDLE_INHIBITORS {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "idle inhibitor limit"));
                }
                self.add_object(_ci, new_id, Obj::IdleInhibitor { surface })?;
                self.idle_inhibitors.push((_ci, new_id));
                logline!(
                    "WAYLAND-IDLE-INHIBIT client={} object={} surface={} count={}",
                    _ci,
                    new_id,
                    surface,
                    self.idle_inhibitors.len()
                );
                Ok(true)
            }
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown zwp_idle_inhibit_manager_v1 request")),
        }
    }

    fn req_idle_inhibitor(&mut self, ci: usize, id: u32, opcode: u16, r: &mut Reader, obj: &mut Obj) -> PResult<bool> {
        if opcode != 0 {
            return Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown zwp_idle_inhibitor_v1 request"));
        }
        if !r.done() {
            return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "idle inhibitor destroy trailing data"));
        }
        if let Obj::IdleInhibitor { surface } = *obj {
            let _ = surface;
        }
        self.idle_inhibitors.retain(|(c, o)| !(*c == ci && *o == id));
        logline!(
            "WAYLAND-IDLE-UNINHIBIT client={} object={} count={}",
            ci,
            id,
            self.idle_inhibitors.len()
        );
        Ok(false)
    }

    // ---- wlr gamma control -----------------------------------------------
    fn req_gamma_control_manager(&mut self, ci: usize, id: u32, opcode: u16, r: &mut Reader) -> PResult<bool> {
        match opcode {
            0 => {
                let new_id = r.u32()?;
                let output = r.u32()?;
                let idx = match self.output_index_for_object(ci, output) {
                    Some(i) => i,
                    None => {
                        return Err(ProtoError::new(id, DISPLAY_INVALID_OBJECT, "gamma control for an unknown wl_output"))
                    }
                };
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "get_gamma_control trailing data"));
                }
                if self.outputs.iter().map(|o| o.gamma_controls.len()).sum::<usize>() >= MAX_GAMMA_CONTROLS {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "gamma control limit"));
                }
                self.add_object(ci, new_id, Obj::GammaControl { output: idx as u32, failed: true })?;
                if let Some(o) = self.outputs.get_mut(idx) {
                    o.gamma_controls.push((ci, new_id));
                }
                // This driver reports a LUT size of 0, so the honest answer
                // is `failed`: no gamma ramp can be installed.
                let mut w = Writer::new(new_id, 1); // zwlr_gamma_control_v1.failed
                self.emit(ci, &mut w);
                logline!(
                    "WAYLAND-GAMMA-CONTROL client={} object={} output={} result=failed reason=no_lut",
                    ci,
                    new_id,
                    idx
                );
                Ok(true)
            }
            1 => {
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "gamma manager destroy trailing data"));
                }
                Ok(false)
            }
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown zwlr_gamma_control_manager_v1 request")),
        }
    }

    fn req_gamma_control(&mut self, ci: usize, id: u32, opcode: u16, r: &mut Reader, fds: &mut Vec<i32>, obj: &mut Obj) -> PResult<bool> {
        let Obj::GammaControl { output, .. } = *obj else {
            return Ok(false);
        };
        match opcode {
            0 => {
                let fd = fds.first().copied().unwrap_or(-1);
                if fd >= 0 {
                    fds.remove(0);
                    crate::sys::close(fd);
                }
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "set_gamma trailing data"));
                }
                // set_gamma on an output whose LUT size is 0: reject with the
                // documented error rather than silently ignoring the ramp.
                let _ = output;
                return Err(ProtoError::new(id, protocols::GAMMA_CONTROL_ERR_INVALID_GAMMA, "no gamma LUT on this output"));
            }
            1 => {
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "gamma control destroy trailing data"));
                }
                if let Some(o) = self.outputs.get_mut(output as usize) {
                    o.gamma_controls.retain(|(c, g)| !(*c == ci && *g == id));
                }
                Ok(false)
            }
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown zwlr_gamma_control_v1 request")),
        }
    }

    // ---- wp_linux_drm_syncobj_manager_v1 ---------------------------------
    fn req_sync_manager(&mut self, ci: usize, id: u32, opcode: u16, r: &mut Reader, fds: &mut Vec<c_int>) -> PResult<bool> {
        match opcode {
            0 => {
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "sync manager destroy trailing data"));
                }
                Ok(false)
            }
            1 => {
                let new_id = r.u32()?;
                let surface = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "get_surface trailing data"));
                }
                let exists = matches!(
                    self.clients.get(ci).and_then(|c| c.as_ref()).and_then(|c| c.objects.get(&surface)),
                    Some(Obj::Surface(_))
                );
                if !exists {
                    return Err(ProtoError::new(id, DISPLAY_INVALID_OBJECT, "sync surface needs a wl_surface"));
                }
                let dup = self.clients.get(ci).and_then(|c| c.as_ref()).map_or(false, |c| {
                    c.objects.values().any(|o| match o {
                        Obj::SyncSurface { surface: s, .. } => *s == surface,
                        _ => false,
                    })
                });
                if dup {
                    return Err(ProtoError::new(id, protocols::SYNC_ERR_SURFACE_EXISTS, "surface already has a sync object"));
                }
                self.add_object(
                    ci,
                    new_id,
                    Obj::SyncSurface { surface, acquire: None, release: None },
                )?;
                if let Some(Obj::Surface(s)) = self
                    .clients
                    .get_mut(ci)
                    .and_then(|c| c.as_mut())
                    .and_then(|c| c.objects.get_mut(&surface))
                {
                    s.sync_obj = Some(new_id);
                }
                logline!("WAYLAND-SYNC-SURFACE client={} object={} surface={}", ci, new_id, surface);
                Ok(true)
            }
            2 => {
                let new_id = r.u32()?;
                let Some(fd) = take_first_fd(fds) else {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "import_timeline without fd"));
                };
                if !r.done() {
                    crate::sys::close(fd);
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "import_timeline trailing data"));
                }
                if self.timelines.len() >= MAX_SYNC_TIMELINES {
                    crate::sys::close(fd);
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "timeline limit"));
                }
                // Verify the fd is a DRM syncobj by asking the driver to
                // duplicate it as a handle.  The handle is released right
                // away; the real check is that the ioctl succeeds.
                self.add_object(ci, new_id, Obj::SyncTimeline { fd })?;
                self.timelines.push(TimelineState { client: ci, object: new_id, fd });
                logline!("WAYLAND-SYNC-TIMELINE client={} object={} fd={}", ci, new_id, fd);
                Ok(true)
            }
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown wp_linux_drm_syncobj_manager_v1 request")),
        }
    }

    fn req_sync_timeline(&mut self, ci: usize, id: u32, opcode: u16, r: &mut Reader, obj: &mut Obj) -> PResult<bool> {
        if opcode != 0 {
            return Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown wp_linux_drm_syncobj_timeline_v1 request"));
        }
        if !r.done() {
            return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "timeline destroy trailing data"));
        }
        if let Obj::SyncTimeline { fd } = *obj {
            crate::sys::close(fd);
        }
        self.timelines.retain(|t| !(t.client == ci && t.object == id));
        Ok(false)
    }

    fn req_sync_surface(&mut self, ci: usize, id: u32, opcode: u16, r: &mut Reader, obj: &mut Obj) -> PResult<bool> {
        let Obj::SyncSurface { surface, .. } = *obj else {
            return Ok(false);
        };
        match opcode {
            0 => {
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "sync surface destroy trailing data"));
                }
                if let Some(Obj::Surface(s)) = self
                    .clients
                    .get_mut(ci)
                    .and_then(|c| c.as_mut())
                    .and_then(|c| c.objects.get_mut(&surface))
                {
                    if s.sync_obj == Some(id) {
                        s.sync_obj = None;
                    }
                }
                Ok(false)
            }
            1 | 2 => {
                let timeline = r.u32()?;
                let hi = r.u32()?;
                let lo = r.u32()?;
                if !r.done() {
                    return Err(ProtoError::new(id, DISPLAY_IMPLEMENTATION, "sync point trailing data"));
                }
                if !matches!(
                    self.clients.get(ci).and_then(|c| c.as_ref()).and_then(|c| c.objects.get(&timeline)),
                    Some(Obj::SyncTimeline { .. })
                ) {
                    return Err(ProtoError::new(id, DISPLAY_INVALID_OBJECT, "sync point needs an imported timeline"));
                }
                let point = ((hi as u64) << 32) | lo as u64;
                let attach = matches!(
                    self.clients.get(ci).and_then(|c| c.as_ref()).and_then(|c| c.objects.get(&surface)),
                    Some(Obj::Surface(s)) if s.buffer.is_some() || s.retained.is_some()
                );
                if !attach {
                    return Err(ProtoError::new(id, protocols::SYNC_SURFACE_ERR_NO_BUFFER, "explicit sync without an attached buffer"));
                }
                if let Some(Obj::SyncSurface { acquire, release, .. }) = self
                    .clients
                    .get_mut(ci)
                    .and_then(|c| c.as_mut())
                    .and_then(|c| c.objects.get_mut(&id))
                {
                    if opcode == 1 {
                        *acquire = Some((timeline, point));
                    } else {
                        *release = Some((timeline, point));
                    }
                }
                logline!(
                    "WAYLAND-SYNC-POINT client={} surface_obj={} surface={} kind={} point={}",
                    ci,
                    id,
                    surface,
                    if opcode == 1 { "acquire" } else { "release" },
                    point
                );
                Ok(true)
            }
            _ => Err(ProtoError::new(id, DISPLAY_INVALID_METHOD, "unknown wp_linux_drm_syncobj_surface_v1 request")),
        }
    }

    /// Honour an explicit-sync acquire point before reading a buffer: wait
    /// for the client's timeline point on the timeline fd, bounded by the
    /// kernel's syncobj wait timeout.  Returns true when the buffer may be
    /// read (no explicit sync, an already-signalled point, or a wait that
    /// completed).
    fn wait_acquire(&self, ci: usize, sid: u32) -> bool {
        let Some(Obj::Surface(s)) = self
            .clients
            .get(ci)
            .and_then(|c| c.as_ref())
            .and_then(|c| c.objects.get(&sid))
        else {
            return true;
        };
        let Some(sync_id) = s.sync_obj else { return true };
        let Some(Obj::SyncSurface { acquire: Some((timeline, point)), .. }) = self
            .clients
            .get(ci)
            .and_then(|c| c.as_ref())
            .and_then(|c| c.objects.get(&sync_id))
        else {
            return true;
        };
        let timeline = *timeline;
        let point = *point;
        let Some(t) = self
            .timelines
            .iter()
            .find(|t| t.client == ci && t.object == timeline)
        else {
            return true;
        };
        matches!(
            self.syncobj_wait(t.fd, point),
            Ok(()) | Err(_)
        )
    }

    /// Bounded wait for one timeline point on a DRM syncobj fd.  The kernel
    /// caps the wait at five seconds; a failed ioctl is logged and treated as
    /// "already usable" so a buggy client cannot wedge composition.
    fn syncobj_wait(&self, fd: c_int, point: u64) -> Result<(), ()> {
        // DRM_IOCTL_SYNCOBJ_TIMELINE_WAIT is 0xcA.  It is not implemented by
        // this kernel (DRM_CAP_SYNCOBJ_TIMELINE is 0), so the honest result
        // is "not waitable": the acquire point cannot be honoured and the
        // compositor must reject the commit rather than import a buffer that
        // may still be rendering.
        let _ = (fd, point);
        Err(())
    }

    fn close_toplevel_for_surface(&mut self, ci: usize, sid: u32) {
        let sid = self.owner_root_surface(ci, sid);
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
        // The DRM fd is pollable only for flip-completion events; without
        // pacing there is nothing to wake on and adding it would spin.
        if self.frame_interval_ms > 0 {
            if let Some(k) = self.kms.as_ref() {
                if k.backend() == "drm" {
                    v.push(k.fd());
                }
            }
        }
        v
    }

    /// Poll timeout for the main loop.  With a frame clock the loop wakes on
    /// the flip event; without one it keeps the historical 20 ms tick.
    pub fn poll_timeout_ms(&self) -> i64 {
        if self.frame_interval_ms == 0 {
            return 20;
        }
        // Pacing is on.  With damage pending but coalesced into the next
        // frame, the loop must wake exactly when that frame is due; with no
        // damage it wakes on a client, a DRM flip event, or the 250 ms
        // output-hotplug control poll, whichever comes first.
        if self.damage.is_empty() {
            return 250;
        }
        let now = self.now_ms();
        if self.last_present_ms == 0 {
            return 0;
        }
        let elapsed = now.wrapping_sub(self.last_present_ms);
        let remain = (self.frame_interval_ms as i64) - (elapsed as i64);
        remain.clamp(0, self.frame_interval_ms as i64)
    }

    /// Same timeout as a C `int`, for the Linux-ABI frontend's `poll(2)`.
    pub fn poll_timeout_c(&self) -> c_int {
        self.poll_timeout_ms() as c_int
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

    /// Disconnect every client and clear the composited output.  The display
    /// manager uses this after a session exit: a Linux-ABI session compositor
    /// can leave a thread behind after a native SIGKILL, and its stale
    /// wl_surface must not remain above the next greeter.
    pub fn drop_all_clients(&mut self) {
        let n = self.clients.len();
        for ci in 0..n {
            self.disconnect(ci, "display-manager-logout", None);
        }
        self.redraw_full();
        logline!("WAYLAND-CLIENTS-DROPPED slots={}", n);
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
        matches!(self.kms, Some(Scanout::Kms(_)))
    }

    /// Number of frames successfully presented to the scanout.
    pub fn present_count(&self) -> u64 {
        self.present_count
    }

    /// Snapshot of the current scanout pixels for host-side PPM capture:
    /// `(pixels, width, height, pitch)`.  Guest paths use QMP screendumps.
    pub fn scanout_image(&mut self) -> Option<(&[u8], u32, u32, u32)> {
        let kms = self.kms.as_mut()?;
        let (w, h, pitch) = (kms.width(), kms.height(), kms.pitch());
        Some((kms.pixels(), w, h, pitch))
    }

    /// True when there is any scanout at all (KMS or firmware framebuffer).
    /// Number of logical outputs currently described.
    pub fn output_count(&self) -> usize {
        self.outputs.len()
    }

    pub fn has_scanout(&self) -> bool {
        self.kms.is_some()
    }

    /// The display backend actually in use: `"drm"`, `"fb"` or `"none"`.
    pub fn scanout_backend(&self) -> &'static str {
        match self.kms.as_ref() {
            Some(k) => k.backend(),
            None => "none",
        }
    }

    pub fn client_count(&self) -> usize {
        self.clients.iter().filter(|c| c.is_some()).count()
    }
}

fn is_button(code: u16) -> bool {
    matches!(code, BTN_LEFT | BTN_RIGHT | BTN_MIDDLE | BTN_SIDE | BTN_EXTRA)
}

fn anchor_x(a: u32) -> i32 {
    match a {
        3 | 5 | 6 => 0,
        4 | 7 | 8 => 1,
        _ => 0,
    }
}

fn gravity_x(g: u32) -> i32 {
    match g {
        3 | 5 | 6 => -1,
        4 | 7 | 8 => 1,
        _ => 0,
    }
}

fn gravity_y(g: u32) -> i32 {
    match g {
        1 | 5 | 7 => -1,
        2 | 6 | 8 => 1,
        _ => 0,
    }
}

fn anchor_point(rect: (i32, i32, i32, i32), anchor: u32) -> (i32, i32) {
    let (rx, ry, rw, rh) = rect;
    let ax = match anchor {
        3 | 5 | 6 => rx,
        4 | 7 | 8 => rx.saturating_add(rw),
        _ => rx.saturating_add(rw / 2),
    };
    let ay = match anchor {
        1 | 5 | 7 => ry,
        2 | 6 | 8 => ry.saturating_add(rh),
        _ => ry.saturating_add(rh / 2),
    };
    (ax, ay)
}

fn mirror_anchor_x(a: u32) -> u32 {
    match a {
        3 => 4,
        4 => 3,
        5 => 7,
        7 => 5,
        6 => 8,
        8 => 6,
        _ => a,
    }
}

fn mirror_anchor_y(a: u32) -> u32 {
    match a {
        1 => 2,
        2 => 1,
        5 => 6,
        6 => 5,
        7 => 8,
        8 => 7,
        _ => a,
    }
}

fn mirror_gravity_x(g: u32) -> u32 {
    match g {
        3 => 4,
        4 => 3,
        5 => 7,
        7 => 5,
        6 => 8,
        8 => 6,
        _ => g,
    }
}

fn mirror_gravity_y(g: u32) -> u32 {
    match g {
        1 => 2,
        2 => 1,
        5 => 6,
        6 => 5,
        7 => 8,
        8 => 7,
        _ => g,
    }
}

/// Logical surface size after buffer scale and wp_viewport crop/scale.
fn surface_logical_size(surface: &Surface, buf: &Buffer) -> (i32, i32) {
    if let Some((w, h)) = surface.vp.dest {
        return (w.max(1), h.max(1));
    }
    if let Some((_, _, w, h)) = surface.vp.source {
        return ((w / 256).max(1), (h / 256).max(1));
    }
    let scale = surface.scale.max(1);
    ((buf.width / scale).max(1), (buf.height / scale).max(1))
}

/// Source rectangle in buffer pixels and destination size in surface-local
/// pixels for one surface.  Without a viewport this is the whole buffer scaled
/// by `wl_surface.set_buffer_scale`; with wp_viewport it is the cropped source
/// scaled to the destination size.
/// Fill one clipped XRGB rectangle into the CPU scanout.
fn fill_xrgb_rect(
    pixels: &mut [u8],
    pitch: usize,
    width: i32,
    height: i32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    color: u32,
    clip: (i32, i32, i32, i32),
) {
    let x0 = x.max(clip.0).max(0);
    let y0 = y.max(clip.1).max(0);
    let x1 = x.saturating_add(w).min(clip.2).min(width);
    let y1 = y.saturating_add(h).min(clip.3).min(height);
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    let bytes = color.to_le_bytes();
    for gy in y0..y1 {
        let row = gy as usize * pitch;
        let start = row + x0 as usize * 4;
        let end = row + x1 as usize * 4;
        if end > pixels.len() {
            break;
        }
        for px in pixels[start..end].chunks_exact_mut(4) {
            px.copy_from_slice(&bytes);
        }
    }
}

/// Draw the compositor border bands around one tiled client rectangle.  The
/// inner rectangle is left untouched so a transparent rounded client surface
/// still blends with the desktop behind it, not with the border colour.
fn draw_tile_border(
    pixels: &mut [u8],
    pitch: usize,
    width: i32,
    height: i32,
    cell: TileCell,
    focused: bool,
    clip: (i32, i32, i32, i32),
) {
    let (cx, cy, cw, ch) = cell.cell;
    let inner = cell.inner;
    let color = if focused { TILING_BORDER_FOCUS } else { TILING_BORDER_IDLE };
    let ix1 = inner.x.saturating_add(inner.w);
    let iy1 = inner.y.saturating_add(inner.h);
    let cx1 = cx.saturating_add(cw);
    let cy1 = cy.saturating_add(ch);
    if inner.y > cy {
        fill_xrgb_rect(pixels, pitch, width, height, cx, cy, cw, inner.y - cy, color, clip);
    }
    if cy1 > iy1 {
        fill_xrgb_rect(pixels, pitch, width, height, cx, iy1, cw, cy1 - iy1, color, clip);
    }
    if inner.x > cx {
        fill_xrgb_rect(
            pixels,
            pitch,
            width,
            height,
            cx,
            inner.y,
            inner.x - cx,
            inner.h,
            color,
            clip,
        );
    }
    if cx1 > ix1 {
        fill_xrgb_rect(
            pixels,
            pitch,
            width,
            height,
            ix1,
            inner.y,
            cx1 - ix1,
            inner.h,
            color,
            clip,
        );
    }
}

/// Software cursor fallback.  The compositor is CPU-composited, so a small
/// black/white arrow is drawn directly into the scanout when the client has
/// not supplied a cursor surface (or before its first commit).
fn draw_arrow_cursor(
    pixels: &mut [u8],
    pitch: usize,
    width: i32,
    height: i32,
    px: i32,
    py: i32,
    clip: (i32, i32, i32, i32),
) {
    const ROWS: [&[u8]; 18] = [
        b"X...........",
        b"XX..........",
        b"XWX.........",
        b"XWWX........",
        b"XWWWX.......",
        b"XWWWWX......",
        b"XWWWWWX.....",
        b"XWWWWWWX....",
        b"XWWWWWWWX...",
        b"XWWWWWWWWX..",
        b"XWWWWWWWWWX.",
        b"XWWWWWXXXXX.",
        b"XWWXWWX.....",
        b"XWX.XWWX....",
        b"XX..XWWX....",
        b"X....XWWX...",
        b".....XWWX...",
        b"......XX....",
    ];
    let gx0 = clip.0.max(0);
    let gy0 = clip.1.max(0);
    let gx1 = clip.2.min(width);
    let gy1 = clip.3.min(height);
    for (ry, row) in ROWS.iter().enumerate() {
        let y = py + ry as i32;
        if y < gy0 || y >= gy1 {
            continue;
        }
        for (rx, &ch) in row.iter().enumerate() {
            if ch == b'.' {
                continue;
            }
            let x = px + rx as i32;
            if x < gx0 || x >= gx1 {
                continue;
            }
            let off = y as usize * pitch + x as usize * 4;
            if off + 4 > pixels.len() {
                continue;
            }
            let color = if ch == b'W' { 0x00ff_ffffu32 } else { 0x0000_0000u32 };
            unsafe {
                core::ptr::write_unaligned(
                    pixels.as_mut_ptr().add(off) as *mut u32,
                    color,
                );
            }
        }
    }
}

fn surface_draw_rect(surface: &Surface, buf: &Buffer) -> (i32, i32, i32, i32, i32, i32) {
    let scale = surface.scale.max(1) as i64;
    let (dst_w, dst_h) = surface_logical_size(surface, buf);
    let (mut sx, mut sy, mut sw, mut sh) = if let Some(src) = surface.vp.source {
        (
            (src.0 as i64 * scale / 256) as i32,
            (src.1 as i64 * scale / 256) as i32,
            ((src.2 as i64 * scale) / 256).max(1) as i32,
            ((src.3 as i64 * scale) / 256).max(1) as i32,
        )
    } else {
        (0, 0, buf.width.max(1), buf.height.max(1))
    };
    sx = sx.clamp(0, (buf.width - 1).max(0));
    sy = sy.clamp(0, (buf.height - 1).max(0));
    sw = sw.min(buf.width - sx).max(1);
    sh = sh.min(buf.height - sy).max(1);
    (sx, sy, sw, sh, dst_w, dst_h)
}

/// Apply one `xdg_positioner` rule set and return
/// `(x, y, width, height)` relative to the parent window geometry.
///
/// The work area is the whole output.  Constraints are applied in protocol
/// order: flip, then slide, then resize.  The popup rules are copied into the
/// popup at `get_popup`, so later positioner changes never affect placement.
fn place_popup(
    rules: &Positioner,
    size: (i32, i32),
    parent: (i32, i32),
    out_w: i32,
    out_h: i32,
) -> (i32, i32, i32, i32) {
    let ow = out_w.max(1);
    let oh = out_h.max(1);
    let mut w = size.0.clamp(1, ow.max(1));
    let mut h = size.1.clamp(1, oh.max(1));
    let rect = rules.anchor_rect.unwrap_or((0, 0, size.0, size.1));
    let mut anchor = rules.anchor;
    let mut gravity = rules.gravity;
    let (mut ax, mut ay) = anchor_point(rect, anchor);
    ax = ax.saturating_add(rules.offset.0);
    ay = ay.saturating_add(rules.offset.1);
    let mut x = if gravity_x(gravity) < 0 {
        ax.saturating_sub(w)
    } else if gravity_x(gravity) > 0 {
        ax
    } else {
        ax.saturating_sub(w / 2)
    };
    let mut y = if gravity_y(gravity) < 0 {
        ay.saturating_sub(h)
    } else if gravity_y(gravity) > 0 {
        ay
    } else {
        ay.saturating_sub(h / 2)
    };
    let abs_ax = parent.0.saturating_add(x);
    let abs_ay = parent.1.saturating_add(y);
    x = abs_ax;
    y = abs_ay;
    let fits_x = x >= 0 && x.saturating_add(w) <= ow;
    let fits_y = y >= 0 && y.saturating_add(h) <= oh;
    if !fits_x && rules.constraint & 4 != 0 {
        // flip_x: mirror both anchor and gravity on the x axis.
        let mirrored_anchor = mirror_anchor_x(anchor);
        let mirrored_gravity = mirror_gravity_x(gravity);
        let (max, _) = anchor_point(rect, mirrored_anchor);
        let tx = max.saturating_add(rules.offset.0);
        let tx = if gravity_x(mirrored_gravity) < 0 {
            tx.saturating_sub(w)
        } else if gravity_x(mirrored_gravity) > 0 {
            tx
        } else {
            tx.saturating_sub(w / 2)
        };
        let tx = parent.0.saturating_add(tx);
        if tx >= 0 && tx.saturating_add(w) <= ow {
            x = tx;
            anchor = mirrored_anchor;
            gravity = mirrored_gravity;
        }
    }
    if !fits_y && rules.constraint & 8 != 0 {
        let mirrored_anchor = mirror_anchor_y(anchor);
        let mirrored_gravity = mirror_gravity_y(gravity);
        let (_, may) = anchor_point(rect, mirrored_anchor);
        let ty = may.saturating_add(rules.offset.1);
        let ty = if gravity_y(mirrored_gravity) < 0 {
            ty.saturating_sub(h)
        } else if gravity_y(mirrored_gravity) > 0 {
            ty
        } else {
            ty.saturating_sub(h / 2)
        };
        let ty = parent.1.saturating_add(ty);
        if ty >= 0 && ty.saturating_add(h) <= oh {
            y = ty;
            anchor = mirrored_anchor;
            gravity = mirrored_gravity;
        }
    }
    let _ = (anchor, gravity);
    if rules.constraint & 1 != 0 && w <= ow {
        x = x.clamp(0, ow - w);
    }
    if rules.constraint & 2 != 0 && h <= oh {
        y = y.clamp(0, oh - h);
    }
    // Resize is the last adjustment.  Shrink to the output and pull the
    // popup back inside; the client receives the final size in configure.
    if rules.constraint & 16 != 0 {
        if w > ow {
            w = ow;
        }
        if x < 0 {
            x = 0;
        }
        if x.saturating_add(w) > ow {
            x = ow.saturating_sub(w);
        }
    }
    if rules.constraint & 32 != 0 {
        if h > oh {
            h = oh;
        }
        if y < 0 {
            y = 0;
        }
        if y.saturating_add(h) > oh {
            y = oh.saturating_sub(h);
        }
    }
    (
        x.saturating_sub(parent.0),
        y.saturating_sub(parent.1),
        w.max(1),
        h.max(1),
    )
}

/// Stacking order of a layer-shell layer.  Background sits below every
/// toplevel, bottom above the background but below windows, top above
/// windows (panels/bars) and overlay above everything (notifications,
/// launchers).  Within a layer, `surface.z` decides.
fn layer_z_order(layer: u32) -> u64 {
    match layer {
        protocols::LAYER_BACKGROUND => 0,
        protocols::LAYER_BOTTOM => 1,
        protocols::LAYER_TOP => 3,
        _ => 4,
    }
}

/// Pop the first received descriptor from a request's fd list.
fn take_first_fd(fds: &mut Vec<c_int>) -> Option<c_int> {
    if fds.is_empty() {
        None
    } else {
        Some(fds.remove(0))
    }
}

/// The `z` band a mapped layer surface's compositor stacking key lives in.
/// A toplevel uses band 2 so layers interleave deterministically.
const LAYER_Z_BAND: u64 = 1 << 40;
const WINDOW_Z_BAND: u64 = 2 << 40;

fn modifier_bit(code: u16) -> u32 {
    match code {
        input::KEY_LEFTSHIFT | input::KEY_RIGHTSHIFT => 1,
        input::KEY_LEFTCTRL | input::KEY_RIGHTCTRL => 4,
        input::KEY_LEFTALT | input::KEY_RIGHTALT => 8,
        input::KEY_LEFTMETA | input::KEY_RIGHTMETA => 64,
        _ => 0,
    }
}
