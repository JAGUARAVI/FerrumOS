//! COM1 RX interrupt: a second input channel used headlessly by the test
//! harness.

use crate::io::{inb, outb};

static mut PRESENT: bool = false;

/// Heuristic COM1 presence: a missing 16550 reads 0xFF from the line-status
/// register on x86.  Used to decide whether ISA IRQ4 is worth routing.
pub fn present() -> bool {
    unsafe { PRESENT }
}

pub fn init() {
    unsafe {
        PRESENT = inb(0x3fd) != 0xff;
        // Enable "received data available" interrupt.
        outb(0x3f9, 0x01);
    }
    crate::idt::enable_irq(4);
}

/// Polled fallback: some firmware leaves the UART's interrupt line latched.
pub fn poll() {
    for _ in 0..128 {
        let lsr = unsafe { inb(0x3fd) };
        if lsr & 1 == 0 {
            break;
        }
        let b = unsafe { inb(0x3f8) };
        let b = match b {
            b'\r' => b'\n',
            0x7f => 0x08,
            other => other,
        };
        crate::keyboard::push(b);
        // A serial terminal is also a GUI keyboard: synthesize an input event
        // so the framebuffer desktop/browser work headlessly without HMP sendkey.
        let code = match b {
            b'\n' => 0x0d,
            0x7f => 0x08,
            other => other,
        };
        crate::input::push_event(crate::input::InputEvent::key(code, 0, true));
    }
}

pub fn on_irq() {
    // Drain the UART FIFO.
    for _ in 0..64 {
        let iir = unsafe { inb(0x3fa) };
        if iir & 1 != 0 {
            break;
        }
        match (iir >> 1) & 7 {
            0b010 | 0b110 => {
                let b = unsafe { inb(0x3f8) };
                let b = match b {
                    b'\r' => b'\n',
                    0x7f => 0x08,
                    other => other,
                };
                crate::keyboard::push(b);
                let code = match b {
                    b'\n' => 0x0d,
                    0x7f => 0x08,
                    other => other,
                };
                crate::input::push_event(crate::input::InputEvent::key(code, 0, true));
            }
            0b011 => {
                let _ = unsafe { inb(0x3f8) };
            }
            0b000 => {
                let _ = unsafe { inb(0x3f8) };
            }
            _ => break,
        }
    }
}
