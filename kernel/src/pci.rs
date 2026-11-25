//! PCI bus enumeration over the legacy configuration mechanism
//! (`0xCF8` address / `0xCFC` data), BAR sizing and command-register setup.
//!
//! Only what the NIC and legacy-IDE drivers need is implemented: type-0/1
//! header discovery, a fixed table of devices, 32/64-bit memory BAR probing
//! and a raw I/O-BAR helper for the IDE bus-master window.

use core::arch::asm;

#[inline(always)]
unsafe fn outl(port: u16, value: u32) {
    asm!(
        "out dx, eax",
        in("dx") port,
        in("eax") value,
        options(nomem, nostack, preserves_flags)
    );
}

#[inline(always)]
unsafe fn inl(port: u16) -> u32 {
    let value: u32;
    asm!(
        "in eax, dx",
        in("dx") port,
        out("eax") value,
        options(nomem, nostack, preserves_flags)
    );
    value
}

pub const MAX_DEVICES: usize = 64;

pub const CFG_ADDR: u16 = 0xCF8;
pub const CFG_DATA: u16 = 0xCFC;

pub const COMMAND_IO: u16 = 1 << 0;
pub const COMMAND_MEM: u16 = 1 << 1;
pub const COMMAND_BUS_MASTER: u16 = 1 << 2;

#[derive(Clone, Copy)]
pub struct PciDevice {
    pub bus: u8,
    pub dev: u8,
    pub func: u8,
    pub vendor: u16,
    pub device: u16,
    pub class: u8,
    pub subclass: u8,
    pub prog_if: u8,
    pub header_type: u8,
    pub bar: [u64; 6],
    pub bar_size: [u32; 6],
    pub irq: u8,
}

impl PciDevice {
    pub const fn empty() -> Self {
        PciDevice {
            bus: 0,
            dev: 0,
            func: 0,
            vendor: 0,
            device: 0,
            class: 0,
            subclass: 0,
            prog_if: 0,
            header_type: 0,
            bar: [0; 6],
            bar_size: [0; 6],
            irq: 0,
        }
    }

    pub fn address(&self, offset: u8) -> u32 {
        0x8000_0000
            | ((self.bus as u32) << 16)
            | ((self.dev as u32) << 11)
            | ((self.func as u32) << 8)
            | ((offset as u32) & 0xFC)
    }

    pub fn read32(&self, offset: u8) -> u32 {
        read32(self.bus, self.dev, self.func, offset)
    }

    pub fn write32(&self, offset: u8, value: u32) {
        write32(self.bus, self.dev, self.func, offset, value)
    }
}

#[inline]
pub fn config_address(bus: u8, dev: u8, func: u8, offset: u8) -> u32 {
    0x8000_0000
        | ((bus as u32) << 16)
        | ((dev as u32) << 11)
        | ((func as u32) << 8)
        | ((offset as u32) & 0xFC)
}

pub fn read32(bus: u8, dev: u8, func: u8, offset: u8) -> u32 {
    unsafe {
        outl(CFG_ADDR, config_address(bus, dev, func, offset));
        inl(CFG_DATA)
    }
}

pub fn write32(bus: u8, dev: u8, func: u8, offset: u8, value: u32) {
    unsafe {
        outl(CFG_ADDR, config_address(bus, dev, func, offset));
        outl(CFG_DATA, value);
    }
}

pub fn read16(bus: u8, dev: u8, func: u8, offset: u8) -> u16 {
    let word = read32(bus, dev, func, offset & !3) >> ((offset & 2) * 8);
    (word & 0xFFFF) as u16
}

pub fn read8(bus: u8, dev: u8, func: u8, offset: u8) -> u8 {
    let word = read32(bus, dev, func, offset & !3) >> ((offset & 3) * 8);
    (word & 0xFF) as u8
}

pub fn header_type(bus: u8, dev: u8, func: u8) -> u8 {
    read8(bus, dev, func, 0x0E)
}

/// Probe the size of a memory BAR by writing all ones and reading the mask
/// back. The command register's decode bits are cleared and restored around
/// the probe, and the original BAR value is always written back.
pub fn bar_size(bus: u8, dev: u8, func: u8, index: usize) -> u32 {
    if index >= 6 {
        return 0;
    }
    let offset = 0x10 + (index as u8) * 4;
    let cmd = read16(bus, dev, func, 0x04);
    let original = read32(bus, dev, func, offset);
    // Stop decoding so the transient all-ones value cannot reach the bus.
    write16(bus, dev, func, 0x04, cmd & !(COMMAND_MEM | COMMAND_IO));
    write32(bus, dev, func, offset, 0xFFFF_FFFF);
    let mask = read32(bus, dev, func, offset);
    write32(bus, dev, func, offset, original);
    write16(bus, dev, func, 0x04, cmd);
    if mask == 0 || mask == 0xFFFF_FFFF {
        return 0;
    }
    // The low four bits of a memory BAR are flags, not address.
    (!(mask & 0xFFFF_FFF0)).wrapping_add(1)
}

/// Probe a 64-bit memory BAR as a pair.  The upper half must also be written
/// with all ones; probing only the lower dword leaves the upper address bits
/// set and makes the mask read back as `0xFFFFFFFF` (size 0).
pub fn bar_size64(bus: u8, dev: u8, func: u8, index: usize) -> u32 {
    if index >= 5 {
        return 0;
    }
    let offset = 0x10 + (index as u8) * 4;
    let cmd = read16(bus, dev, func, 0x04);
    let lo = read32(bus, dev, func, offset);
    let hi = read32(bus, dev, func, offset + 4);
    write16(bus, dev, func, 0x04, cmd & !(COMMAND_MEM | COMMAND_IO));
    write32(bus, dev, func, offset, 0xFFFF_FFFF);
    write32(bus, dev, func, offset + 4, 0xFFFF_FFFF);
    let mask_lo = read32(bus, dev, func, offset);
    let mask_hi = read32(bus, dev, func, offset + 4);
    write32(bus, dev, func, offset + 4, hi);
    write32(bus, dev, func, offset, lo);
    write16(bus, dev, func, 0x04, cmd);
    let mask = ((mask_hi as u64) << 32) | (mask_lo as u64 & 0xFFFF_FFF0);
    if mask == 0 || mask == u64::MAX {
        return 0;
    }
    let size = (!mask).wrapping_add(1);
    if size == 0 || size > u32::MAX as u64 {
        0
    } else {
        size as u32
    }
}

pub fn write16(bus: u8, dev: u8, func: u8, offset: u8, value: u16) {
    let shift = (offset & 2) * 8;
    let cur = read32(bus, dev, func, offset & !3);
    let next = (cur & !(0xFFFF << shift)) | ((value as u32) << shift);
    write32(bus, dev, func, offset & !3, next);
}

/// Read the six BARs of a device. Handles a 64-bit memory BAR as a pair and
/// leaves the upper half of the pair zero in `bar[index]`.
fn read_bars(dev: &mut PciDevice) {
    let mut i = 0usize;
    while i < 6 {
        let offset = 0x10 + (i as u8) * 4;
        let raw = dev.read32(offset);
        if raw == 0 {
            i += 1;
            continue;
        }
        // BAR bit 0 selects I/O space.  The old `(raw >> 1) & 3` classifier
        // treated an I/O BAR as a 32-bit memory BAR and stored a port number
        // in `bar[]`; MMIO drivers then wrote registers to low memory.
        if raw & 1 != 0 {
            dev.bar[i] = 0;
            dev.bar_size[i] = 0;
            i += 1;
            continue;
        }
        let kind = (raw >> 1) & 3;
        if kind == 0 {
            // 32-bit memory BAR
            let addr = (raw & 0xFFFF_FFF0) as u64;
            if addr == 0 || addr == 0xFFFF_FFF0 {
                dev.bar[i] = 0;
                dev.bar_size[i] = 0;
            } else {
                dev.bar[i] = addr;
                dev.bar_size[i] = bar_size(dev.bus, dev.dev, dev.func, i);
            }
            i += 1;
        } else if kind == 2 && i < 5 {
            // 64-bit memory BAR: address in this and the next slot.
            let upper = dev.read32(offset + 4);
            let addr = ((raw & 0xFFFF_FFF0) as u64) | ((upper as u64) << 32);
            if addr == 0 || addr >= (1u64 << 52) {
                dev.bar[i] = 0;
                dev.bar_size[i] = 0;
            } else {
                dev.bar[i] = addr;
                dev.bar_size[i] = bar_size64(dev.bus, dev.dev, dev.func, i);
            }
            dev.bar[i + 1] = 0;
            dev.bar_size[i + 1] = 0;
            i += 2;
        } else {
            // Reserved (kind 3) or a truncated 64-bit BAR: not usable.
            dev.bar[i] = 0;
            dev.bar_size[i] = 0;
            i += 1;
        }
    }
}

pub fn command(dev: &PciDevice) -> u16 {
    dev.read32(0x04) as u16
}

/// Raw I/O-space BAR as a 16-bit x86 port.
///
/// [`read_bars`] deliberately drops I/O BARs (it only records memory BARs),
/// so a driver that needs a legacy PCI I/O window -- the IDE bus-master BAR4
/// is the motivating case -- reads the raw dword here.  Returns `None` for a
/// memory BAR, an unassigned BAR, or an address that does not fit the 16-bit
/// `in`/`out` port space.
pub fn io_bar(dev: &PciDevice, index: usize) -> Option<u16> {
    if index >= 6 {
        return None;
    }
    let raw = dev.read32(0x10 + (index as u8) * 4);
    if raw & 1 == 0 {
        return None;
    }
    let port = raw & 0xFFFF_FFFC;
    if port == 0 || port > 0xFFFF {
        return None;
    }
    Some(port as u16)
}

/// Enable memory decoding and bus-master DMA, which an e1000 needs for its
/// descriptor rings.
pub fn enable_device(dev: &PciDevice) {
    let cmd = command(dev) | COMMAND_MEM | COMMAND_BUS_MASTER;
    dev.write32(0x04, cmd as u32 | ((dev.read32(0x04) >> 16) << 16));
}

pub fn set_command(dev: &PciDevice, value: u16) {
    let cur = dev.read32(0x04);
    dev.write32(0x04, (cur & 0xFFFF_0000) | value as u32);
}

/// Enumerate a range of buses. Returns how many devices were stored.
fn enumerate_range(lo: u8, hi: u8, out: &mut [PciDevice]) -> usize {
    let mut n = 0usize;
    for bus in lo..=hi {
        for dev in 0..32u8 {
            for func in 0..8u8 {
                let vendor = read16(bus, dev, func, 0x00);
                if vendor == 0xFFFF {
                    if func == 0 {
                        break;
                    }
                    continue;
                }
                if n >= out.len() {
                    return n;
                }
                let mut d = PciDevice::empty();
                d.bus = bus;
                d.dev = dev;
                d.func = func;
                d.vendor = vendor;
                d.device = read16(d.bus, d.dev, d.func, 0x02);
                d.class = read8(d.bus, d.dev, d.func, 0x0B);
                d.subclass = read8(d.bus, d.dev, d.func, 0x0A);
                d.prog_if = read8(d.bus, d.dev, d.func, 0x09);
                d.header_type = header_type(d.bus, d.dev, d.func);
                d.irq = read8(d.bus, d.dev, d.func, 0x3C);
                if d.header_type & 0x7F == 0 {
                    read_bars(&mut d);
                }
                out[n] = d;
                n += 1;
                if func == 0 && d.header_type & 0x80 == 0 {
                    break;
                }
            }
        }
    }
    n
}

/// Enumerate every bus/device/function. Returns how many devices were stored.
pub fn enumerate(out: &mut [PciDevice]) -> usize {
    enumerate_range(0, 255, out)
}

/// Locate an Intel e1000-class NIC. QEMU's `-device e1000` reports 0x100E and
/// sits on bus 0, so the first scan covers the common case cheaply; a full
/// scan follows only if that finds nothing (real hardware behind bridges).
pub fn find_e1000() -> Option<PciDevice> {
    let mut devices = [PciDevice::empty(); MAX_DEVICES];
    let mut n = enumerate_range(0, 1, &mut devices);
    if !devices[..n].iter().any(is_e1000) {
        n += enumerate_range(2, 255, &mut devices[n..]);
    }
    devices[..n].iter().find(|d| is_e1000(d)).copied()
}

pub fn is_e1000(d: &PciDevice) -> bool {
    if d.vendor != 0x8086 {
        return false;
    }
    // 82540EM, 82545EM, 82574L, I217/I218/I219, 82571/82572 ...
    matches!(
        d.device,
        0x100E | 0x100F | 0x1004 | 0x1010 | 0x1012 | 0x1015 | 0x1016
            | 0x1017 | 0x1018 | 0x10D3 | 0x10D5 | 0x10D6 | 0x150C
            | 0x153A | 0x153B | 0x15A0 | 0x15A1 | 0x15A2 | 0x15A3
            | 0x15B8 | 0x15D8 | 0x15E3
    )
}

/// Locate a Realtek RTL8139 PCI Fast Ethernet controller.  It is a legacy
/// I/O-BAR device with 32-bit DMA, so the driver uses `io_bar(0)` and keeps
/// its rings below 4 GiB.  The same two-pass scan as `find_e1000` keeps the
/// common bus-0 case cheap and still finds a card behind a bridge.
pub fn find_rtl8139() -> Option<PciDevice> {
    let mut devices = [PciDevice::empty(); MAX_DEVICES];
    let mut n = enumerate_range(0, 1, &mut devices);
    if !devices[..n].iter().any(is_rtl8139) {
        n += enumerate_range(2, 255, &mut devices[n..]);
    }
    devices[..n].iter().find(|d| is_rtl8139(d)).copied()
}

pub fn is_rtl8139(d: &PciDevice) -> bool {
    d.vendor == 0x10EC && d.device == 0x8139
}

/// Walk the PCI capability list (bounded to 16 entries and the 256-byte
/// legacy config space).  Returns capability IDs in list order.  Read-only;
/// used by the shell `pci` command to show MSI (0x05) / MSI-X (0x11).
pub fn capability_ids(dev: &PciDevice, out: &mut [u8]) -> usize {
    if out.is_empty() || dev.read32(0x00) == 0xFFFF_FFFF {
        return 0;
    }
    let status = read16(dev.bus, dev.dev, dev.func, 0x06);
    if status & 0x10 == 0 {
        return 0;
    }
    let mut ptr = read8(dev.bus, dev.dev, dev.func, 0x34) & 0xFC;
    let mut n = 0usize;
    let mut guard = 0usize;
    while ptr >= 0x40 && n < out.len() && guard < 16 {
        guard += 1;
        let id = read8(dev.bus, dev.dev, dev.func, ptr);
        out[n] = id;
        n += 1;
        let next = read8(dev.bus, dev.dev, dev.func, ptr + 1) & 0xFC;
        if next == 0 || next == ptr {
            break;
        }
        ptr = next;
    }
    n
}

/// MSI-X vector count from the Message Control word, if the device exposes a
/// well-formed MSI-X capability.  Returns `None` for malformed pointers.
pub fn msix_vectors(dev: &PciDevice) -> Option<u16> {
    if dev.read32(0x00) == 0xFFFF_FFFF {
        return None;
    }
    let status = read16(dev.bus, dev.dev, dev.func, 0x06);
    if status & 0x10 == 0 {
        return None;
    }
    let mut ptr = read8(dev.bus, dev.dev, dev.func, 0x34) & 0xFC;
    let mut guard = 0usize;
    while ptr >= 0x40 && guard < 16 {
        guard += 1;
        let id = read8(dev.bus, dev.dev, dev.func, ptr);
        if id == 0x11 {
            let ctrl = read16(dev.bus, dev.dev, dev.func, ptr + 2);
            return Some((ctrl & 0x07FF) + 1);
        }
        let next = read8(dev.bus, dev.dev, dev.func, ptr + 1) & 0xFC;
        if next == 0 || next == ptr {
            break;
        }
        ptr = next;
    }
    None
}

/// Every device present, for the boot log / shell diagnostics.
pub fn list(out: &mut [PciDevice]) -> usize {
    enumerate(out)
}
