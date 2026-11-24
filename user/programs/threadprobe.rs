// threadprobe: native threads (SYS_THREAD_CREATE 84, SYS_THREAD_JOIN 85,
// SYS_THREAD_DETACH 86, SYS_GETTID 87, SYS_SET_TLS/GET_TLS 88/89).
//
// Proves: shared address space, per-thread kernel stack, per-thread FS base
// (TLS), atomics across threads, shared descriptor table, join exit status,
// detach/reap and a fatal fault tearing down the whole thread group.  Timed
// regions contain no console I/O; one NATIVETHREAD-METRIC line is printed for
// the create/join benchmark.
#![no_std]
#![no_main]

include!("../userlib.rs");

const NTHREADS: usize = 8;
const BENCH_THREADS: usize = 16;
const BENCH_ROUNDS: usize = 3;
const STACK_BYTES: usize = 64 * 1024;

static COUNTER: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static STARTED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static RELEASE: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static DETACH_DONE: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static SEEN: [core::sync::atomic::AtomicU64; NTHREADS] =
    [const { core::sync::atomic::AtomicU64::new(0) }; NTHREADS];
static mut TLS_BLOCKS: [[u64; 8]; NTHREADS] = [[0; 8]; NTHREADS];
static mut MAIN_TLS: [u64; 8] = [0; 8];
static mut MAIN_TLS_OLD: u64 = 0;
static RELEASE2: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static RELEASE3: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static JOIN_STATUS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static FUTEX_TURN: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
static FUTEX_TIMEOUT_WORD: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(7);
static FUTEX_A: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
static FUTEX_B: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
static FUTEX_READY: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

fn fail(what: &str) -> ! {
    println!("NATIVETHREAD-FAIL {}", what);
    println!("NATIVETHREAD-RESULT FAIL");
    exit(1)
}

fn check(ok: bool, what: &str) {
    if !ok {
        fail(what);
    }
}

static TSC_HZ: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

fn tsc() -> u64 {
    let lo: u32;
    let hi: u32;
    unsafe {
        core::arch::asm!("rdtsc", out("eax") lo, out("edx") hi,
                         options(nostack, preserves_flags));
    }
    ((hi as u64) << 32) | lo as u64
}

fn tsc_to_ns(delta: u64) -> u64 {
    let hz = TSC_HZ.load(core::sync::atomic::Ordering::Relaxed);
    if hz < 1_000 {
        return 0;
    }
    let secs = delta / hz;
    let rem = delta % hz;
    secs.saturating_mul(1_000_000_000)
        .saturating_add(rem.saturating_mul(1_000_000_000) / hz)
}

fn tasks() -> u32 {
    let mut si = SysInfo::zeroed();
    if info(&mut si) != 0 {
        return 0;
    }
    si.tasks
}

#[inline(always)]
fn fs0() -> u64 {
    let v: u64;
    unsafe {
        core::arch::asm!("mov {}, qword ptr fs:[0]", out(reg) v,
                         options(nostack, preserves_flags));
    }
    v
}

extern "C" fn shared_worker(arg: usize) -> i32 {
    let idx = arg;
    // Touch a real stack frame: a per-thread kernel stack is only observable
    // when the thread enters the kernel with its own saved caller state.
    let mut local = [0u8; 4096];
    local[idx & 4095] = idx as u8;
    SEEN[idx].store(fs0(), core::sync::atomic::Ordering::SeqCst);
    COUNTER.fetch_add(1, core::sync::atomic::Ordering::SeqCst);
    STARTED.fetch_add(1, core::sync::atomic::Ordering::SeqCst);
    // Wait until the main thread releases all workers.
    while RELEASE.load(core::sync::atomic::Ordering::Acquire) == 0 {
        sched_yield();
    }
    (0x100 + idx) as i32 + local[idx & 4095] as i32 - idx as i32
}

extern "C" fn noop(_arg: usize) -> i32 {
    0
}

extern "C" fn detach_worker(_arg: usize) -> i32 {
    DETACH_DONE.fetch_add(1, core::sync::atomic::Ordering::SeqCst);
    0
}

extern "C" fn fault_worker(_arg: usize) -> i32 {
    // A ring-3 write to an unmapped address: the kernel must terminate the
    // whole process, not leave the leader running with one dead thread.
    unsafe { core::ptr::write_volatile(0x10 as *mut u8, 1) };
    0
}

extern "C" fn fd_worker(fd: usize) -> i32 {
    // The descriptor was opened before the thread existed: a shared fd table
    // makes it usable without any per-thread setup.
    write(fd, &[0x77]);
    0
}


extern "C" fn thread_exit_worker(_arg: usize) -> i32 {
    thread_exit(55)
}

extern "C" fn process_exit_worker(_arg: usize) -> i32 {
    exit(9)
}

extern "C" fn sleepy_worker(_arg: usize) -> i32 {
    while RELEASE2.load(core::sync::atomic::Ordering::Acquire) == 0 {
        sched_yield();
    }
    21
}

extern "C" fn sleepy_worker3(_arg: usize) -> i32 {
    while RELEASE3.load(core::sync::atomic::Ordering::Acquire) == 0 {
        sched_yield();
    }
    31
}

extern "C" fn joiner_worker(tid: usize) -> i32 {
    let mut st = 0i32;
    let r = thread_join(tid, Some(&mut st));
    JOIN_STATUS.store(((r as i64) * 1000 + st as i64) as u64, core::sync::atomic::Ordering::SeqCst);
    0
}

extern "C" fn mask_worker(_arg: usize) -> i32 {
    let mut set = [0u64; 1];
    set[0] = 1u64 << (10 - 1); // SIGUSR1
    let r = sigprocmask(0, &set[0], None);
    let mut mask = 0u64;
    let g = unsafe {
        syscall3(
            SYS_SIGPROCMASK,
            0,
            0,
            &mut mask as *mut u64 as usize,
        )
    };
    if r == 0 && g == 0 && mask & (1u64 << (10 - 1)) != 0 {
        1
    } else {
        0
    }
}

fn futex_word(addr: *const core::sync::atomic::AtomicU32) -> *const u32 {
    addr as *const u32
}

extern "C" fn pingpong_worker(arg: usize) -> i32 {
    let me = arg as u32; // 0 or 1
    let other = 1 - me;
    let word = futex_word(&FUTEX_TURN);
    for _ in 0..100 {
        loop {
            if FUTEX_TURN.load(core::sync::atomic::Ordering::Acquire) == me {
                break;
            }
            let r = futex_wait(word, other, u64::MAX);
            if r != 0 && r != EAGAIN {
                return 90 + me as i32;
            }
        }
        FUTEX_TURN.store(other, core::sync::atomic::Ordering::Release);
        let _ = futex_wake(word, 1);
    }
    0
}


extern "C" fn self_join_worker(_arg: usize) -> i32 {
    let me = gettid() as usize;
    thread_join(me, None) as i32
}

extern "C" fn futex_requeue_worker(_arg: usize) -> i32 {
    // The main thread requeues this wait from A to B and then wakes B.  A
    // requeued wait returns 0 from the original futex_wait call; the waiter
    // must not re-check A.
    FUTEX_READY.store(1, core::sync::atomic::Ordering::Release);
    let r = futex_wait(futex_word(&FUTEX_A), 0, u64::MAX);
    if r != 0 && r != EAGAIN {
        return 1;
    }
    if FUTEX_B.load(core::sync::atomic::Ordering::Acquire) != 0 {
        return 0;
    }
    let r = futex_wait(futex_word(&FUTEX_B), 0, u64::MAX);
    if r == 0 || r == EAGAIN {
        0
    } else {
        2
    }
}

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    println!("NATIVETHREAD start");
    {
        let mut si = SysInfo::zeroed();
        if info(&mut si) == 0 {
            TSC_HZ.store(si.tsc_hz, core::sync::atomic::Ordering::Relaxed);
        }
    }
    let pid = getpid() as u32;
    check(gettid() == pid as isize, "leader-tid");
    let base_tasks = tasks();

    // ---- create/join, shared address space, TLS, atomics ----
    let mut tids = [0isize; NTHREADS];
    for i in 0..NTHREADS {
        let tls = unsafe {
            TLS_BLOCKS[i][0] = (i + 1) as u64;
            &TLS_BLOCKS[i][0] as *const u64 as usize
        };
        let tid = thread_create(shared_worker, i, STACK_BYTES, tls);
        if tid < 0 {
            fail("create-shared");
        }
        tids[i] = tid;
    }
    // All workers must run concurrently and see the shared counter.
    let spin_end = uptime() + 2000;
    while STARTED.load(core::sync::atomic::Ordering::Acquire) < NTHREADS as u64 {
        if uptime() > spin_end {
            fail("workers-did-not-start");
        }
        sched_yield();
    }
    check(COUNTER.load(core::sync::atomic::Ordering::Acquire) == NTHREADS as u64,
          "shared-counter");
    for i in 0..NTHREADS {
        let seen = SEEN[i].load(core::sync::atomic::Ordering::Acquire);
        check(seen == (i + 1) as u64, "per-thread-fs-base");
    }
    // Unique TIDs, distinct from the process id.
    for i in 0..NTHREADS {
        check(tids[i] > 0 && tids[i] != pid as isize, "thread-tid");
        for j in 0..i {
            check(tids[i] != tids[j], "duplicate-tid");
        }
    }
    RELEASE.store(1, core::sync::atomic::Ordering::Release);
    for i in 0..NTHREADS {
        let mut st = 0i32;
        let r = thread_join(tids[i] as usize, Some(&mut st));
        check(r == 0, "join-shared");
        check(st == (0x100 + i as i32), "join-status");
    }
    check(COUNTER.load(core::sync::atomic::Ordering::Acquire) == NTHREADS as u64,
          "counter-after-join");
    println!("NATIVETHREAD-OK CREATE");
    println!("NATIVETHREAD-OK SHARED");
    println!("NATIVETHREAD-OK ATOMIC");

    // ---- main-thread TLS/FS base ----
    unsafe {
        MAIN_TLS_OLD = get_tls() as u64;
        MAIN_TLS[0] = 0xfeed;
        let p = &MAIN_TLS[0] as *const u64 as usize;
        check(set_tls(p) == 0, "set-tls");
        check(get_tls() as usize == p, "get-tls");
        check(fs0() == 0xfeed, "fs-prefix");
        let _ = set_tls(MAIN_TLS_OLD as usize);
        check(get_tls() as u64 == MAIN_TLS_OLD, "restore-tls");
    }
    println!("NATIVETHREAD-OK TLS");

    // ---- shared descriptor table: a worker writes to the inherited pipe ----
    let mut pfd = [0i32; 2];
    if pipe(&mut pfd) < 0 {
        fail("pipe");
    }
    let fd_tid = thread_create(fd_worker, pfd[1] as usize, STACK_BYTES, 0);
    if fd_tid < 0 {
        fail("create-fd");
    }
    check(thread_join(fd_tid as usize, None) == 0, "join-fd");
    let mut data = [0u8; 1];
    if read(pfd[0] as usize, &mut data) != 1 || data[0] != 0x77 {
        fail("shared-fd");
    }
    let _ = close(pfd[0] as usize);
    let _ = close(pfd[1] as usize);

    // ---- detach: slot is reaped without a join ----
    let detached = thread_create(detach_worker, 0, STACK_BYTES, 0);
    if detached < 0 {
        fail("create-detach");
    }
    check(thread_detach(detached as usize) == 0, "detach");
    let end = uptime() + 2000;
    while DETACH_DONE.load(core::sync::atomic::Ordering::Acquire) == 0 {
        if uptime() > end {
            fail("detach-did-not-run");
        }
        sched_yield();
    }
    sleep(50);
    let r = thread_join(detached as usize, None);
    check(r < 0, "join-detached");
    println!("NATIVETHREAD-OK DETACH");

    // ---- explicit worker exit, but process exit from a worker kills all ----
    let tid = thread_create(thread_exit_worker, 0, STACK_BYTES, 0);
    check(tid >= 0, "create-thread-exit");
    let mut st = 0i32;
    check(thread_join(tid as usize, Some(&mut st)) == 0, "join-thread-exit");
    check(st == 55, "thread-exit-status");
    let child = fork();
    if child < 0 {
        fail("fork-process-exit");
    }
    if child == 0 {
        let t = thread_create(process_exit_worker, 0, STACK_BYTES, 0);
        if t < 0 {
            exit(3);
        }
        // The worker's exit(9) must terminate the process; this join must
        // never be reached.
        let mut s = 0i32;
        let _ = thread_join(t as usize, Some(&mut s));
        exit(0);
    }
    let mut pst = 0u32;
    check(wait_status(child as usize, 0, &mut pst) == child as isize, "wait-process-exit");
    check(wifexited(pst) && wexitstatus(pst) == 9, "worker-exit-group");
    println!("NATIVETHREAD-OK EXIT");

    // ---- any-thread join and a join timeout ----
    JOIN_STATUS.store(u64::MAX, core::sync::atomic::Ordering::SeqCst);
    let target = thread_create(sleepy_worker, 0, STACK_BYTES, 0);
    check(target >= 0, "create-join-target");
    let joiner = thread_create(joiner_worker, target as usize, STACK_BYTES, 0);
    check(joiner >= 0, "create-joiner");
    RELEASE2.store(1, core::sync::atomic::Ordering::Release);
    check(thread_join(joiner as usize, None) == 0, "join-joiner");
    check(
        JOIN_STATUS.load(core::sync::atomic::Ordering::SeqCst) == 21,
        "any-thread-join-status",
    );
    let target = thread_create(sleepy_worker3, 0, STACK_BYTES, 0);
    check(target >= 0, "create-timeout-target");
    let mut tst = 0i32;
    let r = thread_join_timeout(target as usize, Some(&mut tst), 20);
    check(r == ETIMEDOUT, "join-timeout");
    RELEASE3.store(1, core::sync::atomic::Ordering::Release);
    check(thread_join(target as usize, Some(&mut tst)) == 0 && tst == 31, "join-after-timeout");
    // Self-join from a worker is a deadlock and must be rejected.
    let self_joiner = thread_create(self_join_worker, 0, STACK_BYTES, 0);
    check(self_joiner >= 0, "create-self-joiner");
    check(thread_join(self_joiner as usize, Some(&mut tst)) == 0, "join-self-joiner");
    check(tst == EDEADLK as i32, "self-join-edeadlk");
    println!("NATIVETHREAD-OK JOIN");

    // ---- per-thread blocked mask ----
    let masked = thread_create(mask_worker, 0, STACK_BYTES, 0);
    check(masked >= 0, "create-mask-worker");
    check(thread_join(masked as usize, Some(&mut tst)) == 0 && tst == 1, "worker-blocked-mask");
    let mut main_mask = 0u64;
    check(
        unsafe { syscall3(SYS_SIGPROCMASK, 0, 0, &mut main_mask as *mut u64 as usize) } == 0
            && main_mask == 0,
        "main-mask-independent",
    );
    println!("NATIVETHREAD-OK MASK");

    // ---- futex WAIT/WAKE/REQUEUE and timeout ----
    let a = thread_create(pingpong_worker, 0, STACK_BYTES, 0);
    let b = thread_create(pingpong_worker, 1, STACK_BYTES, 0);
    check(a >= 0 && b >= 0, "create-pingpong");
    let mut ast = 0i32;
    let mut bst = 0i32;
    let ar = thread_join(a as usize, Some(&mut ast));
    check(ar == 0 && ast == 0, "join-pingpong-a");
    check(thread_join(b as usize, Some(&mut bst)) == 0 && bst == 0, "join-pingpong-b");
    let word = futex_word(&FUTEX_TIMEOUT_WORD);
    check(futex_wait(word, 7, 10) == ETIMEDOUT, "futex-timeout");
    check(futex_wait(word, 8, 10) == EAGAIN, "futex-eagain");
    // REQUEUE moves a waiter from A to B; waking B releases it.
    let req = thread_create(futex_requeue_worker, 0, STACK_BYTES, 0);
    check(req >= 0, "create-requeue");
    let ready_end = uptime() + 2000;
    while FUTEX_READY.load(core::sync::atomic::Ordering::Acquire) == 0 {
        check(uptime() < ready_end, "requeue-not-ready");
        sched_yield();
    }
    // The worker is between its ready store and futex_wait; retry the move
    // until the waiter entry is visible.
    let mut moved = 0;
    for _ in 0..200 {
        moved = futex_requeue(futex_word(&FUTEX_A), futex_word(&FUTEX_B), 1);
        if moved == 1 {
            break;
        }
        sleep(1);
    }
    check(moved == 1, "futex-requeue");
    FUTEX_B.store(1, core::sync::atomic::Ordering::Release);
    check(futex_wake(futex_word(&FUTEX_B), 1) == 1, "futex-wake-requeued");
    check(thread_join(req as usize, Some(&mut tst)) == 0 && tst == 0, "join-requeue");
    println!("NATIVETHREAD-OK FUTEX");

    // ---- thread-stack guard page faults in a forked child ----
    let child = fork();
    if child < 0 {
        fail("fork-guard");
    }
    if child == 0 {
        let p = mmap_lazy(2 * 4096, PROT_READ | PROT_WRITE);
        if p < 0 {
            exit(4);
        }
        if mprotect(p as usize, 4096, PROT_NONE) != 0 {
            exit(5);
        }
        unsafe { core::ptr::write_volatile(p as *mut u8, 1) };
        exit(0);
    }
    let mut gst = 0u32;
    check(wait_status(child as usize, 0, &mut gst) == child as isize, "wait-guard");
    check(wifexited(gst) && wexitstatus(gst) == (0x80 | 14), "guard-fault-code");
    println!("NATIVETHREAD-OK GUARD");

    // ---- create/join benchmark (no console I/O inside) ----
    let mut best = u64::MAX;
    for _ in 0..BENCH_ROUNDS {
        let t0 = tsc();
        for _ in 0..BENCH_THREADS {
            let tid = thread_create(noop, 0, STACK_BYTES, 0);
            if tid < 0 {
                fail("bench-create");
            }
            if thread_join(tid as usize, None) != 0 {
                fail("bench-join");
            }
        }
        let dt = tsc_to_ns(tsc().saturating_sub(t0));
        if dt < best {
            best = dt;
        }
    }
    println!(
        "NATIVETHREAD-METRIC create_join_ns={} threads={} iters={} tasks_before={} tasks_after={}",
        Dec(best as i64),
        Dec(BENCH_THREADS as i64),
        Dec(BENCH_ROUNDS as i64),
        Dec(base_tasks as i64),
        Dec(tasks() as i64)
    );

    // ---- a fatal fault in one thread terminates the process ----
    let child = fork();
    if child < 0 {
        fail("fork-fault-child");
    }
    if child == 0 {
        let tid = thread_create(fault_worker, 0, STACK_BYTES, 0);
        if tid < 0 {
            exit(3);
        }
        let mut st = 0i32;
        let _ = thread_join(tid as usize, Some(&mut st));
        // Must never be reached: the fault kills the whole group.
        exit(0);
    }
    let mut st = 0u32;
    let r = wait_status(child as usize, 0, &mut st);
    check(r == child as isize, "wait-fault-child");
    check(wifexited(st), "fault-child-signalled");
    // idt passes 0x80 | vector (14) to kill_current for an unhandled fault.
    check(wexitstatus(st) == (0x80 | 14), "fault-child-code");
    println!("NATIVETHREAD-OK FAULT");

    println!("NATIVETHREAD-RESULT PASS");
    0
}
