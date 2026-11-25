//! Bounded evdev reader over the FerrumOS `/dev/input/event*` nodes.
//!
//! The same node ABI is reachable from the Linux-ABI and native-ABI builds;
//! `crate::sys` supplies the open/read/ioctl/close calls for each.
//!
//! `/dev/input/event*` exposes `struct input_event` (24 bytes).  There is no
//! libinput, no udev, no grab, no hotplug and no libxkbcommon: this module
//! classifies the first keyboard and the preferred pointer/tablet node from
//! EVIOCGBIT capabilities and forwards raw evdev key codes.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::ffi::c_int;

pub const EV_SYN: u16 = 0x00;
pub const EV_KEY: u16 = 0x01;
pub const EV_REL: u16 = 0x02;
pub const EV_ABS: u16 = 0x03;
pub const SYN_REPORT: u16 = 0;

pub const REL_X: u16 = 0x00;
pub const REL_Y: u16 = 0x01;
pub const REL_HWHEEL: u16 = 0x06;
pub const REL_WHEEL: u16 = 0x08;
pub const ABS_X: u16 = 0x00;
pub const ABS_Y: u16 = 0x01;
pub const ABS_MT_SLOT: u16 = 0x2f;
pub const ABS_MT_POSITION_X: u16 = 0x35;
pub const ABS_MT_POSITION_Y: u16 = 0x36;
pub const ABS_MT_TRACKING_ID: u16 = 0x39;
pub const BTN_TOUCH: u16 = 0x14a;

pub const BTN_LEFT: u16 = 0x110;
pub const BTN_RIGHT: u16 = 0x111;
pub const BTN_MIDDLE: u16 = 0x112;
pub const BTN_SIDE: u16 = 0x113;
pub const BTN_EXTRA: u16 = 0x114;

pub const KEY_ESC: u16 = 1;
pub const KEY_1: u16 = 2;
pub const KEY_2: u16 = 3;
pub const KEY_3: u16 = 4;
pub const KEY_4: u16 = 5;
pub const KEY_TAB: u16 = 15;
pub const KEY_V: u16 = 47;
pub const KEY_UP: u16 = 103;
pub const KEY_LEFT: u16 = 105;
pub const KEY_RIGHT: u16 = 106;
pub const KEY_DOWN: u16 = 108;
pub const KEY_LEFTSHIFT: u16 = 42;
pub const KEY_RIGHTSHIFT: u16 = 54;
pub const KEY_LEFTCTRL: u16 = 29;
pub const KEY_RIGHTCTRL: u16 = 97;
pub const KEY_LEFTALT: u16 = 56;
pub const KEY_RIGHTALT: u16 = 100;
pub const KEY_LEFTMETA: u16 = 125;
pub const KEY_RIGHTMETA: u16 = 126;

use crate::sys::{O_CLOEXEC, O_RDONLY};
const O_NONBLOCK: c_int = crate::sys::O_NONBLOCK;

const EVIOCGBIT: u64 = 0x8000_4500;
const EVIOCGABS: u64 = 0x8018_4540;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct InputEvent {
    pub sec: i64,
    pub usec: i64,
    pub type_: u16,
    pub code: u16,
    pub value: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct AbsInfo {
    value: i32,
    minimum: i32,
    maximum: i32,
    fuzz: i32,
    flat: i32,
    resolution: i32,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DeviceKind {
    Keyboard,
    AbsolutePointer,
    RelativePointer,
    /// evdev multi-touch node (`ABS_MT_POSITION_X/Y`, `ABS_MT_SLOT`,
    /// `ABS_MT_TRACKING_ID`).  QEMU's `virtio-tablet-pci` is not one; the
    /// compositor only advertises `WL_SEAT_CAPABILITY_TOUCH` when this node
    /// exists, so no touch device is ever invented.
    Touch,
}

pub struct InputDevice {
    pub fd: c_int,
    pub kind: DeviceKind,
    pub path: String,
    abs_x: (i32, i32),
    abs_y: (i32, i32),
}

fn bit_set(bits: &[u64], bit: u16) -> bool {
    let w = (bit / 64) as usize;
    let b = bit % 64;
    bits.get(w).copied().unwrap_or(0) & (1u64 << b) != 0
}

fn read_bits(fd: c_int, ev: u16, out: &mut [u64]) -> bool {
    let len = out.len() * 8;
    let req = EVIOCGBIT | ((len as u64) << 16) | (0x20 + ev as u64);
    crate::sys::ioctl(fd, req, out.as_mut_ptr() as usize).is_ok()
}

fn read_abs(fd: c_int, axis: u16) -> Option<(i32, i32)> {
    let mut a = AbsInfo::default();
    let req = EVIOCGABS | (axis as u64);
    let r = crate::sys::ioctl(fd, req, &mut a as *mut AbsInfo as usize);
    if r.is_err() || a.maximum <= a.minimum {
        None
    } else {
        Some((a.minimum, a.maximum))
    }
}

fn open_node(path: &str) -> Option<InputDevice> {
    let fd = crate::sys::open(path.as_bytes(), O_RDONLY | O_NONBLOCK | O_CLOEXEC).ok()?;
    let mut keys = [0u64; 12];
    let mut rel = [0u64; 1];
    let mut abs = [0u64; 1];
    let has_key = read_bits(fd, EV_KEY, &mut keys);
    let has_rel = read_bits(fd, EV_REL, &mut rel);
    let has_abs = read_bits(fd, EV_ABS, &mut abs);

    let abs_touch = has_abs
        && bit_set(&abs, ABS_MT_POSITION_X)
        && bit_set(&abs, ABS_MT_POSITION_Y);
    let abs_pointer = has_abs
        && bit_set(&abs, ABS_X)
        && bit_set(&abs, ABS_Y)
        && has_key
        && bit_set(&keys, BTN_LEFT);
    let rel_pointer = has_rel
        && bit_set(&rel, REL_X)
        && bit_set(&rel, REL_Y)
        && has_key
        && bit_set(&keys, BTN_LEFT);
    let keyboard = has_key && (bit_set(&keys, 30) || bit_set(&keys, KEY_ESC));


    let kind = if abs_touch && !abs_pointer {
        DeviceKind::Touch
    } else if abs_pointer {
        DeviceKind::AbsolutePointer
    } else if rel_pointer {
        DeviceKind::RelativePointer
    } else if keyboard {
        DeviceKind::Keyboard
    } else {
        crate::sys::close(fd);
        return None;
    };
    let (ax, ay) = if kind == DeviceKind::AbsolutePointer {
        (
            read_abs(fd, ABS_X).unwrap_or((0, 32767)),
            read_abs(fd, ABS_Y).unwrap_or((0, 32767)),
        )
    } else if kind == DeviceKind::Touch {
        (
            read_abs(fd, ABS_MT_POSITION_X).unwrap_or((0, 32767)),
            read_abs(fd, ABS_MT_POSITION_Y).unwrap_or((0, 32767)),
        )
    } else {
        ((0, 0), (0, 0))
    };
    Some(InputDevice {
        fd,
        kind,
        path: path.to_string(),
        abs_x: ax,
        abs_y: ay,
    })
}

/// Open every event node and return the first keyboard, every pointer/tablet
/// and a touch flag.  Absolute pointers (tablets) win over relative mice so
/// QMP absolute input and the natural absolute coordinate space are both
/// available.  A multi-touch node is classified as `Touch` and never as a
/// pointer; `has_touch` is therefore derived only from a real evdev node.
pub fn probe() -> (Vec<InputDevice>, bool, bool, bool) {
    // Keep every pointer/tablet node, not only the preferred one: QEMU may
    // route absolute motion to the tablet while a button press still arrives
    // through the PS/2 mouse node.  Merging them makes focus/click reliable.
    let mut devices = Vec::new();
    let mut keyboard: Option<InputDevice> = None;
    for n in 0..6 {
        let path = format!("/dev/input/event{}", n);
        let Some(d) = open_node(&path) else { continue };
        if d.kind == DeviceKind::Keyboard {
            if keyboard.is_none() {
                keyboard = Some(d);
            } else {
                crate::sys::close(d.fd);
            }
        } else {
            crate::logline!(
                "WAYLAND-INPUT-DEV kind={} path={}",
                match d.kind {
                    DeviceKind::AbsolutePointer => "abs-pointer",
                    DeviceKind::RelativePointer => "rel-pointer",
                    DeviceKind::Keyboard => "keyboard",
                    DeviceKind::Touch => "touch",
                },
                d.path
            );
            devices.push(d);
        }
    }
    if let Some(d) = keyboard {
        crate::logline!("WAYLAND-INPUT-DEV kind=keyboard path={}", d.path);
        devices.push(d);
    }
    let has_keyboard = devices.iter().any(|d| d.kind == DeviceKind::Keyboard);
    let has_pointer = devices
        .iter()
        .any(|d| d.kind == DeviceKind::AbsolutePointer || d.kind == DeviceKind::RelativePointer);
    let has_touch = devices.iter().any(|d| d.kind == DeviceKind::Touch);
    (devices, has_keyboard, has_pointer, has_touch)
}

impl InputDevice {
    /// Map an absolute tablet coordinate to `[0, size)`.
    pub fn map_abs(&self, raw_x: i32, raw_y: i32, width: i32, height: i32) -> (i32, i32) {
        let sx = if self.abs_x.1 > self.abs_x.0 {
            ((raw_x - self.abs_x.0) as i64 * (width as i64 - 1)
                / (self.abs_x.1 - self.abs_x.0) as i64) as i32
        } else {
            raw_x
        };
        let sy = if self.abs_y.1 > self.abs_y.0 {
            ((raw_y - self.abs_y.0) as i64 * (height as i64 - 1)
                / (self.abs_y.1 - self.abs_y.0) as i64) as i32
        } else {
            raw_y
        };
        (sx.clamp(0, width - 1), sy.clamp(0, height - 1))
    }

    /// Read up to `max` whole events.  Returns 0 on EAGAIN/EOF.
    pub fn read_events(&self, out: &mut [InputEvent], max: usize) -> usize {
        let want = max.min(out.len());
        if want == 0 {
            return 0;
        }
        let bytes = want * core::mem::size_of::<InputEvent>();
        let slice = unsafe {
            core::slice::from_raw_parts_mut(out.as_mut_ptr() as *mut u8, bytes)
        };
        match crate::sys::read(self.fd, slice) {
            Ok(n) => n / core::mem::size_of::<InputEvent>(),
            Err(_) => 0,
        }
    }
}

impl Drop for InputDevice {
    fn drop(&mut self) {
        crate::sys::close(self.fd);
    }
}
