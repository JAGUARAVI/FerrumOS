//! Linux evdev character devices over the existing PS/2, virtio and USB HID
//! input sources.
//!
//! This is a deliberately bounded Linux-input compatibility layer, not an
//! input stack: there is no udev, no libinput, no device grab, no hotplug
//! daemon and no DRM/KMS.  Each registered device owns a fixed 64-event ring
//! and a monotonically increasing sequence counter.  An open file description
//! stores the sequence number of its next event, so two independent opens do
//! not steal events from each other; a reader that falls more than 64 events
//! behind skips the overwritten prefix (Linux evdev reports `SYN_DROPPED` in
//! that situation, which this implementation does not yet do).
//!
//! The kernel's own GUI queue (`crate::input`) is untouched: drivers feed both
//! consumers.  Blocking `read` is implemented by the syscall layer, which
//! polls this module with a bounded timeout.

use crate::heap;
use crate::sync::IrqSpinLock;

pub const EV_SYN: u16 = 0x00;
pub const EV_KEY: u16 = 0x01;
pub const EV_REL: u16 = 0x02;
pub const EV_ABS: u16 = 0x03;

pub const SYN_REPORT: u16 = 0;
pub const SYN_DROPPED: u16 = 3;

pub const REL_X: u16 = 0x00;
pub const REL_Y: u16 = 0x01;

pub const ABS_X: u16 = 0x00;
pub const ABS_Y: u16 = 0x01;

pub const BTN_LEFT: u16 = 0x110;
pub const BTN_RIGHT: u16 = 0x111;
pub const BTN_MIDDLE: u16 = 0x112;

pub const BUS_PCI: u16 = 0x01;
pub const BUS_USB: u16 = 0x03;
pub const BUS_VIRTIO: u16 = 0x06;
pub const BUS_I8042: u16 = 0x11;

/// Event device numbers exposed as `/dev/input/eventN`.
pub const DEV_PS2_KEYBOARD: u8 = 0;
pub const DEV_PS2_MOUSE: u8 = 1;
pub const DEV_VIRTIO_TABLET: u8 = 2;
pub const DEV_USB_KEYBOARD: u8 = 3;
pub const DEV_USB_POINTER: u8 = 4;
pub const DEV_USB_TABLET: u8 = 5;
pub const MAX_DEVICES: usize = 6;

/// One Linux `struct input_event` (24 bytes on x86_64).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Event {
    pub sec: i64,
    pub usec: i64,
    pub type_: u16,
    pub code: u16,
    pub value: i32,
}

const _: () = assert!(core::mem::size_of::<Event>() == 24);

pub const EVENT_BYTES: usize = core::mem::size_of::<Event>();
const RING_CAP: usize = 64;
const KEY_WORDS: usize = 12; // keycodes 0..767

struct Device {
    name: &'static str,
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
    keys: [u64; KEY_WORDS],
    rel: u64,
    abs: u64,
    abs_x: i32,
    abs_y: i32,
    ring: *mut Event,
    head: usize,
    total: u64,
}

impl Device {
    const fn empty(name: &'static str, bustype: u16, vendor: u16, product: u16) -> Self {
        Device {
            name,
            bustype,
            vendor,
            product,
            version: 0x0100,
            keys: [0; KEY_WORDS],
            rel: 0,
            abs: 0,
            abs_x: 0,
            abs_y: 0,
            ring: core::ptr::null_mut(),
            head: 0,
            total: 0,
        }
    }
}

static EV_LOCK: IrqSpinLock = IrqSpinLock::new();
static mut DEVICES: [Device; MAX_DEVICES] = [
    Device::empty("FerrumOS PS/2 Keyboard", BUS_I8042, 0x0001, 0x0001),
    Device::empty("FerrumOS PS/2 Mouse", BUS_I8042, 0x0002, 0x0001),
    Device::empty("QEMU Virtio Tablet", BUS_VIRTIO, 0x0628, 0x0001),
    Device::empty("FerrumOS USB HID Keyboard", BUS_USB, 0x0628, 0x0003),
    Device::empty("FerrumOS USB HID Pointer", BUS_USB, 0x0628, 0x0004),
    Device::empty("FerrumOS USB HID Tablet", BUS_USB, 0x0628, 0x0005),
];
static mut INITIALIZED: bool = false;
/// Number of live open file descriptions per device.  A compositor that
/// opens evdev owns the physical keyboard; the console shell must stop
/// consuming the same keys.  This is reference-counted per description, so
/// dup/fork share one count and close releases it once.
static mut CONSUMERS: [u16; MAX_DEVICES] = [0; MAX_DEVICES];

#[inline]
fn set_bit(words: &mut [u64], bit: u16) {
    let i = (bit as usize) / 64;
    if i < words.len() {
        words[i] |= 1u64 << (bit as usize % 64);
    }
}

fn init_device(idx: usize) {
    let d = unsafe { &mut DEVICES[idx] };
    d.ring = heap::kzalloc(RING_CAP * EVENT_BYTES) as *mut Event;
    d.head = 0;
    d.total = 0;
    match idx {
        x if x == DEV_PS2_KEYBOARD as usize || x == DEV_USB_KEYBOARD as usize => {
            // PC keycodes 1..=127 cover the keys the PS/2 and HID decoders
            // actually report.  BTN_* are pointer-only.
            for code in 1..=127u16 {
                set_bit(&mut d.keys, code);
            }
        }
        _ => {
            set_bit(&mut d.keys, BTN_LEFT);
            set_bit(&mut d.keys, BTN_RIGHT);
            set_bit(&mut d.keys, BTN_MIDDLE);
            if idx == DEV_USB_TABLET as usize {
                d.abs |= 1u64 << ABS_X;
                d.abs |= 1u64 << ABS_Y;
            } else {
                d.rel |= 1u64 << REL_X;
                d.rel |= 1u64 << REL_Y;
                if idx == DEV_VIRTIO_TABLET as usize {
                    // The virtio tablet can report ABS; a boot mouse simply
                    // never emits EV_ABS.
                    d.abs |= 1u64 << ABS_X;
                    d.abs |= 1u64 << ABS_Y;
                }
            }
        }
    }
}

/// Allocate the event rings.  Called once from `devfs::populate` before the
/// `/dev/input` nodes are created; safe to call twice.
pub fn init() {
    let _g = EV_LOCK.lock();
    unsafe {
        if INITIALIZED {
            return;
        }
        for i in 0..MAX_DEVICES {
            init_device(i);
        }
        // The PS/2 controller is present on every machine this kernel boots
        // on; USB devices are discovered before the VFS comes up and are
        // queried dynamically below.
        INITIALIZED = true;
    }
}

pub fn ready() -> bool {
    unsafe { INITIALIZED }
}

/// The device is exposed at boot.  USB presence is derived from the xHCI HID
/// enumeration state, so an unplugged keyboard disappears from a *new* open
/// but an already-open node keeps returning EAGAIN.
pub fn present(idx: u8) -> bool {
    if idx as usize >= MAX_DEVICES {
        return false;
    }
    match idx {
        DEV_PS2_KEYBOARD | DEV_PS2_MOUSE => unsafe { INITIALIZED },
        DEV_VIRTIO_TABLET => crate::virtio_input::present(),
        DEV_USB_KEYBOARD => crate::usb::hid_present(crate::usb_hid::HID_KEYBOARD),
        DEV_USB_POINTER => crate::usb::hid_present(crate::usb_hid::HID_MOUSE),
        DEV_USB_TABLET => crate::usb::hid_present(crate::usb_hid::HID_TABLET),
        _ => false,
    }
}

pub fn name(idx: u8) -> Option<&'static str> {
    let d = unsafe { DEVICES.get(idx as usize)? };
    Some(d.name)
}

pub fn id_info(idx: u8) -> Option<(u16, u16, u16, u16)> {
    let d = unsafe { DEVICES.get(idx as usize)? };
    Some((d.bustype, d.vendor, d.product, d.version))
}

pub fn key_bitmap(idx: u8) -> &'static [u64] {
    unsafe {
        if let Some(d) = DEVICES.get(idx as usize) {
            &d.keys
        } else {
            &[0; KEY_WORDS]
        }
    }
}

pub fn rel_bitmap(idx: u8) -> u64 {
    unsafe { DEVICES.get(idx as usize).map(|d| d.rel).unwrap_or(0) }
}

pub fn abs_bitmap(idx: u8) -> u64 {
    unsafe { DEVICES.get(idx as usize).map(|d| d.abs).unwrap_or(0) }
}

pub fn event_bitmap(idx: u8) -> u64 {
    if idx as usize >= MAX_DEVICES {
        return 0;
    }
    let mut m = 1u64 << EV_SYN;
    m |= 1u64 << EV_KEY;
    let d = unsafe { &DEVICES[idx as usize] };
    if d.rel != 0 {
        m |= 1u64 << EV_REL;
    }
    if d.abs != 0 {
        m |= 1u64 << EV_ABS;
    }
    m
}

pub fn abs_info(idx: u8, axis: u16) -> Option<(i32, i32, i32, i32, i32, i32)> {
    let _g = EV_LOCK.lock();
    let d = unsafe { DEVICES.get(idx as usize)? };
    if axis > 63 || d.abs & (1u64 << axis) == 0 {
        return None;
    }
    // QEMU virtio-tablet and usb-tablet both report 0..32767.
    let value = match axis {
        ABS_X => d.abs_x,
        ABS_Y => d.abs_y,
        _ => 0,
    };
    Some((value, 0, 32767, 0, 0, 0))
}

#[inline]
fn now_parts() -> (i64, i64) {
    let ms = crate::rtc::unix_ms();
    ((ms / 1000) as i64, ((ms % 1000) * 1000) as i64)
}

/// Append one event.  Safe from IRQ and PIT context; if `init` has not run the
/// event is dropped rather than touching a null ring.
fn push(idx: u8, type_: u16, code: u16, value: i32) {
    if idx as usize >= MAX_DEVICES {
        return;
    }
    let _g = EV_LOCK.lock();
    unsafe {
        let d = &mut DEVICES[idx as usize];
        if d.ring.is_null() {
            return;
        }
        let (sec, usec) = now_parts();
        let ev = Event {
            sec,
            usec,
            type_,
            code,
            value,
        };
        core::ptr::write(d.ring.add(d.head), ev);
        d.head = (d.head + 1) % RING_CAP;
        d.total = d.total.wrapping_add(1);
        if type_ == EV_ABS {
            match code {
                ABS_X => d.abs_x = value,
                ABS_Y => d.abs_y = value,
                _ => {}
            }
        }
    }
}

#[inline]
pub fn push_key(idx: u8, code: u16, value: i32) {
    if code != 0 {
        push(idx, EV_KEY, code, value);
    }
}

#[inline]
pub fn push_rel(idx: u8, code: u16, value: i32) {
    if value != 0 {
        push(idx, EV_REL, code, value);
    }
}

#[inline]
pub fn push_abs(idx: u8, code: u16, value: i32) {
    push(idx, EV_ABS, code, value);
}

#[inline]
pub fn push_syn(idx: u8) {
    push(idx, EV_SYN, SYN_REPORT, 0);
}

/// Current sequence number; a freshly opened description starts here so it
/// only sees events that arrive after `open`.
pub fn current_seq(idx: u8) -> u64 {
    if idx as usize >= MAX_DEVICES {
        return 0;
    }
    let _g = EV_LOCK.lock();
    unsafe { DEVICES[idx as usize].total }
}

/// Register an evdev open description.  Called by devfs for `/dev/input/eventN`.
pub fn consumer_open(idx: u8) {
    if idx as usize >= MAX_DEVICES {
        return;
    }
    let _g = EV_LOCK.lock();
    unsafe {
        let c = &mut CONSUMERS[idx as usize];
        *c = c.saturating_add(1);
    }
}

/// Drop an evdev open description and, when the last consumer of the
/// keyboard goes away, discard console keystrokes queued while it owned the
/// device so the shell does not replay them at the next prompt.
pub fn consumer_release(idx: u8) {
    if idx as usize >= MAX_DEVICES {
        return;
    }
    let last = {
        let _g = EV_LOCK.lock();
        unsafe {
            let c = &mut CONSUMERS[idx as usize];
            *c = c.saturating_sub(1);
            *c == 0 && !CONSUMERS.iter().any(|&n| n != 0)
        }
    };
    if last {
        crate::input::clear_events();
        crate::keyboard::clear_chars();
    }
}

/// True when any evdev description is open.  The physical keyboard driver
/// then feeds evdev only, leaving serial input to the console shell.
pub fn console_owned() -> bool {
    let _g = EV_LOCK.lock();
    unsafe { CONSUMERS.iter().any(|&c| c != 0) }
}

/// True when the description at `offset` has at least one event available.
pub fn pending(idx: u8, offset: u64) -> bool {
    if idx as usize >= MAX_DEVICES {
        return false;
    }
    let _g = EV_LOCK.lock();
    unsafe {
        let d = &DEVICES[idx as usize];
        d.total > offset
    }
}

/// Copy whole events into `out` and advance `offset`.  Returns the number of
/// bytes written (a multiple of 24).  A description that has fallen behind
/// the 64-event ring skips the overwritten prefix.
pub fn read_events(idx: u8, offset: &mut u64, out: &mut [u8]) -> usize {
    let max = out.len() / EVENT_BYTES;
    if max == 0 || idx as usize >= MAX_DEVICES {
        return 0;
    }
    let _g = EV_LOCK.lock();
    unsafe {
        let d = &DEVICES[idx as usize];
        if d.ring.is_null() {
            return 0;
        }
        let total = d.total;
        if *offset > total {
            *offset = total;
        }
        // Ring retention window: [total - RING_CAP, total).
        if total.saturating_sub(*offset) > RING_CAP as u64 {
            *offset = total - RING_CAP as u64;
        }
        let avail = (total - *offset) as usize;
        let n = avail.min(max);
        for i in 0..n {
            let seq = *offset + i as u64;
            let ring_idx = ((d.head as u64 + RING_CAP as u64 - (total - seq)) % RING_CAP as u64)
                as usize;
            let ev = core::ptr::read(d.ring.add(ring_idx));
            let dst = &mut out[i * EVENT_BYTES..(i + 1) * EVENT_BYTES];
            dst[0..8].copy_from_slice(&ev.sec.to_le_bytes());
            dst[8..16].copy_from_slice(&ev.usec.to_le_bytes());
            dst[16..18].copy_from_slice(&ev.type_.to_le_bytes());
            dst[18..20].copy_from_slice(&ev.code.to_le_bytes());
            dst[20..24].copy_from_slice(&ev.value.to_le_bytes());
        }
        *offset += n as u64;
        n * EVENT_BYTES
    }
}

/// Pending bytes for `FIONREAD`: whole events left for this description.
pub fn pending_bytes(idx: u8, offset: u64) -> usize {
    if idx as usize >= MAX_DEVICES {
        return 0;
    }
    let _g = EV_LOCK.lock();
    unsafe {
        let d = &DEVICES[idx as usize];
        let total = d.total;
        total.saturating_sub(offset).min(RING_CAP as u64) as usize * EVENT_BYTES
    }
}

// ---------------------------------------------------------------------------
// Scancode / HID usage translation
// ---------------------------------------------------------------------------

/// PS/2 set-1 make code (0x00..0x7f, extended keys passed as `0xE0xx`) to a
/// Linux keycode.  0 means "unknown / modifier handled separately".
pub fn ps2_keycode(code: u16) -> u16 {
    // Extended (E0-prefixed) keys.
    if code & 0xff00 == 0xe000 {
        return match (code & 0xff) as u8 {
            0x1c => 96,  // KEY_KPENTER
            0x1d => 97,  // KEY_RIGHTCTRL
            0x35 => 98,  // KEY_KPSLASH
            0x38 => 100, // KEY_RIGHTALT
            0x47 => 102, // KEY_HOME
            0x48 => 103, // KEY_UP
            0x49 => 104, // KEY_PAGEUP
            0x4b => 105, // KEY_LEFT
            0x4d => 106, // KEY_RIGHT
            0x4f => 107, // KEY_END
            0x50 => 108, // KEY_DOWN
            0x51 => 109, // KEY_PAGEDOWN
            0x52 => 110, // KEY_INSERT
            0x53 => 111, // KEY_DELETE
            0x5b => 125, // KEY_LEFTMETA
            0x5c => 126, // KEY_RIGHTMETA
            0x5d => 127, // KEY_COMPOSE
            _ => 0,
        };
    }
    let make = (code & 0xff) as u8;
    match make {
        0x01 => 1,   // ESC
        0x02..=0x0b => 2 + (make - 0x02) as u16,
        0x0c => 12,  // MINUS
        0x0d => 13,  // EQUAL
        0x0e => 14,  // BACKSPACE
        0x0f => 15,  // TAB
        0x10..=0x19 => 16 + (make - 0x10) as u16,
        0x1a => 26,  // LEFTBRACE
        0x1b => 27,  // RIGHTBRACE
        0x1c => 28,  // ENTER
        0x1d => 29,  // LEFTCTRL
        0x1e..=0x26 => 30 + (make - 0x1e) as u16,
        0x27 => 39,  // SEMICOLON
        0x28 => 40,  // APOSTROPHE
        0x29 => 41,  // GRAVE
        0x2a => 42,  // LEFTSHIFT
        0x2b => 43,  // BACKSLASH
        0x2c..=0x32 => 44 + (make - 0x2c) as u16,
        0x33 => 51,  // COMMA
        0x34 => 52,  // DOT
        0x35 => 53,  // SLASH
        0x36 => 54,  // RIGHTSHIFT
        0x37 => 55,  // KPASTERISK
        0x38 => 56,  // LEFTALT
        0x39 => 57,  // SPACE
        0x3a => 58,  // CAPSLOCK
        0x3b..=0x44 => 59 + (make - 0x3b) as u16,
        0x45 => 69,  // NUMLOCK
        0x46 => 70,  // SCROLLLOCK
        0x47 => 71,  // KP7
        0x48 => 72,  // KP8
        0x49 => 73,  // KP9
        0x4a => 74,  // KPMINUS
        0x4b => 75,  // KP4
        0x4c => 76,  // KP5
        0x4d => 77,  // KP6
        0x4e => 78,  // KPPLUS
        0x4f => 79,  // KP1
        0x50 => 80,  // KP2
        0x51 => 81,  // KP3
        0x52 => 82,  // KP0
        0x53 => 83,  // KPDOT
        0x57 => 87,  // F11
        0x58 => 88,  // F12
        _ => 0,
    }
}

/// HID keyboard usage ID to Linux keycode.  Covers boot keyboards and the
/// navigation/modifier/keypad ranges QEMU reports.  The letter order is *not*
/// the Linux keycode order, so it needs an explicit table.
pub fn hid_keycode(usage: u8) -> u16 {
    match usage {
        0x04 => 30, // A
        0x05 => 48, // B
        0x06 => 46, // C
        0x07 => 32, // D
        0x08 => 18, // E
        0x09 => 33, // F
        0x0a => 34, // G
        0x0b => 35, // H
        0x0c => 23, // I
        0x0d => 36, // J
        0x0e => 37, // K
        0x0f => 38, // L
        0x10 => 50, // M
        0x11 => 49, // N
        0x12 => 24, // O
        0x13 => 25, // P
        0x14 => 16, // Q
        0x15 => 19, // R
        0x16 => 31, // S
        0x17 => 20, // T
        0x18 => 22, // U
        0x19 => 47, // V
        0x1a => 17, // W
        0x1b => 45, // X
        0x1c => 21, // Y
        0x1d => 44, // Z
        0x1e..=0x27 => 2 + (usage - 0x1e) as u16,
        0x28 => 28,  // Enter
        0x29 => 1,   // Escape
        0x2a => 14,  // Backspace
        0x2b => 15,  // Tab
        0x2c => 57,  // Space
        0x2d => 12,  // -
        0x2e => 13,  // =
        0x2f => 26,  // [
        0x30 => 27,  // ]
        0x31 => 43,  // backslash
        0x32 => 43,  // non-US # (treated as backslash)
        0x33 => 39,  // ;
        0x34 => 40,  // '
        0x35 => 41,  // `
        0x36 => 51,  // ,
        0x37 => 52,  // .
        0x38 => 53,  // /
        0x39 => 58,  // Caps Lock
        0x3a..=0x43 => 59 + (usage - 0x3a) as u16, // F1..F10
        0x44 => 87,  // F11
        0x45 => 88,  // F12
        0x46 => 99,  // PrintScreen
        0x47 => 70,  // ScrollLock
        0x48 => 119, // Pause
        0x49 => 110, // Insert
        0x4a => 102, // Home
        0x4b => 104, // PageUp
        0x4c => 111, // Delete
        0x4d => 107, // End
        0x4e => 109, // PageDown
        0x4f => 106, // Right
        0x50 => 105, // Left
        0x51 => 108, // Down
        0x52 => 103, // Up
        0x53 => 69,  // NumLock
        0x54 => 98,  // KP/
        0x55 => 55,  // KP*
        0x56 => 74,  // KP-
        0x57 => 78,  // KP+
        0x58 => 96,  // KPEnter
        0x59 => 79,  // KP1
        0x5a => 80,  // KP2
        0x5b => 81,  // KP3
        0x5c => 75,  // KP4
        0x5d => 76,  // KP5
        0x5e => 77,  // KP6
        0x5f => 71,  // KP7
        0x60 => 72,  // KP8
        0x61 => 73,  // KP9
        0x62 => 82,  // KP0
        0x63 => 83,  // KP.
        0x64 => 43,  // non-US backslash
        0x65 => 127, // Application
        0xe0 => 29,  // LeftCtrl
        0xe1 => 42,  // LeftShift
        0xe2 => 56,  // LeftAlt
        0xe3 => 125, // LeftMeta
        0xe4 => 97,  // RightCtrl
        0xe5 => 54,  // RightShift
        0xe6 => 100, // RightAlt
        0xe7 => 126, // RightMeta
        _ => 0,
    }
}

/// HID button bit (0=left,1=right,2=middle) to Linux BTN_*.
pub fn hid_button(bit: u8) -> u16 {
    match bit {
        0 => BTN_LEFT,
        1 => BTN_RIGHT,
        _ => BTN_MIDDLE,
    }
}

// ---------------------------------------------------------------------------
// ioctl (`EVIOC*`)
// ---------------------------------------------------------------------------

/// Linux evdev ioctls, shared by the Linux and native ABI device paths.
///
/// The `_IOC` encoding is decoded instead of matching literals, so
/// `EVIOCGBIT(ev, len)` works for every event type and requested length
/// (bounded to 96 bytes).  Return values use Linux errno numbering; the
/// native syscall layer translates them at its boundary.
pub unsafe fn ioctl(dev: u8, cmd: u32, arg: u64, pml4: u64) -> i64 {
    const EVDEV_VERSION: u32 = 0x0001_0001;
    const EFAULT: i64 = -14;
    const EINVAL: i64 = -22;
    const ENODEV: i64 = -19;
    const ENOTTY: i64 = -25;
    let dir = (cmd >> 30) & 0x3;
    let size = ((cmd >> 16) & 0x3fff) as usize;
    let typ = (cmd >> 8) & 0xff;
    let nr = (cmd & 0xff) as u8;
    if dir != 2 || typ != 0x45 {
        return ENOTTY;
    }
    if arg == 0 && size != 0 {
        return EFAULT;
    }
    match nr {
        0x01 => {
            if size < 4 {
                return EINVAL;
            }
            if crate::linux::write_user(pml4, arg, &EVDEV_VERSION.to_le_bytes()).is_err() {
                EFAULT
            } else {
                0
            }
        }
        0x02 => {
            if size < 8 {
                return EINVAL;
            }
            let Some((bustype, vendor, product, version)) = crate::evdev::id_info(dev) else {
                return ENODEV;
            };
            let mut b = [0u8; 8];
            b[0..2].copy_from_slice(&bustype.to_le_bytes());
            b[2..4].copy_from_slice(&vendor.to_le_bytes());
            b[4..6].copy_from_slice(&product.to_le_bytes());
            b[6..8].copy_from_slice(&version.to_le_bytes());
            if crate::linux::write_user(pml4, arg, &b).is_err() {
                EFAULT
            } else {
                0
            }
        }
        0x06 => {
            let Some(name) = crate::evdev::name(dev) else {
                return ENODEV;
            };
            if size == 0 {
                return 0;
            }
            let nb = name.as_bytes();
            let n = nb.len().min(size.saturating_sub(1));
            let mut out = [0u8; 256];
            out[..n].copy_from_slice(&nb[..n]);
            out[n] = 0;
            if crate::linux::write_user(pml4, arg, &out[..n + 1]).is_err() {
                EFAULT
            } else {
                (n + 1) as i64
            }
        }
        0x07 | 0x08 => {
            // EVIOCGPHYS/EVIOCGUNIQ: the kernel has no bus topology strings.
            if size == 0 {
                return 0;
            }
            if crate::linux::write_user(pml4, arg, &[0u8]).is_err() {
                EFAULT
            } else {
                1
            }
        }
        0x09 | 0x18 => {
            // EVIOCGPROP/EVIOCGKEY: zero bitmap of the requested size.
            let n = size.min(96);
            let zeros = [0u8; 96];
            if n != 0 && crate::linux::write_user(pml4, arg, &zeros[..n]).is_err() {
                EFAULT
            } else {
                0
            }
        }
        0x20..=0x3f => {
            let ev = (nr - 0x20) as u16;
            let mut out = [0u8; 96];
            let words = match ev {
                crate::evdev::EV_SYN => {
                    out[..8].copy_from_slice(&crate::evdev::event_bitmap(dev).to_le_bytes());
                    8
                }
                crate::evdev::EV_KEY => {
                    let keys = crate::evdev::key_bitmap(dev);
                    for (i, w) in keys.iter().enumerate() {
                        out[i * 8..i * 8 + 8].copy_from_slice(&w.to_le_bytes());
                    }
                    keys.len() * 8
                }
                crate::evdev::EV_REL => {
                    out[..8].copy_from_slice(&crate::evdev::rel_bitmap(dev).to_le_bytes());
                    8
                }
                crate::evdev::EV_ABS => {
                    out[..8].copy_from_slice(&crate::evdev::abs_bitmap(dev).to_le_bytes());
                    8
                }
                _ => 0,
            };
            let n = size.min(words);
            if n != 0 && crate::linux::write_user(pml4, arg, &out[..n]).is_err() {
                EFAULT
            } else {
                0
            }
        }
        0x40..=0x7f => {
            if size < 24 {
                return EINVAL;
            }
            let axis = (nr - 0x40) as u16;
            let Some((value, min, max, fuzz, flat, res)) = crate::evdev::abs_info(dev, axis)
            else {
                return EINVAL;
            };
            let mut b = [0u8; 24];
            for (i, v) in [value, min, max, fuzz, flat, res].iter().enumerate() {
                b[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
            }
            if crate::linux::write_user(pml4, arg, &b).is_err() {
                EFAULT
            } else {
                0
            }
        }
        _ => ENOTTY,
    }
}
