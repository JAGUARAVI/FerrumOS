//! HID report decoding for the xHCI driver: boot keyboard, boot mouse and a
//! small report-descriptor parser for absolute pointer devices (QEMU
//! `usb-tablet` and HID mice with an absolute X/Y pair).
//!
//! The xHCI transport lives in `usb.rs`; this file only turns reports into
//! `crate::input` events.  Nothing here allocates.

use crate::input::{self, InputEvent};

pub const HID_NONE: u8 = 0;
pub const HID_KEYBOARD: u8 = 1;
pub const HID_MOUSE: u8 = 2;
pub const HID_TABLET: u8 = 3;

/// Decoded location of the fields we understand inside a HID input report.
/// `valid` is only set when an absolute or relative X/Y pair was found.
#[derive(Clone, Copy)]
pub struct HidLayout {
    pub valid: bool,
    pub report_id: u8,
    pub button_offset: u16,
    pub button_count: u8,
    pub x_offset: u16,
    pub x_size: u8,
    pub x_signed: bool,
    pub x_relative: bool,
    pub x_log_min: i32,
    pub x_log_max: i32,
    pub y_offset: u16,
    pub y_size: u8,
    pub y_signed: bool,
    pub y_relative: bool,
    pub y_log_min: i32,
    pub y_log_max: i32,
}

impl HidLayout {
    pub const fn empty() -> Self {
        HidLayout {
            valid: false,
            report_id: 0,
            button_offset: 0,
            button_count: 0,
            x_offset: 0,
            x_size: 0,
            x_signed: false,
            x_relative: false,
            x_log_min: 0,
            x_log_max: 0,
            y_offset: 0,
            y_size: 0,
            y_signed: false,
            y_relative: false,
            y_log_min: 0,
            y_log_max: 0,
        }
    }
}

/// Per-device mutable decoder state (the previous boot keyboard report).
#[derive(Clone, Copy)]
pub struct HidState {
    pub prev: [u8; 8],
    pub have_prev: bool,
}

impl HidState {
    pub const fn new() -> Self {
        HidState {
            prev: [0; 8],
            have_prev: false,
        }
    }
}

/// A parsed HID report descriptor.  We keep the parser deliberately small:
/// global Report Size/Count/Logical Min/Max/Report ID plus local Usage items
/// are enough for boot devices and QEMU's absolute tablet.
struct Globals {
    usage_page: u32,
    report_size: u32,
    report_count: u32,
    report_id: u32,
    log_min: i32,
    log_max: i32,
}

impl Globals {
    fn new() -> Self {
        Globals {
            usage_page: 0,
            report_size: 0,
            report_count: 0,
            report_id: 0,
            log_min: 0,
            log_max: 0,
        }
    }
}

fn item_u32(data: &[u8], start: usize, n: usize) -> u32 {
    let mut v = 0u32;
    let mut i = 0;
    while i < n && start + i < data.len() {
        v |= (data[start + i] as u32) << (8 * i);
        i += 1;
    }
    v
}

fn item_i32(data: &[u8], start: usize, n: usize) -> i32 {
    let v = item_u32(data, start, n);
    match n {
        0 => 0,
        1 => v as u8 as i8 as i32,
        2 => v as u16 as i16 as i32,
        _ => v as i32,
    }
}

/// Parse a HID report descriptor into a `HidLayout`.  Extended usages
/// (usage page in the high 16 bits) and Usage Minimum/Maximum are handled.
pub fn parse_report_descriptor(data: &[u8]) -> HidLayout {
    let mut layout = HidLayout::empty();
    let mut g = Globals::new();
    let mut usages = [0u32; 16];
    let mut nusages = 0usize;
    let mut usage_min = 0u32;
    let mut usage_max = 0u32;
    let mut bit = 0u32;
    let mut i = 0usize;

    while i < data.len() {
        let prefix = data[i];
        i += 1;
        if prefix == 0xFE {
            // Long item: bDataSize, bLongItemTag, then data.
            if i + 2 > data.len() {
                break;
            }
            let n = data[i] as usize;
            i += 2;
            i = (i + n).min(data.len());
            continue;
        }
        let n = match prefix & 3 {
            0 => 0,
            1 => 1,
            2 => 2,
            _ => 4,
        };
        if i + n > data.len() {
            break;
        }
        let value = item_u32(data, i, n);
        let signed = item_i32(data, i, n);
        let kind = (prefix >> 2) & 3;
        let tag = prefix >> 4;
        i += n;

        match kind {
            // Main item.
            0 => {
                if tag == 8 {
                    // Input
                    let constant = value & 0x01 != 0;
                    let variable = value & 0x02 != 0;
                    let relative = value & 0x04 != 0;
                    if !constant && variable {
                        let count = g.report_count;
                        let size = g.report_size;
                        let mut k = 0u32;
                        while k < count && k < 64 {
                            let u = if (k as usize) < nusages {
                                usages[k as usize]
                            } else if usage_min != 0
                                && usage_max >= usage_min
                                && k <= usage_max - usage_min
                            {
                                (g.usage_page << 16) | (usage_min + k)
                            } else {
                                0
                            };
                            let page = u >> 16;
                            let id = u & 0xffff;
                            if page == 1 && id == 0x30 && layout.x_size == 0 {
                                layout.x_offset = (bit + k * size) as u16;
                                layout.x_size = size.min(32) as u8;
                                layout.x_signed = g.log_min < 0;
                                layout.x_relative = relative;
                                layout.x_log_min = g.log_min;
                                layout.x_log_max = g.log_max;
                            } else if page == 1 && id == 0x31 && layout.y_size == 0 {
                                layout.y_offset = (bit + k * size) as u16;
                                layout.y_size = size.min(32) as u8;
                                layout.y_signed = g.log_min < 0;
                                layout.y_relative = relative;
                                layout.y_log_min = g.log_min;
                                layout.y_log_max = g.log_max;
                            } else if page == 9
                                && (1..=8).contains(&id)
                                && layout.button_count == 0
                            {
                                layout.button_offset = (bit + k * size) as u16;
                                layout.button_count = count.min(8) as u8;
                            }
                            k += 1;
                        }
                    }
                    bit = bit.wrapping_add(g.report_size.wrapping_mul(g.report_count));
                    nusages = 0;
                    usage_min = 0;
                    usage_max = 0;
                } else if tag == 9 || tag == 0xB {
                    // Output / Feature reports have their own bit offsets.
                    nusages = 0;
                    usage_min = 0;
                    usage_max = 0;
                } else if tag == 0xA {
                    // Collection: locals do not apply to collections.
                    nusages = 0;
                    usage_min = 0;
                    usage_max = 0;
                } else if tag == 0xC {
                    nusages = 0;
                    usage_min = 0;
                    usage_max = 0;
                }
            }
            // Global item.
            1 => match tag {
                0 => g.usage_page = value,
                1 => g.log_min = signed,
                2 => g.log_max = signed,
                7 => g.report_size = value,
                8 => g.report_id = value,
                9 => g.report_count = value,
                _ => {}
            },
            // Local item.
            2 => match tag {
                0 => {
                    if nusages < usages.len() {
                        // A 4-byte usage item carries its own page.
                        usages[nusages] = if n == 4 { value } else { (g.usage_page << 16) | value };
                        nusages += 1;
                    }
                }
                1 => usage_min = value,
                2 => usage_max = value,
                _ => {}
            },
            _ => {}
        }
    }

    layout.valid = layout.x_size != 0 && layout.y_size != 0;
    layout.report_id = g.report_id as u8;
    layout
}

fn read_bits(data: &[u8], offset: u16, size: u8) -> u32 {
    let mut v = 0u32;
    let size = size.min(32) as u32;
    let mut i = 0u32;
    while i < size {
        let bit = offset as u32 + i;
        let byte = (bit / 8) as usize;
        if byte >= data.len() {
            break;
        }
        let b = (data[byte] >> (bit % 8)) & 1;
        v |= (b as u32) << i;
        i += 1;
    }
    v
}

fn sign_extend(v: u32, size: u8) -> i32 {
    if size == 0 || size >= 32 {
        v as i32
    } else {
        let shift = 32 - size as u32;
        ((v << shift) as i32) >> shift
    }
}

/// Map an absolute HID coordinate to the framebuffer pixel range used by
/// `InputEvent::mouse_abs`, matching what `virtio_input` does for its tablet.
fn abs_to_pixels(value: i32, min: i32, max: i32, extent: i32) -> i16 {
    if extent <= 0 {
        return 0;
    }
    let span = (max as i64 - min as i64).max(1);
    let rel = (value as i64 - min as i64).clamp(0, span);
    let px = rel * (extent as i64 - 1) / span;
    px.clamp(0, 32767) as i16
}

fn framebuffer_extent() -> (i32, i32) {
    let (_, fbw, fbh, _, _, _, _, _, present) = crate::console::fb_geometry();
    if present != 0 && fbw != 0 && fbh != 0 {
        (fbw as i32, fbh as i32)
    } else {
        let (w, h) = crate::console::dims();
        (w as i32, h as i32)
    }
}

/// Decode one HID report using a parsed layout (absolute or relative).
pub fn generic_report(layout: &HidLayout, report: &[u8], state: &mut HidState, evdev: u8) {
    if !layout.valid || report.is_empty() {
        return;
    }
    let payload = if layout.report_id != 0 {
        if report[0] != layout.report_id {
            return;
        }
        &report[1..]
    } else {
        report
    };
    let buttons = if layout.button_count != 0 {
        (read_bits(payload, layout.button_offset, layout.button_count.min(8)) & 0xff) as u8
    } else {
        state.prev[0] & 0x07
    };
    let old_buttons = state.prev[0] & 0x07;
    let x_size = read_bits(payload, layout.x_offset, layout.x_size);
    let y_size = read_bits(payload, layout.y_offset, layout.y_size);
    let x = if layout.x_signed {
        sign_extend(x_size, layout.x_size)
    } else {
        x_size as i32
    };
    let y = if layout.y_signed {
        sign_extend(y_size, layout.y_size)
    } else {
        y_size as i32
    };

    // Linux evdev consumers want the device's event stream, not framebuffer
    // pixels: relative deltas pass through (HID and Linux both grow Y down)
    // and absolute coordinates are normalised to the 0..32767 range reported
    // by EVIOCGABS.
    for bit in 0..3u8 {
        if (buttons ^ old_buttons) & (1 << bit) != 0 {
            crate::evdev::push_key(
                evdev,
                crate::evdev::hid_button(bit),
                if buttons & (1 << bit) != 0 { 1 } else { 0 },
            );
        }
    }
    if layout.x_relative || layout.y_relative {
        crate::evdev::push_rel(evdev, crate::evdev::REL_X, x.clamp(-32768, 32767));
        crate::evdev::push_rel(evdev, crate::evdev::REL_Y, y.clamp(-32768, 32767));
    } else {
        let ax = abs_to_evdev(x, layout.x_log_min, layout.x_log_max);
        let ay = abs_to_evdev(y, layout.y_log_min, layout.y_log_max);
        crate::evdev::push_abs(evdev, crate::evdev::ABS_X, ax);
        crate::evdev::push_abs(evdev, crate::evdev::ABS_Y, ay);
    }
    crate::evdev::push_syn(evdev);

    if layout.x_relative || layout.y_relative {
        // HID Y grows down; FerrumOS EV_MOUSE dy is positive up.
        input::push_event(InputEvent::mouse(
            x.clamp(-32768, 32767) as i16,
            (-y).clamp(-32768, 32767) as i16,
            buttons,
        ));
    } else {
        let (w, h) = framebuffer_extent();
        let px = abs_to_pixels(x, layout.x_log_min, layout.x_log_max, w);
        let py = abs_to_pixels(y, layout.y_log_min, layout.y_log_max, h);
        input::push_event(InputEvent::mouse_abs(px, py, buttons));
    }
    state.prev[0] = buttons;
}

/// Normalise an absolute HID value to the 0..32767 range evdev reports.
fn abs_to_evdev(value: i32, min: i32, max: i32) -> i32 {
    let span = (max as i64 - min as i64).max(1);
    let rel = (value as i64 - min as i64).clamp(0, span);
    (rel * 32767 / span) as i32
}

/// Decode the 8-byte boot keyboard report.  Emits press/release events and
/// mirrors pressed printable/control characters into the shell byte queue.
pub fn keyboard_report(state: &mut HidState, report: &[u8], evdev: u8) {
    if report.len() < 8 {
        return;
    }
    let mods = report[0];
    let shift = mods & 0x22 != 0;
    let ctrl = mods & 0x11 != 0;

    let mut present = [0u8; 6];
    let mut n = 0usize;
    for i in 2..8 {
        let u = report[i];
        if u == 0 || u == 1 {
            continue;
        }
        present[n] = u;
        n += 1;
    }

    // Modifier state changes (edges in report[0]).
    const MOD_KEYS: [u16; 8] = [29, 42, 56, 125, 97, 54, 100, 126];
    let old_mods = if state.have_prev { state.prev[0] } else { 0 };
    for bit in 0..8u8 {
        if (mods ^ old_mods) & (1 << bit) != 0 {
            crate::evdev::push_key(
                evdev,
                MOD_KEYS[bit as usize],
                if mods & (1 << bit) != 0 { 1 } else { 0 },
            );
        }
    }

    // Releases first: any usage in the previous report that is gone now.
    if state.have_prev {
        for i in 2..8 {
            let old = state.prev[i];
            if old == 0 || old == 1 || present[..n].contains(&old) {
                continue;
            }
            let (code, _) = usage_char(old, shift);
            input::push_event(InputEvent::key(code, 0, false));
            crate::evdev::push_key(evdev, crate::evdev::hid_keycode(old), 0);
        }
    }

    for &u in &present[..n] {
        if state.have_prev && state.prev[2..8].contains(&u) {
            continue;
        }
        let (mut code, mut ch) = usage_char(u, shift);
        if ctrl && ch.is_ascii_alphabetic() {
            ch = ch.to_ascii_lowercase() & 0x1f;
            code = ch;
        }
        input::push_event(InputEvent::key(code, 0, true));
        crate::evdev::push_key(evdev, crate::evdev::hid_keycode(u), 1);
        if ch != 0 && !crate::sched::gui_active() {
            input::push(ch);
        }
    }
    crate::evdev::push_syn(evdev);

    state.prev.copy_from_slice(&report[..8]);
    state.have_prev = true;
}

/// Decode the boot mouse report (buttons, dx, dy[, wheel]).
pub fn boot_mouse_report(state: &mut HidState, report: &[u8], evdev: u8) {
    if report.len() < 3 {
        return;
    }
    let buttons = report[0] & 0x07;
    let old_buttons = state.prev[0] & 0x07;
    let dx = report[1] as i8 as i16;
    let dy = report[2] as i8 as i16;
    // HID Y grows down; FerrumOS EV_MOUSE dy is positive up.  Linux evdev
    // REL_Y also grows down, so it gets `dy` unchanged.
    input::push_event(InputEvent::mouse(dx, -dy, buttons));
    crate::evdev::push_rel(evdev, crate::evdev::REL_X, dx as i32);
    crate::evdev::push_rel(evdev, crate::evdev::REL_Y, dy as i32);
    for bit in 0..3u8 {
        if (buttons ^ old_buttons) & (1 << bit) != 0 {
            crate::evdev::push_key(
                evdev,
                crate::evdev::hid_button(bit),
                if buttons & (1 << bit) != 0 { 1 } else { 0 },
            );
        }
    }
    crate::evdev::push_syn(evdev);
    state.prev[0] = buttons;
}

/// Translate a HID keyboard usage ID to (FerrumOS event code, ASCII).
fn usage_char(usage: u8, shift: bool) -> (u8, u8) {
    let (base, shifted): (u8, u8) = match usage {
        0x04 => (b'a', b'A'),
        0x05 => (b'b', b'B'),
        0x06 => (b'c', b'C'),
        0x07 => (b'd', b'D'),
        0x08 => (b'e', b'E'),
        0x09 => (b'f', b'F'),
        0x0A => (b'g', b'G'),
        0x0B => (b'h', b'H'),
        0x0C => (b'i', b'I'),
        0x0D => (b'j', b'J'),
        0x0E => (b'k', b'K'),
        0x0F => (b'l', b'L'),
        0x10 => (b'm', b'M'),
        0x11 => (b'n', b'N'),
        0x12 => (b'o', b'O'),
        0x13 => (b'p', b'P'),
        0x14 => (b'q', b'Q'),
        0x15 => (b'r', b'R'),
        0x16 => (b's', b'S'),
        0x17 => (b't', b'T'),
        0x18 => (b'u', b'U'),
        0x19 => (b'v', b'V'),
        0x1A => (b'w', b'W'),
        0x1B => (b'x', b'X'),
        0x1C => (b'y', b'Y'),
        0x1D => (b'z', b'Z'),
        0x1E => (b'1', b'!'),
        0x1F => (b'2', b'@'),
        0x20 => (b'3', b'#'),
        0x21 => (b'4', b'$'),
        0x22 => (b'5', b'%'),
        0x23 => (b'6', b'^'),
        0x24 => (b'7', b'&'),
        0x25 => (b'8', b'*'),
        0x26 => (b'9', b'('),
        0x27 => (b'0', b')'),
        0x28 => (b'\n', b'\n'),
        0x29 => (0x1b, 0x1b),
        0x2A => (0x7f, 0x7f),
        0x2B => (b'\t', b'\t'),
        0x2C => (b' ', b' '),
        0x2D => (b'-', b'_'),
        0x2E => (b'=', b'+'),
        0x2F => (b'[', b'{'),
        0x30 => (b']', b'}'),
        0x31 => (b'\\', b'|'),
        0x32 => (b'#', b'~'),
        0x33 => (b';', b':'),
        0x34 => (b'\'', b'"'),
        0x35 => (b'`', b'~'),
        0x36 => (b',', b'<'),
        0x37 => (b'.', b'>'),
        0x38 => (b'/', b'?'),
        0x39 => (0, 0), // Caps Lock: state tracked by the host, no ASCII
        0x64 => (b'\\', b'|'),
        _ => (0, 0),
    };
    let ch = if shift { shifted } else { base };
    let code = match ch {
        b'\n' => 0x0d,
        0x7f => 0x08,
        other => other,
    };
    (code, ch)
}
