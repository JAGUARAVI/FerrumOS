//! User address spaces, argv construction, and ELF program spawning.

use crate::elf;
use crate::pmm;
use crate::sched;
use crate::vfs;
use crate::vmm;
use core::ptr;
use core::sync::atomic::{AtomicU64, Ordering};

/// Physical address of the current task's vDSO page, maintained by
/// `vdso_refresh` (the context-switch path) so `SYS_CLOCK_GETTIME` does not
/// repeat a page-table walk.  Zero for kernel/Linux tasks and before the
/// first refresh.  Native ring-3 tasks are BSP-pinned, but the value is
/// atomic because the refresh runs from the scheduler path.
static CURRENT_VDSO_PA: AtomicU64 = AtomicU64::new(0);

pub const USER_BASE: u64 = 0x0000_0100_0000_0000; // 1 TiB, PML4 index 2
pub const USER_LIMIT: u64 = USER_BASE + 64 * 1024 * 1024;
pub const USER_STACK_TOP: u64 = USER_BASE + 0x01E0_0000; // 30 MiB
pub const USER_STACK_SIZE: u64 = 0x20_0000; // 2 MiB (Boa parser/VM recursion)
pub const USER_HEAP_LIMIT: u64 = USER_STACK_TOP - USER_STACK_SIZE - 0x1000;
pub const USER_MMAP_BASE: u64 = USER_BASE + 0x01FF_F000; // 32 MiB - 4 KiB (32 MiB window up to vDSO)
pub const USER_MMAP_LIMIT: u64 = USER_VDSO_BASE; // reserve the vDSO page
pub const USER_FB_BASE: u64 = 0x0000_0200_0000_0000; // 2 TiB, PML4 index 4

/// Native `SYS_EXEC`/`SYS_SPAWN_LINUX` request limits.  These are also the
/// limits of the Linux `execve` string-vector reader, so a request can never
/// make the kernel allocate more than 64 * 4096 bytes of argument data.
pub const EXEC_MAX_STRINGS: usize = 64;
pub const EXEC_MAX_STRING_LEN: usize = 4096;

/// Read-only native vDSO page, mapped at `USER_BASE + 64 MiB - 4 KiB` in
/// every native task.  The stack ends at 30 MiB and mmap grows from 32 MiB up
/// to (but not including) this page, so neither `brk` nor `mmap` can return
/// it.  The `syscall`/`int 0x80` fast wrappers in `user/userlib.rs`
/// read pid/ppid/uptime from here without trapping.
pub const USER_VDSO_BASE: u64 = USER_BASE + 0x03FF_F000;
pub const VDSO_MAGIC_VERSION: u64 = 0x0000_0003_4653_5246; // "FRSF", version 3

/// Longest ring-3 extrapolation from one anchor.  A native task is normally
/// refreshed by the timer/scheduler every few milliseconds; this cap only
/// matters when the guest is starved by the host (TCG) and keeps a stale
/// anchor from producing an unbounded forward jump.
pub const VDSO_EXTRAP_MAX_NS: u64 = 20_000_000;
/// Maximum distance the published monotonic anchor may lead the PIT clock.
/// The anchor is advanced by TSC deltas (so it keeps real time across a TCG
/// host preemption where PIT ticks are lost) but is clamped to this bound so
/// a native clock can never diverge arbitrarily from the kernel's own PIT
/// time base.
pub const VDSO_LEAD_MAX_NS: u64 = 100_000_000;
/// Bounded rate correction against the PIT reference: +/-5 %.
const VDSO_SLEW_LIMIT_PPM: i64 = 50_000;
/// Maximum correction change per refresh: 0.1 %.  A rate change therefore
/// moves the clock by at most 0.1 % of one scheduling quantum (~10 us on a
/// 10 ms quantum), which keeps `CLOCK_MONOTONIC` effectively non-decreasing.
const VDSO_SLEW_STEP_PPM: i64 = 1_000;

/// Layout shared with `user/userlib.rs` (`NativeVdso`).  Keep the two
/// definitions and `docs/SYSCALL_ABI.md` in sync.
///
/// Version 3 keeps every version-2 field at its old offset and adds a
/// TSC-extrapolated clock: the kernel publishes a PIT/RTC-anchored pair
/// (`mono_ns_at_update`, `real_ns_at_update`) together with the TSC sample
/// they were taken at, a Q32 nanoseconds-per-TSC-tick multiplier, a bounded
/// slew multiplier and an extrapolation cap.  Ring 3 (and the native
/// `SYS_CLOCK_GETTIME`) compute `anchor + min(dt_tsc * rate * slew, cap)`,
/// so the clock has sub-millisecond resolution without a trap while the
/// anchor is re-derived from the PIT/RTC at every context switch.
///
/// `seq` is a seqlock: the writer stores an odd value before updating and an
/// even value afterwards.  Readers retry when the value changes or is odd,
/// so a context switch cannot produce a torn timestamp pair.
#[repr(C)]
pub struct Vdso {
    pub magic_version: u64,
    pub pid: u32,
    pub ppid: u32,
    pub uid: u32,
    pub gid: u32,
    pub uptime_ms: u64,
    pub ticks: u64,
    pub tsc_hz: u64,
    pub tsc_at_update: u64,
    pub mono_ns_at_update: u64,
    pub real_ns_at_update: u64,
    /// Raw PIT nanoseconds at the last refresh (drift reference/diagnostic).
    pub pit_ns_at_update: u64,
    /// Q32 nanoseconds per TSC tick (`(1e9 << 32) / tsc_hz`).
    pub ns_per_tsc_q32: u64,
    /// Q32 slew multiplier (`((1e6 + slew_ppm) << 32) / 1e6`).
    pub slew_q32: u64,
    /// Signed rate correction in ppm (diagnostic; `slew_q32` is authoritative).
    pub slew_ppm: i64,
    pub extrap_max_ns: u64,
    pub lead_max_ns: u64,
    /// Seqlock counter: odd while a refresh is in progress.
    pub seq: u64,
    pub _reserved: [u64; 4],
}

#[inline(always)]
fn mul_q32(value: u64, q32: u64) -> u64 {
    ((value as u128 * q32 as u128) >> 32) as u64
}

fn ns_per_tsc_q32(hz: u64) -> u64 {
    if hz < 1_000 {
        return 0;
    }
    ((1_000_000_000u128 << 32) / hz as u128) as u64
}

fn slew_q32(ppm: i64) -> u64 {
    ((((1_000_000 + ppm) as u128) << 32) / 1_000_000) as u64
}

unsafe fn vdso_fill(pa: u64, pid: u32, ppid: u32, uid: u32, gid: u32) {
    // `pa` is a physical page reached through the kernel identity map, so it
    // is writable even though the user PTE is read-only (CR0.WP applies to
    // the PTE actually used, and the user mapping is a different one).
    let v = pa as *mut Vdso;
    let tsc = crate::cpu::read_tsc();
    let pit_ns = crate::pit::uptime_ms().saturating_mul(1_000_000);
    let real_ns = crate::rtc::unix_ms().saturating_mul(1_000_000);
    let hz = crate::pit::tsc_hz();
    let q32 = ns_per_tsc_q32(hz);

    let prev_seq = ptr::read_volatile(ptr::addr_of!((*v).seq));
    let initialized = ptr::read_volatile(ptr::addr_of!((*v).magic_version)) == VDSO_MAGIC_VERSION;
    let mut slew_ppm = 0i64;
    let mut mono_ns = pit_ns;
    if initialized {
        let prev_tsc = ptr::read_volatile(ptr::addr_of!((*v).tsc_at_update));
        let prev_mono = ptr::read_volatile(ptr::addr_of!((*v).mono_ns_at_update));
        let prev_pit = ptr::read_volatile(ptr::addr_of!((*v).pit_ns_at_update));
        let prev_slew = ptr::read_volatile(ptr::addr_of!((*v).slew_ppm));
        let dt_ticks = tsc.wrapping_sub(prev_tsc);
        let dt_ns = mul_q32(dt_ticks, q32);
        if dt_ns >= 250_000 {
            // One PIT millisecond is the quantisation floor; sample only
            // when the interval is long enough for the ratio to mean
            // something.  The correction is clamped and slewed so a single
            // preempted refresh cannot jump the clock.
            let pit_dt = pit_ns.saturating_sub(prev_pit);
            let err = pit_dt as i64 - dt_ns as i64;
            let inst = (err.saturating_mul(1_000_000) / dt_ns as i64)
                .clamp(-VDSO_SLEW_LIMIT_PPM, VDSO_SLEW_LIMIT_PPM);
            slew_ppm = (prev_slew
                + (inst - prev_slew).clamp(-VDSO_SLEW_STEP_PPM, VDSO_SLEW_STEP_PPM))
                .clamp(-VDSO_SLEW_LIMIT_PPM, VDSO_SLEW_LIMIT_PPM);
        } else {
            slew_ppm = prev_slew;
        }
        let advance = mul_q32(dt_ns, slew_q32(slew_ppm));
        let cont = prev_mono.saturating_add(advance);
        // Never regress, never lag the PIT clock, and bound how far the
        // anchor may lead it after a TCG host pause.
        let cap = pit_ns.saturating_add(VDSO_LEAD_MAX_NS);
        mono_ns = if cont < prev_mono {
            prev_mono
        } else if cont > cap && cap >= prev_mono {
            cap
        } else {
            cont
        };
        if mono_ns < pit_ns {
            mono_ns = pit_ns;
        }
    }

    // Seqlock: odd while fields are in flight.  x86 stores are ordered; the
    // fences keep the compiler from moving loads/stores across the markers.
    ptr::write_volatile(ptr::addr_of_mut!((*v).seq), prev_seq.wrapping_add(1));
    core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
    ptr::write_volatile(ptr::addr_of_mut!((*v).pid), pid);
    ptr::write_volatile(ptr::addr_of_mut!((*v).ppid), ppid);
    ptr::write_volatile(ptr::addr_of_mut!((*v).uid), uid);
    ptr::write_volatile(ptr::addr_of_mut!((*v).gid), gid);
    ptr::write_volatile(ptr::addr_of_mut!((*v).uptime_ms), pit_ns / 1_000_000);
    ptr::write_volatile(ptr::addr_of_mut!((*v).ticks), crate::pit::ticks());
    ptr::write_volatile(ptr::addr_of_mut!((*v).tsc_hz), hz);
    ptr::write_volatile(ptr::addr_of_mut!((*v).tsc_at_update), tsc);
    ptr::write_volatile(ptr::addr_of_mut!((*v).mono_ns_at_update), mono_ns);
    ptr::write_volatile(ptr::addr_of_mut!((*v).real_ns_at_update), real_ns);
    ptr::write_volatile(ptr::addr_of_mut!((*v).pit_ns_at_update), pit_ns);
    ptr::write_volatile(ptr::addr_of_mut!((*v).ns_per_tsc_q32), q32);
    ptr::write_volatile(ptr::addr_of_mut!((*v).slew_q32), slew_q32(slew_ppm));
    ptr::write_volatile(ptr::addr_of_mut!((*v).slew_ppm), slew_ppm);
    ptr::write_volatile(ptr::addr_of_mut!((*v).extrap_max_ns), VDSO_EXTRAP_MAX_NS);
    ptr::write_volatile(ptr::addr_of_mut!((*v).lead_max_ns), VDSO_LEAD_MAX_NS);
    if !initialized {
        for r in (*v)._reserved.iter_mut() {
            ptr::write_volatile(r, 0);
        }
    }
    core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
    ptr::write_volatile(ptr::addr_of_mut!((*v).seq), prev_seq.wrapping_add(2));
    // Publish the magic last: a page observed with magic 0 (spawn racing the
    // first context switch) makes userland fall back to the trap syscall.
    ptr::write_volatile(ptr::addr_of_mut!((*v).magic_version), VDSO_MAGIC_VERSION);
}

/// Extrapolate a v3 clock in kernel context.  Used by native
/// `SYS_CLOCK_GETTIME` so the trap path and the ring-3 path share one time
/// base (the probe compares them).  Returns `None` for a task without a v3
/// page, letting the caller fall back to the raw PIT/RTC value.
pub unsafe fn vdso_clock_ns(clockid: u64) -> Option<u64> {
    let t = sched::current();
    if t.is_null() || (*t).user == 0 || (*t).abi != 0 {
        return None;
    }
    let cached = CURRENT_VDSO_PA.load(Ordering::Relaxed);
    let pa = if cached != 0 {
        cached
    } else {
        vmm::translate((*t).pml4, USER_VDSO_BASE)? & !0xfff
    };
    let v = pa as *const Vdso;
    if ptr::read_volatile(ptr::addr_of!((*v).magic_version)) != VDSO_MAGIC_VERSION {
        return None;
    }
    let mut fallback = None;
    for _ in 0..4 {
        let s1 = ptr::read_volatile(ptr::addr_of!((*v).seq));
        if s1 & 1 != 0 {
            continue;
        }
        let anchor = match clockid {
            0 => ptr::read_volatile(ptr::addr_of!((*v).real_ns_at_update)),
            1 => ptr::read_volatile(ptr::addr_of!((*v).mono_ns_at_update)),
            _ => return None,
        };
        let tsc0 = ptr::read_volatile(ptr::addr_of!((*v).tsc_at_update));
        let rate = ptr::read_volatile(ptr::addr_of!((*v).ns_per_tsc_q32));
        let slew = ptr::read_volatile(ptr::addr_of!((*v).slew_q32));
        let cap = ptr::read_volatile(ptr::addr_of!((*v).extrap_max_ns));
        let s2 = ptr::read_volatile(ptr::addr_of!((*v).seq));
        if s1 != s2 {
            continue;
        }
        fallback = Some(anchor);
        let dt = crate::cpu::read_tsc().wrapping_sub(tsc0);
        let ns = mul_q32(mul_q32(dt, rate), slew).min(cap);
        return Some(anchor.saturating_add(ns));
    }
    fallback
}

/// Refresh the current native task's vDSO fields.  Called from the context
/// switch path (`linux::set_kernel_stack`, after `sched::CURRENT` is
/// updated); no-op for kernel and Linux tasks.
///
/// The physical page is resolved from the task's own page tables on every
/// refresh instead of caching it in a per-pid array: a pid slot can be reused
/// by a new process, and a cached address would then point at a freed page.
pub fn vdso_refresh() {
    unsafe {
        let t = sched::current();
        if t.is_null() || (*t).user == 0 || (*t).abi != 0 {
            CURRENT_VDSO_PA.store(0, Ordering::Relaxed);
            return;
        }
        if let Some(pa) = vmm::translate((*t).pml4, USER_VDSO_BASE) {
            let pa = pa & !0xfff;
            CURRENT_VDSO_PA.store(pa, Ordering::Relaxed);
            vdso_fill(
                pa,
                (*t).id,
                (*t).parent,
                (*t).cred.euid,
                (*t).cred.egid,
            );
        } else {
            CURRENT_VDSO_PA.store(0, Ordering::Relaxed);
        }
    }
}

/// Reserve and map the vDSO page read-only; returns its physical address.
unsafe fn map_vdso(pml4: u64) -> Result<u64, i32> {
    map_range(pml4, USER_VDSO_BASE, 4096, false, false)?;
    match vmm::translate(pml4, USER_VDSO_BASE) {
        Some(pa) => Ok(pa & !0xfff),
        None => Err(ENOMEM),
    }
}

/// Fill the freshly mapped page before the new task is published.  If a
/// preempting timer lets the child run first, its `magic_version` is still
/// zero and the userlib wrappers fall back to the trap syscall until the
/// next refresh writes the real values.
unsafe fn publish_vdso(pid: u32, pa: u64, ppid: u32) {
    let (uid, gid) = match sched::task_mut(pid) {
        Some(t) => ((*t).cred.euid, (*t).cred.egid),
        None => (0, 0),
    };
    if sched::current_pid() == pid {
        CURRENT_VDSO_PA.store(pa & !0xfff, Ordering::Relaxed);
    }
    vdso_fill(pa, pid, ppid, uid, gid);
}

pub const EFAULT: i32 = -5;
pub const ENOENT: i32 = -3;
pub const ENOMEM: i32 = -2;
pub const EINVAL: i32 = -1;
pub const EIO: i32 = -74;
pub const ENOEXEC: i32 = -8;

fn page_mask() -> u64 {
    0x000F_FFFF_FFFF_F000
}

pub unsafe fn new_address_space() -> Option<u64> {
    let pml4 = pmm::alloc_zeroed_page()?;
    let src = &*(vmm::phys_to_virt(vmm::kernel_pml4_phys()) as *const vmm::PageTable);
    let dst = &mut *(vmm::phys_to_virt(pml4) as *mut vmm::PageTable);
    for i in 0..512 {
        dst.entries[i] = src.entries[i];
    }
    Some(pml4)
}

pub unsafe fn map_range(
    pml4: u64,
    va: u64,
    size: u64,
    writable: bool,
    exec: bool,
) -> Result<(), i32> {
    if va < USER_BASE || va.checked_add(size).map_or(true, |e| e > USER_LIMIT) {
        return Err(EINVAL);
    }
    let start = va & !0xfff;
    let end = (va + size + 0xfff) & !0xfff;
    let mut p = start;
    while p < end {
        let pa = pmm::alloc_zeroed_page().ok_or(ENOMEM)?;
        let mut flags = vmm::PRESENT | vmm::USER | vmm::NX;
        if writable {
            flags |= vmm::WRITE;
        }
        if exec {
            flags &= !vmm::NX;
        }
        if !vmm::map_page(pml4, p, pa, flags, || pmm::alloc_zeroed_page()) {
            pmm::free_page(pa);
            return Err(ENOMEM);
        }
        p += 4096;
    }
    Ok(())
}

pub unsafe fn copy_to_user(pml4: u64, va: u64, data: &[u8]) -> Result<(), i32> {
    let mut done = 0usize;
    while done < data.len() {
        let cur = va.checked_add(done as u64).ok_or(EFAULT)?;
        if cur < USER_BASE || cur >= USER_LIMIT {
            return Err(EFAULT);
        }
        let e = vmm::walk(pml4, cur).ok_or(EFAULT)?;
        if e & vmm::PRESENT == 0 || e & vmm::USER == 0 || e & vmm::WRITE == 0 {
            return Err(EFAULT);
        }
        let page = cur & !0xfff;
        let in_page = (cur & 0xfff) as usize;
        let n = (4096 - in_page).min(data.len() - done);
        let pa = (e & page_mask()) | in_page as u64;
        ptr::copy_nonoverlapping(data.as_ptr().add(done), pa as *mut u8, n);
        done += n;
    }
    Ok(())
}

pub unsafe fn read_user(pml4: u64, va: u64, out: &mut [u8]) -> Result<(), i32> {
    let mut done = 0usize;
    while done < out.len() {
        let cur = va.checked_add(done as u64).ok_or(EFAULT)?;
        if cur < USER_BASE || cur >= USER_LIMIT {
            return Err(EFAULT);
        }
        let e = vmm::walk(pml4, cur).ok_or(EFAULT)?;
        if e & vmm::PRESENT == 0 || e & vmm::USER == 0 {
            return Err(EFAULT);
        }
        let in_page = (cur & 0xfff) as usize;
        let n = (4096 - in_page).min(out.len() - done);
        let pa = (e & page_mask()) | in_page as u64;
        ptr::copy_nonoverlapping(pa as *const u8, out.as_mut_ptr().add(done), n);
        done += n;
    }
    Ok(())
}

pub unsafe fn read_user_path(pml4: u64, va: u64, len: usize) -> Result<[u8; 128], i32> {
    if len == 0 || len >= 128 {
        return Err(EINVAL);
    }
    let mut buf = [0u8; 128];
    read_user(pml4, va, &mut buf[..len])?;
    if buf[..len].contains(&0) {
        return Err(EINVAL);
    }
    Ok(buf)
}

unsafe fn free_user_tree(pml4: u64, idx: usize, free_leaves: bool) {
    let mask = page_mask();
    let pml4_ptr = vmm::phys_to_virt(pml4) as *mut vmm::PageTable;
    let pml4e = (*pml4_ptr).entries[idx];
    if pml4e & vmm::PRESENT == 0 {
        return;
    }
    let pdpt = vmm::phys_to_virt(pml4e & mask) as *mut vmm::PageTable;
    for i in 0..512 {
        let pdpte = (*pdpt).entries[i];
        if pdpte & vmm::PRESENT == 0 {
            continue;
        }
        let pd = vmm::phys_to_virt(pdpte & mask) as *mut vmm::PageTable;
        for j in 0..512 {
            let pde = (*pd).entries[j];
            if pde & vmm::PRESENT == 0 {
                continue;
            }
            let pt = vmm::phys_to_virt(pde & mask) as *mut vmm::PageTable;
            for k in 0..512 {
                let pte = (*pt).entries[k];
                if pte & vmm::PRESENT != 0 {
                    // `SHARED` leaves belong to a memfd, the file page cache
                    // or a DRM dumb buffer.  Their object owns the page; the
                    // address space only owns the PTE.
                    if free_leaves && pte & vmm::SHARED == 0 {
                        pmm::free_page(pte & mask);
                    }
                    (*pt).entries[k] = 0;
                }
            }
            pmm::free_page(pde & mask);
        }
        pmm::free_page(pdpte & mask);
    }
    pmm::free_page(pml4e & mask);
    (*pml4_ptr).entries[idx] = 0;
}

pub unsafe fn destroy_address_space(pml4: u64) {
    // Native registered poll sets are owned by the address space, so task
    // exit and `exec` (which destroys the old space) release them here.
    crate::syscall::native_pollset_release_space(pml4);
    let base_idx = ((USER_BASE >> 39) & 0x1ff) as usize;
    let fb_idx = ((USER_FB_BASE >> 39) & 0x1ff) as usize;
    free_user_tree(pml4, base_idx, true);
    // Framebuffer mappings are device memory and must not return to the PMM.
    free_user_tree(pml4, fb_idx, false);
    // Drop object-level references for mappings whose pages the tree walker
    // deliberately kept: a memfd keeps its pages while mappings exist, and a
    // DRM dumb buffer owns its pages until DESTROY_DUMB.
    crate::drm::release_pml4(pml4);
    crate::memfd::unmap_space(pml4);
    pmm::free_page(pml4);
}

/// Map physical device memory into a user address space. Leaf pages are not
/// owned by the process and are never freed by destroy_address_space.
pub unsafe fn map_phys_range(pml4: u64, va: u64, pa: u64, size: u64) -> Result<(), i32> {
    let start = va & !0xfff;
    let end = (va + size + 0xfff) & !0xfff;
    let mut off = 0;
    while start + off < end {
        if !vmm::map_page(
            pml4,
            start + off,
            (pa & !0xfff) + off,
            vmm::PRESENT | vmm::USER | vmm::WRITE | vmm::NX,
            || pmm::alloc_zeroed_page(),
        ) {
            return Err(ENOMEM);
        }
        off += 4096;
    }
    Ok(())
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// A loaded native ELF image plus the initial user stack and vDSO page.
/// `spawn_env` publishes it into a new task; `exec_current` installs it into
/// the calling task in place.
pub struct NativeImage {
    pub pml4: u64,
    pub entry: u64,
    pub rsp: u64,
    pub brk: u64,
    pub vdso_pa: u64,
    pub argc: u64,
    pub argv_base: u64,
}

/// Copy an executable from the VFS into a kernel heap buffer.  Files may live
/// in the initrd (a contiguous slice) or on FerrumFS (block-backed).
unsafe fn read_image_file(path: &str) -> Result<alloc::vec::Vec<u8>, i32> {
    let idx = match vfs::lookup_result(path) {
        Ok(i) => i,
        Err(crate::mount::Error::Access) => return Err(-13),
        Err(crate::mount::Error::Perm) => return Err(-1),
        Err(_) => return Err(ENOENT),
    };
    if vfs::is_dir(idx) {
        return Err(EINVAL);
    }
    if let Err(e) = vfs::check_exec(idx) {
        return Err(match e {
            crate::mount::Error::Access => -13,
            crate::mount::Error::Perm => -1,
            _ => -13,
        });
    }
    let mut file: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
    let size = vfs::size(idx) as usize;
    if size == 0 || size > 16 * 1024 * 1024 {
        return Err(ENOEXEC);
    }
    // A user can spawn/exec a large image while the PMM is nearly exhausted;
    // surface ENOMEM instead of letting the infallible allocator panic.
    if file.try_reserve_exact(size).is_err() {
        return Err(ENOMEM);
    }
    file.resize(size, 0);
    let mut got = 0usize;
    while got < size {
        match vfs::read_at(idx, got as u64, &mut file[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(_) => return Err(EIO),
        }
    }
    if got != size {
        return Err(EIO);
    }
    Ok(file)
}

/// Build the native initial stack.  The layout is
///
/// ```text
/// [argc][argv0..argvN-1][NULL][envp0..envpM-1][NULL][strings...]
/// ```
///
/// This is the historical argc/argv layout plus an envp vector between the
/// argv NULL terminator and the strings.  Old binaries that only walk argv
/// keep working because they stop at the first NULL; `env_get` in
/// `user/userlib.rs` starts after that NULL.
unsafe fn build_native_stack(
    pml4: u64,
    argv: &[&[u8]],
    envp: &[&[u8]],
) -> Result<(u64, u64, u64), i32> {
    let stack_bottom = USER_STACK_TOP - USER_STACK_SIZE;
    let argc = argv.len().min(EXEC_MAX_STRINGS);
    let envc = envp.len().min(EXEC_MAX_STRINGS);
    let mut argv_ptrs = [0u64; EXEC_MAX_STRINGS];
    let mut env_ptrs = [0u64; EXEC_MAX_STRINGS];
    let mut sp = USER_STACK_TOP - 0x200;

    for i in (0..envc).rev() {
        let bytes = envp[i];
        if bytes.len() > EXEC_MAX_STRING_LEN {
            return Err(EINVAL);
        }
        sp = match sp.checked_sub(bytes.len() as u64 + 1) {
            Some(v) => v,
            None => return Err(EINVAL),
        };
        if sp < stack_bottom {
            return Err(EINVAL);
        }
        copy_to_user(pml4, sp, bytes)?;
        copy_to_user(pml4, sp + bytes.len() as u64, &[0u8; 1])?;
        env_ptrs[i] = sp;
    }
    for i in (0..argc).rev() {
        let bytes = argv[i];
        if bytes.len() > EXEC_MAX_STRING_LEN {
            return Err(EINVAL);
        }
        sp = match sp.checked_sub(bytes.len() as u64 + 1) {
            Some(v) => v,
            None => return Err(EINVAL),
        };
        if sp < stack_bottom {
            return Err(EINVAL);
        }
        copy_to_user(pml4, sp, bytes)?;
        copy_to_user(pml4, sp + bytes.len() as u64, &[0u8; 1])?;
        argv_ptrs[i] = sp;
    }

    sp &= !15u64;
    let zero8 = [0u8; 8];
    sp -= 8;
    copy_to_user(pml4, sp, &zero8)?; // envp NULL terminator
    for i in (0..envc).rev() {
        sp -= 8;
        copy_to_user(pml4, sp, &env_ptrs[i].to_le_bytes())?;
    }
    let mut argv_base = sp;
    sp -= 8;
    copy_to_user(pml4, sp, &zero8)?; // argv NULL terminator
    for i in (0..argc).rev() {
        sp -= 8;
        copy_to_user(pml4, sp, &argv_ptrs[i].to_le_bytes())?;
        argv_base = sp;
    }
    sp -= 8;
    copy_to_user(pml4, sp, &(argc as u64).to_le_bytes())?;
    Ok((sp, argv_base, argc as u64))
}

/// Load a native ET_EXEC into a fresh native address space using the same
/// rules as `spawn`.  No task state is changed and no old address space is
/// touched; the caller owns `NativeImage::pml4` on success and must destroy
/// it if it decides not to install it.
pub unsafe fn build_native_image(
    file: &[u8],
    path: &str,
    argv: &[&[u8]],
    envp: &[&[u8]],
) -> Result<NativeImage, i32> {
    let pml4 = new_address_space().ok_or(ENOMEM)?;
    let loaded = match elf::load(pml4, file) {
        Ok(l) => l,
        Err(e) => {
            destroy_address_space(pml4);
            return Err(e);
        }
    };
    let stack_bottom = USER_STACK_TOP - USER_STACK_SIZE;
    if let Err(e) = map_range(pml4, stack_bottom, USER_STACK_SIZE, true, false) {
        destroy_address_space(pml4);
        return Err(e);
    }
    let vdso_pa = match map_vdso(pml4) {
        Ok(pa) => pa,
        Err(e) => {
            destroy_address_space(pml4);
            return Err(e);
        }
    };
    let (rsp, argv_base, argc) = match build_native_stack(pml4, argv, envp) {
        Ok(v) => v,
        Err(e) => {
            destroy_address_space(pml4);
            return Err(e);
        }
    };
    let _ = path;
    Ok(NativeImage {
        pml4,
        entry: loaded.entry,
        rsp,
        brk: loaded.brk,
        vdso_pa,
        argc,
        argv_base,
    })
}

/// Spawn a native ELF with an explicit argv/envp.  `args`/`env` are bounded
/// byte strings already validated by the syscall layer; this function also
/// enforces the bounds for in-kernel callers.
pub unsafe fn spawn_env(
    path: &str,
    args: &[&[u8]],
    env: &[&[u8]],
    parent: u32,
) -> Result<u32, i32> {
    if args.len() > EXEC_MAX_STRINGS || env.len() > EXEC_MAX_STRINGS {
        return Err(EINVAL);
    }
    let file = read_image_file(path)?;
    let img = build_native_image(&file, path, args, env)?;
    let name = basename(path);
    let pid = match sched::create_user(
        name,
        img.pml4,
        img.entry,
        img.rsp,
        img.brk,
        10,
        10,
        parent,
        img.argc,
        img.argv_base,
    ) {
        Some(p) => p,
        None => {
            destroy_address_space(img.pml4);
            return Err(ENOMEM);
        }
    };
    publish_vdso(pid, img.vdso_pa, parent);
    Ok(pid)
}

/// Spawn an ELF from the VFS. Returns the pid or a negative errno.
pub unsafe fn spawn(path: &str, args: &[&str], parent: u32) -> Result<u32, i32> {
    let mut av: alloc::vec::Vec<&[u8]> = alloc::vec::Vec::new();
    if av.try_reserve_exact(args.len()).is_err() {
        return Err(ENOMEM);
    }
    for a in args {
        av.push(a.as_bytes());
    }
    spawn_env(path, &av, &[], parent)
}

/// Replace the calling native task's image in place (`SYS_EXEC`).
///
/// Failure is atomic: the request is validated and the complete new image,
/// descriptor table and PCID tag are allocated before any live task field is
/// changed.  On success the task keeps its pid/tgid/parent/pgid/session,
/// credentials, pinned CPU and non-`FD_CLOEXEC` descriptors; the old address
/// space is freed and `brk`/`mmap` restart at the ABI bases.
pub unsafe fn exec_current(
    path: &str,
    args: &[&[u8]],
    env: &[&[u8]],
) -> Result<(u64, u64), i32> {
    if args.len() > EXEC_MAX_STRINGS || env.len() > EXEC_MAX_STRINGS {
        return Err(EINVAL);
    }
    let cur = sched::current();
    if cur.is_null() || (*cur).abi != 0 || (*cur).thread != 0 {
        return Err(EINVAL);
    }
    let file = read_image_file(path)?;
    let img = build_native_image(&file, path, args, env)?;

    let oldtable = (*cur).fdtable;
    let newtable = if oldtable.is_null() {
        sched::fdtable::create()
    } else {
        sched::fdtable::copy_for_spawn(oldtable)
    };
    let Some(newtable) = newtable else {
        destroy_address_space(img.pml4);
        return Err(ENOMEM);
    };
    let Some(new_pcid) = vmm::pcid_assign(img.pml4) else {
        sched::fdtable::put(newtable);
        destroy_address_space(img.pml4);
        return Err(ENOMEM);
    };

    // Point of no return.  Every operation below is infallible.
    (*cur).fdtable = newtable;
    if !oldtable.is_null() {
        sched::fdtable::put(oldtable);
    }
    let old = (*cur).pml4;
    (*cur).pml4 = img.pml4;
    (*cur).pcid = new_pcid;
    (*cur).entry = img.entry;
    (*cur).user_stack = img.rsp;
    (*cur).brk_start = img.brk;
    (*cur).brk = img.brk;
    (*cur).mmap_next = USER_MMAP_BASE;
    (*cur).fb_mapped = false;
    (*cur).fs_base = 0;
    (*cur).gs_base = 0;
    (*cur).clear_tid = 0;
    (*cur).exit_sig = 0;
    (*cur).stop_sig = 0;
    (*cur).stop_unreported = 0;
    (*cur).cont_unreported = 0;
    (*cur).vfork_done = 0;
    // POSIX exec: caught signal handlers revert to SIG_DFL, SIG_IGN stays,
    // pending signals are discarded, the blocked mask is preserved.
    crate::native_sig::reset_on_exec();
    let name = basename(path).as_bytes();
    (*cur).name = [0u8; 32];
    let n = name.len().min(31);
    let dst = core::ptr::addr_of_mut!((*cur).name) as *mut u8;
    core::ptr::copy_nonoverlapping(name.as_ptr(), dst, n);
    sched::reset_fpu_current();
    sched::install_pml4(img.pml4, new_pcid);
    vmm::pcid_release(old);
    destroy_address_space(old);
    publish_vdso((*cur).id, img.vdso_pa, (*cur).parent);
    Ok((img.entry, img.rsp))
}

pub fn image_info(pid: u32) -> (u64, u64) {
    let _ = pid;
    (0, 0)
}
