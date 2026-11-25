//! The default FerrumOS desktop theme: **Ferrum Nocturne**.
//!
//! A deliberately named, coherent dark theme inspired by the shape language of
//! modern Hyprland rices (floating rounded bars, workspace pills, a bottom
//! dock, a centred launcher grid and a keybind cheatsheet), but implemented
//! entirely as a native-ABI `wl_shm`/xdg-shell client.  Every value here is a
//! software pixel constant; there is no GTK theme, Waybar/wofi process,
//! layer-shell or GPU effect behind it.
//!
//! The palette is intentionally small: three near-black surfaces, three
//! elevated surfaces, one primary periwinkle accent, a lavender/cyan/green
//! support set and semantic red/yellow.  Typography is the in-tree 8x16 VGA
//! font at four scale steps (8x16, 16x32, 24x48, 32x64).

#![allow(dead_code)]

use core::sync::atomic::{AtomicU8, Ordering};

use crate::ui::Color;

/// Stable identifier printed by the shell (`DESKTOP-THEME name=...`).
pub const NAME: &str = "ferrum-nocturne";
/// The only alternate palette in M1, selected by Settings and persisted as
/// `theme=ember` in the shared store.
pub const ALT_NAME: &str = "ferrum-ember";
pub const DEFAULT_KEY: &[u8] = b"ferrum";
pub const ALT_KEY: &[u8] = b"ember";

/// The live palette variant (0 = Nocturne, 1 = Ember).  This is the bounded
/// runtime theme switch: every dynamic token below falls back to the exact
/// compile-time Nocturne constants, so the default rendering and palette
/// contract are byte-identical.
static VARIANT: AtomicU8 = AtomicU8::new(0);

pub fn variant() -> u8 {
    VARIANT.load(Ordering::Relaxed)
}

pub fn set_variant(v: u8) -> bool {
    if v > 1 {
        return false;
    }
    VARIANT.store(v, Ordering::Relaxed);
    true
}

/// Map a store `theme=` value to a palette variant.  Unknown values are
/// stored verbatim by the CLI but are not inventing a palette here.
pub fn variant_for(key: &[u8]) -> Option<u8> {
    if key == DEFAULT_KEY || key == NAME.as_bytes() {
        Some(0)
    } else if key == ALT_KEY || key == ALT_NAME.as_bytes() {
        Some(1)
    } else {
        None
    }
}

pub fn key_for(v: u8) -> &'static [u8] {
    if v == 1 {
        ALT_KEY
    } else {
        DEFAULT_KEY
    }
}

pub fn name() -> &'static str {
    if variant() == 1 {
        ALT_NAME
    } else {
        NAME
    }
}

pub fn name_for(v: u8) -> &'static str {
    if v == 1 {
        ALT_NAME
    } else {
        NAME
    }
}

// Dynamic tokens used by the shell chrome and the Settings window.  Default
// returns are the documented Nocturne constants.  The `*_for` forms let the
// Appearance tab preview both palettes without switching the live one.
pub fn accent_for(v: u8) -> Color {
    if v == 1 {
        0xffb787
    } else {
        color::ACCENT
    }
}

pub fn accent_dim_for(v: u8) -> Color {
    if v == 1 {
        0x7a4a2e
    } else {
        color::ACCENT_DIM
    }
}

pub fn surface0_for(v: u8) -> Color {
    if v == 1 {
        0x241b17
    } else {
        color::SURFACE0
    }
}

pub fn wall_top_for(v: u8) -> Color {
    if v == 1 {
        0x120b07
    } else {
        0x080b13
    }
}

pub fn wall_bottom_for(v: u8) -> Color {
    if v == 1 {
        0x24160f
    } else {
        0x121828
    }
}

pub fn accent() -> Color {
    accent_for(variant())
}

pub fn accent_dim() -> Color {
    accent_dim_for(variant())
}

pub fn surface0() -> Color {
    surface0_for(variant())
}

pub fn wall_top() -> Color {
    wall_top_for(variant())
}

pub fn wall_bottom() -> Color {
    wall_bottom_for(variant())
}

pub mod color {
    use crate::ui::Color;

    /// Below everything: shadow and letterbox black.
    pub const CRUST: Color = 0x07090f;
    /// The desktop background base.
    pub const BASE: Color = 0x0b0e16;
    /// One step above the wallpaper.
    pub const MANTLE: Color = 0x10141f;
    /// Floating bar / dock / card body.
    pub const SURFACE0: Color = 0x161b28;
    pub const SURFACE1: Color = 0x1d2333;
    pub const SURFACE2: Color = 0x262e42;
    pub const OVERLAY: Color = 0x39425b;
    pub const BORDER: Color = 0x333c54;
    pub const BORDER_SOFT: Color = 0x242b3d;

    pub const TEXT: Color = 0xdde5f7;
    pub const SUBTEXT: Color = 0xa7b2cc;
    pub const MUTED: Color = 0x6f7a98;
    pub const FAINT: Color = 0x4a5570;

    /// Primary accent (periwinkle blue).
    pub const ACCENT: Color = 0x8aa9ff;
    pub const ACCENT_HI: Color = 0xbfd0ff;
    pub const ACCENT_DIM: Color = 0x3d4f80;
    /// Support accents used for app identity and status.
    pub const LAVENDER: Color = 0xc2a8ff;
    pub const CYAN: Color = 0x8edcff;
    pub const GREEN: Color = 0x92dbb0;
    pub const YELLOW: Color = 0xf0cf9a;
    pub const RED: Color = 0xf29b9b;

    /// Shadow colour; only ever drawn into ARGB layers.
    pub const SHADOW: Color = 0x04050a;

    // Window chrome.
    pub const WINDOW: Color = 0x11151f;
    pub const TITLE_ON: Color = 0x1d2436;
    pub const TITLE_OFF: Color = 0x151a25;
    pub const CLOSE_BG: Color = 0x3a232b;
    pub const MAX_BG: Color = 0x232a3c;

    // Application surfaces.
    pub const CLOCK_BG: Color = 0x0f1420;
    pub const TEXT_BG: Color = 0x0c0f16;
    pub const STATUS_BG: Color = 0x163427;
    pub const ABOUT_BG: Color = 0x121827;
    pub const SYSTEM_BG: Color = 0x0f1622;
    pub const CHEAT_BG: Color = 0x101420;
    /// Notes/clipboard editor body.
    pub const NOTES_BG: Color = 0x101826;
    pub const MENU_BG: Color = 0x151a27;
    pub const MENU_ITEM: Color = 0x1d2436;
}

/// Typography scale for the 8x16 bitmap face.
pub mod type_scale {
    pub const MICRO: i32 = 1; // 8x16
    pub const BODY: i32 = 1; // 8x16
    pub const TITLE: i32 = 1; // 8x16
    pub const LARGE: i32 = 2; // 16x32
    pub const DISPLAY: i32 = 3; // 24x48
}

/// Spacing scale (logical pixels).
pub mod space {
    pub const XS: i32 = 4;
    pub const SM: i32 = 8;
    pub const MD: i32 = 12;
    pub const LG: i32 = 16;
    pub const XL: i32 = 24;
    pub const XXL: i32 = 32;
}

/// Corner radii.
pub mod radius {
    pub const SM: i32 = 6;
    pub const MD: i32 = 10;
    pub const LG: i32 = 13;
    pub const XL: i32 = 18;
}

/// Shell layout shared by the panel, dock and launcher.
pub mod layout {
    pub const PANEL_H: i32 = 44;
    pub const BAR_X: i32 = 6;
    pub const BAR_Y: i32 = 4;
    pub const BAR_H: i32 = 36;
    pub const BAR_RADIUS: i32 = 13;

    pub const DOCK_LAYER_H: i32 = 78;
    pub const DOCK_BAR_H: i32 = 66;
    pub const DOCK_BAR_Y: i32 = 6;
    pub const DOCK_TILE: i32 = 54;
    pub const DOCK_GAP: i32 = 8;

    pub const MENU_W: i32 = 560;
    pub const MENU_H: i32 = 420;
    pub const MENU_TILE_W: i32 = 168;
    pub const MENU_TILE_H: i32 = 92;
    pub const MENU_GAP: i32 = 8;
}

/// Window chrome geometry.
pub mod chrome {
    /// Transparent shadow margin around every floating ARGB toplevel.
    pub const FRAME: i32 = 8;
    pub const TITLE_H: i32 = 30;
    pub const RADIUS: i32 = 10;
}

/// Per-application accent so the desktop has identity without changing the
/// global accent.
pub fn app_accent(app_id: &str) -> Color {
    if variant() == 1 {
        return match app_id {
            "ferrum.clock" => 0xffb787,
            "ferrum.text" => color::GREEN,
            "ferrum.about" => color::LAVENDER,
            "ferrum.system" => color::CYAN,
            "ferrum.cheats" => color::YELLOW,
            "ferrum.notes" => color::GREEN,
            "ferrum.settings" => 0xffb787,
            "ferrum.browser" => 0xffb787,
            _ => 0xffb787,
        };
    }
    match app_id {
        "ferrum.clock" => color::ACCENT,
        "ferrum.text" => color::GREEN,
        "ferrum.about" => color::LAVENDER,
        "ferrum.system" => color::CYAN,
        "ferrum.cheats" => color::YELLOW,
        "ferrum.notes" => color::GREEN,
        "ferrum.settings" => color::YELLOW,
        _ => color::ACCENT,
    }
}

/// Human-readable accent name for the serial log (test evidence).
pub fn app_accent_name(app_id: &str) -> &'static str {
    if variant() == 1 {
        return match app_id {
            "ferrum.clock" => "ember",
            "ferrum.text" => "green",
            "ferrum.about" => "lavender",
            "ferrum.system" => "cyan",
            "ferrum.cheats" => "yellow",
            "ferrum.notes" => "green",
            "ferrum.settings" => "ember",
            "ferrum.browser" => "ember",
            _ => "ember",
        };
    }
    match app_id {
        "ferrum.clock" => "accent",
        "ferrum.text" => "green",
        "ferrum.about" => "lavender",
        "ferrum.system" => "cyan",
        "ferrum.cheats" => "yellow",
        "ferrum.notes" => "green",
        "ferrum.settings" => "yellow",
        _ => "accent",
    }
}
