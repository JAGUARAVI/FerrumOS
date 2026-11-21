//! Linux x86_64 ABI integration: low-window address space, static ELF
//! loading at 0x400000, the `syscall` instruction, and a first slice of the
//! Linux syscall surface.
//!
//! This implements the plan in `compat/docs/LOW_ADDRESS_LOADER.md`.  The
//! kernel image and boot stack end below 4 MiB; PMM physically reserves
//! 4..16 MiB; each Linux task gets a private PML4 whose 4..16 MiB window is
//! user space and whose remaining low memory is a supervisor identity map.
//!
//! Threads: `clone(CLONE_VM|CLONE_THREAD|CLONE_SETTLS|...)` creates a task
//! that shares the PML4, with its own kernel stack, TID and FS base.  The
//! descriptor table is a separate refcounted object shared by every
//! `CLONE_FILES` sibling (see `sched::fdtable` and `docs/FDTABLE.md`), so it
//! outlives a group leader that exits first.  `futex` wait/wake uses a bounded
//! queue keyed by (PML4, user address); `exit` ends one thread, `exit_group`
//! ends the group, and CLONE_CHILD_CLEARTID writes 0 and wakes joiners.  The
//! PML4 is reference counted and freed only when the last thread is reaped.

use crate::cpu;
use crate::linux_abi::elf::{self, LoadPolicy, LoadSegment, PF_W, PF_X};
use crate::pmm;
use crate::sched;
use crate::sched::fdtable;
use crate::vmm;
use core::sync::atomic::{AtomicU64, Ordering};

pub const ABI_LINUX: u8 = 1;

pub const LOW_START: u64 = 0x0040_0000;
pub const LOW_END: u64 = 0x0100_0000;
/// High mmap arena for Linux tasks.  It grows downwards from `HIGH_END` and
/// stops at `HIGH_START`, leaving the 4..16 MiB low window, the 1..8 GiB
/// identity map and the stack tree (PML4[255]) untouched.
pub const HIGH_END: u64 = 0x0000_7f00_0000_0000;
pub const HIGH_START: u64 = 0x0000_4000_0000_0000;
/// Per-mapping limit.  Pages are still allocated eagerly for now.
pub const MMAP_MAX: u64 = 256 * 1024 * 1024;
pub const LD_BASE: u64 = 0x0060_0000;
pub const STACK_TOP: u64 = 0x0000_7fff_ffff_f000;
pub const STACK_SIZE: u64 = 2 * 1024 * 1024;
/// The last 2 MiB page before 0x8000_0000_0000 (PD entry 511).
const STACK_MAP_BASE: u64 = STACK_TOP & !(2 * 1024 * 1024 - 1);

const ENOENT: i32 = -2;
const ENOMEM: i32 = -12;
const EFAULT: i32 = -14;
const EINVAL: i32 = -22;
const EBADF: i32 = -9;
const ENOEXEC: i32 = -8;
const EIO: i32 = -5;
const EAGAIN: i32 = -11;
const ENOTDIR: i32 = -20;
const EISDIR: i32 = -21;
const ENAMETOOLONG: i32 = -36;
const EMFILE: i32 = -24;
const ENOTTY: i32 = -25;
const ESPIPE: i32 = -29;
const ENOSYS: i32 = -38;
const ETIMEDOUT: i32 = -110;

const RLIMIT_NOFILE: u64 = 7;

fn fd_err(err: fdtable::FdError) -> i64 {
    use fdtable::FdError;
    match err {
        FdError::BadF => EBADF as i64,
        FdError::MFile => EMFILE as i64,
        FdError::NoMem => ENOMEM as i64,
        FdError::Inval => EINVAL as i64,
    }
}

/// Allocate (lazily) the current task's descriptor table.
unsafe fn fd_table() -> *mut fdtable::FdTable {
    sched::task_fdtable(sched::current())
}

/// Hot-path peek that never allocates.
#[inline]
unsafe fn fd_table_peek() -> *mut fdtable::FdTable {
    sched::peek_fdtable(sched::current())
}

const MSR_EFER: u32 = 0xC000_0080;
const MSR_STAR: u32 = 0xC000_0081;
const MSR_LSTAR: u32 = 0xC000_0082;
const MSR_FMASK: u32 = 0xC000_0084;
const MSR_FS_BASE: u32 = 0xC000_0100;

/// Kernel stack top for the task currently running.  The scheduler updates
/// this together with TSS.rsp0, so the `syscall` entry path can switch off
/// the user stack before touching kernel memory.
#[no_mangle]
pub static mut LINUX_KERNEL_STACK_TOP: u64 = 0;
/// ABI of the task whose kernel stack is installed, cached for the
/// `syscall` entry.  Updated with the stack top on every context switch, so
/// the entry needs one compare instead of walking `sched::current()`.
#[no_mangle]
pub static mut CURRENT_ABI: u8 = 0;
/// Scratch slot for the user %rsp between the `syscall` instruction and the
/// switch to the task's kernel stack.  Interrupts are masked in that window
/// and there is a single BSP, so one global is enough.  The authoritative
/// user %rsp/%rip/%rflags live in the per-call `LinuxRegs` frame so a task
/// that blocks inside the dispatcher (futex) cannot clobber another task's
/// return context.
#[no_mangle]
static mut LINUX_ENTRY_RSP: u64 = 0;

extern "C" {
    /* Kernel layout symbols from kernel/linker.ld (physical == virtual). */
    static __kernel_start: u8;
    static __text_end: u8;
    static __rodata_start: u8;
    static __rodata_end: u8;
    static __stack_top: u8;
}

#[inline]
fn ksym(sym: *const u8) -> u64 {
    sym as u64
}

#[repr(C)]
pub struct LinuxRegs {
    pub nr: u64,
    pub rdi: u64,
    pub rsi: u64,
    pub rdx: u64,
    pub r10: u64,
    pub r8: u64,
    pub r9: u64,
    pub user_rsp: u64,
    pub user_rip: u64,
    pub rflags: u64,
}

extern "C" {
    fn linux_syscall_entry();
}

pub fn set_kernel_stack(top: u64) {
    unsafe {
        LINUX_KERNEL_STACK_TOP = top;
        let cur = sched::current();
        CURRENT_ABI = if cur.is_null() { 0 } else { (*cur).abi };
    }
    // Refresh the native vDSO time fields for the task we are switching to.
    // No-op unless CURRENT is a native user task with a mapped vDSO page.
    crate::user::vdso_refresh();
}

core::arch::global_asm!(
    r#"
.intel_syntax noprefix
.section .text, "ax"
.global linux_syscall_entry
.type linux_syscall_entry, @function
linux_syscall_entry:
    cli
    mov [rip + LINUX_ENTRY_RSP], rsp
    mov rsp, [rip + LINUX_KERNEL_STACK_TOP]
    sub rsp, 80
    mov [rsp + 0], rax
    mov [rsp + 8], rdi
    mov [rsp + 16], rsi
    mov [rsp + 24], rdx
    mov [rsp + 32], r10
    mov [rsp + 40], r8
    mov [rsp + 48], r9
    mov rax, [rip + LINUX_ENTRY_RSP]
    mov [rsp + 56], rax
    mov [rsp + 64], rcx
    mov [rsp + 72], r11
    /* Native tasks use the same entry but native syscall numbers; Linux
       tasks keep the existing Linux dispatcher.  The ABI byte is refreshed
       with TSS.rsp0 on every context switch, so this is one compare. */
    cmp byte ptr [rip + CURRENT_ABI], 0
    jne 1f
    mov rdi, [rsp + 0]
    mov rsi, [rsp + 8]
    mov rdx, [rsp + 16]
    mov rcx, [rsp + 24]
    mov r8,  [rsp + 32]
    mov r9,  [rsp + 40]
    call dispatch_native
    jmp 2f
1:
    mov rdi, rsp
    call linux_syscall_dispatch
2:
    mov rcx, [rsp + 64]
    mov r11, [rsp + 72]
    mov rdi, [rsp + 8]
    mov rsi, [rsp + 16]
    mov rdx, [rsp + 24]
    mov r10, [rsp + 32]
    mov r8,  [rsp + 40]
    mov r9,  [rsp + 48]
    mov rsp, [rsp + 56]
    sysretq
.size linux_syscall_entry, . - linux_syscall_entry
"#
);

/// Program the SYSCALL MSRs.  STAR is chosen for our GDT:
/// kernel CS 0x08 / SS 0x10, user CS 0x23 / SS 0x1b (SYSRET adds 16/8).
pub fn init() {
    unsafe {
        let efer = cpu::rdmsr(MSR_EFER);
        cpu::wrmsr(MSR_EFER, efer | 1); // SCE
        let star = (0x13u64 << 48) | (0x08u64 << 32);
        cpu::wrmsr(MSR_STAR, star);
        cpu::wrmsr(MSR_LSTAR, linux_syscall_entry as usize as u64);
        cpu::wrmsr(MSR_FMASK, 0x700 | (1 << 18)); // TF | IF | DF | AC (SMAP)
    }
}

// ---------------------------------------------------------------------------
// Address space
// ---------------------------------------------------------------------------

unsafe fn alloc_table() -> Option<u64> {
    pmm::alloc_zeroed_page()
}

unsafe fn table<'a>(pa: u64) -> &'a mut vmm::PageTable {
    &mut *(vmm::phys_to_virt(pa) as *mut vmm::PageTable)
}

/// Build the private Linux PML4 described in the design document.
pub unsafe fn build_low_pml4() -> Option<u64> {
    let pml4 = alloc_table()?;
    let pdpt = alloc_table()?;
    let pd = alloc_table()?;
    /* Kernel image and boot stack, 16 MiB upward.  The image starts exactly
       above the 4..16 MiB user window, so text is executable supervisor pages,
       rodata is read-only, and data/BSS/stack are writable but NX. */
    let kstart = ksym(core::ptr::addr_of!(__kernel_start));
    let ktext_end = ksym(core::ptr::addr_of!(__text_end));
    let kro_start = ksym(core::ptr::addr_of!(__rodata_start));
    let kro_end = ksym(core::ptr::addr_of!(__rodata_end));
    let kstack_top = ksym(core::ptr::addr_of!(__stack_top));
    let kfirst = (kstart >> 21) as usize;
    let klast = ((kstack_top + 0x1f_ffff) >> 21) as usize;
    {
        let p4 = table(pml4);
        let pp = table(pdpt);
        let pdl = table(pd);
        // U/S must be set at every level for the 4..16 MiB user window.
        // The kernel leaves in PD[0]/PD[1]/PD[8..] keep U/S=0, so they stay
        // supervisor-only despite the permissive upper entries.
        p4.entries[0] = pdpt | vmm::PRESENT | vmm::WRITE | vmm::USER;
        pp.entries[0] = pd | vmm::PRESENT | vmm::WRITE | vmm::USER;

        // 0..4 MiB: low firmware/boot data and VGA, supervisor.  The kernel
        // text moved to 16 MiB, so nothing below 4 MiB needs to be executable.
        pdl.entries[0] = vmm::PRESENT | vmm::WRITE | vmm::HUGE | vmm::NX;
        pdl.entries[1] = 0x0020_0000 | vmm::PRESENT | vmm::WRITE | vmm::HUGE | vmm::NX;

        // 4..16 MiB: six private 4 KiB page tables for the Linux low window.
        for i in 0..6 {
            let pt = alloc_table()?;
            pdl.entries[2 + i] = pt | vmm::PRESENT | vmm::WRITE | vmm::USER;
        }

        // 16 MiB..1 GiB: supervisor identity map.  The 2 MiB blocks that hold
        // the kernel image and boot stack are split into 4 KiB pages so text is
        // executable and everything else is NX; the rest stays huge and NX.
        for i in 8..512 {
            if i >= kfirst && i < klast {
                continue;
            }
            pdl.entries[i] = ((i as u64) << 21)
                | vmm::PRESENT
                | vmm::WRITE
                | vmm::HUGE
                | vmm::NX;
        }
        for i in kfirst..klast {
            let pt = alloc_table()?;
            /* Supervisor page table: no USER bit, so no kernel page is ever
               reachable from ring 3. */
            pdl.entries[i] = pt | vmm::PRESENT | vmm::WRITE;
            let ptbl = table(pt);
            let base = (i as u64) << 21;
            for (j, entry) in ptbl.entries.iter_mut().enumerate() {
                let va = base + (j as u64) * vmm::PAGE_SIZE;
                let mut flags = vmm::PRESENT;
                if va >= kstart && va < kstack_top {
                    if va < ktext_end {
                        /* executable text: no NX, no WRITE */
                    } else if va >= kro_start && va < kro_end {
                        flags |= vmm::NX; /* read-only rodata */
                    } else {
                        flags |= vmm::WRITE | vmm::NX; /* data/BSS/stack */
                    }
                } else {
                    flags |= vmm::WRITE | vmm::NX;
                }
                *entry = va | flags;
            }
        }

        // 1..8 GiB: supervisor 1 GiB identity pages, NX.
        for i in 1..8 {
            pp.entries[i] = ((i as u64) << 30)
                | vmm::PRESENT
                | vmm::WRITE
                | vmm::HUGE
                | vmm::NX;
        }

        // Kernel stacks are shared read/write supervisor pages.
        let kp4 = vmm::kernel_pml4();
        p4.entries[256] = kp4.entries[256];
    }
    Some(pml4)
}

unsafe fn map_user_page(pml4: u64, va: u64, pa: u64, writable: bool, exec: bool) -> bool {
    let mut flags = vmm::PRESENT | vmm::USER;
    if writable {
        flags |= vmm::WRITE;
    }
    if !exec {
        flags |= vmm::NX;
    }
    vmm::map_page(pml4, va, pa, flags, || pmm::alloc_zeroed_page())
}

unsafe fn load_segment_at(
    pml4: u64,
    file: &[u8],
    seg: &LoadSegment,
    base: u64,
    low: bool,
) -> Result<(), i32> {
    let vaddr = base
        .checked_add(seg.vaddr)
        .ok_or(ENOEXEC)?;
    let start = vaddr & !0xfff;
    let end = vaddr
        .checked_add(seg.memsz)
        .and_then(|e| e.checked_add(0xfff))
        .ok_or(ENOEXEC)?
        & !0xfff;
    if low {
        if start < LOW_START || end > LOW_END {
            return Err(ENOEXEC);
        }
    } else if start < 0x1_0000 || end > 0x0000_8000_0000_0000 {
        return Err(ENOEXEC);
    }
    let writable = seg.flags & PF_W != 0;
    let exec = seg.flags & PF_X != 0;
    let mut va = start;
    while va < end {
        let pa = pmm::alloc_zeroed_page().ok_or(ENOMEM)?;
        if !map_user_page(pml4, va, pa, writable, exec) {
            pmm::free_page(pa);
            return Err(ENOMEM);
        }
        // Copy the part of the segment that lands in this page.
        let dst_off = if va < vaddr {
            (vaddr - va) as usize
        } else {
            0
        };
        let seg_delta = va.saturating_sub(vaddr);
        if seg_delta < seg.filesz {
            let n = (4096 - dst_off).min((seg.filesz - seg_delta) as usize);
            let src = (seg.file_offset + seg_delta) as usize;
            if src + n > file.len() {
                return Err(ENOEXEC);
            }
            let dst = vmm::phys_to_virt(pa) as *mut u8;
            core::ptr::copy_nonoverlapping(file.as_ptr().add(src), dst.add(dst_off), n);
        }
        va += 4096;
    }
    Ok(())
}

unsafe fn load_segment(pml4: u64, file: &[u8], seg: &LoadSegment) -> Result<(), i32> {
    load_segment_at(pml4, file, seg, 0, true)
}

/// Map the Linux initial stack: the last 2 MiB before 0x8000_0000_0000,
/// backed by 512 real 4 KiB pages (RW, NX).  A guard is left below it.
unsafe fn map_stack(pml4: u64) -> Result<(), i32> {
    let p4 = table(pml4);
    let pdpt = if p4.entries[255] & vmm::PRESENT == 0 {
        let p = alloc_table().ok_or(ENOMEM)?;
        p4.entries[255] = p | vmm::PRESENT | vmm::WRITE | vmm::USER;
        p
    } else {
        p4.entries[255] & 0x000F_FFFF_FFFF_F000
    };
    let pp = table(pdpt);
    let pd = if pp.entries[511] & vmm::PRESENT == 0 {
        let p = alloc_table().ok_or(ENOMEM)?;
        pp.entries[511] = p | vmm::PRESENT | vmm::WRITE | vmm::USER;
        p
    } else {
        pp.entries[511] & 0x000F_FFFF_FFFF_F000
    };
    let pdl = table(pd);
    if pdl.entries[511] & vmm::HUGE != 0 {
        return Err(ENOMEM);
    }
    let pt_pa = if pdl.entries[511] & vmm::PRESENT == 0 {
        let p = alloc_table().ok_or(ENOMEM)?;
        pdl.entries[511] = p | vmm::PRESENT | vmm::WRITE | vmm::USER;
        p
    } else {
        pdl.entries[511] & 0x000F_FFFF_FFFF_F000
    };
    let pt = table(pt_pa);
    for i in 0..512 {
        let pa = pmm::alloc_zeroed_page().ok_or(ENOMEM)?;
        pt.entries[i] = pa
            | vmm::PRESENT
            | vmm::WRITE
            | vmm::USER
            | vmm::NX;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// User memory helpers (SMAP-safe: copy through the supervisor identity map)
// ---------------------------------------------------------------------------

unsafe fn user_pa(pml4: u64, va: u64) -> Option<u64> {
    // Canonical user limit: never let the kernel copy path resolve the
    // supervisor identity map, kernel stacks or a non-canonical address.
    const TASK_SIZE_MAX: u64 = 0x0000_8000_0000_0000;
    if va >= TASK_SIZE_MAX {
        return None;
    }
    let p4 = table(pml4);
    let e4 = p4.entries[vmm::pml4_index(va)];
    if e4 & (vmm::PRESENT | vmm::USER) != (vmm::PRESENT | vmm::USER) {
        return None;
    }
    let pp = table(e4 & 0x000F_FFFF_FFFF_F000);
    let e3 = pp.entries[vmm::pdpt_index(va)];
    if e3 & (vmm::PRESENT | vmm::USER) != (vmm::PRESENT | vmm::USER) {
        return None;
    }
    if e3 & vmm::HUGE != 0 {
        // 1 GiB pages must be user pages too.  A supervisor huge page here
        // would otherwise expose all of kernel RAM to copy_from_user.
        if e3 & vmm::USER == 0 {
            return None;
        }
        return Some((e3 & 0x000F_FFFF_C000_0000) + (va & 0x3FFF_FFFF));
    }
    let pdl = table(e3 & 0x000F_FFFF_FFFF_F000);
    let e2 = pdl.entries[vmm::pd_index(va)];
    if e2 & (vmm::PRESENT | vmm::USER) != (vmm::PRESENT | vmm::USER) {
        return None;
    }
    if e2 & vmm::HUGE != 0 {
        // 2 MiB pages must carry USER; the Linux PML4 maps 16 MiB..1 GiB
        // supervisor 2 MiB pages with U/S=0.
        if e2 & vmm::USER == 0 {
            return None;
        }
        return Some((e2 & 0x000F_FFFF_FFE0_0000) + (va & 0x1F_FFFF));
    }
    let pt = table(e2 & 0x000F_FFFF_FFFF_F000);
    let e1 = pt.entries[vmm::pt_index(va)];
    if e1 & (vmm::PRESENT | vmm::USER) != (vmm::PRESENT | vmm::USER) {
        return None;
    }
    Some(e1 & 0x000F_FFFF_FFFF_F000)
}

/// Copy from a user virtual address into a raw destination pointer.  Used by
/// the path reader so it does not have to zero a large stack buffer before
/// copying; caller and validation rules are identical to `copy_from_user`.
unsafe fn copy_from_user_raw(
    pml4: u64,
    va: u64,
    dst: *mut u8,
    len: usize,
) -> Result<(), i32> {
    let mut done = 0usize;
    while done < len {
        let cur = va.checked_add(done as u64).ok_or(EFAULT)?;
        let pa = user_pa(pml4, cur).ok_or(EFAULT)?;
        let off = (cur & 0xfff) as usize;
        let n = (4096 - off).min(len - done);
        core::ptr::copy_nonoverlapping(
            (vmm::phys_to_virt(pa) as *const u8).add(off),
            dst.add(done),
            n,
        );
        done += n;
    }
    Ok(())
}

pub unsafe fn copy_from_user(pml4: u64, va: u64, out: &mut [u8]) -> Result<(), i32> {
    copy_from_user_raw(pml4, va, out.as_mut_ptr(), out.len())
}

unsafe fn write_user(pml4: u64, va: u64, data: &[u8]) -> Result<(), i32> {
    let mut done = 0usize;
    while done < data.len() {
        let cur = va + done as u64;
        let pa = user_pa(pml4, cur).ok_or(EFAULT)?;
        let off = (cur & 0xfff) as usize;
        let n = (4096 - off).min(data.len() - done);
        core::ptr::copy_nonoverlapping(
            data.as_ptr().add(done),
            (vmm::phys_to_virt(pa) as *mut u8).add(off),
            n,
        );
        done += n;
    }
    Ok(())
}

unsafe fn push_bytes(pml4: u64, sp: &mut u64, data: &[u8]) -> Result<u64, i32> {
    *sp -= data.len() as u64;
    write_user(pml4, *sp, data)?;
    Ok(*sp)
}

unsafe fn push_u64(pml4: u64, sp: &mut u64, v: u64) -> Result<(), i32> {
    *sp -= 8;
    write_user(pml4, *sp, &v.to_le_bytes())
}

const AT_NULL: u64 = 0;
const AT_PHDR: u64 = 3;
const AT_PHENT: u64 = 4;
const AT_PHNUM: u64 = 5;
const AT_PAGESZ: u64 = 6;
const AT_BASE: u64 = 7;
const AT_ENTRY: u64 = 9;
const AT_UID: u64 = 11;
const AT_EUID: u64 = 12;
const AT_GID: u64 = 13;
const AT_EGID: u64 = 14;
const AT_HWCAP: u64 = 16;
const AT_CLKTCK: u64 = 17;
const AT_RANDOM: u64 = 25;
const AT_EXECFN: u64 = 31;

/// Build argc/argv/envp/auxv at the top of the Linux stack.  `entry`,
/// `phdr`, `phent` and `phnum` describe the main executable; `at_base` is
/// the dynamic-loader base (0 for a static image).
unsafe fn build_stack(
    pml4: u64,
    entry: u64,
    phdr: u64,
    phent: u64,
    phnum: u64,
    at_base: u64,
    argv: &[&[u8]],
    envp: &[&[u8]],
) -> Result<u64, i32> {
    let mut sp = STACK_TOP - 0x100;
    let argc = argv.len().min(8);
    let envc = envp.len().min(8);
    let mut argv_ptrs = [0u64; 8];
    let mut env_ptrs = [0u64; 8];

    // Strings live above the pointer arrays; order among them is free.
    for i in (0..envc).rev() {
        let mut s = alloc::vec::Vec::with_capacity(envp[i].len() + 1);
        s.extend_from_slice(envp[i]);
        s.push(0);
        env_ptrs[i] = push_bytes(pml4, &mut sp, &s)?;
    }
    for i in (0..argc).rev() {
        let mut s = alloc::vec::Vec::with_capacity(argv[i].len() + 1);
        s.extend_from_slice(argv[i]);
        s.push(0);
        argv_ptrs[i] = push_bytes(pml4, &mut sp, &s)?;
    }
    let exec_name = argv.first().copied().unwrap_or(b"/init");
    let mut exec_buf = alloc::vec::Vec::with_capacity(exec_name.len() + 1);
    exec_buf.extend_from_slice(exec_name);
    exec_buf.push(0);
    let execfn = push_bytes(pml4, &mut sp, &exec_buf)?;
    let random_bytes = [0x5au8; 16];
    let random = push_bytes(pml4, &mut sp, &random_bytes)?;

    // Keep the process-entry %rsp 16-byte aligned.  The words below the
    // auxv vector are: envp NULL, envp pointers, argv NULL, argv pointers,
    // argc.  Each auxv pair is 16 bytes, so only the word count matters.
    sp &= !15;
    let words = 3 + envc + argc; // two NULLs + argc, plus argv/env pointers
    if words % 2 != 0 {
        sp -= 8;
        write_user(pml4, sp, &[0u8; 8])?;
    }

    let pairs: [(u64, u64); 15] = [
        (AT_PHDR, phdr),
        (AT_PHENT, phent),
        (AT_PHNUM, phnum),
        (AT_PAGESZ, 4096),
        (AT_BASE, at_base),
        (AT_ENTRY, entry),
        (AT_UID, 0),
        (AT_EUID, 0),
        (AT_GID, 0),
        (AT_EGID, 0),
        (AT_HWCAP, 0),
        (AT_CLKTCK, 100),
        (AT_RANDOM, random),
        (AT_EXECFN, execfn),
        (AT_NULL, 0),
    ];
    for (k, v) in pairs.iter().rev() {
        push_u64(pml4, &mut sp, *v)?;
        push_u64(pml4, &mut sp, *k)?;
    }
    push_u64(pml4, &mut sp, 0)?; // envp terminator
    for i in (0..envc).rev() {
        push_u64(pml4, &mut sp, env_ptrs[i])?;
    }
    push_u64(pml4, &mut sp, 0)?; // argv terminator
    for i in (0..argc).rev() {
        push_u64(pml4, &mut sp, argv_ptrs[i])?;
    }
    push_u64(pml4, &mut sp, argc as u64)?;
    Ok(sp)
}

// ---------------------------------------------------------------------------
// Task creation / teardown
// ---------------------------------------------------------------------------

pub unsafe fn spawn(file: &[u8], name: &str, argv: &[&str], parent: u32) -> Result<u32, i32> {
    let mut segs = [LoadSegment {
        file_offset: 0,
        vaddr: 0,
        filesz: 0,
        memsz: 0,
        flags: 0,
        align: 1,
    }; 16];
    let (image, n) = elf::load_segments(file, &LoadPolicy::FERRUM_LOW_WINDOW, &mut segs)
        .map_err(|_| ENOEXEC)?;
    let pml4 = build_low_pml4().ok_or(ENOMEM)?;
    for seg in segs[..n].iter() {
        if let Err(e) = load_segment(pml4, file, seg) {
            destroy_low_address_space(pml4);
            return Err(e);
        }
    }
    if let Err(e) = map_stack(pml4) {
        destroy_low_address_space(pml4);
        return Err(e);
    }
    let phdr = image
        .phdr_vaddr
        .unwrap_or_else(|| image.load_min + image.phoff);
    // Forward the shell's words as argv so an interpreter can receive a
    // script path or `-e EXPR`.  Before this, Linux tasks only saw the
    // executable path.
    let mut argv_buf: [&[u8]; 16] = [b""; 16];
    let argc = if argv.is_empty() { 1 } else { argv.len().min(16) };
    for i in 0..argc {
        argv_buf[i] = if argv.is_empty() {
            name.as_bytes()
        } else {
            argv[i].as_bytes()
        };
    }
    let rsp = match build_stack(
        pml4,
        image.entry,
        phdr,
        image.phentsize as u64,
        image.phnum as u64,
        0,
        &argv_buf[..argc],
        &[],
    ) {
        Ok(sp) => sp,
        Err(e) => {
            destroy_low_address_space(pml4);
            return Err(e);
        }
    };
    let brk = (image.load_max + 0xfff) & !0xfff;
    // Register before the task can be scheduled, and keep interrupts off
    // until its mmap cursor is initialised.  Otherwise a timer tick between
    // create_user and these stores can run a task with the native
    // USER_MMAP_BASE cursor.
    if !address_space_register(pml4) {
        destroy_low_address_space(pml4);
        return Err(ENOMEM);
    }
    let flags = cpu::save_and_disable();
    let pid = match sched::create_user(name, pml4, image.entry, rsp, brk, 10, 20, parent, 1, 0) {
        Some(p) => p,
        None => {
            cpu::restore_flags(flags);
            address_space_release(pml4);
            return Err(ENOMEM);
        }
    };
    sched::set_abi(pid, ABI_LINUX);
    if let Some(t) = sched::task_mut(pid) {
        // Anonymous mmap grows down from the high arena; thread stacks and
        // TLS blocks fit comfortably there.
        (*t).mmap_next = HIGH_END;
        (*t).mm_held = 1;
        // Exec-style inheritance: keep non-CLOEXEC descriptors.
        let src = sched::task_mut(parent).unwrap_or(core::ptr::null_mut());
        sched::inherit_fd_table(src, t);
    }
    cpu::restore_flags(flags);
    Ok(pid)
}

/// Load a dynamically linked Linux ET_EXEC: map the main image low, map the
/// interpreter at `LD_BASE` (also in the 4..16 MiB window), and start at the
/// interpreter with AT_BASE/AT_PHDR/AT_ENTRY set.
pub unsafe fn spawn_dynamic(
    file: &[u8],
    path: &str,
    ld_path: &str,
    parent: u32,
) -> Result<u32, i32> {
    let mut segs = [LoadSegment {
        file_offset: 0,
        vaddr: 0,
        filesz: 0,
        memsz: 0,
        flags: 0,
        align: 1,
    }; 32];
    let mut main_policy = LoadPolicy::FERRUM_LOW_WINDOW;
    main_policy.allow_dyn = true;
    main_policy.min_user = 0;
    main_policy.max_user = LOW_END;
    let (image, n) = elf::load_segments(file, &main_policy, &mut segs)
        .map_err(|_| ENOEXEC)?;
    if image.interp.is_none() {
        return Err(ENOEXEC);
    }
    let main_base = if image.e_type == elf::ET_DYN { LOW_START } else { 0 };
    let pml4 = build_low_pml4().ok_or(ENOMEM)?;
    for seg in segs[..n].iter() {
        if let Err(e) = load_segment_at(pml4, file, seg, main_base, true) {
            destroy_low_address_space(pml4);
            return Err(e);
        }
    }

    let ld = match read_vfs_file(ld_path) {
        Ok(v) => v,
        Err(e) => {
            destroy_low_address_space(pml4);
            return Err(e);
        }
    };
    let mut ld_policy = LoadPolicy::LINUX_USER;
    ld_policy.allow_dyn = true;
    ld_policy.min_user = 0;
    ld_policy.max_user = 0x0000_8000_0000_0000;
    ld_policy.max_image_size = 8 * 1024 * 1024;
    ld_policy.max_phnum = 64;
    let mut ldsegs = [LoadSegment {
        file_offset: 0,
        vaddr: 0,
        filesz: 0,
        memsz: 0,
        flags: 0,
        align: 1,
    }; 32];
    let (ldimg, ln) = match elf::load_segments(&ld, &ld_policy, &mut ldsegs) {
        Ok(v) => v,
        Err(_) => {
            destroy_low_address_space(pml4);
            return Err(ENOEXEC);
        }
    };
    for seg in ldsegs[..ln].iter() {
        if let Err(e) = load_segment_at(pml4, &ld, seg, LD_BASE, true) {
            destroy_low_address_space(pml4);
            return Err(e);
        }
    }
    if let Err(e) = map_stack(pml4) {
        destroy_low_address_space(pml4);
        return Err(e);
    }

    let phdr = main_base
        + image
            .phdr_vaddr
            .unwrap_or_else(|| image.load_min + image.phoff);
    let at_entry = main_base + image.entry;
    let env: &[&[u8]] = &[
        b"LD_LIBRARY_PATH=/disk/lib:/disk/lib64:/disk/usr/lib/x86_64-linux-gnu",
    ];
    let rsp = match build_stack(
        pml4,
        at_entry,
        phdr,
        image.phentsize as u64,
        image.phnum as u64,
        LD_BASE,
        &[path.as_bytes()],
        env,
    ) {
        Ok(sp) => sp,
        Err(e) => {
            destroy_low_address_space(pml4);
            return Err(e);
        }
    };
    let brk = (main_base + image.load_max + 0xfff) & !0xfff;
    // See spawn(): register and initialise before the task can be scheduled.
    if !address_space_register(pml4) {
        destroy_low_address_space(pml4);
        return Err(ENOMEM);
    }
    let flags = cpu::save_and_disable();
    let pid = match sched::create_user(
        "linux-dyn",
        pml4,
        ldimg.entry + LD_BASE,
        rsp,
        brk,
        10,
        20,
        parent,
        1,
        0,
    ) {
        Some(p) => p,
        None => {
            cpu::restore_flags(flags);
            address_space_release(pml4);
            return Err(ENOMEM);
        }
    };
    sched::set_abi(pid, ABI_LINUX);
    if let Some(t) = sched::task_mut(pid) {
        (*t).mmap_next = HIGH_END;
        (*t).mm_held = 1;
        let src = sched::task_mut(parent).unwrap_or(core::ptr::null_mut());
        sched::inherit_fd_table(src, t);
    }
    cpu::restore_flags(flags);
    Ok(pid)
}

const ADDR_MASK: u64 = 0x000F_FFFF_FFFF_F000;

/// Free every private 4 KiB user mapping and page-table page in the PML4
/// range covering `[start, end)`.  Only Present+User entries are touched, so
/// the supervisor identity map can never be freed even if the range is wrong.
unsafe fn free_user_pml4_range(pml4: u64, start: u64, end: u64) {
    if end <= start {
        return;
    }
    let p4 = table(pml4);
    let first = vmm::pml4_index(start);
    let last = vmm::pml4_index(end - 1);
    for i4 in first..=last {
        let e4 = p4.entries[i4];
        if e4 & vmm::PRESENT == 0 || e4 & vmm::USER == 0 || e4 & vmm::HUGE != 0 {
            continue;
        }
        let pp_pa = e4 & ADDR_MASK;
        let pp = table(pp_pa);
        for e3 in pp.entries.iter_mut() {
            if *e3 & vmm::PRESENT == 0 || *e3 & vmm::USER == 0 || *e3 & vmm::HUGE != 0 {
                continue;
            }
            let pd_pa = *e3 & ADDR_MASK;
            let pd = table(pd_pa);
            for e2 in pd.entries.iter_mut() {
                if *e2 & vmm::PRESENT == 0 || *e2 & vmm::USER == 0 || *e2 & vmm::HUGE != 0 {
                    continue;
                }
                let pt_pa = *e2 & ADDR_MASK;
                let pt = table(pt_pa);
                for e1 in pt.entries.iter() {
                    if *e1 & vmm::PRESENT != 0 && *e1 & vmm::USER != 0 {
                        pmm::free_page(*e1 & ADDR_MASK);
                    }
                }
                pmm::free_page(pt_pa);
            }
            pmm::free_page(pd_pa);
        }
        pmm::free_page(pp_pa);
    }
}

/// Free a Linux task's private address space.  The supervisor identity pages
/// and the shared kernel-stack PML4 entry are intentionally left alone.
pub unsafe fn destroy_low_address_space(pml4: u64) {
    let p4 = table(pml4);
    // Low user window: 4..16 MiB.
    let low_pdpt = p4.entries[0] & 0x000F_FFFF_FFFF_F000;
    if low_pdpt != 0 {
        let pp = table(low_pdpt);
        let pd = pp.entries[0] & 0x000F_FFFF_FFFF_F000;
        if pd != 0 {
            let pdl = table(pd);
            for i in 2..8 {
                let e = pdl.entries[i];
                if e & vmm::PRESENT == 0 || e & vmm::HUGE != 0 {
                    continue;
                }
                let pt_pa = e & 0x000F_FFFF_FFFF_F000;
                let pt = table(pt_pa);
                for entry in pt.entries.iter() {
                    if *entry & vmm::PRESENT != 0 {
                        pmm::free_page(*entry & 0x000F_FFFF_FFFF_F000);
                    }
                }
                pmm::free_page(pt_pa);
            }
            pmm::free_page(pd);
        }
        pmm::free_page(low_pdpt);
    }
    // High mmap arena: PML4[128..=254] by construction.
    free_user_pml4_range(pml4, HIGH_START, HIGH_END);
    // Stack tree in PML4[255]: one PT with 512 private pages.
    let stack_pdpt = p4.entries[255] & 0x000F_FFFF_FFFF_F000;
    if stack_pdpt != 0 {
        let pp = table(stack_pdpt);
        let pd = pp.entries[511] & 0x000F_FFFF_FFFF_F000;
        if pd != 0 {
            let pdl = table(pd);
            let e = pdl.entries[511];
            if e & vmm::PRESENT != 0 && e & vmm::HUGE == 0 {
                let pt_pa = e & 0x000F_FFFF_FFFF_F000;
                let pt = table(pt_pa);
                for entry in pt.entries.iter() {
                    if *entry & vmm::PRESENT != 0 {
                        pmm::free_page(*entry & 0x000F_FFFF_FFFF_F000);
                    }
                }
                pmm::free_page(pt_pa);
            }
            pmm::free_page(pd);
        }
        pmm::free_page(stack_pdpt);
    }
    pmm::free_page(pml4);
}

// ---------------------------------------------------------------------------
// Address-space lifetime for CLONE_VM thread groups
// ---------------------------------------------------------------------------

/// One reference per task that can still enter the address space (leader and
/// each CLONE_VM sibling).  The table is keyed by PML4 physical address;
/// entries are removed when the last reference is reaped.
const MAX_MM_REFS: usize = sched::MAX_TASKS;

#[derive(Clone, Copy)]
struct MmRef {
    pml4: u64,
    refs: u32,
}

static mut MM_REFS: [MmRef; MAX_MM_REFS] = [MmRef { pml4: 0, refs: 0 }; MAX_MM_REFS];
/// Address spaces whose last task exited while their PML4 was still in CR3.
static mut MM_PENDING: [u64; MAX_MM_REFS] = [0; MAX_MM_REFS];

/// Register the address space of a newly spawned process (one reference).
pub unsafe fn address_space_register(pml4: u64) -> bool {
    if pml4 == 0 {
        return false;
    }
    let flags = cpu::save_and_disable();
    let mut ok = false;
    for e in MM_REFS.iter_mut() {
        if e.refs == 0 {
            e.pml4 = pml4;
            e.refs = 1;
            ok = true;
            break;
        }
    }
    cpu::restore_flags(flags);
    ok
}

/// Add a reference for a new CLONE_VM thread.
pub unsafe fn address_space_acquire(pml4: u64) -> bool {
    let flags = cpu::save_and_disable();
    let mut ok = false;
    for e in MM_REFS.iter_mut() {
        if e.refs != 0 && e.pml4 == pml4 {
            e.refs += 1;
            ok = true;
            break;
        }
    }
    cpu::restore_flags(flags);
    ok
}

/// Drop one reference; the last one frees the page tables.  Freeing while the
/// address space is installed in CR3 is deferred to `flush_pending_mm`.
pub unsafe fn address_space_release(pml4: u64) {
    if pml4 == 0 {
        return;
    }
    let flags = cpu::save_and_disable();
    let mut last = false;
    for e in MM_REFS.iter_mut() {
        if e.refs != 0 && e.pml4 == pml4 {
            e.refs -= 1;
            if e.refs == 0 {
                e.pml4 = 0;
                last = true;
            }
            break;
        }
    }
    if last {
        if cpu::read_cr3() == pml4 {
            for p in MM_PENDING.iter_mut() {
                if *p == 0 {
                    *p = pml4;
                    break;
                }
            }
        } else {
            destroy_low_address_space(pml4);
        }
    }
    cpu::restore_flags(flags);
}

/// Free address spaces deferred because they were still in CR3.  Called by the
/// scheduler right after it installs the next task's PML4.
pub unsafe fn flush_pending_mm() {
    let flags = cpu::save_and_disable();
    let cr3 = cpu::read_cr3();
    for p in MM_PENDING.iter_mut() {
        if *p != 0 && *p != cr3 {
            let mm = *p;
            *p = 0;
            destroy_low_address_space(mm);
        }
    }
    cpu::restore_flags(flags);
}

/// The Linux brk and mmap cursor live in the thread-group leader.  A
/// CLONE_THREAD sibling borrows them.  Descriptor tables are independent of
/// this helper: every thread owns a reference on the shared `FdTable`, so the
/// table survives a leader that exits before its workers.
unsafe fn group_task() -> *mut sched::Task {
    let t = sched::current();
    if t.is_null() {
        return t;
    }
    if (*t).thread != 0 {
        if let Some(l) = sched::task_mut((*t).tgid) {
            if (*l).used != 0 {
                return l;
            }
        }
    }
    t
}

// ---------------------------------------------------------------------------
// System calls
// ---------------------------------------------------------------------------

unsafe fn console_write(pml4: u64, ptr: u64, len: usize) -> i64 {
    if len == 0 {
        return 0;
    }
    if len > 1024 * 1024 {
        return EINVAL as i64;
    }
    let mut remaining = len;
    let mut va = ptr;
    let mut buf = [0u8; 1024];
    while remaining > 0 {
        let n = remaining.min(buf.len());
        if copy_from_user(pml4, va, &mut buf[..n]).is_err() {
            return EFAULT as i64;
        }
        crate::console::write_bytes(&buf[..n]);
        va += n as u64;
        remaining -= n;
    }
    len as i64
}

unsafe fn pipe_write(id: u8, pml4: u64, ptr: u64, len: usize) -> i64 {
    if len > 1024 * 1024 {
        return EINVAL as i64;
    }
    let mut buf = [0u8; 512];
    let mut done = 0usize;
    while done < len {
        let n = (len - done).min(buf.len());
        if copy_from_user(pml4, ptr + done as u64, &mut buf[..n]).is_err() {
            return EFAULT as i64;
        }
        let mut off = 0;
        while off < n {
            if !crate::pipe::writable(id) {
                sched::sleep_ms(1);
                continue;
            }
            let w = crate::pipe::write(id, &buf[off..n]);
            if w == 0 {
                sched::sleep_ms(1);
            }
            off += w;
        }
        done += n;
    }
    done as i64
}

unsafe fn write_file_open(open: *mut fdtable::OpenFile, pml4: u64, ptr: u64, len: usize) -> i64 {
    let node = (*open).node;
    if len > 8 * 1024 * 1024 {
        return EINVAL as i64;
    }
    // Small (stdio-sized) writes use a stack buffer.  `write_node` takes the
    // whole buffer in one call, so chunking is not an option here: larger
    // writes keep the old heap path.
    if len <= 4096 {
        let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); 4096];
        let data = stack_buf(&mut raw, len);
        if copy_from_user(pml4, ptr, data).is_err() {
            return EFAULT as i64;
        }
        return match crate::vfs::write_node(node, data) {
            Ok(()) => {
                (*open).offset = len as u64;
                len as i64
            }
            Err(_) => EIO as i64,
        };
    }
    let mut data = alloc::vec![0u8; len];
    if copy_from_user(pml4, ptr, &mut data).is_err() {
        return EFAULT as i64;
    }
    match crate::vfs::write_node(node, &data) {
        Ok(()) => {
            (*open).offset = len as u64;
            len as i64
        }
        Err(_) => EIO as i64,
    }
}

unsafe fn write_fd(fd: i32, pml4: u64, ptr: u64, len: usize) -> i64 {
    if len == 0 {
        return 0;
    }
    let open = fdtable::acquire(fd_table_peek(), fd);
    if !open.is_null() {
        let ret = match (*open).kind {
            crate::pipe::FD_FILE => write_file_open(open, pml4, ptr, len),
            crate::pipe::FD_PIPE_WRITE => pipe_write((*open).pipe, pml4, ptr, len),
            fdtable::FD_CONSOLE_OUT => console_write(pml4, ptr, len),
            _ => EBADF as i64,
        };
        fdtable::open_put(open);
        return ret;
    }
    // Before the first descriptor-table allocation, fd 1/2 means the console.
    if fd_table_peek().is_null() && (fd == 1 || fd == 2) {
        return console_write(pml4, ptr, len);
    }
    EBADF as i64
}

fn sys_write(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    unsafe { write_fd(r.rdi as i32, pml4, r.rsi, r.rdx as usize) }
}

unsafe fn pipe_read(id: u8, pml4: u64, ptr: u64, len: usize) -> i64 {
    let mut buf = [0u8; 4096];
    let want = len.min(buf.len());
    loop {
        match crate::pipe::read(id, &mut buf[..want]) {
            Some(0) => return 0,
            Some(n) => {
                if write_user(pml4, ptr, &buf[..n]).is_err() {
                    return EFAULT as i64;
                }
                return n as i64;
            }
            None => sched::sleep_ms(2),
        }
    }
}

fn sys_read(r: &LinuxRegs) -> i64 {
    let fd = r.rdi as i32;
    if r.rdx == 0 {
        return 0;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    let table = unsafe { fd_table_peek() };
    let open = unsafe { fdtable::acquire(table, fd) };
    if !open.is_null() {
        let ret = unsafe {
            match (*open).kind {
                crate::pipe::FD_FILE => {
                    read_file_open(open, pml4, r.rsi, r.rdx as usize, None)
                }
                crate::pipe::FD_PIPE_READ => pipe_read((*open).pipe, pml4, r.rsi, r.rdx as usize),
                fdtable::FD_CONSOLE_IN => 0,
                _ => EBADF as i64,
            }
        };
        unsafe { fdtable::open_put(open) };
        return ret;
    }
    if table.is_null() && fd == 0 {
        // Console input is delivered to the native keyboard/serial queues.
        // A blocking Linux tty is a later stage; report end-of-file for now.
        return 0;
    }
    EBADF as i64
}

fn sys_pread64(r: &LinuxRegs) -> i64 {
    sys_read_file(r, Some(r.r10))
}

fn sys_brk(r: &LinuxRegs) -> i64 {
    unsafe {
        let t = group_task();
        let old = (*t).brk;
        let req = r.rdi;
        if req == 0 {
            return old as i64;
        }
        if req < (*t).brk_start || req > LOW_END {
            return old as i64;
        }
        let mut va = (old + 0xfff) & !0xfff;
        let end = (req + 0xfff) & !0xfff;
        while va < end {
            let pa = match pmm::alloc_zeroed_page() {
                Some(p) => p,
                None => return old as i64,
            };
            if !map_user_page((*t).pml4, va, pa, true, false) {
                pmm::free_page(pa);
                return old as i64;
            }
            va += 4096;
        }
        (*t).brk = req;
        req as i64
    }
}

/// Linux mmap.  Non-fixed mappings come from the high arena and grow down.
/// MAP_FIXED is honoured in both the 4..16 MiB low window (the in-tree loader
/// and static images) and the high arena (glibc's ld.so reserves a libc-sized
/// range with a non-fixed mmap, then remaps pieces of it with MAP_FIXED).
/// Anonymous and file-backed pages are allocated eagerly (no demand paging
/// yet); file pages beyond EOF stay zero.
fn sys_mmap(r: &LinuxRegs) -> i64 {
    unsafe {
        let t = group_task();
        let Some(len) = r.rsi.checked_add(0xfff) else { return ENOMEM as i64 };
        let len = len & !0xfff;
        if len == 0 {
            return EINVAL as i64;
        }
        if len > MMAP_MAX {
            return ENOMEM as i64;
        }
        let prot = r.rdx as u32;
        let flags = r.r10;
        let fd = r.r8 as i32;
        let off = r.r9;
        let fixed = flags & 0x10 != 0;
        let anon = flags & 0x20 != 0 || fd < 0;
        let base = if fixed {
            let base = r.rdi & !0xfff;
            let Some(end) = base.checked_add(len) else { return ENOMEM as i64 };
            let low_ok = base >= LOW_START && end <= LOW_END;
            let high_ok = base >= HIGH_START && end <= HIGH_END;
            if !low_ok && !high_ok {
                return ENOMEM as i64;
            }
            base
        } else {
            let next = (*t).mmap_next;
            let Some(b) = next.checked_sub(len) else { return ENOMEM as i64 };
            let b = b & !0xfff;
            if b < HIGH_START {
                return ENOMEM as i64;
            }
            (*t).mmap_next = b;
            b
        };
        let mut node = None;
        let mut file_size = 0u64;
        if !anon {
            let open = fdtable::acquire(fd_table_peek(), fd);
            if open.is_null() || (*open).kind != crate::pipe::FD_FILE {
                if !open.is_null() {
                    fdtable::open_put(open);
                }
                return EBADF as i64;
            }
            node = Some((*open).node);
            file_size = crate::vfs::size((*open).node) as u64;
            fdtable::open_put(open);
        }
        let writable = prot & 2 != 0 || prot == 0;
        let exec = prot & 4 != 0;
        let mut va = base;
        let end = base + len;
        while va < end {
            // MAP_FIXED may replace an existing leaf (glibc remaps the range
            // it just reserved), so drop the old page instead of leaking it.
            let mut replaced = false;
            if fixed {
                if let Some(old) = vmm::unmap_page((*t).pml4, va) {
                    pmm::free_page(old);
                    replaced = true;
                }
            }
            let pa = match pmm::alloc_zeroed_page() {
                Some(p) => p,
                None => return ENOMEM as i64,
            };
            if !map_user_page((*t).pml4, va, pa, writable, exec) {
                pmm::free_page(pa);
                return ENOMEM as i64;
            }
            if let Some(n) = node {
                let file_off = off.saturating_add(va - base);
                if file_off < file_size && file_off <= u32::MAX as u64 {
                    let nread = (file_size - file_off).min(4096) as usize;
                    let dst = core::slice::from_raw_parts_mut(
                        vmm::phys_to_virt(pa) as *mut u8,
                        nread,
                    );
                    let _ = crate::vfs::read_at(n, file_off as u32, dst);
                }
            }
            if replaced {
                vmm::flush_page(va);
            }
            va += 4096;
        }
        base as i64
    }
}

/// Copy a NUL-terminated user string into `out` and return its length.
///
/// Copies are chunked at 64 bytes and at page boundaries: a valid string never
/// causes a read into an unmapped page (the bytes after the terminator may be
/// copied, but only inside a page already containing mapped string bytes), and
/// a short path copies only one 64-byte chunk.  The destination is written
/// through a raw pointer, so the caller's buffer is not pre-zeroed.  This
/// replaces the old one-`copy_from_user`-per-character path and its heap
/// `Vec`: one page-table walk per 64 bytes instead of one per byte.
unsafe fn read_cstr(
    pml4: u64,
    ptr: u64,
    out: &mut [core::mem::MaybeUninit<u8>],
) -> Result<usize, i32> {
    let max = out.len();
    if max == 0 {
        return Err(ENAMETOOLONG);
    }
    let dst = out.as_mut_ptr() as *mut u8;
    let mut done = 0usize;
    while done < max {
        let cur = ptr.checked_add(done as u64).ok_or(EFAULT)?;
        let off = (cur & 0xfff) as usize;
        let chunk = (4096 - off).min(max - done).min(64);
        let p = dst.add(done);
        copy_from_user_raw(pml4, cur, p, chunk)?;
        let bytes = core::slice::from_raw_parts(p, chunk);
        if let Some(pos) = bytes.iter().position(|&b| b == 0) {
            return Ok(done + pos);
        }
        done += chunk;
    }
    Err(ENAMETOOLONG)
}

/// View the initialized prefix of a path buffer.  `n` bytes were written by
/// `read_cstr`; the rest of the `MaybeUninit` array must not be read.
unsafe fn path_str(raw: &[core::mem::MaybeUninit<u8>], n: usize) -> &[u8] {
    core::slice::from_raw_parts(raw.as_ptr() as *const u8, n)
}

/// Fixed-size stack buffer used for Linux path arguments.  Linux's PATH_MAX
/// is 4096 but the VFS here rejects longer paths anyway; 512 matches the old
/// `read_cstr(.., 512)` cap.
const LINUX_PATH_MAX: usize = 512;

pub unsafe fn read_vfs_file(path: &str) -> Result<alloc::vec::Vec<u8>, i32> {
    let idx = crate::vfs::lookup(path).ok_or(ENOENT)?;
    if crate::vfs::is_dir(idx) {
        return Err(EISDIR);
    }
    let size = crate::vfs::size(idx);
    if size == 0 || size > 8 * 1024 * 1024 {
        return Err(ENOEXEC);
    }
    let mut buf = alloc::vec![0u8; size];
    let mut got = 0usize;
    while got < size {
        match crate::vfs::read_at(idx, got as u32, &mut buf[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(_) => return Err(EIO),
        }
    }
    if got != size {
        return Err(EIO);
    }
    Ok(buf)
}

fn fill_stat(st: &mut [u8; 144], mode: u32, size: u64, ino: u64) {
    st[8..16].copy_from_slice(&ino.to_le_bytes());
    st[16..24].copy_from_slice(&1u64.to_le_bytes());
    st[24..28].copy_from_slice(&mode.to_le_bytes());
    st[28..32].copy_from_slice(&0u32.to_le_bytes());
    st[32..36].copy_from_slice(&0u32.to_le_bytes());
    st[48..56].copy_from_slice(&size.to_le_bytes());
    st[56..64].copy_from_slice(&4096u64.to_le_bytes());
    st[64..72].copy_from_slice(&size.div_ceil(512).to_le_bytes());
}

const O_CREAT: u64 = 0x40;
const O_TRUNC: u64 = 0x200;
const O_APPEND: u64 = 0x400;
const O_NONBLOCK: u64 = 0x800;
const O_DIRECTORY: u64 = 0x10000;
const O_CLOEXEC: u64 = 0x80000;

unsafe fn do_open(pml4: u64, path_ptr: u64, flags: u64) -> i64 {
    let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let n = match read_cstr(pml4, path_ptr, &mut raw) {
        Ok(n) => n,
        Err(e) => return e as i64,
    };
    let path = match core::str::from_utf8(path_str(&raw, n)) {
        Ok(p) => p,
        Err(_) => return EINVAL as i64,
    };
    let idx = match crate::vfs::lookup(path) {
        Some(i) => i,
        None if flags & O_CREAT != 0 => match crate::vfs::create_file_p(path) {
            Ok(i) => i,
            Err(_) => return ENOENT as i64,
        },
        None => return ENOENT as i64,
    };
    if crate::vfs::is_dir(idx) && flags & O_DIRECTORY == 0 && flags & 0x3 != 0 {
        return EISDIR as i64;
    }
    if flags & O_TRUNC != 0 && !crate::vfs::is_dir(idx) {
        let _ = crate::vfs::write_node(idx, &[]);
    }
    let table = fd_table();
    if table.is_null() {
        return ENOMEM as i64;
    }
    let status = (flags as u32) & (fdtable::O_ACCMODE | O_APPEND as u32 | O_NONBLOCK as u32);
    let open = fdtable::open_new(crate::pipe::FD_FILE, 0, idx, status);
    if open.is_null() {
        return ENOMEM as i64;
    }
    let fd_flags = if flags & O_CLOEXEC != 0 {
        fdtable::FD_CLOEXEC
    } else {
        0
    };
    match fdtable::alloc(table, open, fd_flags, fdtable::FD_MIN_ALLOC) {
        Ok(fd) => fd as i64,
        Err(e) => {
            fdtable::open_put(open);
            fd_err(e)
        }
    }
}

fn sys_openat(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    unsafe { do_open(pml4, r.rsi, r.rdx) }
}

fn sys_open(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    unsafe { do_open(pml4, r.rdi, r.rsi) }
}

fn sys_fcntl(r: &LinuxRegs) -> i64 {
    const F_DUPFD: u64 = 0;
    const F_GETFD: u64 = 1;
    const F_SETFD: u64 = 2;
    const F_GETFL: u64 = 3;
    const F_SETFL: u64 = 4;
    const F_DUPFD_CLOEXEC: u64 = 1030;

    let fd = r.rdi as i32;
    let cmd = r.rsi;
    let arg = r.rdx as i32;
    let table = unsafe { fd_table_peek() };
    if table.is_null() {
        return EBADF as i64;
    }
    match cmd {
        F_DUPFD | F_DUPFD_CLOEXEC => {
            if arg < 0 {
                return EINVAL as i64;
            }
            let cloexec = cmd == F_DUPFD_CLOEXEC;
            match unsafe { fdtable::dup_from(table, fd, arg as u32, cloexec) } {
                Ok(n) => n as i64,
                Err(e) => fd_err(e),
            }
        }
        F_GETFD => match unsafe { fdtable::get_fd_flags(table, fd) } {
            Ok(flags) => flags as i64,
            Err(e) => fd_err(e),
        },
        F_SETFD => match unsafe { fdtable::set_fd_flags(table, fd, r.rdx as u32) } {
            Ok(()) => 0,
            Err(e) => fd_err(e),
        },
        F_GETFL => match unsafe { fdtable::get_status(table, fd) } {
            Ok(flags) => flags as i64,
            Err(e) => fd_err(e),
        },
        F_SETFL => match unsafe { fdtable::set_status(table, fd, r.rdx as u32) } {
            Ok(()) => 0,
            Err(e) => fd_err(e),
        },
        _ => EINVAL as i64,
    }
}

fn sys_dup(r: &LinuxRegs) -> i64 {
    let table = unsafe { fd_table_peek() };
    if table.is_null() {
        return EBADF as i64;
    }
    match unsafe {
        fdtable::dup_from(table, r.rdi as i32, fdtable::FD_MIN_ALLOC, false)
    } {
        Ok(fd) => fd as i64,
        Err(e) => fd_err(e),
    }
}

fn sys_dup2(r: &LinuxRegs) -> i64 {
    let table = unsafe { fd_table_peek() };
    if table.is_null() {
        return EBADF as i64;
    }
    match unsafe { fdtable::dup_to(table, r.rdi as i32, r.rsi as i32, false, false) } {
        Ok(fd) => fd as i64,
        Err(e) => fd_err(e),
    }
}

fn sys_dup3(r: &LinuxRegs) -> i64 {
    if r.rdx != 0 && r.rdx != O_CLOEXEC {
        return EINVAL as i64;
    }
    let table = unsafe { fd_table_peek() };
    if table.is_null() {
        return EBADF as i64;
    }
    match unsafe {
        fdtable::dup_to(
            table,
            r.rdi as i32,
            r.rsi as i32,
            r.rdx & O_CLOEXEC != 0,
            true,
        )
    } {
        Ok(fd) => fd as i64,
        Err(e) => fd_err(e),
    }
}

fn sys_close_range(r: &LinuxRegs) -> i64 {
    const CLOSE_RANGE_UNSHARE: u32 = 2;
    const CLOSE_RANGE_CLOEXEC: u32 = 4;
    let flags = r.rdx as u32;
    if flags & !(CLOSE_RANGE_UNSHARE | CLOSE_RANGE_CLOEXEC) != 0 {
        return EINVAL as i64;
    }
    // UNSHARE would copy the table; the kernel has no fork yet, so there is no
    // private copy to make.  Linux callers that pass it expect the same result
    // as close_range without the flag on a single-threaded process.
    let first = r.rdi as u32;
    let last = r.rsi as u32;
    let table = unsafe { fd_table_peek() };
    if table.is_null() {
        return 0;
    }
    match unsafe {
        fdtable::close_range(
            table,
            first,
            last,
            flags & CLOSE_RANGE_CLOEXEC != 0,
        )
    } {
        Ok(_) => 0,
        Err(e) => fd_err(e),
    }
}

fn sys_close(r: &LinuxRegs) -> i64 {
    let fd = r.rdi as i32;
    let table = unsafe { fd_table_peek() };
    if table.is_null() {
        return if (0..=2).contains(&fd) { 0 } else { EBADF as i64 };
    }
    match unsafe { fdtable::close(table, fd) } {
        Ok(()) => 0,
        Err(e) => fd_err(e),
    }
}

/// Initialise only the first `len` bytes of a stack scratch array and return
/// them as a `&mut [u8]`.  A plain `[0u8; 4096]` local makes the compiler
/// memset the whole 4 KiB on every syscall; under TCG that alone cost more
/// than the syscall (a one-byte read regressed from ~4k to ~56k cycles/op).
fn stack_buf(raw: &mut [core::mem::MaybeUninit<u8>], len: usize) -> &mut [u8] {
    let init = &mut raw[..len];
    for b in init.iter_mut() {
        b.write(0);
    }
    // Every element has just been written, so the MaybeUninit array is fully
    // initialised and the cast to [u8] is sound.
    unsafe { &mut *(init as *mut [core::mem::MaybeUninit<u8>] as *mut [u8]) }
}

unsafe fn read_file_open(
    open: *mut fdtable::OpenFile,
    pml4: u64,
    ptr: u64,
    len: usize,
    explicit_offset: Option<u64>,
) -> i64 {
    if len == 0 {
        return 0;
    }
    let node = (*open).node;
    let off = explicit_offset.unwrap_or((*open).offset);
    if off > u32::MAX as u64 {
        return EINVAL as i64;
    }
    // Read in 4 KiB chunks through a stack buffer.  The old path allocated an
    // `alloc::vec![0u8; len.min(65536)]` for every read (including one-byte
    // stdio reads); the heap is now only touched by the VFS itself.
    let want = len.min(65536);
    let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); 4096];
    let mut total = 0usize;
    while total < want {
        let chunk = (want - total).min(raw.len());
        let Some(cur) = off.checked_add(total as u64) else {
            return EINVAL as i64;
        };
        if cur > u32::MAX as u64 {
            break;
        }
        let buf = stack_buf(&mut raw, chunk);
        let n = match crate::vfs::read_at(node, cur as u32, buf) {
            Ok(n) => n,
            Err(_) => return EIO as i64,
        };
        if n == 0 {
            break;
        }
        let Some(dst) = ptr.checked_add(total as u64) else {
            return EFAULT as i64;
        };
        if write_user(pml4, dst, &buf[..n]).is_err() {
            return EFAULT as i64;
        }
        total += n;
        if n < chunk {
            break;
        }
    }
    if explicit_offset.is_none() {
        (*open).offset = off + total as u64;
    }
    total as i64
}

fn sys_read_file(r: &LinuxRegs, explicit_offset: Option<u64>) -> i64 {
    let fd = r.rdi as i32;
    let pml4 = unsafe { (*sched::current()).pml4 };
    let open = unsafe { fdtable::acquire(fd_table_peek(), fd) };
    if open.is_null() {
        return EBADF as i64;
    }
    if unsafe { (*open).kind } != crate::pipe::FD_FILE {
        unsafe { fdtable::open_put(open) };
        return EBADF as i64;
    }
    let ret = unsafe { read_file_open(open, pml4, r.rsi, r.rdx as usize, explicit_offset) };
    unsafe { fdtable::open_put(open) };
    ret
}

fn sys_stat_path(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let n = match unsafe { read_cstr(pml4, r.rdi, &mut raw) } {
        Ok(n) => n,
        Err(e) => return e as i64,
    };
    let Ok(path) = core::str::from_utf8(unsafe { path_str(&raw, n) }) else {
        return EINVAL as i64;
    };
    let Some(idx) = (unsafe { crate::vfs::lookup(path) }) else {
        return ENOENT as i64;
    };
    let size = crate::vfs::size(idx) as u64;
    let mode = if crate::vfs::is_dir(idx) { 0o040755 } else { 0o100644 };
    let mut st = [0u8; 144];
    fill_stat(&mut st, mode, size, idx as u64);
    if unsafe { write_user(pml4, r.rsi, &st) }.is_err() {
        return EFAULT as i64;
    }
    0
}

fn sys_uname(r: &LinuxRegs) -> i64 {
    let mut buf = [0u8; 6 * 65];
    let fields: [&[u8]; 6] = [b"Linux", b"ferrum", b"0.1.0", b"FerrumOS", b"x86_64", b"(none)"];
    for (i, f) in fields.iter().enumerate() {
        let n = f.len().min(64);
        buf[i * 65..i * 65 + n].copy_from_slice(&f[..n]);
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    if unsafe { write_user(pml4, r.rdi, &buf) }.is_err() {
        return EFAULT as i64;
    }
    0
}

fn sys_fstat(r: &LinuxRegs) -> i64 {
    let fd = r.rdi as i32;
    let mut st = [0u8; 144];
    let pml4 = unsafe { (*sched::current()).pml4 };
    let open = unsafe { fdtable::acquire(fd_table_peek(), fd) };
    if !open.is_null() {
        let (mode, size, ino) = unsafe {
            if (*open).kind == crate::pipe::FD_FILE {
                let node = (*open).node;
                let mode = if crate::vfs::is_dir(node) { 0o040755 } else { 0o100644 };
                (mode, crate::vfs::size(node) as u64, node as u64)
            } else if (*open).kind == fdtable::FD_CONSOLE_IN
                || (*open).kind == fdtable::FD_CONSOLE_OUT
            {
                (0o020666, 0, 0)
            } else {
                (0o010600, 0, 0)
            }
        };
        unsafe { fdtable::open_put(open) };
        fill_stat(&mut st, mode, size, ino);
        if unsafe { write_user(pml4, r.rsi, &st) }.is_err() {
            return EFAULT as i64;
        }
        return 0;
    }
    if fd < 0 || fd > 2 {
        return EBADF as i64;
    }
    fill_stat(&mut st, 0o020666, 0, 0);
    if unsafe { write_user(pml4, r.rsi, &st) }.is_err() {
        return EFAULT as i64;
    }
    0
}

fn sys_fstatat(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let n = match unsafe { read_cstr(pml4, r.rsi, &mut raw) } {
        Ok(n) => n,
        Err(e) => return e as i64,
    };
    let Ok(path) = core::str::from_utf8(unsafe { path_str(&raw, n) }) else {
        return EINVAL as i64;
    };
    let Some(idx) = (unsafe { crate::vfs::lookup(path) }) else {
        return ENOENT as i64;
    };
    let size = crate::vfs::size(idx) as u64;
    let mode = if crate::vfs::is_dir(idx) { 0o040755 } else { 0o100644 };
    let mut st = [0u8; 144];
    fill_stat(&mut st, mode, size, idx as u64);
    if unsafe { write_user(pml4, r.rdx, &st) }.is_err() {
        return EFAULT as i64;
    }
    0
}

fn sys_access(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let n = match unsafe { read_cstr(pml4, r.rdi, &mut raw) } {
        Ok(n) => n,
        Err(e) => return e as i64,
    };
    let Ok(path) = core::str::from_utf8(unsafe { path_str(&raw, n) }) else {
        return EINVAL as i64;
    };
    if unsafe { crate::vfs::lookup(path) }.is_some() {
        0
    } else {
        ENOENT as i64
    }
}

fn sys_lseek(r: &LinuxRegs) -> i64 {
    let fd = r.rdi as i32;
    let open = unsafe { fdtable::acquire(fd_table_peek(), fd) };
    if open.is_null() {
        return EBADF as i64;
    }
    if unsafe { (*open).kind } != crate::pipe::FD_FILE {
        unsafe { fdtable::open_put(open) };
        return ESPIPE as i64;
    }
    let node = unsafe { (*open).node };
    let cur = unsafe { (*open).offset as i64 };
    let off = r.rsi as i64;
    let base = match r.rdx {
        0 => 0,
        1 => cur,
        2 => crate::vfs::size(node) as i64,
        _ => {
            unsafe { fdtable::open_put(open) };
            return EINVAL as i64;
        }
    };
    let next = base.saturating_add(off);
    if next < 0 || next > u32::MAX as i64 {
        unsafe { fdtable::open_put(open) };
        return EINVAL as i64;
    }
    unsafe {
        (*open).offset = next as u64;
        fdtable::open_put(open);
    }
    next
}

fn sys_getcwd(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let data = b"/\0";
    if unsafe { write_user(pml4, r.rdi, data) }.is_err() {
        return EFAULT as i64;
    }
    r.rdi as i64
}

fn sys_getaffinity(r: &LinuxRegs) -> i64 {
    if r.rdx != 0 {
        let pml4 = unsafe { (*sched::current()).pml4 };
        let mask = 1u64.to_le_bytes();
        if unsafe { write_user(pml4, r.rdx, &mask) }.is_err() {
            return EFAULT as i64;
        }
    }
    8
}

/// Minimal `poll(2)`.
///
/// Boa/glibc's static startup (`__libc_check_standard_fds`) polls fds 0..2
/// with events=0 and treats an ENOSYS as fatal, so `poll` must exist even
/// though this kernel has no generic readiness queue.  Console and regular
/// files report POLLOUT immediately; invalid fds report POLLNVAL.
fn sys_poll(r: &LinuxRegs) -> i64 {
    const POLLOUT: u16 = 0x004;
    const POLLNVAL: u16 = 0x020;
    const MAX_NFDS: usize = 1024;

    let nfds = r.rsi as usize;
    if nfds > MAX_NFDS {
        return EINVAL as i64;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut ready = 0i64;
    for i in 0..nfds {
        let va = match r.rdi.checked_add((i * 8) as u64) {
            Some(v) => v,
            None => return EFAULT as i64,
        };
        let mut pfd = [0u8; 8];
        if unsafe { copy_from_user(pml4, va, &mut pfd) }.is_err() {
            return EFAULT as i64;
        }
        let fd = i32::from_le_bytes([pfd[0], pfd[1], pfd[2], pfd[3]]);
        let events = u16::from_le_bytes([pfd[4], pfd[5]]);
        let table = unsafe { fd_table_peek() };
        let valid = if table.is_null() {
            (0..=2).contains(&fd)
        } else {
            unsafe { fdtable::is_valid(table, fd) }
        };
        let revents = if !valid { POLLNVAL } else { events & POLLOUT };
        let bytes = revents.to_le_bytes();
        if unsafe { write_user(pml4, va + 6, &bytes) }.is_err() {
            return EFAULT as i64;
        }
        if revents != 0 {
            ready += 1;
        }
    }
    ready
}

fn sys_writev(r: &LinuxRegs) -> i64 {
    let fd = r.rdi as i32;
    let cnt = r.rdx as usize;
    if cnt > 16 {
        return EINVAL as i64;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut total = 0i64;
    for i in 0..cnt {
        let mut iv = [0u8; 16];
        if unsafe { copy_from_user(pml4, r.rsi + (i as u64) * 16, &mut iv) }.is_err() {
            return EFAULT as i64;
        }
        let base = u64::from_le_bytes(iv[0..8].try_into().unwrap());
        let len = u64::from_le_bytes(iv[8..16].try_into().unwrap());
        if len > 1024 * 1024 {
            return EINVAL as i64;
        }
        let mut done = 0u64;
        while done < len {
            let n = ((len - done) as usize).min(4096);
            let w = unsafe { write_fd(fd, pml4, base + done, n) };
            if w < 0 {
                return if total > 0 { total } else { w };
            }
            done += w as u64;
            total += w;
            if w == 0 {
                break;
            }
        }
    }
    total
}

fn sys_clock_gettime(r: &LinuxRegs) -> i64 {
    let ms = crate::pit::uptime_ms();
    // 16-byte timespec on the stack: the previous `.to_le_bytes().concat()`
    // allocated twice per call, and clock_gettime is a glibc hot path.
    let mut ts = [0u8; 16];
    ts[0..8].copy_from_slice(&(ms / 1000).to_le_bytes());
    ts[8..16].copy_from_slice(&(((ms % 1000) * 1_000_000) as u64).to_le_bytes());
    let pml4 = unsafe { (*sched::current()).pml4 };
    if unsafe { write_user(pml4, r.rsi, &ts) }.is_err() {
        return EFAULT as i64;
    }
    0
}

/// gettimeofday(2).  FerrumOS has no vDSO and no persistent wall clock in
/// the Linux path, so this reports monotonic uptime like clock_gettime.
/// QuickJS/glibc use it for Date and elapsed-time helpers.
fn sys_gettimeofday(r: &LinuxRegs) -> i64 {
    let ms = crate::pit::uptime_ms();
    let pml4 = unsafe { (*sched::current()).pml4 };
    if r.rdi != 0 {
        let mut tv = [0u8; 16];
        tv[0..8].copy_from_slice(&(ms / 1000).to_le_bytes());
        tv[8..16].copy_from_slice(&(((ms % 1000) * 1000) as u64).to_le_bytes());
        if unsafe { write_user(pml4, r.rdi, &tv) }.is_err() {
            return EFAULT as i64;
        }
    }
    if r.rsi != 0 {
        if unsafe { write_user(pml4, r.rsi, &[0u8; 8]) }.is_err() {
            return EFAULT as i64;
        }
    }
    0
}

/// ioctl(2) for stdio fds: no termios state, so TCGETS/TCSETS answer ENOTTY
/// (as a real non-tty does), while TIOCGWINSZ reports the serial geometry.
fn sys_ioctl(r: &LinuxRegs) -> i64 {
    let fd = r.rdi as i32;
    if !(0..=2).contains(&fd) {
        return ENOTTY as i64;
    }
    match r.rsi as u32 {
        0x5401..=0x5407 => ENOTTY as i64,
        0x5413 => {
            if r.rdx != 0 {
                let mut ws = [0u8; 8];
                ws[0..2].copy_from_slice(&80u16.to_le_bytes());
                ws[2..4].copy_from_slice(&25u16.to_le_bytes());
                let pml4 = unsafe { (*sched::current()).pml4 };
                if unsafe { write_user(pml4, r.rdx, &ws) }.is_err() {
                    return EFAULT as i64;
                }
            }
            0
        }
        0x5414 => 0,
        _ => ENOTTY as i64,
    }
}

fn sys_getrandom(r: &LinuxRegs) -> i64 {
    let len = r.rsi as usize;
    if len > 256 {
        return EINVAL as i64;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut buf = [0u8; 256];
    let mut x = crate::pit::tsc() ^ 0x9E37_79B9_7F4A_7C15;
    for b in buf[..len].iter_mut() {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *b = x as u8;
    }
    if unsafe { write_user(pml4, r.rdi, &buf[..len]) }.is_err() {
        return EFAULT as i64;
    }
    len as i64
}

const ESRCH: i32 = -3;

unsafe fn write_rlimit(pml4: u64, addr: u64, soft: u64, hard: u64) -> Result<(), i32> {
    if addr == 0 {
        return Ok(());
    }
    let mut lim = [0u8; 16];
    lim[0..8].copy_from_slice(&soft.to_le_bytes());
    lim[8..16].copy_from_slice(&hard.to_le_bytes());
    write_user(pml4, addr, &lim)
}

unsafe fn read_rlimit(pml4: u64, addr: u64) -> Result<(u64, u64), i32> {
    let mut lim = [0u8; 16];
    copy_from_user(pml4, addr, &mut lim)?;
    Ok((
        u64::from_le_bytes(lim[0..8].try_into().unwrap()),
        u64::from_le_bytes(lim[8..16].try_into().unwrap()),
    ))
}

/// RLIMIT_STACK is fixed at 8 MiB.  RLIMIT_NOFILE reports the live fd table.
unsafe fn get_limit(resource: u64, table: *mut fdtable::FdTable) -> Option<(u64, u64)> {
    match resource {
        3 => Some((8 * 1024 * 1024, 8 * 1024 * 1024)),
        RLIMIT_NOFILE => {
            if table.is_null() {
                Some((fdtable::FD_SOFT_DEFAULT as u64, fdtable::FD_HARD_MAX as u64))
            } else {
                let (soft, hard, _, _) = fdtable::limits(table);
                Some((soft as u64, hard as u64))
            }
        }
        _ => None,
    }
}

unsafe fn set_nofile_limit(
    table: *mut fdtable::FdTable,
    soft: u64,
    hard: u64,
) -> Result<(), i32> {
    if soft > hard || hard == 0 || hard > fdtable::FD_HARD_MAX as u64 {
        return Err(EINVAL);
    }
    fdtable::set_limits(table, soft as u32, hard as u32).map_err(|e| fd_err(e) as i32)
}

fn sys_prlimit64(r: &LinuxRegs) -> i64 {
    let pid = r.rdi as i32;
    if pid < 0
        || (pid != 0
            && pid as u32 != sched::current_tgid()
            && pid as u32 != sched::current_pid())
    {
        return ESRCH as i64;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    let table = unsafe { fd_table() };
    if table.is_null() {
        return ENOMEM as i64;
    }
    let old = match unsafe { get_limit(r.rsi, table) } {
        Some(l) => l,
        None => return EINVAL as i64,
    };
    if r.rdx != 0 {
        if r.rsi == RLIMIT_NOFILE {
            let (soft, hard) = match unsafe { read_rlimit(pml4, r.rdx) } {
                Ok(v) => v,
                Err(e) => return e as i64,
            };
            if let Err(e) = unsafe { set_nofile_limit(table, soft, hard) } {
                return e as i64;
            }
        } else if r.rsi != 3 {
            return EINVAL as i64;
        }
    }
    if unsafe { write_rlimit(pml4, r.r10, old.0, old.1) }.is_err() {
        return EFAULT as i64;
    }
    0
}

fn sys_getrlimit(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let table = unsafe { fd_table() };
    if table.is_null() {
        return ENOMEM as i64;
    }
    let old = match unsafe { get_limit(r.rdi, table) } {
        Some(l) => l,
        None => return EINVAL as i64,
    };
    if unsafe { write_rlimit(pml4, r.rsi, old.0, old.1) }.is_err() {
        return EFAULT as i64;
    }
    0
}

fn sys_setrlimit(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let table = unsafe { fd_table() };
    if table.is_null() {
        return ENOMEM as i64;
    }
    if r.rdi != RLIMIT_NOFILE {
        return if r.rdi == 3 { 0 } else { EINVAL as i64 };
    }
    let (soft, hard) = match unsafe { read_rlimit(pml4, r.rsi) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    match unsafe { set_nofile_limit(table, soft, hard) } {
        Ok(()) => 0,
        Err(e) => e as i64,
    }
}

fn sys_arch_prctl(r: &LinuxRegs) -> i64 {
    // ARCH_SET_FS = 0x1002, ARCH_GET_FS = 0x1003.
    const ARCH_SET_FS: u64 = 0x1002;
    const ARCH_GET_FS: u64 = 0x1003;
    const USER_LIMIT: u64 = 0x0000_8000_0000_0000;
    unsafe {
        match r.rdi {
            ARCH_SET_FS => {
                if r.rsi >= USER_LIMIT {
                    return EINVAL as i64;
                }
                let t = sched::current();
                (*t).fs_base = r.rsi;
                cpu::wrmsr(MSR_FS_BASE, r.rsi);
                0
            }
            ARCH_GET_FS => {
                let fs = (*sched::current()).fs_base;
                let pml4 = (*sched::current()).pml4;
                if write_user(pml4, r.rsi, &fs.to_le_bytes()).is_err() {
                    return EFAULT as i64;
                }
                0
            }
            _ => EINVAL as i64,
        }
    }
}

// ---------------------------------------------------------------------------
// Threads: clone / exit / gettid / set_tid_address
// ---------------------------------------------------------------------------

const CLONE_VM: u64 = 0x0000_0100;
const CLONE_FS: u64 = 0x0000_0200;
const CLONE_FILES: u64 = 0x0000_0400;
const CLONE_SIGHAND: u64 = 0x0000_0800;
const CLONE_THREAD: u64 = 0x0001_0000;
const CLONE_SYSVSEM: u64 = 0x0004_0000;
const CLONE_SETTLS: u64 = 0x0008_0000;
const CLONE_PARENT_SETTID: u64 = 0x0010_0000;
const CLONE_CHILD_CLEARTID: u64 = 0x0020_0000;
const CLONE_CHILD_SETTID: u64 = 0x0100_0000;

const USER_SPACE_LIMIT: u64 = 0x0000_8000_0000_0000;

/// clone(2) for a glibc pthread: the child shares the parent PML4 and fd
/// table, gets its own kernel stack, task slot, TID and FS base, and returns
/// 0 from the syscall.  The parent receives the new TID.
fn sys_clone(r: &LinuxRegs) -> i64 {
    let flags = r.rdi;
    let child_stack = r.rsi;
    let parent_tid = r.rdx;
    let child_tid = r.r10;
    let tls = r.r8;

    // The low byte carries the exit signal; only thread creation (no signal)
    // is implemented here.
    let sig = flags & 0xff;
    let f = flags & !0xff;
    // glibc always passes CLONE_SYSVSEM; System V semaphores are absent, so
    // accept and ignore it like an empty semaphore set.
    const SUPPORTED: u64 = CLONE_VM
        | CLONE_FS
        | CLONE_FILES
        | CLONE_SIGHAND
        | CLONE_THREAD
        | CLONE_SYSVSEM
        | CLONE_SETTLS
        | CLONE_PARENT_SETTID
        | CLONE_CHILD_SETTID
        | CLONE_CHILD_CLEARTID;
    if sig != 0 || f & !SUPPORTED != 0 {
        return EINVAL as i64;
    }
    // Only thread creation is supported: fork-like clone without CLONE_VM
    // would need an address-space copy.
    if f & CLONE_VM == 0
        || f & CLONE_THREAD == 0
        || f & CLONE_SIGHAND == 0
        || f & CLONE_FILES == 0
    {
        return EINVAL as i64;
    }
    if child_stack < 0x1_0000 || child_stack > STACK_TOP {
        return EINVAL as i64;
    }
    if f & CLONE_SETTLS != 0 && tls >= USER_SPACE_LIMIT {
        return EINVAL as i64;
    }

    unsafe {
        let cur = sched::current();
        if cur.is_null() {
            return EINVAL as i64;
        }
        let pml4 = (*cur).pml4;
        if pml4 == 0 {
            return EINVAL as i64;
        }
        let group = group_task();
        let tgid = (*cur).tgid;
        let parent = (*cur).parent;
        let user_rip = r.user_rip;
        let new_tid = sched::alloc_tid();
        let tid_bytes = new_tid.to_le_bytes();

        // parent_tid/child_tid are visible in the shared address space, so
        // publish the TID before the child can run.
        if f & CLONE_PARENT_SETTID != 0 && parent_tid != 0 {
            if write_user(pml4, parent_tid, &tid_bytes).is_err() {
                return EFAULT as i64;
            }
        }
        if f & CLONE_CHILD_SETTID != 0 && child_tid != 0 {
            if write_user(pml4, child_tid, &tid_bytes).is_err() {
                return EFAULT as i64;
            }
        }
        let clear_tid = if f & CLONE_CHILD_CLEARTID != 0 {
            child_tid
        } else {
            0
        };
        let child_fs = if f & CLONE_SETTLS != 0 {
            tls
        } else {
            (*cur).fs_base
        };

        let Some(pid) = sched::create_user(
            "linux-thread",
            pml4,
            user_rip,
            child_stack,
            (*group).brk,
            10,
            20,
            parent,
            0,
            0,
        ) else {
            return ENOMEM as i64;
        };
        sched::set_abi(pid, ABI_LINUX);
        sched::set_linux_ids(pid, tgid, new_tid);
        sched::set_thread_flags(pid, true, true);
        sched::set_fs_base(pid, child_fs);
        sched::set_clear_tid(pid, clear_tid);
        if let Some(child) = sched::task_mut(pid) {
            // CLONE_FILES: both tasks hold a reference on the same descriptor
            // table.  The table outlives whichever thread exits first.
            if !sched::share_fd_table(cur, child) {
                sched::kill(pid, ENOMEM);
                return ENOMEM as i64;
            }
            (*child).brk_start = (*group).brk_start;
            (*child).mmap_next = (*group).mmap_next;
            // A clone child inherits the caller's FPU state.
            (*child).fpu = (*cur).fpu;
        }
        if !address_space_acquire(pml4) {
            sched::kill(pid, ENOMEM);
            return ENOMEM as i64;
        }
        new_tid as i64
    }
}

fn sys_set_tid_address(r: &LinuxRegs) -> i64 {
    unsafe {
        let t = sched::current();
        (*t).clear_tid = r.rdi;
    }
    sched::current_tid() as i64
}

/// Write 0 to clear_child_tid and futex-wake the joiners before the thread
/// becomes a zombie.  `exit_group` also kills every sibling.
unsafe fn exit_current(code: i32, group: bool) -> ! {
    let t = sched::current();
    let pml4 = (*t).pml4;
    let ctid = (*t).clear_tid;
    if ctid != 0 && pml4 != 0 {
        (*t).clear_tid = 0;
        let zero = 0u32.to_le_bytes();
        if write_user(pml4, ctid, &zero).is_ok() {
            futex_wake_addr(pml4, ctid, i32::MAX, u32::MAX);
        }
    }
    if group {
        sched::kill_group((*t).tgid, code);
    }
    sched::task_exit(code)
}

fn sys_exit_thread(r: &LinuxRegs) -> ! {
    unsafe { exit_current(r.rdi as i32, false) }
}

fn sys_exit_group(r: &LinuxRegs) -> ! {
    unsafe { exit_current(r.rdi as i32, true) }
}

// ---------------------------------------------------------------------------
// futex(2): bounded wait/wake queue keyed by (PML4, user address)
// ---------------------------------------------------------------------------

const FUTEX_WAIT: u32 = 0;
const FUTEX_WAKE: u32 = 1;
const FUTEX_REQUEUE: u32 = 2;
const FUTEX_CMP_REQUEUE: u32 = 3;
const FUTEX_WAIT_BITSET: u32 = 9;
const FUTEX_WAKE_BITSET: u32 = 10;
const FUTEX_CMD_MASK: u32 = 0x7f;
const FUTEX_MAX_WAITERS: usize = 64;

#[derive(Clone, Copy)]
struct FutexWaiter {
    used: bool,
    addr: u64,
    pml4: u64,
    slot: u32,
    bitset: u32,
}

static mut FUTEX_WAITERS: [FutexWaiter; FUTEX_MAX_WAITERS] = [FutexWaiter {
    used: false,
    addr: 0,
    pml4: 0,
    slot: 0,
    bitset: 0,
}; FUTEX_MAX_WAITERS];

/// Set by a waker so the resumed waiter can distinguish a real wake from its
/// own timeout.
static mut FUTEX_WOKEN: [bool; sched::MAX_TASKS] = [false; sched::MAX_TASKS];

unsafe fn read_user_u32(pml4: u64, va: u64) -> Result<u32, i32> {
    if va & 3 != 0 {
        return Err(EINVAL);
    }
    let mut b = [0u8; 4];
    copy_from_user(pml4, va, &mut b)?;
    Ok(u32::from_le_bytes(b))
}

/// Parse a `struct timespec` timeout.  Relative for FUTEX_WAIT, absolute for
/// FUTEX_WAIT_BITSET (the kernel has no separate CLOCK_REALTIME, both use the
/// monotonic tick clock).
unsafe fn read_futex_timeout(pml4: u64, ptr: u64, absolute: bool) -> Result<Option<u64>, i32> {
    if ptr == 0 {
        return Ok(None);
    }
    let mut b = [0u8; 16];
    copy_from_user(pml4, ptr, &mut b)?;
    let sec = i64::from_le_bytes(b[0..8].try_into().unwrap());
    let nsec = i64::from_le_bytes(b[8..16].try_into().unwrap());
    if sec < 0 || nsec < 0 || nsec >= 1_000_000_000 {
        return Err(EINVAL);
    }
    let ms = (sec as u64)
        .saturating_mul(1000)
        .saturating_add((nsec as u64) / 1_000_000);
    if absolute {
        Ok(Some(ms))
    } else {
        Ok(Some(crate::pit::ticks().saturating_add(ms)))
    }
}

fn futex_wait(
    pml4: u64,
    addr: u64,
    expected: u32,
    bitset: u32,
    deadline: Option<u64>,
) -> i64 {
    unsafe {
        if addr & 3 != 0 {
            return EINVAL as i64;
        }
        let val = match read_user_u32(pml4, addr) {
            Ok(v) => v,
            Err(e) => return e as i64,
        };
        if val != expected {
            return EAGAIN as i64;
        }
        if let Some(d) = deadline {
            if d <= crate::pit::ticks() {
                return ETIMEDOUT as i64;
            }
        }
        let slot = sched::current_pid() as usize;
        let mut idx = None;
        for i in 0..FUTEX_MAX_WAITERS {
            if !FUTEX_WAITERS[i].used {
                idx = Some(i);
                break;
            }
        }
        let Some(i) = idx else {
            // Bounded queue: no room.  EAGAIN makes callers retry/fall back,
            // it must never be reported as a successful wake.
            return EAGAIN as i64;
        };
        FUTEX_WAITERS[i] = FutexWaiter {
            used: true,
            addr,
            pml4,
            slot: slot as u32,
            bitset,
        };
        FUTEX_WOKEN[slot] = false;

        let t = sched::current();
        (*t).wake_tick = deadline.unwrap_or(u64::MAX);
        (*t).state = sched::TASK_SLEEPING;
        sched::schedule();

        if FUTEX_WOKEN[slot] {
            FUTEX_WOKEN[slot] = false;
            // The waker already released slot `i`; it may have been recycled
            // by another waiter, so never touch it by index here.
            return 0;
        }
        // Ticks woke us: remove our own entry only.  Index `i` may have been
        // reused after a wake/timeout while we were not running.
        for w in FUTEX_WAITERS.iter_mut() {
            if w.used && w.slot == slot as u32 && w.addr == addr && w.pml4 == pml4 {
                w.used = false;
                break;
            }
        }
        ETIMEDOUT as i64
    }
}

unsafe fn futex_wake_addr(pml4: u64, addr: u64, nr_wake: i32, bitset: u32) -> i64 {
    if nr_wake <= 0 {
        return 0;
    }
    let mut n = 0i32;
    for i in 0..FUTEX_MAX_WAITERS {
        let w = FUTEX_WAITERS[i];
        if !w.used || w.addr != addr || w.pml4 != pml4 || w.bitset & bitset == 0 {
            continue;
        }
        FUTEX_WAITERS[i].used = false;
        if (w.slot as usize) < sched::MAX_TASKS {
            FUTEX_WOKEN[w.slot as usize] = true;
        }
        sched::wake_task(w.slot);
        n += 1;
        if n >= nr_wake {
            break;
        }
    }
    n as i64
}

/// Drop any waiter owned by a task that is being killed/reaped.  A task has
/// at most one live entry, but scan anyway so index reuse cannot alias.
pub unsafe fn futex_forget_task(slot: u32) {
    for w in FUTEX_WAITERS.iter_mut() {
        if w.used && w.slot == slot {
            w.used = false;
        }
    }
    if (slot as usize) < sched::MAX_TASKS {
        FUTEX_WOKEN[slot as usize] = false;
    }
}

/// Move up to `nr_requeue` waiters to `addr2`; return how many were woken.
unsafe fn futex_requeue(
    pml4: u64,
    addr: u64,
    nr_wake: i32,
    nr_requeue: i32,
    addr2: u64,
) -> i64 {
    let mut woken = 0i32;
    let mut moved = 0i32;
    for i in 0..FUTEX_MAX_WAITERS {
        let w = FUTEX_WAITERS[i];
        if !w.used || w.addr != addr || w.pml4 != pml4 {
            continue;
        }
        if woken < nr_wake {
            FUTEX_WAITERS[i].used = false;
            if (w.slot as usize) < sched::MAX_TASKS {
                FUTEX_WOKEN[w.slot as usize] = true;
            }
            sched::wake_task(w.slot);
            woken += 1;
        } else if moved < nr_requeue {
            FUTEX_WAITERS[i].addr = addr2;
            moved += 1;
        } else {
            break;
        }
    }
    woken as i64
}

fn sys_futex(r: &LinuxRegs) -> i64 {
    unsafe {
        let pml4 = (*sched::current()).pml4;
        let addr = r.rdi;
        let op = r.rsi as u32;
        let cmd = op & FUTEX_CMD_MASK;
        // FUTEX_PRIVATE_FLAG (0x80) and FUTEX_CLOCK_REALTIME (0x100) are
        // accepted and ignored: there is one address space and one clock.
        match cmd {
            FUTEX_WAIT => {
                let deadline = match read_futex_timeout(pml4, r.r10, false) {
                    Ok(d) => d,
                    Err(e) => return e as i64,
                };
                futex_wait(pml4, addr, r.rdx as u32, u32::MAX, deadline)
            }
            FUTEX_WAKE => futex_wake_addr(pml4, addr, r.rdx as i32, u32::MAX),
            FUTEX_WAIT_BITSET => {
                let bitset = r.r9 as u32;
                if bitset == 0 {
                    return EINVAL as i64;
                }
                let deadline = match read_futex_timeout(pml4, r.r10, true) {
                    Ok(d) => d,
                    Err(e) => return e as i64,
                };
                futex_wait(pml4, addr, r.rdx as u32, bitset, deadline)
            }
            FUTEX_WAKE_BITSET => {
                let bitset = r.r9 as u32;
                if bitset == 0 {
                    return EINVAL as i64;
                }
                futex_wake_addr(pml4, addr, r.rdx as i32, bitset)
            }
            FUTEX_REQUEUE => futex_requeue(pml4, addr, r.rdx as i32, r.r10 as i32, r.r8),
            FUTEX_CMP_REQUEUE => {
                let val = match read_user_u32(pml4, addr) {
                    Ok(v) => v,
                    Err(e) => return e as i64,
                };
                if val != r.r9 as u32 {
                    return EAGAIN as i64;
                }
                futex_requeue(pml4, addr, r.rdx as i32, r.r10 as i32, r.r8)
            }
            _ => ENOSYS as i64,
        }
    }
}

#[no_mangle]
pub extern "C" fn linux_syscall_dispatch(r: *mut LinuxRegs) -> u64 {
    // ABI gate: native tasks may not reach the Linux table, even though
    // EFER.SCE/LSTAR are global and the instruction itself is available.
    unsafe {
        let t = sched::current();
        if t.is_null() || (*t).abi != ABI_LINUX {
            return (-ENOSYS as i64) as u64;
        }
    }
    let regs = unsafe { &mut *r };
    let ret: i64 = match regs.nr {
        0 => sys_read(regs),
        1 => sys_write(regs),
        2 => sys_open(regs),
        3 => sys_close(regs),
        4 | 6 => sys_stat_path(regs),
        5 => sys_fstat(regs),
        7 => sys_poll(regs),
        8 => sys_lseek(regs),
        11 => 0,
        13 | 14 => 0,
        16 => sys_ioctl(regs),
        17 => sys_pread64(regs),
        20 => sys_writev(regs),
        21 => sys_access(regs),
        32 => sys_dup(regs),
        33 => sys_dup2(regs),
        72 => sys_fcntl(regs),
        97 => sys_getrlimit(regs),
        160 => sys_setrlimit(regs),
        436 => sys_close_range(regs),
        292 => sys_dup3(regs),
        24 => {
            sched::yield_now();
            0
        }
        28 => 0,
        56 => sys_clone(regs),
        79 => sys_getcwd(regs),
        96 => sys_gettimeofday(regs),
        9 => sys_mmap(regs),
        10 => 0, // mprotect: RELRO enforcement is a later hardening step
        12 => sys_brk(regs),
        39 => sched::current_tgid() as i64, // getpid
        63 => sys_uname(regs),
        89 => -2, // readlink: /proc/self/exe is not provided
        102 | 104 | 107 | 108 => 0, // getuid/getgid/geteuid/getegid
        110 => unsafe { (*sched::current()).parent as i64 }, // getppid
        186 => sched::current_tid() as i64, // gettid
        202 => sys_futex(regs),
        204 => sys_getaffinity(regs),
        218 => sys_set_tid_address(regs),
        228 => sys_clock_gettime(regs),
        273 => 0, // set_robust_list
        257 => sys_openat(regs),
        262 => sys_fstatat(regs),
        267 => -2, // readlinkat
        302 => sys_prlimit64(regs),
        318 => sys_getrandom(regs),
        60 => sys_exit_thread(regs),
        231 => sys_exit_group(regs),
        158 => sys_arch_prctl(regs),
        _ => ENOSYS as i64,
    };
    ret as u64
}

/// Embedded first proof: a real static Linux ET_EXEC linked at 0x400000.
pub fn fixture() -> &'static [u8] {
    include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../compat/artifacts/linux-hello"
    ))
}

pub fn _unused() {
    let _ = Ordering::Relaxed;
    let _ = ENOENT;
}
