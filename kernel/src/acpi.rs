//! Minimal ACPI: RSDP/XSDT/FADT, CPU count, poweroff and reset.

use crate::io::{inb, outb};
use crate::vmm;

static mut PM1A_CNT: u32 = 0;
static mut PM1B_CNT: u32 = 0;
static mut PM1_CNT_LEN: u8 = 2;
static mut SLP_TYPA: u8 = 5;
static mut SLP_TYPB: u8 = 5;
static mut RESET_PORT: u32 = 0;
static mut RESET_VALUE: u8 = 0;
static mut RESET_VALID: bool = false;
static mut CPU_COUNT: u32 = 1;
static mut ACPI_VALID: bool = false;

fn checksum(bytes: &[u8]) -> bool {
    let mut sum = 0u8;
    for &b in bytes {
        sum = sum.wrapping_add(b);
    }
    sum == 0
}

pub(crate) fn extent_ok(addr: u64, len: usize) -> bool {
    addr != 0
        && len > 0
        && addr
            .checked_add(len as u64)
            .map_or(false, |end| end <= vmm::PHYS_MAX)
}

unsafe fn table_at(addr: u64) -> Option<(&'static [u8], u32)> {
    if addr == 0 || addr.checked_add(8).map_or(true, |e| e > vmm::PHYS_MAX) {
        return None;
    }
    let p = vmm::phys_to_virt(addr) as *const u8;
    let len = core::ptr::read_unaligned((p.add(4)) as *const u32) as usize;
    if len < 36 || len > 16 * 1024 * 1024 || !extent_ok(addr, len) {
        return None;
    }
    let slice = core::slice::from_raw_parts(p, len);
    if !checksum(slice) {
        return None;
    }
    Some((slice, len as u32))
}

unsafe fn find_table(rsdp: u64, signature: &[u8; 4]) -> Option<u64> {
    if rsdp == 0 || rsdp.checked_add(36).map_or(true, |e| e > vmm::PHYS_MAX) {
        return None;
    }
    let p = vmm::phys_to_virt(rsdp) as *const u8;
    let sig = core::slice::from_raw_parts(p, 8);
    if !sig.starts_with(b"RSD PTR ") {
        return None;
    }
    let base20 = core::slice::from_raw_parts(p, 20);
    if !checksum(base20) {
        return None;
    }
    let revision = *p.add(15);
    let (xsdt, use_xsdt) = if revision >= 2 {
        let len = core::ptr::read_unaligned(p.add(20) as *const u32) as usize;
        if len < 36 || len > 4096 || !extent_ok(rsdp, len) {
            return None;
        }
        let full = core::slice::from_raw_parts(p, len);
        if !checksum(full) {
            return None;
        }
        (
            core::ptr::read_unaligned(p.add(24) as *const u64),
            true,
        )
    } else {
        (core::ptr::read_unaligned(p.add(16) as *const u32) as u64, false)
    };
    if xsdt == 0 || xsdt.checked_add(36).map_or(true, |e| e > vmm::PHYS_MAX) {
        return None;
    }
    let header = vmm::phys_to_virt(xsdt) as *const u8;
    let length = core::ptr::read_unaligned(header.add(4) as *const u32) as usize;
    if length < 36 || length > 1024 * 1024 || !extent_ok(xsdt, length) {
        return None;
    }
    let table = core::slice::from_raw_parts(header, length);
    if !checksum(table) {
        return None;
    }
    let entry_size = if use_xsdt { 8 } else { 4 };
    let mut off = 36;
    while off + entry_size <= length {
        let entry = if use_xsdt {
            core::ptr::read_unaligned(header.add(off) as *const u64)
        } else {
            core::ptr::read_unaligned(header.add(off) as *const u32) as u64
        };
        if let Some((t, _)) = table_at(entry) {
            if &t[0..4] == signature {
                return Some(entry);
            }
        }
        off += entry_size;
    }
    None
}

unsafe fn parse_madt(rsdp: u64) {
    let Some(madt) = find_table(rsdp, b"APIC") else {
        return;
    };
    let p = vmm::phys_to_virt(madt) as *const u8;
    let len = core::ptr::read_unaligned(p.add(4) as *const u32) as usize;
    if len < 44 || len > 1024 * 1024 || !extent_ok(madt, len) {
        return;
    }
    let mut off = 44;
    let mut count = 0u32;
    while off + 2 <= len {
        let kind = *p.add(off);
        let entry_len = *p.add(off + 1) as usize;
        if entry_len < 2 || off + entry_len > len {
            break;
        }
        if kind == 0 {
            let flags = if entry_len >= 8 {
                core::ptr::read_unaligned(p.add(off + 4) as *const u32)
            } else {
                0
            };
            if flags & 1 != 0 || flags == 0 {
                count += 1;
            }
        }
        off += entry_len;
    }
    if count > 0 {
        CPU_COUNT = count;
    }
}

/// Parse the DSDT for \_S5 and extract SLP_TYP values.
unsafe fn parse_s5(dsdt: u64) {
    if dsdt == 0 || dsdt >= vmm::PHYS_MAX {
        return;
    }
    let (data, len) = match table_at(dsdt) {
        Some(v) => v,
        None => return,
    };
    let needle = b"_S5_";
    let mut i = 0;
    while i + 12 < len as usize {
        if &data[i..i + 4] == needle {
            // NameOp (0x08) _S5_ PackageOp
            let mut j = i + 4;
            if j < len as usize && data[j] == 0x12 {
                j += 1;
                if j >= len as usize {
                    i += 1;
                    continue;
                }
                // PkgLength encoding
                let lead = data[j];
                let extra = (lead >> 6) as usize;
                if j + extra >= len as usize {
                    i += 1;
                    continue;
                }
                j += 1 + extra;
                // element count
                if j < len as usize {
                    let _count = data[j];
                    j += 1;
                    let a = parse_aml_int(data, &mut j, len as usize);
                    let b = parse_aml_int(data, &mut j, len as usize);
                    if let Some(a) = a {
                        SLP_TYPA = a;
                        SLP_TYPB = b.unwrap_or(a);
                        return;
                    }
                }
            }
        }
        i += 1;
    }
}

fn parse_aml_int(data: &[u8], pos: &mut usize, len: usize) -> Option<u8> {
    if *pos >= len {
        return None;
    }
    let op = data[*pos];
    *pos += 1;
    match op {
        0x00 => Some(0),
        0x01 => Some(1),
        0xff => Some(0xff),
        0x0a => {
            if *pos < len {
                let v = data[*pos];
                *pos += 1;
                Some(v)
            } else {
                None
            }
        }
        0x0b => {
            if *pos + 2 <= len {
                let v = u16::from_le_bytes([data[*pos], data[*pos + 1]]) as u8;
                *pos += 2;
                Some(v)
            } else {
                None
            }
        }
        0x0c => {
            if *pos + 4 <= len {
                let v = u32::from_le_bytes([
                    data[*pos],
                    data[*pos + 1],
                    data[*pos + 2],
                    data[*pos + 3],
                ]) as u8;
                *pos += 4;
                Some(v)
            } else {
                None
            }
        }
        _ => None,
    }
}

pub unsafe fn init(rsdp: u64) {
    if rsdp == 0 {
        return;
    }
    parse_madt(rsdp);
    let Some(fadt) = find_table(rsdp, b"FACP") else {
        return;
    };
    let p = vmm::phys_to_virt(fadt) as *const u8;
    let len = core::ptr::read_unaligned(p.add(4) as *const u32) as usize;
    if len < 64 || !extent_ok(fadt, len) {
        return;
    }
    // PM1A/PM1B_CNT are at 0x40/0x44 and PM1_CNT_LEN at 0x4a.  A short FADT
    // must not be read past its validated length.
    if len >= 0x48 {
        PM1A_CNT = core::ptr::read_unaligned(p.add(0x40) as *const u32);
        PM1B_CNT = core::ptr::read_unaligned(p.add(0x44) as *const u32);
    }
    if len >= 0x4b {
        let pm_len = *p.add(0x4a);
        if pm_len >= 2 && pm_len <= 4 {
            PM1_CNT_LEN = pm_len;
        }
    }
    let mut dsdt = core::ptr::read_unaligned(p.add(0x28) as *const u32) as u64;
    if len >= 0x90 {
        let x = core::ptr::read_unaligned(p.add(0x8c) as *const u64);
        if x != 0 && x < vmm::PHYS_MAX {
            dsdt = x;
        }
    }
    if dsdt != 0 {
        parse_s5(dsdt);
    }
    if len >= 0x84 {
        // RESET_REG: GAS (space, bit width, offset, access size, address)
        let space = *p.add(0x74);
        let gas_len = *p.add(0x75);
        let addr = core::ptr::read_unaligned(p.add(0x78) as *const u64);
        let value = *p.add(0x80);
        if space == 1 && addr < 0x10000 {
            RESET_PORT = addr as u32;
            RESET_VALUE = value;
            RESET_VALID = true;
        }
        let _ = gas_len;
    }
    ACPI_VALID = true;
}

pub fn valid() -> bool {
    unsafe { ACPI_VALID }
}

pub fn cpu_count() -> u32 {
    unsafe { CPU_COUNT }
}

pub fn slp_types() -> (u8, u8) {
    unsafe { (SLP_TYPA, SLP_TYPB) }
}

pub fn poweroff() -> ! {
    unsafe {
        if PM1A_CNT != 0 {
            let val = ((SLP_TYPA as u16) << 10) | (1 << 13);
            outw(PM1A_CNT as u16, val);
            if PM1B_CNT != 0 {
                let val = ((SLP_TYPB as u16) << 10) | (1 << 13);
                outw(PM1B_CNT as u16, val);
            }
            for _ in 0..100_000 {
                crate::cpu::pause();
            }
        }
        // QEMU / Bochs fallbacks.
        outw(0x604, 0x2000);
        outw(0xB004, 0x2000);
        crate::kprintln!("poweroff failed (ACPI={}) - halted safely", ACPI_VALID);
        loop {
            crate::cpu::halt();
        }
    }
}

pub fn reboot() -> ! {
    unsafe {
        if RESET_VALID {
            outb(RESET_PORT as u16, RESET_VALUE);
        }
        outb(0xCF9, 0x06);
        // Keyboard controller reset.
        for _ in 0..1000 {
            if inb(0x64) & 2 == 0 {
                break;
            }
        }
        outb(0x64, 0xFE);
        // Last resort: triple fault.
        crate::sprintln!("reboot failed, forcing triple fault");
        let null_idt = [0u8; 10];
        core::arch::asm!("lidt [{}]", in(reg) null_idt.as_ptr(), options(nostack));
        core::arch::asm!("int3", options(nostack));
        loop {
            crate::cpu::halt();
        }
    }
}

#[inline]
unsafe fn outw(port: u16, value: u16) {
    core::arch::asm!("out dx, ax", in("dx") port, in("ax") value, options(nomem, nostack, preserves_flags));
}
