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
