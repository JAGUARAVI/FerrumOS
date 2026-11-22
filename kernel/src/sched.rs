//! Preemptive scheduler: bitmap-indexed priority queues, O(1) selection,
//! per-task kernel stacks with guard pages, FPU context switches.

use crate::cpu;
use crate::gdt;
use crate::idt::TrapFrame;
use crate::pmm;
use crate::vmm;
use core::arch::asm;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

pub const MAX_TASKS: usize = 128;

// The descriptor table lives in its own file but is declared here so the
// scheduler owns the task-side lifecycle helpers (`task_fdtable`,
// `share_fd_table`, `inherit_fd_table`, `close_task_fds`).
#[path = "fdtable.rs"]
pub mod fdtable;

/// Linux x86_64 IA32_FS_BASE.
const MSR_FS_BASE: u32 = 0xC000_0100;

/// Next Linux TID handed to a `clone` sibling.  Starts above MAX_TASKS so a
/// freshly allocated TID can never collide with a task slot reused as a pid.
static NEXT_TID: AtomicU32 = AtomicU32::new(1024);

/// Monotonic generation for Linux thread groups.  Assigned when a task slot
/// is initialised as a new group; clone siblings inherit the leader's value.
static NEXT_GROUP_GEN: AtomicU32 = AtomicU32::new(1);

/// Set when a CLONE_THREAD sibling becomes a zombie; drained by `schedule`.
static DEAD_THREADS: AtomicBool = AtomicBool::new(false);
pub const PRIO_LEVELS: usize = 32;

pub const TASK_UNUSED: u8 = 0;
pub const TASK_READY: u8 = 1;
pub const TASK_RUNNING: u8 = 2;
pub const TASK_BLOCKED: u8 = 3;
pub const TASK_SLEEPING: u8 = 4;
pub const TASK_ZOMBIE: u8 = 5;

pub const WAIT_NONE: u8 = 0;
pub const WAIT_INPUT: u8 = 1;

#[repr(align(16))]
#[derive(Clone, Copy)]
pub struct FpuState(pub [u8; 512]);

impl FpuState {
    pub const fn new() -> Self {
        let mut s = [0u8; 512];
        s[0] = 0x7f;
        s[1] = 0x03; // FCW
        s[24] = 0x80;
        s[25] = 0x1f; // MXCSR
        FpuState(s)
    }
}

#[repr(C, align(16))]
pub struct Task {
    pub state: u8,
    pub user: u8,
    pub wait_kind: u8,
    pub priority: u8,
    pub id: u32,
    pub parent: u32,
    pub kill: u8,
    pub used: u8,
    pub ticks_left: u32,
    pub quantum: u32,
    pub cpu_ticks: u64,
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
    pub exit_code: i32,
    pub fb_mapped: bool,
    pub _pad3: [u8; 3],
    pub mmap_next: u64,
    pub entry_fn: u64,
    /// 0 = native FerrumOS ABI, 1 = Linux x86_64 ABI.
    pub abi: u8,
    /// Linux thread-group id (`getpid`); equals `id` for a group leader.
    pub tgid: u32,
    /// Linux thread id (`gettid`); unique for the lifetime of the boot.
    pub tid: u32,
    /// Saved IA32_FS_BASE, restored on every context switch.
    pub fs_base: u64,
    /// Linux clear_child_tid address (0 = none).
    pub clear_tid: u64,
    /// 1 for a CLONE_THREAD sibling: it borrows the leader's fd table and is
    /// reaped automatically once it is a zombie.
    pub thread: u8,
    /// 1 while this task holds a reference on its Linux address space.
    pub mm_held: u8,
    /// Generation of the Linux thread group.  A task slot can be reused after
    /// a leader is reaped; comparing this value prevents a stale sibling from
    /// addressing the replacement group.
    pub group_gen: u32,
    /// Linux process group id (0 for kernel/native tasks).
    pub pgid: u32,
    /// Linux termination signal, 0 when the task exited normally.
    pub exit_sig: u8,
    /// Set when a CLONE_VFORK child has exec'd (the parent may resume).
    pub vfork_done: u8,
    pub _pad5: [u8; 2],
    /// Heap pointer to the Linux signal state (linux::SigState), 0 none.
    pub sig_state: u64,
    pub name: [u8; 32],
    pub next: *mut Task,
    /// Shared, refcounted descriptor table; null until the first fd operation.
    pub fdtable: *mut fdtable::FdTable,
    pub fpu: FpuState,
}

impl Task {
    pub const fn new() -> Self {
        Task {
            state: TASK_UNUSED,
            user: 0,
            wait_kind: WAIT_NONE,
            priority: 20,
            id: 0,
            parent: 0,
            kill: 0,
            used: 0,
            ticks_left: 0,
            quantum: 10,
            cpu_ticks: 0,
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
            exit_code: 0,
            fb_mapped: false,
            _pad3: [0; 3],
            mmap_next: crate::user::USER_MMAP_BASE,
            entry_fn: 0,
            abi: 0,
            tgid: 0,
            tid: 0,
            fs_base: 0,
            clear_tid: 0,
            thread: 0,
            mm_held: 0,
            group_gen: 0,
            pgid: 0,
            exit_sig: 0,
            vfork_done: 0,
            _pad5: [0; 2],
            sig_state: 0,
            name: [0; 32],
            next: ptr::null_mut(),
            fdtable: ptr::null_mut(),
            fpu: FpuState::new(),
        }
    }
}

static mut TASKS: [Task; MAX_TASKS] = [const { Task::new() }; MAX_TASKS];
static mut KSTACK_USED: [bool; MAX_TASKS] = [false; MAX_TASKS];
static mut CURRENT: *mut Task = ptr::null_mut();
static mut IDLE: *mut Task = ptr::null_mut();
static mut QUEUE_HEAD: [*mut Task; PRIO_LEVELS] = [ptr::null_mut(); PRIO_LEVELS];
static mut QUEUE_TAIL: [*mut Task; PRIO_LEVELS] = [ptr::null_mut(); PRIO_LEVELS];
static READY_BITMAP: AtomicU32 = AtomicU32::new(0);
static mut SCHED_READY: bool = false;
static NEED_RESCHED: AtomicBool = AtomicBool::new(false);
static GUI_ACTIVE: AtomicBool = AtomicBool::new(false);

extern "C" {
    fn switch_context(prev_rsp: *mut u64, next_rsp: u64);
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
    iretq
.size task_start_user_regs, . - task_start_user_regs
"#
);

pub fn ready() -> bool {
    unsafe { SCHED_READY }
}

pub fn set_gui(active: bool) {
    GUI_ACTIVE.store(active, Ordering::Relaxed);
}

pub fn gui_active() -> bool {
    GUI_ACTIVE.load(Ordering::Relaxed)
}

pub unsafe fn task_mut(pid: u32) -> Option<*mut Task> {
    if pid as usize >= MAX_TASKS || TASKS[pid as usize].used == 0 {
        None
    } else {
        Some(&mut TASKS[pid as usize] as *mut Task)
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
/// `parent` is the caller's pid: only the process that created the child may
/// wait for it.  Threads are not waitable (their group leader is).
pub fn wait_pid(pid: u32, parent: u32) -> i64 {
    loop {
        unsafe {
            if pid as usize >= MAX_TASKS || TASKS[pid as usize].used == 0 {
                return -3;
            }
            let t = &TASKS[pid as usize];
            if t.parent != parent || t.thread != 0 {
                return -3;
            }
        }
        match state_of(pid) {
            None => return -3,
            Some(TASK_ZOMBIE) => {
                return exit_code_of(pid).unwrap_or(0) as i64;
            }
            Some(_) => sleep_ms(5),
        }
    }
}

pub unsafe fn current() -> *mut Task {
    CURRENT
}

pub unsafe fn current_task() -> &'static mut Task {
    &mut *CURRENT
}

pub fn current_pid() -> u32 {
    unsafe {
        if CURRENT.is_null() {
            0
        } else {
            (*CURRENT).id
        }
    }
}

pub fn current_is_user() -> bool {
    unsafe {
        if CURRENT.is_null() {
            false
        } else {
            (*CURRENT).user != 0
        }
    }
}

unsafe fn enqueue(t: *mut Task) {
    if t.is_null() {
        return;
    }
    let p = ((*t).priority as usize) & (PRIO_LEVELS - 1);
    if QUEUE_HEAD[p] == t || QUEUE_TAIL[p] == t {
        return; // already queued
    }
    (*t).next = ptr::null_mut();
    if QUEUE_TAIL[p].is_null() {
        QUEUE_HEAD[p] = t;
    } else {
        (*QUEUE_TAIL[p]).next = t;
    }
    QUEUE_TAIL[p] = t;
    READY_BITMAP.fetch_or(1u32 << p, Ordering::Relaxed);
}

unsafe fn dequeue() -> *mut Task {
    let bitmap = READY_BITMAP.load(Ordering::Relaxed);
    if bitmap == 0 {
        return ptr::null_mut();
    }
    let p = bitmap.trailing_zeros() as usize;
    let t = QUEUE_HEAD[p];
    if t.is_null() {
        READY_BITMAP.fetch_and(!(1u32 << p), Ordering::Relaxed);
        return ptr::null_mut();
    }
    QUEUE_HEAD[p] = (*t).next;
    if QUEUE_HEAD[p].is_null() {
        QUEUE_TAIL[p] = ptr::null_mut();
        READY_BITMAP.fetch_and(!(1u32 << p), Ordering::Relaxed);
    }
    (*t).next = ptr::null_mut();
    t
}

unsafe fn remove_from_queues(t: *mut Task) {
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
                if QUEUE_HEAD[p].is_null() {
                    READY_BITMAP.fetch_and(!(1u32 << p), Ordering::Relaxed);
                }
                return;
            }
            prev = cur;
            cur = (*cur).next;
        }
    }
}

unsafe fn pick_next() -> *mut Task {
    while READY_BITMAP.load(Ordering::Relaxed) != 0 {
        let t = dequeue();
        if t.is_null() {
            break;
        }
        if (*t).state == TASK_READY {
            return t;
        }
    }
    IDLE
}

pub fn ready_count() -> usize {
    unsafe {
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

pub unsafe fn schedule() {
    let flags = cpu::save_and_disable();
    let prev = CURRENT;
    if prev.is_null() || !SCHED_READY {
        cpu::restore_flags(flags);
        return;
    }
    // CLONE_THREAD siblings are not waitable and their slot/kernel stack must
    // not leak.  Reap them from a different task's context, never while the
    // outgoing address space is still installed in CR3.
    if DEAD_THREADS.swap(false, Ordering::Relaxed) {
        reap_dead_threads();
    }
    if (*prev).state == TASK_RUNNING {
        (*prev).state = TASK_READY;
        enqueue(prev);
    }
    let next = pick_next();
    if next.is_null() {
        cpu::restore_flags(flags);
        return;
    }
    if next == prev {
        (*prev).state = TASK_RUNNING;
        cpu::restore_flags(flags);
        return;
    }
    (*next).state = TASK_RUNNING;
    CURRENT = next;
    gdt::set_kernel_stack((*next).kernel_stack_top);
    if (*next).pml4 != 0 && (*next).pml4 != cpu::read_cr3() {
        // The kernel identity map uses global pages.  A plain CR3 reload
        // keeps global TLB entries, which would let a stale supervisor
        // translation of the Linux low window (4..16 MiB) shadow the task's
        // private user mappings.  Toggle PGE to invalidate globals too.
        let cr4 = cpu::read_cr4();
        cpu::write_cr4(cr4 & !(1 << 7));
        cpu::write_cr3((*next).pml4);
        cpu::write_cr4(cr4);
    }
    // A Linux address space whose last reference vanished while it was still
    // installed in CR3 is freed only after the switch above.
    crate::linux::flush_pending_mm();
    // Each Linux thread has its own glibc TCB.  Kernel tasks carry 0.  The
    // kernel itself does not use FS, so restoring at switch time is enough.
    cpu::wrmsr(MSR_FS_BASE, (*next).fs_base);
    fpu_save(&mut (*prev).fpu);
    fpu_restore(&(*next).fpu);
    let prev_rsp = &mut (*prev).rsp as *mut u64;
    switch_context(prev_rsp, (*next).rsp);
    // Resumed: CURRENT was set by the scheduler that picked us.
    cpu::restore_flags(flags);
}

pub fn yield_now() {
    unsafe {
        let flags = cpu::save_and_disable();
        schedule();
        cpu::restore_flags(flags);
    }
}

pub fn preempt_point() {
    if NEED_RESCHED.swap(false, Ordering::Relaxed) && ready() {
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
            let t = CURRENT;
            (*t).wait_kind = WAIT_INPUT;
            (*t).state = TASK_BLOCKED;
            schedule();
            (*t).wait_kind = WAIT_NONE;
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
            let t = CURRENT;
            (*t).wake_tick = target;
            (*t).state = TASK_SLEEPING;
            if (*t).priority > 1 {
                (*t).priority -= 1;
            }
            (*t).ticks_left = (*t).quantum;
            schedule();
        }
        cpu::restore_flags(flags);
    }
}

pub fn wake_input_waiters() {
    if !ready() {
        return;
    }
    unsafe {
        for t in TASKS.iter_mut() {
            if t.used != 0 && t.state == TASK_BLOCKED && t.wait_kind == WAIT_INPUT {
                t.state = TASK_READY;
                t.wait_kind = WAIT_NONE;
                enqueue(t as *mut Task);
            }
        }
    }
}

fn wake_sleepers() {
    let now = crate::pit::ticks();
    unsafe {
        for t in TASKS.iter_mut() {
            if t.used != 0 && t.state == TASK_SLEEPING && t.wake_tick <= now {
                t.state = TASK_READY;
                enqueue(t as *mut Task);
            }
        }
    }
}

pub fn on_tick(frame: &mut TrapFrame) {
    wake_sleepers();
    if !ready() {
        return;
    }
    unsafe {
        let t = CURRENT;
        if t.is_null() {
            return;
        }
        (*t).cpu_ticks += 1;
        if frame.is_user() {
            if (*t).ticks_left > 0 {
                (*t).ticks_left -= 1;
            }
            if (*t).ticks_left == 0 {
                (*t).ticks_left = (*t).quantum;
                NEED_RESCHED.store(true, Ordering::Relaxed);
            }
            if NEED_RESCHED.swap(false, Ordering::Relaxed) {
                schedule();
            }
        } else {
            NEED_RESCHED.store(true, Ordering::Relaxed);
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

unsafe fn alloc_kstack() -> Option<(usize, u64)> {
    for i in 0..MAX_TASKS {
        if !KSTACK_USED[i] {
            KSTACK_USED[i] = true;
            let top = vmm::map_kstack(i, &mut || pmm::alloc_zeroed_page())?;
            return Some((i, top));
        }
    }
    None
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
    (*t).id = slot as u32;
    (*t).tgid = slot as u32;
    (*t).tid = slot as u32;
    (*t).fs_base = 0;
    (*t).clear_tid = 0;
    (*t).thread = 0;
    (*t).mm_held = 0;
    (*t).group_gen = NEXT_GROUP_GEN.fetch_add(1, Ordering::Relaxed);
    (*t).pgid = slot as u32;
    (*t).exit_sig = 0;
    (*t).vfork_done = 0;
    (*t).sig_state = 0;
    (*t).parent = parent;
    (*t).kill = 0;
    (*t).used = 1;
    (*t).ticks_left = quantum;
    (*t).quantum = quantum;
    (*t).cpu_ticks = 0;
    (*t).wake_tick = 0;
    (*t).rsp = 0;
    (*t).entry = 0;
    (*t).user_stack = 0;
    (*t).brk_start = 0;
    (*t).brk = 0;
    (*t).exit_code = 0;
    (*t).fb_mapped = false;
    (*t).mmap_next = crate::user::USER_MMAP_BASE;
    (*t).entry_fn = 0;
    (*t).abi = 0;
    (*t).next = ptr::null_mut();
    (*t).fdtable = ptr::null_mut();
    (*t).fpu = FpuState::new();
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

/// True while any CLONE_THREAD sibling of `tgid` still occupies a slot.  A
/// leader slot is kept until these are gone so `tgid` cannot be reused while
/// a stale sibling still refers to it.
unsafe fn group_has_threads(tgid: u32) -> bool {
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
        if CURRENT.is_null() {
            0
        } else {
            (*CURRENT).tgid
        }
    }
}

pub fn current_tid() -> u32 {
    unsafe {
        if CURRENT.is_null() {
            0
        } else {
            (*CURRENT).tid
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
    if (*t).state == TASK_ZOMBIE
        || (*t).state == TASK_RUNNING
        || (*t).state == TASK_READY
        || t == CURRENT
    {
        return false;
    }
    (*t).wake_tick = 0;
    (*t).state = TASK_READY;
    enqueue(t);
    true
}

pub unsafe fn create_kernel(name: &str, entry: extern "C" fn() -> !, priority: u8, quantum: u32) -> Option<u32> {
    let slot = alloc_slot()?;
    let (kslot, top) = alloc_kstack()?;
    let t = init_task(slot, name, priority, quantum, 0, false);
    (*t).kstack_slot = kslot as u16;
    (*t).kernel_stack_top = top;
    (*t).pml4 = vmm::kernel_pml4_phys();
    (*t).entry_fn = entry as u64;

    // Saved switch context: six callee-saved registers then return address.
    let sp = top - 7 * 8;
    for i in 0..6 {
        *((sp + i * 8) as *mut u64) = 0;
    }
    *((sp + 6 * 8) as *mut u64) = task_start_kernel as *const () as u64;
    (*t).rsp = sp;
    (*t).state = TASK_READY;
    enqueue(t);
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
    let slot = alloc_slot()?;
    let (kslot, top) = alloc_kstack()?;
    let t = init_task(slot, name, priority, quantum, parent, true);
    (*t).kstack_slot = kslot as u16;
    (*t).kernel_stack_top = top;
    (*t).pml4 = pml4;
    (*t).entry = entry;
    (*t).user_stack = user_rsp;
    (*t).brk_start = brk;
    (*t).brk = brk;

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
    enqueue(t);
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
    let slot = alloc_slot()?;
    let (kslot, top) = alloc_kstack()?;
    let t = init_task(slot, name, priority, quantum, parent, true);
    (*t).kstack_slot = kslot as u16;
    (*t).kernel_stack_top = top;
    (*t).pml4 = pml4;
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
    enqueue(t);
    Some(slot as u32)
}

pub unsafe fn init() {
    for i in 0..MAX_TASKS {
        TASKS[i].used = 0;
        TASKS[i].state = TASK_UNUSED;
        TASKS[i].next = ptr::null_mut();
        KSTACK_USED[i] = false;
    }
    for i in 0..PRIO_LEVELS {
        QUEUE_HEAD[i] = ptr::null_mut();
        QUEUE_TAIL[i] = ptr::null_mut();
    }
    READY_BITMAP.store(0, Ordering::Relaxed);
    CURRENT = ptr::null_mut();
    IDLE = ptr::null_mut();
    SCHED_READY = false;

    let idle = create_kernel("idle", idle_entry, 31, 1000).expect("idle task");
    IDLE = &mut TASKS[idle as usize] as *mut Task;
    // create_kernel enqueued the idle task; it is about to become CURRENT, so
    // it must not also sit in the ready queue.
    remove_from_queues(IDLE);
    (*IDLE).state = TASK_RUNNING;
    CURRENT = IDLE;
    gdt::set_kernel_stack((*IDLE).kernel_stack_top);
    let _ = create_kernel("ksh", crate::shell::run, 5, 10).expect("shell task");
    SCHED_READY = true;
    let _ = (ready_count(), (*IDLE).id);
}

pub fn start() -> ! {
    unsafe {
        cpu::sti();
        schedule();
    }
    idle_loop()
}

extern "C" fn idle_entry() -> ! {
    idle_loop()
}

fn idle_loop() -> ! {
    loop {
        unsafe {
            let flags = cpu::save_and_disable();
            if READY_BITMAP.load(Ordering::Relaxed) != 0 {
                schedule();
            }
            cpu::restore_flags(flags | (1 << 9));
            cpu::halt();
        }
    }
}

#[no_mangle]
pub extern "C" fn kthread_bootstrap() -> ! {
    unsafe {
        let t = CURRENT;
        let f: extern "C" fn() -> ! = core::mem::transmute((*t).entry_fn);
        f();
    }
    unsafe { task_exit(0) }
}

pub unsafe fn task_exit(code: i32) -> ! {
    let t = CURRENT;
    // Every task owns one descriptor-table reference.  A CLONE_FILES sibling
    // only drops its reference; the table and its open files survive until the
    // last thread of the group exits (or is reaped after kill_group).
    close_task_fds(t);
    if (*t).thread != 0 {
        DEAD_THREADS.store(true, Ordering::Relaxed);
    }
    (*t).state = TASK_ZOMBIE;
    (*t).exit_code = code;
    (*t).wait_kind = WAIT_NONE;
    (*t).vfork_done = 1;
    if (*t).thread == 0 {
        let parent = (*t).parent;
        wake_parent(parent);
    }
    schedule();
    loop {
        cpu::halt();
    }
}

/// Terminate every other thread in a Linux thread group (exit_group).
/// The victims are not waitable, so `schedule` reaps their slots later.
pub unsafe fn kill_group(tgid: u32, gen: u32, code: i32) -> usize {
    let mut n = 0;
    for i in 0..MAX_TASKS {
        let t = &mut TASKS[i] as *mut Task;
        if (*t).used == 0 || t == CURRENT || (*t).state == TASK_ZOMBIE {
            continue;
        }
        if (*t).tgid != tgid
            || (*t).group_gen != gen
            || (*t).abi != crate::linux::ABI_LINUX
        {
            continue;
        }
        remove_from_queues(t);
        // Each thread owns one table reference; drop it now.  task_exit will
        // drop the caller's reference for the leader.
        if t != CURRENT {
            close_task_fds(t);
        }
        (*t).state = TASK_ZOMBIE;
        (*t).exit_code = code;
        (*t).wait_kind = WAIT_NONE;
        (*t).vfork_done = 1;
        crate::linux::futex_forget_task((*t).id);
        DEAD_THREADS.store(true, Ordering::Relaxed);
        n += 1;
    }
    n
}

/// Free CLONE_THREAD zombies whose address space is not the one currently in
/// CR3.  Runs from `schedule` on the next task's context.
unsafe fn reap_dead_threads() {
    let cr3 = cpu::read_cr3();
    let mut pending = false;
    for i in 0..MAX_TASKS {
        let t = &mut TASKS[i] as *mut Task;
        if (*t).used == 0
            || (*t).thread == 0
            || (*t).state != TASK_ZOMBIE
            || t == CURRENT
        {
            continue;
        }
        if (*t).pml4 == cr3 {
            pending = true;
            continue;
        }
        let tgid = (*t).tgid;
        reap(i as u32);
        // Once the last sibling is gone the held-back leader can be released.
        if (tgid as usize) < MAX_TASKS {
            let l = &mut TASKS[tgid as usize] as *mut Task;
            if (*l).used != 0
                && (*l).state == TASK_ZOMBIE
                && (*l).thread == 0
                && l != CURRENT
                && !group_has_threads(tgid)
            {
                finalize_reap(tgid);
            }
        }
    }
    if pending {
        DEAD_THREADS.store(true, Ordering::Relaxed);
    }
}

pub fn kill_current(code: i32) -> ! {
    unsafe {
        let t = CURRENT;
        (*t).state = TASK_ZOMBIE;
        (*t).exit_code = code;
        schedule();
        loop {
            cpu::halt();
        }
    }
}

pub fn kill(pid: u32, code: i32) -> bool {
    unsafe {
        if pid as usize >= MAX_TASKS {
            return false;
        }
        let t = &mut TASKS[pid as usize] as *mut Task;
        if (*t).used == 0
            || (*t).state == TASK_ZOMBIE
            || t == IDLE
            || t == CURRENT
            || (*t).id <= 1
        {
            return false;
        }
        remove_from_queues(t);
        (*t).state = TASK_ZOMBIE;
        (*t).exit_code = code;
        (*t).exit_sig = 0;
        (*t).vfork_done = 1;
        let parent = (*t).parent;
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
        if (*t).used == 0 || (*t).state != TASK_ZOMBIE || t == CURRENT {
            return false;
        }
        // A Linux group leader is not released while a CLONE_THREAD sibling
        // still occupies a slot: that would let tgid (a slot index) be reused
        // under a live sibling.  `reap_dead_threads` finalises it later.
        if (*t).abi == crate::linux::ABI_LINUX
            && (*t).thread == 0
            && (*t).tgid == (*t).id
            && group_has_threads((*t).tgid)
        {
            return false;
        }
        finalize_reap(pid)
    }
}

unsafe fn finalize_reap(pid: u32) -> bool {
    {
        let t = &mut TASKS[pid as usize] as *mut Task;
        if (*t).used == 0 || (*t).state != TASK_ZOMBIE || t == CURRENT {
            return false;
        }
        remove_from_queues(t);
        crate::linux::futex_forget_task((*t).id);
        // `task_exit` already dropped the table reference; kill_group victims
        // reach reap with it still live, and this is the idempotent fallback.
        close_task_fds(t);
        if (*t).user != 0 && (*t).pml4 != 0 {
            if (*t).abi == crate::linux::ABI_LINUX {
                // Threads share one PML4; only the last reference frees it.
                if (*t).mm_held != 0 {
                    (*t).mm_held = 0;
                    crate::linux::address_space_release((*t).pml4);
                }
            } else {
                crate::user::destroy_address_space((*t).pml4);
            }
        }
        if (*t).kstack_slot as usize >= MAX_TASKS || !KSTACK_USED[(*t).kstack_slot as usize] {
            // nothing to free
        } else {
            vmm::unmap_kstack((*t).kstack_slot as usize, |pa| pmm::free_page(pa));
            KSTACK_USED[(*t).kstack_slot as usize] = false;
        }
        if (*t).sig_state != 0 {
            crate::linux::free_sig_state((*t).sig_state);
            (*t).sig_state = 0;
        }
        (*t).used = 0;
        (*t).state = TASK_UNUSED;
        (*t).pml4 = 0;
        (*t).rsp = 0;
        (*t).exit_sig = 0;
        (*t).pgid = 0;
        true
    }
}


/// Wake a task sleeping in wait4/futex and clear its timeout.
pub unsafe fn wake_sleeper(pid: u32) -> bool {
    let Some(t) = task_mut(pid) else { return false };
    if (*t).state != TASK_SLEEPING && (*t).state != TASK_BLOCKED {
        return false;
    }
    (*t).wake_tick = 0;
    (*t).state = TASK_READY;
    enqueue(t);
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
    if (*t).used == 0 || (*t).state == TASK_ZOMBIE || t == CURRENT {
        return false;
    }
    let tgid = (*t).tgid;
    for i in 0..MAX_TASKS {
        let c = &mut TASKS[i] as *mut Task;
        if (*c).used == 0 || c == CURRENT || (*c).tgid != tgid
            || (*c).abi != crate::linux::ABI_LINUX
        {
            continue;
        }
        remove_from_queues(c);
        close_task_fds(c);
        (*c).state = TASK_ZOMBIE;
        (*c).exit_code = 0;
        (*c).exit_sig = sig;
        (*c).wait_kind = WAIT_NONE;
        (*c).vfork_done = 1;
        crate::linux::futex_forget_task((*c).id);
        if (*c).thread != 0 {
            DEAD_THREADS.store(true, Ordering::Relaxed);
        }
    }
    let parent = (*t).parent;
    DEAD_THREADS.store(true, Ordering::Relaxed);
    wake_parent(parent);
    true
}

/// Kill every CLONE_THREAD sibling of `keep` (execve discards other threads).
pub unsafe fn kill_threads(tgid: u32, keep: u32) {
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
        remove_from_queues(t);
        close_task_fds(t);
        (*t).state = TASK_ZOMBIE;
        (*t).exit_sig = 0;
        (*t).wait_kind = WAIT_NONE;
        crate::linux::futex_forget_task((*t).id);
        DEAD_THREADS.store(true, Ordering::Relaxed);
    }
}

pub fn state_of(pid: u32) -> Option<u8> {
    unsafe {
        if pid as usize >= MAX_TASKS || TASKS[pid as usize].used == 0 {
            None
        } else {
            Some(TASKS[pid as usize].state)
        }
    }
}

pub fn exit_code_of(pid: u32) -> Option<i32> {
    unsafe {
        if pid as usize >= MAX_TASKS || TASKS[pid as usize].used == 0 {
            None
        } else {
            Some(TASKS[pid as usize].exit_code)
        }
    }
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

pub fn get_tasks(out: &mut [TaskInfo]) -> usize {
    unsafe {
        let flags = cpu::save_and_disable();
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
        cpu::restore_flags(flags);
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

pub fn state_name(s: u8) -> &'static str {
    match s {
        TASK_UNUSED => "unused",
        TASK_READY => "ready",
        TASK_RUNNING => "running",
        TASK_BLOCKED => "blocked",
        TASK_SLEEPING => "sleep",
        TASK_ZOMBIE => "zombie",
        _ => "?",
    }
}

#[inline(always)]
unsafe fn fpu_save(state: &mut FpuState) {
    asm!("fxsave [{}]", in(reg) state as *mut FpuState, options(nostack, preserves_flags));
}

#[inline(always)]
unsafe fn fpu_restore(state: &FpuState) {
    asm!("fxrstor [{}]", in(reg) state as *const FpuState, options(nostack, preserves_flags));
}
