//! Virtual memory: bootstrap identity map and page-table manipulation.

use crate::bootinfo::BootInfo;
use crate::cpu;
use core::sync::atomic::{AtomicBool, Ordering};

pub const PAGE_SIZE: u64 = 4096;
pub const PRESENT: u64 = 1 << 0;
pub const WRITE: u64 = 1 << 1;
pub const USER: u64 = 1 << 2;
pub const PWT: u64 = 1 << 3;
pub const PCD: u64 = 1 << 4;
pub const ACCESSED: u64 = 1 << 5;
pub const DIRTY: u64 = 1 << 6;
pub const HUGE: u64 = 1 << 7;
pub const GLOBAL: u64 = 1 << 8;
pub const NX: u64 = 1 << 63;

pub const PHYS_MAX: u64 = 8 * 1024 * 1024 * 1024; // identity map / PMM cap

#[repr(C, align(4096))]
pub struct PageTable {
    pub entries: [u64; 512],
}

static mut PML4: PageTable = PageTable { entries: [0; 512] };
static mut PDPT: PageTable = PageTable { entries: [0; 512] };
static mut PDS: [PageTable; 8] = [const { PageTable { entries: [0; 512] } }; 8];

static mut KSTACK_PDPT: PageTable = PageTable { entries: [0; 512] };
static mut KSTACK_PD: PageTable = PageTable { entries: [0; 512] };

pub const KSTACK_BASE: u64 = 0xFFFF_8000_0000_0000;
pub const KSTACK_SLOT: u64 = 64 * 1024;
pub const MAX_TASKS: usize = 128;

static VMM_READY: AtomicBool = AtomicBool::new(false);

pub fn kernel_pml4_phys() -> u64 {
    core::ptr::addr_of!(PML4) as u64
}

pub fn kernel_pml4() -> &'static mut PageTable {
    unsafe { &mut *core::ptr::addr_of_mut!(PML4) }
}

fn zero_table(t: &mut PageTable) {
    for e in t.entries.iter_mut() {
        *e = 0;
    }
}

/// Build an 8 GiB identity map using 2 MiB pages and switch to it.
pub fn init(_bi: &BootInfo) {
    let features = cpu::features();
    unsafe {
        let pml4 = &mut *core::ptr::addr_of_mut!(PML4);
        let pdpt = &mut *core::ptr::addr_of_mut!(PDPT);
        zero_table(pml4);
        zero_table(pdpt);

        pml4.entries[0] = core::ptr::addr_of!(PDPT) as u64 | PRESENT | WRITE;
        // Kernel stacks live in the canonical high half. PML4[256] covers
        // 0xffff800000000000 .. 0xffff807fffffffff (512 GiB).
        zero_table(&mut *core::ptr::addr_of_mut!(KSTACK_PDPT));
        zero_table(&mut *core::ptr::addr_of_mut!(KSTACK_PD));
        KSTACK_PDPT.entries[0] =
            core::ptr::addr_of!(KSTACK_PD) as u64 | PRESENT | WRITE;
        pml4.entries[256] = core::ptr::addr_of!(KSTACK_PDPT) as u64 | PRESENT | WRITE;

        let pd_flags = PRESENT | WRITE | GLOBAL;

        for i in 0..8 {
            let pd = &mut *core::ptr::addr_of_mut!(PDS[i]);
            zero_table(pd);
            pdpt.entries[i] = pd as *mut PageTable as u64 | PRESENT | WRITE;
            let gib = i as u64 * 1024 * 1024 * 1024;
            for j in 0..512 {
                let pa = gib + (j as u64) * 2 * 1024 * 1024;
                pd.entries[j] = pa | pd_flags | HUGE;
            }
        }

        // Enable NX if available.
        if features.nx {
            let efer = cpu::rdmsr(0xC000_0080);
            cpu::wrmsr(0xC000_0080, efer | (1 << 11));
        }

        // Enable global pages and (optionally) SMEP.
        let mut cr4 = cpu::read_cr4();
        cr4 |= 1 << 7; // PGE
        if features.smep {
            cr4 |= 1 << 20; // SMEP
        }
        if features.smap {
            cr4 |= 1 << 21; // SMAP (kernel copies user data via the identity map)
        }
        cpu::write_cr4(cr4);

        // Write-protect kernel read-only mappings.
        cpu::write_cr0(cpu::read_cr0() | (1 << 16));

        cpu::write_cr3(kernel_pml4_phys());
        VMM_READY.store(true, Ordering::SeqCst);
        let _ = pdpt;
    }
}

pub fn enabled() -> bool {
    VMM_READY.load(Ordering::Relaxed)
}

pub unsafe fn flush_tlb() {
    let cr3 = cpu::read_cr3();
    cpu::write_cr3(cr3);
}

pub unsafe fn flush_page(va: u64) {
    cpu::invlpg(va);
}

pub fn table_index(va: u64, level: u32) -> usize {
    ((va >> (12 + 9 * (level - 1))) & 0x1FF) as usize
}

pub fn pml4_index(va: u64) -> usize {
    ((va >> 39) & 0x1FF) as usize
}

pub fn pdpt_index(va: u64) -> usize {
    ((va >> 30) & 0x1FF) as usize
}

pub fn pd_index(va: u64) -> usize {
    ((va >> 21) & 0x1FF) as usize
}

pub fn pt_index(va: u64) -> usize {
    ((va >> 12) & 0x1FF) as usize
}

pub fn phys_to_virt(pa: u64) -> u64 {
    // The kernel keeps a full identity map of physical memory.
    pa
}

/// Map one 4 KiB page in an arbitrary PML4, allocating intermediate tables
/// with the supplied allocator. Returns false on allocation failure.
pub unsafe fn map_page<F: FnMut() -> Option<u64>>(
    pml4_phys: u64,
    va: u64,
    pa: u64,
    flags: u64,
    mut alloc: F,
) -> bool {
    let pml4 = &mut *(phys_to_virt(pml4_phys) as *mut PageTable);
    let pml4e = &mut pml4.entries[pml4_index(va)];
    let pdpt = if *pml4e & PRESENT == 0 {
        let Some(page) = alloc() else { return false };
        zero_phys_page(page);
        *pml4e = page | PRESENT | WRITE | USER;
        &mut *(phys_to_virt(page) as *mut PageTable)
    } else {
        if *pml4e & HUGE != 0 {
            return false;
        }
        &mut *(phys_to_virt(*pml4e & 0x000F_FFFF_FFFF_F000) as *mut PageTable)
    };

    let pdpte = &mut pdpt.entries[pdpt_index(va)];
    let pd = if *pdpte & PRESENT == 0 {
        let Some(page) = alloc() else { return false };
        zero_phys_page(page);
        *pdpte = page | PRESENT | WRITE | USER;
        &mut *(phys_to_virt(page) as *mut PageTable)
    } else {
        if *pdpte & HUGE != 0 {
            return false;
        }
        &mut *(phys_to_virt(*pdpte & 0x000F_FFFF_FFFF_F000) as *mut PageTable)
    };

    let pde = &mut pd.entries[pd_index(va)];
    let pt = if *pde & PRESENT == 0 {
        let Some(page) = alloc() else { return false };
        zero_phys_page(page);
        *pde = page | PRESENT | WRITE | USER;
        &mut *(phys_to_virt(page) as *mut PageTable)
    } else {
        if *pde & HUGE != 0 {
            return false;
        }
        &mut *(phys_to_virt(*pde & 0x000F_FFFF_FFFF_F000) as *mut PageTable)
    };

    pt.entries[pt_index(va)] = pa & 0x000F_FFFF_FFFF_F000 | flags | PRESENT;
    true
}

pub unsafe fn unmap_page(pml4_phys: u64, va: u64) -> Option<u64> {
    let pml4 = &mut *(phys_to_virt(pml4_phys) as *mut PageTable);
    let pml4e = pml4.entries[pml4_index(va)];
    if pml4e & PRESENT == 0 || pml4e & HUGE != 0 {
        return None;
    }
    let pdpt = &mut *(phys_to_virt(pml4e & 0x000F_FFFF_FFFF_F000) as *mut PageTable);
    let pdpte = pdpt.entries[pdpt_index(va)];
    if pdpte & PRESENT == 0 || pdpte & HUGE != 0 {
        return None;
    }
    let pd = &mut *(phys_to_virt(pdpte & 0x000F_FFFF_FFFF_F000) as *mut PageTable);
    let pde = pd.entries[pd_index(va)];
    if pde & PRESENT == 0 || pde & HUGE != 0 {
        return None;
    }
    let pt = &mut *(phys_to_virt(pde & 0x000F_FFFF_FFFF_F000) as *mut PageTable);
    let entry = &mut pt.entries[pt_index(va)];
    if *entry & PRESENT == 0 {
        return None;
    }
    let pa = *entry & 0x000F_FFFF_FFFF_F000;
    *entry = 0;
    Some(pa)
}

/// Walk an arbitrary page table and return the leaf entry for `va`.
pub unsafe fn walk(pml4_phys: u64, va: u64) -> Option<u64> {
    let pml4 = &*(phys_to_virt(pml4_phys) as *const PageTable);
    let pml4e = pml4.entries[pml4_index(va)];
    if pml4e & PRESENT == 0 {
        return None;
    }
    let pdpt = &*(phys_to_virt(pml4e & 0x000F_FFFF_FFFF_F000) as *const PageTable);
    let pdpte = pdpt.entries[pdpt_index(va)];
    if pdpte & PRESENT == 0 {
        return None;
    }
    if pdpte & HUGE != 0 {
        return Some(pdpte);
    }
    let pd = &*(phys_to_virt(pdpte & 0x000F_FFFF_FFFF_F000) as *const PageTable);
    let pde = pd.entries[pd_index(va)];
    if pde & PRESENT == 0 {
        return None;
    }
    if pde & HUGE != 0 {
        return Some(pde);
    }
    let pt = &*(phys_to_virt(pde & 0x000F_FFFF_FFFF_F000) as *const PageTable);
    let e = pt.entries[pt_index(va)];
    if e & PRESENT == 0 {
        None
    } else {
        Some(e)
    }
}

pub unsafe fn translate(pml4_phys: u64, va: u64) -> Option<u64> {
    let e = walk(pml4_phys, va)?;
    if e & HUGE != 0 {
        Some((e & 0x000F_FFFF_FFE0_0000) | (va & 0x1F_FFFF))
    } else {
        Some((e & 0x000F_FFFF_FFFF_F000) | (va & 0xFFF))
    }
}

pub unsafe fn zero_phys_page(pa: u64) {
    core::ptr::write_bytes(phys_to_virt(pa) as *mut u8, 0, PAGE_SIZE as usize);
}

/// Map a kernel stack slot. The first page is a guard page.
pub unsafe fn map_kstack<F: FnMut() -> Option<u64>>(
    slot: usize,
    alloc: &mut F,
) -> Option<u64> {
    let base = KSTACK_BASE + slot as u64 * KSTACK_SLOT;
    for page in 1..(KSTACK_SLOT / PAGE_SIZE) {
        let pa = alloc()?;
        if !map_page(
            kernel_pml4_phys(),
            base + page * PAGE_SIZE,
            pa,
            PRESENT | WRITE | NX,
            &mut *alloc,
        ) {
            return None;
        }
    }
    Some(base + KSTACK_SLOT)
}

pub unsafe fn unmap_kstack<F: FnMut(u64)>(slot: usize, mut free: F) {
    let base = KSTACK_BASE + slot as u64 * KSTACK_SLOT;
    for page in 1..(KSTACK_SLOT / PAGE_SIZE) {
        if let Some(pa) = unmap_page(kernel_pml4_phys(), base + page * PAGE_SIZE) {
            free(pa);
        }
    }
    flush_tlb();
}
