//! PCI MSI/MSI-X capability discovery, table programming and vector stubs.
//!
//! M1 scope: safely walk the capability list, size and bounds-check an MSI-X
//! table/PBA inside a memory BAR, allocate a vector from `irq.rs`, program one
//! entry or the single MSI message, enable the function and install a handler
//! on a dedicated IDT vector (0x60..0x7f).  There is no steering, no
//! multi-vector queue and no IOMMU interrupt remapping.
//!
//! The assembly below mirrors the ABI of `isr.s`: the stub pushes a dummy
//! error code and the vector, saves the general registers, calls
//! `interrupt_dispatch` and returns with `iretq`.

use crate::irq;
use crate::pci::PciDevice;
use core::sync::atomic::{AtomicUsize, Ordering};

pub const VECTOR_BASE: u8 = irq::MSI_VECTOR_BASE;
pub const VECTOR_COUNT: usize = 32;

const CAP_MSI: u8 = 0x05;
const CAP_MSIX: u8 = 0x11;

#[derive(Clone, Copy)]
pub struct MsiCap {
    pub offset: u8,
    /// 64-bit message address capable (MSI only).
    pub is_64: bool,
    /// Per-vector masking capable (MSI only).
    pub maskable: bool,
    /// Multi-message capable value (MSI only, 0..=7).
    pub multi: u8,
    /// Number of MSI-X table entries (1..=2048).
    pub table_size: u16,
    /// BAR index holding the MSI-X table.
    pub table_bir: u8,
    /// Byte offset of the MSI-X table inside that BAR.
    pub table_offset: u32,
    /// BAR index holding the MSI-X PBA.
    pub pba_bir: u8,
    /// Byte offset of the PBA inside that BAR.
    pub pba_offset: u32,
}

impl MsiCap {
    const fn empty() -> Self {
        MsiCap {
            offset: 0,
            is_64: false,
            maskable: false,
            multi: 0,
            table_size: 0,
            table_bir: 0,
            table_offset: 0,
            pba_bir: 0,
            pba_offset: 0,
        }
    }
}

#[derive(Clone, Copy)]
pub struct Caps {
    pub msi: Option<MsiCap>,
    pub msix: Option<MsiCap>,
}

impl Caps {
    pub const fn none() -> Self {
        Caps {
            msi: None,
            msix: None,
        }
    }

    pub fn present(&self) -> bool {
        self.msi.is_some() || self.msix.is_some()
    }
}

/// Walk the PCI capability list.  The list is optional (status bit 4), every
/// pointer must be dword aligned and in the user-visible config space, and a
/// cycle or a cap chain longer than 48 entries terminates the walk.
pub fn probe(dev: &PciDevice) -> Caps {
    let mut caps = Caps::none();
    if crate::pci::read16(dev.bus, dev.dev, dev.func, 0x06) & (1 << 4) == 0 {
        return caps;
    }
    let mut ptr = crate::pci::read8(dev.bus, dev.dev, dev.func, 0x34) & 0xFC;
    let mut seen = 0u64;
    let mut steps = 0;
    while ptr >= 0x40 && steps < 48 {
        let bit = 1u64 << (ptr as u32 / 4);
        if ptr as usize + 4 > 256 || seen & bit != 0 {
            break;
        }
        seen |= bit;
        let id = crate::pci::read8(dev.bus, dev.dev, dev.func, ptr);
        let next = crate::pci::read8(dev.bus, dev.dev, dev.func, ptr + 1) & 0xFC;
        match id {
            CAP_MSI => {
                let ctrl = crate::pci::read16(dev.bus, dev.dev, dev.func, ptr + 2);
                let mut cap = MsiCap::empty();
                cap.offset = ptr;
                cap.is_64 = ctrl & (1 << 7) != 0;
                cap.maskable = ctrl & (1 << 8) != 0;
                cap.multi = ((ctrl >> 1) & 7) as u8;
                caps.msi = Some(cap);
            }
            CAP_MSIX => {
                let ctrl = crate::pci::read16(dev.bus, dev.dev, dev.func, ptr + 2);
                let table = crate::pci::read32(dev.bus, dev.dev, dev.func, ptr + 4);
                let pba = crate::pci::read32(dev.bus, dev.dev, dev.func, ptr + 8);
                let mut cap = MsiCap::empty();
                cap.offset = ptr;
                cap.table_size = ((ctrl & 0x7FF) + 1).min(2048);
                cap.table_bir = (table & 7) as u8;
                cap.table_offset = table & 0xFFFF_FFF8;
                cap.pba_bir = (pba & 7) as u8;
                cap.pba_offset = pba & 0xFFFF_FFF8;
                caps.msix = Some(cap);
            }
            _ => {}
        }
        if next == 0 || next == ptr {
            break;
        }
        ptr = next;
        steps += 1;
    }
    caps
}

/// One programmed MSI-X table inside a mapped memory BAR.
#[derive(Clone, Copy)]
pub struct MsixTable {
    pub virt: u64,
    pub count: u16,
}

/// Validate an MSI-X table/PBA against the BAR mapping the caller holds.
/// `bar_virt` is the virtual base of `bar_index` and `bar_size` its length.
/// Returns the virtual table base and entry count.
pub fn msix_table(
    caps: &Caps,
    bar_index: u8,
    bar_virt: u64,
    bar_size: u64,
) -> Result<MsixTable, &'static str> {
    let cap = caps.msix.ok_or("no MSI-X capability")?;
    if cap.table_bir != bar_index {
        return Err("MSI-X table is in a different BAR");
    }
    if cap.table_size == 0 {
        return Err("MSI-X table is empty");
    }
    let table_bytes = cap.table_size as u64 * 16;
    let table_end = cap
        .table_offset
        .checked_add(table_bytes as u32)
        .ok_or("MSI-X table offset overflow")? as u64;
    if table_end > bar_size {
        return Err("MSI-X table outside the BAR");
    }
    let pba_bytes = ((cap.table_size as u64 + 63) / 64) * 8;
    let pba_end = cap
        .pba_offset
        .checked_add(pba_bytes as u32)
        .ok_or("MSI-X PBA offset overflow")? as u64;
    if cap.pba_bir != bar_index || pba_end > bar_size {
        return Err("MSI-X PBA outside the BAR");
    }
    let base = bar_virt
        .checked_add(cap.table_offset as u64)
        .ok_or("MSI-X table virtual overflow")?;
    // `bar_virt` may be a high kernel device window (for a BAR above the
    // identity map), so the PCI 2^52 cap applies to the physical BAR, which
    // the caller validated before mapping.  Here the BAR-size bound above is
    // the authoritative extent check.
    Ok(MsixTable {
        virt: base,
        count: cap.table_size,
    })
}

fn write_entry(table: &MsixTable, index: u16, addr: u32, data: u32) {
    if index >= table.count {
        return;
    }
    let p = (table.virt + index as u64 * 16) as *mut u32;
    unsafe {
        // Mask the entry while its address/data are rewritten.
        core::ptr::write_volatile(p.add(3), 1);
        core::ptr::write_volatile(p.add(0), addr);
        core::ptr::write_volatile(p.add(1), 0);
        core::ptr::write_volatile(p.add(2), data);
        core::ptr::write_volatile(p.add(3), 0);
    }
}

/// Destination field of an xAPIC MSI address (8 bits only).
pub fn message_address(apic_id: u32) -> u32 {
    0xFEE0_0000 | ((apic_id & 0xFF) << 12)
}

/// Program entry 0 and enable MSI-X in the function.
pub fn enable_msix(
    dev: &PciDevice,
    caps: &Caps,
    table: &MsixTable,
    vector: u8,
    dest_apic_id: u32,
) -> Result<(), &'static str> {
    let cap = caps.msix.ok_or("no MSI-X capability")?;
    let ctrl = crate::pci::read16(dev.bus, dev.dev, dev.func, cap.offset + 2);
    // Disable while the table is rewritten, with the function mask set.
    crate::pci::write16(
        dev.bus,
        dev.dev,
        dev.func,
        cap.offset + 2,
        (ctrl & !0x8000) | 0x4000,
    );
    write_entry(table, 0, message_address(dest_apic_id), vector as u32);
    let ctrl = crate::pci::read16(dev.bus, dev.dev, dev.func, cap.offset + 2);
    // Clear the function mask and set MSI-X enable.
    crate::pci::write16(
        dev.bus,
        dev.dev,
        dev.func,
        cap.offset + 2,
        (ctrl & !0x4000) | 0x8000,
    );
    Ok(())
}

/// Program the single MSI message and enable MSI.  The multi-message enable
/// field is forced to zero: one vector, no steering.
pub fn enable_msi(
    dev: &PciDevice,
    caps: &Caps,
    vector: u8,
    dest_apic_id: u32,
) -> Result<(), &'static str> {
    let cap = caps.msi.ok_or("no MSI capability")?;
    let addr = message_address(dest_apic_id);
    let data = vector as u32;
    if cap.is_64 {
        crate::pci::write32(dev.bus, dev.dev, dev.func, cap.offset + 4, addr);
        crate::pci::write32(dev.bus, dev.dev, dev.func, cap.offset + 8, 0);
        crate::pci::write16(dev.bus, dev.dev, dev.func, cap.offset + 12, data as u16);
        if cap.maskable {
            crate::pci::write32(dev.bus, dev.dev, dev.func, cap.offset + 16, 0);
        }
    } else {
        crate::pci::write32(dev.bus, dev.dev, dev.func, cap.offset + 4, addr);
        crate::pci::write16(dev.bus, dev.dev, dev.func, cap.offset + 8, data as u16);
        if cap.maskable {
            crate::pci::write32(dev.bus, dev.dev, dev.func, cap.offset + 12, 0);
        }
    }
    let ctrl = crate::pci::read16(dev.bus, dev.dev, dev.func, cap.offset + 2);
    // MME = 0 (one message), enable = 1.
    crate::pci::write16(
        dev.bus,
        dev.dev,
        dev.func,
        cap.offset + 2,
        (ctrl & !0x0070) | 1,
    );
    Ok(())
}

/// Mask/disable whichever MSI/MSI-X capability is present.
pub fn disable(dev: &PciDevice, caps: &Caps) {
    if let Some(cap) = caps.msix {
        let ctrl = crate::pci::read16(dev.bus, dev.dev, dev.func, cap.offset + 2);
        // Mask the function and clear the enable bit.
        crate::pci::write16(
            dev.bus,
            dev.dev,
            dev.func,
            cap.offset + 2,
            (ctrl | 0x4000) & !0x8000,
        );
    }
    if let Some(cap) = caps.msi {
        let ctrl = crate::pci::read16(dev.bus, dev.dev, dev.func, cap.offset + 2);
        crate::pci::write16(dev.bus, dev.dev, dev.func, cap.offset + 2, ctrl & !1);
    }
}

/// Re-enable a previously programmed MSI-X function (used by
/// `nvme irq on`).  The table contents survive a disable, so this only flips
/// the function mask/enable bits.
pub fn reenable_msix(dev: &PciDevice, caps: &Caps) -> Result<(), &'static str> {
    let cap = caps.msix.ok_or("no MSI-X capability")?;
    let ctrl = crate::pci::read16(dev.bus, dev.dev, dev.func, cap.offset + 2);
    crate::pci::write16(
        dev.bus,
        dev.dev,
        dev.func,
        cap.offset + 2,
        (ctrl & !0x4000) | 0x8000,
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// IDT stubs and handler registry
// ---------------------------------------------------------------------------

static HANDLERS: [AtomicUsize; VECTOR_COUNT] = [const { AtomicUsize::new(0) }; VECTOR_COUNT];

pub fn owns(vector: u64) -> bool {
    (VECTOR_BASE as u64..VECTOR_BASE as u64 + VECTOR_COUNT as u64).contains(&vector)
}

pub fn register(vector: u8, name: &'static str, handler: fn()) -> bool {
    if !owns(vector as u64) {
        return false;
    }
    let index = (vector - VECTOR_BASE) as usize;
    HANDLERS[index].store(handler as usize, Ordering::Release);
    irq::set_name(vector, name);
    true
}

pub fn dispatch(vector: u64) {
    if !owns(vector) {
        return;
    }
    let index = (vector as u8 - VECTOR_BASE) as usize;
    let handler = HANDLERS[index].load(Ordering::Acquire);
    if handler != 0 {
        let f: fn() = unsafe { core::mem::transmute(handler) };
        f();
    }
}

extern "C" {
    static msi_stub_table: [u64; VECTOR_COUNT];
}

pub fn stub_at(index: usize) -> u64 {
    if index >= VECTOR_COUNT {
        return 0;
    }
    unsafe { msi_stub_table[index] }
}

core::arch::global_asm!(
    r#"
.intel_syntax noprefix
.section .text, "ax"

.macro MSI_STUB n
.global msi_stub_\n
.type msi_stub_\n, @function
msi_stub_\n:
    push 0
    push (0x60 + \n)
    jmp msi_common
.endm

MSI_STUB 0
MSI_STUB 1
MSI_STUB 2
MSI_STUB 3
MSI_STUB 4
MSI_STUB 5
MSI_STUB 6
MSI_STUB 7
MSI_STUB 8
MSI_STUB 9
MSI_STUB 10
MSI_STUB 11
MSI_STUB 12
MSI_STUB 13
MSI_STUB 14
MSI_STUB 15
MSI_STUB 16
MSI_STUB 17
MSI_STUB 18
MSI_STUB 19
MSI_STUB 20
MSI_STUB 21
MSI_STUB 22
MSI_STUB 23
MSI_STUB 24
MSI_STUB 25
MSI_STUB 26
MSI_STUB 27
MSI_STUB 28
MSI_STUB 29
MSI_STUB 30
MSI_STUB 31

msi_common:
    cmp byte ptr [rip + SMAP_ACTIVE], 0
    je 9f
    clac
9:
    push r15
    push r14
    push r13
    push r12
    push r11
    push r10
    push r9
    push r8
    push rbp
    push rdi
    push rsi
    push rdx
    push rcx
    push rbx
    push rax

    mov rdi, rsp
    mov r15, rsp
    and rsp, -16
    call interrupt_dispatch
    mov rsp, r15

    pop rax
    pop rbx
    pop rcx
    pop rdx
    pop rsi
    pop rdi
    pop rbp
    pop r8
    pop r9
    pop r10
    pop r11
    pop r12
    pop r13
    pop r14
    pop r15
    add rsp, 16
    iretq

.section .rodata
.global msi_stub_table
.align 8
msi_stub_table:
    .quad msi_stub_0, msi_stub_1, msi_stub_2, msi_stub_3
    .quad msi_stub_4, msi_stub_5, msi_stub_6, msi_stub_7
    .quad msi_stub_8, msi_stub_9, msi_stub_10, msi_stub_11
    .quad msi_stub_12, msi_stub_13, msi_stub_14, msi_stub_15
    .quad msi_stub_16, msi_stub_17, msi_stub_18, msi_stub_19
    .quad msi_stub_20, msi_stub_21, msi_stub_22, msi_stub_23
    .quad msi_stub_24, msi_stub_25, msi_stub_26, msi_stub_27
    .quad msi_stub_28, msi_stub_29, msi_stub_30, msi_stub_31
"#
);
