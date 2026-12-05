//! Minimal ACPI: RSDP/XSDT/FADT, MADT topology (LAPIC/IOAPIC/ISO),
//! poweroff and reset.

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
static mut RSDP_ADDR: u64 = 0;

/// Copied into `smp.rs`; keep in sync with `smp::MAX_CPUS`.
pub const MAX_CPUS: usize = 16;
const MAX_IOAPICS: usize = 8;
const MAX_ISO: usize = 32;

// MADT topology.
static mut LAPIC_BASE: u64 = 0xFEE0_0000;
static mut APIC_IDS: [u32; MAX_CPUS] = [0; MAX_CPUS];
static mut APIC_ENABLED: [bool; MAX_CPUS] = [false; MAX_CPUS];
static mut APIC_X2: [bool; MAX_CPUS] = [false; MAX_CPUS];
static mut APIC_ENTRIES: u32 = 0;
static mut IOAPIC_COUNT: u32 = 0;
static mut IOAPIC_ID: [u8; MAX_IOAPICS] = [0; MAX_IOAPICS];
static mut IOAPIC_ADDR: [u32; MAX_IOAPICS] = [0; MAX_IOAPICS];
static mut IOAPIC_GSI: [u32; MAX_IOAPICS] = [0; MAX_IOAPICS];
static mut ISO_COUNT: u32 = 0;
static mut ISO_BUS: [u8; MAX_ISO] = [0; MAX_ISO];
static mut ISO_SOURCE: [u8; MAX_ISO] = [0; MAX_ISO];
static mut ISO_GSI: [u32; MAX_ISO] = [0; MAX_ISO];
static mut ISO_FLAGS: [u16; MAX_ISO] = [0; MAX_ISO];
static mut MADT_FOUND: bool = false;

fn checksum(bytes: &[u8]) -> bool {
    let mut sum = 0u8;
    for &b in bytes {
        sum = sum.wrapping_add(b);
    }
    sum == 0
}

/// The LAPIC page must be page aligned, inside the identity-mapped physical
/// range and not inside usable RAM.  A malformed MADT override must fall back
/// to the architectural default (0xFEE00000), not point the kernel at a
/// random physical page.
fn valid_lapic_base(base: u64) -> bool {
    base >= 0x1000
        && base & 0xfff == 0
        && base
            .checked_add(0x1000)
            .map_or(false, |end| end <= vmm::PHYS_MAX)
        && !crate::pmm::overlaps_usable(base, base + 0x1000)
}

/// xAPIC ICR destinations are 8-bit and 0xff is the broadcast ID, so only
/// 0x00..=0xfe can name one CPU in the forced-xAPIC path.
pub fn apic_id_addressable(id: u32) -> bool {
    id < 0xff
}

pub(crate) fn extent_ok(addr: u64, len: usize) -> bool {
    addr != 0
        && len > 0
        && addr
            .checked_add(len as u64)
            .map_or(false, |end| end <= vmm::PHYS_MAX)
}

/// Locate the RSDP when the loader did not provide one.  The BIOS loader
/// passes `rsdp = 0`, so scan the EBDA and the `0xe0000..0xfffff` ROM window
/// in 16-byte steps.  Checksums and extents are validated before accepting.
unsafe fn scan_rsdp() -> u64 {
    let e = core::ptr::read_unaligned(0x40e as *const u16) as u64 * 16;
    if (0x8000..0xa0000).contains(&e) {
        let end = (e + 1024).min(0xa0000);
        let mut p = e;
        while p + 20 <= end {
            if valid_rsdp(p) {
                return p;
            }
            p += 16;
        }
    }
    let mut p = 0xe0000u64;
    while p + 20 <= 0x100000 {
        if valid_rsdp(p) {
            return p;
        }
        p += 16;
    }
    0
}

unsafe fn valid_rsdp(rsdp: u64) -> bool {
    if !extent_ok(rsdp, 20) {
        return false;
    }
    let p = vmm::phys_to_virt(rsdp) as *const u8;
    if core::slice::from_raw_parts(p, 8) != b"RSD PTR " {
        return false;
    }
    let rev = *p.add(15);
    let len = if rev >= 2 {
        if !extent_ok(rsdp, 24) {
            return false;
        }
        let l = core::ptr::read_unaligned(p.add(20) as *const u32) as usize;
        if !(36..=4096).contains(&l) || !extent_ok(rsdp, l) {
            return false;
        }
        l
    } else {
        20
    };
    checksum(core::slice::from_raw_parts(p, len))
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

/// Walk an XSDT/RSDT and return the physical address of the first table whose
/// four-byte signature matches.  The root table signature, length, extent and
/// checksum are all validated before any entry is dereferenced.
unsafe fn search_sdt(root: u64, entry_size: usize, wanted: &[u8; 4]) -> Option<u64> {
    if root == 0 || root.checked_add(36).map_or(true, |e| e > vmm::PHYS_MAX) {
        return None;
    }
    let header = vmm::phys_to_virt(root) as *const u8;
    let length = core::ptr::read_unaligned(header.add(4) as *const u32) as usize;
    if length < 36 || length > 1024 * 1024 || !extent_ok(root, length) {
        return None;
    }
    let table = core::slice::from_raw_parts(header, length);
    let root_sig = if entry_size == 8 { b"XSDT" } else { b"RSDT" };
    if &table[0..4] != root_sig || !checksum(table) {
        return None;
    }
    let mut off = 36;
    while off + entry_size <= length {
        let entry = if entry_size == 8 {
            core::ptr::read_unaligned(header.add(off) as *const u64)
        } else {
            core::ptr::read_unaligned(header.add(off) as *const u32) as u64
        };
        if let Some((t, _)) = table_at(entry) {
            if &t[0..4] == wanted {
                return Some(entry);
            }
        }
        off += entry_size;
    }
    None
}

/// Public wrapper around the XSDT/RSDT walker for platform layers that need
/// a table the boot path does not parse itself (MCFG, DMAR, IVRS, BATTs...).
/// The signature must be exactly four bytes.
pub unsafe fn find_table_phys(signature: &[u8; 4]) -> Option<u64> {
    if RSDP_ADDR == 0 {
        return None;
    }
    find_table(RSDP_ADDR, signature)
}

/// Walk the XSDT/RSDT and call `f` for every table whose signature matches.
/// Used by the ACPI platform layer to scan *all* SSDTs, not just the first.
/// The callback runs with the table physical address; it must validate the
/// table itself.  Returns the number visited.
pub unsafe fn for_each_table(signature: &[u8; 4], mut f: impl FnMut(u64)) -> usize {
    let mut n = 0usize;
    if RSDP_ADDR == 0 {
        return 0;
    }
    let p = vmm::phys_to_virt(RSDP_ADDR) as *const u8;
    let revision = *p.add(15);
    let rsdt = core::ptr::read_unaligned(p.add(16) as *const u32) as u64;
    let mut roots: [u64; 2] = [0; 2];
    let mut count = 0usize;
    if revision >= 2 {
        let xsdt = core::ptr::read_unaligned(p.add(24) as *const u64);
        if xsdt != 0 {
            roots[count] = xsdt;
            count += 1;
        }
    }
    if rsdt != 0 && count < 2 {
        roots[count] = rsdt;
        count += 1;
    }
    for &root in roots[..count].iter() {
        if root == 0 || root.checked_add(36).map_or(true, |e| e > vmm::PHYS_MAX) {
            continue;
        }
        let hdr = vmm::phys_to_virt(root) as *const u8;
        let length = core::ptr::read_unaligned(hdr.add(4) as *const u32) as usize;
        if length < 36 || length > 1024 * 1024 || !extent_ok(root, length) {
            continue;
        }
        let entry_size = if &core::slice::from_raw_parts(hdr, 4)[..] == b"XSDT" {
            8
        } else {
            4
        };
        let table = core::slice::from_raw_parts(hdr, length);
        if !checksum(table) {
            continue;
        }
        let mut off = 36usize;
        while off + entry_size <= length {
            let entry = if entry_size == 8 {
                core::ptr::read_unaligned(hdr.add(off) as *const u64)
            } else {
                core::ptr::read_unaligned(hdr.add(off) as *const u32) as u64
            };
            if let Some((t, _)) = table_at(entry) {
                if &t[0..4] == signature {
                    f(entry);
                    n += 1;
                }
            }
            off += entry_size;
        }
    }
    n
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
    let rsdt = core::ptr::read_unaligned(p.add(16) as *const u32) as u64;
    if revision >= 2 {
        let len = core::ptr::read_unaligned(p.add(20) as *const u32) as usize;
        if len < 36 || len > 4096 || !extent_ok(rsdp, len) {
            return None;
        }
        let full = core::slice::from_raw_parts(p, len);
        if !checksum(full) {
            return None;
        }
        let xsdt = core::ptr::read_unaligned(p.add(24) as *const u64);
        // A corrupt XSDT must not hide a valid RSDT.
        if let Some(t) = search_sdt(xsdt, 8, signature) {
            return Some(t);
        }
    }
    search_sdt(rsdt, 4, signature)
}

unsafe fn push_apic(id: u32, x2: bool, enabled: bool) {
    if APIC_ENTRIES as usize >= MAX_CPUS {
        return;
    }
    let i = APIC_ENTRIES as usize;
    APIC_IDS[i] = id;
    APIC_X2[i] = x2;
    APIC_ENABLED[i] = enabled;
    APIC_ENTRIES += 1;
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
    MADT_FOUND = true;
    let hdr_lapic = core::ptr::read_unaligned(p.add(36) as *const u32) as u64;
    if valid_lapic_base(hdr_lapic) {
        LAPIC_BASE = hdr_lapic & 0xffff_f000;
    }
    let mut off = 44;
    let mut count = 0u32;
    while off + 2 <= len {
        let kind = *p.add(off);
        let entry_len = *p.add(off + 1) as usize;
        if entry_len < 2 || off + entry_len > len {
            break;
        }
        match kind {
            // Processor Local APIC.  ACPI 6.x: flags bit 0 is the Enabled
            // bit; a disabled entry must never be started just because a
            // vendor left the rest of the field zero.
            0 if entry_len >= 8 => {
                let id = *p.add(off + 3) as u32;
                let flags = core::ptr::read_unaligned(p.add(off + 4) as *const u32);
                let on = flags & 1 != 0;
                if on {
                    count += 1;
                }
                push_apic(id, false, on);
            }
            // Local x2APIC: full 32-bit APIC ID in the first DWORD.
            9 if entry_len >= 16 => {
                let id = core::ptr::read_unaligned(p.add(off + 4) as *const u32);
                let flags = core::ptr::read_unaligned(p.add(off + 8) as *const u32);
                let on = flags & 1 != 0;
                if on {
                    count += 1;
                }
                push_apic(id, true, on);
            }
            // IOAPIC: id, MMIO address, GSI base.
            1 if entry_len >= 12 && (IOAPIC_COUNT as usize) < MAX_IOAPICS => {
                let i = IOAPIC_COUNT as usize;
                IOAPIC_ID[i] = *p.add(off + 2);
                IOAPIC_ADDR[i] = core::ptr::read_unaligned(p.add(off + 4) as *const u32);
                IOAPIC_GSI[i] = core::ptr::read_unaligned(p.add(off + 8) as *const u32);
                IOAPIC_COUNT += 1;
            }
            // Interrupt Source Override: bus, source IRQ, GSI, flags.
            // Flags: bits 0-1 polarity (3 = active low), bits 2-3 trigger
            // (3 = level).
            2 if entry_len >= 10 && (ISO_COUNT as usize) < MAX_ISO => {
                let i = ISO_COUNT as usize;
                ISO_BUS[i] = *p.add(off + 2);
                ISO_SOURCE[i] = *p.add(off + 3);
                ISO_GSI[i] = core::ptr::read_unaligned(p.add(off + 4) as *const u32);
                ISO_FLAGS[i] = core::ptr::read_unaligned(p.add(off + 8) as *const u16);
                ISO_COUNT += 1;
            }
            // Local APIC address override (64-bit).
            5 if entry_len >= 12 => {
                let a = core::ptr::read_unaligned(p.add(off + 4) as *const u64);
                if valid_lapic_base(a) {
                    LAPIC_BASE = a & 0xffff_f000;
                }
            }
            _ => {}
        }
        off += entry_len;
    }
    if count > 0 {
        CPU_COUNT = count.min(MAX_CPUS as u32);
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

pub unsafe fn init(rsdp_hint: u64) {
    let mut rsdp = rsdp_hint;
    if !valid_rsdp(rsdp) {
        rsdp = scan_rsdp();
    }
    if rsdp == 0 {
        return;
    }
    RSDP_ADDR = rsdp;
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

pub fn bsp_apic_id() -> u32 {
    crate::cpu::apic_id()
}

pub fn local_apic_base() -> u64 {
    unsafe { LAPIC_BASE }
}

pub fn madt_found() -> bool {
    unsafe { MADT_FOUND }
}

pub fn apic_entries() -> u32 {
    unsafe { APIC_ENTRIES }
}

pub fn apic_id_at(i: usize) -> u32 {
    unsafe {
        if i < MAX_CPUS {
            APIC_IDS[i]
        } else {
            0
        }
    }
}

pub fn apic_enabled_at(i: usize) -> bool {
    unsafe { i < MAX_CPUS && APIC_ENABLED[i] }
}

pub fn apic_is_x2_at(i: usize) -> bool {
    unsafe { i < MAX_CPUS && APIC_X2[i] }
}

pub fn ioapic_count() -> u32 {
    unsafe { IOAPIC_COUNT }
}

pub fn ioapic_addr_at(i: usize) -> u32 {
    unsafe {
        if i < MAX_IOAPICS {
            IOAPIC_ADDR[i]
        } else {
            0
        }
    }
}

pub fn ioapic_id_at(i: usize) -> u8 {
    unsafe {
        if i < MAX_IOAPICS {
            IOAPIC_ID[i]
        } else {
            0xFF
        }
    }
}

pub fn ioapic_gsi_base_at(i: usize) -> u32 {
    unsafe {
        if i < MAX_IOAPICS {
            IOAPIC_GSI[i]
        } else {
            0
        }
    }
}

pub fn iso_count() -> u32 {
    unsafe { ISO_COUNT }
}

/// First interrupt-source override for an ISA IRQ.  Returns `(gsi, flags)`.
pub fn iso_for_irq(irq: u8) -> Option<(u32, u16)> {
    unsafe {
        for i in 0..(ISO_COUNT as usize).min(MAX_ISO) {
            if ISO_BUS[i] == 0 && ISO_SOURCE[i] == irq {
                return Some((ISO_GSI[i], ISO_FLAGS[i]));
            }
        }
    }
    None
}

/// Raw override accessor for diagnostics.
pub fn iso_at(i: usize) -> Option<(u8, u8, u32, u16)> {
    unsafe {
        if i < (ISO_COUNT as usize).min(MAX_ISO) {
            Some((ISO_BUS[i], ISO_SOURCE[i], ISO_GSI[i], ISO_FLAGS[i]))
        } else {
            None
        }
    }
}

pub fn rsdp() -> u64 {
    unsafe { RSDP_ADDR }
}

/// Log the raw MADT topology.  Called from `smp::init` while the BSP is still
/// the only CPU running kernel code, so plain serial output is safe.
pub fn print_topology() {
    crate::sprintln!(
        "smp: {} CPUs, BSP id {}, LAPIC {:#x}{}",
        cpu_count(),
        bsp_apic_id(),
        local_apic_base(),
        if madt_found() { "" } else { " (no MADT, fallback)" }
    );
    for i in 0..apic_entries() as usize {
        crate::sprintln!(
            "smp:   madt cpu{} apic id {} {}{}",
            i,
            apic_id_at(i),
            if apic_enabled_at(i) { "enabled" } else { "disabled" },
            if apic_is_x2_at(i) { " x2APIC" } else { "" }
        );
    }
    for i in 0..ioapic_count() as usize {
        crate::sprintln!(
            "smp:   madt ioapic{} id {} addr {:#x} gsi base {}",
            i,
            ioapic_id_at(i),
            ioapic_addr_at(i),
            ioapic_gsi_base_at(i)
        );
    }
    for i in 0..iso_count() as usize {
        if let Some((bus, source, gsi, flags)) = iso_at(i) {
            crate::sprintln!(
                "smp:   madt iso{} bus {} irq {} -> gsi {} flags {:#06x} ({}{})",
                i,
                bus,
                source,
                gsi,
                flags,
                if flags & 3 == 3 { "active-low" } else { "active-high" },
                if (flags >> 2) & 3 == 3 { ",level" } else { ",edge" }
            );
        }
    }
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
