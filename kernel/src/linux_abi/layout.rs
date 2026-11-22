//! Address-space layout and the low-memory plan for Linux tasks.
//!
//! **Model note:** the live kernel is now linked at physical `0x1000000`
//! (16 MiB) with a 64 MiB image+stack bound, so Linux low images at
//! `0x400000..0x1000000` no longer overlap kernel memory.  The constants below
//! are retained for the host-side layout tests; the live task PML4 is built by
//! `linux::build_low_pml4` and maps 1..64 GiB supervisor.
//!
//! This module defines the concrete no-virtualization, no-relocation plan
//! used by the design:
//!
//! * shrink the PMM bitmap from a 64 GiB cap to a 16 GiB cap (2 MiB -> 512 KiB
//!   of `.bss`), which moves `__bss_end` below 4 MiB;
//! * reserve physical `[4 MiB, 16 MiB)` from the PMM so no kernel object is
//!   ever placed there;
//! * build a **separate Linux-task PML4** whose PML4[0] maps
//!   `[0, 4 MiB)` and `[16 MiB, 64 GiB)` as supervisor identity pages, and
//!   maps `[4 MiB, 16 MiB)` with private 4 KiB user page tables (the live
//!   kernel currently maps 1..64 GiB supervisor and uses a 2 MiB stack);
//! * place the low static image at 4 MiB, the Linux stack near the top of the
//!   lower canonical half, and PIE/mmap/vDSO regions in PML4[254]/[255].
//!
//! This module is a pure model: it does not allocate page tables.  The
//! integration work (splitting the existing identity map, reserving the hole,
//! adding a `Task.abi` discriminator and switching CR3) is deliberately left
//! to the lead, because it touches existing kernel files.

use crate::linux_abi::abi;

/// Host-model kernel base.  The live linker now places the kernel at
/// physical 16 MiB; this value is retained for the historical 4 MiB plan and
/// its host tests.
pub const KERNEL_PHYS_BASE: u64 = 0x0010_0000; // 1 MiB in the original model
pub const LOW_MEMORY_END: u64 = 0x0010_0000; // first MiB reserved by pmm
/// Everything the kernel needs at low physical addresses must end here.
pub const KERNEL_LOW_LIMIT: u64 = 0x0040_0000; // 4 MiB
pub const LINUX_LOW_IMAGE_START: u64 = 0x0040_0000; // 4 MiB
pub const LINUX_LOW_WINDOW_END: u64 = 0x0100_0000; // 16 MiB
pub const KERNEL_IDENTITY_RESUME: u64 = 0x0100_0000; // 16 MiB
pub const KERNEL_PHYS_MAX_16G: u64 = 16 * 1024 * 1024 * 1024;
/// A smaller cap that keeps more of the 4 MiB budget: 8 GiB -> 256 KiB bitmap.
/// The current tree outgrew the 16 GiB-only projection (see the layout
/// checker), so this is the recommended fallback if static BSS cannot shrink.
pub const KERNEL_PHYS_MAX_8G: u64 = 8 * 1024 * 1024 * 1024;

/// `kernel/src/vmm.rs` keeps one static PD per GiB of identity map
/// (`PDS: [PageTable; 64]` for 64 GiB).  If the PMM cap becomes 16 GiB, the
/// identity map can shrink to 16 PDs too, saving another 192 KiB of `.bss`
/// (64 * 4 KiB -> 16 * 4 KiB).  This is a natural companion change, not a
/// requirement of the 4..16 MiB plan, but the current tree's margin is thin
/// enough that it matters.
pub const IDENTITY_PD_BYTES: u64 = PAGE_SIZE;
pub const IDENTITY_GB_PER_PD: u64 = 512 * 2 * 1024 * 1024;

pub const fn identity_pd_count(phys_cap: u64) -> u64 {
    phys_cap / IDENTITY_GB_PER_PD
}

pub const fn identity_pd_bytes(phys_cap: u64) -> u64 {
    identity_pd_count(phys_cap) * IDENTITY_PD_BYTES
}

/// Linux stack: top of the lower canonical half, like a normal x86_64 Linux.
/// `0x0000_7fff_ffff_f000` is one page below `TASK_SIZE_MAX`.
pub const LINUX_STACK_TOP: u64 = 0x0000_7fff_ffff_f000;
pub const LINUX_STACK_SIZE: u64 = 8 * 1024 * 1024;
pub const LINUX_STACK_BOTTOM: u64 = LINUX_STACK_TOP - LINUX_STACK_SIZE;

/// mmap area for PIE/shared libraries/glibc `malloc`.  It lives in PML4[254]
/// and grows downward; the stack and vDSO occupy PML4[255].
pub const LINUX_MMAP_TOP: u64 = 0x0000_7fff_0000_0000;
pub const LINUX_MMAP_BASE: u64 = 0x0000_7f00_0000_0000;
pub const LINUX_MMAP_LIMIT: u64 = LINUX_MMAP_TOP;

/// A minimal vDSO would be mapped here, one 4 KiB page below the stack.
pub const LINUX_VDSO_BASE: u64 = 0x0000_7fff_fffe_0000;
pub const LINUX_VDSO_SIZE: u64 = 0x2000;

/// The legacy x86_64 vsyscall page.  It is *not* part of `TASK_SIZE_MAX`
/// (it sits in the canonical high half) and is intentionally left unmapped
/// unless an emulation is implemented.
pub const LINUX_VSYSCALL_BASE: u64 = 0xffff_ffff_ff60_0000;

pub const PAGE_SIZE: u64 = abi::PAGE_SIZE;

#[inline]
pub const fn align_up(v: u64, a: u64) -> u64 {
    (v + a - 1) & !(a - 1)
}

#[inline]
pub const fn align_down(v: u64, a: u64) -> u64 {
    v & !(a - 1)
}

#[inline]
pub const fn pml4_index(va: u64) -> usize {
    ((va >> 39) & 0x1ff) as usize
}

#[inline]
pub const fn pdpt_index(va: u64) -> usize {
    ((va >> 30) & 0x1ff) as usize
}

#[inline]
pub const fn pd_index(va: u64) -> usize {
    ((va >> 21) & 0x1ff) as usize
}

#[inline]
pub const fn pt_index(va: u64) -> usize {
    ((va >> 12) & 0x1ff) as usize
}

#[inline]
pub const fn is_canonical(addr: u64) -> bool {
    let sign = (addr >> 47) & 1;
    let high = addr >> 48;
    (sign == 0 && high == 0) || (sign == 1 && high == 0xffff)
}

#[inline]
pub const fn is_low_user(addr: u64, len: u64) -> bool {
    match addr.checked_add(len) {
        Some(end) => addr >= LINUX_LOW_IMAGE_START && end <= LINUX_LOW_WINDOW_END,
        None => false,
    }
}

/// The Linux-task PML4 is a distinct root from `kernel_pml4()`.  Its PML4[0]
/// is built explicitly instead of copying the kernel's identity-map PDPT,
/// because the kernel PDPT contains a 2 MiB huge page covering 4..16 MiB.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LowPml4Plan {
    /// PML4 slot covering 0..512 GiB (the only slot with a low user window).
    pub low_pml4_index: usize,
    /// 2 MiB huge pages for [0, 4 MiB): PD[0..2].
    pub kernel_low_pd: (usize, usize),
    /// Private 4 KiB page tables for the user window: PD[2..8].
    pub user_pd: (usize, usize),
    /// 2 MiB huge pages for [16 MiB, 1 GiB): PD[8..512].
    pub kernel_high_pd: (usize, usize),
    /// 1 GiB huge pages for [1 GiB, 64 GiB): PDPT[1..64].
    pub kernel_high_pdpt: (usize, usize),
    /// PML4 slots 254 and 255 are used for mmap/stack/vDSO.
    pub user_high_pml4: (usize, usize),
    /// PML4[256] is the kernel's high-half kernel-stack tree.
    pub kernel_stack_pml4: usize,
}

pub const LOW_PML4_PLAN: LowPml4Plan = LowPml4Plan {
    low_pml4_index: 0,
    kernel_low_pd: (0, 2),
    user_pd: (2, 8),
    kernel_high_pd: (8, 512),
    kernel_high_pdpt: (1, 64),
    user_high_pml4: (254, 256),
    kernel_stack_pml4: 256,
};

impl LowPml4Plan {
    /// Check that the plan still describes the fixed layout after a code
    /// change.  Called by the host test and by an integration self-check.
    pub const fn is_consistent(&self) -> bool {
        self.low_pml4_index == pml4_index(0)
            && self.kernel_low_pd.0 == pd_index(0)
            && self.kernel_low_pd.1 == pd_index(KERNEL_LOW_LIMIT)
            && self.user_pd.0 == pd_index(LINUX_LOW_IMAGE_START)
            && self.user_pd.1 == pd_index(LINUX_LOW_WINDOW_END)
            && self.kernel_high_pd.0 == pd_index(KERNEL_IDENTITY_RESUME)
            && self.user_high_pml4.0 == pml4_index(LINUX_MMAP_BASE)
            && self.user_high_pml4.1 == 256
            && pml4_index(LINUX_STACK_TOP) == 255
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayoutError {
    KernelAboveFourMiB,
    BootStackAboveFourMiB,
    KernelOverlapsLinuxWindow,
    LinuxWindowMisaligned,
    StackOutsideUserRange,
    StackOverlapsLowWindow,
    NotCanonical,
    BadImageRange,
    BitmapCapTooLarge,
    PmmReservationMisaligned,
}

impl LayoutError {
    pub const fn as_str(self) -> &'static str {
        match self {
            LayoutError::KernelAboveFourMiB => "kernel __kernel_end exceeds 4 MiB",
            LayoutError::BootStackAboveFourMiB => "kernel boot stack exceeds 4 MiB",
            LayoutError::KernelOverlapsLinuxWindow => "kernel overlaps 4..16 MiB",
            LayoutError::LinuxWindowMisaligned => "Linux window is not page aligned",
            LayoutError::StackOutsideUserRange => "stack is outside lower canonical user VA",
            LayoutError::StackOverlapsLowWindow => "stack overlaps low image window",
            LayoutError::NotCanonical => "address is not canonical",
            LayoutError::BadImageRange => "image range is invalid",
            LayoutError::BitmapCapTooLarge => "PMM bitmap cap does not fit the 4 MiB budget",
            LayoutError::PmmReservationMisaligned => "PMM reservation is not page aligned",
        }
    }
}

/// Validate the invariant the low-window plan depends on: the kernel image
/// and its boot stack must both end at or below 4 MiB.
///
/// With the 64 GiB PMM bitmap the current tree has `__bss_end ≈ 0x42b000`
/// and `__stack_top ≈ 0x44b000`.  Shrinking to 16 GiB removes 1.5 MiB of
/// bitmap and moves both below 4 MiB; the host `kernel_layout_check.py`
/// verifies the actual numbers from a built kernel.
pub fn validate_kernel_layout(kernel_end: u64, boot_stack_top: u64) -> Result<(), LayoutError> {
    if kernel_end < KERNEL_PHYS_BASE {
        return Err(LayoutError::BadImageRange);
    }
    if kernel_end > KERNEL_LOW_LIMIT {
        return Err(LayoutError::KernelAboveFourMiB);
    }
    if boot_stack_top > KERNEL_LOW_LIMIT {
        return Err(LayoutError::BootStackAboveFourMiB);
    }
    if kernel_end > LINUX_LOW_IMAGE_START || boot_stack_top > LINUX_LOW_IMAGE_START {
        return Err(LayoutError::KernelOverlapsLinuxWindow);
    }
    Ok(())
}

/// The number of `.bss` bytes needed for a PMM bitmap covering `phys_cap`.
/// One bit per 4 KiB page.
pub const fn bitmap_bytes(phys_cap: u64) -> u64 {
    (phys_cap / PAGE_SIZE / 64) * 8
}

/// The savings from moving the cap from 64 GiB to 16 GiB.
pub const fn bitmap_savings(old_cap: u64, new_cap: u64) -> u64 {
    bitmap_bytes(old_cap) - bitmap_bytes(new_cap)
}

/// Physical `[4 MiB, 16 MiB)` must never be returned by the PMM.  The Linux
/// PML4 maps it with user PTEs; if a kernel object lived there it would become
/// either user-accessible (bad) or unmapped from the kernel under a Linux CR3
/// (a fault).
pub const fn pmm_hole() -> (u64, u64) {
    (LINUX_LOW_IMAGE_START, LINUX_LOW_WINDOW_END)
}

pub fn validate_pmm_hole(start: u64, end: u64) -> Result<(), LayoutError> {
    if start % PAGE_SIZE != 0 || end % PAGE_SIZE != 0 {
        return Err(LayoutError::PmmReservationMisaligned);
    }
    if start > LINUX_LOW_WINDOW_END || end < LINUX_LOW_IMAGE_START {
        return Err(LayoutError::LinuxWindowMisaligned);
    }
    Ok(())
}

/// User virtual-address check for a Linux task (lower canonical half).
pub fn validate_user_range(addr: u64, len: u64) -> Result<(), LayoutError> {
    if !is_canonical(addr) || (len != 0 && !is_canonical(addr.saturating_add(len - 1))) {
        return Err(LayoutError::NotCanonical);
    }
    if addr >= abi::TASK_SIZE_MAX || len > abi::TASK_SIZE_MAX - addr {
        return Err(LayoutError::BadImageRange);
    }
    Ok(())
}

/// High user mappings must not collide with the kernel's identity map
/// (PML4[0]) or the kernel's high-half stacks (PML4[256]).
pub const fn is_high_user_slot(va: u64) -> bool {
    let idx = pml4_index(va);
    idx >= 254 && idx < 256
}

/// The initial memory layout for a process whose executable lives in the
/// low 4..16 MiB window (the task's static fixture).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UserVmPlan {
    pub image_base: u64,
    pub image_limit: u64,
    pub stack_top: u64,
    pub stack_size: u64,
    pub mmap_base: u64,
    pub mmap_top: u64,
    pub vdso_base: u64,
    pub vsyscall_base: u64,
    pub brk_base: u64,
}

pub const LOW_STATIC_PLAN: UserVmPlan = UserVmPlan {
    image_base: LINUX_LOW_IMAGE_START,
    image_limit: LINUX_LOW_WINDOW_END,
    stack_top: LINUX_STACK_TOP,
    stack_size: LINUX_STACK_SIZE,
    mmap_base: LINUX_MMAP_BASE,
    mmap_top: LINUX_MMAP_TOP,
    vdso_base: LINUX_VDSO_BASE,
    vsyscall_base: LINUX_VSYSCALL_BASE,
    // `brk` starts after the loaded image.  The loader fills this in; 8 MiB
    // leaves 4 MiB of ELF plus 8 MiB of heap inside the low window.
    brk_base: 0x00c0_0000,
};

impl UserVmPlan {
    pub fn stack_bottom(&self) -> u64 {
        self.stack_top - self.stack_size
    }

    pub fn validate(&self) -> Result<(), LayoutError> {
        if self.image_base < LINUX_LOW_IMAGE_START
            || self.image_base >= self.image_limit
            || self.image_limit > LINUX_LOW_WINDOW_END
            || self.image_base % PAGE_SIZE != 0
            || self.image_limit % PAGE_SIZE != 0
        {
            return Err(LayoutError::BadImageRange);
        }
        validate_user_range(self.stack_top - self.stack_size, self.stack_size)?;
        validate_user_range(self.mmap_base, self.mmap_top - self.mmap_base)?;
        if self.stack_bottom() < self.image_limit {
            return Err(LayoutError::StackOverlapsLowWindow);
        }
        if !is_high_user_slot(self.mmap_base) || !is_high_user_slot(self.vdso_base) {
            return Err(LayoutError::BadImageRange);
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// `syscall` instruction entry model
// ---------------------------------------------------------------------------

/// Model of the per-CPU/TSS state required to run native Linux binaries.
///
/// FerrumOS's existing ABI is `int 0x80`.  Native glibc does not use it: on
/// x86_64 it issues the `syscall` instruction, so EFER.SCE and the LSTAR/STAR/
/// FMASK MSRs must be programmed, and the entry stub must switch stacks and
/// save the user context.  The values below are the contract; the actual
/// assembly stub belongs in the lead's integration.
pub mod msr {
    pub const EFER: u32 = 0xc000_0080;
    pub const STAR: u32 = 0xc000_0081;
    pub const LSTAR: u32 = 0xc000_0082;
    pub const FMASK: u32 = 0xc000_0084;
    pub const FS_BASE: u32 = 0xc000_0100;
    pub const GS_BASE: u32 = 0xc000_0101;
    pub const KERNEL_GS_BASE: u32 = 0xc000_0102;
    pub const TSC_AUX: u32 = 0xc000_0103;
}

pub const EFER_SCE: u64 = 1 << 0;
pub const EFER_NXE: u64 = 1 << 11;
pub const EFER_LME: u64 = 1 << 8;
pub const EFER_LMA: u64 = 1 << 10;

/// RFLAGS bits cleared on `syscall` entry: IF, TF, DF, AC.  Keeping DF clear
/// is required because the compiler assumes `cld` at every function entry.
pub const SYSCALL_FMASK: u64 = (1 << 9) | (1 << 10) | (1 << 8) | (1 << 18);
pub const RFLAGS_IF: u64 = 1 << 9;
pub const RFLAGS_DF: u64 = 1 << 10;
pub const RFLAGS_TF: u64 = 1 << 8;
pub const RFLAGS_AC: u64 = 1 << 18;

/// FerrumOS GDT selectors (kernel/src/gdt.rs): kernel CS 0x08, kernel DS
/// 0x10, user DS 0x18, user CS 0x20.  SYSRET computes the user selectors as
/// `STAR[63:48]+16` (CS) and `STAR[63:48]+8` (SS), with RPL 3 applied by the
/// CPU; `0x10 + 16 = 0x20`, `0x10 + 8 = 0x18`.
pub const fn star_value(kernel_cs: u16, user_ds: u16, user_cs: u16) -> u64 {
    // `user_ds == high + 8`, `user_cs == high + 16`; both selectors must have
    // the same high value.  Return 0 (caught by the host test) if they do not.
    if user_cs != user_ds + 8 {
        return 0;
    }
    let high = (user_ds - 8) as u64;
    ((high & 0xffff) << 48) | (((kernel_cs & !3) as u64) << 32)
}

pub const FERRUM_STAR: u64 = star_value(0x08, 0x18, 0x20);

/// `swapgs` is used on entry and exit.  In user mode `GS_BASE` is the user's
/// GS base and `KERNEL_GS_BASE` holds the kernel per-CPU pointer; `swapgs`
/// exchanges them.  FerrumOS has no per-CPU area yet, so the first
/// integration should keep a single static entry state and document that SMP
/// is not supported.
pub const NEEDS_SWAPGS: bool = true;

/// TLS/FS base helpers.
pub fn valid_fs_base(base: u64) -> bool {
    // A 64-bit FS base may point into the lower canonical half (usual TLS) or
    // the high canonical half (some runtimes).  It must be canonical and must
    // not be a kernel address that userspace could use to read kernel memory;
    // the page-table U/S bit is the real boundary, so only canonicality is
    // checked here.
    is_canonical(base)
}


