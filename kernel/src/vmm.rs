//! Virtual memory: bootstrap identity map and page-table manipulation.

use crate::bootinfo::BootInfo;
use crate::cpu;
use crate::pmm;
use crate::sync::IrqSpinLock;
use core::arch::x86_64::__cpuid;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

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
/// Software bit: the page is owned by a shared object (memfd or the file page
/// cache), so address-space teardown must not free it.
pub const SHARED: u64 = 1 << 9;
/// Software bit: private page shared copy-on-write by `fork`.  The page is
/// read-only in every address space that maps it; a write fault copies it and
/// clears the bit.  Teardown releases one reference from the page-ref table.
pub const COW: u64 = 1 << 10;
/// Software bit: private page shared without copy-on-write (MAP_SHARED
/// anonymous).  Writes are visible in every mapping and teardown releases one
/// page-ref reference.  Never set together with COW/SHARED.
pub const REF: u64 = 1 << 11;
/// Page is owned by the VFS file page cache.  Teardown drops one cache
/// mapping reference instead of freeing the page; the cache frees it when it
/// evicts an unreferenced entry.  Shared (MAP_SHARED) cache pages also carry
/// [`SHARED`], which keeps the private-COW path away from them.
///
/// This must live in the x86-64 software-available range (bit 52..58) or a
/// safe low software bit (9..11).  Bits 12..51 are physical address bits, so
/// an earlier draft's `1<<12` silently added 4 KiB to every cache PTE.
pub const CACHE: u64 = 1 << 52;
pub const NX: u64 = 1 << 63;

/// Design ceiling for the identity map and the PMM: 64 GiB.
pub const PHYS_MAX: u64 = 64 * 1024 * 1024 * 1024;
/// Physical memory below this boundary is mapped with 2 MiB pages.
pub const LOW_MAP_END: u64 = 8 * 1024 * 1024 * 1024;
/// Large-page granularity in long mode: one PDE.PS covers 2 MiB.
pub const HUGE_2M: u64 = 2 * 1024 * 1024;

/// Scratch virtual window used only by the huge-page benchmark to build a
/// deliberate 4 KiB control mapping of the same physical pages.  PML4[288] is
/// otherwise unused (kernel stacks live in PML4[256], device windows start at
/// PML4[384]).
pub const ALIAS_BASE: u64 = 0xFFFF_9000_0000_0000;
/// The alias window is 512 GiB; the benchmark never asks for more than 256 MiB.
pub const ALIAS_LIMIT: u64 = 512 * 1024 * 1024 * 1024;

#[repr(C, align(4096))]
pub struct PageTable {
    pub entries: [u64; 512],
}

static mut PML4: PageTable = PageTable { entries: [0; 512] };
static mut PDPT: PageTable = PageTable { entries: [0; 512] };
static mut PDS: [PageTable; 8] = [const { PageTable { entries: [0; 512] } }; 8];

/// True once `init_high` used 1 GiB pages for 8..64 GiB.  Otherwise 56
/// dynamically allocated PDs provide 2 MiB pages for the same range.
static USE_1G_PAGES: AtomicBool = AtomicBool::new(false);

static mut KSTACK_PDPT: PageTable = PageTable { entries: [0; 512] };
static mut KSTACK_PD: PageTable = PageTable { entries: [0; 512] };

/// PCID hardware is enabled on every CPU (CPUID PCID+INVPCID, CR4.PCIDE).
static PCID_HW: AtomicBool = AtomicBool::new(false);
/// Use PCID tags on CR3 switches.  Turning this off keeps PCIDE enabled but
/// flushes all contexts per switch; the context-switch benchmark uses it to
/// compare tagged and untagged switches on the same boot.
static PCID_TAGGING: AtomicBool = AtomicBool::new(true);
/// Bumped on every tagging-mode transition so each CPU rewrites CR3 with the
/// correct tag even when the PML4 base did not change.
static PCID_EPOCH: AtomicU32 = AtomicU32::new(0);
static NEXT_PCID: AtomicU32 = AtomicU32::new(0);

#[derive(Clone, Copy)]
struct PcidSlot {
    pml4: u64,
    pcid: u16,
    refs: u16,
}

/// One slot per task reference, plus headroom for execve (the old and new
/// image of the same task coexist for one syscall).
static mut PCID_SLOTS: [PcidSlot; MAX_TASKS + 4] =
    [PcidSlot { pml4: 0, pcid: 0, refs: 0 }; MAX_TASKS + 4];
/// Assignment/release run from spawn, exec and reap on different CPUs.
static PCID_LOCK: IrqSpinLock = IrqSpinLock::new();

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

/// Build the low 8 GiB identity map using 2 MiB pages and switch to it.
/// `init_high` (called after the PMM is ready) extends it to `PHYS_MAX`.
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

        // Enable page-size extensions (PSE is architecturally required for
        // 2 MiB pages in PAE mode; long mode uses PS regardless, but setting
        // it keeps the feature check honest) and global pages.
        let mut cr4 = cpu::read_cr4();
        if unsafe { __cpuid(1) }.edx & (1 << 3) != 0 {
            cr4 |= 1 << 4; // PSE
        }
        cr4 |= 1 << 7; // PGE
        if features.smep {
            cr4 |= 1 << 20; // SMEP
        }
        if features.smap {
            cr4 |= 1 << 21; // SMAP (kernel copies user data via the identity map)
            unsafe { crate::cpu::SMAP_ACTIVE = 1 };
        }
        // PCID needs a way to invalidate one context without dropping all
        // others; require INVPCID as well so the fallback is never ambiguous.
        let pcid_ok = features.pcid && features.invpcid;
        if pcid_ok {
            cr4 |= 1 << 17; // PCIDE
        }
        cpu::write_cr4(cr4);
        PCID_HW.store(pcid_ok, Ordering::SeqCst);

        // Write-protect kernel read-only mappings.
        cpu::write_cr0(cpu::read_cr0() | (1 << 16));

        if pcid_ok {
            cpu::write_cr3_pcid(kernel_pml4_phys(), 0);
        } else {
            cpu::write_cr3(kernel_pml4_phys());
        }
        VMM_READY.store(true, Ordering::SeqCst);
        let _ = pdpt;
    }
}

/// Extend the identity map from 8 GiB to `PHYS_MAX` (64 GiB) in the same
/// low PDPT.  Uses 1 GiB pages when CPUID.80000001H:EDX.PDPE1GB and CR4.PSE
/// are both available, otherwise allocates 56 page directories from the PMM
/// and maps 2 MiB pages.  Must run after `pmm::init` (the slow path needs a
/// page allocator) and before anything allocates memory above 8 GiB.
pub fn init_high() -> Result<(), &'static str> {
    if !VMM_READY.load(Ordering::Relaxed) {
        return Err("vmm::init_high before vmm::init");
    }
    let ext_max = unsafe { __cpuid(0x8000_0000) }.eax;
    let has_1g = ext_max >= 0x8000_0001
        && unsafe { __cpuid(0x8000_0001) }.edx & (1 << 26) != 0;
    let pse = unsafe { cpu::read_cr4() } & (1 << 4) != 0;
    let use_1g = has_1g && pse;

    unsafe {
        let pdpt = &mut *core::ptr::addr_of_mut!(PDPT);
        let first = (LOW_MAP_END / (1024 * 1024 * 1024)) as usize; // 8
        let last = (PHYS_MAX / (1024 * 1024 * 1024)) as usize; // 64
        if use_1g {
            for i in first..last {
                pdpt.entries[i] =
                    ((i as u64) << 30) | PRESENT | WRITE | GLOBAL | HUGE;
            }
        } else {
            for i in first..last {
                let pd_pa = pmm::alloc_zeroed_page_below(LOW_MAP_END)
                    .ok_or("no page for identity-map page directory")?;
                let pd = &mut *(phys_to_virt(pd_pa) as *mut PageTable);
                let gib = (i as u64) << 30;
                for j in 0..512 {
                    pd.entries[j] = (gib + (j as u64) * 2 * 1024 * 1024)
                        | PRESENT
                        | WRITE
                        | GLOBAL
                        | HUGE;
                }
                pdpt.entries[i] = pd_pa | PRESENT | WRITE;
            }
        }
        USE_1G_PAGES.store(use_1g, Ordering::Relaxed);
        flush_tlb();
    }
    Ok(())
}

/// True if the 8..64 GiB identity map uses 1 GiB pages.
pub fn uses_1g_pages() -> bool {
    USE_1G_PAGES.load(Ordering::Relaxed)
}

/// True when the CPU advertises PSE and the kernel enabled it.  Long mode
/// itself makes PDE.PS a 2 MiB page; the CPUID/CR4 pair is still the
/// architecturally honest test and matches the mapping built by `init`.
pub fn huge_2m_supported() -> bool {
    let pse = unsafe { __cpuid(1) }.edx & (1 << 3) != 0;
    let cr4_pse = unsafe { cpu::read_cr4() } & (1 << 4) != 0;
    pse && cr4_pse
}

/// Ensure `[pa, pa+len)` is covered by huge leaves in the kernel identity
/// map, installing missing 2 MiB PDEs below 8 GiB.  Returns false if the
/// range is unaligned, out of range, or already mapped with 4 KiB pages
/// (never rewrite a live 4 KiB mapping from here).
///
/// `init`/`init_high` already build this map with 2 MiB pages below 8 GiB and
/// 1 GiB or 2 MiB pages above it, so normally this is a verification walk.
pub fn ensure_identity_huge_2m(pa: u64, len: u64) -> bool {
    if len == 0 {
        return true;
    }
    if pa & (HUGE_2M - 1) != 0 {
        return false;
    }
    let end = match pa.checked_add(len) {
        Some(e) if e <= PHYS_MAX => e,
        _ => return false,
    };
    let mut changed = false;
    unsafe {
        let pml4 = &mut *core::ptr::addr_of_mut!(PML4);
        if pml4.entries[0] & PRESENT == 0 || pml4.entries[0] & HUGE != 0 {
            return false;
        }
        let pdpt_va = pml4.entries[0] & 0x000F_FFFF_FFFF_F000;
        let pdpt = &mut *(phys_to_virt(pdpt_va) as *mut PageTable);
        let mut addr = pa;
        while addr < end {
            let gib = (addr >> 30) as usize;
            let pi = pdpt_index(addr);
            if addr < LOW_MAP_END {
                if pi >= 8 {
                    return false;
                }
                let pd = &mut *core::ptr::addr_of_mut!(PDS[gib]);
                let pde = &mut pd.entries[pd_index(addr)];
                if *pde & PRESENT == 0 {
                    *pde = addr | PRESENT | WRITE | GLOBAL | HUGE;
                    changed = true;
                } else if *pde & HUGE == 0 {
                    return false;
                }
            } else {
                let pdpte = &mut pdpt.entries[pi];
                if *pdpte & PRESENT == 0 {
                    return false;
                }
                if *pdpte & HUGE != 0 {
                    // A 1 GiB leaf covers this 2 MiB chunk.
                } else if USE_1G_PAGES.load(Ordering::Relaxed) {
                    return false;
                } else {
                    let pd = &mut *(phys_to_virt(*pdpte & 0x000F_FFFF_FFFF_F000)
                        as *mut PageTable);
                    let pde = pd.entries[pd_index(addr)];
                    if pde & PRESENT == 0 || pde & HUGE == 0 {
                        return false;
                    }
                }
            }
            addr = (addr & !(HUGE_2M - 1)) + HUGE_2M;
        }
        if changed {
            flush_tlb();
        }
    }
    true
}

/// True when the identity map uses a huge leaf for every 2 MiB chunk that
/// covers `[pa, pa+len)`.  Read-only verification helper for benchmarks and
/// the huge heap path.
pub fn identity_huge_2m_range(pa: u64, len: u64) -> bool {
    if len == 0 {
        return true;
    }
    let end = match pa.checked_add(len) {
        Some(e) if e <= PHYS_MAX => e,
        _ => return false,
    };
    let pml4_phys = kernel_pml4_phys();
    let mut addr = pa & !(HUGE_2M - 1);
    while addr < end {
        match unsafe { walk(pml4_phys, addr) } {
            Some(e) if e & PRESENT != 0 && e & HUGE != 0 => {}
            _ => return false,
        }
        addr += HUGE_2M;
    }
    true
}

/// Map `[va, va+len)` as 4 KiB supervisor pages onto `[pa, pa+len)`.  This is
/// benchmark scaffolding for an apples-to-apples huge-vs-4K comparison; the
/// window is reserved by `ALIAS_BASE`/`ALIAS_LIMIT` and PML4[288] is not used
/// by any other kernel subsystem.
pub unsafe fn map_alias_4k(va: u64, pa: u64, len: u64) -> bool {
    if len == 0
        || va < ALIAS_BASE
        || pa % PAGE_SIZE != 0
        || len % PAGE_SIZE != 0
        || va
            .checked_add(len)
            .map_or(true, |e| e > ALIAS_BASE + ALIAS_LIMIT)
        || pa.checked_add(len).map_or(true, |e| e > PHYS_MAX)
    {
        return false;
    }
    let mut off = 0u64;
    while off < len {
        if !map_page(
            kernel_pml4_phys(),
            va + off,
            pa + off,
            PRESENT | WRITE | NX,
            || pmm::alloc_zeroed_page(),
        ) {
            // Roll back the partial mapping without releasing the page tables;
            // they are reused by the next alias mapping.
            while off > 0 {
                off -= PAGE_SIZE;
                unmap_page(kernel_pml4_phys(), va + off);
            }
            flush_tlb();
            return false;
        }
        off += PAGE_SIZE;
    }
    flush_tlb();
    true
}

/// Drop the leaf entries of a 4 KiB alias mapping.  The (bounded) intermediate
/// page tables stay in PML4[288] so repeated benchmark runs do not churn the
/// PMM; the whole window is left empty and no other code uses PML4[288].
pub unsafe fn unmap_alias_4k(va: u64, len: u64) {
    let mut off = 0u64;
    while off < len {
        unmap_page(kernel_pml4_phys(), va + off);
        off += PAGE_SIZE;
    }
    flush_tlb();
}

pub fn enabled() -> bool {
    VMM_READY.load(Ordering::Relaxed)
}

/// Flush this CPU's TLB.  Safe from IPI context and with interrupts off.
pub unsafe fn flush_tlb() {
    if pcid_hw() {
        // With CR4.PCIDE=1, MOV to CR3 does not invalidate anything; a full
        // flush must use INVPCID type 2 (global pages included).
        cpu::invpcid_all();
    } else {
        let cr3 = cpu::read_cr3();
        cpu::write_cr3(cr3);
    }
}

pub unsafe fn flush_page(va: u64) {
    cpu::invlpg(va);
}

/// True when CR4.PCIDE is enabled on this CPU and the CPU has INVPCID.
pub fn pcid_hw() -> bool {
    PCID_HW.load(Ordering::Relaxed)
}

/// True when CR3 switches should carry per-address-space PCID tags.
pub fn pcid_tagging() -> bool {
    pcid_hw() && PCID_TAGGING.load(Ordering::Relaxed)
}

/// Runtime switch for the benchmark.  Turning tagging off keeps PCIDE set
/// but makes the scheduler write PCID 0 and invalidate all contexts on every
/// switch (the pre-PCID behaviour).  Both transitions flush the local TLB;
/// every CPU bumps its own epoch before its next switch.
pub unsafe fn pcid_set_tagging(on: bool) {
    if !pcid_hw() {
        return;
    }
    cpu::invpcid_all();
    PCID_TAGGING.store(on, Ordering::SeqCst);
    PCID_EPOCH.fetch_add(1, Ordering::SeqCst);
}

/// Monotonic id of the current tagging policy.
pub fn pcid_epoch() -> u32 {
    PCID_EPOCH.load(Ordering::Relaxed)
}

/// Record one reference from `pml4` to a unique nonzero PCID.  Address spaces
/// that share a PML4 (CLONE_VM threads/vfork) share the PCID and bump its
/// refcount.  Returns 0 when PCID is unavailable, or `None` when the table is
/// full.  Ring-3 address spaces run on CPU 0, so the chosen tag is only ever
/// installed there; the allocator itself is global because processes can be
/// created/reaped from any CPU.
pub unsafe fn pcid_assign(pml4: u64) -> Option<u16> {
    if !pcid_hw() || pml4 == 0 {
        return Some(0);
    }
    let _g = PCID_LOCK.lock();
    let mut result = None;
    for s in PCID_SLOTS.iter_mut() {
        if s.refs != 0 && s.pml4 == pml4 {
            s.refs += 1;
            result = Some(s.pcid);
            break;
        }
    }
    if result.is_none() {
        let free = PCID_SLOTS.iter().position(|s| s.refs == 0);
        if let Some(i) = free {
            let mut chosen = 0u16;
            for _ in 0..4095 {
                let n = NEXT_PCID.fetch_add(1, Ordering::Relaxed);
                let cand = ((n % 4095) + 1) as u16;
                let used = PCID_SLOTS.iter().any(|s| s.refs != 0 && s.pcid == cand);
                if !used {
                    chosen = cand;
                    break;
                }
            }
            if chosen != 0 {
                // A recycled PCID may still hold translations for its previous
                // address space.  They must not survive into the new PML4.
                cpu::invpcid_single(chosen);
                PCID_SLOTS[i] = PcidSlot {
                    pml4,
                    pcid: chosen,
                    refs: 1,
                };
                result = Some(chosen);
            }
        }
    }
    result
}

/// Drop one reference; the last one retires the PCID and invalidates it so a
/// later page-table page reuse cannot expose stale translations.  User
/// address spaces are pinned to CPU 0, which is the CPU that ran them; the
/// A18 TLB shootdown covers shared kernel mappings separately.
pub unsafe fn pcid_release(pml4: u64) {
    if !pcid_hw() || pml4 == 0 {
        return;
    }
    let _g = PCID_LOCK.lock();
    let mut freed = 0u16;
    for s in PCID_SLOTS.iter_mut() {
        if s.refs != 0 && s.pml4 == pml4 {
            s.refs -= 1;
            if s.refs == 0 {
                freed = s.pcid;
                s.pml4 = 0;
                s.pcid = 0;
            }
            break;
        }
    }
    if freed != 0 {
        cpu::invpcid_single(freed);
    }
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
    // A live address space may have cached a not-present entry for this VA.
    // Kernel-stack mappings are also visible through every Linux PML4 because
    // PML4[256] points at the shared kernel stack tables, so invalidate for
    // the current context in both cases.
    let cur = cpu::read_cr3_base();
    if pml4_phys == cur || pml4_phys == kernel_pml4_phys() {
        cpu::invlpg(va);
    }
    if pml4_phys == kernel_pml4_phys() && pcid_hw() && cur != kernel_pml4_phys() {
        // The kernel stack tables are shared by every user PML4.  A user
        // context is current, so PCID 0 may hold a stale translation for
        // this slot from an earlier kernel task; drop the kernel context.
        cpu::invpcid_single(0);
    }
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
    let cur = cpu::read_cr3_base();
    if pml4_phys == cur || pml4_phys == kernel_pml4_phys() {
        cpu::invlpg(va);
    }
    if pml4_phys == kernel_pml4_phys() && pcid_hw() && cur != kernel_pml4_phys() {
        // Shared kernel stack table: see map_page.
        cpu::invpcid_single(0);
    }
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

/// Initial `%rsp` of kernel-stack slot `slot`: one past the slot's last
/// mapped page.  (`KSTACK_BASE + slot * KSTACK_SLOT` is the slot base, i.e.
/// the guard page, and must not be handed to a task.)
pub fn kstack_top(slot: usize) -> u64 {
    KSTACK_BASE + (slot as u64 + 1) * KSTACK_SLOT
}

/// Clear a mapped kernel-stack slot.  Page 0 of the slot is the guard page
/// and is never mapped.  Used before a cached slot is handed to a new task:
/// the PTEs stay in place (no TLB shootdown), but the previous task's frames
/// must not be readable by the new one.  The caller serialises the slot (the
/// scheduler lock) and must not clear a stack that a CPU is running on.
pub unsafe fn kstack_clear(slot: usize) {
    let base = KSTACK_BASE + slot as u64 * KSTACK_SLOT;
    core::ptr::write_bytes(
        (base + PAGE_SIZE) as *mut u8,
        0,
        (KSTACK_SLOT - PAGE_SIZE) as usize,
    );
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
