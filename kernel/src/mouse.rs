//! PS/2 auxiliary device (mouse / touchpad in PS/2 mode).

use crate::io::{inb, outb};
use crate::sync::IrqSpinLock;

static MOUSE_LOCK: IrqSpinLock = IrqSpinLock::new();
static mut PACKET: [u8; 3] = [0; 3];
static mut PACKET_IDX: usize = 0;
static mut LAST_BUTTONS: u8 = 0;

unsafe fn wait_write() {
    for _ in 0..100_000 {
        if inb(0x64) & 2 == 0 {
            return;
        }
    }
}

unsafe fn wait_read() {
    for _ in 0..100_000 {
        if inb(0x64) & 1 != 0 {
            return;
        }
    }
}

unsafe fn aux_write(cmd: u8) {
    wait_write();
    outb(0x64, 0xD4);
    wait_write();
    outb(0x60, cmd);
}

unsafe fn aux_read_ack() {
    wait_read();
    let _ = inb(0x60);
}

pub fn init() {
    let _g = MOUSE_LOCK.lock();
    unsafe {
        // Enable the auxiliary port.
        wait_write();
        outb(0x64, 0xA8);
        // Read the controller configuration byte.
        wait_write();
        outb(0x64, 0x20);
        wait_read();
        let mut cfg = inb(0x60);
        cfg |= 0x02; // IRQ12
        cfg &= !0x20; // enable auxiliary clock
        wait_write();
        outb(0x64, 0x60);
        wait_write();
        outb(0x60, cfg);
        // Defaults + enable data reporting.
        aux_write(0xF6);
        aux_read_ack();
        aux_write(0xF4);
        aux_read_ack();
        PACKET_IDX = 0;
    }
    crate::idt::enable_irq(12);
}

pub fn on_irq() {
    let status = unsafe { inb(0x64) };
    // Only consume auxiliary data.  A shared/spurious IRQ12 while a keyboard
    // byte sits in the 8042 output buffer must not enter the mouse packet
    // state machine.
    if status & 1 == 0 || status & 0x20 == 0 {
        return;
    }
    let byte = unsafe { inb(0x60) };
    unsafe {
        match PACKET_IDX {
            0 => {
                if byte & 0x08 == 0 {
                    return; // out of sync
                }
                PACKET[0] = byte;
                PACKET_IDX = 1;
            }
            1 => {
                PACKET[1] = byte;
                PACKET_IDX = 2;
            }
            _ => {
                PACKET[2] = byte;
                PACKET_IDX = 0;
                let flags = PACKET[0];
                if flags & 0xC0 != 0 {
                    return; // overflow
                }
                let dx = PACKET[1] as i8 as i16;
                let dy = PACKET[2] as i8 as i16;
                let buttons = flags & 0x07;
                // Button releases are zero-motion/zero-button packets; never
                // drop them or the GUI will think the button is still held.
                if dx != 0 || dy != 0 || buttons != LAST_BUTTONS {
                    crate::input::push_event(crate::input::InputEvent::mouse(dx, dy, buttons));
                    // Linux evdev: relative X/Y use screen convention (Y grows
                    // down), unlike FerrumOS's GUI dy which grows up.
                    if dx != 0 {
                        crate::evdev::push_rel(crate::evdev::DEV_PS2_MOUSE, crate::evdev::REL_X, dx as i32);
                    }
                    if dy != 0 {
                        crate::evdev::push_rel(crate::evdev::DEV_PS2_MOUSE, crate::evdev::REL_Y, -(dy as i32));
                    }
                    let changed = buttons ^ LAST_BUTTONS;
                    for bit in 0..3u8 {
                        if changed & (1 << bit) != 0 {
                            crate::evdev::push_key(
                                crate::evdev::DEV_PS2_MOUSE,
                                crate::evdev::BTN_LEFT + bit as u16,
                                if buttons & (1 << bit) != 0 { 1 } else { 0 },
                            );
                        }
                    }
                    crate::evdev::push_syn(crate::evdev::DEV_PS2_MOUSE);
                    LAST_BUTTONS = buttons;
                }
            }
        }
    }
}
