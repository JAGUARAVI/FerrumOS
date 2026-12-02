//! Virtual memory: bootstrap identity map and page-table manipulation.

use crate::bootinfo::BootInfo;
use crate::cpu;
use crate::pmm;
use crate::sync::IrqLock;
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
/// Software bit: a private *read-only* page shared by native `fork`.  Teardown
/// drops one frame reference like [`COW`], but a write fault is a genuine
/// protection violation (there is no writable copy to break).  Separating the
/// two states is what lets text segments be shared without ever becoming
/// writable through the COW fault path.
pub const COW_RO: u64 = 1 << 53;
/// Software bit: a native anonymous mapping page that has no backing frame
/// yet.  The PTE is not present; a first read/write faults and allocates one
/// zeroed frame.  This keeps `mmap`, `brk` growth and thread stacks cheap
/// without per-page metadata: the flags live in the PTE itself.
pub const ZERO: u64 = 1 << 54;
/// Software bit: a native `PROT_NONE` guard page.  The PTE is not present and
/// has no frame; any access faults and is delivered as a real protection
/// violation (thread-stack overflow guard).
pub const GUARD: u64 = 1 << 55;
/// Software bit: Linux anonymous page parked in a swap slot.  The leaf is
/// deliberately **not present**; bits 12..43 hold the slot index and bits
/// 44..47 the swap-area index.  A demand-zero, guard or absent leaf never has
/// this bit, so the page-fault and teardown paths can tell a swap entry from
/// every other non-present marker.  Linux-only; native PTE markers are
/// `ZERO`/`GUARD`.
pub const SWAP: u64 = 1 << 56;
/// Software bit: this leaf belongs to a `memfd_secret` object.  The physical
/// page has no identity-map alias, so `fork` must not copy the leaf and the
/// generic user-copy path must reach it through the secret scratch mapping.
pub const SECRET: u64 = 1 << 57;
/// Protection-key field in a leaf PTE (bits 59..62).
pub const PKEY_MASK: u64 = 0xf << 59;
pub const NX: u64 = 1 << 63;

const ADDR_MASK: u64 = 0x000F_FFFF_FFFF_F000;

/// Result of cloning a native address space for `fork`.  Every value is
/// measured, so probes can prove the clone shared pages instead of copying
/// them.
#[derive(Clone, Copy)]
pub struct ForkSpace {
    pub pml4: u64,
    /// Fresh vDSO page owned by the child (the identity fields differ).
    pub vdso_pa: u64,
    /// Writable private leaves now shared copy-on-write.
    pub pages_cow: u64,
    /// Read-only private leaves shared by reference.
    pub pages_ro: u64,
    /// Leaves whose physical page belongs to an object (memfd/DRM/page cache).
    pub pages_shared: u64,
    /// Demand-zero leaves (no frame yet).
    pub pages_lazy: u64,
    /// Newly allocated intermediate page-table pages (not data pages).
    pub tables: u64,
}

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

/// Per-CPU, supervisor-only scratch window used to reach `memfd_secret` pages
/// that deliberately have no direct-map alias.  PML4[352] is unused by every
/// other subsystem; one 2 MiB page table holds one 4 KiB slot per CPU.
pub const SECRET_SCRATCH_BASE: u64 = 0xFFFF_B000_0000_0000;
/// PML4 index of the scratch window.
pub const SECRET_SCRATCH_PML4: usize = 352;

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
///
/// The slots live inside the lock that serialises them; assignment/release run
/// from spawn, exec and reap on different CPUs, so the association must be a
/// type rather than a comment.  `IrqLock` also keeps the lock's IRQ-off
/// discipline, which matters because `pcid_for` is reached from the TLB
/// shootdown path.
static PCID_SLOTS: IrqLock<[PcidSlot; MAX_TASKS + 4]> =
    IrqLock::new([PcidSlot { pml4: 0, pcid: 0, refs: 0 }; MAX_TASKS + 4]);

pub const KSTACK_BASE: u64 = 0xFFFF_8000_0000_0000;
pub const KSTACK_SLOT: u64 = 64 * 1024;
/// Keep in step with `sched::MAX_TASKS`: this is the kernel-stack slot count.
/// 320 slots span 20 MiB above `KSTACK_BASE`, well below `ALIAS_BASE`.
pub const MAX_TASKS: usize = super::sched::MAX_TASKS;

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
        if features.pku {
            cr4 |= 1 << 22; // PKE; pkey::init_cpu installs the init PKRU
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

/// Split the kernel identity map for every 2 MiB block covering
/// `[pa, pa+len)` into 4 KiB supervisor pages.  The fresh page tables are
/// filled with identity `PRESENT|WRITE|GLOBAL|NX` leaves, so the range becomes
/// writable but non-executable; callers that need executable text change the
/// individual leaf flags afterwards.
///
/// Only the low 8 GiB region (the `PDS` array) is supported: loadable modules
/// are allocated below 1 GiB where the Linux PML4 also uses 2 MiB leaves.
/// Idempotent.  Returns false for unaligned/out-of-range requests or when a
/// page-table allocation fails.
pub unsafe fn split_identity_2m_range(pa: u64, len: u64) -> bool {
    if len == 0 || pa & (HUGE_2M - 1) != 0 || len & (HUGE_2M - 1) != 0 {
        return false;
    }
    let end = match pa.checked_add(len) {
        Some(e) if e <= LOW_MAP_END => e,
        _ => return false,
    };
    let pml4 = &mut *core::ptr::addr_of_mut!(PML4);
    if pml4.entries[0] & PRESENT == 0 || pml4.entries[0] & HUGE != 0 {
        return false;
    }
    let mut addr = pa;
    while addr < end {
        let gib = (addr >> 30) as usize;
        if gib >= 8 {
            return false;
        }
        let pd = &mut *core::ptr::addr_of_mut!(PDS[gib]);
        let pde = &mut pd.entries[pd_index(addr)];
        if *pde & PRESENT == 0 {
            return false;
        }
        if *pde & HUGE != 0 {
            let Some(pt_pa) = pmm::alloc_zeroed_page() else {
                return false;
            };
            let pt = &mut *(phys_to_virt(pt_pa) as *mut PageTable);
            let base = addr & !(HUGE_2M - 1);
            for (j, entry) in pt.entries.iter_mut().enumerate() {
                *entry = (base + (j as u64) * PAGE_SIZE)
                    | PRESENT
                    | WRITE
                    | GLOBAL
                    | NX;
            }
            *pde = pt_pa | PRESENT | WRITE;
            flush_tlb();
        }
        addr = (addr & !(HUGE_2M - 1)) + HUGE_2M;
    }
    true
}

/// Physical address of the split 4 KiB page table that covers `pa` in the
/// kernel identity map, or `None` when the block is still a 2 MiB leaf.
/// Linux PML4 construction uses this to share the module arena's leaf table
/// with the kernel instead of duplicating it, so load/unload permission
/// changes are visible in every address space.
pub unsafe fn identity_pt_if_split(pa: u64) -> Option<u64> {
    if pa >= LOW_MAP_END {
        return None;
    }
    let pml4 = &mut *core::ptr::addr_of_mut!(PML4);
    if pml4.entries[0] & PRESENT == 0 || pml4.entries[0] & HUGE != 0 {
        return None;
    }
    let pd = &mut *core::ptr::addr_of_mut!(PDS[(pa >> 30) as usize]);
    let e = pd.entries[pd_index(pa)];
    if e & PRESENT == 0 || e & HUGE != 0 {
        return None;
    }
    Some(e & 0x000F_FFFF_FFFF_F000)
}

/// Rewrite one 4 KiB leaf of the kernel identity map.  The block must already
/// have been split by [`split_identity_2m_range`].  The physical address is
/// preserved and `flags` replaces the old permission bits.
pub unsafe fn set_identity_4k(pa: u64, flags: u64) -> bool {
    if pa >= LOW_MAP_END {
        return false;
    }
    let pml4 = &mut *core::ptr::addr_of_mut!(PML4);
    if pml4.entries[0] & PRESENT == 0 || pml4.entries[0] & HUGE != 0 {
        return false;
    }
    let pd = &mut *core::ptr::addr_of_mut!(PDS[(pa >> 30) as usize]);
    let pde = pd.entries[pd_index(pa)];
    if pde & PRESENT == 0 || pde & HUGE != 0 {
        return false;
    }
    let pt = &mut *(phys_to_virt(pde & 0x000F_FFFF_FFFF_F000) as *mut PageTable);
    pt.entries[pt_index(pa)] = (pa & 0x000F_FFFF_FFFF_F000) | flags | PRESENT;
    true
}

/// Remove one 4 KiB leaf from the kernel identity map.  The covering 2 MiB
/// block must already be split; the leaf becomes non-present and the current
/// CPU's TLB entry is dropped.  Used only at boot to quarantine the
/// `memfd_secret` pool before any other CPU or user task exists.
pub unsafe fn clear_identity_4k(pa: u64) -> bool {
    if pa >= LOW_MAP_END {
        return false;
    }
    let pml4 = &mut *core::ptr::addr_of_mut!(PML4);
    if pml4.entries[0] & PRESENT == 0 || pml4.entries[0] & HUGE != 0 {
        return false;
    }
    let pd = &mut *core::ptr::addr_of_mut!(PDS[(pa >> 30) as usize]);
    let pde = pd.entries[pd_index(pa)];
    if pde & PRESENT == 0 || pde & HUGE != 0 {
        return false;
    }
    let pt = &mut *(phys_to_virt(pde & 0x000F_FFFF_FFFF_F000) as *mut PageTable);
    let slot = &mut pt.entries[pt_index(pa)];
    if *slot & PRESENT == 0 {
        return false;
    }
    *slot = 0;
    cpu::invlpg(pa & !0xfff);
    true
}

/// Allocate the shared scratch page tables and publish PML4[352] in the kernel
/// map.  Every Linux PML4 copies this entry, so one leaf mapping is visible in
/// all address spaces; only the owning CPU's slot is ever used, with
/// interrupts disabled.
pub fn init_secret_window() -> bool {
    unsafe {
        let Some(pdpt) = pmm::alloc_zeroed_page() else { return false };
        let Some(pd) = pmm::alloc_zeroed_page() else { return false };
        let Some(pt) = pmm::alloc_zeroed_page() else { return false };
        let p = &mut *(phys_to_virt(pdpt) as *mut PageTable);
        p.entries[0] = pd | PRESENT | WRITE;
        let p2 = &mut *(phys_to_virt(pd) as *mut PageTable);
        p2.entries[0] = pt | PRESENT | WRITE;
        let p4 = &mut *core::ptr::addr_of_mut!(PML4);
        p4.entries[SECRET_SCRATCH_PML4] = pdpt | PRESENT | WRITE;
        true
    }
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
    let mut slots = PCID_SLOTS.lock();
    let mut result = None;
    for s in slots.iter_mut() {
        if s.refs != 0 && s.pml4 == pml4 {
            s.refs += 1;
            result = Some(s.pcid);
            break;
        }
    }
    if result.is_none() {
        let free = slots.iter().position(|s| s.refs == 0);
        if let Some(i) = free {
            let mut chosen = 0u16;
            for _ in 0..4095 {
                let n = NEXT_PCID.fetch_add(1, Ordering::Relaxed);
                let cand = ((n % 4095) + 1) as u16;
                let used = slots.iter().any(|s| s.refs != 0 && s.pcid == cand);
                if !used {
                    chosen = cand;
                    break;
                }
            }
            if chosen != 0 {
                // A recycled PCID may still hold translations for its previous
                // address space.  They must not survive into the new PML4.
                cpu::invpcid_single(chosen);
                slots[i] = PcidSlot {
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

/// PCID currently assigned to `pml4`, or 0 when the address space has no
/// tagged context.  Reverse-map reclaim uses this to invalidate translations
/// for a non-current address space: with PCID tagging enabled a plain
/// `invlpg` clears only the current CR3 tag, so clearing a PTE in another
/// process's page table would otherwise leave a stale translation in that
/// process's TLB context.
pub unsafe fn pcid_for(pml4: u64) -> u16 {
    if !pcid_hw() || pml4 == 0 {
        return 0;
    }
    let slots = PCID_SLOTS.lock();
    for s in slots.iter() {
        if s.refs != 0 && s.pml4 == pml4 {
            return s.pcid;
        }
    }
    0
}

/// Drop one reference; the last one retires the PCID and invalidates it so a
/// later page-table page reuse cannot expose stale translations.  User
/// address spaces are pinned to CPU 0, which is the CPU that ran them; the
/// A18 TLB shootdown covers shared kernel mappings separately.
pub unsafe fn pcid_release(pml4: u64) {
    if !pcid_hw() || pml4 == 0 {
        return;
    }
    let mut slots = PCID_SLOTS.lock();
    let mut freed = 0u16;
    for s in slots.iter_mut() {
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

/// Pointer to the live leaf PTE for `va` in a user PML4.  Returns `None` for
/// an absent hierarchy, a supervisor-only entry, or a huge leaf: native user
/// address spaces only use 4 KiB user leaves, and rewriting a page-table entry
/// in place is what makes the COW break a single 8-byte store.
pub unsafe fn leaf_pte_ptr(pml4_phys: u64, va: u64) -> Option<*mut u64> {
    let pml4 = &mut *(phys_to_virt(pml4_phys) as *mut PageTable);
    let e4 = pml4.entries[pml4_index(va)];
    if e4 & PRESENT == 0 || e4 & USER == 0 || e4 & HUGE != 0 {
        return None;
    }
    let pdpt = &mut *(phys_to_virt(e4 & ADDR_MASK) as *mut PageTable);
    let e3 = pdpt.entries[pdpt_index(va)];
    if e3 & PRESENT == 0 || e3 & USER == 0 || e3 & HUGE != 0 {
        return None;
    }
    let pd = &mut *(phys_to_virt(e3 & ADDR_MASK) as *mut PageTable);
    let e2 = pd.entries[pd_index(va)];
    if e2 & PRESENT == 0 || e2 & USER == 0 || e2 & HUGE != 0 {
        return None;
    }
    let pt = &mut *(phys_to_virt(e2 & ADDR_MASK) as *mut PageTable);
    Some(&mut pt.entries[pt_index(va)] as *mut u64)
}

/// Materialise one native demand-zero leaf: allocate a zeroed frame and make
/// the same PTE present with its stored permissions.
pub unsafe fn materialize_zero_page(pte: *mut u64, va: u64) -> bool {
    let old = *pte;
    if old & PRESENT != 0 || old & ZERO == 0 {
        return false;
    }
    let Some(pa) = pmm::alloc_zeroed_page() else {
        return false;
    };
    *pte = pa | ((old & !ADDR_MASK & !ZERO) | PRESENT);
    cpu::invlpg(va & !0xfff);
    true
}

/// Return the leaf PTE slot for `va`, allocating missing intermediate tables.
unsafe fn ensure_leaf_ptr<F: FnMut() -> Option<u64>>(
    pml4_phys: u64,
    va: u64,
    alloc: &mut F,
) -> Option<*mut u64> {
    let pml4 = &mut *(phys_to_virt(pml4_phys) as *mut PageTable);
    let pml4e = &mut pml4.entries[pml4_index(va)];
    let pdpt = if *pml4e & PRESENT == 0 {
        let page = alloc()?;
        zero_phys_page(page);
        *pml4e = page | PRESENT | WRITE | USER;
        &mut *(phys_to_virt(page) as *mut PageTable)
    } else {
        if *pml4e & HUGE != 0 {
            return None;
        }
        &mut *(phys_to_virt(*pml4e & ADDR_MASK) as *mut PageTable)
    };
    let pdpte = &mut pdpt.entries[pdpt_index(va)];
    let pd = if *pdpte & PRESENT == 0 {
        let page = alloc()?;
        zero_phys_page(page);
        *pdpte = page | PRESENT | WRITE | USER;
        &mut *(phys_to_virt(page) as *mut PageTable)
    } else {
        if *pdpte & HUGE != 0 {
            return None;
        }
        &mut *(phys_to_virt(*pdpte & ADDR_MASK) as *mut PageTable)
    };
    let pde = &mut pd.entries[pd_index(va)];
    let pt = if *pde & PRESENT == 0 {
        let page = alloc()?;
        zero_phys_page(page);
        *pde = page | PRESENT | WRITE | USER;
        &mut *(phys_to_virt(page) as *mut PageTable)
    } else {
        if *pde & HUGE != 0 {
            return None;
        }
        &mut *(phys_to_virt(*pde & ADDR_MASK) as *mut PageTable)
    };
    Some(&mut pt.entries[pt_index(va)] as *mut u64)
}

/// Eager native anonymous range: allocate and zero one frame per page and
/// install it.  The leaf was non-present, and any translation for a previous
/// mapping of the same VA was invalidated by `unmap_page`/`release_user_page`
/// (or belongs to a fresh PML4), so no per-page `invlpg` is needed.  This is
/// the fast path for `mmap`, `brk` growth and the initial stack.
pub unsafe fn map_eager_range(
    pml4_phys: u64,
    va: u64,
    size: u64,
    writable: bool,
    exec: bool,
) -> bool {
    if size == 0 {
        return true;
    }
    let Some(end) = va.checked_add(size) else {
        return false;
    };
    let mut flags = PRESENT | USER | NX;
    if writable {
        flags |= WRITE;
    }
    if exec {
        flags &= !NX;
    }
    let start = va & !0xfff;
    let end = (end + 0xfff) & !0xfff;
    let mut p = start;
    while p < end {
        let Some(pte) = ensure_leaf_ptr(pml4_phys, p, &mut || pmm::alloc_zeroed_page()) else {
            return false;
        };
        if *pte & PRESENT != 0 {
            return false;
        }
        let Some(pa) = pmm::alloc_zeroed_page() else {
            return false;
        };
        *pte = pa | flags;
        p += PAGE_SIZE;
    }
    true
}

/// Install `[va, va+size)` as native demand-zero user pages.  Only the page
/// tables are allocated; the first user or kernel access materialises a
/// zeroed frame.  Refuses to overwrite a live mapping.
pub unsafe fn map_zero_range(
    pml4_phys: u64,
    va: u64,
    size: u64,
    writable: bool,
    exec: bool,
) -> bool {
    if size == 0 {
        return true;
    }
    let Some(end) = va.checked_add(size) else {
        return false;
    };
    let mut flags = USER | NX | ZERO;
    if writable {
        flags |= WRITE;
    }
    if exec {
        flags &= !NX;
    }
    let start = va & !0xfff;
    let end = (end + 0xfff) & !0xfff;
    let mut p = start;
    while p < end {
        let Some(pte) = ensure_leaf_ptr(pml4_phys, p, &mut || pmm::alloc_zeroed_page()) else {
            return false;
        };
        if *pte & PRESENT != 0 {
            return false;
        }
        *pte = flags;
        p += PAGE_SIZE;
    }
    true
}

/// Break one native COW leaf: allocate a private page, copy the old contents
/// and install it writable.  Returns false when the entry is not a writable
/// COW page (a read-only [`COW_RO`] share or a genuine protection fault).
///
/// This runs in the page-fault path and from the kernel copy helpers, so it
/// takes no scheduler lock and allocates at most one page.  The old page is
/// released with `frame::ref_drop`, which frees it only when this mapping was
/// the last one.
pub unsafe fn break_cow_page(pml4_phys: u64, va: u64) -> bool {
    let Some(pte) = leaf_pte_ptr(pml4_phys, va & !0xfff) else {
        return false;
    };
    break_cow_pte(pte, va & !0xfff)
}

/// COW break for a caller that already holds the leaf PTE pointer, avoiding a
/// second page-table walk in the fault path.
unsafe fn break_cow_pte(pte: *mut u64, va: u64) -> bool {
    let old = *pte;
    if old & PRESENT == 0 || old & COW == 0 || old & WRITE != 0 {
        return false;
    }
    let old_pa = old & ADDR_MASK;
    // The whole page is overwritten by the copy, so the zeroing pass of
    // alloc_zeroed_page would be pure extra bandwidth in the #PF path.
    let Some(new_pa) = pmm::alloc_page() else {
        return false;
    };
    core::ptr::copy_nonoverlapping(
        phys_to_virt(old_pa) as *const u8,
        phys_to_virt(new_pa) as *mut u8,
        PAGE_SIZE as usize,
    );
    if old & CACHE != 0 {
        // Private file COW: the cache page stays shared and its mapping
        // reference is dropped; the new anonymous copy is process-private.
        crate::vfs::pagecache_put(old_pa);
        *pte = new_pa
            | ((old & !ADDR_MASK & !(COW | CACHE | DIRTY)) | WRITE | PRESENT);
        cpu::invlpg(va);
        return true;
    }
    // Preserve every permission/software bit except COW; the page becomes a
    // normal writable private page.  ACCESSED/DIRTY describe the new page.
    *pte = new_pa | ((old & !ADDR_MASK & !COW & !DIRTY) | WRITE | PRESENT);
    cpu::invlpg(va);
    if crate::frame::ref_drop(old_pa) {
        pmm::free_page(old_pa);
    }
    true
}

/// Native `#PF` handler for demand-zero and copy-on-write leaves.  Called from
/// the exception path before the Linux handler; returns false for any fault
/// that is not owned by the native address-space code, including a native
/// thread's write to a shared read-only [`COW_RO`] text page.
pub fn handle_native_cow_fault(va: u64, error: u64) -> bool {
    if error & 4 == 0 {
        return false;
    }
    unsafe {
        let t = crate::sched::current();
        if t.is_null() || (*t).abi != 0 || (*t).user == 0 || (*t).pml4 == 0 {
            return false;
        }
        let pml4 = (*t).pml4;
        let Some(pte) = leaf_pte_ptr(pml4, va & !0xfff) else {
            return false;
        };
        let old = *pte;
        if old & PRESENT == 0 {
            if old & ZERO == 0 {
                return false;
            }
            return materialize_zero_page(pte, va & !0xfff);
        }
        // Present + write is the only COW fault this handler owns.
        if error & 3 == 3 {
            return break_cow_pte(pte, va & !0xfff);
        }
        false
    }
}

/// Release one native user leaf (munmap, brk shrink, mmap rollback).  A COW or
/// COW_RO leaf drops one frame reference; a `SHARED`/`REF` leaf belongs to an
/// object and is only unmapped.  Returns the physical address that was
/// unmapped, or `None` when the leaf was absent.
pub unsafe fn release_user_page(pml4_phys: u64, va: u64) -> Option<u64> {
    let page = va & !0xfff;
    let Some(pte) = leaf_pte_ptr(pml4_phys, page) else {
        return None;
    };
    let e = *pte;
    if e & PRESENT == 0 {
        // A demand-zero or guard leaf has no frame; clearing the marker stops
        // a later fork from resurrecting a munmapped range.
        if e & (ZERO | GUARD) != 0 {
            *pte = 0;
            cpu::invlpg(page);
        }
        return None;
    }
    if e & USER == 0 {
        return None;
    }
    let pa = e & ADDR_MASK;
    let shared_ref = e & (COW | COW_RO) != 0;
    let cache = e & CACHE != 0;
    let object = e & (SHARED | REF) != 0;
    let removed = unmap_page(pml4_phys, page);
    if removed.is_some() {
        if cache {
            crate::vfs::pagecache_put(pa);
        } else if shared_ref {
            if crate::frame::ref_drop(pa) {
                pmm::free_page(pa);
            }
        } else if !object {
            pmm::free_page(pa);
        }
    }
    removed
}

/// Clone a native user address space for `fork`.
///
/// The child gets fresh PML4/PDPT/PD/PT pages but shares every private data
/// page with the parent: writable leaves become read-only [`COW`] in both
/// spaces, read-only leaves become [`COW_RO`], object-backed (`SHARED`/`REF`)
/// leaves and the framebuffer (`PML4[4]`) stay shared as-is.  No data page is
/// copied, and the only per-page cost is one refcount bump plus two PTE
/// stores.
///
/// The vDSO page is the exception: it carries pid/ppid identity and must not
/// be shared, so the child gets a fresh copy.
///
/// `memfd::clone_space_refs` is called by the caller (the syscall layer owns
/// the object-reference rollback); DRM shared mappings are rejected before
/// this function runs.
pub unsafe fn fork_address_space(src_pml4: u64) -> Option<ForkSpace> {
    let dst_pml4 = pmm::alloc_zeroed_page()?;
    let mut out = ForkSpace {
        pml4: dst_pml4,
        vdso_pa: 0,
        pages_cow: 0,
        pages_ro: 0,
        pages_shared: 0,
        pages_lazy: 0,
        tables: 0,
    };
    {
        let k = &*(phys_to_virt(kernel_pml4_phys()) as *const PageTable);
        let d = &mut *(phys_to_virt(dst_pml4) as *mut PageTable);
        for i in 0..512 {
            d.entries[i] = k.entries[i];
        }
        // USER_BASE (PML4[2]) and USER_FB_BASE (PML4[4]) are the only native
        // user windows.  Everything else is the shared kernel map.
        for idx in [2usize, 4usize] {
            d.entries[idx] = 0;
            if !clone_user_subtree(src_pml4, dst_pml4, idx, idx == 4, &mut out) {
                // The child tree may be partially built.  Its destructor
                // drops the frame references the clone took; the parent's
                // pages stay COW, which is functionally correct (the next
                // write breaks them) and bounded to one failed fork.
                crate::user::destroy_address_space(dst_pml4);
                return None;
            }
        }
    }
    if out.vdso_pa == 0 || out.pml4 == 0 {
        crate::user::destroy_address_space(dst_pml4);
        return None;
    }
    // One full flush covers every parent PTE that lost WRITE.  Per-leaf
    // invlpg would be correct but strictly slower for the same effect.
    flush_tlb();
    Some(out)
}

unsafe fn clone_user_subtree(
    src_pml4: u64,
    dst_pml4: u64,
    idx: usize,
    is_fb: bool,
    out: &mut ForkSpace,
) -> bool {
    let src = &*(phys_to_virt(src_pml4) as *const PageTable);
    let se = src.entries[idx];
    if se & PRESENT == 0 {
        return true;
    }
    if se & HUGE != 0 {
        return false;
    }
    let Some(pdpt_pa) = pmm::alloc_zeroed_page() else {
        return false;
    };
    out.tables += 1;
    {
        let dst = &mut *(phys_to_virt(dst_pml4) as *mut PageTable);
        dst.entries[idx] = pdpt_pa | PRESENT | WRITE | USER;
    }
    let s3 = &*(phys_to_virt(se & ADDR_MASK) as *const PageTable);
    let d3 = &mut *(phys_to_virt(pdpt_pa) as *mut PageTable);
    for i in 0..512 {
        let e3 = s3.entries[i];
        if e3 & PRESENT == 0 {
            continue;
        }
        if e3 & HUGE != 0 {
            return false;
        }
        let Some(pd_pa) = pmm::alloc_zeroed_page() else {
            return false;
        };
        out.tables += 1;
        d3.entries[i] = pd_pa | PRESENT | WRITE | USER;
        let s2 = &*(phys_to_virt(e3 & ADDR_MASK) as *const PageTable);
        let d2 = &mut *(phys_to_virt(pd_pa) as *mut PageTable);
        for j in 0..512 {
            let e2 = s2.entries[j];
            if e2 & PRESENT == 0 {
                continue;
            }
            if e2 & HUGE != 0 {
                return false;
            }
            let Some(pt_pa) = pmm::alloc_zeroed_page() else {
                return false;
            };
            out.tables += 1;
            d2.entries[j] = pt_pa | PRESENT | WRITE | USER;
            let s1 = &mut *(phys_to_virt(e2 & ADDR_MASK) as *mut PageTable);
            let d1 = &mut *(phys_to_virt(pt_pa) as *mut PageTable);
            for k in 0..512 {
                let pte = s1.entries[k];
                if pte & PRESENT == 0 {
                    // A demand-zero leaf has no frame to share; both spaces
                    // keep their own not-present marker and materialise on
                    // first touch.  A GUARD leaf is copied verbatim.
                    if pte & ZERO != 0 {
                        d1.entries[k] = pte;
                        out.pages_lazy += 1;
                    } else if pte & GUARD != 0 {
                        d1.entries[k] = pte;
                    }
                    continue;
                }
                if pte & USER == 0 {
                    continue;
                }
                let va = ((idx as u64) << 39)
                    | ((i as u64) << 30)
                    | ((j as u64) << 21)
                    | ((k as u64) << 12);
                if is_fb {
                    // Device memory: the page belongs to the framebuffer, not
                    // the PMM.  Share the PTE verbatim and never refcount it.
                    d1.entries[k] = pte;
                    out.pages_shared += 1;
                    continue;
                }
                if va == crate::user::USER_VDSO_BASE {
                    let old_pa = pte & ADDR_MASK;
                    let Some(new_pa) = pmm::alloc_zeroed_page() else {
                        return false;
                    };
                    core::ptr::copy_nonoverlapping(
                        phys_to_virt(old_pa) as *const u8,
                        phys_to_virt(new_pa) as *mut u8,
                        PAGE_SIZE as usize,
                    );
                    // The vDSO is a read-only user page in both spaces.
                    d1.entries[k] = new_pa
                        | (pte & !ADDR_MASK & !(WRITE | COW | COW_RO | SHARED | REF | DIRTY))
                        | PRESENT;
                    out.vdso_pa = new_pa;
                    continue;
                }
                if pte & CACHE != 0 {
                    // File page-cache page: the cache owns the frame.  Hold one
                    // mapping reference for the child and keep the PTE as-is.
                    if !crate::vfs::pagecache_hold(pte & ADDR_MASK) {
                        return false;
                    }
                    d1.entries[k] = pte;
                    out.pages_shared += 1;
                    continue;
                }
                if pte & (SHARED | REF) != 0 {
                    // Object-owned pages keep their permissions; the object
                    // tracks the mapping reference, not the frame database.
                    d1.entries[k] = pte;
                    out.pages_shared += 1;
                    continue;
                }
                let pa = pte & ADDR_MASK;
                if !crate::frame::ref_add(pa) {
                    return false;
                }
                if pte & WRITE != 0 {
                    let shared = (pte & !WRITE & !COW_RO) | COW;
                    s1.entries[k] = shared;
                    d1.entries[k] = shared;
                    out.pages_cow += 1;
                } else {
                    let shared = pte | COW_RO;
                    s1.entries[k] = shared;
                    d1.entries[k] = shared;
                    out.pages_ro += 1;
                }
            }
        }
    }
    true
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
