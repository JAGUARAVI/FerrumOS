//! SMP bring-up: per-CPU state, INIT-SIPI-SIPI, AP long-mode entry.
//!
//! The BSP starts application processors one at a time with a real-mode
//! trampoline copied to physical 0x8000.  Each AP switches to long mode on the
//! BSP's kernel PML4, initialises its own GDT/TSS, loads the shared IDT, and
//! enables its local APIC.  It then waits for `sched::init` to create the
//! per-CPU idle task before entering the scheduler.
//!
//! Deliberately out of scope here: x2APIC MSR mode (we force xAPIC), CPU
//! hotplug, and ACPI SRAT/NUMA affinity.  IOAPIC/MSI routing lives in
//! `ioapic.rs`/`msi.rs` and is BSP-only; see docs/IRQ.md and docs/SMP.md.

use crate::acpi;
use crate::apic;
use crate::cpu;
use crate::gdt;
use crate::idt;
use crate::pmm;
use crate::sched::Task;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering};

pub const MAX_CPUS: usize = 16;
/// M1 deliberately starts at most four application processors.  The per-CPU
/// arrays cover MAX_CPUS so M2 can raise the bound after the scheduler and
/// driver paths have been audited beyond this policy.
pub const MAX_APS: usize = 4;
pub const AP_TRAMP_BASE: u64 = 0x8000;
pub const AP_GDT_OFF: u64 = 0x0e00;
pub const AP_PARAM_OFF: u64 = 0x0f00;
pub const AP_SIPI_VECTOR: u8 = 0x08;

const MSR_GS_BASE: u32 = 0xc000_0101;

/// Per-CPU state.  `this_cpu()` finds this structure through IA32_GS_BASE, so
/// the pointer must be installed before the first call on each CPU.
#[repr(C, align(64))]
pub struct PerCpu {
    /// Self pointer at GS:0.  `this_cpu()` loads this with a single `mov`,
    /// avoiding an `rdmsr` in every syscall/timer/switch path.
    pub self_ptr: AtomicU64,
    pub index: AtomicU32,
    pub apic_id: AtomicU32,
    pub online: AtomicBool,
    pub started: AtomicBool,
    /// Task currently running on this CPU (null before the scheduler starts).
    pub current: AtomicPtr<Task>,
    /// This CPU's private idle task.
    pub idle: AtomicPtr<Task>,
    /// Task switched out by the last context switch, published only after the
    /// resumed task is executing (see sched::publish_pending).
    pub pending: AtomicPtr<Task>,
    /// True while this CPU sits in its idle loop with interrupts enabled.
    pub idle_hint: AtomicBool,
    /// Set by this CPU's timer tick when a reschedule is pending.
    pub need_resched: AtomicBool,
    /// Scheduler timer interrupts observed on this CPU.
    pub ticks: AtomicU64,
    /// Timer interrupts observed while a non-idle task was current.
    pub task_ticks: AtomicU64,
    /// Timer ticks that interrupted ring 3 and ring 0 on this CPU.  These are
    /// the per-CPU split `/proc/stat`'s `cpuN` lines report; the aggregate
    /// figures in `sched::cpu_time_totals` are the same events summed over
    /// tasks.
    pub user_ticks: AtomicU64,
    pub sys_ticks: AtomicU64,
    /// Completed context switches on this CPU.
    pub switches: AtomicU64,
    /// Task migrations observed on this CPU (a task resumed on a different
    /// CPU than the one it last ran on).  Feeds per-CPU perf events.
    pub migrations: AtomicU64,
    /// Resolved user page faults on this CPU, split into minor and major.
    /// Feeds per-CPU perf page-fault events; per-task counts live in `Task`.
    pub page_faults: AtomicU64,
    pub minor_faults: AtomicU64,
    pub major_faults: AtomicU64,
    /// PID of the task most recently selected on this CPU.
    pub last_pid: AtomicU32,
    /// APIC timer calibration result (ticks/ms) for this CPU.
    pub timer_per_ms: AtomicU32,
    /// Local APIC version register observed on this CPU.
    pub lapic_version: AtomicU32,
    /// Spurious-vector register readback, including the software-enable bit.
    pub svr: AtomicU32,
    /// 1 once this CPU verified that the LAPIC MMIO page is marked uncached.
    pub uncached: AtomicBool,
    /// 1 once this CPU's periodic APIC timer was programmed.
    pub timer_started: AtomicBool,
    /// Number of times this CPU entered the SMP stress worker body.  This is
    /// direct evidence that marked kernel code ran on the CPU, independent of
    /// timer accounting.
    pub worker_runs: AtomicU64,
    /// Sequence number of the last TLB shootdown this CPU acknowledged.
    pub tlb_ack: AtomicU64,
    /// Last PCID tagging epoch this CPU installed in CR3.
    pub pcid_epoch: AtomicU32,
    /// Top of the AP boot stack (physical, identity mapped); also the idle
    /// task's kernel stack on APs.
    pub boot_stack_top: AtomicU64,
}

impl PerCpu {
    const fn new() -> Self {
        PerCpu {
            self_ptr: AtomicU64::new(0),
            index: AtomicU32::new(0),
            apic_id: AtomicU32::new(0),
            online: AtomicBool::new(false),
            started: AtomicBool::new(false),
            current: AtomicPtr::new(ptr::null_mut()),
            idle: AtomicPtr::new(ptr::null_mut()),
            pending: AtomicPtr::new(ptr::null_mut()),
            idle_hint: AtomicBool::new(false),
            need_resched: AtomicBool::new(false),
            ticks: AtomicU64::new(0),
            task_ticks: AtomicU64::new(0),
            user_ticks: AtomicU64::new(0),
            sys_ticks: AtomicU64::new(0),
            switches: AtomicU64::new(0),
            migrations: AtomicU64::new(0),
            page_faults: AtomicU64::new(0),
            minor_faults: AtomicU64::new(0),
            major_faults: AtomicU64::new(0),
            last_pid: AtomicU32::new(0),
            timer_per_ms: AtomicU32::new(0),
            lapic_version: AtomicU32::new(0),
            svr: AtomicU32::new(0),
            uncached: AtomicBool::new(false),
            timer_started: AtomicBool::new(false),
            worker_runs: AtomicU64::new(0),
            tlb_ack: AtomicU64::new(0),
            pcid_epoch: AtomicU32::new(0),
            boot_stack_top: AtomicU64::new(0),
        }
    }
}

unsafe impl Sync for PerCpu {}

static CPUS: [PerCpu; MAX_CPUS] = [const { PerCpu::new() }; MAX_CPUS];
static ONLINE: AtomicU32 = AtomicU32::new(0);
static START_SCHED: AtomicBool = AtomicBool::new(false);
static TRAMPOLINE_OK: AtomicBool = AtomicBool::new(false);

extern "C" {
    static ap_trampoline_start: u8;
    static ap_trampoline_end: u8;
}

core::arch::global_asm!(include_str!("trampoline.s"));

pub fn this_cpu() -> &'static PerCpu {
    let p: u64;
    unsafe { core::arch::asm!("mov {}, gs:[0]", out(reg) p, options(nostack, readonly, preserves_flags)) };
    let base = CPUS.as_ptr() as usize;
    if p as usize >= base && (p as usize) < base + core::mem::size_of::<[PerCpu; MAX_CPUS]>() {
        unsafe { &*(p as *const PerCpu) }
    } else {
        // GS base is not installed yet (early boot) or was reset by a
        // segment load.  Fall back to the CPUID/xAPIC ID, which is unique
        // even when the MSR has not been programmed on this CPU.
        let id = cpu::apic_id();
        for c in CPUS.iter() {
            if c.apic_id.load(Ordering::Relaxed) == id
                && (c.online.load(Ordering::Relaxed) || c.index.load(Ordering::Relaxed) == 0)
            {
                return c;
            }
        }
        &CPUS[0]
    }
}

pub fn cpu_of(cpu: usize) -> &'static PerCpu {
    &CPUS[cpu.min(MAX_CPUS - 1)]
}

pub fn cpu_index() -> usize {
    this_cpu().index.load(Ordering::Relaxed) as usize
}

pub fn online_count() -> u32 {
    ONLINE.load(Ordering::Acquire)
}

pub fn is_online(cpu: usize) -> bool {
    cpu < MAX_CPUS && CPUS[cpu].online.load(Ordering::Acquire)
}

/// `(user, system, idle)` timer ticks for one CPU.  Idle is the difference
/// between all timer interrupts and those that interrupted a non-idle task,
/// the same definition `sched::cpu_time_totals` uses for the aggregate line.
pub fn cpu_tick_split(cpu: usize) -> (u64, u64, u64) {
    if cpu >= MAX_CPUS || !is_online(cpu) {
        return (0, 0, 0);
    }
    let pc = &CPUS[cpu];
    let ticks = pc.ticks.load(Ordering::Relaxed);
    let busy = pc.task_ticks.load(Ordering::Relaxed);
    let idle = ticks.saturating_sub(busy);
    let sys = pc.sys_ticks.load(Ordering::Relaxed);
    // Same split as `sched::cpu_time_totals`: the system column excludes
    // idle ticks so `user + system + idle` is the CPU's tick total and the
    // aggregate `/proc/stat` row equals the sum of the `cpuN` rows.
    (
        pc.user_ticks.load(Ordering::Relaxed),
        sys.saturating_sub(idle.min(sys)),
        idle,
    )
}

pub fn apic_id_of(cpu: usize) -> u32 {
    if cpu < MAX_CPUS {
        CPUS[cpu].apic_id.load(Ordering::Relaxed)
    } else {
        0
    }
}

pub fn boot_stack_top(cpu: usize) -> u64 {
    CPUS[cpu.min(MAX_CPUS - 1)].boot_stack_top.load(Ordering::Relaxed)
}

/// Send a reschedule IPI to a CPU that has advertised itself idle.
pub fn kick_cpu(cpu: usize) {
    if cpu >= MAX_CPUS || !is_online(cpu) {
        return;
    }
    let id = apic_id_of(cpu);
    if id != apic::id() {
        apic::send_resched_ipi(id);
    }
}

pub fn kick_idle_cpus() {
    let me = cpu_index();
    for i in 0..MAX_CPUS {
        if i == me || !is_online(i) {
            continue;
        }
        if CPUS[i].idle_hint.load(Ordering::Relaxed) {
            kick_cpu(i);
        }
    }
}

static TLB_SEQ: AtomicU64 = AtomicU64::new(0);
static TLB_TIMEOUTS: AtomicU32 = AtomicU32::new(0);
static TLB_SHOOTDOWNS: AtomicU32 = AtomicU32::new(0);
static TLB_ACKS: AtomicU64 = AtomicU64::new(0);
static TLB_LAST_TARGETS: AtomicU32 = AtomicU32::new(0);
static TLB_LAST_US: AtomicU64 = AtomicU64::new(0);
static TLB_LOCK: AtomicBool = AtomicBool::new(false);

/// Snapshot of TLB-shootdown evidence: (shootdowns, acknowledgements,
/// timeouts, last targets, last latency in microseconds).
pub fn tlb_stats() -> (u32, u64, u32, u32, u64) {
    (
        TLB_SHOOTDOWNS.load(Ordering::Relaxed),
        TLB_ACKS.load(Ordering::Relaxed),
        TLB_TIMEOUTS.load(Ordering::Relaxed),
        TLB_LAST_TARGETS.load(Ordering::Relaxed),
        TLB_LAST_US.load(Ordering::Relaxed),
    )
}

fn tsc_us(start: u64) -> u64 {
    let hz = crate::pit::tsc_hz();
    if hz == 0 {
        return 0;
    }
    unsafe { cpu::read_tsc() }.wrapping_sub(start).saturating_mul(1_000_000) / hz
}

/// Called from the TLB-shootdown IPI on the target CPU.
pub fn on_tlb_ipi() {
    // MOV CR3 does not invalidate with CR4.PCIDE=1; vmm::flush_tlb picks
    // INVPCID in that case and keeps the old CR3 reload otherwise.
    unsafe { crate::vmm::flush_tlb() };
    let seq = TLB_SEQ.load(Ordering::Acquire);
    CPUS[cpu_index()].tlb_ack.store(seq, Ordering::Release);
}

/// Flush this CPU and wait (bounded) until every other online CPU has
/// executed a CR3 reload.  Used before reusing a kernel-stack virtual
/// address, because kernel-stack PTEs are not global and may be cached in
/// another CPU's TLB.  Interrupts need not be enabled on the caller.
///
/// Returns true only when every online peer acknowledged; a timeout is
/// counted and reported (the reaper still proceeds, best effort).  The
/// sequence is published before the IPIs, and the ack counters make the IPI
/// path observable to the SMP test.
pub fn tlb_shootdown() -> bool {
    unsafe { crate::vmm::flush_tlb() };
    while TLB_LOCK
        .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        unsafe { cpu::pause() };
    }
    let me = cpu_index();
    let start = unsafe { cpu::read_tsc() };
    let seq = TLB_SEQ.fetch_add(1, Ordering::SeqCst) + 1;
    let mut targets = 0u32;
    for i in 0..MAX_CPUS {
        if i != me && is_online(i) && apic::send_tlb_ipi(apic_id_of(i)) {
            targets += 1;
        }
    }
    TLB_LAST_TARGETS.store(targets, Ordering::Relaxed);
    if targets == 0 {
        TLB_SHOOTDOWNS.fetch_add(1, Ordering::Relaxed);
        TLB_LAST_US.store(tsc_us(start), Ordering::Relaxed);
        TLB_LOCK.store(false, Ordering::Release);
        return true;
    }
    let hz = crate::pit::tsc_hz();
    let limit = if hz != 0 { hz / 5 } else { 400_000_000 }; // 200 ms
    let deadline = start.wrapping_add(limit);
    loop {
        let mut pending = 0;
        let mut acked = 0u64;
        for i in 0..MAX_CPUS {
            if i != me && is_online(i) {
                let a = CPUS[i].tlb_ack.load(Ordering::Acquire);
                if a < seq {
                    pending += 1;
                } else {
                    acked += 1;
                }
            }
        }
        if pending == 0 {
            TLB_ACKS.fetch_add(acked, Ordering::Relaxed);
            TLB_SHOOTDOWNS.fetch_add(1, Ordering::Relaxed);
            TLB_LAST_US.store(tsc_us(start), Ordering::Relaxed);
            TLB_LOCK.store(false, Ordering::Release);
            return true;
        }
        if unsafe { cpu::read_tsc() }.wrapping_sub(deadline) < (1u64 << 63) {
            let n = TLB_TIMEOUTS.fetch_add(1, Ordering::Relaxed);
            if n < 3 {
                crate::sprintln!("smp: TLB shootdown timeout ({} cpu(s) silent)", pending);
            }
            TLB_LAST_US.store(tsc_us(start), Ordering::Relaxed);
            TLB_LOCK.store(false, Ordering::Release);
            return false;
        }
        unsafe { cpu::pause() };
    }
}

fn set_gs_base(cpu: usize) {
    let p = &CPUS[cpu] as *const PerCpu as u64;
    CPUS[cpu].self_ptr.store(p, Ordering::Release);
    unsafe { cpu::wrmsr(MSR_GS_BASE, p) };
}

/// Copy the real-mode blob, install the temporary GDT and parameter block.
unsafe fn install_trampoline() -> bool {
    let start = ptr::addr_of!(ap_trampoline_start) as usize;
    let end = ptr::addr_of!(ap_trampoline_end) as usize;
    let len = end.saturating_sub(start);
    if len == 0 || len >= AP_GDT_OFF as usize {
        return false;
    }
    ptr::copy_nonoverlapping(start as *const u8, AP_TRAMP_BASE as *mut u8, len);

    // GDT pseudo-descriptor at 0x8e00; descriptors start at 0x8e08, which is
    // the GDT base (the pseudo-descriptor must not overlap the null entry).
    let gdt: [u64; 5] = [
        0,
        0x00cf_9a00_0000_ffff, // 0x08: flat 32-bit code, D=1
        0x00cf_9200_0000_ffff, // 0x10: flat 32-bit data
        0x00af_9a00_0000_ffff, // 0x18: 64-bit code, L=1
        0x00cf_9200_0000_ffff, // 0x20: flat data (also used in long mode)
    ];
    let gdt_base = 0x8e08u64;
    let gdtp = 0x8e00 as *mut u8;
    ptr::write_unaligned(gdtp as *mut u16, (gdt.len() * 8 - 1) as u16);
    ptr::write_unaligned(gdtp.add(2) as *mut u32, gdt_base as u32);
    for (i, d) in gdt.iter().enumerate() {
        ptr::write_unaligned((gdt_base + i as u64 * 8) as *mut u64, *d);
    }
    true
}

unsafe fn write_params(cr3: u64, rsp: u64, cpu: usize) {
    let p = (AP_TRAMP_BASE + AP_PARAM_OFF) as *mut u64;
    ptr::write_volatile(p, cr3);
    ptr::write_volatile(p.add(1), rsp);
    ptr::write_volatile(p.add(2), ap_main as *const () as usize as u64);
    ptr::write_volatile(p.add(3), cpu as u64);
}

fn tsc_deadline_ms(ms: u64) -> u64 {
    let hz = crate::pit::tsc_hz();
    if hz == 0 {
        0
    } else {
        unsafe { cpu::read_tsc() }.wrapping_add(hz.saturating_mul(ms) / 1000)
    }
}

fn tsc_expired(deadline: u64) -> bool {
    deadline != 0 && unsafe { cpu::read_tsc() }.wrapping_sub(deadline) < (1u64 << 63)
}

/// Initialise the BSP's per-CPU state and bring up every enabled MADT AP.
/// Called with interrupts enabled on the BSP, after pmm/vmm/ACPI/PIT exist.
pub unsafe fn init() -> bool {
    CPUS[0].index.store(0, Ordering::Relaxed);
    CPUS[0].apic_id.store(acpi::bsp_apic_id(), Ordering::Relaxed);
    CPUS[0].online.store(true, Ordering::Release);
    ONLINE.store(1, Ordering::Release);
    set_gs_base(0);

    let features = cpu::features();
    if !features.apic || !acpi::madt_found() || acpi::cpu_count() <= 1 {
        return false;
    }

    // Force xAPIC mode on the BSP and enable its local APIC so INIT/SIPI can
    // be sent.  The MMIO page is marked uncached before the first access.
    apic::force_xapic();
    apic::init_local();
    apic::connect_pic();
    CPUS[0]
        .lapic_version
        .store(apic::version(), Ordering::Relaxed);
    CPUS[0].svr.store(apic::svr(), Ordering::Relaxed);
    CPUS[0]
        .uncached
        .store(apic::page_uncached(), Ordering::Relaxed);
    crate::sprintln!(
        "smp: BSP apic {} xAPIC base {:#x} uncached={} version {:#x} svr {:#x}",
        acpi::bsp_apic_id(),
        apic::base(),
        apic::page_uncached() as u8,
        apic::version(),
        apic::svr()
    );
    if !install_trampoline() {
        crate::sprintln!("smp: trampoline does not fit below the GDT block");
        TRAMPOLINE_OK.store(false, Ordering::Release);
        return false;
    }
    TRAMPOLINE_OK.store(true, Ordering::Release);

    // Assign AP slots in MADT order, skipping the BSP, disabled entries,
    // duplicate IDs and IDs that the forced xAPIC ICR cannot address.
    let bsp = acpi::bsp_apic_id();
    let mut ap_cpu = 0usize;
    let mut apics = [0u32; MAX_CPUS];
    let mut n_ap = 0usize;
    let mut skipped = 0u32;
    for i in 0..acpi::apic_entries() as usize {
        if !acpi::apic_enabled_at(i) {
            continue;
        }
        let id = acpi::apic_id_at(i);
        if id == bsp {
            continue;
        }
        if !acpi::apic_id_addressable(id) {
            crate::sprintln!("smp: skip apic id {} (not addressable in xAPIC mode)", id);
            skipped += 1;
            continue;
        }
        if apics[..n_ap].contains(&id) {
            crate::sprintln!("smp: skip duplicate apic id {}", id);
            skipped += 1;
            continue;
        }
        if n_ap >= MAX_APS {
            skipped += 1;
            continue;
        }
        if n_ap + 1 >= MAX_CPUS {
            break;
        }
        apics[n_ap] = id;
        n_ap += 1;
    }
    if n_ap == 0 {
        if skipped != 0 {
            crate::sprintln!("smp: {} enabled AP(s) unusable; staying uniprocessor", skipped);
        }
        return false;
    }
    if skipped != 0 {
        crate::sprintln!(
            "smp: M1 bound, starting {} AP(s); {} enabled AP(s) skipped",
            n_ap,
            skipped
        );
    }

    let cr3 = crate::vmm::kernel_pml4_phys();
    let mut brought_up = 0u32;
    for k in 0..n_ap {
        ap_cpu += 1;
        let id = apics[k];
        CPUS[ap_cpu].index.store(ap_cpu as u32, Ordering::Relaxed);
        CPUS[ap_cpu].apic_id.store(id, Ordering::Relaxed);

        // 8 KiB boot stack from the PMM (identity mapped).  It is never
        // returned: it doubles as the AP idle task's kernel stack.
        let Some(pa) = pmm::alloc_contig(2) else {
            crate::sprintln!("smp: cpu {} apic {}: no boot stack", ap_cpu, id);
            continue;
        };
        let top = pa + 0x2000 - 8;
        core::ptr::write_unaligned(top as *mut u64, 0);
        CPUS[ap_cpu].boot_stack_top.store(top, Ordering::Relaxed);
        write_params(cr3, top, ap_cpu);
        core::sync::atomic::fence(Ordering::SeqCst);

        let mut ok = apic::send_init(id);
        if ok {
            // The first STARTUP may race with INIT delivery on slow TCG;
            // send it twice, as the Intel sequence permits.
            apic::send_sipi(id, AP_SIPI_VECTOR);
            let deadline = tsc_deadline_ms(2000);
            while !CPUS[ap_cpu].online.load(Ordering::Acquire) && !tsc_expired(deadline) {
                cpu::pause();
            }
            if !CPUS[ap_cpu].online.load(Ordering::Acquire) {
                apic::send_sipi(id, AP_SIPI_VECTOR);
                while !CPUS[ap_cpu].online.load(Ordering::Acquire) && !tsc_expired(deadline) {
                    cpu::pause();
                }
            }
            ok = CPUS[ap_cpu].online.load(Ordering::Acquire);
        }
        if ok {
            ONLINE.fetch_add(1, Ordering::Release);
            brought_up += 1;
            crate::sprintln!(
                "smp: cpu {} apic {} online (LAPIC {:#x} ver {:#x} svr {:#x} uncached={} timer {} ticks/ms)",
                ap_cpu,
                id,
                apic::base(),
                CPUS[ap_cpu].lapic_version.load(Ordering::Relaxed),
                CPUS[ap_cpu].svr.load(Ordering::Relaxed),
                CPUS[ap_cpu].uncached.load(Ordering::Relaxed) as u8,
                CPUS[ap_cpu].timer_per_ms.load(Ordering::Relaxed)
            );
        } else {
            // Do not reuse the single trampoline parameter block while a
            // timed-out AP might still consume it.  Quiet it with INIT and
            // stop starting further APs for this boot; the online set stays
            // contiguous and correctly reported.
            let _ = apic::send_init(id);
            crate::sprintln!(
                "smp: cpu {} apic {} TIMEOUT (stopping further AP bring-up)",
                ap_cpu,
                id
            );
            break;
        }
    }
    brought_up > 0
}

/// Called by the BSP once all per-CPU idle tasks exist.
pub fn release_aps() {
    START_SCHED.store(true, Ordering::Release);
    core::sync::atomic::fence(Ordering::SeqCst);
    // Poke every AP out of its START_SCHED spin loop.
    for i in 1..MAX_CPUS {
        if is_online(i) {
            kick_cpu(i);
        }
    }
}

pub fn trampoline_installed() -> bool {
    TRAMPOLINE_OK.load(Ordering::Relaxed)
}

/// Architecture-level AP entry.  The trampoline jumps here in 64-bit mode on
/// the kernel PML4 with RDI = CPU slot and a private boot stack.
#[no_mangle]
pub extern "C" fn ap_main(cpu: u64) -> ! {
    let idx = (cpu as usize).min(MAX_CPUS - 1);
    unsafe {
        cpu::init_ap_features();
        // Load the AP's own GDT *before* installing GS base: loading a
        // segment selector in long mode resets the hidden FS/GS base.
        gdt::init_cpu(idx, 0);
        set_gs_base(idx);
        idt::load();
        apic::force_xapic();
        apic::init_local();
        apic::mask_lints();
        CPUS[idx]
            .lapic_version
            .store(apic::version(), Ordering::Relaxed);
        CPUS[idx].svr.store(apic::svr(), Ordering::Relaxed);
        CPUS[idx]
            .uncached
            .store(apic::page_uncached(), Ordering::Relaxed);
        let per_ms = apic::calibrate_timer();
        CPUS[idx].timer_per_ms.store(per_ms, Ordering::Relaxed);
        CPUS[idx].apic_id.store(apic::id(), Ordering::Relaxed);
        CPUS[idx].online.store(true, Ordering::Release);
    }
    // sched::init on the BSP creates the idle task for this slot, then flips
    // START_SCHED and sends a reschedule IPI.
    while !START_SCHED.load(Ordering::Acquire) {
        unsafe { cpu::pause() };
    }
    crate::sched::ap_start(idx)
}

/// Per-CPU scheduler evidence line, emitted from the BSP's PIT handler every
/// two seconds.  Only active when more than one CPU is online, so `-smp 1`
/// output is unchanged.
static LAST_STATS_TICK: AtomicU64 = AtomicU64::new(0);
static STRESS_STOP: AtomicBool = AtomicBool::new(true);
static STRESS_YIELDS: AtomicU64 = AtomicU64::new(0);

extern "C" fn stress_worker() -> ! {
    loop {
        if STRESS_STOP.load(Ordering::Relaxed) {
            unsafe { crate::sched::task_exit(0) };
        }
        // Marked code path: the per-CPU counter is direct evidence that this
        // worker body ran on that CPU, not just that a timer fired there.
        this_cpu().worker_runs.fetch_add(1, Ordering::Relaxed);
        STRESS_YIELDS.fetch_add(1, Ordering::Relaxed);
        crate::sched::yield_now();
    }
}

/// Boot-time SMP stress: create one CPU-bound kernel worker per online CPU,
/// let the global queue spread them, then print per-CPU counter deltas.  This
/// runs before the shell input loop and only when more than one CPU is
/// online, so the uniprocessor path is unchanged.
pub extern "C" fn stress_task() -> ! {
    // Collect online slots explicitly: a failed AP leaves a hole, so
    // `online_count()` is not a contiguous slot range.
    let mut cpus = [0usize; MAX_CPUS];
    let mut ncpu = 0usize;
    for i in 0..MAX_CPUS {
        if is_online(i) {
            cpus[ncpu] = i;
            ncpu += 1;
        }
    }
    let mut before = [0u64; MAX_CPUS];
    let mut after = [0u64; MAX_CPUS];
    let mut runs = [0u64; MAX_CPUS];
    for &i in cpus[..ncpu].iter() {
        before[i] = CPUS[i].task_ticks.load(Ordering::Relaxed);
        CPUS[i].worker_runs.store(0, Ordering::Relaxed);
    }

    // Explicit IPI/TLB-shootdown proof.  Reaping a task already exercises the
    // same path, but a dedicated round makes the evidence visible even if no
    // stack is recycled during this boot.
    let tlb_before = tlb_stats();
    let tlb_ok = tlb_shootdown();
    let tlb_after = tlb_stats();

    let mut pids = [0u32; MAX_CPUS];
    let mut n = 0usize;
    STRESS_STOP.store(false, Ordering::Release);
    STRESS_YIELDS.store(0, Ordering::Relaxed);
    for &_cpu in cpus[..ncpu].iter() {
        if let Some(pid) = unsafe {
            crate::sched::create_kernel("smpstress", stress_worker, 10, 10)
        } {
            pids[n] = pid;
            n += 1;
        }
    }
    crate::sched::sleep_ms(400);
    STRESS_STOP.store(true, Ordering::Release);
    crate::sched::sleep_ms(60);
    for &i in cpus[..ncpu].iter() {
        runs[i] = CPUS[i].worker_runs.load(Ordering::Relaxed);
    }
    for i in 0..n {
        let _ = crate::sched::kill(pids[i], 0);
    }
    crate::sched::sleep_ms(40);
    for i in 0..n {
        let _ = crate::sched::reap(pids[i]);
    }
    for &i in cpus[..ncpu].iter() {
        after[i] = CPUS[i].task_ticks.load(Ordering::Relaxed);
    }
    crate::sprintln!(
        "smp: tlb shootdown ok={} rounds={} targets={} acks={} timeouts={} us={}",
        tlb_ok as u8,
        tlb_after.0.saturating_sub(tlb_before.0),
        tlb_after.3,
        tlb_after.1.saturating_sub(tlb_before.1),
        tlb_after.2.saturating_sub(tlb_before.2),
        tlb_after.4
    );
    crate::sprint!(
        "smp: stress {} workers, {} ms, {} yields, task_ticks",
        n,
        400,
        STRESS_YIELDS.load(Ordering::Relaxed)
    );
    for &i in cpus[..ncpu].iter() {
        crate::sprint!(" {}", after[i].saturating_sub(before[i]));
    }
    crate::sprint!(", worker_runs");
    for &i in cpus[..ncpu].iter() {
        crate::sprint!(" {}", runs[i]);
    }
    crate::sprintln!();
    unsafe { crate::sched::task_exit(0) }
}

pub fn print_stats(now: u64) {
    let n = online_count();
    if n <= 1 || !crate::sched::ready() || now < 2000 {
        return;
    }
    let last = LAST_STATS_TICK.load(Ordering::Relaxed);
    if now < last + 2000 {
        return;
    }
    LAST_STATS_TICK.store(now, Ordering::Relaxed);
    crate::sprint!("smp: t={}ms", now);
    for i in 0..MAX_CPUS {
        if !is_online(i) {
            continue;
        }
        let c = &CPUS[i];
        crate::sprint!(
            " | cpu{} a{} t{} w{} s{} p{}",
            i,
            c.apic_id.load(Ordering::Relaxed),
            c.ticks.load(Ordering::Relaxed),
            c.task_ticks.load(Ordering::Relaxed),
            c.switches.load(Ordering::Relaxed),
            c.last_pid.load(Ordering::Relaxed)
        );
    }
    let (sd, acks, timeouts, _, _) = tlb_stats();
    crate::sprintln!(
        " | tlb s{} a{} to{} | rq={}",
        sd,
        acks,
        timeouts,
        crate::sched::ready_count()
    );
}
