//! Keyboard and serial console input.

use crate::io::{inb, outb};
use crate::sync::IrqSpinLock;

/// Serial/keyboard input ring.
///
/// This was 256 bytes, which is smaller than one legal native path command:
/// `cat /disk/` plus a 255-byte FFS2 name is 260 bytes, so the tail of the
/// line was **silently dropped** and the shell executed a truncated command.
/// The ring is now 1024 bytes (1 KiB of `.bss`), comfortably above the
/// 512-byte `MAX_LINE` the line reader enforces, so an over-long line is
/// refused at the line buffer instead of being mangled by the queue.
const INPUT_SIZE: usize = 1024;

static INPUT_LOCK: IrqSpinLock = IrqSpinLock::new();
static mut BUF: [u8; INPUT_SIZE] = [0; INPUT_SIZE];
static mut HEAD: usize = 0;
static mut TAIL: usize = 0;
static mut COUNT: usize = 0;

pub const KEY_UP: u8 = 0x80;
pub const KEY_DOWN: u8 = 0x81;
pub const KEY_LEFT: u8 = 0x82;
pub const KEY_RIGHT: u8 = 0x83;

pub fn clear_chars() {
    let _g = INPUT_LOCK.lock();
    unsafe {
        HEAD = 0;
        TAIL = 0;
        COUNT = 0;
    }
}

pub fn push(byte: u8) {
    let _g = INPUT_LOCK.lock();
    unsafe {
        if COUNT < INPUT_SIZE {
            BUF[HEAD] = byte;
            HEAD = (HEAD + 1) % INPUT_SIZE;
            COUNT += 1;
        }
    }
    crate::sched::wake_input_waiters();
}

/// Queue a key for the text console only when no GUI owns the display.
///
/// The compositor receives the same PS/2 make/break through evdev; without
/// this gate every desktop keypress was also typed into the hidden shell line
/// and the next shell command was prefixed with the stray character.  Serial
/// input stays ungated so the harness and a serial login remain usable while
/// a GUI session runs.
fn push_console(byte: u8) {
    if !crate::sched::gui_active() {
        push(byte);
    }
}

pub fn try_pop() -> Option<u8> {
    let _g = INPUT_LOCK.lock();
    unsafe {
        if COUNT == 0 {
            return None;
        }
        let b = BUF[TAIL];
        TAIL = (TAIL + 1) % INPUT_SIZE;
        COUNT -= 1;
        Some(b)
    }
}

pub fn has_data() -> bool {
    let _g = INPUT_LOCK.lock();
    unsafe { COUNT != 0 }
}

pub fn read_char() -> u8 {
    if let Some(b) = try_pop() {
        return b;
    }
    crate::sched::wait_input()
}

pub fn init() {
    // Serial RX interrupt enabled by serial_input init.
    crate::idt::enable_irq(1);
    unsafe {
        outb(0x64, 0xAE); // enable keyboard interface
        // Flush the controller output buffer.
        for _ in 0..64 {
            let status = inb(0x64);
            if status & 1 == 0 {
                break;
            }
            let _ = inb(0x60);
        }
    }
}

static mut SHIFT: bool = false;
static mut CTRL: bool = false;
static mut ALT: bool = false;
static mut CAPS: bool = false;
static mut EXTENDED: bool = false;

const UNKNOWN: u8 = 0;
const KEYMAP: [u8; 128] = [
    UNKNOWN, 0x1b, b'1', b'2', b'3', b'4', b'5', b'6', b'7', b'8', b'9', b'0', b'-', b'=', 0x08, b'\t',
    b'q', b'w', b'e', b'r', b't', b'y', b'u', b'i', b'o', b'p', b'[', b']', b'\n', 0x00, b'a', b's',
    b'd', b'f', b'g', b'h', b'j', b'k', b'l', b';', b'\'', b'`', 0x00, b'\\', b'z', b'x', b'c', b'v',
    b'b', b'n', b'm', b',', b'.', b'/', 0x00, b'*', 0x00, b' ', 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

const KEYMAP_SHIFT: [u8; 128] = [
    UNKNOWN, 0x1b, b'!', b'@', b'#', b'$', b'%', b'^', b'&', b'*', b'(', b')', b'_', b'+', 0x08, b'\t',
    b'Q', b'W', b'E', b'R', b'T', b'Y', b'U', b'I', b'O', b'P', b'{', b'}', b'\n', 0x00, b'A', b'S',
    b'D', b'F', b'G', b'H', b'J', b'K', b'L', b':', b'"', b'~', 0x00, b'|', b'Z', b'X', b'C', b'V',
    b'B', b'N', b'M', b'<', b'>', b'?', 0x00, b'*', 0x00, b' ', 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

pub fn on_irq() {
    let status = unsafe { inb(0x64) };
    // Bit 5 identifies auxiliary (mouse) data.  Never consume it here: doing
    // so steals a byte from the PS/2 mouse packet and desyncs its state
    // machine, which makes the pointer freeze or jump.
    if status & 1 == 0 || status & 0x20 != 0 {
        return;
    }
    let scancode = unsafe { inb(0x60) };
    handle_scancode(scancode);
}

fn handle_scancode(code: u8) {
    unsafe {
        if code == 0xE0 {
            EXTENDED = true;
            return;
        }
        let released = code & 0x80 != 0;
        let make = code & 0x7f;
        // An evdev consumer (the Wayland/Xwayland compositor) owns the
        // physical keyboard.  Keep feeding its ring, but do not also type
        // into the serial shell's console queue.
        let console = !crate::evdev::console_owned();
        let mut event_code = 0u8;
        if EXTENDED {
            EXTENDED = false;
            let key = crate::evdev::ps2_keycode(0xe000 | make as u16);
            if key != 0 {
                crate::evdev::push_key(
                    crate::evdev::DEV_PS2_KEYBOARD,
                    key,
                    if released { 0 } else { 1 },
                );
                crate::evdev::push_syn(crate::evdev::DEV_PS2_KEYBOARD);
            }
            if !console {
                return;
            }
            if !released {
                match make {
                    0x48 => {
                        event_code = KEY_UP;
                        push_console(KEY_UP)
                    }
                    0x50 => {
                        event_code = KEY_DOWN;
                        push_console(KEY_DOWN)
                    }
                    0x4B => {
                        event_code = KEY_LEFT;
                        push_console(KEY_LEFT)
                    }
                    0x4D => {
                        event_code = KEY_RIGHT;
                        push_console(KEY_RIGHT)
                    }
                    0x53 => {
                        event_code = 0x7f;
                        push_console(0x7f)
                    }
                    _ => {}
                }
            }
            crate::input::push_event(crate::input::InputEvent::key(event_code, make, !released));
            return;
        }
        // Linux evdev sees every PS/2 make/break, including modifiers and keys
        // that have no ASCII mapping.  The GUI queue above remains unchanged.
        let key = crate::evdev::ps2_keycode(make as u16);
        if key != 0 {
            crate::evdev::push_key(
                crate::evdev::DEV_PS2_KEYBOARD,
                key,
                if released { 0 } else { 1 },
            );
            crate::evdev::push_syn(crate::evdev::DEV_PS2_KEYBOARD);
        }
        if !console {
            return;
        }
        match make {
            0x2A | 0x36 => {
                SHIFT = !released;
                crate::input::push_event(crate::input::InputEvent::key(0, make, !released));
                return;
            }
            0x1D => {
                CTRL = !released;
                crate::input::push_event(crate::input::InputEvent::key(0, make, !released));
                return;
            }
            0x38 => {
                ALT = !released;
                crate::input::push_event(crate::input::InputEvent::key(0, make, !released));
                return;
            }
            0x3A => {
                if !released {
                    CAPS = !CAPS;
                }
                crate::input::push_event(crate::input::InputEvent::key(0, make, !released));
                return;
            }
            _ => {}
        }
        if released || make as usize >= KEYMAP.len() {
            crate::input::push_event(crate::input::InputEvent::key(0, make, !released));
            return;
        }
        let mut ch = if SHIFT ^ CAPS {
            KEYMAP_SHIFT[make as usize]
        } else {
            KEYMAP[make as usize]
        };
        if ch == 0 {
            return;
        }
        if CTRL {
            match ch {
                b'c' | b'C' => {
                    push_console(0x03);
                    return;
                }
                b'l' | b'L' => {
                    push_console(0x0c);
                    return;
                }
                _ => {}
            }
            if ch.is_ascii_alphabetic() {
                ch = (ch.to_ascii_lowercase() as u8) & 0x1f;
            }
        }
        let _ = ALT;
        let event_code = match ch {
            b'\n' => 0x0d,
            0x7f => 0x08,
            other => other,
        };
        crate::input::push_event(crate::input::InputEvent::key(event_code, make, !released));
        push_console(ch);
    }
}
