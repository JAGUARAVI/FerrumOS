//! Bounded Wayland protocol additions for a toolkit-capable compositor.
//!
//! These are the protocol *definitions* (interface names, request/event
//! opcodes, error enum values and version bounds) for the desktop extensions
//! the compositor implements.  They are plain Rust constants and small data
//! types rather than generated stubs: the compositor dispatches every request
//! by hand in `compositor.rs`, so this module only has to keep the numbers in
//! one place, next to the protocol's own documentation comments.
//!
//! Covered here:
//!   * `wl_output` v4 surface (name/description/x/y/transform/subpixel),
//!   * `zxdg_output_manager_v1` / `zxdg_output_v1` (logical position/size),
//!   * `wp_fractional_scale_manager_v1` (preferred integer 120 = 1.0),
//!   * `zwlr_layer_shell_v1` / `zwlr_layer_surface_v1` (bar/notification/
//!     background roles, exclusive zones, keyboard interactivity),
//!   * `zxdg_decoration_manager_v1` server-side fallback,
//!   * `xdg_activation_v1`,
//!   * `zwp_relative_pointer_manager_v1`, `zwp_pointer_constraints_v1`,
//!   * `zwp_tablet_manager_v2` (no device is invented on this hardware),
//!   * `wp_primary_selection_*` and `ext_data_control_v1`,
//!   * `zxdg_exporter_v2` / `zxdg_importer_v2` (toplevel handles),
//!   * `zwp_idle_inhibit_manager_v1`,
//!   * `zwlr_gamma_control_manager_v1`,
//!   * `wp_linux_drm_syncobj_manager_v1` (explicit sync over DRM syncobj),
//!   * `zwp_pointer_gestures_v1` is deliberately *not* here: no gesture
//!     device exists and no gesture event is ever synthesized.
//!
//! Every surface role added here is a real state machine in the compositor;
//! nothing is advertised just to make a client bind it.

#![allow(dead_code)]

// ---- wl_output -----------------------------------------------------------
/// `wl_output.transform`: no rotation.
pub const OUTPUT_TRANSFORM_NORMAL: u32 = 0;
/// `wl_output.subpixel`: unknown layout, like most virtual outputs.
pub const OUTPUT_SUBPIXEL_UNKNOWN: u32 = 0;
/// `wl_output` mode flag: current mode of the output.
pub const WL_OUTPUT_MODE_CURRENT: u32 = 0x1;
/// `wl_output` mode flag: preferred/optimal mode.
pub const WL_OUTPUT_MODE_PREFERRED: u32 = 0x2;

// ---- zxdg_output_v1 ------------------------------------------------------
pub const XDG_OUTPUT_MANAGER_VERSION: u32 = 3;
pub const XDG_OUTPUT_VERSION: u32 = 3;
/// `zxdg_output_v1.done` has been deprecated since version 3 (the wl_output
/// batch is authoritative); the event still exists on the wire.
pub const XDG_OUTPUT_EV_LOGICAL_POSITION: u16 = 0;
pub const XDG_OUTPUT_EV_LOGICAL_SIZE: u16 = 1;
pub const XDG_OUTPUT_EV_DONE: u16 = 2;
pub const XDG_OUTPUT_EV_NAME: u16 = 3;
pub const XDG_OUTPUT_EV_DESCRIPTION: u16 = 4;

// ---- fractional scale ----------------------------------------------------
/// One whole logical unit in `preferred_scale` integer units: 120 == 1.0.
pub const FRACTIONAL_SCALE_BASE: u32 = 120;
pub const FRACTIONAL_SCALE_EV_PREFERRED: u16 = 0;

// ---- wlr-layer-shell-unstable-v1 ----------------------------------------
pub const LAYER_SHELL_VERSION: u32 = 5;
pub const LAYER_SHELL_ERR_ROLE: u32 = 0;
pub const LAYER_SHELL_ERR_INVALID_LAYER: u32 = 1;
pub const LAYER_SHELL_ERR_ALREADY_CONSTRUCTED: u32 = 2;
/// `zwlr_layer_shell_v1.layer`
pub const LAYER_BACKGROUND: u32 = 0;
pub const LAYER_BOTTOM: u32 = 1;
pub const LAYER_TOP: u32 = 2;
pub const LAYER_OVERLAY: u32 = 3;
/// `zwlr_layer_surface_v1.keyboard_interactivity`
pub const LAYER_KB_NONE: u32 = 0;
pub const LAYER_KB_EXCLUSIVE: u32 = 1;
pub const LAYER_KB_ON_DEMAND: u32 = 2;
/// `zwlr_layer_surface_v1.anchor`
pub const LAYER_ANCHOR_TOP: u32 = 1;
pub const LAYER_ANCHOR_BOTTOM: u32 = 2;
pub const LAYER_ANCHOR_LEFT: u32 = 4;
pub const LAYER_ANCHOR_RIGHT: u32 = 8;
/// `zwlr_layer_surface_v1` errors.
pub const LAYER_SURFACE_ERR_INVALID_SURFACE_STATE: u32 = 0;
pub const LAYER_SURFACE_ERR_INVALID_SIZE: u32 = 1;
pub const LAYER_SURFACE_ERR_INVALID_ANCHOR: u32 = 2;
pub const LAYER_SURFACE_ERR_INVALID_KEYBOARD_INTERACTIVITY: u32 = 3;
pub const LAYER_SURFACE_ERR_INVALID_EXCLUSIVE_EDGE: u32 = 4;

// ---- xdg-decoration ------------------------------------------------------
pub const XDG_DECORATION_MANAGER_VERSION: u32 = 1;
pub const XDG_DECORATION_MODE_CLIENT_SIDE: u32 = 1;
pub const XDG_DECORATION_MODE_SERVER_SIDE: u32 = 2;
pub const XDG_DECORATION_ERR_UNCONFIGURED_BUFFER: u32 = 0;
pub const XDG_DECORATION_ERR_ALREADY_CONSTRUCTED: u32 = 1;
pub const XDG_DECORATION_ERR_ORPHANED: u32 = 2;
pub const XDG_DECORATION_ERR_INVALID_MODE: u32 = 3;

// ---- xdg-activation ------------------------------------------------------
pub const XDG_ACTIVATION_VERSION: u32 = 1;
pub const XDG_ACTIVATION_ERR_ALREADY_USED: u32 = 0;

// ---- relative pointer / pointer constraints -----------------------------
pub const RELATIVE_POINTER_VERSION: u32 = 1;
pub const POINTER_CONSTRAINTS_VERSION: u32 = 1;
pub const POINTER_CONSTRAINTS_ERR_ALREADY_CONSTRAINED: u32 = 1;
pub const POINTER_CONSTRAINT_LIFETIME_ONESHOT: u32 = 1;
pub const POINTER_CONSTRAINT_LIFETIME_PERSISTENT: u32 = 2;

// ---- tablet-v2 -----------------------------------------------------------
pub const TABLET_MANAGER_VERSION: u32 = 2;
/// `zwp_tablet_tool_v2.capability`
pub const TABLET_CAP_TILT: u32 = 1;
pub const TABLET_CAP_PRESSURE: u32 = 2;
pub const TABLET_CAP_DISTANCE: u32 = 3;
pub const TABLET_CAP_ROTATION: u32 = 4;
pub const TABLET_CAP_SLIDER: u32 = 5;
pub const TABLET_CAP_WHEEL: u32 = 6;
/// `zwp_tablet_tool_v2.type`
pub const TABLET_TOOL_PEN: u32 = 0x140;
/// `zwp_tablet_tool_v2.button_state`
pub const TABLET_BUTTON_RELEASED: u32 = 0;
pub const TABLET_BUTTON_PRESSED: u32 = 1;

// ---- primary selection ---------------------------------------------------
pub const PRIMARY_SELECTION_VERSION: u32 = 1;

// ---- ext-data-control-v1 -------------------------------------------------
pub const DATA_CONTROL_VERSION: u32 = 1;
pub const DATA_CONTROL_ERR_USED_SOURCE: u32 = 1;
pub const DATA_CONTROL_SOURCE_ERR_INVALID_OFFER: u32 = 1;

// ---- xdg-foreign-v2 ------------------------------------------------------
pub const XDG_FOREIGN_VERSION: u32 = 1;
pub const XDG_EXPORTED_ERR_INVALID_SURFACE: u32 = 0;
pub const XDG_IMPORTED_ERR_INVALID_SURFACE: u32 = 0;

// ---- idle inhibit --------------------------------------------------------
pub const IDLE_INHIBIT_VERSION: u32 = 1;

// ---- gamma control -------------------------------------------------------
pub const GAMMA_CONTROL_VERSION: u32 = 1;
pub const GAMMA_CONTROL_ERR_INVALID_GAMMA: u32 = 1;

// ---- explicit sync (linux-drm-syncobj-v1) --------------------------------
pub const SYNC_TIMELINE_VERSION: u32 = 1;
pub const SYNC_ERR_SURFACE_EXISTS: u32 = 0;
pub const SYNC_ERR_INVALID_TIMELINE: u32 = 1;
pub const SYNC_SURFACE_ERR_NO_SURFACE: u32 = 1;
pub const SYNC_SURFACE_ERR_UNSUPPORTED_BUFFER: u32 = 2;
pub const SYNC_SURFACE_ERR_NO_BUFFER: u32 = 3;
pub const SYNC_SURFACE_ERR_NO_ACQUIRE_POINT: u32 = 4;
pub const SYNC_SURFACE_ERR_NO_RELEASE_POINT: u32 = 5;
pub const SYNC_SURFACE_ERR_CONFLICTING_POINTS: u32 = 6;

/// A bounded output description shared by `wl_output`, `zxdg_output_v1` and
/// the compositor's own layout.  The compositor currently drives one
/// physical DRM scanout and one synthetic companion output (`--output`):
/// the important part is that every protocol event, hit test and enter/leave
/// is per output, so a second real connector only needs another entry here.
#[derive(Clone, Copy)]
pub struct OutputInfo {
    pub id: u32,
    /// Stable protocol name, e.g. `FERRUM-1`.
    pub name: &'static str,
    /// Human description for `wl_output.description`.
    pub description: &'static str,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    /// `preferred_scale` in 1/120 units (120 == 1.0, 180 == 1.5).
    pub scale120: u32,
    pub refresh_mhz: i32,
    /// True when this output is physically backed by the DRM scanout; a
    /// synthetic companion output has `false`.
    pub physical: bool,
}

impl OutputInfo {
    /// Integer buffer scale a client should use (`ceil(scale120 / 120)`).
    pub fn buffer_scale(&self) -> i32 {
        let s = (self.scale120 + FRACTIONAL_SCALE_BASE - 1) / FRACTIONAL_SCALE_BASE;
        s.clamp(1, 4) as i32
    }

    /// Logical size: physical pixels divided by the fractional scale.
    pub fn logical_size(&self) -> (i32, i32) {
        let w = ((self.width as i64 * FRACTIONAL_SCALE_BASE as i64) / self.scale120.max(1) as i64)
            .max(1) as i32;
        let h = ((self.height as i64 * FRACTIONAL_SCALE_BASE as i64) / self.scale120.max(1) as i64)
            .max(1) as i32;
        (w, h)
    }

    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.x
            && y >= self.y
            && x < self.x.saturating_add(self.width)
            && y < self.y.saturating_add(self.height)
    }
}
