//! Preemptive scheduler: bitmap-indexed priority queues, O(1) selection,
//! per-task kernel stacks with guard pages, FPU context switches.

use crate::cpu;
use crate::gdt;
use crate::idt::TrapFrame;
use crate::pmm;
use crate::smp;
use crate::vmm;
use core::arch::asm;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

/// Maximum live scheduler entries: one slot per Linux TID (a Firefox content
/// process alone runs ~25 threads, and a real multi-process browser window
/// holds well over a hundred), plus native and kernel tasks.
///
/// The old 128 was a hard ceiling that Firefox exhausted: with the about:blank
/// window running, the UI + socket + RDD + forkserver process trees already
/// held 124 slots, so the content process's next `clone(2)` returned ENOMEM
/// (`linux: fork create_user_frame failed free=1600364 KiB`), Gecko then
/// dereferenced the failed thread's null result and the content process died
/// as a zombie — the multi-process page never painted.  Linux defaults
/// `threads-max` to a RAM-derived value far above this; 320 covers the
/// measured window plus headroom for several tabs while keeping the fixed
/// scheduler arrays and the 64 KiB kernel-stack window (320 * 64 KiB = 20 MiB
/// at `KSTACK_BASE`) small enough to stay out of the identity map and below
/// `ALIAS_BASE`.
pub const MAX_TASKS: usize = 320;

/// Scheduler slot of the boot reaper.  A task whose parent exits is
/// reparented here, so no zombie is ever stranded behind a dead parent.
///
/// This is *not* hardcoded to slot 1: with SMP the first four slots are the
/// per-CPU idle tasks, so the boot shell lands in slot 4 on a 4-CPU guest.
/// `sched::init` records the slot of `ksh` here after creating it; `0` means
/// no reaper yet (before `init`, no user task can exist).
pub const NO_REAPER: u32 = 0;
static REAPER_SLOT: AtomicU32 = AtomicU32::new(NO_REAPER);

/// The current boot reaper slot, or `NO_REAPER`.
pub fn reaper_pid() -> u32 {
    REAPER_SLOT.load(Ordering::Acquire)
}

/// How long an uncollectable zombie stays waitable before the sweep releases
/// its slot.
///
/// This is a policy bound, not a `wait4` timeout: a zombie whose parent is
/// alive and matches it is *never* swept, however old it is, because that
/// parent may still call `wait4` and must see the real exit status.  The
/// value only bounds how long a slot that no task can ever collect is kept so
/// a late `ps`/diagnostic can still read the status.  Under slot pressure the
/// grace collapses to zero (`SWEEP_PRESSURE_PCT`) so the table cannot fill
/// with uncollectable zombies at any orphan rate.
pub const ORPHAN_GRACE_MS: u64 = 10_000;

/// Slot occupancy at which the sweep stops honouring `ORPHAN_GRACE_MS` and
/// reclaims every uncollectable zombie it finds: `used * 100 >= max * 75`.
/// Percent, so the comparison stays integer-only.
const SWEEP_PRESSURE_PCT: usize = 75;

/// Sweep cadence.  One pass every 250 ms, each releasing at most
/// `SWEEP_BATCH` slots: a sustained drain of 128 slots/s.  That is
/// deliberately faster than the observed leak (the 128-slot table took a
/// whole Firefox session to fill), so occupancy cannot ratchet upward even
/// while the shell is blocked inside a long `run`.
const SWEEP_INTERVAL_MS: u32 = 250;
const SWEEP_BATCH: usize = 32;

/// Enables the periodic sweep.  Set by `init` once the task table and PIT are
/// usable, so a tick during early boot cannot walk a half-initialised table.
static SWEEP_ENABLED: AtomicBool = AtomicBool::new(false);
/// PIT milliseconds of the last completed sweep pass (0 = never).
static LAST_SWEEP_MS: AtomicU32 = AtomicU32::new(0);
/// Set by the timer tick when a pass is due; consumed by `schedule`.
static SWEEP_DUE: AtomicBool = AtomicBool::new(false);
/// Cumulative zombies reclaimed by the periodic sweep since boot.
static SWEEP_RECLAIMED: AtomicU32 = AtomicU32::new(0);
/// Cumulative sweep reclaims whose parent identity was gone (a strict subset
/// of `SWEEP_RECLAIMED`, split so both causes are observable).
static SWEEP_ORPHANS: AtomicU32 = AtomicU32::new(0);
/// Set while a pass runs so a second CPU cannot duplicate it.
static SWEEP_BUSY: AtomicBool = AtomicBool::new(false);
/// Number of failed slot allocations since boot (diagnostics).
static SLOT_FAILURES: AtomicU32 = AtomicU32::new(0);

// The descriptor table lives in its own file but is declared here so the
// scheduler owns the task-side lifecycle helpers (`task_fdtable`,
// `share_fd_table`, `inherit_fd_table`, `close_task_fds`).
#[path = "fdtable.rs"]
pub mod fdtable;

/// Linux x86_64 IA32_FS_BASE.
const MSR_FS_BASE: u32 = 0xC000_0100;
const MSR_KERNEL_GS_BASE: u32 = 0xC000_0102;

/// Next Linux TID handed to a `clone` sibling.  Starts above MAX_TASKS so a
/// freshly allocated TID can never collide with a task slot reused as a pid.
static NEXT_TID: AtomicU32 = AtomicU32::new(1024);

/// Monotonic generation for Linux thread groups.  Assigned when a task slot
/// is initialised as a new group; clone siblings inherit the leader's value.
static NEXT_GROUP_GEN: AtomicU32 = AtomicU32::new(1);
/// Fork counter for `/proc/stat`'s `processes` line.
static FORKS: AtomicU64 = AtomicU64::new(0);

/// Set when a CLONE_THREAD sibling becomes a zombie; drained by `schedule`.
static DEAD_THREADS: AtomicBool = AtomicBool::new(false);
pub const PRIO_LEVELS: usize = 32;

pub const TASK_UNUSED: u8 = 0;
pub const TASK_READY: u8 = 1;
pub const TASK_RUNNING: u8 = 2;
pub const TASK_BLOCKED: u8 = 3;
pub const TASK_SLEEPING: u8 = 4;
pub const TASK_ZOMBIE: u8 = 5;
/// Job-control stop (SIGSTOP/SIGTSTP/SIGTTIN/SIGTTOU with the default action).
/// A stopped task keeps its user context and becomes runnable again on
/// SIGCONT.  It is not a zombie: wait4 reports it with WIFSTOPPED, and it stays
/// waitable.
pub const TASK_STOPPED: u8 = 6;

pub const WAIT_NONE: u8 = 0;
pub const WAIT_INPUT: u8 = 1;

/// Deferred wake requests from contexts that already hold `SCHED_LOCK`
/// (notably descriptor teardown under `kill`).  A wake cannot take the
/// scheduler lock recursively, so it is recorded here and drained at the next
/// scheduler safe point.  Data-path pipe wakes do not use this: they call
/// `wake_task_slot` directly after dropping the pipe lock.
static DEFERRED_WAKES: [AtomicBool; MAX_TASKS] = [const { AtomicBool::new(false) }; MAX_TASKS];
/// Cheap fast-path guard: most schedules have no deferred pipe wakes.
static DEFERRED_WAKE_COUNT: AtomicU32 = AtomicU32::new(0);

/// Record a wake for `slot`; safe under `SCHED_LOCK`.
pub fn defer_wake(slot: u32) {
    if (slot as usize) < MAX_TASKS && !DEFERRED_WAKES[slot as usize].swap(true, Ordering::AcqRel) {
        DEFERRED_WAKE_COUNT.fetch_add(1, Ordering::Relaxed);
    }
}

/// Drain deferred wakes.  Must be called without `SCHED_LOCK` held.
pub fn drain_deferred_wakes() {
    if DEFERRED_WAKE_COUNT.load(Ordering::Relaxed) == 0 {
        return;
    }
    for slot in 0..MAX_TASKS {
        if DEFERRED_WAKES[slot].swap(false, Ordering::AcqRel) {
            DEFERRED_WAKE_COUNT.fetch_sub(1, Ordering::Relaxed);
            unsafe {
                wake_task(slot as u32);
            }
        }
    }
}

/// Mark the current task blocked with an optional timeout deadline
/// (`0` = no deadline).  Used by native futex; the caller publishes its own
/// wake registration first and re-checks after this call.
pub unsafe fn block_current(deadline: u64) {
    let t = current();
    if t.is_null() {
        return;
    }
    let _g = SCHED_LOCK.lock();
    (*t).wake_tick = deadline;
    (*t).wait_kind = WAIT_NONE;
    (*t).state = TASK_BLOCKED;
}

/// Undo a `block_current` that did not schedule (registration lost/aborted).
pub unsafe fn unblock_current() {
    let t = current();
    if t.is_null() {
        return;
    }
    let _g = SCHED_LOCK.lock();
    (*t).wake_tick = 0;
    if (*t).state == TASK_BLOCKED {
        (*t).state = TASK_RUNNING;
    }
}

/// Wake a task by slot from a context that does not hold `SCHED_LOCK`.
pub fn wake_task_slot(slot: u32) {
    unsafe {
        wake_task(slot);
    }
}

/// Mark the current task sleeping with a deadline.  The caller holds its
/// wait-queue lock (pipes) so a waker cannot observe the registration before
/// this state store; call `schedule()` afterwards.
pub unsafe fn prepare_sleep(deadline: u64) {
    let t = current();
    if t.is_null() {
        return;
    }
    // A wake that arrived between the caller's condition check and this
    // publish leaves TASK_READY.  Do not overwrite it with SLEEPING: the
    // caller will call `schedule()`, which saves this task and re-enqueues it
    // through `sched_publish_pending`, so the syscall rechecks its condition
    // instead of sleeping through a signal/data wake.
    if (*t).state == TASK_READY {
        (*t).wake_tick = deadline;
        return;
    }
    (*t).wake_tick = deadline;
    (*t).state = TASK_SLEEPING;
}

/// One task's architectural x87/SSE/AVX state.  The first 512 bytes are the
/// legacy FXSAVE image; when XSAVE is active the area is a 4 KiB XSAVE image
/// with a 64-byte header at offset 512.  The size covers x87/SSE/AVX and the
/// AVX-512 opmask/ZMM components (the largest supported XCR0 group), so a
/// x86-64-v4 userspace binary can use ZMM registers.
#[repr(C, align(64))]
#[derive(Clone, Copy)]
pub struct FpuState(pub [u8; 4096]);

// A const initial image is immutable and only read by FXSAVE/XRSTOR.
unsafe impl Sync for FpuState {}

impl FpuState {
    pub const fn new() -> Self {
        let mut s = [0u8; 4096];
        s[0] = 0x7f;
        s[1] = 0x03; // FCW
        s[24] = 0x80;
        s[25] = 0x1f; // MXCSR
        // XSAVE header XSTATE_BV: x87 and SSE carry the legacy init values;
        // AVX (bit 2) stays clear, so XRSTOR zeroes the upper YMM halves.
        s[512] = 0x03;
        FpuState(s)
    }
}

static FPU_INIT: FpuState = FpuState::new();

/// Bytes retained per task for the argv block and for the envp block.  Linux
/// keeps the full strings on the user stack and lets a `read(2)` of
/// `/proc/<pid>/cmdline` truncate at the caller's buffer size.  This kernel
/// cannot point the proc entry at the *live* user stack: the image may have
/// been replaced, and a hostile task could rewrite its stack strings after
/// `execve`, so `ps`/`pgrep -f` must read the arguments the kernel actually
/// installed.  A bounded copy in the task record is therefore taken at exec
/// time.  512 bytes covers a normal shell command line and the first few
/// environment entries; longer input is truncated at an entry boundary (see
/// [`ExecArgs::pack`]) and that is a real prefix, never a fabricated string.
pub const EXEC_ARGS_MAX: usize = 512;

/// One bounded, NUL-separated argv or envp block: every entry followed by
/// `\0`, exactly the format `/proc/<pid>/{cmdline,environ}` streams.  `len`
/// is the number of valid bytes in `buf`.
///
/// A zero `len` means "this task has no recorded exec": a kernel thread, a
/// native task, or a slot that has never been used by `execve`/spawn.  Linux
/// reports zero bytes for those, which is what tells `ps` to fall back to
/// `comm` instead of showing a fake argument list.
#[derive(Clone, Copy)]
pub struct ExecArgs {
    buf: [u8; EXEC_ARGS_MAX],
    /// Length of the argv block, which starts at `buf[0]`.
    argv_len: u16,
    /// Length of the envp block, which starts at `buf[argv_len]`.
    envp_len: u16,
}

impl ExecArgs {
    pub const fn new() -> Self {
        ExecArgs {
            buf: [0; EXEC_ARGS_MAX],
            argv_len: 0,
            envp_len: 0,
        }
    }

    /// Pack as many whole entries as fit into `buf[at..]`.  A partially
    /// copied entry would be reported as a different, shorter argument, so the
    /// block stops before the entry that would overflow: what a reader sees is
    /// always a true prefix of the real vector.  If even the first entry does
    /// not fit, nothing is stored rather than 512 bytes that read as an
    /// argument the process was never given.
    fn pack_into(buf: &mut [u8], items: &[&[u8]]) -> usize {
        let mut n = 0usize;
        for item in items {
            if n + item.len() + 1 > buf.len() {
                break;
            }
            buf[n..n + item.len()].copy_from_slice(item);
            n += item.len();
            buf[n] = 0;
            n += 1;
        }
        n
    }

    /// Store one exec's vectors.  argv is packed first because every tool that
    /// reads `/proc/<pid>/cmdline` needs the whole argument list while the
    /// environment is usually probed for a few names; whatever room is left
    /// after argv becomes the envp budget.
    pub fn pack(argv: &[&[u8]], envp: &[&[u8]]) -> Self {
        let mut r = Self::new();
        let alen = Self::pack_into(&mut r.buf, argv);
        let elen = Self::pack_into(&mut r.buf[alen..], envp);
        r.argv_len = alen as u16;
        r.envp_len = elen as u16;
        r
    }

    /// The recorded environment, or a copy of an existing record's argv.
    pub fn argv(&self) -> &[u8] {
        &self.buf[..self.argv_len as usize]
    }

    pub fn envp(&self) -> &[u8] {
        let a = self.argv_len as usize;
        &self.buf[a..a + self.envp_len as usize]
    }

    /// Drop the record.  Slots are recycled, so a fresh task must never see
    /// the previous owner's command line.
    pub fn clear(&mut self) {
        self.argv_len = 0;
        self.envp_len = 0;
    }
}

/// Per-task exec vector records, indexed by task slot.
///
/// These live in their own all-zero array instead of inside [`Task`] on
/// purpose: `TASKS` has nonzero initialisers (`cred`, `mmap_next`), so it is
/// emitted into `.data`, and a kilobyte of command-line buffers per slot
/// would then be copied as part of the kernel *image* on every boot.  An
/// all-zero static goes to `.bss`, which the loaders zero without storing it:
/// the same bounded RAM for no image bytes.
static mut EXEC_ARGS: [ExecArgs; MAX_TASKS] = [const { ExecArgs::new() }; MAX_TASKS];

/// The exec record of one task slot.  `slot` is `Task::id` (the table index),
/// so a recycled slot always addresses its own record.
pub unsafe fn exec_args(slot: u32) -> &'static ExecArgs {
    &EXEC_ARGS[(slot as usize).min(MAX_TASKS - 1)]
}

/// Publish a new image's vectors on a task slot.  Called at exec/spawn time —
/// the only point where the kernel holds the exact strings it installed.
pub unsafe fn set_exec_args(slot: u32, argv: &[&[u8]], envp: &[&[u8]]) {
    let i = (slot as usize).min(MAX_TASKS - 1);
    EXEC_ARGS[i] = ExecArgs::pack(argv, envp);
}

/// Copy a fork/clone child's record from its parent.  Linux keeps argv/envp
/// across `fork` and `vfork` (the child is the same image) and replaces it on
/// `execve`, so this is exactly the inheritance rule.
pub unsafe fn inherit_exec_args(dst: u32, src: u32) {
    let s = (src as usize).min(MAX_TASKS - 1);
    let d = (dst as usize).min(MAX_TASKS - 1);
    EXEC_ARGS[d] = EXEC_ARGS[s];
}

/// Publish an already-packed record (`NewImage::args`) on a task slot.  The
/// image builder is the only owner of the packed form; this keeps the
/// creator's copy free of the vector-of-slices lifetime.
pub unsafe fn set_exec_args_record(slot: u32, rec: &ExecArgs) {
    EXEC_ARGS[(slot as usize).min(MAX_TASKS - 1)] = *rec;
}

#[repr(C, align(64))]
pub struct Task {
    pub state: u8,
    pub user: u8,
    pub wait_kind: u8,
    pub priority: u8,
    /// Linux nice value (-20..19); 0 is the default.  Stored per task,
    /// reported by getpriority/setpriority, and mapped to the scheduler
    /// priority through `priority_for_nice` (5 nice units per queue level,
    /// clamped so a user task cannot outrank the kernel/shell classes).
    pub nice: i8,
    pub id: u32,
    pub parent: u32,
    pub kill: u8,
    pub used: u8,
    pub ticks_left: u32,
    pub quantum: u32,
    pub cpu_ticks: u64,
    /// PIT ticks (1 kHz) this task spent in ring 3 and in ring 0.  The timer
    /// interrupt splits them from the interrupted CS, which is what lets
    /// `getrusage`, `times(2)` and `/proc/<pid>/stat` report a real
    /// utime/stime pair instead of one undivided bucket.
    pub user_ticks: u64,
    pub sys_ticks: u64,
    /// Page faults taken by this task.  A fault the kernel resolved by
    /// filling from the backing store through the page cache is major; every
    /// other resolved fault (demand-zero, COW copy, fault-around hit) is
    /// minor.
    pub min_flt: u64,
    pub maj_flt: u64,
    /// Voluntary (gave up the CPU by blocking) and involuntary (preempted by
    /// the scheduler tick) context switches, as `getrusage` reports them.
    pub nvcsw: u64,
    pub nivcsw: u64,
    /// Monotonic milliseconds at which this task last became runnable.  Set by
    /// `enqueue_locked`, so every wake path (timer, I/O, futex, fork publish)
    /// shares one definition of "started waiting for a CPU".
    pub enq_ms: u64,
    /// Total milliseconds this task sat runnable but undispached, accumulated
    /// at `pick_next_locked`.  This is `/proc/<pid>/schedstat`'s second field;
    /// it is measured at the scheduler's own dispatch points rather than
    /// inferred from wall time.
    pub run_delay_ms: u64,
    /// Number of times the scheduler dispatched this task.  Linux calls a
    /// dispatch a time slice; the kernel's round-robin quantum does not have
    /// to expire for a voluntary sleep to count as a scheduled slice, which is
    /// also how Linux accounts `sched_info` pcount.
    pub timeslices: u64,
    /// Highest resident-user-page count ever sampled for this task.  RSS is
    /// sampled where the page tables are already walked (rusage, `/proc`
    /// status/statm, exit), so this is a real observation rather than an
    /// invented constant; a spike between two samples is not captured.
    pub max_rss_pages: u64,
    /// Reaped-child totals folded into this task at `wait4`.  Linux keeps the
    /// same accumulators for `RUSAGE_CHILDREN` and `times(2)`'s `cutime`/
    /// `cstime`; without them a shell that runs a compile sees zero child CPU
    /// time no matter how much work its children did.
    pub child_utime: u64,
    pub child_stime: u64,
    pub child_min_flt: u64,
    pub child_maj_flt: u64,
    pub child_nvcsw: u64,
    pub child_nivcsw: u64,
    pub child_max_rss_pages: u64,
    /// Bytes this task moved through `read`/`write` and their vectored and
    /// positional forms.  Linux's `/proc/<pid>/io` distinguishes bytes that
    /// actually reached storage (`read_bytes`/`write_bytes`, which exclude
    /// page-cache hits) from the logical amounts (`rchar`/`wchar`).  This
    /// kernel's page cache sits above the same read/write entry points, so a
    /// hit and a miss are not separable at the syscall boundary; the same
    /// number is therefore reported for both pairs, and the file says so
    /// instead of inventing a cache-miss count.
    pub rchar: u64,
    pub wchar: u64,
    /// `read`/`write` syscall counts (Linux's `syscr`/`syscw`).
    pub syscr: u64,
    pub syscw: u64,
    pub wake_tick: u64,
    pub rsp: u64,
    pub kernel_stack_top: u64,
    pub kstack_slot: u16,
    pub _pad2: u16,
    pub pml4: u64,
    pub entry: u64,
    pub user_stack: u64,
    pub brk_start: u64,
    pub brk: u64,
    /// Highest address `brk(2)` may reach.  A dynamic Linux image maps its
    /// interpreter near the top of the 4..16 MiB window, so the heap ceiling
    /// is per address space instead of the fixed pre-ASLR `BRK_LIMIT`.
    pub brk_limit: u64,
    pub exit_code: i32,
    pub fb_mapped: bool,
    pub _pad3: [u8; 3],
    pub mmap_next: u64,
    /// Occupancy bitmap for the native anonymous `mmap` arena
    /// `[USER_MMAP_BASE, USER_MMAP_LIMIT)`, one bit per 4 KiB granule
    /// (`user::MMAP_GRANULE_SIZE`), 8191 usable bits in 128 words (512 B of
    /// the array are unused slack).  `1` means the page belongs to a live
    /// mapping.  This is what makes `munmap` return virtual address space to
    /// the arena instead of leaving `mmap_next` a one-way bump pointer:
    /// `sys_mmap_inner`/`sys_mmap_fd` run a first-fit search over these bits
    /// (starting at `mmap_next` as a hint) and `sys_munmap` clears them.
    /// Native tasks only; the Linux ABI keeps its own VMA tree in `linux.rs`.
    /// Threads share the leader's copy (`mm_task`), and a `fork` child gets a
    /// snapshot because its COW mappings are private to it.
    pub mmap_used: [u64; 128],
    /// Physical page backing this native task's read-only vDSO mapping (0
    /// until `user::publish_vdso` records it).  Cached here so the
    /// context-switch time refresh does not walk the page tables.
    pub vdso_pa: u64,
    /// PIT/RTC milliseconds of the last vDSO time write.  Equal values mean
    /// the page already carries this millisecond's time and the refresh can
    /// skip the store; a wall-clock (NTP) update changes `vdso_real_ms`.
    pub vdso_mono_ms: u64,
    pub vdso_real_ms: u64,
    /// Effective uid/gid last written to the vDSO page.
    pub vdso_uid: u32,
    pub vdso_gid: u32,
    pub entry_fn: u64,
    /// 0 = native FerrumOS ABI, 1 = Linux x86_64 ABI.
    pub abi: u8,
    /// Linux thread-group id (`getpid`); equals `id` for a group leader.
    pub tgid: u32,
    /// Linux thread id (`gettid`); unique for the lifetime of the boot.
    pub tid: u32,
    /// Saved IA32_FS_BASE, restored on every context switch.
    pub fs_base: u64,
    pub gs_base: u64,
    /// Linux clear_child_tid address (0 = none).
    pub clear_tid: u64,
    /// 1 for a CLONE_THREAD sibling: it borrows the leader's fd table and is
    /// reaped automatically once it is a zombie.
    pub thread: u8,
    /// Native thread that is not joinable (detached).  A detached zombie is
    /// reaped by the scheduler; a joinable native thread stays a zombie until
    /// `SYS_THREAD_JOIN` or its process exits.
    pub detached: u8,
    /// 1 while this task holds a reference on its Linux address space.
    pub mm_held: u8,
    /// PCID tag for this task's PML4 (0 = kernel/none, or PCID unavailable).
    pub pcid: u16,
    /// 1 once a saved FPU/SSE state exists in `fpu`.
    pub fpu_live: u8,
    /// 1 while the live x87/SSE registers belong to this task.
    pub fpu_active: u8,
    /// Generation of the Linux thread group.  A task slot can be reused after
    /// a leader is reaped; comparing this value prevents a stale sibling from
    /// addressing the replacement group.
    pub group_gen: u32,
    /// Linux process group id (0 for kernel/native tasks).
    pub pgid: u32,
    /// POSIX session id (0 for kernel/native tasks; a Linux task spawned by
    /// the shell starts in its own session).
    pub session: u32,
    /// `group_gen` of the parent slot at spawn time.  A slot id alone is not
    /// a parent identity: the slot is recycled after `reap`, and without this
    /// value a new task that landed in the old parent's slot would inherit
    /// zombie children it never created (and never wait for).
    pub parent_gen: u32,
    /// Signal that stopped this task (0 while running).
    pub stop_sig: u8,
    /// 1 until the stopped state has been reported to the parent by wait4.
    pub stop_unreported: u8,
    /// 1 once the task resumed from SIGCONT and the parent has not yet seen
    /// the WIFCONTINUED event.
    pub cont_unreported: u8,
    /// 1 when this task's real parent exited and it was reparented to the
    /// boot reaper (`REAPER_PID`).  Such a zombie has no collector, so the
    /// periodic sweep may release its slot after `ORPHAN_GRACE_MS`.  A real
    /// child of pid 1 keeps 0 and is never swept.
    pub orphaned: u8,
    pub _pad7: u8,
    /// PIT milliseconds when this task became `TASK_ZOMBIE` (0 while live).
    /// The sweep uses it for the bounded "nobody ever collected this" grace
    /// period; it is also the observable age reported by `ps`.
    pub zombie_since: u64,
    /// PIT milliseconds when the task slot was created.  Linux's
    /// `/proc/<pid>/stat` field 22 (`starttime`) and the BSD accounting
    /// `ac_btime` are both derived from this; it survives `execve` because a
    /// process does not restart when it replaces its image.
    pub start_ms: u64,
    /// Highest `/proc/<pid>/status` VmSize observed so far, in bytes.  The VMA
    /// table has no historical peak, so this is updated whenever the status
    /// file (or the accounting record) samples the current size; it is a
    /// lower bound on the true peak and is never lower than the current size.
    pub vm_peak_bytes: u64,
    /// Address of the `AT_*` vector `build_stack` installed on the initial
    /// user stack, and its number of 16-byte pairs.  `/proc/<pid>/auxv`
    /// copies the live vector from here, so the file reports the exact
    /// `AT_PHDR`/`AT_RANDOM`/`AT_EXECFN` values the image was entered with
    /// rather than re-deriving them from the ELF header.
    pub auxv_addr: u64,
    pub auxv_pairs: u32,
    /// Linux `/proc/<pid>/oom_score_adj` (per thread group; this is the
    /// leader's copy) and the lowest value an unprivileged writer was allowed
    /// to set.  Stored and validated like Linux even though this kernel has
    /// no OOM killer to consume the score: the file's observable contract is
    /// the value, and a future OOM policy must start from real state.
    pub oom_score_adj: i16,
    pub oom_score_adj_min: i16,
    /// Heap pointer to this task's x86 LDT (an array of `ldt_entries` 8-byte
    /// descriptors), or null when `modify_ldt` has never been used.  The LDT
    /// is per-mm in Linux; this kernel gives each task its own bounded table
    /// and reloads it on context switch.
    pub ldt: *mut u64,
    pub ldt_entries: u16,
    pub _pad_ldt: [u8; 6],
    /// Heap pointer to this task's 8193-byte I/O permission bitmap, or null
    /// when `ioperm` has never been used.  The bitmap is copied into the
    /// current CPU's TSS on context switch, exactly like Linux's
    /// `io_bitmap` -> `tss.io_bitmap_base` handoff.
    pub io_bitmap: *mut u8,
    /// UNIX DAC credentials (uid/gid families, supplementary groups, umask).
    pub cred: crate::cred::Cred,
    /// Linux termination signal, 0 when the task exited normally.
    pub exit_sig: u8,
    /// Set when a CLONE_VFORK child has exec'd (the parent may resume).
    pub vfork_done: u8,
    /// 1 once PR_SET_NO_NEW_PRIVS has been applied; inherited by fork/clone
    /// and preserved across exec.
    pub nnp: u8,
    /// 1 when a Landlock-style filesystem domain is installed.  The actual
    /// layer chain is the heap pointer in `landlock_domain`; zero means no
    /// restriction.
    pub landlock: u8,
    pub _pad_ll: [u8; 3],
    /// Per-thread PKRU shadow (see `pkey.rs`).  Saved on context switch with
    /// RDPKRU and restored with WRPKRU; Linux's exec-time value is 0x55555554.
    pub pkru: u32,
    /// Heap pointer to the immutable Landlock domain chain (linux.rs), 0 when
    /// unrestricted.  Refcounted and shared by fork/clone.
    pub landlock_domain: u64,
    /// Linux dumpable flag (PR_SET_DUMPABLE); inherited by fork/clone.
    pub dumpable: u8,
    /// 0 = disabled, 1 = seccomp strict mode, 2 = seccomp filter mode.
    pub seccomp: u8,
    /// Linux `PR_SET_PDEATHSIG` signal: delivered to this task when its
    /// parent thread group dies, 0 when disabled.  Cleared by `execve` and
    /// by a `fork`/`clone` that changes the parent, which is Linux's rule.
    pub pdeathsig: u8,
    /// Heap pointer to the refcounted classic-BPF filter chain
    /// (`linux::SeccompChain`), 0 when no filter is installed.  The chain is
    /// shared by fork/clone and preserved across exec; finalize_reap drops the
    /// task's reference.
    pub seccomp_filter: u64,
    /// Linux current working directory as a VFS node (0 = root), plus the
    /// node generation so a stale cwd cannot alias a recycled slot.  The node
    /// index widened to `u32` with the dynamically grown VFS node table; the
    /// generation still detects a reused slot.
    pub cwd: u32,
    pub cwd_gen: u32,
    /// Heap pointer to the Linux signal state (linux::SigState), 0 none.
    /// The state is shared by a thread group (actions, pending bits and the
    /// siginfo queue); the blocked mask below is not.
    pub sig_state: u64,
    /// Per-thread blocked-signal mask (Linux `task_struct.blocked`).
    ///
    /// POSIX and Linux make the blocked mask a thread attribute: a worker's
    /// `pthread_sigmask` must not change what the group leader can receive.
    /// Keeping it here is also what makes `force_sig_info`'s blocked-SIGSYS
    /// rule apply to the thread that actually trapped, not to a sibling.
    pub sig_blocked: u64,
    /// One-shot deliverable set used by `rt_sigsuspend`: the caller restores
    /// its mask on return but still needs the signal that woke it delivered.
    /// Per thread for the same reason as `sig_blocked`.
    pub sig_force: u64,
    /// Linux alternate signal stack (`sigaltstack(2)`), per thread.  Linux
    /// stores only the base, size and flags; whether the thread is currently
    /// executing on it is derived from the live user stack pointer
    /// (`on_sig_stack`), so there is no separate active bit to go stale.
    pub altstack_sp: u64,
    pub altstack_size: u64,
    pub altstack_flags: u32,
    pub _pad_alt: u32,
    pub name: [u8; 32],
    pub next: *mut Task,
    /// Shared, refcounted descriptor table; null until the first fd operation.
    pub fdtable: *mut fdtable::FdTable,
    pub fpu: FpuState,
    /// CPU affinity: -1 = any online CPU, otherwise a fixed CPU slot.
    /// Ring-3 tasks are pinned to the BSP until the syscall/VFS/console/driver
    /// layers are SMP-safe.
    pub pinned_cpu: i8,
    /// CPU currently executing this task, -1 if none.  Guarded by SCHED_LOCK.
    pub on_cpu: i8,
    /// CPU this task last ran on, -1 before its first schedule.  A change is
    /// a real migration and feeds `PERF_COUNT_SW_CPU_MIGRATIONS`.
    pub last_cpu: i8,
    pub migrations: u64,
    /// Linked into one of the global run queues.
    pub on_rq: u8,
    pub _pad6: u8,
}

impl Task {
    pub const fn new() -> Self {
        Task {
            state: TASK_UNUSED,
            user: 0,
            wait_kind: WAIT_NONE,
            priority: 20,
            nice: 0,
            id: 0,
            parent: 0,
            kill: 0,
            used: 0,
            ticks_left: 0,
            quantum: 10,
            cpu_ticks: 0,
            user_ticks: 0,
            sys_ticks: 0,
            min_flt: 0,
            maj_flt: 0,
            nvcsw: 0,
            nivcsw: 0,
            enq_ms: 0,
            run_delay_ms: 0,
            timeslices: 0,
            max_rss_pages: 0,
            child_utime: 0,
            child_stime: 0,
            child_min_flt: 0,
            child_maj_flt: 0,
            child_nvcsw: 0,
            child_nivcsw: 0,
            child_max_rss_pages: 0,
            rchar: 0,
            wchar: 0,
            syscr: 0,
            syscw: 0,
            wake_tick: 0,
            rsp: 0,
            kernel_stack_top: 0,
            kstack_slot: 0,
            _pad2: 0,
            pml4: 0,
            entry: 0,
            user_stack: 0,
            brk_start: 0,
            brk: 0,
            brk_limit: 0,
            exit_code: 0,
            fb_mapped: false,
            _pad3: [0; 3],
            mmap_next: crate::user::USER_MMAP_BASE,
            mmap_used: [0u64; 128],
            vdso_pa: 0,
            vdso_mono_ms: 0,
            vdso_real_ms: 0,
            vdso_uid: 0,
            vdso_gid: 0,
            entry_fn: 0,
            abi: 0,
            tgid: 0,
            tid: 0,
            fs_base: 0,
            gs_base: 0,
            clear_tid: 0,
            thread: 0,
            detached: 0,
            mm_held: 0,
            pcid: 0,
            fpu_live: 0,
            fpu_active: 0,
            group_gen: 0,
            pgid: 0,
            session: 0,
            parent_gen: 0,
            stop_sig: 0,
            stop_unreported: 0,
            cont_unreported: 0,
            orphaned: 0,
            _pad7: 0,
            zombie_since: 0,
            start_ms: 0,
            vm_peak_bytes: 0,
            auxv_addr: 0,
            auxv_pairs: 0,
            oom_score_adj: 0,
            oom_score_adj_min: 0,
            ldt: ptr::null_mut(),
            ldt_entries: 0,
            _pad_ldt: [0; 6],
            io_bitmap: ptr::null_mut(),
            cred: crate::cred::Cred::ROOT,
            exit_sig: 0,
            vfork_done: 0,
            nnp: 0,
            landlock: 0,
            _pad_ll: [0; 3],
            pkru: crate::pkey::INIT_PKRU,
            landlock_domain: 0,
            dumpable: 1,
            seccomp: 0,
            pdeathsig: 0,
            seccomp_filter: 0,
            cwd: 0,
            cwd_gen: 0,
            sig_state: 0,
            sig_blocked: 0,
            sig_force: 0,
            altstack_sp: 0,
            altstack_size: 0,
            altstack_flags: 0,
            _pad_alt: 0,
            name: [0; 32],
            next: ptr::null_mut(),
            fdtable: ptr::null_mut(),
            fpu: FpuState::new(),
            pinned_cpu: -1,
            on_cpu: -1,
            last_cpu: -1,
            migrations: 0,
            on_rq: 0,
            _pad6: 0,
        }
    }
}

static mut TASKS: [Task; MAX_TASKS] = [const { Task::new() }; MAX_TASKS];
/// Kernel-stack slot bookkeeping.
///
/// `KSTACK_MAPPED[i]`: the slot's 15 stack PTEs exist in the shared kernel
/// page tables.  A cached slot keeps its mapping, which is what removes the
/// per-reap TLB shootdown: the PTEs never change, so no CPU can hold a stale
/// translation for a *different* mapping of that virtual address.
///
/// `KSTACK_OWNED[i]`: a live task owns the slot and may be using it.
static mut KSTACK_MAPPED: [bool; MAX_TASKS] = [false; MAX_TASKS];
static mut KSTACK_OWNED: [bool; MAX_TASKS] = [false; MAX_TASKS];
/// LIFO per-CPU cache of reusable kernel-stack slots.  Bounded so the
/// resident stack set stays bounded: at most `KSTACK_CACHE_LEN` per CPU;
/// when a CPU's cache is full the historical unmap+shootdown path runs.
const KSTACK_CACHE_LEN: usize = 8;
static mut KSTACK_CACHE: [[u16; KSTACK_CACHE_LEN]; smp::MAX_CPUS] =
    [[0; KSTACK_CACHE_LEN]; smp::MAX_CPUS];
static mut KSTACK_CACHE_N: [u8; smp::MAX_CPUS] = [0; smp::MAX_CPUS];
/// Slot is present in exactly one per-CPU cache.  Belt-and-braces: a double
/// release would hand the same kernel stack to two live tasks.
static mut KSTACK_CACHED: [bool; MAX_TASKS] = [false; MAX_TASKS];

static mut QUEUE_HEAD: [*mut Task; PRIO_LEVELS] = [ptr::null_mut(); PRIO_LEVELS];
static mut QUEUE_TAIL: [*mut Task; PRIO_LEVELS] = [ptr::null_mut(); PRIO_LEVELS];
static READY_BITMAP: AtomicU32 = AtomicU32::new(0);
static SCHED_READY: AtomicBool = AtomicBool::new(false);
static GUI_ACTIVE: AtomicBool = AtomicBool::new(false);
/// Number of live `SYS_GUI(true)` claims.
///
/// Ownership is reference-counted because the session has two GUI processes:
/// the compositor claims the scanout for its whole lifetime, and the desktop
/// claims the keyboard while it runs.  A single boolean would let the desktop
/// hand the framebuffer back to the text console on exit while the compositor
/// is still drawing -- the compositor's last frames would then be erased by a
/// console clear.  `gui_active()` stays a boolean for the existing input gate.
static GUI_CLAIMS: AtomicU32 = AtomicU32::new(0);

/// Thread-group id behind each live claim, so a user program that dies without
/// calling `SYS_GUI(0)` cannot leave the console input path suppressed for the
/// rest of the session.  A fixed table is enough: the desktop session has two
/// claimers (compositor and desktop) and the remaining slots are slack.  A zero
/// slot is free; user task groups never have tgid 0.
const MAX_GUI_CLAIMS: usize = 4;
static GUI_OWNERS: [AtomicU32; MAX_GUI_CLAIMS] = [
    AtomicU32::new(0),
    AtomicU32::new(0),
    AtomicU32::new(0),
    AtomicU32::new(0),
];
/// Lazy FPU switching: save only tasks that own live FPU registers, restore
/// only tasks with a saved state, and let a fresh task trap on first use.
static FPU_LAZY: AtomicBool = AtomicBool::new(true);

/// Scheduler spinlock.  Interrupts are disabled for the whole critical
/// section; every acquisition is a short queue/state update and must never
/// sleep or allocate.  Lock order: `IRQs off -> SCHED_LOCK -> PMM/VMM/...`.
struct SchedLock {
    locked: AtomicBool,
}

pub struct SchedGuard {
    flags: u64,
}

impl SchedLock {
    const fn new() -> Self {
        Self {
            locked: AtomicBool::new(false),
        }
    }

    fn lock(&self) -> SchedGuard {
        let flags = unsafe { cpu::save_and_disable() };
        while self
            .locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            unsafe { cpu::pause() };
        }
        SchedGuard { flags }
    }
}

impl Drop for SchedGuard {
    fn drop(&mut self) {
        SCHED_LOCK.locked.store(false, Ordering::Release);
        unsafe { cpu::restore_flags(self.flags) };
    }
}

static SCHED_LOCK: SchedLock = SchedLock::new();
/// Sentinel kernel-stack slot for per-CPU idle tasks, which use the AP boot
/// stack and must never be freed by `reap`.
const IDLE_KSTACK: u16 = 0xffff;

extern "C" {
    fn sched_switch(prev_rsp: *mut u64, next_rsp: u64) -> u64;
    fn task_start_kernel();
    fn task_start_user();
    fn task_start_user_regs();
}

core::arch::global_asm!(include_str!("sched_asm.s"));

core::arch::global_asm!(
    r#"
.intel_syntax noprefix
.section .text, "ax"
/* Enter ring 3 with a full general-register image.  The kernel stack holds
   15 saved GPRs followed by an iretq frame; r15 is popped first and rax
   last (see create_user_frame). */
.global task_start_user_regs
.type task_start_user_regs, @function
task_start_user_regs:
    call sched_publish_pending
    pop r15
    pop r14
    pop r13
    pop r12
    pop r11
    pop r10
    pop r9
    pop r8
    pop rbp
    pop rdi
    pop rsi
    pop rdx
    pop rcx
    pop rbx
    pop rax
    swapgs
    iretq
.size task_start_user_regs, . - task_start_user_regs
"#
);

pub fn ready() -> bool {
    SCHED_READY.load(Ordering::Acquire)
}

pub fn set_gui(active: bool) {
    // Reference-count the claims.  `gui_active()` remains the boolean the
    // input path consumes: it is true while any GUI process still claims the
    // display.  Record the claiming thread group so a task that dies without
    // `SYS_GUI(0)` can be cleaned up in `task_exit`.
    let t = unsafe { current() };
    let tgid = if t.is_null() { 0 } else { unsafe { (*t).tgid } };
    if active {
        if tgid != 0 {
            for slot in GUI_OWNERS.iter() {
                if slot
                    .compare_exchange(0, tgid, Ordering::Relaxed, Ordering::Relaxed)
                    .is_ok()
                {
                    break;
                }
            }
        }
        GUI_CLAIMS.fetch_add(1, Ordering::Relaxed);
    } else {
        if tgid != 0 {
            for slot in GUI_OWNERS.iter() {
                if slot
                    .compare_exchange(tgid, 0, Ordering::Relaxed, Ordering::Relaxed)
                    .is_ok()
                {
                    break;
                }
            }
        }
        let _ = GUI_CLAIMS.fetch_update(
            Ordering::Relaxed,
            Ordering::Relaxed,
            |n| Some(n.saturating_sub(1)),
        );
    }
    GUI_ACTIVE.store(GUI_CLAIMS.load(Ordering::Relaxed) > 0, Ordering::Relaxed);
}

/// Release every GUI claim left behind by a task group that is exiting.
///
/// Called from `task_exit` for the group leader.  A `SIGKILL`ed GUI process
/// never runs its `SYS_GUI(false)`, so without this the console input path
/// would stay suppressed for the rest of the session.
pub fn release_gui_for(tgid: u32) {
    if tgid == 0 {
        return;
    }
    let mut released = 0u32;
    for slot in GUI_OWNERS.iter() {
        if slot
            .compare_exchange(tgid, 0, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        {
            released += 1;
        }
    }
    if released > 0 {
        let _ = GUI_CLAIMS.fetch_update(
            Ordering::Relaxed,
            Ordering::Relaxed,
            |n| Some(n.saturating_sub(released)),
        );
        GUI_ACTIVE.store(GUI_CLAIMS.load(Ordering::Relaxed) > 0, Ordering::Relaxed);
    }
}

pub fn gui_active() -> bool {
    GUI_ACTIVE.load(Ordering::Relaxed)
}

/// Drop every GUI claim.
///
/// The shell calls this after it has reaped the compositor.  A `SIGKILL`ed
/// compositor never runs its `SYS_GUI(false)`, so without a reset the console
/// would stay suppressed (and input routed to evdev) after the session ended.
pub fn reset_gui_claims() {
    for slot in GUI_OWNERS.iter() {
        slot.store(0, Ordering::Relaxed);
    }
    GUI_CLAIMS.store(0, Ordering::Relaxed);
    GUI_ACTIVE.store(false, Ordering::Relaxed);
}

/// True while context switches use the lazy FPU policy.
pub fn lazy_fpu() -> bool {
    FPU_LAZY.load(Ordering::Relaxed)
}

/// Benchmark switch: false restores the unconditional fxsave/fxrstor path.
/// The policy is global; every CPU applies it on its next switch.
pub fn set_lazy_fpu(on: bool) {
    if !on {
        unsafe {
            cpu::clts();
            let t = current();
            if !t.is_null() && (*t).fpu_active == 0 {
                if (*t).fpu_live != 0 {
                    fpu_restore(&(*t).fpu);
                } else {
                    fpu_init();
                }
                (*t).fpu_active = 1;
            }
        }
    }
    FPU_LAZY.store(on, Ordering::Relaxed);
}

/// Reset the current task's FPU state after execve.  The next user x87/SSE
/// instruction takes #NM and starts from a fresh architectural state.
pub unsafe fn reset_fpu_current() {
    let t = current();
    if t.is_null() {
        return;
    }
    (*t).fpu = FpuState::new();
    (*t).fpu_live = 0;
    (*t).fpu_active = 0;
    cpu::stts();
}

/// PCID tag actually in use for context switches.
pub fn pcid_tagging() -> bool {
    crate::vmm::pcid_tagging()
}

/// Benchmark switch between tagged and untagged CR3 switching.
pub fn set_pcid_tagging(on: bool) {
    unsafe { crate::vmm::pcid_set_tagging(on) };
}

/// Install a PML4 immediately (execve) with the same tagging/fallback rules as
/// the context-switch path.
pub unsafe fn install_pml4(pml4: u64, pcid: u16) {
    if crate::vmm::pcid_tagging() {
        cpu::write_cr3_pcid(pml4, pcid);
    } else if crate::vmm::pcid_hw() {
        cpu::write_cr3_pcid(pml4, 0);
        cpu::invpcid_all();
    } else {
        let cr4 = cpu::read_cr4();
        cpu::write_cr4(cr4 & !(1 << 7));
        cpu::write_cr3(pml4);
        cpu::write_cr4(cr4);
    }
}

pub unsafe fn task_mut(pid: u32) -> Option<*mut Task> {
    if pid as usize >= MAX_TASKS || TASKS[pid as usize].used == 0 {
        None
    } else {
        Some(&mut TASKS[pid as usize] as *mut Task)
    }
}

/// A generation-checked reference to one task slot.
///
/// `task_mut(pid)` resolves a *slot number*, and slots are recycled: the same
/// number can name a different process two syscalls later.  This value carries
/// the slot's `group_gen`, which is assigned once at spawn and never reused
/// (it is `fetch_add`ed, not reset), so [`resolve`] can tell "the task I meant"
/// from "whatever now occupies its slot".
///
/// It is a value, not a borrow: it can be stored in a side table and resolved
/// later, which is exactly what the pidfd and wait paths need.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct TaskHandle {
    slot: u32,
    gen: u32,
}

impl TaskHandle {
    /// A handle that never resolves.  Useful as the "unused entry" value of a
    /// fixed table: the slot number is out of range, so `resolve` rejects it
    /// before touching `TASKS`.
    pub const fn unused() -> Self {
        TaskHandle {
            slot: u32::MAX,
            gen: 0,
        }
    }
    #[inline]
    pub fn slot(self) -> u32 {
        self.slot
    }
    #[inline]
    pub fn gen(self) -> u32 {
        self.gen
    }
}

/// Capture the identity of the live task in `pid`'s slot.
pub unsafe fn task_handle(pid: u32) -> Option<TaskHandle> {
    if pid as usize >= MAX_TASKS || TASKS[pid as usize].used == 0 {
        return None;
    }
    Some(TaskHandle {
        slot: pid,
        gen: TASKS[pid as usize].group_gen,
    })
}

/// Resolve a handle, returning `None` once the slot was reaped or reused.
///
/// This is the checked form of [`task_mut`]: a stale handle is a defined
/// "gone" answer instead of a pointer into the replacement task.
pub unsafe fn resolve(h: TaskHandle) -> Option<*mut Task> {
    if h.slot as usize >= MAX_TASKS {
        return None;
    }
    let t = &mut TASKS[h.slot as usize];
    if t.used == 0 || t.group_gen != h.gen {
        return None;
    }
    Some(t as *mut Task)
}

/// Prove that a handle names one task *instance*, not one slot.
///
/// White-box on purpose: forcing a real spawn onto a chosen slot would make
/// the test depend on allocator order.  The states written here (`live`,
/// `reaped`, `reused with a new generation`) are exactly what spawn and reap
/// produce; the scheduler lock is held for the whole window so a tick cannot
/// observe the synthetic slot.
pub unsafe fn handle_selftest() -> u32 {
    let _g = SCHED_LOCK.lock();
    let mut slot = None;
    for i in 0..MAX_TASKS {
        if TASKS[i].used == 0 && TASKS[i].state == TASK_UNUSED {
            slot = Some(i);
            break;
        }
    }
    let Some(i) = slot else {
        return 1;
    };
    let saved_gen = TASKS[i].group_gen;
    let saved_used = TASKS[i].used;

    // 1. Live task: handle and raw slot both resolve.
    TASKS[i].group_gen = 0x5A5A_0001;
    TASKS[i].used = 1;
    let h = task_handle(i as u32);
    let mut ok = h.is_some()
        && h.unwrap().slot() == i as u32
        && h.unwrap().gen() != 0
        && resolve(h.unwrap()).is_some()
        && task_mut(i as u32).is_some();

    // 2. Reaped: handle stops resolving.
    TASKS[i].used = 0;
    ok = ok && resolve(h.unwrap()).is_none();

    // 3. Slot reused by a different process: the stale handle is still
    //    rejected, while the raw `task_mut` form cannot tell the difference.
    TASKS[i].group_gen = 0x5A5A_0002;
    TASKS[i].used = 1;
    ok = ok
        && resolve(h.unwrap()).is_none()
        && task_mut(i as u32).is_some()
        && resolve(task_handle(i as u32).unwrap()).is_some();

    TASKS[i].used = saved_used;
    TASKS[i].group_gen = saved_gen;
    if ok {
        0
    } else {
        1
    }
}



/// Drop this task's reference on its descriptor table.  When the last
/// `CLONE_FILES` thread (or the sole process) exits, the table closes every
/// remaining open file description.  Idempotent: the pointer is cleared first.
pub unsafe fn close_task_fds(t: *mut Task) {
    if t.is_null() {
        return;
    }
    let table = (*t).fdtable;
    (*t).fdtable = ptr::null_mut();
    if !table.is_null() {
        fdtable::put(table);
    }
}

/// Return the task's descriptor table, creating the stdio table lazily on the
/// first descriptor operation.  Returns null only when the heap is exhausted.
pub unsafe fn task_fdtable(t: *mut Task) -> *mut fdtable::FdTable {
    if t.is_null() {
        return ptr::null_mut();
    }
    if (*t).fdtable.is_null() {
        if let Some(table) = fdtable::create() {
            (*t).fdtable = table;
        }
    }
    (*t).fdtable
}

/// Non-allocating peek used by hot syscall paths.
#[inline]
pub unsafe fn peek_fdtable(t: *mut Task) -> *mut fdtable::FdTable {
    if t.is_null() {
        ptr::null_mut()
    } else {
        (*t).fdtable
    }
}

/// `CLONE_FILES`: make `dst` share `src`'s table (one extra table reference).
pub unsafe fn share_fd_table(src: *mut Task, dst: *mut Task) -> bool {
    if src.is_null() || dst.is_null() {
        return false;
    }
    let table = task_fdtable(src);
    if table.is_null() {
        return false;
    }
    fdtable::retain(table);
    (*dst).fdtable = table;
    true
}

/// Spawn/exec inheritance: copy the parent's non-`CLOEXEC` descriptors into a
/// fresh table for `dst`.  A parent without a table still gives the child the
/// standard console descriptors.
pub unsafe fn inherit_fd_table(src: *mut Task, dst: *mut Task) -> bool {
    if dst.is_null() {
        return false;
    }
    let table = if src.is_null() || (*src).fdtable.is_null() {
        fdtable::create()
    } else {
        fdtable::copy_for_spawn((*src).fdtable)
    };
    match table {
        Some(t) => {
            (*dst).fdtable = t;
            true
        }
        None => false,
    }
}

/// Fork: copy every descriptor, including close-on-exec flags and the shared
/// open-file descriptions.  Unlike exec inheritance, CLOEXEC entries remain
/// present because a subsequent exec in the child must still close them.
pub unsafe fn fork_fd_table(src: *mut Task, dst: *mut Task) -> bool {
    if dst.is_null() {
        return false;
    }
    let table = if src.is_null() || (*src).fdtable.is_null() {
        fdtable::create()
    } else {
        fdtable::copy_for_fork((*src).fdtable)
    };
    match table {
        Some(t) => {
            (*dst).fdtable = t;
            true
        }
        None => false,
    }
}

/// `close_range(CLOSE_RANGE_UNSHARE)`: give this task a private copy of its
/// descriptor table (including CLOEXEC flags), then drop the old reference.
pub unsafe fn unshare_fd_table(t: *mut Task) -> bool {
    if t.is_null() {
        return false;
    }
    let old = (*t).fdtable;
    let table = if old.is_null() {
        fdtable::create()
    } else {
        fdtable::copy_for_fork(old)
    };
    let Some(new) = table else { return false };
    (*t).fdtable = new;
    if !old.is_null() {
        fdtable::put(old);
    }
    true
}

/// Block until a child exits, then return its exit code. Does not reap.
/// `parent` is the caller's process id: only the process that created the
/// child may wait for it.  Threads are not waitable (their group leader is).
pub fn wait_pid(pid: u32, parent: u32) -> i64 {
    unsafe { wait_pid_blocking(pid, parent) }
}

pub unsafe fn current() -> *mut Task {
    smp::this_cpu().current.load(Ordering::Relaxed)
}

pub unsafe fn current_task() -> &'static mut Task {
    &mut *current()
}

pub fn current_pid() -> u32 {
    unsafe {
        let t = current();
        if t.is_null() {
            0
        } else {
            (*t).id
        }
    }
}

pub fn current_is_user() -> bool {
    unsafe {
        let t = current();
        if t.is_null() {
            false
        } else {
            (*t).user != 0
        }
    }
}

pub unsafe fn set_current(t: *mut Task) {
    smp::this_cpu().current.store(t, Ordering::Relaxed);
}

unsafe fn enqueue_locked(t: *mut Task) {
    if t.is_null() || (*t).on_rq != 0 {
        return;
    }
    // Stamp the runnable instant before publishing the task.  This is the
    // single place every wake path funnels through, so `/proc/<pid>/schedstat`
    // reports the same wait time the scheduler actually observed.  `1` is the
    // sentinel-safe floor: zero means "not enqueued" at the pick site.
    (*t).enq_ms = crate::pit::uptime_ms().max(1);
    let p = ((*t).priority as usize) & (PRIO_LEVELS - 1);
    (*t).next = ptr::null_mut();
    (*t).on_rq = 1;
    if QUEUE_TAIL[p].is_null() {
        QUEUE_HEAD[p] = t;
    } else {
        (*QUEUE_TAIL[p]).next = t;
    }
    QUEUE_TAIL[p] = t;
    READY_BITMAP.fetch_or(1u32 << p, Ordering::Release);
}

unsafe fn enqueue(t: *mut Task) {
    {
        let _g = SCHED_LOCK.lock();
        enqueue_locked(t);
    }
    smp::kick_idle_cpus();
}

unsafe fn remove_from_queues_locked(t: *mut Task) {
    for p in 0..PRIO_LEVELS {
        let mut prev: *mut Task = ptr::null_mut();
        let mut cur = QUEUE_HEAD[p];
        let mut guard = 0;
        while !cur.is_null() && guard < MAX_TASKS * 2 {
            guard += 1;
            if cur == t {
                if prev.is_null() {
                    QUEUE_HEAD[p] = (*cur).next;
                } else {
                    (*prev).next = (*cur).next;
                }
                if QUEUE_TAIL[p] == cur {
                    QUEUE_TAIL[p] = prev;
                }
                (*cur).next = ptr::null_mut();
                (*cur).on_rq = 0;
                if QUEUE_HEAD[p].is_null() {
                    QUEUE_TAIL[p] = ptr::null_mut();
                    READY_BITMAP.fetch_and(!(1u32 << p), Ordering::Release);
                }
                return;
            }
            prev = cur;
            cur = (*cur).next;
        }
    }
}

unsafe fn remove_from_queues(t: *mut Task) {
    let _g = SCHED_LOCK.lock();
    remove_from_queues_locked(t);
}

fn cpu_eligible(t: *mut Task, cpu: usize) -> bool {
    unsafe {
        let pin = (*t).pinned_cpu;
        pin < 0 || pin as usize == cpu
    }
}

/// Pop the highest-priority task this CPU may run.  APs skip BSP-pinned
/// ring-3/Linux tasks but steal any eligible kernel thread.
unsafe fn pick_next_locked(cpu: usize) -> *mut Task {
    let mut bitmap = READY_BITMAP.load(Ordering::Acquire);
    while bitmap != 0 {
        let p = bitmap.trailing_zeros() as usize;
        let mut prev: *mut Task = ptr::null_mut();
        let mut cur = QUEUE_HEAD[p];
        let mut guard = 0;
        while !cur.is_null() && guard < MAX_TASKS * 2 {
            guard += 1;
            let next = (*cur).next;
            if (*cur).state != TASK_READY || (*cur).used == 0 {
                if prev.is_null() {
                    QUEUE_HEAD[p] = next;
                } else {
                    (*prev).next = next;
                }
                if QUEUE_TAIL[p] == cur {
                    QUEUE_TAIL[p] = prev;
                }
                (*cur).next = ptr::null_mut();
                (*cur).on_rq = 0;
                if QUEUE_HEAD[p].is_null() {
                    QUEUE_TAIL[p] = ptr::null_mut();
                    READY_BITMAP.fetch_and(!(1u32 << p), Ordering::Release);
                }
                cur = next;
                continue;
            }
            if cpu_eligible(cur, cpu) {
                // Close the runnable interval before handing the CPU over.
                // `enq_ms` is nonzero for every task that has ever been
                // enqueued; zero means a freshly constructed idle task, whose
                // delay is not meaningful.
                let now = crate::pit::uptime_ms();
                if (*cur).enq_ms != 0 {
                    (*cur).run_delay_ms = (*cur)
                        .run_delay_ms
                        .saturating_add(now.saturating_sub((*cur).enq_ms));
                }
                (*cur).enq_ms = 0;
                (*cur).timeslices = (*cur).timeslices.saturating_add(1);
                if prev.is_null() {
                    QUEUE_HEAD[p] = next;
                } else {
                    (*prev).next = next;
                }
                if QUEUE_TAIL[p] == cur {
                    QUEUE_TAIL[p] = prev;
                }
                (*cur).next = ptr::null_mut();
                (*cur).on_rq = 0;
                if QUEUE_HEAD[p].is_null() {
                    QUEUE_TAIL[p] = ptr::null_mut();
                    READY_BITMAP.fetch_and(!(1u32 << p), Ordering::Release);
                }
                return cur;
            }
            prev = cur;
            cur = next;
        }
        // Every entry at this priority is pinned elsewhere; mask it in the
        // local bitmap instead of spinning on the global one.
        bitmap &= !(1u32 << p);
        if QUEUE_HEAD[p].is_null() {
            READY_BITMAP.fetch_and(!(1u32 << p), Ordering::Release);
        }
    }
    ptr::null_mut()
}

/// One-second load-average sampling, as Linux does it.
///
/// `/proc/loadavg` and `sysinfo(2).loads[]` used to report synthetic zeros
/// because "no 1/5/15-minute load sampling exists".  That was honest but
/// useless: `uptime`, `top`, `htop` and every monitoring agent read those
/// numbers.  The kernel already knows the runnable count, so the sampling is
/// cheap and follows Linux's own algorithm verbatim (`kernel/sched/loadavg.c`):
/// every 5 s take the runnable count and fold it into three exponentially
/// decaying averages with the same fixed-point constants, so the values have
/// the same meaning and the same time constants as a Linux system's.
///
/// Load is `nr_running`: tasks in TASK_READY/TASK_RUNNING minus the per-CPU
/// idle tasks.  Interruptible sleepers are excluded, matching Linux's
/// definition rather than inflating the figure.
const LOAD_FSHIFT: u32 = 11;
const LOAD_FIXED_1: u64 = 1 << LOAD_FSHIFT;
/// 1/exp(5s/60s), 1/exp(5s/300s), 1/exp(5s/900s) in fixed point — Linux's
/// EXP_1/EXP_5/EXP_15 for its 5-second LOAD_FREQ.
const LOAD_EXP_1: u64 = 1884;
const LOAD_EXP_5: u64 = 2014;
const LOAD_EXP_15: u64 = 2037;
/// Linux's `LOAD_FREQ` is 5*HZ+1; the exponential constants above are defined
/// for a 5-second step, so the cadence must match or the decay is 5x wrong.
const LOAD_SAMPLE_MS: u32 = 5000;

/// Fixed-point avenrun[0..3] in units of FIXED_1.
static LOAD_AVENRUN: [AtomicU32; 3] = [
    AtomicU32::new(0),
    AtomicU32::new(0),
    AtomicU32::new(0),
];
/// PIT milliseconds of the last load sample (0 = never sampled).
static LOAD_LAST_MS: AtomicU32 = AtomicU32::new(0);
/// Set while a CPU is folding a sample, so two CPUs cannot interleave.
static LOAD_BUSY: AtomicBool = AtomicBool::new(false);

/// Linux's `calc_load(load, exp, active)`, transcribed exactly:
///
///   newload = load*exp + active*(FIXED_1-exp);
///   if (active >= load) newload += FIXED_1-1;   // round up
///   return newload / FIXED_1;
///
/// **`load` and `active` must be in the same units.**  Linux's `avenrun[]` is
/// fixed point (a load of 1.0 is `FIXED_1`), and `nr_running` is a plain task
/// count, so `calc_load`'s caller scales `delta`/`active` up by `FIXED_1`
/// before the fold.  Doing that is not an optimisation: without the scale the
/// recurrence converges to `count/FIXED_1`, i.e. a load of one task reports as
/// 0.0005 and rounds to 0.00 in `/proc/loadavg` -- indistinguishable from the
/// fabricated zero this replaces.  A host-side check of this exact function
/// with `active = count*FIXED_1` converges to `count*FIXED_1`, and with a raw
/// `count` it does not.
fn calc_load(load: u64, exp: u64, active: u64) -> u64 {
    let mut newload = load.saturating_mul(exp)
        .saturating_add(active.saturating_mul(LOAD_FIXED_1 - exp));
    if active >= load {
        newload = newload.saturating_add(LOAD_FIXED_1 - 1);
    }
    newload / LOAD_FIXED_1
}

/// Fold `runnable` (a plain task count) into the three decaying averages.
fn load_fold(runnable: u64) {
    // Scale the count to fixed point once; `calc_load` requires both of its
    // value arguments in the same units as `avenrun`.
    let active = runnable.saturating_mul(LOAD_FIXED_1);
    for (i, exp) in [LOAD_EXP_1, LOAD_EXP_5, LOAD_EXP_15].iter().enumerate() {
        let prev = LOAD_AVENRUN[i].load(Ordering::Relaxed) as u64;
        let next = calc_load(prev, *exp, active);
        LOAD_AVENRUN[i].store(next.min(u32::MAX as u64) as u32, Ordering::Relaxed);
    }
}

/// Called from the scheduler's safe points; cheap enough to call often because
/// it returns immediately until 5 s have elapsed.
pub fn sample_loadavg() {
    if !ready() {
        return;
    }
    let now = crate::pit::uptime_ms() as u32;
    let last = LOAD_LAST_MS.load(Ordering::Relaxed);
    if last != 0 && now.wrapping_sub(last) < LOAD_SAMPLE_MS {
        return;
    }
    if LOAD_BUSY.swap(true, Ordering::AcqRel) {
        return;
    }
    let runnable = ready_count_not_idle();
    LOAD_LAST_MS.store(now.max(1), Ordering::Relaxed);
    load_fold(runnable as u64);
    LOAD_BUSY.store(false, Ordering::Release);
}

/// Runnable tasks that actually want CPU, excluding per-CPU idle tasks.
fn ready_count_not_idle() -> usize {
    unsafe {
        let _g = SCHED_LOCK.lock();
        let mut n = 0usize;
        for t in TASKS.iter() {
            if t.used == 0 {
                continue;
            }
            if !matches!(t.state, TASK_READY | TASK_RUNNING) {
                continue;
            }
            let ptr = t as *const Task as *mut Task;
            if is_idle_task(ptr) {
                continue;
            }
            n += 1;
        }
        n
    }
}

/// The three load averages in thousandths, which is the representation
/// `/proc/loadavg` prints and `sysinfo(2).loads[]` uses (`loads[]` is
/// `avenrun[i] << SI_LOAD_SHIFT`, and SI_LOAD_SHIFT is 16 — callers scale).
pub fn loadavg_milli() -> [u32; 3] {
    let mut out = [0u32; 3];
    for i in 0..3 {
        let fixed = LOAD_AVENRUN[i].load(Ordering::Relaxed) as u64;
        out[i] = (fixed.saturating_mul(1000) / LOAD_FIXED_1) as u32;
    }
    out
}

pub fn ready_count() -> usize {
    unsafe {
        let _g = SCHED_LOCK.lock();
        let mut n = 0;
        for p in 0..PRIO_LEVELS {
            let mut cur = QUEUE_HEAD[p];
            let mut guard = 0;
            while !cur.is_null() && guard < MAX_TASKS * 2 {
                guard += 1;
                n += 1;
                cur = (*cur).next;
            }
        }
        n
    }
}

fn cpu_idle(cpu: usize) -> *mut Task {
    smp::cpu_of(cpu).idle.load(Ordering::Relaxed)
}

pub fn is_idle_task(t: *mut Task) -> bool {
    for i in 0..smp::MAX_CPUS {
        if cpu_idle(i) == t {
            return true;
        }
    }
    false
}

/// Publish the task saved by the previous context switch, now that the
/// incoming task is running.  This is what keeps a task invisible to other
/// CPUs until its registers are completely off the old stack.
#[no_mangle]
pub extern "C" fn sched_publish_pending() {
    let cpu = smp::cpu_index();
    let pc = smp::cpu_of(cpu);
    let pending = pc.pending.swap(ptr::null_mut(), Ordering::AcqRel);
    if pending.is_null() {
        return;
    }
    unsafe {
        {
            let _g = SCHED_LOCK.lock();
            (*pending).on_cpu = -1;
            if (*pending).state == TASK_READY && !is_idle_task(pending) {
                enqueue_locked(pending);
            }
        }
    }
    smp::kick_idle_cpus();
}

pub unsafe fn schedule() {
    // Teardown paths defer pipe wakeups while they hold the scheduler lock.
    // Draining here (before taking it) keeps kills prompt even when no timer
    // tick intervenes.  Callers must not hold SCHED_LOCK.
    drain_deferred_wakes();
    // PTY hangup events are produced from descriptor teardown, which may run
    // under SCHED_LOCK.  Deliver the SIGHUP/SIGCONT work here, outside it.
    crate::linux::drain_pty_events();
    // Reclaim zombies whose parent can never collect them.  This runs at a
    // schedulable safe point next to `reap_dead_threads`, never from the shell
    // prompt, so a browser's orphaned children cannot pin the table while the
    // shell is blocked inside `run`.  One bounded batch per pass.
    run_due_sweep();
    let flags = cpu::save_and_disable();
    if !ready() {
        cpu::restore_flags(flags);
        return;
    }
    let cpu = smp::cpu_index();
    let pc = smp::cpu_of(cpu);
    let prev = current();
    if prev.is_null() {
        cpu::restore_flags(flags);
        return;
    }
    // CLONE_THREAD siblings are not waitable and their slot/kernel stack must
    // not leak.  BSP-only: Linux address spaces are BSP-private here.
    if DEAD_THREADS.swap(false, Ordering::Relaxed) {
        reap_dead_threads();
    }

    let mut next;
    let mut kick = false;
    let mut no_switch = false;
    {
        let _g = SCHED_LOCK.lock();
        // Capture the state the task gave up the CPU in.  A task that blocked
        // or slept switched voluntarily (`nvcsw`); one that was still runnable
        // when the tick preempted it did not (`nivcsw`).  `getrusage`, `times`
        // and `/proc/<pid>/status` report the pair.
        let prev_state = (*prev).state;
        if (*prev).state == TASK_RUNNING {
            (*prev).state = TASK_READY;
        }
        // Keep on_cpu set until the context is saved.  A waker that sees
        // on_cpu >= 0 only marks READY; the publish path enqueues it.
        pc.pending.store(prev, Ordering::Release);
        next = pick_next_locked(cpu);
        if next.is_null() {
            next = cpu_idle(cpu);
        }
        if next.is_null() || next == prev {
            (*prev).state = TASK_RUNNING;
            (*prev).on_cpu = cpu as i8;
            pc.pending.store(ptr::null_mut(), Ordering::Release);
            no_switch = true;
        } else {
            // Only a real context switch retires the counters; a wakeup that
            // reschedules the same task is not a switch.
            if (*prev).used != 0 {
                if prev_state == TASK_RUNNING || prev_state == TASK_READY {
                    (*prev).nivcsw += 1;
                } else {
                    (*prev).nvcsw += 1;
                }
            }
            (*next).state = TASK_RUNNING;
            (*next).on_cpu = cpu as i8;
            if (*next).last_cpu >= 0 && (*next).last_cpu != cpu as i8 {
                (*next).migrations = (*next).migrations.saturating_add(1);
                pc.migrations.fetch_add(1, Ordering::Relaxed);
            }
            (*next).last_cpu = cpu as i8;
            pc.current.store(next, Ordering::Release);
            pc.switches.fetch_add(1, Ordering::Relaxed);
            pc.last_pid.store((*next).id, Ordering::Relaxed);
            pc.need_resched.store(false, Ordering::Relaxed);
            kick = READY_BITMAP.load(Ordering::Relaxed) != 0;
        }
    }
    if no_switch {
        cpu::restore_flags(flags);
        return;
    }

    gdt::set_kernel_stack((*next).kernel_stack_top);
    gdt::set_ldt(
        (*next).ldt as u64,
        (*next).ldt_entries as u32 * 8,
    );
    gdt::set_io_bitmap(
        (*next).io_bitmap as *const u8,
        if (*next).io_bitmap.is_null() { 0 } else { (*next).id + 1 },
    );
    let cur_base = cpu::read_cr3_base();
    if crate::vmm::pcid_tagging() {
        let epoch = crate::vmm::pcid_epoch();
        if pc.pcid_epoch.load(Ordering::Relaxed) != epoch {
            // A tagging-mode transition flushed this CPU; rewrite CR3 even if
            // the incoming PML4 base is unchanged so it gets its own tag.
            pc.pcid_epoch.store(epoch, Ordering::Relaxed);
            if (*next).pml4 != 0 {
                cpu::write_cr3_pcid((*next).pml4, (*next).pcid);
            }
        } else if (*next).pml4 != 0 && (*next).pml4 != cur_base {
            // Each live address space owns a unique PCID; switching tags is
            // enough and the outgoing context's TLB entries stay resident.
            cpu::write_cr3_pcid((*next).pml4, (*next).pcid);
        }
    } else if (*next).pml4 != 0 && (*next).pml4 != cur_base {
        if crate::vmm::pcid_hw() {
            // No-tag mode: everything shares PCID 0, so this switch must
            // invalidate all contexts (global pages included).
            cpu::write_cr3_pcid((*next).pml4, 0);
            cpu::invpcid_all();
        } else {
            // Toggle PGE so the kernel's global identity-map entries cannot
            // shadow a Linux task's private low-window mappings.
            let cr4 = cpu::read_cr4();
            cpu::write_cr4(cr4 & !(1 << 7));
            cpu::write_cr3((*next).pml4);
            cpu::write_cr4(cr4);
        }
    }
    if cpu == 0 {
        crate::linux::flush_pending_mm();
    }
    cpu::wrmsr(MSR_FS_BASE, (*next).fs_base);
    cpu::wrmsr(MSR_KERNEL_GS_BASE, (*next).gs_base);
    fpu_switch(prev, next);
    // Hardware perf counters are per logical CPU: accumulate the outgoing
    // task's counters and program the incoming task's before the register
    // switch.  This is a no-op unless a real PMU accepted a hardware event.
    crate::perf::switch_out(prev, cpu);
    crate::perf::switch_in(next, cpu);
    crate::pkey::switch_to(prev, next);
    if kick {
        smp::kick_idle_cpus();
    }
    let prev_rsp = &mut (*prev).rsp as *mut u64;
    if sched_switch(prev_rsp, (*next).rsp) == 0 {
        sched_publish_pending();
        cpu::restore_flags(flags);
    }
}

pub fn yield_now() {
    unsafe {
        let flags = cpu::save_and_disable();
        schedule();
        cpu::restore_flags(flags);
    }
}

pub fn request_resched() {
    smp::this_cpu().need_resched.store(true, Ordering::Relaxed);
}

pub fn preempt_point() {
    if smp::this_cpu().need_resched.swap(false, Ordering::Relaxed) && ready() {
        yield_now();
    }
}

pub fn wait_input() -> u8 {
    loop {
        unsafe {
            let flags = cpu::save_and_disable();
            if let Some(b) = crate::input::try_pop() {
                cpu::restore_flags(flags);
                return b;
            }
            let t = current();
            {
                let _g = SCHED_LOCK.lock();
                (*t).wait_kind = WAIT_INPUT;
                (*t).wake_tick = 0;
                (*t).state = TASK_BLOCKED;
            }
            schedule();
            {
                let _g = SCHED_LOCK.lock();
                (*t).wait_kind = WAIT_NONE;
            }
            cpu::restore_flags(flags);
        }
    }
}

pub fn sleep_ms(ms: u64) {
    if ms == 0 {
        yield_now();
        return;
    }
    unsafe {
        let flags = cpu::save_and_disable();
        let target = crate::pit::ticks() + ms;
        while crate::pit::ticks() < target {
            let t = current();
            {
                let _g = SCHED_LOCK.lock();
                (*t).wake_tick = target;
                (*t).state = TASK_SLEEPING;
                // Sleeping must not change the scheduling priority.  The
                // historical one-level decrement per call was permanent, so
                // any task that polled or slept in a loop (nanosleep chunks a
                // request into 10 ms sleeps, the network and PTY paths sleep
                // every 2-5 ms) eventually outranked the shell: a priority
                // inversion, not fairness.
                (*t).ticks_left = (*t).quantum;
            }
            schedule();
        }
        cpu::restore_flags(flags);
    }
}

pub fn wake_input_waiters() {
    if !ready() {
        return;
    }
    let mut n = 0;
    unsafe {
        let _g = SCHED_LOCK.lock();
        for t in TASKS.iter_mut() {
            if t.used != 0 && t.state == TASK_BLOCKED && t.wait_kind == WAIT_INPUT {
                t.state = TASK_READY;
                t.wait_kind = WAIT_NONE;
                if t.on_cpu < 0 {
                    enqueue_locked(t as *mut Task);
                    n += 1;
                }
            }
        }
    }
    if n > 0 {
        smp::kick_idle_cpus();
    }
}

fn wake_sleepers() {
    let now = crate::pit::ticks();
    let mut n = 0;
    unsafe {
        let _g = SCHED_LOCK.lock();
        for t in TASKS.iter_mut() {
            if t.used == 0 || t.wake_tick == 0 || t.wake_tick > now {
                continue;
            }
            // SLEEPING is `sleep_ms`; BLOCKED with a deadline is a blocking
            // wait (thread join, futex) that also needs a timeout wake.
            if t.state == TASK_SLEEPING || t.state == TASK_BLOCKED {
                t.state = TASK_READY;
                t.wake_tick = 0;
                if t.on_cpu < 0 {
                    enqueue_locked(t as *mut Task);
                    n += 1;
                }
            }
        }
    }
    if n > 0 {
        smp::kick_idle_cpus();
    }
}

pub fn on_tick(frame: &mut TrapFrame) {
    drain_deferred_wakes();
    wake_sleepers();
    // Arm the periodic zombie sweep.  This only sets a flag; the pass runs at
    // the next `schedule()` safe point because releasing a slot tears down
    // page tables and runs a TLB shootdown, which must not happen in the timer
    // interrupt with the interrupted task's locks still held.
    request_sweep_if_due();
    // Fold the runnable count into the 1/5/15-minute averages every 5 s.  This
    // returns immediately until the interval elapses, and it takes SCHED_LOCK
    // itself, which is safe here because the tick path has not taken it yet.
    sample_loadavg();
    if !ready() {
        return;
    }
    let pc = smp::this_cpu();
    pc.ticks.fetch_add(1, Ordering::Relaxed);
    unsafe {
        let t = current();
        if t.is_null() {
            return;
        }
        if t != pc.idle.load(Ordering::Relaxed) {
            pc.task_ticks.fetch_add(1, Ordering::Relaxed);
        }
        (*t).cpu_ticks += 1;
        // Split the tick by the privilege level the timer interrupted.  The
        // idle task and kernel threads only ever take kernel ticks, so this is
        // the user/system split `getrusage` and `times(2)` report.
        if frame.is_user() {
            (*t).user_ticks += 1;
            pc.user_ticks.fetch_add(1, Ordering::Relaxed);
        } else {
            (*t).sys_ticks += 1;
            pc.sys_ticks.fetch_add(1, Ordering::Relaxed);
        }
        if frame.is_user() {
            if (*t).ticks_left > 0 {
                (*t).ticks_left -= 1;
            }
            if (*t).ticks_left == 0 {
                (*t).ticks_left = (*t).quantum;
                pc.need_resched.store(true, Ordering::Relaxed);
            }
            if pc.need_resched.swap(false, Ordering::Relaxed) {
                schedule();
            }
        } else {
            pc.need_resched.store(true, Ordering::Relaxed);
        }
    }
}

unsafe fn alloc_slot() -> Option<usize> {
    for (i, t) in TASKS.iter().enumerate() {
        if t.used == 0 {
            return Some(i);
        }
    }
    None
}

/// `alloc_slot` with a diagnostic on failure.
///
/// Every user-visible spawn goes through this: a bare `None` used to surface
/// only as ENOMEM, which is how the Firefox content process died with 1.5 GiB
/// free and no kernel message.  Printing here covers the Linux fork, clone,
/// native fork, native thread and native spawn paths without each having to
/// remember to report.
unsafe fn alloc_slot_or_report(what: &str) -> Option<usize> {
    match alloc_slot() {
        Some(s) => Some(s),
        None => {
            let used = TASKS.iter().filter(|t| t.used != 0).count();
            report_slot_exhaustion(what, used);
            None
        }
    }
}

/// `alloc_kstack` with a diagnostic on failure.  A slot without a stack is
/// still a failed spawn; report it separately from table exhaustion so the
/// log names the real resource.
unsafe fn alloc_kstack_or_report(what: &str) -> Option<(usize, u64)> {
    match alloc_kstack() {
        Some(v) => Some(v),
        None => {
            let used = TASKS.iter().filter(|t| t.used != 0).count();
            crate::kprintln!(
                "sched: no free kernel stack ({}: used={} max={})",
                what,
                used,
                MAX_TASKS
            );
            None
        }
    }
}

unsafe fn alloc_kstack() -> Option<(usize, u64)> {
    // Prefer this CPU's cache: the slot's PTEs are already mapped, so reuse
    // costs one clear (60 KiB) instead of 15 page allocations, 15 PTE stores
    // and a later TLB shootdown.  The clear is the isolation step: a reused
    // stack must never expose the previous task's syscall frames.
    let cpu = smp::cpu_index();
    if cpu < smp::MAX_CPUS {
        let n = KSTACK_CACHE_N[cpu] as usize;
        if n > 0 && n <= KSTACK_CACHE_LEN {
            let slot = KSTACK_CACHE[cpu][n - 1] as usize;
            KSTACK_CACHE_N[cpu] = (n - 1) as u8;
            if slot < MAX_TASKS
                && KSTACK_MAPPED[slot]
                && KSTACK_CACHED[slot]
                && !KSTACK_OWNED[slot]
            {
                KSTACK_CACHED[slot] = false;
                KSTACK_OWNED[slot] = true;
                // Paint, don't just zero: this is both the isolation clear
                // (no previous task data survives) and the high-water meter.
                crate::kstack::prepare_slot(slot);
                return Some((slot, vmm::kstack_top(slot)));
            }
        }
    }
    for i in 0..MAX_TASKS {
        if !KSTACK_MAPPED[i] {
            let top = vmm::map_kstack(i, &mut || pmm::alloc_zeroed_page())?;
            KSTACK_MAPPED[i] = true;
            KSTACK_OWNED[i] = true;
            crate::kstack::prepare_slot(i);
            return Some((i, top));
        }
    }
    None
}

/// Return a kernel stack to this CPU's cache without touching its PTEs.
/// Returns false when the cache is full, in which case the caller must run
/// the unmap + `smp::tlb_shootdown` path to keep resident stacks bounded.
/// Caller holds `SCHED_LOCK`.
unsafe fn release_kstack_cached(slot: usize) -> bool {
    if slot >= MAX_TASKS || !KSTACK_MAPPED[slot] {
        return false;
    }
    KSTACK_OWNED[slot] = false;

    if KSTACK_CACHED[slot] {
        // Already cached (should not happen): treat as handled so the slot is
        // never mapped twice.
        return true;
    }
    let cpu = smp::cpu_index();
    if cpu < smp::MAX_CPUS {
        let n = KSTACK_CACHE_N[cpu] as usize;
        if n < KSTACK_CACHE_LEN {
            KSTACK_CACHE[cpu][n] = slot as u16;
            KSTACK_CACHE_N[cpu] = (n + 1) as u8;
            KSTACK_CACHED[slot] = true;
            return true;
        }
    }
    false
}

/// Drop a stack that was mapped but never handed to a live task (a create
/// failure after `alloc_kstack`).  Prefers the per-CPU cache; the caller
/// holds `SCHED_LOCK`, so the unmap fallback is serialised.
unsafe fn discard_kstack(slot: usize) {
    if release_kstack_cached(slot) {
        return;
    }
    vmm::unmap_kstack(slot, |pa| pmm::free_page(pa));
    KSTACK_MAPPED[slot] = false;
    KSTACK_CACHED[slot] = false;
}

unsafe fn init_task(
    slot: usize,
    name: &str,
    priority: u8,
    quantum: u32,
    parent: u32,
    user: bool,
) -> *mut Task {
    let t = &mut TASKS[slot] as *mut Task;
    (*t).state = TASK_UNUSED;
    (*t).user = user as u8;
    (*t).wait_kind = WAIT_NONE;
    (*t).priority = priority;
    (*t).nice = 0;
    (*t).id = slot as u32;
    (*t).tgid = slot as u32;
    (*t).tid = slot as u32;
    (*t).fs_base = 0;
    (*t).gs_base = 0;
    (*t).clear_tid = 0;
    (*t).thread = 0;
    (*t).detached = 0;
    (*t).mm_held = 0;
    (*t).pcid = 0;
    (*t).fpu_live = 0;
    (*t).fpu_active = 0;
    (*t).group_gen = NEXT_GROUP_GEN.fetch_add(1, Ordering::Relaxed);
    (*t).pgid = slot as u32;
    (*t).session = 0;
    (*t).stop_sig = 0;
    (*t).stop_unreported = 0;
    (*t).cont_unreported = 0;
    (*t).cred = crate::cred::Cred::ROOT;
    (*t).exit_sig = 0;
    (*t).vfork_done = 0;
    (*t).nnp = 0;
    (*t).landlock = 0;
    (*t).pkru = crate::pkey::INIT_PKRU;
    (*t).landlock_domain = 0;
    (*t).dumpable = 1;
    (*t).seccomp = 0;
    (*t).seccomp_filter = 0;
    (*t).sig_state = 0;
    (*t).sig_blocked = 0;
    (*t).sig_force = 0;
    (*t).altstack_sp = 0;
    (*t).altstack_size = 0;
    (*t).altstack_flags = 0;
    // A recycled slot must not inherit the previous owner's command line.
    set_exec_args(slot as u32, &[], &[]);
    // Task slots are recycled, so every per-task field must be reset here: a
    // stale cwd would make a fresh process resolve relative paths in the
    // previous owner's directory.  `cwd == 0` means `/` (see `vfs::cwd_prefix`).
    (*t).cwd = 0;
    (*t).cwd_gen = 0;
    (*t).parent = parent;
    (*t).parent_gen = 0;
    if parent != 0 {
        if let Some(p) = task_mut(parent) {
            (*t).parent_gen = (*p).group_gen;
        }
    }
    (*t).orphaned = 0;
    (*t).zombie_since = 0;
    (*t).start_ms = crate::pit::uptime_ms();
    (*t).vm_peak_bytes = 0;
    (*t).ldt = ptr::null_mut();
    (*t).ldt_entries = 0;
    (*t).io_bitmap = ptr::null_mut();
    FORKS.fetch_add(1, Ordering::Relaxed);
    (*t).kill = 0;
    (*t).used = 1;
    (*t).ticks_left = quantum;
    (*t).quantum = quantum;
    (*t).cpu_ticks = 0;
    (*t).user_ticks = 0;
    (*t).sys_ticks = 0;
    (*t).min_flt = 0;
    (*t).maj_flt = 0;
    (*t).nvcsw = 0;
    (*t).nivcsw = 0;
    (*t).enq_ms = 0;
    (*t).run_delay_ms = 0;
    (*t).timeslices = 0;
    (*t).max_rss_pages = 0;
    // Slot recycling must reset every added per-task field.  `pdeathsig` in
    // particular is a *behaviour* leak: a recycled slot would inherit the
    // previous owner's death signal, and `PR_GET_PDEATHSIG` would report a
    // value this task never set.  The I/O counters are the same class of
    // stale state -- a fresh process would start with another's byte counts.
    (*t).pdeathsig = 0;
    (*t).rchar = 0;
    (*t).wchar = 0;
    (*t).syscr = 0;
    (*t).syscw = 0;
    (*t).child_utime = 0;
    (*t).child_stime = 0;
    (*t).child_min_flt = 0;
    (*t).child_maj_flt = 0;
    (*t).child_nvcsw = 0;
    (*t).child_nivcsw = 0;
    (*t).child_max_rss_pages = 0;
    (*t).wake_tick = 0;
    (*t).rsp = 0;
    (*t).entry = 0;
    (*t).user_stack = 0;
    (*t).brk_start = 0;
    (*t).brk = 0;
    (*t).exit_code = 0;
    (*t).fb_mapped = false;
    (*t).mmap_next = crate::user::USER_MMAP_BASE;
    (*t).mmap_used = [0u64; 128];
    (*t).vdso_pa = 0;
    (*t).vdso_mono_ms = 0;
    (*t).vdso_real_ms = 0;
    (*t).vdso_uid = 0;
    (*t).vdso_gid = 0;
    (*t).entry_fn = 0;
    (*t).abi = 0;
    (*t).next = ptr::null_mut();
    (*t).fdtable = ptr::null_mut();
    (*t).fpu = FpuState::new();
    (*t).pinned_cpu = -1;
    (*t).on_cpu = -1;
    (*t).last_cpu = -1;
    (*t).migrations = 0;
    (*t).on_rq = 0;
    (*t).name = [0; 32];
    for (i, b) in name.as_bytes().iter().take(31).enumerate() {
        (*t).name[i] = *b;
    }
    t
}

pub unsafe fn set_abi(pid: u32, abi: u8) {
    if let Some(t) = task_mut(pid) {
        (*t).abi = abi;
    }
}

/// Scheduler priority for a Linux nice value.
///
/// Nice 0 keeps the historical user class (10).  The range maps to 7..=13 so
/// a user task can never enter the kernel/shell classes (1..=6) or idle (31),
/// while a negative nice still measurably outranks a positive one.  The
/// mapping is coarse (one queue level per 5 nice units) because the run queue
/// has 32 FIFO buckets, not CFS weights; it is a real scheduling effect, not
/// a stored-only value.
pub fn priority_for_nice(nice: i8) -> u8 {
    (10i16 + (nice as i16) / 5).clamp(7, 13) as u8
}

/// Re-bucket a task after an external priority change (setpriority).  Must be
/// called without `SCHED_LOCK` held.  A queued task keeps its remaining
/// quantum; only the bucket changes.
pub unsafe fn set_task_priority(t: *mut Task, priority: u8) {
    if t.is_null() {
        return;
    }
    let prio = priority.clamp(1, PRIO_LEVELS as u8 - 1);
    let _g = SCHED_LOCK.lock();
    if (*t).priority == prio {
        return;
    }
    let queued = (*t).on_rq != 0;
    if queued {
        remove_from_queues_locked(t);
    }
    (*t).priority = prio;
    if queued {
        enqueue_locked(t);
    }
}

/// Give a freshly created task its Linux identities.  A group leader keeps
/// `tgid == tid == slot`; a clone sibling gets the leader's tgid plus a TID
/// from the global counter.
pub unsafe fn set_linux_ids(pid: u32, tgid: u32, tid: u32) {
    if let Some(t) = task_mut(pid) {
        (*t).tgid = tgid;
        (*t).tid = tid;
    }
}

/// Copy the leader's thread-group generation to a CLONE_THREAD sibling.
pub unsafe fn set_group_gen(pid: u32, gen: u32) {
    if let Some(t) = task_mut(pid) {
        (*t).group_gen = gen;
    }
}

/// True while any `CLONE_THREAD` sibling (Linux) or native thread of `tgid`
/// still occupies a slot.  A leader slot is kept until these are gone so
/// `tgid` cannot be reused while a stale sibling still refers to it.
pub unsafe fn group_has_threads(tgid: u32) -> bool {
    for t in TASKS.iter() {
        if t.used != 0 && t.thread != 0 && t.tgid == tgid {
            return true;
        }
    }
    false
}

pub unsafe fn set_fs_base(pid: u32, base: u64) {
    if let Some(t) = task_mut(pid) {
        (*t).fs_base = base;
    }
}
pub unsafe fn set_gs_base(pid: u32, base: u64) {
    if let Some(t) = task_mut(pid) {
        (*t).gs_base = base;
    }
}

/// Install a new FS base for the running task and the live MSR.  Used by the
/// native `SYS_SET_TLS`; the context switch restores `Task.fs_base` later.
pub unsafe fn set_fs_base_current(base: u64) {
    let t = current();
    if !t.is_null() {
        (*t).fs_base = base;
    }
    cpu::wrmsr(MSR_FS_BASE, base);
}

pub unsafe fn fs_base_current() -> u64 {
    let t = current();
    if t.is_null() {
        0
    } else {
        (*t).fs_base
    }
}

/// Native thread state as observed by `SYS_THREAD_JOIN`/`SYS_THREAD_DETACH`.
#[derive(Clone, Copy)]
pub struct NativeThreadInfo {
    /// Scheduler slot (the value `reap` takes).
    pub slot: u32,
    pub zombie: bool,
    pub detached: bool,
    pub code: i32,
}

pub unsafe fn native_thread_info(tgid: u32, tid: u32) -> Option<NativeThreadInfo> {
    let _g = SCHED_LOCK.lock();
    native_thread_info_locked(tgid, tid)
}

unsafe fn native_thread_info_locked(tgid: u32, tid: u32) -> Option<NativeThreadInfo> {
    for i in 0..MAX_TASKS {
        let t = &TASKS[i];
        if t.used != 0
            && t.abi == 0
            && t.thread != 0
            && t.tgid == tgid
            && t.tid == tid
        {
            return Some(NativeThreadInfo {
                slot: i as u32,
                zombie: t.state == TASK_ZOMBIE,
                detached: t.detached != 0,
                code: t.exit_code,
            });
        }
    }
    None
}

#[derive(Clone, Copy)]
pub enum NativeThreadWait {
    Info(NativeThreadInfo),
    Missing,
    Busy,
    TimedOut,
    Interrupted,
}

/// Wait for a native thread to exit.  Any thread of the group may join; one
/// waiter per target is registered so a worker exit wakes the joiner directly.
/// `timeout_ms == u64::MAX` blocks indefinitely, `0` is a non-blocking probe.
pub unsafe fn native_thread_wait(tgid: u32, tid: u32, timeout_ms: u64) -> NativeThreadWait {
    let me = current();
    if me.is_null() {
        return NativeThreadWait::Missing;
    }
    let deadline = if timeout_ms == u64::MAX {
        0
    } else {
        crate::pit::ticks().saturating_add(timeout_ms)
    };
    loop {
        let info = {
            let _g = SCHED_LOCK.lock();
            let info = match native_thread_info_locked(tgid, tid) {
                None => return NativeThreadWait::Missing,
                Some(i) => i,
            };
            if info.zombie || info.detached {
                let _ = take_join_waiter(info.slot);
                return NativeThreadWait::Info(info);
            }
            if info.slot == (*me).id {
                return NativeThreadWait::Busy;
            }
            let slot = info.slot as usize;
            let current_waiter = JOIN_WAITERS[slot].load(Ordering::Acquire);
            if current_waiter != 0 && current_waiter != (*me).id {
                return NativeThreadWait::Busy;
            }
            JOIN_WAITERS[slot].store((*me).id, Ordering::Release);
            if timeout_ms == 0 {
                JOIN_WAITERS[slot].store(0, Ordering::Release);
                return NativeThreadWait::TimedOut;
            }
            // Publish BLOCKED under the same lock that the exit path takes
            // before it clears the waiter and calls wake_sleeper.
            (*me).wake_tick = deadline;
            (*me).wait_kind = WAIT_NONE;
            (*me).state = TASK_BLOCKED;
            info
        };
        schedule();
        let _g = SCHED_LOCK.lock();
        let now = native_thread_info_locked(tgid, tid);
        let still_mine = JOIN_WAITERS[info.slot as usize]
            .compare_exchange((*me).id, 0, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok();
        match now {
            None => return NativeThreadWait::Missing,
            Some(i) if i.zombie || i.detached => {
                (*me).wake_tick = 0;
                return NativeThreadWait::Info(i);
            }
            Some(_) => {}
        }
        if deadline != 0 && crate::pit::ticks() >= deadline {
            (*me).wake_tick = 0;
            return NativeThreadWait::TimedOut;
        }
        if crate::native_sig::pending() {
            (*me).wake_tick = 0;
            return NativeThreadWait::Interrupted;
        }
        if !still_mine {
            // The target detached or cleared the waiter; re-registering is
            // safe because the next loop re-checks liveness/state.
            (*me).wake_tick = 0;
        }
    }
}

/// Mark `tid` detached.  Returns `(slot, zombie, waiter)` when the thread
/// exists; the caller wakes `waiter` after dropping the scheduler lock and
/// reaps `slot` immediately when `zombie` is true.
pub unsafe fn detach_native_thread(tgid: u32, tid: u32) -> Option<(u32, bool, u32)> {
    let mut waiter = 0;
    let mut result = None;
    {
        let _g = SCHED_LOCK.lock();
        for i in 0..MAX_TASKS {
            let t = &mut TASKS[i] as *mut Task;
            if (*t).used == 0
                || (*t).abi != 0
                || (*t).thread == 0
                || (*t).tgid != tgid
                || (*t).tid != tid
                || (*t).detached != 0
            {
                continue;
            }
            (*t).detached = 1;
            waiter = JOIN_WAITERS[i].swap(0, Ordering::AcqRel);
            result = Some((i as u32, (*t).state == TASK_ZOMBIE, waiter));
            break;
        }
    }
    if waiter != 0 {
        let _ = wake_sleeper(waiter);
    }
    result
}

pub unsafe fn set_clear_tid(pid: u32, addr: u64) {
    if let Some(t) = task_mut(pid) {
        (*t).clear_tid = addr;
    }
}

/// Mark a task as a Linux CLONE_THREAD sibling and/or as holding an address
/// space reference.  Called once, before the task first runs.
pub unsafe fn set_thread_flags(pid: u32, thread: bool, mm_held: bool) {
    if let Some(t) = task_mut(pid) {
        (*t).thread = thread as u8;
        (*t).mm_held = mm_held as u8;
    }
}

pub fn current_tgid() -> u32 {
    unsafe {
        let t = current();
        if t.is_null() {
            0
        } else {
            (*t).tgid
        }
    }
}

pub fn current_tid() -> u32 {
    unsafe {
        let t = current();
        if t.is_null() {
            0
        } else {
            (*t).tid
        }
    }
}

pub fn alloc_tid() -> u32 {
    NEXT_TID.fetch_add(1, Ordering::Relaxed)
}

/// Wake a task that is sleeping or blocked (futex wake).  Returns false if the
/// task is gone, already runnable, or currently running.
pub unsafe fn wake_task(pid: u32) -> bool {
    let Some(t) = task_mut(pid) else { return false };
    {
        let _g = SCHED_LOCK.lock();
        if (*t).state == TASK_ZOMBIE
            || (*t).state == TASK_RUNNING
            || (*t).state == TASK_READY
            || (*t).state == TASK_STOPPED
            || t == current()
        {
            return false;
        }
        (*t).wake_tick = 0;
        (*t).state = TASK_READY;
        if (*t).on_cpu < 0 {
            enqueue_locked(t);
        }
    }
    smp::kick_idle_cpus();
    true
}

pub unsafe fn create_kernel(name: &str, entry: extern "C" fn() -> !, priority: u8, quantum: u32) -> Option<u32> {
    create_kernel_on(name, entry, priority, quantum, -1)
}

/// Create a kernel task pinned to `cpu` (-1 = any CPU).  Used by the
/// context-switch benchmark so its two workers ping-pong on one CPU even when
/// the guest has several.
pub unsafe fn create_kernel_on(
    name: &str,
    entry: extern "C" fn() -> !,
    priority: u8,
    quantum: u32,
    cpu: i8,
) -> Option<u32> {
    reclaim_for_spawn();
    let slot;
    {
        let _g = SCHED_LOCK.lock();
        slot = alloc_slot_or_report("kernel task")?;
        let (kslot, top) = alloc_kstack_or_report("kernel task")?;
        let t = init_task(slot, name, priority, quantum, 0, false);
        (*t).kstack_slot = kslot as u16;
        (*t).kernel_stack_top = top;
        (*t).pml4 = vmm::kernel_pml4_phys();
        (*t).entry_fn = entry as u64;
        (*t).pinned_cpu = cpu;

        let sp = top - 7 * 8;
        for i in 0..6 {
            *((sp + i * 8) as *mut u64) = 0;
        }
        *((sp + 6 * 8) as *mut u64) = task_start_kernel as *const () as u64;
        (*t).rsp = sp;
        (*t).state = TASK_READY;
        enqueue_locked(t);
    }
    smp::kick_idle_cpus();
    Some(slot as u32)
}

/// Create a user task with an already populated address space. The kernel
/// stack's initial frame returns through iretq to ring 3.
pub unsafe fn create_user(
    name: &str,
    pml4: u64,
    entry: u64,
    user_rsp: u64,
    brk: u64,
    priority: u8,
    quantum: u32,
    parent: u32,
    argc: u64,
    argv: u64,
) -> Option<u32> {
    reclaim_for_spawn();
    let slot;
    {
        let _g = SCHED_LOCK.lock();
        slot = alloc_slot_or_report("native spawn")?;
        let (kslot, top) = alloc_kstack_or_report("native spawn")?;
        // Shared CLONE_VM address spaces bump the PCID refcount; a new PML4
        // gets a fresh nonzero tag.  A failure is a resource limit.
        let Some(pcid) = vmm::pcid_assign(pml4) else {
            discard_kstack(kslot);
            return None;
        };
        let t = init_task(slot, name, priority, quantum, parent, true);
        // Native children inherit their parent's process group and session.
        // Preserve a zero pgid instead of forcing the child to be a group
        // leader: `setsid()` fails with EPERM for a group leader, which made
        // a desktop-spawned `sh -i` stop on its first tty read.
        if let Some(p) = task_mut(parent) {
            if (*p).abi == 0 {
                (*t).pgid = (*p).pgid;
                (*t).session = (*p).session;
            }
        }
        (*t).kstack_slot = kslot as u16;
        (*t).kernel_stack_top = top;
        (*t).pml4 = pml4;
        (*t).pcid = pcid;
        (*t).entry = entry;
        (*t).user_stack = user_rsp;
        (*t).brk_start = brk;
        (*t).brk = brk;
        // Ring-3 stays on the BSP: syscall/VFS/console/driver state is not
        // fully SMP-safe yet.  Kernel threads remain unpinned.
        (*t).pinned_cpu = 0;

        let sp = top - 14 * 8;
        for i in 0..6 {
            *((sp + i * 8) as *mut u64) = 0;
        }
        *((sp + 6 * 8) as *mut u64) = task_start_user as *const () as u64;
        *((sp + 7 * 8) as *mut u64) = entry;
        *((sp + 8 * 8) as *mut u64) = (gdt::USER_CS | 3) as u64;
        *((sp + 9 * 8) as *mut u64) = 0x202;
        *((sp + 10 * 8) as *mut u64) = user_rsp;
        *((sp + 11 * 8) as *mut u64) = (gdt::USER_DS | 3) as u64;
        *((sp + 12 * 8) as *mut u64) = argc;
        *((sp + 13 * 8) as *mut u64) = argv;
        (*t).rsp = sp;
        (*t).state = TASK_READY;
        enqueue_locked(t);
    }
    smp::kick_idle_cpus();
    Some(slot as u32)
}

/// Full ring-3 register image used when a `clone` child must resume with the
/// parent's state (fork/vfork).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct UserRegs {
    pub rax: u64,
    pub rbx: u64,
    pub rcx: u64,
    pub rdx: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub rbp: u64,
    pub r8: u64,
    pub r9: u64,
    pub r10: u64,
    pub r11: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
    pub rip: u64,
    pub rsp: u64,
    pub rflags: u64,
}

impl UserRegs {
    pub const fn new() -> Self {
        UserRegs {
            rax: 0,
            rbx: 0,
            rcx: 0,
            rdx: 0,
            rsi: 0,
            rdi: 0,
            rbp: 0,
            r8: 0,
            r9: 0,
            r10: 0,
            r11: 0,
            r12: 0,
            r13: 0,
            r14: 0,
            r15: 0,
            rip: 0,
            rsp: 0,
            rflags: 0x202,
        }
    }
}

/// Create a user task that starts with `regs` already loaded.  Used by fork
/// and vfork where the child returns from the same syscall as the parent.
pub unsafe fn create_user_frame(
    name: &str,
    pml4: u64,
    regs: &UserRegs,
    brk: u64,
    priority: u8,
    quantum: u32,
    parent: u32,
) -> Option<u32> {
    reclaim_for_spawn();
    let slot;
    {
    let _g = SCHED_LOCK.lock();
    slot = alloc_slot_or_report("fork")?;
    let (kslot, top) = alloc_kstack_or_report("fork")?;
    let Some(pcid) = vmm::pcid_assign(pml4) else {
        discard_kstack(kslot);
        return None;
    };
    let t = init_task(slot, name, priority, quantum, parent, true);
    (*t).pinned_cpu = 0;
    (*t).kstack_slot = kslot as u16;
    (*t).kernel_stack_top = top;
    (*t).pml4 = pml4;
    (*t).pcid = pcid;
    (*t).entry = regs.rip;
    (*t).user_stack = regs.rsp;
    (*t).brk_start = brk;
    (*t).brk = brk;

    let sp = top - 27 * 8;
    for i in 0..6 {
        *((sp + i * 8) as *mut u64) = 0;
    }
    *((sp + 6 * 8) as *mut u64) = task_start_user_regs as *const () as u64;
    let base = sp + 7 * 8;
    let order: [u64; 15] = [
        regs.r15, regs.r14, regs.r13, regs.r12, regs.r11, regs.r10, regs.r9,
        regs.r8, regs.rbp, regs.rdi, regs.rsi, regs.rdx, regs.rcx, regs.rbx,
        regs.rax,
    ];
    for (i, v) in order.iter().enumerate() {
        *((base + (i * 8) as u64) as *mut u64) = *v;
    }
    *((base + 15 * 8) as *mut u64) = regs.rip;
    *((base + 16 * 8) as *mut u64) = (gdt::USER_CS | 3) as u64;
    *((base + 17 * 8) as *mut u64) = regs.rflags | 0x200;
    *((base + 18 * 8) as *mut u64) = regs.rsp;
    *((base + 19 * 8) as *mut u64) = (gdt::USER_DS | 3) as u64;
    (*t).rsp = sp;
    (*t).state = TASK_READY;
    enqueue_locked(t);
    }
    smp::kick_idle_cpus();
    Some(slot as u32)
}

/// Write the initial kernel-stack frame for a user task that resumes with a
/// full register image.  Returns the saved `%rsp` for `Task.rsp`.
unsafe fn write_user_regs_frame(top: u64, regs: &UserRegs) -> u64 {
    let sp = top - 27 * 8;
    for i in 0..6 {
        *((sp + i * 8) as *mut u64) = 0;
    }
    *((sp + 6 * 8) as *mut u64) = task_start_user_regs as *const () as u64;
    let base = sp + 7 * 8;
    let order: [u64; 15] = [
        regs.r15, regs.r14, regs.r13, regs.r12, regs.r11, regs.r10, regs.r9,
        regs.r8, regs.rbp, regs.rdi, regs.rsi, regs.rdx, regs.rcx, regs.rbx,
        regs.rax,
    ];
    for (i, v) in order.iter().enumerate() {
        *((base + (i * 8) as u64) as *mut u64) = *v;
    }
    *((base + 15 * 8) as *mut u64) = regs.rip;
    *((base + 16 * 8) as *mut u64) = (gdt::USER_CS | 3) as u64;
    *((base + 17 * 8) as *mut u64) = regs.rflags | 0x200;
    *((base + 18 * 8) as *mut u64) = regs.rsp;
    *((base + 19 * 8) as *mut u64) = (gdt::USER_DS | 3) as u64;
    sp
}

/// Clone the native signal state for a fork child or new thread: actions
/// and alternate-stack fields are inherited, pending signals and the siginfo
/// queue are not.  The blocked mask is per thread (`Task.sig_blocked`) and is
/// copied by `create_native_fork`/`create_native_thread` from the caller.  A
/// caller without its own state borrows the group leader's dispositions
/// (workers normally resolve there).  Returns `Some(0)` for "no state" and
/// `None` when the state exists but cannot be allocated.
pub unsafe fn clone_native_sig_state(src: *mut Task) -> Option<u64> {
    if src.is_null() {
        return Some(0);
    }
    let mut state = (*src).sig_state;
    if state == 0 {
        if let Some(leader) = task_mut((*src).tgid) {
            state = (*leader).sig_state;
        }
    }
    if state == 0 {
        return Some(0);
    }
    let dst = crate::linux::alloc_sig_state();
    if dst == 0 {
        return None;
    }
    let s = &*(state as *const crate::linux::SigState);
    let d = &mut *(dst as *mut crate::linux::SigState);
    d.actions = s.actions;
    d.alt_sp = s.alt_sp;
    d.alt_size = s.alt_size;
    d.alt_flags = s.alt_flags;
    Some(dst)
}

/// Create a native `fork` child.
///
/// The address space, vDSO page and registers are prepared by the syscall
/// layer before this call; everything that can fail (slot, kernel stack,
/// PCID, descriptor table) is resolved before the child becomes visible.  The
/// child is enqueued only after every inherited field is in place, so a timer
/// interrupt cannot observe a half-initialised task.
pub unsafe fn create_native_fork(
    src: *mut Task,
    pml4: u64,
    vdso_pa: u64,
    regs: &UserRegs,
    parent: u32,
    sig_state: u64,
) -> Option<u32> {
    if src.is_null() {
        return None;
    }
    let table = if (*src).fdtable.is_null() {
        fdtable::create()
    } else {
        fdtable::copy_for_fork((*src).fdtable)
    };
    let table = table?;
    // Reclaim uncollectable zombies before taking the lock, so a fork storm
    // cannot be refused while the table is full of orphans a dead parent
    // already abandoned.  Must run outside `SCHED_LOCK`.
    reclaim_for_spawn();
    let slot;
    {
        let _g = SCHED_LOCK.lock();
        let Some(s) = alloc_slot_or_report("native fork") else {
            fdtable::put(table);
            return None;
        };
        slot = s;
        let Some((kslot, top)) = alloc_kstack_or_report("native fork") else {
            fdtable::put(table);
            return None;
        };
        let Some(pcid) = vmm::pcid_assign(pml4) else {
            discard_kstack(kslot);
            fdtable::put(table);
            return None;
        };
        // Process-wide fields come from the group leader: a fork from a
        // worker must not inherit that worker's stale mmap cursor.
        let proc = task_mut((*src).tgid).unwrap_or(src);
        let t = init_task(slot, "", (*proc).priority, (*proc).quantum, parent, true);
        (*t).nice = (*proc).nice;
        (*t).brk_start = (*proc).brk_start;
        (*t).brk = (*proc).brk;
        (*t).brk_limit = (*proc).brk_limit;
        (*t).mmap_next = (*proc).mmap_next;
        // The child's address space is a COW copy, so it owns its own arena
        // occupancy.  Copy the bitmap: a child that later munmaps must clear
        // its own bits, never the parent's (and vice versa).
        (*t).mmap_used = (*proc).mmap_used;
        (*t).fb_mapped = (*proc).fb_mapped;
        (*t).cred = (*proc).cred;
        (*t).pgid = (*proc).pgid;
        (*t).session = (*proc).session;
        // POSIX fork inherits dispositions and the blocked mask; pending
        // signals are per-process and are cleared in the clone.  The mask is
        // the *calling thread's*, not the group leader's.
        (*t).sig_state = sig_state;
        (*t).sig_blocked = (*src).sig_blocked;
        (*t).sig_force = 0;
        // Linux copies the alternate signal-stack settings on fork/clone; the
        // child is never already executing on them (its SP is the caller's
        // frame, not the handler frame).
        (*t).altstack_sp = (*src).altstack_sp;
        (*t).altstack_size = (*src).altstack_size;
        (*t).altstack_flags = (*src).altstack_flags;
        // The caller's TLS/FPU/register image, not the leader's.
        (*t).fs_base = (*src).fs_base;
        (*t).gs_base = (*src).gs_base;
        (*t).vdso_pa = vdso_pa;
        (*t).vdso_uid = (*src).vdso_uid;
        (*t).vdso_gid = (*src).vdso_gid;
        (*t).vdso_mono_ms = (*src).vdso_mono_ms;
        (*t).vdso_real_ms = (*src).vdso_real_ms;
        (*t).name = (*proc).name;
        (*t).cwd = (*proc).cwd;
        (*t).cwd_gen = (*proc).cwd_gen;
        // `modify_ldt` and `ioperm` state is per-mm in Linux; a fork gets a
        // private copy so the child can change it without affecting the
        // parent.  A CLONE_THREAD sibling shares the mm and is handled by the
        // thread path, which leaves both null: the LDT and I/O bitmap are
        // per-thread permissions in this kernel.
        if !(*proc).ldt.is_null() && (*proc).ldt_entries != 0 {
            let bytes = (*proc).ldt_entries as usize * 8;
            let p = crate::heap::kmalloc(bytes) as *mut u64;
            if !p.is_null() {
                core::ptr::copy_nonoverlapping(
                    (*proc).ldt,
                    p,
                    (*proc).ldt_entries as usize,
                );
                (*t).ldt = p;
                (*t).ldt_entries = (*proc).ldt_entries;
            }
        }
        if !(*proc).io_bitmap.is_null() {
            let p = crate::heap::kmalloc(crate::gdt::IO_BITMAP_BYTES);
            if !p.is_null() {
                core::ptr::copy_nonoverlapping(
                    (*proc).io_bitmap,
                    p,
                    crate::gdt::IO_BITMAP_BYTES,
                );
                (*t).io_bitmap = p;
            }
        }
        (*t).kstack_slot = kslot as u16;
        (*t).kernel_stack_top = top;
        (*t).pml4 = pml4;
        (*t).pcid = pcid;
        (*t).entry = regs.rip;
        (*t).user_stack = regs.rsp;
        (*t).pinned_cpu = 0;
        (*t).fdtable = table;
        copy_fpu_state(t, src);
        (*t).rsp = write_user_regs_frame(top, regs);
        (*t).state = TASK_READY;
        enqueue_locked(t);
    }
    smp::kick_idle_cpus();
    Some(slot as u32)
}

/// Create a native thread: same PML4 and descriptor table, new task slot,
/// kernel stack, TID and FS base.  `stack_top` and `entry` are user virtual
/// addresses; the caller maps the stack in the shared address space.
pub unsafe fn create_native_thread(
    src: *mut Task,
    entry: u64,
    arg: u64,
    stack_top: u64,
    tls_base: u64,
    sig_state: u64,
) -> Option<u32> {
    if src.is_null() || (*src).user == 0 || (*src).abi != 0 {
        return None;
    }
    let pml4 = (*src).pml4;
    let tgid = (*src).tgid;
    let table = if (*src).fdtable.is_null() {
        fdtable::create()
    } else {
        let t = (*src).fdtable;
        fdtable::retain(t);
        Some(t)
    };
    let table = table?;
    reclaim_for_spawn();
    let slot;
    let tid;
    {
        let _g = SCHED_LOCK.lock();
        let Some(s) = alloc_slot_or_report("native thread") else {
            fdtable::put(table);
            return None;
        };
        slot = s;
        let Some((kslot, top)) = alloc_kstack_or_report("native thread") else {
            fdtable::put(table);
            return None;
        };
        let Some(pcid) = vmm::pcid_assign(pml4) else {
            discard_kstack(kslot);
            fdtable::put(table);
            return None;
        };
        // One address-space reference for this thread.  The last task to be
        // reaped drops it and destroys the page tables.
        if !crate::frame::ref_add(pml4) {
            vmm::pcid_release(pml4);
            discard_kstack(kslot);
            fdtable::put(table);
            return None;
        }
        let proc = task_mut(tgid).unwrap_or(src);
        let t = init_task(slot, "", (*proc).priority, (*proc).quantum, (*src).parent, true);
        (*t).nice = (*proc).nice;
        (*t).tgid = tgid;
        tid = alloc_tid();
        (*t).tid = tid;
        (*t).thread = 1;
        (*t).group_gen = (*src).group_gen;
        (*t).brk_start = (*proc).brk_start;
        (*t).brk = (*proc).brk;
        (*t).brk_limit = (*proc).brk_limit;
        (*t).mmap_next = (*proc).mmap_next;
        // A thread shares the leader's address space, so it shares the arena
        // bitmap too.  `mm_task()` routes every native mmap/munmap to the
        // leader, so this copy is only a consistent snapshot; the leader's
        // word array stays authoritative.
        (*t).mmap_used = (*proc).mmap_used;
        (*t).fb_mapped = (*proc).fb_mapped;
        (*t).cred = (*proc).cred;
        (*t).pgid = (*proc).pgid;
        (*t).session = (*proc).session;
        (*t).sig_state = sig_state;
        // A new thread starts with the calling thread's blocked mask and no
        // pending force-delivery.  Actions live in the cloned `sig_state`
        // snapshot this ABI already keeps per native thread.
        (*t).sig_blocked = (*src).sig_blocked;
        (*t).sig_force = 0;
        // A cloned thread starts with the creating thread's alternate stack
        // configuration, per Linux's copy_process().
        (*t).altstack_sp = (*src).altstack_sp;
        (*t).altstack_size = (*src).altstack_size;
        (*t).altstack_flags = (*src).altstack_flags;
        // A new thread starts with the caller-supplied TLS base and a fresh
        // x87/SSE context; it shares the process address space and fd table.
        (*t).fs_base = tls_base;
        (*t).vdso_pa = (*src).vdso_pa;
        (*t).vdso_uid = (*src).vdso_uid;
        (*t).vdso_gid = (*src).vdso_gid;
        (*t).name = (*proc).name;
        (*t).cwd = (*proc).cwd;
        (*t).cwd_gen = (*proc).cwd_gen;
        (*t).kstack_slot = kslot as u16;
        (*t).kernel_stack_top = top;
        (*t).pml4 = pml4;
        (*t).pcid = pcid;
        (*t).entry = entry;
        (*t).user_stack = stack_top;
        (*t).pinned_cpu = 0;
        (*t).fdtable = table;
        let regs = UserRegs {
            rax: 0,
            rbx: 0,
            rcx: 0,
            rdx: 0,
            rsi: 0,
            rdi: arg,
            rbp: 0,
            r8: 0,
            r9: 0,
            r10: 0,
            r11: 0,
            r12: 0,
            r13: 0,
            r14: 0,
            r15: 0,
            rip: entry,
            rsp: stack_top,
            rflags: 0x202,
        };
        (*t).rsp = write_user_regs_frame(top, &regs);
        (*t).state = TASK_READY;
        enqueue_locked(t);
    }
    smp::kick_idle_cpus();
    Some(tid)
}

pub unsafe fn init() {
    for i in 0..MAX_TASKS {
        TASKS[i].used = 0;
        TASKS[i].state = TASK_UNUSED;
        TASKS[i].next = ptr::null_mut();
        TASKS[i].on_rq = 0;
        TASKS[i].on_cpu = -1;
        KSTACK_MAPPED[i] = false;
        KSTACK_OWNED[i] = false;
        KSTACK_CACHED[i] = false;
    }
    for i in 0..smp::MAX_CPUS {
        KSTACK_CACHE_N[i] = 0;
    }
    for i in 0..PRIO_LEVELS {
        QUEUE_HEAD[i] = ptr::null_mut();
        QUEUE_TAIL[i] = ptr::null_mut();
    }
    READY_BITMAP.store(0, Ordering::Release);
    SCHED_READY.store(false, Ordering::Release);

    // BSP idle task: regular mapped kernel stack.
    let slot = alloc_slot().expect("idle task slot");
    let (kslot, top) = alloc_kstack().expect("idle kernel stack");
    let idle = init_task(slot, "idle0", 31, 1000, 0, false);
    (*idle).kstack_slot = kslot as u16;
    (*idle).kernel_stack_top = top;
    (*idle).pml4 = vmm::kernel_pml4_phys();
    (*idle).pinned_cpu = 0;
    (*idle).on_cpu = 0;
    (*idle).state = TASK_RUNNING;
    smp::cpu_of(0).idle.store(idle, Ordering::Release);
    smp::cpu_of(0).current.store(idle, Ordering::Release);
    gdt::set_kernel_stack(top);

    // One idle task per online AP, on its boot stack (never freed).
    for cpu in 1..smp::MAX_CPUS {
        if !smp::is_online(cpu) {
            continue;
        }
        let slot = alloc_slot().expect("AP idle slot");
        let t = init_task(slot, "idle", 31, 1000, 0, false);
        (*t).kstack_slot = IDLE_KSTACK;
        (*t).kernel_stack_top = smp::boot_stack_top(cpu);
        (*t).pml4 = vmm::kernel_pml4_phys();
        (*t).pinned_cpu = cpu as i8;
        (*t).on_cpu = -1;
        (*t).state = TASK_UNUSED;
        smp::cpu_of(cpu).idle.store(t, Ordering::Release);
        smp::cpu_of(cpu).current.store(ptr::null_mut(), Ordering::Release);
    }

    // The shell manipulates VFS/console/driver state that is not generally
    // SMP-safe, so it is BSP-pinned.  Only the explicit SMP stress workers
    // (created below) are allowed to run on application processors.
    let shell_pid = create_kernel_on("ksh", crate::shell::run, 5, 10, 0)
        .expect("shell task");
    // The shell is the boot reaper (pid 1 on a single-CPU guest, a later slot
    // with SMP because idle tasks occupy the first slots).  Record the pid
    // `create_kernel_on` returned: `current_pid()` here is the *idle* task,
    // which is not the reaper.  An exiting process reparents its children
    // here instead of leaving them pointing at a dead slot.
    REAPER_SLOT.store(shell_pid, Ordering::Release);
    // Zombie reclamation is armed only now: before this point tasks cannot
    // exit and a sweep would walk a table that is still being filled in.
    SWEEP_ENABLED.store(true, Ordering::Release);
    // Low-priority, BSP-pinned polled network task: RX drain, TX reclaim,
    // 250 ms link sampling/debounce and the post-boot link-up DHCP hook.
    if crate::net::present() {
        let _ = create_kernel_on("netd", crate::net::netd_main, 18, 10, 0)
            .expect("netd task");
    }
    if smp::online_count() > 1 {
        let _ = create_kernel("smpstress", smp::stress_task, 15, 10)
            .expect("SMP stress task");
    }
    SCHED_READY.store(true, Ordering::Release);
}

pub fn start() -> ! {
    unsafe {
        cpu::sti();
        schedule();
    }
    idle_loop()
}

/// Application-processor scheduler entry.  Runs on the idle task's boot stack
/// with interrupts still disabled.
pub fn ap_start(cpu: usize) -> ! {
    let pc = smp::cpu_of(cpu);
    let idle = pc.idle.load(Ordering::Acquire);
    if idle.is_null() {
        unsafe {
            cpu::cli();
            loop {
                cpu::hlt();
            }
        }
    }
    unsafe {
        set_current(idle);
        (*idle).state = TASK_RUNNING;
        (*idle).on_cpu = cpu as i8;
        gdt::set_kernel_stack((*idle).kernel_stack_top);
        crate::apic::start_timer(crate::pit::HZ as u32);
        if crate::apic::timer_per_ms() != 0 {
            pc.timer_started.store(true, Ordering::Release);
        }
        cpu::sti();
    }
    idle_loop()
}

extern "C" fn idle_entry() -> ! {
    idle_loop()
}

fn idle_loop() -> ! {
    let pc = smp::this_cpu();
    loop {
        pc.idle_hint.store(true, Ordering::Release);
        unsafe {
            let flags = cpu::save_and_disable();
            if ready_count() > 0 {
                pc.idle_hint.store(false, Ordering::Relaxed);
                schedule();
                // Publish may have enqueued a task while we were switched
                // away.  Re-check before halting, or the task waits for the
                // next tick (up to 1 ms on the BSP).
                cpu::restore_flags(flags);
                continue;
            }
            cpu::restore_flags(flags | (1 << 9));
            cpu::halt();
        }
    }
}

#[no_mangle]
pub extern "C" fn kthread_bootstrap() -> ! {
    unsafe {
        let t = current();
        let f: extern "C" fn() -> ! = core::mem::transmute((*t).entry_fn);
        f();
    }
    unsafe { task_exit(0) }
}

/// Mark every *other* native task in `[tgid, gen]` as a non-joinable zombie.
/// The caller must not hold `SCHED_LOCK`.  Used when a native thread group
/// exits (POSIX: process exit terminates every thread).
unsafe fn abandon_native_group(tgid: u32, gen: u32, except: *mut Task, code: i32, sig: u8) -> usize {
    let mut n = 0;
    {
        let _g = SCHED_LOCK.lock();
        for i in 0..MAX_TASKS {
            let t = &mut TASKS[i] as *mut Task;
            if (*t).used == 0
                || t == except
                || (*t).abi != 0
                || (*t).tgid != tgid
                || (*t).group_gen != gen
                || (*t).state == TASK_ZOMBIE
            {
                continue;
            }
            remove_from_queues_locked(t);
            if t != current() {
                close_task_fds(t);
            }
            (*t).state = TASK_ZOMBIE;
            (*t).exit_code = code;
            (*t).exit_sig = sig;
            (*t).wait_kind = WAIT_NONE;
            (*t).vfork_done = 1;
            // The process is gone; nobody can join this sibling.
            (*t).detached = 1;
            crate::pipe::forget_task((*t).id);
            crate::syscall::native_futex_forget_task((*t).id);
    crate::syscall::native_ring_forget_task((*t).id);
            JOIN_WAITERS[i].store(0, Ordering::Release);
            DEAD_THREADS.store(true, Ordering::Relaxed);
            n += 1;
        }
    }
    // If the group leader is now a zombie, its parent may be blocked in wait.
    // A thread fault reaches here without the normal leader `task_exit` wake,
    // so the wake must not be tied to `except`.
    let mut wake = 0u32;
    {
        let _g = SCHED_LOCK.lock();
        if let Some(leader) = task_mut(tgid) {
            if (*leader).state == TASK_ZOMBIE {
                wake = (*leader).parent;
            }
        }
    }
    if wake != 0 {
        wake_parent(wake);
    }
    // The group leader may have been marked a zombie here without running
    // `task_exit`.  If it owned a grouped-commit filesystem transaction,
    // publish it now so the mount never stays in group-commit mode.
    crate::mount::ffs2_batch_release(tgid);
    n
}

pub unsafe fn task_exit(code: i32) -> ! {
    let t = current();
    // A GUI program that dies without `SYS_GUI(0)` must not leave the console
    // input path suppressed for the rest of the session.
    if (*t).thread == 0 {
        release_gui_for((*t).tgid);
    }
    // A task that exits inside a grouped-commit filesystem transaction still
    // publishes what it wrote (native or Linux ABI: the batch is owned by the
    // process leader's scheduler id).  The package database is updated last,
    // so the visible result is a clean pre-install state (plus recoverable
    // staged files), never a mount stuck in group-commit mode.
    if (*t).thread == 0 {
        crate::mount::ffs2_batch_release((*t).id);
    }
    // A native process exit terminates its whole thread group.  This runs
    // before the leader's own descriptor-table reference is dropped so the
    // other threads can release theirs while the table still exists.
    if (*t).abi == 0 {
        if (*t).thread == 0 {
            abandon_native_group((*t).tgid, (*t).group_gen, t, code, 0);
        } else {
            // POSIX `exit()` from a worker terminates the whole process.
            // `SYS_THREAD_EXIT` (thread_exit) is the explicit
            // worker-only path.
            abandon_native_group((*t).tgid, (*t).group_gen, t, code, 0);
        }
    }
    // A session leader's controlling terminal is hung up before the
    // descriptor table (and with it a PTY master) is torn down.  The deferred
    // event is signalled by the scheduler's PTY drain.  `on_task_exit` is a
    // no-op for non-leaders and tasks without a session (native and Linux).
    // A native thread exit is not a process exit and must not hang up the
    // controlling terminal.  Linux tasks retain the original hook contract.
    if (*t).abi != 0 || (*t).thread == 0 {
        crate::linux::on_task_exit((*t).tgid, (*t).session, (*t).thread);
        // POSIX record locks die with the process, not with one thread.
        crate::locks::release_task((*t).tgid);
    }
    // Native principals/authorities/session references die with the last
    // thread of the process; a worker only drops its own ThreadCred row.
    // Linux tasks have no native credential rows.
    crate::cred::release_task((*t).id);
    // BSD process accounting, if enabled, sees the process's final counters
    // before the descriptor table and address space are torn down.
    crate::linux::acct_task_exit(t, code);
    // Every task owns one descriptor-table reference.  A CLONE_FILES sibling
    // only drops its reference; the table survives until the last thread.
    close_task_fds(t);
    crate::pipe::forget_task((*t).id);
    crate::syscall::native_futex_forget_task((*t).id);
    crate::syscall::native_ring_forget_task((*t).id);
    if (*t).thread != 0 && (*t).abi != 0 {
        DEAD_THREADS.store(true, Ordering::Relaxed);
    }
    {
        let _g = SCHED_LOCK.lock();
        (*t).state = TASK_ZOMBIE;
        (*t).exit_code = code;
        (*t).wait_kind = WAIT_NONE;
        (*t).vfork_done = 1;
        stamp_zombie(t);
    }
    if (*t).thread == 0 {
        let parent = (*t).parent;
        // POSIX reparenting: this process is gone, so its children belong to
        // the boot reaper.  This runs *before* the parent is woken: once it
        // wakes, `wait4` may reap this slot and hand it to a new task, and any
        // child still pointing here would then name an unrelated process.
        reparent_children((*t).tgid, (*t).group_gen);
        wake_parent(parent);
    } else if (*t).abi == 0 {
        // Wake the group leader if it is blocked in SYS_THREAD_JOIN.
        let _ = wake_sleeper((*t).tgid);
    }
    schedule();
    loop {
        cpu::halt();
    }
}

/// Terminate every other thread in a Linux thread group (exit_group).
/// The victims are not waitable, so the scheduler reaps their slots later.
pub unsafe fn kill_group(tgid: u32, gen: u32, code: i32) -> usize {
    let mut n = 0;
    let me = current();
    {
        let _g = SCHED_LOCK.lock();
        for i in 0..MAX_TASKS {
            let t = &mut TASKS[i] as *mut Task;
            if (*t).used == 0 || t == me || (*t).state == TASK_ZOMBIE {
                continue;
            }
            if (*t).tgid != tgid
                || (*t).group_gen != gen
                || (*t).abi != crate::linux::ABI_LINUX
            {
                continue;
            }
            remove_from_queues_locked(t);
            if t != me {
                close_task_fds(t);
            }
            (*t).state = TASK_ZOMBIE;
            (*t).exit_code = code;
            (*t).wait_kind = WAIT_NONE;
            (*t).vfork_done = 1;
            crate::linux::futex_forget_task((*t).id);
            crate::pipe::forget_task((*t).id);
            DEAD_THREADS.store(true, Ordering::Relaxed);
            n += 1;
        }
    }
    n
}

/// Free CLONE_THREAD zombies whose address space is not the one currently in
/// CR3.  Linux tasks are BSP-pinned, so only the BSP may release their mms.
unsafe fn reap_dead_threads() {
    if smp::cpu_index() != 0 {
        DEAD_THREADS.store(true, Ordering::Relaxed);
        return;
    }
    let cr3 = cpu::read_cr3_base();
    let me = current();
    let mut pending = false;
    for i in 0..MAX_TASKS {
        let t = &mut TASKS[i] as *mut Task;
        if (*t).used == 0
            || (*t).thread == 0
            || (*t).state != TASK_ZOMBIE
        {
            continue;
        }
        if t == me {
            // An exiting native thread cannot reap its own slot, but the
            // request must survive this schedule or nothing would retry it.
            if (*t).abi == 0 && (*t).detached != 0 {
                pending = true;
            }
            continue;
        }
        // A joinable native thread is reaped by SYS_THREAD_JOIN; only a
        // detached native thread (or a group-exit sibling, which is marked
        // detached) is collected here.
        if (*t).abi == 0 && (*t).detached == 0 {
            continue;
        }
        if (*t).pml4 == cr3 {
            // Reaping a zombie does not destroy its address space: the
            // running task in the same PML4 holds its own reference, so the
            // `frame::ref_drop` in finalize_reap cannot be the last one.
            // Native detached/group-exit threads therefore leave their slot
            // promptly instead of waiting for the whole process to exit.
            if (*t).abi == 0
                && (*t).detached != 0
                && crate::frame::refs((*t).pml4) >= 2
            {
                reap(i as u32);
                continue;
            }
            pending = true;
            continue;
        }
        // Reap only the dead thread slot here.  A zombie group leader is the
        // waitable object; finalizing it before the parent's wait4/read of
        // exit_code loses the status (observed as `exited (-1)` after a
        // threaded Firefox).  wait4, the shell's reap_zombies(), or parent
        // exit releases the leader.
        reap(i as u32);
    }
    if pending {
        DEAD_THREADS.store(true, Ordering::Relaxed);
    }
}

pub fn kill_current(code: i32) -> ! {
    unsafe {
        let t = current();
        // A fatal signal can end the process without `task_exit`; publish any
        // grouped-commit filesystem transaction this leader owns.
        if (*t).abi == 0 && (*t).thread == 0 {
            crate::mount::ffs2_batch_release((*t).id);
        }
        if (*t).abi == 0 && ((*t).thread != 0 || group_has_threads((*t).tgid)) {
            abandon_native_group((*t).tgid, (*t).group_gen, t, code, (*t).exit_sig);
        }
        crate::linux::on_task_exit((*t).tgid, (*t).session, (*t).thread);
        {
            let _g = SCHED_LOCK.lock();
            (*t).state = TASK_ZOMBIE;
            (*t).exit_code = code;
            (*t).wait_kind = WAIT_NONE;
            stamp_zombie(t);
            if (*t).thread != 0 && (*t).abi == 0 {
                (*t).detached = 1;
                DEAD_THREADS.store(true, Ordering::Relaxed);
            }
        }
        if (*t).thread == 0 {
            reparent_children((*t).tgid, (*t).group_gen);
            wake_parent((*t).parent);
        } else if (*t).abi == 0 {
            let _ = wake_sleeper((*t).tgid);
        }
        schedule();
        loop {
            cpu::halt();
        }
    }
}

/// Terminate the current task because of a fatal signal.  `exit_sig` survives
/// into the zombie so `SYS_WAIT_STATUS` can encode `WIFSIGNALED`; the legacy
/// `SYS_WAIT` still observes the shell convention `128 + sig`.
pub fn kill_current_sig(sig: u8) -> ! {
    unsafe {
        let t = current();
        (*t).exit_sig = sig;
        if (*t).abi == 0 && ((*t).thread != 0 || group_has_threads((*t).tgid)) {
            abandon_native_group((*t).tgid, (*t).group_gen, t, 128 + sig as i32, sig);
        }
    }
    kill_current(128 + sig as i32)
}

pub fn kill(pid: u32, code: i32) -> bool {
    kill_inner(pid, code, 0)
}

/// Terminate `pid` with a fatal signal.  `exit_sig` is what native
/// `SYS_WAIT_STATUS` reports; `exit_code` keeps the `128 + sig` convention for
/// the legacy `SYS_WAIT`.
pub fn kill_sig(pid: u32, sig: u8) -> bool {
    kill_inner(pid, 128 + sig as i32, sig)
}

fn kill_inner(pid: u32, code: i32, sig: u8) -> bool {
    unsafe {
        if pid as usize >= MAX_TASKS {
            return false;
        }
        let t = &mut TASKS[pid as usize] as *mut Task;
        let parent;
        let mut hook: Option<(u32, u32, u8)> = None;
        let mut release_batch = 0u32;
        // Native signal/exit semantics: killing a group leader terminates the
        // whole thread group; a TID targets that one thread.  Linux tasks keep
        // their existing single-slot path (the Linux dispatcher owns group
        // signal semantics).
        if (*t).used != 0
            && (*t).abi == 0
            && ((*t).thread == 0 && group_has_threads((*t).tgid))
            && (*t).state != TASK_ZOMBIE
            && t != current()
        {
            abandon_native_group((*t).tgid, (*t).group_gen, t, code, sig);
        }
        {
            let _g = SCHED_LOCK.lock();
            if (*t).used == 0
                || (*t).state == TASK_ZOMBIE
                || is_idle_task(t)
                || t == current()
                || (*t).id <= 1
            {
                return false;
            }
            if (*t).session != 0 {
                hook = Some(((*t).tgid, (*t).session, (*t).thread));
            }
            // The batch owner is the calling process leader; publish it for
            // a killed Linux-ABI leader too, or a terminated program would
            // leave the mount in group-commit mode.
            if (*t).thread == 0 {
                release_batch = (*t).id;
            }
            remove_from_queues_locked(t);
            (*t).state = TASK_ZOMBIE;
            (*t).exit_code = code;
            (*t).exit_sig = sig;
            (*t).vfork_done = 1;
            stamp_zombie(t);
            parent = (*t).parent;
        }
        if let Some((tgid, sid, thread)) = hook {
            crate::linux::on_task_exit(tgid, sid, thread);
        }
        if release_batch != 0 {
            // A killed package installer must not leave the mount in
            // group-commit mode.  This publishes the staged writes; the
            // installed database is updated last, so the visible state stays
            // the previous package set.
            crate::mount::ffs2_batch_release(release_batch);
        }
        if (*t).abi == 0 && (*t).thread != 0 {
            wake_join_waiter((*t).id);
        } else if (*t).thread == 0 {
            // The process is gone; its children move to the reaper so no
            // zombie is left pointing at a dead parent slot.
            reparent_children((*t).tgid, (*t).group_gen);
        }
        wake_parent(parent);
        return true;
    }
}

pub fn reap(pid: u32) -> bool {
    unsafe {
        if pid as usize >= MAX_TASKS {
            return false;
        }
        let t = &mut TASKS[pid as usize] as *mut Task;
        {
            let _g = SCHED_LOCK.lock();
            if (*t).used == 0
                || (*t).state != TASK_ZOMBIE
                || t == current()
                || (*t).on_cpu >= 0
                || is_idle_task(t)
            {
                return false;
            }
            // A thread-group leader is not released while a sibling still
            // occupies a slot: tgid is a slot index.  Reap dead siblings
            // first; a group-exit sibling is already a detached zombie, and
            // no join can reach it once the process is being waited for.
            if (*t).thread == 0
                && (*t).tgid == (*t).id
                && group_has_threads((*t).tgid)
            {
                if (*t).abi != 0 {
                    drop(_g);
                    return false;
                }
                let tgid = (*t).tgid;
                drop(_g);
                for i in 0..MAX_TASKS {
                    if TASKS[i].used != 0
                        && TASKS[i].thread != 0
                        && TASKS[i].tgid == tgid
                        && TASKS[i].state == TASK_ZOMBIE
                    {
                        let _ = reap(i as u32);
                    }
                }
                if group_has_threads(tgid) {
                    return false;
                }
            } else {
                drop(_g);
            }
        }
        finalize_reap(pid)
    }
}

unsafe fn finalize_reap(pid: u32) -> bool {
    let t = &mut TASKS[pid as usize] as *mut Task;
    let mut kslot: Option<usize> = None;
    let mut kname = [0u8; 32];
    let mut kpid = 0u32;
    let mut ldt_free: *mut u8 = core::ptr::null_mut();
    let mut io_free: *mut u8 = core::ptr::null_mut();
    {
        let _g = SCHED_LOCK.lock();
        if (*t).used == 0
            || (*t).state != TASK_ZOMBIE
            || t == current()
            || (*t).on_cpu >= 0
            || is_idle_task(t)
        {
            return false;
        }
        remove_from_queues_locked(t);
        JOIN_WAITERS[pid as usize].store(0, Ordering::Release);
        // Freeze inherited perf counters while this task's accounting is
        // still valid; slot reuse must not re-point a shadow at a stranger.
        crate::perf::task_reaped((*t).id, (*t).group_gen);
        crate::linux::futex_forget_task((*t).id);
        crate::pipe::forget_task((*t).id);
        crate::syscall::native_futex_forget_task((*t).id);
    crate::syscall::native_ring_forget_task((*t).id);
        // `task_exit` already dropped the table reference; kill_group victims
        // reach reap with it still live, and this is the fallback.
        close_task_fds(t);
        if (*t).user != 0 && (*t).pml4 != 0 {
            // Drop this task's reference on the address space's PCID before
            // the page tables can be freed or the task slot reused.
            vmm::pcid_release((*t).pml4);
            if (*t).abi == crate::linux::ABI_LINUX {
                if (*t).mm_held != 0 {
                    (*t).mm_held = 0;
                    crate::linux::address_space_release((*t).pml4);
                }
            } else {
                // Native threads share one PML4.  The dense frame database
                // counts task references (a plain process page starts
                // untracked, i.e. one implicit reference), so only the last
                // thread to be reaped destroys the page tables.
                if crate::frame::ref_drop((*t).pml4) {
                    crate::user::destroy_address_space((*t).pml4);
                }
            }
        }
        let s = (*t).kstack_slot as usize;
        if s < MAX_TASKS && KSTACK_OWNED[s] && (*t).kstack_slot != IDLE_KSTACK {
            kslot = Some(s);
            kpid = (*t).id;
            kname = (*t).name;
        }
        if (*t).sig_state != 0 {
            crate::linux::free_sig_state((*t).sig_state);
            (*t).sig_state = 0;
        }
        crate::linux::release_task_seccomp(t);
        crate::linux::release_task_timers(t);
        crate::landlock::release_task(t);
        ldt_free = (*t).ldt as *mut u8;
        io_free = (*t).io_bitmap;
        (*t).ldt = core::ptr::null_mut();
        (*t).ldt_entries = 0;
        (*t).io_bitmap = core::ptr::null_mut();
        (*t).used = 0;
        (*t).state = TASK_UNUSED;
        (*t).on_cpu = -1;
        (*t).on_rq = 0;
        (*t).pml4 = 0;
        (*t).rsp = 0;
        (*t).exit_sig = 0;
        (*t).pgid = 0;
        (*t).session = 0;
        (*t).stop_sig = 0;
        (*t).stop_unreported = 0;
        (*t).cont_unreported = 0;
    }

    // Kernel-stack reuse: a cached slot keeps its PTEs, so the common reap
    // path has no unmap and no TLB shootdown (a broadcast that measured
    // ~6.4 ms under TCG).  Only when this CPU's cache is full does the
    // historical unmap + shootdown + PMM free path run, which keeps the
    // number of resident stacks bounded.
    if !ldt_free.is_null() {
        crate::heap::kfree(ldt_free);
    }
    if !io_free.is_null() {
        crate::heap::kfree(io_free);
    }
    // The task is no longer running (checked above) and its slot still holds
    // this task's stack bytes.  Record the painted high-water mark before the
    // slot can be repainted for a new task.
    if let Some(slot) = kslot {
        crate::kstack::record_dead_task(slot, kpid, &kname);
    }
    if let Some(slot) = kslot {
        let cached;
        {
            let _g = SCHED_LOCK.lock();
            cached = release_kstack_cached(slot);
        }
        if !cached {
            let mut pages = [0u64; 16];
            let mut n = 0usize;
            {
                let _g = SCHED_LOCK.lock();
                vmm::unmap_kstack(slot, |pa| {
                    if n < pages.len() {
                        pages[n] = pa;
                        n += 1;
                    }
                });
                KSTACK_MAPPED[slot] = false;
                KSTACK_CACHED[slot] = false;
            }
            smp::tlb_shootdown();
            for &pa in pages[..n].iter() {
                pmm::free_page(pa);
            }
        }
    }
    true
}


/// True when the current CPU holds `SCHED_LOCK`.  A waker must not call
/// `wake_sleeper`/`wake_task` from that context (the lock is not reentrant),
/// and several fd/mm teardown paths run there.  Waiters also have a 2 ms tick
/// guard, so skipping the explicit kick only costs latency.
pub fn scheduler_lock_held() -> bool {
    SCHED_LOCK.locked.load(Ordering::Relaxed)
}

/// Wake a task sleeping in wait4/futex and clear its timeout.
pub unsafe fn wake_sleeper(pid: u32) -> bool {
    let Some(t) = task_mut(pid) else { return false };
    {
        let _g = SCHED_LOCK.lock();
        if (*t).state != TASK_SLEEPING && (*t).state != TASK_BLOCKED {
            return false;
        }
        (*t).wake_tick = 0;
        (*t).state = TASK_READY;
        if (*t).on_cpu < 0 {
            enqueue_locked(t);
        }
    }
    smp::kick_idle_cpus();
    true
}

/// Notify a parent that one of its children changed state.
unsafe fn wake_parent(parent: u32) {
    if parent == 0 {
        return;
    }
    let _ = wake_sleeper(parent);
    crate::linux::on_child_exit(parent);
}

/// A child as observed by wait4.  `sig == 0` means a normal exit.
#[derive(Clone, Copy)]
pub struct ChildStatus {
    pub pid: u32,
    pub code: i32,
    pub sig: u8,
}

fn child_matches(t: &Task, parent: u32, want_pid: i32, want_pgid: i32) -> bool {
    t.used != 0
        && t.user != 0
        && t.abi == crate::linux::ABI_LINUX
        && t.thread == 0
        && t.parent == parent
        && (want_pid <= 0 || t.id as i32 == want_pid)
        && (want_pgid <= 0 || t.pgid == want_pgid as u32)
}

pub unsafe fn find_zombie_child(
    parent: u32,
    want_pid: i32,
    want_pgid: i32,
) -> Option<ChildStatus> {
    for t in TASKS.iter() {
        if t.state == TASK_ZOMBIE && child_matches(t, parent, want_pid, want_pgid) {
            return Some(ChildStatus {
                pid: t.id,
                code: t.exit_code,
                sig: t.exit_sig,
            });
        }
    }
    None
}

pub unsafe fn has_live_child(parent: u32, want_pid: i32, want_pgid: i32) -> bool {
    for t in TASKS.iter() {
        if t.state != TASK_ZOMBIE && child_matches(t, parent, want_pid, want_pgid) {
            return true;
        }
    }
    false
}

pub unsafe fn set_pgid(pid: u32, pgid: u32) {
    if let Some(t) = task_mut(pid) {
        (*t).pgid = pgid;
    }
}

pub unsafe fn get_pgid(pid: u32) -> u32 {
    match task_mut(pid) {
        Some(t) => (*t).pgid,
        None => 0,
    }
}

pub unsafe fn set_session(pid: u32, sid: u32) {
    if let Some(t) = task_mut(pid) {
        (*t).session = sid;
    }
}

/// Raw session id read; like `get_pgid` this is a single word that callers
/// (the PTY layer) inspect without taking `SCHED_LOCK`.
pub unsafe fn get_session(pid: u32) -> u32 {
    match task_mut(pid) {
        Some(t) => (*t).session,
        None => 0,
    }
}

/// Notify a parent that a child changed state (stop/continue/exit).
unsafe fn notify_parent(parent: u32) {
    if parent != 0 {
        wake_parent(parent);
        smp::kick_idle_cpus();
    }
}

/// One join waiter per native thread slot.  The kernel bounds join to one
/// waiter per target; a second concurrent join gets `EDEADLK`.  Entry value is
/// the waiting task's slot id (0 = none).
static JOIN_WAITERS: [AtomicU32; MAX_TASKS] = [const { AtomicU32::new(0) }; MAX_TASKS];

unsafe fn take_join_waiter(slot: u32) -> u32 {
    if slot as usize >= MAX_TASKS {
        return 0;
    }
    JOIN_WAITERS[slot as usize].swap(0, Ordering::AcqRel)
}

/// Wake the task blocked in `SYS_THREAD_JOIN` for `slot`, if any.  Caller must
/// not hold `SCHED_LOCK` (wake_sleeper takes it).
unsafe fn wake_join_waiter(slot: u32) {
    let waiter = take_join_waiter(slot);
    if waiter != 0 {
        let _ = wake_sleeper(waiter);
    }
}

/// Explicit worker exit (`SYS_THREAD_EXIT`): only the calling thread becomes a
/// zombie and the process continues.  The join status is `code`.
pub unsafe fn thread_exit(code: i32) -> ! {
    let t = current();
    if !t.is_null() && (*t).abi == 0 && (*t).thread != 0 {
        let slot = (*t).id;
        // Explicit worker exit still releases this thread's fd-table
        // reference and pipe wait registration; the table survives while the
        // process has other references.
        close_task_fds(t);
        crate::pipe::forget_task(slot);
        crate::syscall::native_futex_forget_task(slot);
        crate::syscall::native_ring_forget_task(slot);
        if (*t).detached != 0 {
            DEAD_THREADS.store(true, Ordering::Relaxed);
        }
        // Drop this worker's ThreadCred row; the process row survives while
        // the leader or another worker is live.
        crate::cred::release_task(slot);
        {
            let _g = SCHED_LOCK.lock();
            (*t).state = TASK_ZOMBIE;
            (*t).exit_code = code;
            (*t).wait_kind = WAIT_NONE;
            (*t).wake_tick = 0;
        }
        wake_join_waiter(slot);
        schedule();
        loop {
            cpu::halt();
        }
    }
    task_exit(code)
}

/// Resolve a native pid/tid to the signalable process leader.  A native
/// worker TID maps to its `tgid`; Linux tasks and kernel slots are returned
/// unchanged.  Native signals are process-directed in M1, so a signal sent to
/// a worker is delivered to its leader.
pub unsafe fn resolve_native_pid(id: u32) -> u32 {
    if id as usize >= MAX_TASKS {
        for t in TASKS.iter() {
            if t.used != 0 && t.abi == 0 && t.thread != 0 && t.tid == id {
                return t.tgid;
            }
        }
        return id;
    }
    let t = &TASKS[id as usize];
    if t.used != 0 && t.abi == 0 && t.thread != 0 {
        return t.tgid;
    }
    // A stale/low slot id may still be a live worker TID in a group.
    for t in TASKS.iter() {
        if t.used != 0 && t.abi == 0 && t.thread != 0 && t.tid == id {
            return t.tgid;
        }
    }
    id
}

/// Stop `pid` with a job-control signal.  Returns false when the target is
/// already stopped, a zombie, or the calling task itself (self-stops are
/// applied on the syscall-return path, where the caller can block safely).
pub unsafe fn job_stop_task(pid: u32, sig: u8) -> bool {
    if pid as usize >= MAX_TASKS {
        return false;
    }
    let t = &mut TASKS[pid as usize] as *mut Task;
    let parent;
    {
        let _g = SCHED_LOCK.lock();
        if (*t).used == 0
            || (*t).state == TASK_ZOMBIE
            || (*t).state == TASK_STOPPED
            || t == current()
            || is_idle_task(t)
        {
            return false;
        }
        remove_from_queues_locked(t);
        (*t).state = TASK_STOPPED;
        (*t).stop_sig = sig;
        (*t).stop_unreported = 1;
        (*t).cont_unreported = 0;
        (*t).wake_tick = 0;
        (*t).wait_kind = WAIT_NONE;
        parent = (*t).parent;
    }
    notify_parent(parent);
    true
}

/// Resume `pid` after SIGCONT.  Returns true when the task was stopped.
pub unsafe fn job_continue_task(pid: u32) -> bool {
    if pid as usize >= MAX_TASKS {
        return false;
    }
    let t = &mut TASKS[pid as usize] as *mut Task;
    let parent;
    {
        let _g = SCHED_LOCK.lock();
        if (*t).used == 0
            || (*t).state == TASK_ZOMBIE
            || (*t).state != TASK_STOPPED
            || t == current()
        {
            return false;
        }
        (*t).stop_sig = 0;
        (*t).cont_unreported = 1;
        (*t).state = TASK_READY;
        if (*t).on_cpu < 0 {
            enqueue_locked(t);
        }
        parent = (*t).parent;
    }
    notify_parent(parent);
    true
}

/// Stop the current task and schedule away.  Returns after SIGCONT has made
/// the task runnable again.  Called from the syscall-return signal path and
/// from the PTY background-job gate (never with a lock held).
pub unsafe fn job_stop_current(sig: u8) {
    let t = current();
    if t.is_null() {
        return;
    }
    let parent;
    {
        let _g = SCHED_LOCK.lock();
        if (*t).used == 0 || (*t).state == TASK_ZOMBIE || (*t).state == TASK_STOPPED {
            return;
        }
        remove_from_queues_locked(t);
        (*t).state = TASK_STOPPED;
        (*t).stop_sig = sig;
        (*t).stop_unreported = 1;
        (*t).cont_unreported = 0;
        (*t).wake_tick = 0;
        (*t).wait_kind = WAIT_NONE;
        parent = (*t).parent;
    }
    notify_parent(parent);
    schedule();
}

/// Report and clear a queued stop/continue event for a child.  Exit events
/// come from `find_zombie_child`; stop and continue are only visible with the
/// matching wait4 option.
pub const WAIT_EVENT_EXIT: u8 = 0;
pub const WAIT_EVENT_STOP: u8 = 1;
pub const WAIT_EVENT_CONTINUE: u8 = 2;

#[derive(Clone, Copy)]
pub struct ChildEvent {
    pub pid: u32,
    pub code: i32,
    pub sig: u8,
    pub kind: u8,
}

pub unsafe fn find_child_event(
    parent: u32,
    want_pid: i32,
    want_pgid: i32,
    want_stop: bool,
    want_cont: bool,
) -> Option<ChildEvent> {
    let _g = SCHED_LOCK.lock();
    // Exits always win: a zombie's earlier stop event must not shadow it.
    for i in 0..MAX_TASKS {
        let t = &TASKS[i];
        if t.state == TASK_ZOMBIE && child_matches(t, parent, want_pid, want_pgid) {
            return Some(ChildEvent {
                pid: t.id,
                code: t.exit_code,
                sig: t.exit_sig,
                kind: WAIT_EVENT_EXIT,
            });
        }
    }
    if want_stop {
        for i in 0..MAX_TASKS {
            let t = &mut TASKS[i];
            if t.state == TASK_STOPPED
                && t.stop_unreported != 0
                && child_matches(t, parent, want_pid, want_pgid)
            {
                t.stop_unreported = 0;
                return Some(ChildEvent {
                    pid: t.id,
                    code: 0,
                    sig: t.stop_sig,
                    kind: WAIT_EVENT_STOP,
                });
            }
        }
    }
    if want_cont {
        for i in 0..MAX_TASKS {
            let t = &mut TASKS[i];
            if t.cont_unreported != 0
                && t.state != TASK_STOPPED
                && t.state != TASK_ZOMBIE
                && child_matches(t, parent, want_pid, want_pgid)
            {
                t.cont_unreported = 0;
                return Some(ChildEvent {
                    pid: t.id,
                    code: 0,
                    sig: 0,
                    kind: WAIT_EVENT_CONTINUE,
                });
            }
        }
    }
    None
}

fn child_matches_native(t: &Task, parent: u32, want_pid: i32) -> bool {
    t.used != 0
        && t.user != 0
        && t.abi == 0
        && t.thread == 0
        && t.parent == parent
        && (want_pid <= 0 || t.id as i32 == want_pid)
}

/// Native `SYS_WAIT_STATUS` event lookup.  Deliberately matches only native
/// children; the Linux wait4 path uses `find_child_event`.
pub unsafe fn has_native_child(parent: u32, want_pid: i32) -> bool {
    let _g = SCHED_LOCK.lock();
    has_native_child_locked(parent, want_pid)
}

unsafe fn has_native_child_locked(parent: u32, want_pid: i32) -> bool {
    TASKS
        .iter()
        .any(|t| child_matches_native(t, parent, want_pid))
}

pub unsafe fn find_native_child_event(
    parent: u32,
    want_pid: i32,
    want_stop: bool,
    want_cont: bool,
) -> Option<ChildEvent> {
    let _g = SCHED_LOCK.lock();
    find_native_child_event_locked(parent, want_pid, want_stop, want_cont)
}

unsafe fn find_native_child_event_locked(
    parent: u32,
    want_pid: i32,
    want_stop: bool,
    want_cont: bool,
) -> Option<ChildEvent> {
    for i in 0..MAX_TASKS {
        let t = &TASKS[i];
        if t.state == TASK_ZOMBIE && child_matches_native(t, parent, want_pid) {
            return Some(ChildEvent {
                pid: t.id,
                code: t.exit_code,
                sig: t.exit_sig,
                kind: WAIT_EVENT_EXIT,
            });
        }
    }
    if want_stop {
        for i in 0..MAX_TASKS {
            let t = &mut TASKS[i];
            if t.state == TASK_STOPPED
                && t.stop_unreported != 0
                && child_matches_native(t, parent, want_pid)
            {
                t.stop_unreported = 0;
                return Some(ChildEvent {
                    pid: t.id,
                    code: 0,
                    sig: t.stop_sig,
                    kind: WAIT_EVENT_STOP,
                });
            }
        }
    }
    if want_cont {
        for i in 0..MAX_TASKS {
            let t = &mut TASKS[i];
            if t.cont_unreported != 0
                && t.state != TASK_STOPPED
                && t.state != TASK_ZOMBIE
                && child_matches_native(t, parent, want_pid)
            {
                t.cont_unreported = 0;
                return Some(ChildEvent {
                    pid: t.id,
                    code: 0,
                    sig: 0,
                    kind: WAIT_EVENT_CONTINUE,
                });
            }
        }
    }
    None
}

/// Block until a native child changes state.  Returns the event, or `None`
/// when the caller must re-check (a signal or another event woke it).  The
/// event scan and the BLOCKED store happen under one `SCHED_LOCK`, so a child
/// exit between them cannot lose the wakeup.
pub unsafe fn wait_native_child_event(
    parent: u32,
    want_pid: i32,
    want_stop: bool,
    want_cont: bool,
) -> Option<ChildEvent> {
    let me = current();
    if me.is_null() {
        return None;
    }
    {
        let _g = SCHED_LOCK.lock();
        if let Some(ev) = find_native_child_event_locked(parent, want_pid, want_stop, want_cont) {
            return Some(ev);
        }
        if !has_native_child_locked(parent, want_pid) {
            return None;
        }
        (*me).wake_tick = 0;
        (*me).wait_kind = WAIT_NONE;
        (*me).state = TASK_BLOCKED;
    }
    schedule();
    None
}

/// Blocking `SYS_WAIT`: same parent/thread rules as the historical polling
/// loop, but a child exit wakes the parent immediately instead of after a
/// 5 ms sleep.  This is the hot path of the native fork benchmark.
pub unsafe fn wait_pid_blocking(pid: u32, parent: u32) -> i64 {
    let me = current();
    // Capture the child's identity once.  A slot number is reused immediately,
    // so a bare `pid` can name a *different* child after the first was reaped;
    // the handle makes that case `ECHILD` instead of blocking on (or returning
    // the exit status of) the replacement.
    let mut handle: Option<TaskHandle> = None;
    loop {
        let _g = SCHED_LOCK.lock();
        let h = match handle {
            Some(h) => h,
            None => match task_handle(pid) {
                Some(h) => {
                    handle = Some(h);
                    h
                }
                None => return -3,
            },
        };
        let Some(t) = resolve(h) else {
            return -3;
        };
        if (*t).used == 0 || (*t).parent != parent || (*t).thread != 0 {
            return -3;
        }
        if (*t).state == TASK_ZOMBIE {
            return (*t).exit_code as i64;
        }
        if me.is_null() {
            return -3;
        }
        (*me).wake_tick = 0;
        (*me).wait_kind = WAIT_NONE;
        (*me).state = TASK_BLOCKED;
        drop(_g);
        schedule();
    }
}

pub unsafe fn set_sig_state(pid: u32, p: u64) {
    if let Some(t) = task_mut(pid) {
        (*t).sig_state = p;
    }
}

pub unsafe fn get_sig_state(pid: u32) -> u64 {
    match task_mut(pid) {
        Some(t) => (*t).sig_state,
        None => 0,
    }
}

/// Mark a task dead by signal.  Every thread of the group drops its fd-table
/// reference; only the group leader remains waitable.
pub unsafe fn terminate(pid: u32, sig: u8) -> bool {
    if pid as usize >= MAX_TASKS {
        return false;
    }
    let t = &mut TASKS[pid as usize] as *mut Task;
    let parent;
    let mut hook: Option<(u32, u32, u8)> = None;
    let mut reparent: Option<(u32, u32)> = None;
    {
        let _g = SCHED_LOCK.lock();
        if (*t).used == 0 || (*t).state == TASK_ZOMBIE || t == current() {
            return false;
        }
        let tgid = (*t).tgid;
        if (*t).thread == 0 {
            reparent = Some((tgid, (*t).group_gen));
        }
        if (*t).abi == crate::linux::ABI_LINUX && (*t).thread == 0 {
            hook = Some((tgid, (*t).session, 0));
        }
        for i in 0..MAX_TASKS {
            let c = &mut TASKS[i] as *mut Task;
            if (*c).used == 0
                || c == current()
                || (*c).tgid != tgid
                || (*c).abi != crate::linux::ABI_LINUX
            {
                continue;
            }
            remove_from_queues_locked(c);
            close_task_fds(c);
            (*c).state = TASK_ZOMBIE;
            (*c).exit_code = 0;
            (*c).exit_sig = sig;
            (*c).wait_kind = WAIT_NONE;
            (*c).vfork_done = 1;
            stamp_zombie(c);
            crate::linux::futex_forget_task((*c).id);
            crate::pipe::forget_task((*c).id);
            if (*c).thread != 0 {
                DEAD_THREADS.store(true, Ordering::Relaxed);
            }
        }
        parent = (*t).parent;
        DEAD_THREADS.store(true, Ordering::Relaxed);
    }
    if let Some((tgid, sid, thread)) = hook {
        crate::linux::on_task_exit(tgid, sid, thread);
    }
    // A killed task never runs `task_exit`, so revoke its native credential
    // rows here (after SCHED_LOCK is dropped).  Linux tasks are a no-op.
    unsafe { crate::cred::release_task(pid) };
    if let Some((tgid, gen)) = reparent {
        // A SIGKILLed process is gone: its children now belong to the reaper,
        // exactly as for a normal exit.  Without this a kill of a Firefox
        // content process stranded every child behind a dead parent slot.
        // Reparent before the wake so a waiter cannot reap the slot first.
        reparent_children(tgid, gen);
    }
    wake_parent(parent);
    true
}

/// Kill every CLONE_THREAD sibling of `keep` (execve discards other threads).
pub unsafe fn kill_threads(tgid: u32, keep: u32) {
    let _g = SCHED_LOCK.lock();
    for i in 0..MAX_TASKS {
        let t = &mut TASKS[i] as *mut Task;
        if (*t).used == 0
            || (*t).thread == 0
            || (*t).tgid != tgid
            || (*t).id == keep
            || (*t).state == TASK_ZOMBIE
        {
            continue;
        }
        remove_from_queues_locked(t);
        close_task_fds(t);
        (*t).state = TASK_ZOMBIE;
        (*t).exit_sig = 0;
        (*t).wait_kind = WAIT_NONE;
        crate::linux::futex_forget_task((*t).id);
        crate::pipe::forget_task((*t).id);
        DEAD_THREADS.store(true, Ordering::Relaxed);
    }
}

pub fn state_of(pid: u32) -> Option<u8> {
    unsafe {
        let _g = SCHED_LOCK.lock();
        if pid as usize >= MAX_TASKS || TASKS[pid as usize].used == 0 {
            None
        } else {
            Some(TASKS[pid as usize].state)
        }
    }
}

pub fn exit_code_of(pid: u32) -> Option<i32> {
    unsafe {
        let _g = SCHED_LOCK.lock();
        if pid as usize >= MAX_TASKS || TASKS[pid as usize].used == 0 {
            None
        } else {
            Some(TASKS[pid as usize].exit_code)
        }
    }
}

// ---------------------------------------------------------------------------
// Orphan reparenting and the periodic zombie sweep
// ---------------------------------------------------------------------------
//
// History: `reap_zombies(parent)` collects only zombies whose `parent` is the
// caller or 0, and its only caller was the shell prompt loop.  A zombie whose
// parent exited (or never called `wait4`) therefore held its slot until that
// parent died, and if the parent *had* died, nothing reparented the children
// at all: they kept pointing at the dead slot forever.  That is the leak that
// filled the 128-entry table with 124 live slots plus zombies during a
// Firefox session (highest PID 127 = MAX_TASKS-1, content process state=5).
//
// Two mechanisms fix it:
//   1. `reparent_children` runs when a process's last thread exits and moves
//      its children to the boot reaper, with `orphaned = 1` so the sweep knows
//      no parent will ever collect them.
//   2. `sweep_zombies` runs from `schedule()` (driven by the PIT tick) and
//      releases uncollectable zombies, batched and rate-limited.  It never
//      touches a zombie whose recorded parent slot still holds that parent
//      (`parent_gen` match), so a real `wait4` still sees the real status.

/// True when `parent` names a live task and, if `gen` is known, the same
/// incarnation that created the child.  A recycled slot has a new
/// `group_gen`, so it does not inherit a dead parent's zombies.
unsafe fn parent_alive(parent: u32, gen: u32) -> bool {
    if parent == NO_REAPER {
        return false;
    }
    match task_mut(parent) {
        None => false,
        Some(p) => {
            if (*p).state == TASK_ZOMBIE || (*p).state == TASK_UNUSED {
                return false;
            }
            gen == 0 || (*p).group_gen == gen
        }
    }
}

/// Move every child of the dying task `pid` to the boot reaper.
///
/// Returns the number of children reparented.  Called with `SCHED_LOCK` held
/// from the last-thread exit paths.  Live children keep running; their
/// `parent` now names the reaper so `getppid`/SIGCHLD cannot target a slot
/// that is about to be reused.  Zombie children are also moved (and marked
/// `orphaned`) so the sweep can release their slots instead of waiting for a
/// parent that no longer exists.
unsafe fn reparent_children_locked(pid: u32, gen: u32, deaths: &mut [u32], nd: &mut usize) -> usize {
    let reaper = reaper_pid();
    if reaper == NO_REAPER || reaper == pid {
        return 0;
    }
    let reaper_gen = match task_mut(reaper) {
        Some(r) if (*r).used != 0 => (*r).group_gen,
        _ => return 0,
    };
    let mut n = 0;
    for i in 0..MAX_TASKS {
        let c = &mut TASKS[i] as *mut Task;
        if (*c).used == 0 || (*c).id == pid {
            continue;
        }
        if (*c).parent != pid {
            continue;
        }
        // A slot can be reused between the child's spawn and now; the
        // generation pins the identity.  A mismatch means the child belongs
        // to a *previous* task in this slot that already exited, which is
        // itself an orphan.
        if gen != 0 && (*c).parent_gen != 0 && (*c).parent_gen != gen {
            continue;
        }
        (*c).parent = reaper;
        (*c).parent_gen = reaper_gen;
        (*c).orphaned = 1;
        // PR_SET_PDEATHSIG: a child that registered a signal for "my parent
        // died" gets it here, at the moment the parent's thread group is
        // actually gone.  This previously returned success from `prctl` while
        // storing nothing, so a supervisor that armed PDEATHSIG to clean up a
        // helper was never told and the helper leaked.
        //
        // The signal is *recorded* here, not queued: this function runs with
        // `SCHED_LOCK` held and signal delivery takes it.  The caller posts
        // the recorded signals after releasing the lock.
        if (*c).pdeathsig != 0 && (*c).state != TASK_ZOMBIE && *nd < deaths.len() {
            // Record the *slot*, not the TID: `task_mut`/`queue_signal` index
            // the task table by slot, and for a CLONE_THREAD sibling the TID
            // and the slot are different numbers.
            deaths[*nd] = (i as u32) | ((*c).pdeathsig as u32) << 24;
            *nd += 1;
            (*c).pdeathsig = 0; // one-shot, as Linux delivers it once
        }
        if (*c).state == TASK_ZOMBIE && (*c).zombie_since == 0 {
            (*c).zombie_since = crate::pit::uptime_ms();
        }
        n += 1;
    }
    n
}

/// Reparent the children of an exiting process.  `tgid`/`gen` identify the
/// process; only the last thread calls this.  Must not hold `SCHED_LOCK`.
pub unsafe fn reparent_children(tgid: u32, gen: u32) -> usize {
    // The task table is the hard bound: a process cannot have more children
    // than there are slots.  A smaller buffer would silently drop
    // PDEATHSIG notifications for the tail, which is exactly the leak the
    // feature exists to prevent, so the buffer is sized to the table.
    // 320 * 4 bytes is 1280 bytes of stack on a kernel stack that is
    // measured in pages; this runs once per exiting process leader.
    let mut deaths = [0u32; MAX_TASKS];
    let mut nd = 0usize;
    let n = {
        let _g = SCHED_LOCK.lock();
        reparent_children_locked(tgid, gen, &mut deaths, &mut nd)
    };
    // Deliver the PDEATHSIG notifications outside the lock, which signal
    // delivery needs.
    for i in 0..nd {
        let id = deaths[i] & 0x00ff_ffff;
        let sig = (deaths[i] >> 24) as u64;
        crate::linux::signal_task_by_slot(id, sig);
    }
    n
}

/// One bounded sweep pass.  Returns the number of slots released.
///
/// The whole decision is made under `SCHED_LOCK`, so occupancy, `parent_alive`
/// and the victim list cannot disagree with a concurrent spawn or `wait4`.
///
/// Rules, in order:
///   * only `TASK_ZOMBIE` entries are considered.  A live or stopped task is
///     never released, and neither is a `CLONE_THREAD` sibling (its leader is
///     the waitable object; `reap_dead_threads` owns those slots);
///   * a zombie that still has its **real** parent (`orphaned == 0`) is
///     skipped while that parent incarnation is alive.  That parent may still
///     call `wait4` and must observe the true exit status, however old the
///     zombie is.  This is the rule that preserves `wait4` semantics;
///   * anything else is uncollectable: the parent exited, or the parent slot
///     was recycled (`parent_gen` mismatch).  It is released immediately once
///     the table is 75% full, otherwise after `ORPHAN_GRACE_MS`.
///
/// Only the group leader is waitable, so threads are excluded explicitly.
unsafe fn sweep_zombies_once() -> usize {
    let now = crate::pit::uptime_ms();
    let mut victims = [0u32; SWEEP_BATCH];
    let mut n = 0usize;
    let mut used = 0usize;
    let mut freed = 0usize;
    let mut orphans = 0usize;
    {
        let _g = SCHED_LOCK.lock();
        let me = current();
        for t in TASKS.iter() {
            if t.used != 0 {
                used += 1;
            }
        }
        for i in 0..MAX_TASKS {
            if n >= SWEEP_BATCH {
                break;
            }
            let t = &mut TASKS[i] as *mut Task;
            if (*t).used == 0
                || (*t).state != TASK_ZOMBIE
                || t == me
                || (*t).on_cpu >= 0
                || is_idle_task(t)
                || (*t).thread != 0
            {
                continue;
            }
            let real_parent = if (*t).orphaned == 0 {
                parent_alive((*t).parent, (*t).parent_gen)
            } else {
                false
            };
            if real_parent {
                continue;
            }
            let pressure = used.saturating_mul(100) >= MAX_TASKS * SWEEP_PRESSURE_PCT;
            let age = now.saturating_sub((*t).zombie_since);
            let old_enough = (*t).zombie_since != 0 && age >= ORPHAN_GRACE_MS;
            if !pressure && !old_enough {
                continue;
            }
            victims[n] = i as u32;
            n += 1;
            if (*t).parent != NO_REAPER {
                orphans += 1;
            }
        }
    }
    for &slot in victims[..n].iter() {
        // `reap` refuses a slot that stopped being a zombie, so a racer that
        // collected it first only costs this pass a wasted iteration.
        if reap(slot) {
            freed += 1;
        }
    }
    if freed != 0 {
        SWEEP_ORPHANS.fetch_add(orphans as u32, Ordering::Relaxed);
        let total = SWEEP_RECLAIMED.fetch_add(freed as u32, Ordering::Relaxed) + freed as u32;
        // One line per pass, not per slot: a batch of 32 is still one event.
        crate::kprintln!(
            "sched: zombie sweep reclaimed {} slot(s) \
             (used={} max={} swept={} alloc-fail={})",
            freed,
            used.saturating_sub(freed),
            MAX_TASKS,
            total,
            SLOT_FAILURES.load(Ordering::Relaxed)
        );
    }
    freed
}

/// Occupancy and counters, read under `SCHED_LOCK`.
pub fn slot_stats() -> (usize, u32, u32, u32) {
    let used = unsafe {
        let _g = SCHED_LOCK.lock();
        TASKS.iter().filter(|t| t.used != 0).count()
    };
    (
        used,
        SWEEP_RECLAIMED.load(Ordering::Relaxed),
        SWEEP_ORPHANS.load(Ordering::Relaxed),
        SLOT_FAILURES.load(Ordering::Relaxed),
    )
}

/// Ask for a sweep pass when one is due.  Called from the timer interrupt, so
/// it is pure atomics: no lock and no scan of the task table.  250 ms is the
/// worst-case delay for reclaiming a slot; each pass can release
/// `SWEEP_BATCH` (32) slots, so the drain rate is 128 slots/s.
pub fn request_sweep_if_due() {
    if !SWEEP_ENABLED.load(Ordering::Relaxed) {
        return;
    }
    let now = crate::pit::uptime_ms() as u32;
    let last = LAST_SWEEP_MS.load(Ordering::Relaxed);
    if now.wrapping_sub(last) < SWEEP_INTERVAL_MS {
        return;
    }
    SWEEP_DUE.store(true, Ordering::Release);
}

/// Occupancy and counters as a best-effort snapshot.  Does **not** take
/// `SCHED_LOCK`, so it is safe from paths that already hold it and from the
/// allocation fast path, where taking the lock twice would deadlock.
fn slot_stats_nolock() -> (usize, u32, u32, u32) {
    let mut used = 0;
    unsafe {
        for t in TASKS.iter() {
            if t.used != 0 {
                used += 1;
            }
        }
    }
    (
        used,
        SWEEP_RECLAIMED.load(Ordering::Relaxed),
        SWEEP_ORPHANS.load(Ordering::Relaxed),
        SLOT_FAILURES.load(Ordering::Relaxed),
    )
}

/// Number of free slots at or below which a spawn path runs a synchronous
/// reclaim before trying to allocate.  Two slots of headroom means a fork and
/// its immediate child both fit without paying the cost.
const SPAWN_RECLAIM_FREE: usize = 2;

/// Reclaim uncollectable zombies when the table is about to be exhausted.
///
/// The periodic pass alone is not enough: a fork storm can create hundreds of
/// orphans inside one 250 ms sweep interval (a cold `fork()` under TCG takes a
/// few milliseconds, and a dying process may leave dozens of children).  This
/// runs one synchronous batch at the start of the spawn path — before
/// `SCHED_LOCK` is taken, so `reap` can take it itself.
///
/// The trigger is deliberately "less than three slots free", **not** a
/// percentage: the reclaim tears down page tables and can run a TLB
/// shootdown, so it must only be paid when an allocation would otherwise
/// fail.  A normal spawn walks two atomics and a byte scan.
///
/// Must be called without `SCHED_LOCK` held.
pub unsafe fn reclaim_for_spawn() {
    if !SWEEP_ENABLED.load(Ordering::Relaxed) {
        return;
    }
    let used = slot_stats_nolock().0;
    if used + SPAWN_RECLAIM_FREE < MAX_TASKS {
        return;
    }
    // The sweep ignores the grace period under pressure, so this releases
    // every zombie whose parent can never collect it.
    sweep_zombies_once();
}

/// Run a due sweep pass.  Called from `schedule()`, which never holds
/// `SCHED_LOCK` and runs on the task's own kernel stack, so `reap`'s page-table
/// teardown and TLB shootdown are safe here.  A second CPU returns at once;
/// the pass is bounded to `SWEEP_BATCH` reaps.
pub fn run_due_sweep() {
    if !SWEEP_ENABLED.load(Ordering::Relaxed) {
        return;
    }
    if !SWEEP_DUE.swap(false, Ordering::AcqRel) {
        return;
    }
    if SWEEP_BUSY.swap(true, Ordering::AcqRel) {
        // Another CPU is sweeping; re-arm so this pass is not lost.
        SWEEP_DUE.store(true, Ordering::Release);
        return;
    }
    unsafe {
        sweep_zombies_once();
    }
    LAST_SWEEP_MS.store(crate::pit::uptime_ms() as u32, Ordering::Relaxed);
    SWEEP_BUSY.store(false, Ordering::Release);
}

/// Stamp the moment a task became a zombie.  Called from every path that
/// stores `TASK_ZOMBIE` for a task that can become a waitable object.
unsafe fn stamp_zombie(t: *mut Task) {
    if (*t).zombie_since == 0 {
        (*t).zombie_since = crate::pit::uptime_ms();
    }
}

/// Name a failed task-slot allocation on the serial log.
///
/// The pre-merge code returned a bare ENOMEM/`None`; the Firefox failure had
/// to be reconstructed from `ps` output (124 used, highest PID 127).  The
/// first failure and then every 64th are printed, so a dying browser cannot
/// flood the console while the cause stays visible.  `used` is captured by the
/// caller while it holds `SCHED_LOCK`.
pub fn report_slot_exhaustion(what: &str, used: usize) {
    let n = SLOT_FAILURES.fetch_add(1, Ordering::Relaxed) + 1;
    if n != 1 && n % 64 != 0 {
        return;
    }
    crate::kprintln!(
        "sched: no free task slot ({}: used={} max={} swept={} orphans={} fail={})",
        what,
        used,
        MAX_TASKS,
        SWEEP_RECLAIMED.load(Ordering::Relaxed),
        SWEEP_ORPHANS.load(Ordering::Relaxed),
        n
    );
}

pub fn reap_zombies(parent: u32) -> usize {
    unsafe {
        let mut n = 0;
        for i in 0..MAX_TASKS {
            if TASKS[i].used != 0
                && TASKS[i].state == TASK_ZOMBIE
                && TASKS[i].id != current_pid()
                && (TASKS[i].parent == parent || TASKS[i].parent == 0)
                && TASKS[i].user != 0
                && !(TASKS[i].abi == 0 && TASKS[i].thread != 0)
            {
                if reap(i as u32) {
                    n += 1;
                }
            }
        }
        n
    }
}

impl TaskInfo {
    pub const fn empty() -> Self {
        TaskInfo {
            pid: 0,
            ppid: 0,
            state: TASK_UNUSED,
            priority: 0,
            cpu_ticks: 0,
            user: false,
            exit_code: 0,
            name: [0; 32],
        }
    }
}

/// Number of live task slots.  `get_tasks` stops at `out.len()`, so callers
/// that only want a count (SYS_INFO) must not infer it from a bounded snapshot:
/// with MAX_TASKS at 320 a 128-entry buffer would report 128 for any load
/// above that.  Counting is a cheap scan under the same lock.
pub fn task_count() -> usize {
    unsafe {
        let _g = SCHED_LOCK.lock();
        TASKS.iter().filter(|t| t.used != 0).count()
    }
}

/// Tasks created since boot.  Linux's `/proc/stat` `processes` field is the
/// fork count, not the live task count; incrementing this in `init_task` also
/// counts kernel and idle tasks, which is exactly what Linux's fork counter
/// does.
pub fn forks_total() -> u64 {
    FORKS.load(Ordering::Relaxed)
}

/// Completed context switches summed over every online CPU.
pub fn switch_total() -> u64 {
    let mut n = 0u64;
    for cpu in 0..crate::smp::MAX_CPUS {
        if !crate::smp::is_online(cpu) {
            continue;
        }
        n = n.saturating_add(
            crate::smp::cpu_of(cpu).switches.load(Ordering::Relaxed),
        );
    }
    n
}

/// Live runnable/blocked counts for `/proc/stat` (`procs_running` counts
/// READY+RUNNING, `procs_blocked` counts TASK_BLOCKED, matching Linux).
pub fn runnable_blocked() -> (u32, u32) {
    let mut run = 0u32;
    let mut blocked = 0u32;
    unsafe {
        let _g = SCHED_LOCK.lock();
        for t in TASKS.iter() {
            if t.used == 0 {
                continue;
            }
            match t.state {
                TASK_READY | TASK_RUNNING => run += 1,
                TASK_BLOCKED => blocked += 1,
                _ => {}
            }
        }
    }
    (run, blocked)
}

/// Aggregate CPU time across every online CPU, in PIT ticks (1 kHz).
///
/// Returns `(user, system, idle)`.  The counters are the per-CPU tick
/// accumulators incremented by `on_tick` (classified by the interrupted CS),
/// not a sum over live tasks: Linux's `/proc/stat` totals are monotonic and
/// include time charged to processes that have already exited.  Summing only
/// live tasks made `user` drop back to zero after every probe exited and
/// could read zero on a fast KVM guest that had not yet taken a ring-3 tick.
///
/// `sys_ticks` counts every ring-0 tick, including ticks taken while the
/// per-CPU idle task is current; `ticks - task_ticks` is exactly that idle
/// slice, so it is subtracted from the system figure and reported as `idle`
/// instead of being counted twice.
///
/// Why it exists: `emit_proc_stat` used to answer a hardcoded
/// `cpu  0 0 0 0 0 0 0 0 0 0`, so `top`, `vmstat` and `htop` divided by a
/// constant zero and could never show CPU usage.  That is the same
/// fabricated-value class as `sysinfo`'s old `procs = 1`.  `nice`, `iowait`,
/// `irq`, `softirq`, `steal` and the guest columns stay 0 because this kernel
/// keeps no accounting for them — see `emit_proc_stat`, which states that
/// rather than hiding it.
pub fn cpu_time_totals() -> (u64, u64, u64) {
    let mut user = 0u64;
    let mut sys = 0u64;
    let mut idle = 0u64;
    for cpu in 0..crate::smp::MAX_CPUS {
        if !crate::smp::is_online(cpu) {
            continue;
        }
        let pc = crate::smp::cpu_of(cpu);
        user = user.saturating_add(pc.user_ticks.load(Ordering::Relaxed));
        // `sys_ticks` counts every ring-0 tick, including ticks taken with
        // the idle task current.  `/proc/stat` needs the *system* column
        // (ring 0 minus idle) so that `user + system + idle` equals the
        // tick total, and the per-CPU `cpuN` lines must use the same split or
        // the aggregate row will not equal their sum.
        let s = pc.sys_ticks.load(Ordering::Relaxed);
        let i = pc
            .ticks
            .load(Ordering::Relaxed)
            .saturating_sub(pc.task_ticks.load(Ordering::Relaxed))
            .min(s);
        sys = sys.saturating_add(s.saturating_sub(i));
        idle = idle.saturating_add(i);
    }
    (user, sys, idle)
}

pub fn get_tasks(out: &mut [TaskInfo]) -> usize {
    unsafe {
        let _g = SCHED_LOCK.lock();
        let mut n = 0;
        for t in TASKS.iter() {
            if t.used == 0 || n >= out.len() {
                continue;
            }
            out[n] = TaskInfo {
                pid: t.id,
                ppid: t.parent,
                state: t.state,
                priority: t.priority,
                cpu_ticks: t.cpu_ticks,
                user: t.user != 0,
                exit_code: t.exit_code,
                name: t.name,
            };
            n += 1;
        }
        n
    }
}

#[derive(Clone, Copy)]
pub struct TaskInfo {
    pub pid: u32,
    pub ppid: u32,
    pub state: u8,
    pub priority: u8,
    pub cpu_ticks: u64,
    pub user: bool,
    pub exit_code: i32,
    pub name: [u8; 32],
}

/// One live task's kernel-stack accounting for the shell `stack` command.
#[derive(Clone, Copy)]
pub struct KstackInfo {
    pub pid: u32,
    pub slot: u16,
    pub state: u8,
    pub used: u32,
    pub name: [u8; 32],
}

impl KstackInfo {
    pub const fn empty() -> Self {
        Self {
            pid: 0,
            slot: 0,
            state: TASK_UNUSED,
            used: 0,
            name: [0; 32],
        }
    }
}

/// Snapshot live tasks and their recorded kernel-stack high-water marks.  The
/// values are the maximum seen since the slot was last painted; the caller may
/// refresh the current task first with `kstack::record_current`.
pub fn kstack_rows(out: &mut [KstackInfo]) -> usize {
    unsafe {
        let _g = SCHED_LOCK.lock();
        let me = current();
        let mut n = 0;
        for t in TASKS.iter() {
            if t.used == 0 || n >= out.len() {
                continue;
            }
            let slot = t.kstack_slot;
            let used = if (slot as usize) < MAX_TASKS {
                let ptr = t as *const Task as *mut Task;
                // A task that is not running on any CPU has a stable saved
                // stack.  Scan it now so `stack` also reports sleeping kernel
                // tasks (netd, workers), not just the shell and dead tasks.
                // The current task was already rescanned by the caller.
                if ptr != me && t.on_cpu < 0 && t.state != TASK_UNUSED {
                    let u = crate::kstack::scan_slot(slot as usize);
                    crate::kstack::record_used(slot as usize, u);
                    u
                } else {
                    crate::kstack::slot_high_water(slot as usize)
                }
            } else {
                0
            };
            out[n] = KstackInfo {
                pid: t.id,
                slot,
                state: t.state,
                used,
                name: t.name,
            };
            n += 1;
        }
        n
    }
}

pub fn state_name(s: u8) -> &'static str {
    match s {
        TASK_UNUSED => "unused",
        TASK_READY => "ready",
        TASK_RUNNING => "running",
        TASK_BLOCKED => "blocked",
        TASK_SLEEPING => "sleep",
        TASK_ZOMBIE => "zombie",
        TASK_STOPPED => "stopped",
        _ => "?",
    }
}

#[inline(always)]
unsafe fn fpu_save(state: &mut FpuState) {
    if cpu::xsave_enabled() {
        // XCR0 = x87|SSE|AVX; the area is 64-byte aligned by FpuState.
        asm!(
            "xsave [{}]",
            in(reg) state as *mut FpuState,
            in("eax") crate::cpu::xcr0_mask() as u32,
            in("edx") (crate::cpu::xcr0_mask() >> 32) as u32,
            options(nostack, preserves_flags)
        );
    } else {
        asm!("fxsave [{}]", in(reg) state as *mut FpuState, options(nostack, preserves_flags));
    }
}

#[inline(always)]
unsafe fn fpu_restore(state: &FpuState) {
    if cpu::xsave_enabled() {
        asm!(
            "xrstor [{}]",
            in(reg) state as *const FpuState,
            in("eax") crate::cpu::xcr0_mask() as u32,
            in("edx") (crate::cpu::xcr0_mask() >> 32) as u32,
            options(nostack, preserves_flags)
        );
    } else {
        asm!("fxrstor [{}]", in(reg) state as *const FpuState, options(nostack, preserves_flags));
    }
}

/// Architecturally initial x87 + SSE + AVX state.  FXSAVE ignores the XSAVE
/// header; XSAVE/XRSTOR zeroes the upper YMM halves because XSTATE_BV bit 2
/// is clear.
#[inline(always)]
unsafe fn fpu_init() {
    fpu_restore(&FPU_INIT);
}

/// Pick the FPU state for `next`, and save `prev` only when it owns the live
/// registers.  A task that has never touched x87/SSE starts with CR0.TS=1;
/// its first FPU instruction takes #NM, which loads a fresh state.  CR0.TS is
/// per-CPU, so this also works when a task migrates between cores.
unsafe fn fpu_switch(prev: *mut Task, next: *mut Task) {
    if !FPU_LAZY.load(Ordering::Relaxed) {
        fpu_save(&mut (*prev).fpu);
        (*prev).fpu_live = 1;
        (*prev).fpu_active = 1;
        fpu_restore(&(*next).fpu);
        (*next).fpu_active = 1;
        cpu::clts();
        return;
    }
    if (*prev).fpu_active != 0 {
        fpu_save(&mut (*prev).fpu);
        (*prev).fpu_live = 1;
        (*prev).fpu_active = 0;
    }
    if (*next).fpu_live != 0 {
        // Known FPU user: restore eagerly so its next instruction cannot trap.
        fpu_restore(&(*next).fpu);
        (*next).fpu_active = 1;
        cpu::clts();
    } else {
        (*next).fpu_active = 0;
        cpu::stts();
    }
}

/// #NM (vector 7): TS was set because the incoming task was not known to use
/// x87/SSE.  Clear TS, load its saved state (or a fresh one), and let the
/// faulting instruction retry.  Kernel-mode #NM takes the same path so an
/// unexpected SSE instruction in the kernel cannot panic.
pub fn handle_nm() {
    unsafe {
        cpu::clts();
        let t = current();
        if t.is_null() {
            fpu_init();
            return;
        }
        if (*t).fpu_active == 0 {
            if (*t).fpu_live != 0 {
                fpu_restore(&(*t).fpu);
            } else {
                fpu_init();
            }
            (*t).fpu_active = 1;
        }
    }
}

/// Capture `t`'s live x87/SSE/AVX state into its task slot, if it owns the
/// live registers on this CPU.  Used by signal delivery to fill the
/// `_fpstate` area of a `rt_sigframe`; a task that has not touched the FPU
/// leaves its slot untouched, and the caller can then emit the
/// arquitecturally initial image instead.
pub unsafe fn save_live_fpu(t: *mut Task) {
    if t.is_null() || (*t).fpu_active == 0 {
        return;
    }
    fpu_save(&mut (*t).fpu);
    (*t).fpu_live = 1;
}

/// Copy the task's saved 512-byte legacy FXSAVE image into `out`.  Returns
/// false when the task has never used the FPU, so the caller can supply the
/// architectural initial state instead of a stale one.
pub unsafe fn fpu_image(t: *mut Task, out: &mut [u8; 512]) -> bool {
    if t.is_null() || (*t).fpu_live == 0 {
        return false;
    }
    let src = core::ptr::addr_of!((*t).fpu.0) as *const u8;
    for i in 0..512 {
        out[i] = *src.add(i);
    }
    true
}

/// A clone/fork/vfork child inherits the caller's x87/SSE state.  Capture
/// live registers first; the caller keeps using them after the syscall.
pub unsafe fn copy_fpu_state(dst: *mut Task, src: *mut Task) {
    if (*src).fpu_active != 0 {
        fpu_save(&mut (*src).fpu);
        (*src).fpu_live = 1;
    }
    (*dst).fpu = (*src).fpu;
    (*dst).fpu_live = (*src).fpu_live;
    (*dst).fpu_active = 0;
}
