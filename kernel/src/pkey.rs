//! x86-64 Memory Protection Keys (PKU) for the Linux ABI.
//!
//! The architectural pieces are:
//!
//! * CPUID.(EAX=7,ECX=0):ECX[3] (`PKU`) and CR4.PKE (bit 22),
//! * four protection-key bits in every leaf PTE (bits 59..62),
//! * the per-thread PKRU register (RDPKRU/WRPKRU), whose two bits per key
//!   disable data accesses (AD) and writes (WD).
//!
//! FerrumOS enables PKU only when the CPU reports it.  The per-key allocation
//! bitmap is per address space (`VmaSpace::pkeys` in `linux.rs`), because Linux
//! keys are `mm` state: threads share them, `fork` inherits them and `exec`
//! starts with none.  The rights themselves are per thread, copied by `fork`,
//! reset to the Linux init value by `exec` and saved/restored on every context
//! switch with RDPKRU/WRPKRU.
//!
//! Linux's non-default keys start access-disabled (`init_pkru_value`), which is
//! why a task must call `pkey_alloc()` before touching a key-tagged page.  Key
//! 0 is never allocated and stays enabled, so ordinary memory (and the kernel's
//! own mappings, which carry key 0) keep working.
//!
//! Not modelled: XSAVE-managed PKRU state (we keep our own shadow register),
//! execute-only pkeys and `init_pkru` sysfs tuning.  The hardware still ignores
//! pkey rights for instruction fetches, exactly as the x86 architecture does.

use crate::cpu;
use crate::sched;
use core::sync::atomic::{AtomicBool, Ordering};

/// `PKRU_AD` / `PKRU_WD` for one key slot.
pub const PKRU_AD: u32 = 1;
pub const PKRU_WD: u32 = 2;

/// The Linux exec-time PKRU: keys 1..15 deny access, key 0 allows it.
/// (`arch/x86/mm/pkeys.c: init_pkru_value`.)
pub const INIT_PKRU: u32 = 0x5555_5554;

/// Keys 0..15 exist; key 0 is the reserved default key.
pub const NR_KEYS: u8 = 16;
pub const MAX_PKEY: u8 = NR_KEYS - 1;

/// Set after CR4.PKE is enabled on the boot CPU.  `wrpkru`/`rdpkru` are #UD
/// when PKE is clear, so every caller checks this first.
static PKE_ENABLED: AtomicBool = AtomicBool::new(false);

/// True when the CPU advertises PKU and this kernel has enabled CR4.PKE.
pub fn enabled() -> bool {
    PKE_ENABLED.load(Ordering::Relaxed)
}

/// Enable CR4.PKE on the current CPU if CPUID advertises PKU and install the
/// Linux initial rights.  Safe to call on every CPU; the CR4 write happens
/// once per CPU.
pub fn init_cpu() {
    let f = cpu::features();
    if !f.pku {
        return;
    }
    unsafe {
        let mut cr4 = cpu::read_cr4();
        if cr4 & (1 << 22) == 0 {
            cr4 |= 1 << 22; // CR4.PKE
            cpu::write_cr4(cr4);
        }
        // CPUID.7.0:ECX.PKU is the architectural promise that RDPKRU/WRPKRU
        // and the PTE key bits work.  QEMU's TCG exposes `pku` on `-cpu max`
        // and implements the instructions; the OSPKE CPUID bit is not
        // required here because its value is only specified to change after
        // the OS enables PKE.
        write_pkru(INIT_PKRU);
    }
    PKE_ENABLED.store(true, Ordering::SeqCst);
}

/// Read the live PKRU.  Returns 0 when PKE is disabled.
#[inline]
pub fn read_pkru() -> u32 {
    if !enabled() {
        return 0;
    }
    unsafe { read_pkru_raw() }
}

unsafe fn read_pkru_raw() -> u32 {
    let v: u32;
    core::arch::asm!(
        "rdpkru",
        in("ecx") 0u32,
        out("eax") v,
        out("edx") _,
        options(nomem, nostack, preserves_flags)
    );
    v
}

unsafe fn write_pkru_raw(v: u32) {
    core::arch::asm!(
        "wrpkru",
        in("eax") v,
        in("ecx") 0u32,
        in("edx") 0u32,
        options(nomem, nostack, preserves_flags)
    );
}

/// Program PKRU when the CPU has PKE; a no-op otherwise.
#[inline]
pub fn write_pkru(v: u32) {
    if enabled() {
        unsafe { write_pkru_raw(v) }
    }
}

/// Copy the live register into `task.pkru`.  Called before a context switch
/// and before `fork` inherits the caller's rights.
pub unsafe fn capture(task: *mut sched::Task) {
    if task.is_null() || !enabled() {
        return;
    }
    (*task).pkru = read_pkru_raw();
}

/// Save `prev`'s live PKRU and install `next`'s.  Runs with interrupts off in
/// the scheduler; PKRU is thread state, so kernel tasks get the init value and
/// user changes made through WRPKRU are preserved across a switch.
pub unsafe fn switch_to(prev: *mut sched::Task, next: *mut sched::Task) {
    if !enabled() || prev.is_null() || next.is_null() {
        return;
    }
    (*prev).pkru = read_pkru_raw();
    let want = (*next).pkru;
    if (*prev).pkru != want {
        write_pkru_raw(want);
    }
}

/// `fork`/`clone`: inherit the calling thread's live rights.
pub unsafe fn inherit(dst: *mut sched::Task, src: *mut sched::Task) {
    if dst.is_null() || src.is_null() {
        return;
    }
    if enabled() {
        (*src).pkru = read_pkru_raw();
        (*dst).pkru = (*src).pkru;
    } else {
        (*dst).pkru = INIT_PKRU;
    }
}

/// `execve`: a new image starts with Linux's init value and no allocations.
pub unsafe fn reset_exec(task: *mut sched::Task) {
    if task.is_null() {
        return;
    }
    (*task).pkru = INIT_PKRU;
    if enabled() {
        write_pkru_raw(INIT_PKRU);
    }
}

/// Mask of the two PKRU bits belonging to `key`.
#[inline]
pub fn key_mask(key: u8) -> u32 {
    (PKRU_AD | PKRU_WD) << ((key as u32 & 15) * 2)
}

/// Set one key's rights in the live PKRU and record them on the task.
/// `rights` is the Linux `PKEY_DISABLE_*` pair (bit 0 = access disable).
pub unsafe fn set_key_rights(task: *mut sched::Task, key: u8, rights: u32) {
    let mut v = if enabled() { read_pkru_raw() } else { INIT_PKRU };
    let mask = key_mask(key);
    v = (v & !mask) | ((rights & (PKRU_AD | PKRU_WD)) << ((key as u32 & 15) * 2));
    if !task.is_null() {
        (*task).pkru = v;
    }
    if enabled() {
        write_pkru_raw(v);
    }
}

/// Rights of `key` in the live register (Linux `PKEY_DISABLE_*` bits).
pub fn key_rights(key: u8) -> u32 {
    (read_pkru() & key_mask(key)) >> ((key as u32 & 15) * 2)
}
