//! Bounded Linux `perf_event_open(2)` implementation.
//!
//! This is a **counting-only** perf subsystem for the Linux ABI.  It supports
//! the software events whose sources this kernel really maintains (task and
//! CPU clock from the PIT tick accounting, minor/major page faults, context
//! switches and migrations), per-task and per-CPU targets, event groups,
//! `PERF_FORMAT_*`, `PERF_EVENT_IOC_*`, inherited children and descriptor
//! lifetime rules.  Sampling is not implemented: `mmap` of a perf descriptor
//! returns `EOPNOTSUPP` rather than handing out an empty ring that would make
//! `perf` believe samples were merely missing.
//!
//! Hardware events are gated on a real architectural PMU.  CPUID leaf 0xA is
//! checked and a fixed counter is exercised during `init()`; when no PMU is
//! present (QEMU TCG, the test bench) every hardware request returns the
//! Linux no-PMU error `ENOENT`.  On a CPU that passes the self test the
//! general-purpose/fixed counters are programmed from a bounded whitelist and
//! accumulated on context switches, but this path has no hardware validation
//! in this workspace and is documented as such.
//!
//! The table is bounded (`PERF_MAX_EVENTS`, `PERF_MAX_SHADOWS`) and every
//! field is static memory: an event open never allocates from the heap.

use crate::cpu;
use crate::linux_abi::caps;
use crate::sched;
use crate::sched::fdtable;
use crate::smp;
use crate::sync::IrqSpinLock;
use core::sync::atomic::{AtomicU64, Ordering};

/// Synthetic `OpenFile.kind` for a perf event descriptor.  It is above the
/// IPC kinds so a corrupted kind can never alias a pipe/socket object.
pub const FD_PERF: u8 = 0x24;

// ---------------------------------------------------------------------------
// UAPI constants (Linux 6.x / x86_64)
// ---------------------------------------------------------------------------

const PERF_TYPE_HARDWARE: u32 = 0;
const PERF_TYPE_SOFTWARE: u32 = 1;
const PERF_TYPE_TRACEPOINT: u32 = 2;
const PERF_TYPE_HW_CACHE: u32 = 3;
const PERF_TYPE_RAW: u32 = 4;
const PERF_TYPE_BREAKPOINT: u32 = 5;

const PERF_COUNT_SW_CPU_CLOCK: u64 = 0;
const PERF_COUNT_SW_TASK_CLOCK: u64 = 1;
const PERF_COUNT_SW_PAGE_FAULTS: u64 = 2;
const PERF_COUNT_SW_CONTEXT_SWITCHES: u64 = 3;
const PERF_COUNT_SW_CPU_MIGRATIONS: u64 = 4;
const PERF_COUNT_SW_PAGE_FAULTS_MIN: u64 = 5;
const PERF_COUNT_SW_PAGE_FAULTS_MAJ: u64 = 6;
const PERF_COUNT_SW_ALIGNMENT_FAULTS: u64 = 7;
const PERF_COUNT_SW_EMULATION_FAULTS: u64 = 8;
const PERF_COUNT_SW_DUMMY: u64 = 9;
const PERF_COUNT_SW_BPF_OUTPUT: u64 = 10;
const PERF_COUNT_SW_CGROUP_SWITCHES: u64 = 11;
const PERF_COUNT_SW_MAX: u64 = 12;

const PERF_COUNT_HW_CPU_CYCLES: u64 = 0;
const PERF_COUNT_HW_INSTRUCTIONS: u64 = 1;
const PERF_COUNT_HW_CACHE_REFERENCES: u64 = 2;
const PERF_COUNT_HW_CACHE_MISSES: u64 = 3;
const PERF_COUNT_HW_BRANCH_INSTRUCTIONS: u64 = 4;
const PERF_COUNT_HW_BRANCH_MISSES: u64 = 5;
const PERF_COUNT_HW_BUS_CYCLES: u64 = 6;
const PERF_COUNT_HW_REF_CPU_CYCLES: u64 = 9;

const PERF_FORMAT_TOTAL_TIME_ENABLED: u64 = 1 << 0;
const PERF_FORMAT_TOTAL_TIME_RUNNING: u64 = 1 << 1;
const PERF_FORMAT_ID: u64 = 1 << 2;
const PERF_FORMAT_GROUP: u64 = 1 << 3;
const PERF_FORMAT_LOST: u64 = 1 << 4;
const PERF_FORMAT_KNOWN: u64 = PERF_FORMAT_TOTAL_TIME_ENABLED
    | PERF_FORMAT_TOTAL_TIME_RUNNING
    | PERF_FORMAT_ID
    | PERF_FORMAT_GROUP
    | PERF_FORMAT_LOST;

const PERF_ATTR_MIN: usize = 64;
const PERF_ATTR_MAX: usize = 136;

const PERF_FLAG_FD_NO_GROUP: u64 = 1 << 0;
const PERF_FLAG_FD_OUTPUT: u64 = 1 << 1;
const PERF_FLAG_PID_CGROUP: u64 = 1 << 2;
const PERF_FLAG_FD_CLOEXEC: u64 = 1 << 3;
const PERF_FLAGS_KNOWN: u64 = PERF_FLAG_FD_NO_GROUP
    | PERF_FLAG_FD_OUTPUT
    | PERF_FLAG_PID_CGROUP
    | PERF_FLAG_FD_CLOEXEC;

const PERF_EVENT_IOC_ENABLE: u32 = 0x2400;
const PERF_EVENT_IOC_DISABLE: u32 = 0x2401;
const PERF_EVENT_IOC_REFRESH: u32 = 0x2402;
const PERF_EVENT_IOC_RESET: u32 = 0x2403;
const PERF_EVENT_IOC_PERIOD: u32 = 0x4008_2404;
const PERF_EVENT_IOC_SET_OUTPUT: u32 = 0x2405;
const PERF_EVENT_IOC_SET_FILTER: u32 = 0x4004_2406;
const PERF_EVENT_IOC_ID: u32 = 0x8008_2407;
const PERF_EVENT_IOC_SET_BPF: u32 = 0x4004_2408;
const PERF_EVENT_IOC_PAUSE_OUTPUT: u32 = 0x4004_2409;
const PERF_EVENT_IOC_QUERY_BPF: u32 = 0xc004_240a;
const PERF_EVENT_IOC_MODIFY_ATTRIBUTES: u32 = 0x4004_240b;
const PERF_IOC_FLAG_GROUP: u64 = 1;

// Attribute flag bits in `struct perf_event_attr.flags`.
const A_DISABLED: u64 = 1 << 0;
const A_INHERIT: u64 = 1 << 1;
const A_PINNED: u64 = 1 << 2;
const A_EXCLUSIVE: u64 = 1 << 3;
const A_EXCLUDE_USER: u64 = 1 << 4;
const A_EXCLUDE_KERNEL: u64 = 1 << 5;
const A_EXCLUDE_HV: u64 = 1 << 6;
const A_EXCLUDE_IDLE: u64 = 1 << 7;
const A_FREQ: u64 = 1 << 10;
const A_ENABLE_ON_EXEC: u64 = 1 << 12;
const A_WATERMARK: u64 = 1 << 14;
const A_EXCLUDE_CALLCHAIN_KERNEL: u64 = 1 << 21;
const A_EXCLUDE_CALLCHAIN_USER: u64 = 1 << 22;
const A_INHERIT_THREAD: u64 = 1 << 35;
const A_REMOVE_ON_EXEC: u64 = 1 << 36;

/// Bits this implementation interprets.  Every other bit asks for a record
/// class (mmap/comm/task/context-switch/...), sampling, or a feature this
/// counting-only subsystem does not implement; those are refused explicitly.
const A_SUPPORTED: u64 = A_DISABLED
    | A_INHERIT
    | A_PINNED
    | A_EXCLUSIVE
    | A_EXCLUDE_USER
    | A_EXCLUDE_KERNEL
    | A_EXCLUDE_HV
    | A_EXCLUDE_IDLE
    | A_EXCLUDE_CALLCHAIN_KERNEL
    | A_EXCLUDE_CALLCHAIN_USER;

// Error numbers (Linux x86_64).
const ESRCH: i32 = -3;
const ENOENT: i32 = -2;
const EBADF: i32 = -9;
const EFAULT: i32 = -14;
const EINVAL: i32 = -22;
const ENOSPC: i32 = -28;
const EOPNOTSUPP: i32 = -95;
const EACCES: i32 = -13;
const ENFILE: i32 = -23;
const E2BIG: i32 = -7;

const TARGET_NONE: u8 = 0;
const TARGET_TASK: u8 = 1;
const TARGET_CPU: u8 = 2;

/// Event classes.  Software events are computed from existing task/per-CPU
/// accounting.  Hardware events are programmed on a real PMU only.
const CLASS_SOFTWARE: u8 = 1;
const CLASS_HARDWARE: u8 = 2;

pub const PERF_MAX_EVENTS: usize = 256;
pub const PERF_MAX_SHADOWS: usize = 256;
pub const PERF_MAX_GROUP: usize = 16;

// ---------------------------------------------------------------------------
// Event and inherited-shadow state
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct PerfEvent {
    used: bool,
    /// Generation of this table slot; a group member keeps the leader's
    /// generation so a recycled slot can never be mistaken for its leader.
    gen: u32,
    id: u64,
    class: u8,
    config: u64,
    read_format: u64,
    inherit: bool,
    exclude_user: bool,
    exclude_kernel: bool,
    exclude_idle: bool,

    target_kind: u8,
    target_slot: u32,
    target_tid: u32,
    target_gen: u32,
    /// -1 for "any CPU"; otherwise the event only counts while the target
    /// task is pinned to, or the per-CPU event lives on, this CPU.
    target_cpu: i32,

    /// Group leader table index and generation; self for a lone event.
    leader: u16,
    leader_gen: u32,
    is_leader: bool,
    members: [u16; PERF_MAX_GROUP],
    nmembers: u16,
    fd_closed: bool,

    /// Counting state for software events: `acc` is the frozen total since the
    /// last reset, `base` is the source value at the last enable/reset.
    acc: u64,
    base: u64,
    enabled: bool,
    target_dead: bool,

    /// `time_enabled` / `time_running` accounting since reset, in ns.
    enabled_ns: u64,
    running_ns: u64,
    last_ms: u64,
    last_run: u64,

    /// Hardware assignment (0 = none, 1 = GP, 2 = fixed) and MSR index.
    hw_kind: u8,
    hw_counter: u8,
    hw_sel: u64,
    hw_running: bool,
    hw_running_cpu: u8,
    hw_acc: u64,
    hw_last: u64,
}

impl PerfEvent {
    const fn new() -> Self {
        PerfEvent {
            used: false,
            gen: 0,
            id: 0,
            class: 0,
            config: 0,
            read_format: 0,
            inherit: false,
            exclude_user: false,
            exclude_kernel: false,
            exclude_idle: false,
            target_kind: TARGET_NONE,
            target_slot: 0,
            target_tid: 0,
            target_gen: 0,
            target_cpu: -1,
            leader: 0,
            leader_gen: 0,
            is_leader: false,
            members: [0; PERF_MAX_GROUP],
            nmembers: 0,
            fd_closed: false,
            acc: 0,
            base: 0,
            enabled: false,
            target_dead: false,
            enabled_ns: 0,
            running_ns: 0,
            last_ms: 0,
            last_run: 0,
            hw_kind: 0,
            hw_counter: 0,
            hw_sel: 0,
            hw_running: false,
            hw_running_cpu: 0,
            hw_acc: 0,
            hw_last: 0,
        }
    }
}

/// One inherited child counter.  Shadows have no descriptor: the parent's
/// `read(2)` folds every shadow of the same root event into its value.  A
/// shadow is frozen when its task is reaped so the final count survives slot
/// reuse.
#[derive(Clone, Copy)]
struct Shadow {
    used: bool,
    root: u16,
    root_gen: u32,
    target_slot: u32,
    target_tid: u32,
    target_gen: u32,
    target_cpu: i32,
    acc: u64,
    base: u64,
    enabled: bool,
    dead: bool,
}

impl Shadow {
    const fn new() -> Self {
        Shadow {
            used: false,
            root: 0,
            root_gen: 0,
            target_slot: 0,
            target_tid: 0,
            target_gen: 0,
            target_cpu: -1,
            acc: 0,
            base: 0,
            enabled: false,
            dead: false,
        }
    }
}

static PERF_LOCK: IrqSpinLock = IrqSpinLock::new();
static mut EVENTS: [PerfEvent; PERF_MAX_EVENTS] =
    [PerfEvent::new(); PERF_MAX_EVENTS];
static mut SHADOWS: [Shadow; PERF_MAX_SHADOWS] =
    [Shadow::new(); PERF_MAX_SHADOWS];
static NEXT_GEN: AtomicU64 = AtomicU64::new(1);
static NEXT_ID: AtomicU64 = AtomicU64::new(1);
/// Nonzero while any hardware event exists, so the scheduler hot path pays one
/// relaxed load when perf hardware is unused (always on QEMU TCG).
static HW_EVENTS: AtomicU64 = AtomicU64::new(0);

// ---------------------------------------------------------------------------
// PMU detection
// ---------------------------------------------------------------------------

const MSR_PERFEVTSEL0: u32 = 0x186;
const MSR_PMC0: u32 = 0xC1;
const MSR_FIXED_CTR_CTRL: u32 = 0x38D;
const MSR_PERF_GLOBAL_CTRL: u32 = 0x38F;
const MSR_FIXED_CTR0: u32 = 0x309;

const PMU_PRESENT: u64 = 1 << 0;
static PMU_INFO: AtomicU64 = AtomicU64::new(0);

fn cpuid_leaf_a() -> Option<(u8, u8, u8, u8)> {
    unsafe {
        let max = core::arch::x86_64::__cpuid(0).eax;
        if max < 0x0A {
            return None;
        }
        let r = core::arch::x86_64::__cpuid(0x0A);
        let version = (r.eax & 0xff) as u8;
        let ngp = (r.ebx & 0xff) as u8;
        let nfixed = (r.edx & 0x1f) as u8;
        let width = ((r.ebx >> 8) & 0xff) as u8;
        Some((version, ngp, nfixed, width))
    }
}

fn counter_mask(width: u8) -> u64 {
    let w = if width == 0 { 48 } else { width as u32 };
    if w >= 64 {
        u64::MAX
    } else {
        (1u64 << w) - 1
    }
}

/// Exercise fixed counter 0 for a handful of instructions.  CPUID can claim a
/// PMU that the virtual machine does not actually emulate; a zero delta means
/// the counter is not real and hardware events must keep returning ENOENT.
unsafe fn pmu_selftest(nfixed: u8) -> bool {
    if nfixed == 0 {
        return false;
    }
    let saved_ctr = cpu::rdmsr(MSR_FIXED_CTR0);
    cpu::wrmsr(MSR_PERF_GLOBAL_CTRL, 0);
    cpu::wrmsr(MSR_FIXED_CTR_CTRL, 0);
    cpu::wrmsr(MSR_FIXED_CTR0, 0);
    // FIXED_CTR0: OS-only enable (bit 0); global ctrl fixed-counter 0 (bit 32).
    cpu::wrmsr(MSR_FIXED_CTR_CTRL, 0x1);
    cpu::wrmsr(MSR_PERF_GLOBAL_CTRL, 1u64 << 32);
    let before = cpu::rdmsr(MSR_FIXED_CTR0);
    let mut sink = 0u64;
    for i in 0..4096u64 {
        sink = sink.wrapping_add(i).rotate_left(7);
    }
    core::hint::black_box(sink);
    let after = cpu::rdmsr(MSR_FIXED_CTR0);
    // Leave the PMU disabled and owned by this kernel; event programming
    // restores only the counter values it needs.
    cpu::wrmsr(MSR_PERF_GLOBAL_CTRL, 0);
    cpu::wrmsr(MSR_FIXED_CTR_CTRL, 0);
    cpu::wrmsr(MSR_FIXED_CTR0, saved_ctr);
    after.wrapping_sub(before) != 0
}

/// Called once on the BSP before user tasks start.  Leaves all counters
/// disabled; event programming owns the PMU after this point.
pub fn init() {
    let Some((version, ngp, nfixed, width)) = cpuid_leaf_a() else {
        PMU_INFO.store(0, Ordering::Relaxed);
        return;
    };
    let mut info = ((version as u64) << 8)
        | ((ngp as u64) << 16)
        | ((nfixed as u64) << 24)
        | ((width as u64) << 32);
    // Version 0 is the architectural "no PMU" encoding.  QEMU TCG reports
    // exactly this leaf; hardware events must then fail with ENOENT.
    if version == 0 || (ngp == 0 && nfixed == 0) {
        PMU_INFO.store(info, Ordering::Relaxed);
        return;
    }
    let real = unsafe { pmu_selftest(nfixed) };
    if !real {
        PMU_INFO.store(info, Ordering::Relaxed);
        return;
    }
    info |= PMU_PRESENT;
    PMU_INFO.store(info, Ordering::Relaxed);
    crate::kprintln!(
        "  perf: architectural PMU v{} ({} GP / {} fixed counters, {} bit)",
        version,
        ngp,
        nfixed,
        width
    );
}

pub fn pmu_present() -> bool {
    PMU_INFO.load(Ordering::Relaxed) & PMU_PRESENT != 0
}

// ---------------------------------------------------------------------------
// Task / CPU source accounting
// ---------------------------------------------------------------------------

unsafe fn task_slot_matches(slot: u32, tid: u32, gen: u32) -> *mut sched::Task {
    match sched::task_mut(slot) {
        Some(t) if (*t).used != 0 && (*t).tid == tid && (*t).group_gen == gen => t,
        _ => core::ptr::null_mut(),
    }
}

fn task_on_cpu_match(t: *mut sched::Task, cpu_filter: i32) -> bool {
    if cpu_filter < 0 {
        return true;
    }
    unsafe { (*t).pinned_cpu == cpu_filter as i8 }
}

/// Task clock in nanoseconds from the 1 kHz PIT split.  The kernel does not
/// run a high-resolution per-task sched_clock, so the honest resolution is
/// 1 ms and the number is derived from real delivered timer ticks, not a
/// synthetic constant.
unsafe fn task_clock_ns(
    t: *mut sched::Task,
    exclude_user: bool,
    exclude_kernel: bool,
) -> u64 {
    let user = if exclude_user { 0 } else { (*t).user_ticks };
    let sys = if exclude_kernel { 0 } else { (*t).sys_ticks };
    user.saturating_add(sys).saturating_mul(1_000_000)
}

fn per_cpu_source(
    kind: u64,
    cpu: u32,
    exclude_user: bool,
    exclude_kernel: bool,
    exclude_idle: bool,
) -> u64 {
    let pc = smp::cpu_of(cpu as usize);
    let ticks = pc.ticks.load(Ordering::Relaxed);
    let task_ticks = pc.task_ticks.load(Ordering::Relaxed);
    let user = pc.user_ticks.load(Ordering::Relaxed);
    let sys = pc.sys_ticks.load(Ordering::Relaxed);
    let idle = ticks.saturating_sub(task_ticks);
    let filtered = |all: u64, user: u64, sys: u64, idle: u64| -> u64 {
        match (exclude_user, exclude_kernel, exclude_idle) {
            (true, true, _) => 0,
            (true, false, true) => sys,
            (true, false, false) => sys.saturating_add(idle),
            (false, true, true) => user,
            (false, true, false) => user.saturating_add(idle),
            (false, false, true) => all.saturating_sub(idle),
            (false, false, false) => all,
        }
    };
    match kind {
        PERF_COUNT_SW_CPU_CLOCK => filtered(ticks, user, sys, idle).saturating_mul(1_000_000),
        PERF_COUNT_SW_TASK_CLOCK => filtered(task_ticks, user, sys, 0).saturating_mul(1_000_000),
        PERF_COUNT_SW_PAGE_FAULTS => pc.page_faults.load(Ordering::Relaxed),
        PERF_COUNT_SW_PAGE_FAULTS_MIN => pc.minor_faults.load(Ordering::Relaxed),
        PERF_COUNT_SW_PAGE_FAULTS_MAJ => pc.major_faults.load(Ordering::Relaxed),
        PERF_COUNT_SW_CONTEXT_SWITCHES => pc.switches.load(Ordering::Relaxed),
        PERF_COUNT_SW_CPU_MIGRATIONS => pc.migrations.load(Ordering::Relaxed),
        _ => 0,
    }
}

unsafe fn software_source(e: &PerfEvent) -> u64 {
    match e.target_kind {
        TARGET_CPU => per_cpu_source(
            e.config,
            e.target_cpu.max(0) as u32,
            e.exclude_user,
            e.exclude_kernel,
            e.exclude_idle,
        ),
        TARGET_TASK => {
            let t = task_slot_matches(e.target_slot, e.target_tid, e.target_gen);
            if t.is_null() {
                return e.acc;
            }
            match e.config {
                PERF_COUNT_SW_CPU_CLOCK | PERF_COUNT_SW_TASK_CLOCK => {
                    task_clock_ns(t, e.exclude_user, e.exclude_kernel)
                }
                PERF_COUNT_SW_PAGE_FAULTS => (*t).min_flt.saturating_add((*t).maj_flt),
                PERF_COUNT_SW_PAGE_FAULTS_MIN => (*t).min_flt,
                PERF_COUNT_SW_PAGE_FAULTS_MAJ => (*t).maj_flt,
                PERF_COUNT_SW_CONTEXT_SWITCHES => (*t).nvcsw.saturating_add((*t).nivcsw),
                PERF_COUNT_SW_CPU_MIGRATIONS => (*t).migrations,
                PERF_COUNT_SW_ALIGNMENT_FAULTS
                | PERF_COUNT_SW_EMULATION_FAULTS
                | PERF_COUNT_SW_DUMMY => 0,
                _ => 0,
            }
        }
        _ => 0,
    }
}

unsafe fn task_running_ns(e: &PerfEvent) -> u64 {
    match e.target_kind {
        TARGET_TASK => {
            let t = task_slot_matches(e.target_slot, e.target_tid, e.target_gen);
            if t.is_null() {
                0
            } else {
                task_clock_ns(t, false, false)
            }
        }
        _ => 0,
    }
}

// ---------------------------------------------------------------------------
// Time accounting
// ---------------------------------------------------------------------------

fn now_ms() -> u64 {
    crate::pit::uptime_ms()
}

unsafe fn refresh_times(e: &mut PerfEvent) {
    if !e.enabled || e.target_dead {
        return;
    }
    let ms = now_ms();
    if ms > e.last_ms {
        e.enabled_ns = e
            .enabled_ns
            .saturating_add(ms.saturating_sub(e.last_ms).saturating_mul(1_000_000));
        e.last_ms = ms;
    }
    if e.target_kind == TARGET_TASK {
        let run = task_running_ns(e);
        if run > e.last_run {
            e.running_ns = e.running_ns.saturating_add(run - e.last_run);
        }
        e.last_run = e.last_run.max(run);
    } else if e.target_kind == TARGET_CPU {
        e.running_ns = e.enabled_ns;
    }
}

unsafe fn start_event(e: &mut PerfEvent) {
    if e.enabled {
        return;
    }
    e.enabled = true;
    e.last_ms = now_ms();
    e.base = if e.class == CLASS_SOFTWARE {
        software_source(e)
    } else {
        0
    };
    e.last_run = if e.target_kind == TARGET_TASK {
        task_running_ns(e)
    } else {
        0
    };
    if e.class == CLASS_HARDWARE {
        hw_start(e);
    }
}

unsafe fn stop_event(e: &mut PerfEvent) {
    if !e.enabled {
        return;
    }
    refresh_times(e);
    if e.class == CLASS_SOFTWARE {
        let now = software_source(e);
        if now > e.base {
            e.acc = e.acc.saturating_add(now - e.base);
        }
    } else {
        hw_stop(e);
    }
    e.enabled = false;
    e.base = 0;
}

unsafe fn reset_event(e: &mut PerfEvent) {
    if e.class == CLASS_HARDWARE {
        hw_stop(e);
    }
    e.acc = 0;
    e.hw_acc = 0;
    e.enabled_ns = 0;
    e.running_ns = 0;
    e.last_ms = now_ms();
    e.last_run = if e.target_kind == TARGET_TASK {
        task_running_ns(e)
    } else {
        0
    };
    e.base = if e.enabled && e.class == CLASS_SOFTWARE {
        software_source(e)
    } else {
        0
    };
    if e.enabled && e.class == CLASS_HARDWARE {
        hw_start(e);
    }
}

unsafe fn freeze_event(e: &mut PerfEvent) {
    if e.target_dead {
        return;
    }
    if e.enabled {
        refresh_times(e);
        if e.class == CLASS_SOFTWARE {
            let now = software_source(e);
            if now > e.base {
                e.acc = e.acc.saturating_add(now - e.base);
            }
        } else {
            hw_stop(e);
        }
        e.enabled = false;
        e.base = 0;
    }
    e.target_dead = true;
}

// ---------------------------------------------------------------------------
// Hardware programming (real PMU only)
// ---------------------------------------------------------------------------

fn hw_ngp() -> u8 {
    ((PMU_INFO.load(Ordering::Relaxed) >> 16) & 0xff) as u8
}

fn hw_nfixed() -> u8 {
    ((PMU_INFO.load(Ordering::Relaxed) >> 24) & 0xff) as u8
}

fn hw_width() -> u8 {
    ((PMU_INFO.load(Ordering::Relaxed) >> 32) & 0xff) as u8
}

/// Running-counter bitmaps for CPU 0.  Only the BSP programs perf MSRs in
/// this bounded implementation, so these are plain atomics guarded by
/// `PERF_LOCK`; no per-CPU copy is needed.
static HW_GP_MASK: AtomicU64 = AtomicU64::new(0);
static HW_FIXED_MASK: AtomicU64 = AtomicU64::new(0);
static HW_FIXED_CTRL: AtomicU64 = AtomicU64::new(0);

unsafe fn hw_read_counter(e: &PerfEvent) -> u64 {
    let raw = if e.hw_kind == 2 {
        cpu::rdmsr(MSR_FIXED_CTR0 + e.hw_counter as u32)
    } else {
        cpu::rdmsr(MSR_PMC0 + e.hw_counter as u32)
    };
    raw & counter_mask(hw_width())
}

unsafe fn hw_update_global() {
    let gp = HW_GP_MASK.load(Ordering::Relaxed);
    let fixed = HW_FIXED_MASK.load(Ordering::Relaxed);
    let fixed_ctrl = HW_FIXED_CTRL.load(Ordering::Relaxed);
    if hw_nfixed() > 0 {
        cpu::wrmsr(MSR_FIXED_CTR_CTRL, fixed_ctrl);
    }
    cpu::wrmsr(MSR_PERF_GLOBAL_CTRL, gp | (fixed << 32));
}

unsafe fn hw_accumulate(e: &mut PerfEvent) {
    if !e.hw_running || e.hw_running_cpu as usize != smp::cpu_index() {
        return;
    }
    let raw = hw_read_counter(e);
    let delta = raw.wrapping_sub(e.hw_last) & counter_mask(hw_width());
    e.hw_acc = e.hw_acc.saturating_add(delta);
    e.hw_last = raw;
}

unsafe fn hw_start(e: &mut PerfEvent) {
    if e.hw_kind == 0 || e.hw_running {
        return;
    }
    // All hardware events are BSP-only in this bounded implementation.  The
    // scheduler pins Linux tasks to CPU 0 and MSR programming on a remote CPU
    // would need an IPI this design does not have.
    if smp::cpu_index() != 0 || e.hw_running_cpu != 0 {
        return;
    }
    // A per-task counter is only meaningful while that task is the running
    // context on this CPU.  Switching is the save/restore point; enabling a
    // blocked task leaves it programmed for its next switch-in.
    if e.target_kind == TARGET_TASK {
        let t = task_slot_matches(e.target_slot, e.target_tid, e.target_gen);
        if t.is_null() || (*t).on_cpu != 0 || sched::current() != t {
            return;
        }
    }
    if e.hw_kind == 2 {
        let idx = e.hw_counter as u32;
        let mut bits = 0u64;
        if !e.exclude_kernel {
            bits |= 1; // OS
        }
        if !e.exclude_user {
            bits |= 2; // USR
        }
        HW_FIXED_CTRL.fetch_and(!(0xfu64 << (idx * 4)), Ordering::Relaxed);
        HW_FIXED_CTRL.fetch_or(bits << (idx * 4), Ordering::Relaxed);
        HW_FIXED_MASK.fetch_or(1u64 << idx, Ordering::Relaxed);
        cpu::wrmsr(MSR_FIXED_CTR0 + idx, 0);
    } else {
        // USR/OS/EN; no interrupt, edge, invert or any-thread bits.
        let mut sel = e.hw_sel & 0xffff;
        sel |= 1 << 22; // EN
        if !e.exclude_kernel {
            sel |= 1 << 17; // OS
        }
        if !e.exclude_user {
            sel |= 1 << 16; // USR
        }
        cpu::wrmsr(MSR_PERFEVTSEL0 + e.hw_counter as u32, sel);
        cpu::wrmsr(MSR_PMC0 + e.hw_counter as u32, 0);
        HW_GP_MASK.fetch_or(1u64 << e.hw_counter as u32, Ordering::Relaxed);
    }
    e.hw_last = 0;
    e.hw_running = true;
    e.hw_running_cpu = 0;
    hw_update_global();
}

unsafe fn hw_stop(e: &mut PerfEvent) {
    if !e.hw_running {
        return;
    }
    if e.hw_running_cpu as usize == smp::cpu_index() {
        hw_accumulate(e);
    }
    if e.hw_kind == 2 {
        let idx = e.hw_counter as u32;
        HW_FIXED_MASK.fetch_and(!(1u64 << idx), Ordering::Relaxed);
        HW_FIXED_CTRL.fetch_and(!(0xfu64 << (idx * 4)), Ordering::Relaxed);
        cpu::wrmsr(MSR_FIXED_CTR0 + idx, 0);
    } else {
        HW_GP_MASK.fetch_and(!(1u64 << e.hw_counter as u32), Ordering::Relaxed);
        cpu::wrmsr(MSR_PMC0 + e.hw_counter as u32, 0);
    }
    e.hw_running = false;
    hw_update_global();
}

fn hw_event_sel(config: u64) -> Option<(u8, u64)> {
    // Returns (preferred counter kind, PERFEVTSEL event-select/umask).
    // Fixed counters are used for the three architectural events they cover.
    let fixed = hw_nfixed();
    match config {
        PERF_COUNT_HW_INSTRUCTIONS if fixed >= 1 => Some((2, 0)),
        PERF_COUNT_HW_CPU_CYCLES if fixed >= 2 => Some((2, 1)),
        PERF_COUNT_HW_REF_CPU_CYCLES if fixed >= 3 => Some((2, 2)),
        // GP event select/umask pairs (Intel architectural events).
        PERF_COUNT_HW_CPU_CYCLES => Some((1, 0x003c)),
        PERF_COUNT_HW_INSTRUCTIONS => Some((1, 0x00c0)),
        PERF_COUNT_HW_CACHE_REFERENCES => Some((1, 0x4f2e)),
        PERF_COUNT_HW_CACHE_MISSES => Some((1, 0x412e)),
        PERF_COUNT_HW_BRANCH_INSTRUCTIONS => Some((1, 0x00c4)),
        PERF_COUNT_HW_BRANCH_MISSES => Some((1, 0x00c5)),
        PERF_COUNT_HW_BUS_CYCLES => Some((1, 0x013c)),
        _ => None,
    }
}

/// Map a hardware configuration to a concrete counter.  Returns
/// `(kind, counter, perevtsel)`, or `None` when no counter is free.
fn hw_assign(config: u64, _class_kind: u8, sel: u64) -> Option<(u8, u8, u64)> {
    let mut used = 0u64;
    unsafe {
        for e in EVENTS.iter() {
            if e.used && e.hw_kind != 0 {
                if e.hw_kind == 2 {
                    used |= 1u64 << (32 + e.hw_counter as u32);
                } else {
                    used |= 1u64 << e.hw_counter as u32;
                }
            }
        }
    }
    let fixed = hw_nfixed();
    let ngp = hw_ngp();
    let preferred_fixed = match config {
        PERF_COUNT_HW_INSTRUCTIONS if fixed >= 1 => Some(0u8),
        PERF_COUNT_HW_CPU_CYCLES if fixed >= 2 => Some(1u8),
        PERF_COUNT_HW_REF_CPU_CYCLES if fixed >= 3 => Some(2u8),
        _ => None,
    };
    if let Some(idx) = preferred_fixed {
        if used & (1u64 << (32 + idx as u32)) == 0 {
            return Some((2, idx, 0));
        }
    }
    // Reference cycles have no general-purpose architectural event in this
    // whitelist; do not substitute a different counter when fixed2 is busy.
    if config == PERF_COUNT_HW_REF_CPU_CYCLES {
        return None;
    }
    for idx in 0..ngp {
        if used & (1u64 << idx as u32) == 0 {
            return Some((1, idx, sel));
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Event count / shadow aggregation
// ---------------------------------------------------------------------------

unsafe fn event_count(e: &mut PerfEvent) -> u64 {
    refresh_times(e);
    if e.class == CLASS_SOFTWARE {
        if e.target_dead || !e.enabled {
            return e.acc;
        }
        if e.target_kind == TARGET_TASK {
            let t = task_slot_matches(e.target_slot, e.target_tid, e.target_gen);
            if t.is_null() {
                return e.acc;
            }
            if !task_on_cpu_match(t, e.target_cpu) {
                return e.acc;
            }
        }
        let now = software_source(e);
        e.acc.saturating_add(now.saturating_sub(e.base))
    } else {
        if e.target_dead || !e.enabled {
            return e.hw_acc;
        }
        hw_accumulate(e);
        e.hw_acc
    }
}

unsafe fn shadow_source(s: &Shadow) -> u64 {
    let t = task_slot_matches(s.target_slot, s.target_tid, s.target_gen);
    if t.is_null() || s.dead {
        return s.acc;
    }
    if !task_on_cpu_match(t, s.target_cpu) {
        return s.acc;
    }
    let root = &EVENTS[s.root as usize];
    let now = match root.config {
        PERF_COUNT_SW_CPU_CLOCK | PERF_COUNT_SW_TASK_CLOCK => {
            task_clock_ns(t, root.exclude_user, root.exclude_kernel)
        }
        PERF_COUNT_SW_PAGE_FAULTS => (*t).min_flt.saturating_add((*t).maj_flt),
        PERF_COUNT_SW_PAGE_FAULTS_MIN => (*t).min_flt,
        PERF_COUNT_SW_PAGE_FAULTS_MAJ => (*t).maj_flt,
        PERF_COUNT_SW_CONTEXT_SWITCHES => (*t).nvcsw.saturating_add((*t).nivcsw),
        PERF_COUNT_SW_CPU_MIGRATIONS => (*t).migrations,
        _ => 0,
    };
    if s.enabled {
        s.acc.saturating_add(now.saturating_sub(s.base))
    } else {
        s.acc
    }
}

unsafe fn shadow_total(root: usize) -> u64 {
    let gen = EVENTS[root].gen;
    let mut total = 0u64;
    for s in SHADOWS.iter() {
        if s.used && s.root as usize == root && s.root_gen == gen {
            total = total.saturating_add(shadow_source(s));
        }
    }
    total
}

unsafe fn start_shadows(root: usize, enabled: bool) {
    let gen = EVENTS[root].gen;
    for s in SHADOWS.iter_mut() {
        if s.used && !s.dead && s.root as usize == root && s.root_gen == gen {
            if enabled {
                let t = task_slot_matches(s.target_slot, s.target_tid, s.target_gen);
                s.base = if t.is_null() {
                    0
                } else {
                    let mut e = EVENTS[root];
                    e.target_slot = s.target_slot;
                    e.target_tid = s.target_tid;
                    e.target_gen = s.target_gen;
                    software_source(&e)
                };
                s.enabled = true;
            } else {
                let now = shadow_source(s);
                s.acc = now;
                s.base = 0;
                s.enabled = false;
            }
        }
    }
}

unsafe fn reset_shadows(root: usize) {
    let gen = EVENTS[root].gen;
    for s in SHADOWS.iter_mut() {
        if s.used && s.root as usize == root && s.root_gen == gen {
            s.acc = 0;
            s.base = 0;
            s.dead = false;
            s.enabled = EVENTS[root].enabled;
            if s.enabled {
                let t = task_slot_matches(s.target_slot, s.target_tid, s.target_gen);
                if !t.is_null() {
                    let mut e = EVENTS[root];
                    e.target_slot = s.target_slot;
                    e.target_tid = s.target_tid;
                    e.target_gen = s.target_gen;
                    s.base = software_source(&e);
                }
            }
        }
    }
}

unsafe fn add_shadow(
    root: usize,
    slot: u32,
    tid: u32,
    gen: u32,
    enabled: bool,
) -> bool {
    for i in 0..PERF_MAX_SHADOWS {
        if !SHADOWS[i].used {
            let mut s = Shadow::new();
            s.used = true;
            s.root = root as u16;
            s.root_gen = EVENTS[root].gen;
            s.target_slot = slot;
            s.target_tid = tid;
            s.target_gen = gen;
            s.target_cpu = EVENTS[root].target_cpu;
            s.enabled = enabled;
            if enabled {
                let t = task_slot_matches(slot, tid, gen);
                if !t.is_null() {
                    let mut e = EVENTS[root];
                    e.target_slot = slot;
                    e.target_tid = tid;
                    e.target_gen = gen;
                    s.base = software_source(&e);
                }
            }
            SHADOWS[i] = s;
            return true;
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Group helpers
// ---------------------------------------------------------------------------

unsafe fn leader_index(e: &PerfEvent) -> usize {
    let i = e.leader as usize;
    if i < PERF_MAX_EVENTS && EVENTS[i].used && EVENTS[i].gen == e.leader_gen {
        i
    } else {
        PERF_MAX_EVENTS
    }
}

unsafe fn remove_member(leader: usize, member: usize) {
    if leader >= PERF_MAX_EVENTS || member >= PERF_MAX_EVENTS {
        return;
    }
    let n = EVENTS[leader].nmembers as usize;
    let mut out = 0usize;
    for i in 0..n {
        let m = EVENTS[leader].members[i] as usize;
        if m != member {
            EVENTS[leader].members[out] = EVENTS[leader].members[i];
            out += 1;
        }
    }
    for i in out..n {
        EVENTS[leader].members[i] = 0;
    }
    EVENTS[leader].nmembers = out as u16;
}

unsafe fn free_event(i: usize) {
    if i >= PERF_MAX_EVENTS || !EVENTS[i].used {
        return;
    }
    if EVENTS[i].is_leader {
        for k in 0..EVENTS[i].nmembers as usize {
            let m = EVENTS[i].members[k] as usize;
            if m < PERF_MAX_EVENTS && EVENTS[m].used {
                // A member without its leader cannot be read as a group; keep
                // it readable as a single event.
                EVENTS[m].is_leader = true;
                EVENTS[m].leader = m as u16;
                EVENTS[m].leader_gen = EVENTS[m].gen;
                EVENTS[m].fd_closed = false;
                EVENTS[m].nmembers = 0;
            }
        }
    } else {
        let l = leader_index(&EVENTS[i]);
        if l < PERF_MAX_EVENTS {
            remove_member(l, i);
            if EVENTS[l].fd_closed && EVENTS[l].nmembers == 0 {
                free_event(l);
            }
        }
    }
    let gen = EVENTS[i].gen;
    for s in SHADOWS.iter_mut() {
        if s.used && s.root as usize == i && s.root_gen == gen {
            *s = Shadow::new();
        }
    }
    if EVENTS[i].hw_kind != 0 {
        hw_stop(&mut EVENTS[i]);
        HW_EVENTS.fetch_sub(1, Ordering::Relaxed);
    }
    EVENTS[i] = PerfEvent::new();
}

unsafe fn group_members(leader: usize, out: &mut [usize; PERF_MAX_GROUP]) -> usize {
    out[0] = leader;
    let n = EVENTS[leader].nmembers as usize;
    for i in 0..n {
        out[i + 1] = EVENTS[leader].members[i] as usize;
    }
    n + 1
}

// ---------------------------------------------------------------------------
// FD lifecycle hooks
// ---------------------------------------------------------------------------

/// Release the event object behind a perf descriptor.  Called by
/// `fdtable::release_kind` when the last reference on an open description is
/// dropped (close, dup teardown, exec CLOEXEC, exit).
pub unsafe fn release(id: u16) {
    let i = id as usize;
    let _g = PERF_LOCK.lock();
    if i >= PERF_MAX_EVENTS || !EVENTS[i].used {
        return;
    }
    if EVENTS[i].is_leader {
        stop_event(&mut EVENTS[i]);
        EVENTS[i].fd_closed = true;
        if EVENTS[i].nmembers == 0 {
            free_event(i);
        }
    } else {
        stop_event(&mut EVENTS[i]);
        free_event(i);
    }
}

/// Copy `inherit=1` events to a freshly forked/cloned child.  Called after the
/// child task exists but before it can be scheduled.
pub unsafe fn fork_inherit(parent: *mut sched::Task, child: *mut sched::Task) {
    if parent.is_null() || child.is_null() {
        return;
    }
    let pslot = (*parent).id;
    let pgen = (*parent).group_gen;
    let cslot = (*child).id;
    let ctid = (*child).tid;
    let cgen = (*child).group_gen;
    let _g = PERF_LOCK.lock();
    // Root events opened on the forking task.
    for i in 0..PERF_MAX_EVENTS {
        if !EVENTS[i].used || EVENTS[i].class != CLASS_SOFTWARE {
            continue;
        }
        if !EVENTS[i].inherit
            || EVENTS[i].target_kind != TARGET_TASK
            || EVENTS[i].target_slot != pslot
            || EVENTS[i].target_gen != pgen
        {
            continue;
        }
        let enabled = EVENTS[i].enabled;
        let _ = add_shadow(i, cslot, ctid, cgen, enabled);
    }
    // Shadows propagate to grandchildren: a child that inherited a counter
    // passes the same root event to its own children.
    for si in 0..PERF_MAX_SHADOWS {
        if !SHADOWS[si].used || SHADOWS[si].dead {
            continue;
        }
        if SHADOWS[si].target_slot != pslot || SHADOWS[si].target_gen != pgen {
            continue;
        }
        let root = SHADOWS[si].root as usize;
        if root >= PERF_MAX_EVENTS || !EVENTS[root].used {
            continue;
        }
        let enabled = SHADOWS[si].enabled;
        let _ = add_shadow(root, cslot, ctid, cgen, enabled);
    }
}

/// Freeze any event/shadow attached to a task being released.  Called from
/// `sched::finalize_reap` while the task's accounting fields are still valid.
pub unsafe fn task_reaped(slot: u32, gen: u32) {
    let _g = PERF_LOCK.lock();
    for i in 0..PERF_MAX_EVENTS {
        if EVENTS[i].used
            && EVENTS[i].target_kind == TARGET_TASK
            && EVENTS[i].target_slot == slot
            && EVENTS[i].target_gen == gen
        {
            freeze_event(&mut EVENTS[i]);
        }
    }
    for s in SHADOWS.iter_mut() {
        if s.used && !s.dead && s.target_slot == slot && s.target_gen == gen {
            let now = shadow_source(s);
            s.acc = now;
            s.base = 0;
            s.enabled = false;
            s.dead = true;
        }
    }
}

// ---------------------------------------------------------------------------
// Scheduler hooks for hardware counter save/restore
// ---------------------------------------------------------------------------

pub fn hw_active() -> bool {
    HW_EVENTS.load(Ordering::Relaxed) != 0
}

/// Accumulate and disable the outgoing task's hardware counters, then program
/// the incoming task's counters.  This is the MSR save/restore point for
/// per-task hardware events; CPU-wide counters are left running.
pub unsafe fn switch_out(prev: *mut sched::Task, _cpu: usize) {
    if !hw_active() || prev.is_null() {
        return;
    }
    let _g = PERF_LOCK.lock();
    for e in EVENTS.iter_mut() {
        if e.used
            && e.class == CLASS_HARDWARE
            && e.hw_running
            && e.target_kind == TARGET_TASK
            && e.target_slot == (*prev).id
            && e.target_gen == (*prev).group_gen
        {
            hw_stop(e);
        }
    }
}

pub unsafe fn switch_in(next: *mut sched::Task, cpu: usize) {
    if !hw_active() || next.is_null() || cpu != 0 {
        return;
    }
    let _g = PERF_LOCK.lock();
    for e in EVENTS.iter_mut() {
        if e.used
            && e.class == CLASS_HARDWARE
            && e.enabled
            && !e.hw_running
            && e.target_kind == TARGET_TASK
            && e.target_slot == (*next).id
            && e.target_gen == (*next).group_gen
        {
            hw_start(e);
        }
    }
}

// ---------------------------------------------------------------------------
// perf_event_open
// ---------------------------------------------------------------------------

struct Attr {
    type_: u32,
    config: u64,
    sample_period: u64,
    sample_type: u64,
    read_format: u64,
    flags: u64,
    wakeup_events: u32,
    config1: u64,
    config2: u64,
    config3: u64,
    branch_sample_type: u64,
    sample_regs_user: u64,
    sample_regs_intr: u64,
    aux_watermark: u32,
    aux_sample_size: u32,
    sig_data: u64,
    clockid: i32,
}

fn rd_u32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(b[off..off + 4].try_into().unwrap())
}

fn rd_u64(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(b[off..off + 8].try_into().unwrap())
}

unsafe fn read_attr(pml4: u64, ptr: u64) -> Result<Attr, i32> {
    if ptr == 0 {
        return Err(EFAULT);
    }
    let mut hdr = [0u8; 8];
    crate::linux::copy_from_user(pml4, ptr, &mut hdr)?;
    let size = rd_u32(&hdr, 4) as usize;
    if size < PERF_ATTR_MIN {
        return Err(EINVAL);
    }
    if size > PERF_ATTR_MAX {
        return Err(E2BIG);
    }
    let mut b = [0u8; PERF_ATTR_MAX];
    crate::linux::copy_from_user(pml4, ptr, &mut b[..size])?;
    Ok(Attr {
        type_: rd_u32(&b, 0),
        config: rd_u64(&b, 8),
        sample_period: rd_u64(&b, 16),
        sample_type: rd_u64(&b, 24),
        read_format: rd_u64(&b, 32),
        flags: rd_u64(&b, 40),
        wakeup_events: rd_u32(&b, 48),
        config1: if size >= 72 { rd_u64(&b, 56) } else { 0 },
        config2: if size >= 72 { rd_u64(&b, 64) } else { 0 },
        branch_sample_type: if size >= 80 { rd_u64(&b, 72) } else { 0 },
        sample_regs_user: if size >= 96 { rd_u64(&b, 80) } else { 0 },
        clockid: if size >= 96 {
            i32::from_le_bytes(b[92..96].try_into().unwrap())
        } else {
            0
        },
        sample_regs_intr: if size >= 104 { rd_u64(&b, 96) } else { 0 },
        aux_watermark: if size >= 112 { rd_u32(&b, 104) } else { 0 },
        aux_sample_size: if size >= 120 { rd_u32(&b, 112) } else { 0 },
        sig_data: if size >= 128 { rd_u64(&b, 120) } else { 0 },
        config3: if size >= 136 { rd_u64(&b, 128) } else { 0 },
    })
}

fn attr_validate(a: &Attr) -> Result<(u8, u64, u64), i32> {
    if a.read_format & !PERF_FORMAT_KNOWN != 0 {
        return Err(EINVAL);
    }
    if a.flags & !A_SUPPORTED != 0 {
        return Err(EOPNOTSUPP);
    }
    // Sampling, record-stream and exec-enable requests are outside the
    // counting-only contract.  Refusing them is what lets mmap honestly
    // return EOPNOTSUPP instead of a ring that never receives records.
    if a.sample_period != 0
        || a.sample_type != 0
        || a.flags & A_FREQ != 0
        || a.wakeup_events != 0
        || a.config1 != 0
        || a.config2 != 0
        || a.config3 != 0
        || a.branch_sample_type != 0
        || a.sample_regs_user != 0
        || a.sample_regs_intr != 0
        || a.aux_watermark != 0
        || a.aux_sample_size != 0
        || a.sig_data != 0
        || a.clockid != 0
        || a.flags & A_ENABLE_ON_EXEC != 0
        || a.flags & A_WATERMARK != 0
        || a.flags & A_INHERIT_THREAD != 0
        || a.flags & A_REMOVE_ON_EXEC != 0
    {
        return Err(EOPNOTSUPP);
    }
    match a.type_ {
        PERF_TYPE_SOFTWARE => {
            if a.config >= PERF_COUNT_SW_MAX {
                return Err(ENOENT);
            }
            if a.config == PERF_COUNT_SW_BPF_OUTPUT
                || a.config == PERF_COUNT_SW_CGROUP_SWITCHES
            {
                return Err(EOPNOTSUPP);
            }
            Ok((CLASS_SOFTWARE, a.config, 0))
        }
        PERF_TYPE_HARDWARE => {
            if !pmu_present() {
                // Linux's no-PMU answer: the event type is not supported.
                return Err(ENOENT);
            }
            let Some((class_kind, sel)) = hw_event_sel(a.config) else {
                return Err(ENOENT);
            };
            Ok((CLASS_HARDWARE, a.config, sel | ((class_kind as u64) << 32)))
        }
        PERF_TYPE_RAW => {
            if !pmu_present() {
                return Err(ENOENT);
            }
            if a.config & !0xffff != 0 {
                return Err(EOPNOTSUPP);
            }
            Ok((CLASS_HARDWARE, a.config, (a.config & 0xffff) | (1u64 << 32)))
        }
        PERF_TYPE_TRACEPOINT | PERF_TYPE_HW_CACHE | PERF_TYPE_BREAKPOINT => Err(ENOENT),
        _ => Err(ENOENT),
    }
}

unsafe fn find_target(pid: i32, cpu: i32) -> Result<(u8, u32, u32, u32, i32), i32> {
    let cur = sched::current();
    if cur.is_null() {
        return Err(ESRCH);
    }
    if pid == -1 && cpu < 0 {
        return Err(EINVAL);
    }
    if pid < -1 {
        return Err(ESRCH);
    }
    if cpu < -1 {
        return Err(EINVAL);
    }
    if cpu >= 0 && cpu as u32 >= smp::online_count() {
        return Err(EINVAL);
    }
    if pid == -1 {
        return Ok((TARGET_CPU, 0, 0, 0, cpu));
    }
    let target = if pid == 0 {
        cur
    } else {
        crate::linux::find_linux_task(pid as u32).ok_or(ESRCH)?
    };
    if target.is_null() || (*target).used == 0 {
        return Err(ESRCH);
    }
    Ok((
        TARGET_TASK,
        (*target).id,
        (*target).tid,
        (*target).group_gen,
        cpu,
    ))
}

unsafe fn resolve_group(fd: i32) -> Result<usize, i32> {
    let table = sched::peek_fdtable(sched::current());
    if table.is_null() {
        return Err(EBADF);
    }
    let open = fdtable::acquire(table, fd);
    if open.is_null() {
        return Err(EBADF);
    }
    let kind = (*open).kind;
    let id = (*open).pipe as usize;
    fdtable::open_put(open);
    if kind != FD_PERF {
        return Err(EBADF);
    }
    let _g = PERF_LOCK.lock();
    if id >= PERF_MAX_EVENTS || !EVENTS[id].used || EVENTS[id].fd_closed {
        return Err(EBADF);
    }
    if !EVENTS[id].is_leader {
        return Err(EINVAL);
    }
    Ok(id)
}

pub unsafe fn event_open(r: &crate::linux::LinuxRegs) -> i64 {
    let a = match read_attr((*sched::current()).pml4, r.rdi) {
        Ok(a) => a,
        Err(e) => return e as i64,
    };
    let (class, config, sel_pack) = match attr_validate(&a) {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    let pid = r.rsi as i32;
    let cpu = r.rdx as i32;
    let group_fd = r.r10 as i32;
    let flags = r.r8;
    if flags & !PERF_FLAGS_KNOWN != 0 {
        return EINVAL as i64;
    }
    if flags & PERF_FLAG_PID_CGROUP != 0 {
        return EOPNOTSUPP as i64;
    }
    if flags & PERF_FLAG_FD_OUTPUT != 0 {
        return EOPNOTSUPP as i64;
    }
    if flags & PERF_FLAG_FD_NO_GROUP != 0 && group_fd != -1 {
        return EINVAL as i64;
    }
    let (target_kind, target_slot, target_tid, target_gen, target_cpu) =
        match find_target(pid, cpu) {
            Ok(t) => t,
            Err(e) => return e as i64,
        };
    let cur = sched::current();
    if target_kind == TARGET_CPU {
        if !crate::linux::cap_effective(cur, caps::CAP_PERFMON)
            && !crate::linux::cap_effective(cur, caps::CAP_SYS_ADMIN)
        {
            return EACCES as i64;
        }
    } else {
        let target = sched::task_mut(target_slot).unwrap_or(core::ptr::null_mut());
        if target.is_null() {
            return ESRCH as i64;
        }
        if (*target).tgid != (*cur).tgid
            && !crate::linux::cap_effective(cur, caps::CAP_PERFMON)
            && !crate::linux::cap_effective(cur, caps::CAP_SYS_ADMIN)
            && !crate::linux::cap_effective(cur, caps::CAP_SYS_PTRACE)
        {
            return EACCES as i64;
        }
    }
    let inherit = a.flags & A_INHERIT != 0;
    if inherit && (target_kind == TARGET_CPU || class == CLASS_HARDWARE) {
        // CPU-wide inheritance and per-task hardware inheritance need child
        // counter contexts this bounded implementation does not create.
        return EOPNOTSUPP as i64;
    }
    if class == CLASS_HARDWARE {
        if a.flags & A_EXCLUDE_IDLE != 0 {
            return EOPNOTSUPP as i64;
        }
        if target_cpu > 0 {
            return EOPNOTSUPP as i64;
        }
        let target = if target_kind == TARGET_TASK {
            sched::task_mut(target_slot).unwrap_or(core::ptr::null_mut())
        } else {
            core::ptr::null_mut()
        };
        if !target.is_null() && (*target).pinned_cpu != 0 {
            return EOPNOTSUPP as i64;
        }
    }
    let leader = if group_fd != -1 {
        match resolve_group(group_fd) {
            Ok(l) => Some(l),
            Err(e) => return e as i64,
        }
    } else {
        None
    };

    let _g = PERF_LOCK.lock();
    let Some(slot) = EVENTS.iter().position(|e| !e.used) else {
        return ENFILE as i64;
    };
    let gen = NEXT_GEN.fetch_add(1, Ordering::Relaxed) as u32;
    let gen = if gen == 0 {
        NEXT_GEN.fetch_add(1, Ordering::Relaxed) as u32
    } else {
        gen
    };
    let mut e = PerfEvent::new();
    e.used = true;
    e.gen = gen;
    e.id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    e.class = class;
    e.config = config;
    e.read_format = a.read_format;
    e.inherit = inherit;
    e.exclude_user = a.flags & A_EXCLUDE_USER != 0;
    e.exclude_kernel = a.flags & A_EXCLUDE_KERNEL != 0;
    e.exclude_idle = a.flags & A_EXCLUDE_IDLE != 0;
    e.target_kind = target_kind;
    e.target_slot = target_slot;
    e.target_tid = target_tid;
    e.target_gen = target_gen;
    e.target_cpu = target_cpu;
    e.is_leader = leader.is_none();
    e.leader = slot as u16;
    e.leader_gen = gen;
    e.enabled = false;
    if class == CLASS_HARDWARE {
        let class_kind = (sel_pack >> 32) as u8;
        let sel = sel_pack & 0xffff_ffff;
        match hw_assign(config, class_kind, sel) {
            Some((kind, counter, perev)) => {
                e.hw_kind = kind;
                e.hw_counter = counter;
                e.hw_sel = perev;
                HW_EVENTS.fetch_add(1, Ordering::Relaxed);
            }
            None => return ENOSPC as i64,
        }
    }
    if let Some(l) = leader {
        if EVENTS[l].target_kind != target_kind
            || EVENTS[l].target_slot != target_slot
            || EVENTS[l].target_gen != target_gen
            || EVENTS[l].target_tid != target_tid
            || EVENTS[l].target_cpu != target_cpu
        {
            if class == CLASS_HARDWARE {
                HW_EVENTS.fetch_sub(1, Ordering::Relaxed);
            }
            return EINVAL as i64;
        }
        if EVENTS[l].nmembers as usize >= PERF_MAX_GROUP {
            if class == CLASS_HARDWARE {
                HW_EVENTS.fetch_sub(1, Ordering::Relaxed);
            }
            return ENFILE as i64;
        }
        e.is_leader = false;
        e.leader = l as u16;
        e.leader_gen = EVENTS[l].gen;
        e.enabled = EVENTS[l].enabled;
        let member_idx = EVENTS[l].nmembers as usize;
        EVENTS[l].members[member_idx] = slot as u16;
        EVENTS[l].nmembers += 1;
    } else {
        e.enabled = a.flags & A_DISABLED == 0;
    }
    e.last_ms = now_ms();
    if e.enabled {
        e.base = if e.class == CLASS_SOFTWARE {
            software_source(&e)
        } else {
            0
        };
        e.last_run = if e.target_kind == TARGET_TASK {
            let t = task_slot_matches(e.target_slot, e.target_tid, e.target_gen);
            if t.is_null() {
                0
            } else {
                task_clock_ns(t, false, false)
            }
        } else {
            0
        };
    }
    EVENTS[slot] = e;
    if EVENTS[slot].enabled && class == CLASS_HARDWARE {
        hw_start(&mut EVENTS[slot]);
    }
    drop(_g);

    let cloexec = flags & PERF_FLAG_FD_CLOEXEC != 0;
    let fd = crate::linux::install_kind(FD_PERF, slot as u16, 0, 0, cloexec);
    if fd < 0 {
        let _g = PERF_LOCK.lock();
        free_event(slot);
    }
    fd
}

// ---------------------------------------------------------------------------
// read(2)
// ---------------------------------------------------------------------------

fn read_size(format: u64) -> usize {
    let mut n = 8usize; // count
    if format & PERF_FORMAT_TOTAL_TIME_ENABLED != 0 {
        n += 8;
    }
    if format & PERF_FORMAT_TOTAL_TIME_RUNNING != 0 {
        n += 8;
    }
    if format & PERF_FORMAT_ID != 0 {
        n += 8;
    }
    if format & PERF_FORMAT_LOST != 0 {
        n += 8;
    }
    n
}

unsafe fn append_event(buf: &mut [u8], off: &mut usize, idx: usize, format: u64) {
    let shadow = if EVENTS[idx].class == CLASS_SOFTWARE {
        shadow_total(idx)
    } else {
        0
    };
    let count = event_count(&mut EVENTS[idx]).saturating_add(shadow);
    let e = &EVENTS[idx];
    buf[*off..*off + 8].copy_from_slice(&count.to_le_bytes());
    *off += 8;
    if format & PERF_FORMAT_TOTAL_TIME_ENABLED != 0 {
        buf[*off..*off + 8].copy_from_slice(&e.enabled_ns.to_le_bytes());
        *off += 8;
    }
    if format & PERF_FORMAT_TOTAL_TIME_RUNNING != 0 {
        let run = if e.target_kind == TARGET_CPU {
            e.enabled_ns
        } else {
            e.running_ns
        };
        buf[*off..*off + 8].copy_from_slice(&run.to_le_bytes());
        *off += 8;
    }
    if format & PERF_FORMAT_ID != 0 {
        buf[*off..*off + 8].copy_from_slice(&e.id.to_le_bytes());
        *off += 8;
    }
    if format & PERF_FORMAT_LOST != 0 {
        buf[*off..*off + 8].copy_from_slice(&0u64.to_le_bytes());
        *off += 8;
    }
}

pub unsafe fn event_read(id: u16, pml4: u64, ptr: u64, len: usize) -> i64 {
    let i = id as usize;
    let _g = PERF_LOCK.lock();
    if i >= PERF_MAX_EVENTS || !EVENTS[i].used {
        return EBADF as i64;
    }
    let format = EVENTS[i].read_format;
    // Linux: any event whose read_format carries PERF_FORMAT_GROUP reads the
    // whole group, whether the descriptor is the leader or a member.
    let group = format & PERF_FORMAT_GROUP != 0;
    let leader = if EVENTS[i].is_leader {
        i
    } else {
        leader_index(&EVENTS[i])
    };
    let mut order = [0usize; PERF_MAX_GROUP];
    let n = if group && leader < PERF_MAX_EVENTS && EVENTS[leader].is_leader {
        group_members(leader, &mut order)
    } else {
        order[0] = i;
        1
    };
    let need = if group {
        8 + read_size(format) * n
    } else {
        read_size(format)
    };
    if len < need {
        return ENOSPC as i64;
    }
    let mut buf = [0u8; 8 + PERF_MAX_GROUP * (8 + 8 * 5)];
    let mut off = 0usize;
    if group {
        buf[0..8].copy_from_slice(&(n as u64).to_le_bytes());
        off = 8;
    }
    for k in 0..n {
        let idx = if group { order[k] } else { i };
        append_event(&mut buf, &mut off, idx, format);
    }
    if crate::linux::write_user(pml4, ptr, &buf[..off]).is_err() {
        return EFAULT as i64;
    }
    off as i64
}

// ---------------------------------------------------------------------------
// ioctl(2)
// ---------------------------------------------------------------------------

unsafe fn ioctl_apply_group(leader: usize, enable: Option<bool>, reset: bool) {
    let mut order = [0usize; PERF_MAX_GROUP];
    let n = group_members(leader, &mut order);
    for k in 0..n {
        let idx = order[k];
        if reset {
            reset_event(&mut EVENTS[idx]);
            reset_shadows(idx);
        }
        if let Some(on) = enable {
            if on {
                start_event(&mut EVENTS[idx]);
                start_shadows(idx, true);
            } else {
                stop_event(&mut EVENTS[idx]);
                start_shadows(idx, false);
            }
        }
    }
}

pub unsafe fn event_ioctl(id: u16, cmd: u32, arg: u64, pml4: u64) -> i64 {
    let i = id as usize;
    let _g = PERF_LOCK.lock();
    if i >= PERF_MAX_EVENTS || !EVENTS[i].used {
        return EBADF as i64;
    }
    let group_flag = arg & PERF_IOC_FLAG_GROUP != 0;
    let leader = leader_index(&EVENTS[i]);
    match cmd {
        PERF_EVENT_IOC_ENABLE => {
            if group_flag && leader < PERF_MAX_EVENTS {
                ioctl_apply_group(leader, Some(true), false);
            } else {
                start_event(&mut EVENTS[i]);
                start_shadows(i, true);
            }
            0
        }
        PERF_EVENT_IOC_DISABLE => {
            if group_flag && leader < PERF_MAX_EVENTS {
                ioctl_apply_group(leader, Some(false), false);
            } else {
                stop_event(&mut EVENTS[i]);
                start_shadows(i, false);
            }
            0
        }
        PERF_EVENT_IOC_RESET => {
            if group_flag && leader < PERF_MAX_EVENTS {
                ioctl_apply_group(leader, None, true);
            } else {
                reset_event(&mut EVENTS[i]);
                reset_shadows(i);
            }
            0
        }
        PERF_EVENT_IOC_REFRESH => {
            // Without an overflow interrupt the refresh count is a no-op, but
            // Linux accepts 0 as a deprecated alias for enable.
            if arg & !PERF_IOC_FLAG_GROUP == 0 && !group_flag {
                start_event(&mut EVENTS[i]);
                start_shadows(i, true);
            }
            0
        }
        PERF_EVENT_IOC_PERIOD => {
            if arg == 0 {
                return EFAULT as i64;
            }
            let mut b = [0u8; 8];
            if crate::linux::copy_from_user(pml4, arg, &mut b).is_err() {
                return EFAULT as i64;
            }
            let period = u64::from_le_bytes(b);
            if period == 0 {
                return EINVAL as i64;
            }
            0
        }
        PERF_EVENT_IOC_ID => {
            let mut b = [0u8; 8];
            if arg == 0 {
                return EFAULT as i64;
            }
            b.copy_from_slice(&EVENTS[i].id.to_le_bytes());
            if crate::linux::write_user(pml4, arg, &b).is_err() {
                return EFAULT as i64;
            }
            0
        }
        PERF_EVENT_IOC_SET_OUTPUT
        | PERF_EVENT_IOC_SET_FILTER
        | PERF_EVENT_IOC_SET_BPF
        | PERF_EVENT_IOC_PAUSE_OUTPUT
        | PERF_EVENT_IOC_QUERY_BPF
        | PERF_EVENT_IOC_MODIFY_ATTRIBUTES => EOPNOTSUPP as i64,
        _ => -25, // ENOTTY
    }
}

/// Readiness for `poll`/`epoll`: a counting-only event never has samples, so
/// it is never readable.  The descriptor still polls as a valid object.
pub fn event_poll_ready(_id: u16) -> bool {
    false
}
