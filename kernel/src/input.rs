//! Unified console input queue and structured input events for the GUI.

use crate::sync::IrqSpinLock;

#[allow(unused_imports)]
pub use crate::keyboard::{clear_chars, has_data, push, read_char, try_pop, KEY_DOWN, KEY_LEFT, KEY_RIGHT, KEY_UP};

pub const EV_KEY: u8 = 1;
pub const EV_MOUSE: u8 = 2;
pub const EV_MOUSE_ABS: u8 = 3;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct InputEvent {
    pub kind: u8,
    pub code: u8,
    pub scancode: u8,
    pub pressed: u8,
    pub buttons: u8,
    pub _pad: u8,
    pub dx: i16,
    pub dy: i16,
}

impl InputEvent {
    pub const fn key(code: u8, scan: u8, pressed: bool) -> Self {
        InputEvent {
            kind: EV_KEY,
            code,
            scancode: scan,
            pressed: pressed as u8,
            buttons: 0,
            _pad: 0,
            dx: 0,
            dy: 0,
        }
    }

    pub const fn mouse_abs(x: i16, y: i16, buttons: u8) -> Self {
        InputEvent {
            kind: EV_MOUSE_ABS,
            code: 0,
            scancode: 0,
            pressed: 0,
            buttons,
            _pad: 0,
            dx: x,
            dy: y,
        }
    }

    pub const fn mouse(dx: i16, dy: i16, buttons: u8) -> Self {
        InputEvent {
            kind: EV_MOUSE,
            code: 0,
            scancode: 0,
            pressed: 0,
            buttons,
            _pad: 0,
            dx,
            dy,
        }
    }
}

const _: () = assert!(core::mem::size_of::<InputEvent>() == 10);

const EVQ_SIZE: usize = 128;
static EVQ_LOCK: IrqSpinLock = IrqSpinLock::new();
static mut EVQ: [InputEvent; EVQ_SIZE] = [InputEvent {
    kind: 0,
    code: 0,
    scancode: 0,
    pressed: 0,
    buttons: 0,
    _pad: 0,
    dx: 0,
    dy: 0,
}; EVQ_SIZE];
static mut EVQ_HEAD: usize = 0;
static mut EVQ_TAIL: usize = 0;
static mut EVQ_COUNT: usize = 0;

pub fn push_event(ev: InputEvent) {
    let _g = EVQ_LOCK.lock();
    unsafe {
        if EVQ_COUNT < EVQ_SIZE {
            EVQ[EVQ_HEAD] = ev;
            EVQ_HEAD = (EVQ_HEAD + 1) % EVQ_SIZE;
            EVQ_COUNT += 1;
        }
    }
}

pub fn pop_event() -> Option<InputEvent> {
    let _g = EVQ_LOCK.lock();
    unsafe {
        if EVQ_COUNT == 0 {
            return None;
        }
        let ev = EVQ[EVQ_TAIL];
        EVQ_TAIL = (EVQ_TAIL + 1) % EVQ_SIZE;
        EVQ_COUNT -= 1;
        Some(ev)
    }
}

pub fn event_count() -> usize {
    let _g = EVQ_LOCK.lock();
    unsafe { EVQ_COUNT }
}

pub fn clear_events() {
    let _g = EVQ_LOCK.lock();
    unsafe {
        EVQ_HEAD = 0;
        EVQ_TAIL = 0;
        EVQ_COUNT = 0;
    }
}
