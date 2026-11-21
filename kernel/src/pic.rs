//! 8259 PIC remap and masking.

use crate::io::{inb, io_wait, outb};
use crate::sync::IrqSpinLock;

pub const PIC1_BASE: u8 = 0x20;
pub const PIC2_BASE: u8 = 0x28;

static PIC_LOCK: IrqSpinLock = IrqSpinLock::new();
static mut MASTER_MASK: u8 = 0xFF;
static mut SLAVE_MASK: u8 = 0xFF;

pub fn init() {
    unsafe {
        outb(0x20, 0x11);
        io_wait();
        outb(0xA0, 0x11);
        io_wait();
        outb(0x21, PIC1_BASE);
        io_wait();
        outb(0xA1, PIC2_BASE);
        io_wait();
        outb(0x21, 0x04); // slave on IRQ2
        io_wait();
        outb(0xA1, 0x02);
        io_wait();
        outb(0x21, 0x01); // 8086 mode
        io_wait();
        outb(0xA1, 0x01);
        io_wait();
        // Start fully masked; drivers unmask what they need.
        MASTER_MASK = 0xFF;
        SLAVE_MASK = 0xFF;
        outb(0x21, MASTER_MASK);
        outb(0xA1, SLAVE_MASK);
        // Clear any pending legacy IRQ state.
        let _ = inb(0x21);
        let _ = inb(0xA1);
    }
}

pub fn unmask(irq: u8) {
    let _g = PIC_LOCK.lock();
    unsafe {
        if irq < 8 {
            MASTER_MASK &= !(1 << irq);
            outb(0x21, MASTER_MASK);
        } else if irq < 16 {
            SLAVE_MASK &= !(1 << (irq - 8));
            outb(0xA1, SLAVE_MASK);
            MASTER_MASK &= !(1 << 2);
            outb(0x21, MASTER_MASK);
        }
    }
}

pub fn mask(irq: u8) {
    let _g = PIC_LOCK.lock();
    unsafe {
        if irq < 8 {
            MASTER_MASK |= 1 << irq;
            outb(0x21, MASTER_MASK);
        } else if irq < 16 {
            SLAVE_MASK |= 1 << (irq - 8);
            outb(0xA1, SLAVE_MASK);
        }
    }
}

pub fn eoi(irq: u8) {
    unsafe {
        if irq >= 8 {
            outb(0xA0, 0x20);
        }
        outb(0x20, 0x20);
    }
}

/// Returns true if this is a spurious IRQ7/IRQ15.
pub fn spurious(irq: u8) -> bool {
    unsafe {
        outb(0x20, 0x0B);
        let isr = inb(0x20);
        if irq == 7 {
            return isr & 0x80 == 0;
        }
        outb(0xA0, 0x0B);
        let slave_isr = inb(0xA0);
        if slave_isr & 0x80 == 0 {
            // Spurious slave IRQ still needs an EOI to the master.
            outb(0x20, 0x20);
            return true;
        }
    }
    false
}
