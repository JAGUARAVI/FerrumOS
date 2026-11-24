// forkprobe: native `SYS_FORK` semantics, COW isolation, fd-table copy,
// wait/reap status, vDSO identity and fork/teardown cost.
//
// The probe prints one `NATIVEFORK-METRIC` line so tests/nativeabi/
// nativefork_test.py can compare it with the Linux fork probe on the same
// guest and the same workload.  No console I/O is inside a timed region.
#![no_std]
#![no_main]

include!("../userlib.rs");

const PAGE: usize = 4096;
const COW_BYTES: usize = 4 * 1024 * 1024;
const EAGER_BYTES: usize = 8 * 1024 * 1024;
const FORK_ITERS: usize = 6;
const TEARDOWN_ITERS: usize = 6;
static TSC_HZ: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static SIGUSR2_SEEN: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

extern "C" fn usr1_handler(_sig: usize) {}
extern "C" fn usr2_handler(_sig: usize) {
    SIGUSR2_SEEN.store(1, core::sync::atomic::Ordering::SeqCst);
}

fn fail(what: &str) -> ! {
    println!("NATIVEFORK-FAIL {}", what);
    println!("NATIVEFORK-RESULT FAIL");
    exit(1)
}

fn check(ok: bool, what: &str) {
    if !ok {
        fail(what);
    }
}

fn info_free() -> u64 {
    let mut si = SysInfo::zeroed();
    if info(&mut si) != 0 {
        return 0;
    }
    si.free_mem
}

fn tsc() -> u64 {
    let lo: u32;
    let hi: u32;
    unsafe {
        core::arch::asm!("rdtsc", out("eax") lo, out("edx") hi,
                         options(nostack, preserves_flags));
    }
    ((hi as u64) << 32) | lo as u64
}

/// Convert a TSC delta to nanoseconds without a 128-bit division.  A broken
/// calibration (hz < 1 kHz) yields 0; the gate treats 0 as a failed metric.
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

fn touch(base: *mut u8, len: usize, val: u8) {
    let mut off = 0;
    while off < len {
        unsafe { core::ptr::write_volatile(base.add(off), val) };
        off += PAGE;
    }
}

fn read_exact(fd: usize, out: &mut [u8]) -> bool {
    let mut done = 0;
    while done < out.len() {
        let n = read(fd, &mut out[done..]);
        if n <= 0 {
            return false;
        }
        done += n as usize;
    }
    true
}

fn wait_status_ok(pid: u32, want: u32) -> bool {
    let mut st = 0u32;
    let r = wait_status(pid as usize, 0, &mut st);
    r == pid as isize && wifexited(st) && wexitstatus(st) == want
}

/// Fork/exit/wait without a touched mapping: isolates the address-space
/// clone + task setup + teardown from the COW data pages.
fn bench_fork_empty() -> u64 {
    let t0 = tsc();
    let mut ok = true;
    for _ in 0..FORK_ITERS {
        let pid = fork();
        if pid == 0 {
            exit(0);
        }
        if pid < 0 || !wait_status_ok(pid as u32, 0) {
            ok = false;
            break;
        }
    }
    check(ok, "fork-empty-loop");
    tsc_to_ns(tsc().saturating_sub(t0))
}

/// Fork/COW/teardown timing over a touched private mapping.  Each child
/// writes every page (breaking COW), exits, and the parent waits/reaps.
fn bench_fork_cow() -> (u64, u64) {
    let p = mmap(COW_BYTES, PROT_READ | PROT_WRITE);
    if p < 0 {
        fail("mmap-cow");
    }
    let base = p as *mut u8;
    touch(base, COW_BYTES, 0x5a);

    let t0 = tsc();
    let mut ok = true;
    for _ in 0..FORK_ITERS {
        let pid = fork();
        if pid == 0 {
            touch(base, COW_BYTES, 0x3c);
            exit(0);
        }
        if pid < 0 {
            ok = false;
            break;
        }
        if !wait_status_ok(pid as u32, 0) {
            ok = false;
            break;
        }
    }
    let fork_cow = tsc_to_ns(tsc().saturating_sub(t0));
    check(ok, "fork-cow-loop");
    let _ = munmap(p as usize, COW_BYTES);

    // Teardown: the child allocates and touches a fresh private mapping, then
    // exits; the parent only waits.  This measures child mm teardown + reap.
    let t0 = tsc();
    for _ in 0..TEARDOWN_ITERS {
        let pid = fork();
        if pid == 0 {
            let q = mmap(EAGER_BYTES, PROT_READ | PROT_WRITE);
            if q < 0 {
                exit(2);
            }
            touch(q as *mut u8, EAGER_BYTES, 0x31);
            exit(0);
        }
        if pid < 0 {
            ok = false;
            break;
        }
        if !wait_status_ok(pid as u32, 0) {
            ok = false;
            break;
        }
    }
    let teardown = tsc_to_ns(tsc().saturating_sub(t0));
    check(ok, "teardown-loop");
    (fork_cow, teardown)
}


/// Worker used by the fork-from-thread test: forks, reports the child pid and
/// ppid through the inherited pipe, and returns 0.
extern "C" fn fork_worker(pipe_fd: usize) -> i32 {
    let pid = fork();
    if pid < 0 {
        return -1;
    }
    if pid == 0 {
        // Child: report the process it was forked from, then exit 7.
        let ppid = getppid() as u32;
        let me = getpid() as u32;
        let mut msg = [0u8; 8];
        msg[0..4].copy_from_slice(&me.to_le_bytes());
        msg[4..8].copy_from_slice(&ppid.to_le_bytes());
        let _ = write(pipe_fd, &msg);
        exit(7);
    }
    let mut msg = [0u8; 8];
    msg[0..4].copy_from_slice(&(pid as u32).to_le_bytes());
    msg[4..8].copy_from_slice(&(getpid() as u32).to_le_bytes());
    let _ = write(pipe_fd, &msg);
    0
}

/// Sibling thread that keeps the group alive while the worker forks.
extern "C" fn fork_keeper(read_fd: usize) -> i32 {
    let _ = read(read_fd, &mut [0u8; 1]);
    0
}

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    println!("NATIVEFORK start");
    {
        let mut si = SysInfo::zeroed();
        if info(&mut si) == 0 {
            TSC_HZ.store(si.tsc_hz, core::sync::atomic::Ordering::Relaxed);
        }
    }
    let parent = getpid() as u32;
    let parent_tid = gettid();
    check(parent > 0, "parent-pid");
    check(parent_tid == parent as isize, "parent-tid");

    // ---- return values, wait status, vDSO identity ----
    let mut dp = [0i32; 2];
    if pipe(&mut dp) < 0 {
        fail("pipe");
    }
    let pid = fork();
    if pid < 0 {
        fail("fork-basic");
    }
    if pid == 0 {
        // Child: report its pid/tid/ppid through the inherited fd, then 42.
        let me = getpid() as u32;
        let tid = gettid() as u32;
        let ppid = getppid() as u32;
        let mut msg = [0u8; 12];
        msg[0..4].copy_from_slice(&me.to_le_bytes());
        msg[4..8].copy_from_slice(&ppid.to_le_bytes());
        msg[8..12].copy_from_slice(&tid.to_le_bytes());
        if write(dp[1] as usize, &msg) != 12 {
            exit(3);
        }
        exit(42);
    }
    let mut msg = [0u8; 12];
    if !read_exact(dp[0] as usize, &mut msg) {
        fail("child-report");
    }
    let child_pid = u32::from_le_bytes([msg[0], msg[1], msg[2], msg[3]]);
    let child_ppid = u32::from_le_bytes([msg[4], msg[5], msg[6], msg[7]]);
    let child_tid = u32::from_le_bytes([msg[8], msg[9], msg[10], msg[11]]);
    check(child_pid == pid as u32, "child-vdso-pid");
    check(child_ppid == parent, "child-ppid");
    check(child_tid == child_pid, "child-tid");
    check(wait_status_ok(pid as u32, 42), "wait-status");
    let _ = close(dp[0] as usize);
    let _ = close(dp[1] as usize);
    println!("NATIVEFORK-OK FORK");


    // ---- fork inherits dispositions and the blocked mask, clears pending ----
    // Signal 12 is SIGUSR2.  The parent installs handlers, blocks SIGUSR2 and
    // queues one instance; the child must see the actions and mask but no
    // pending signal.
    const SIGUSR1: usize = 10;
    const SIGUSR2: usize = 12;
    let mut sigpipe = [0i32; 2];
    if pipe(&mut sigpipe) < 0 {
        fail("pipe-signal");
    }
    check(
        signal(SIGUSR1, usr1_handler as usize) == 0,
        "sigaction-usr1",
    );
    check(
        signal(SIGUSR2, usr2_handler as usize) == 0,
        "sigaction-usr2",
    );
    let mut block = [0u64; 1];
    block[0] = 1u64 << (SIGUSR2 - 1);
    check(sigprocmask(0, &block[0], None) == 0, "sigblock-usr2");
    check(kill_sig(parent as i32, SIGUSR2) == 0, "queue-usr2");
    let pid = fork();
    if pid < 0 {
        fail("fork-signal");
    }
    if pid == 0 {
        let mut old = SigAction::zeroed();
        let mut report = [0u8; 3];
        let r = sigaction_old(SIGUSR1, &SigAction::zeroed(), &mut old);
        report[0] = (r == 0 && old.handler == usr1_handler as u64) as u8;
        let mut mask = 0u64;
        let r = unsafe {
            syscall3(
                SYS_SIGPROCMASK,
                0,
                0,
                &mut mask as *mut u64 as usize,
            )
        };
        report[1] = (r == 0 && mask & (1u64 << (SIGUSR2 - 1)) != 0) as u8;
        // Unblock SIGUSR2: if the parent's pending instance had leaked into
        // the child, the handler would run during this sleep.
        check(sigprocmask(1, &block[0], None) == 0, "sigunblock-child");
        sleep(20);
        report[2] = (SIGUSR2_SEEN.load(core::sync::atomic::Ordering::SeqCst) == 0) as u8;
        let _ = write(sigpipe[1] as usize, &report);
        exit(0);
    }
    let mut report = [0u8; 3];
    if !read_exact(sigpipe[0] as usize, &mut report) {
        fail("signal-report");
    }
    check(report[0] == 1, "fork-inherit-disposition");
    check(report[1] == 1, "fork-inherit-blocked-mask");
    check(report[2] == 1, "fork-clears-pending");
    check(wait_status_ok(pid as u32, 0), "wait-signal");
    // Drain the parent's own queued SIGUSR2 now that the child is gone.
    check(sigprocmask(1, &block[0], None) == 0, "sigunblock-parent");
    sleep(10);
    let _ = close(sigpipe[0] as usize);
    let _ = close(sigpipe[1] as usize);
    println!("NATIVEFORK-OK SIGNAL");

    // ---- fork from a worker thread, with a sibling alive ----
    let mut thpipe = [0i32; 2];
    let mut release = [0i32; 2];
    if pipe(&mut thpipe) < 0 || pipe(&mut release) < 0 {
        fail("pipe-fork-thread");
    }
    let keeper = thread_create(fork_keeper, release[0] as usize, 64 * 1024, 0);
    if keeper < 0 {
        fail("create-keeper");
    }
    let worker = thread_create(fork_worker, thpipe[1] as usize, 64 * 1024, 0);
    if worker < 0 {
        fail("create-fork-worker");
    }
    let mut child_info = [0u8; 8];
    if !read_exact(thpipe[0] as usize, &mut child_info) {
        fail("fork-thread-report");
    }
    let child_pid = u32::from_le_bytes([child_info[0], child_info[1], child_info[2], child_info[3]]);
    let child_ppid = u32::from_le_bytes([child_info[4], child_info[5], child_info[6], child_info[7]]);
    check(child_ppid == parent, "fork-from-thread-ppid");
    check(wait_status_ok(child_pid, 7), "wait-fork-from-thread");
    let mut st = 0i32;
    check(thread_join(worker as usize, Some(&mut st)) == 0 && st == 0, "join-fork-worker");
    let _ = write(release[1] as usize, &[1u8]);
    check(thread_join(keeper as usize, None) == 0, "join-keeper");
    let _ = close(thpipe[0] as usize);
    let _ = close(thpipe[1] as usize);
    let _ = close(release[0] as usize);
    let _ = close(release[1] as usize);
    println!("NATIVEFORK-OK THREAD-FORK");

    // ---- COW isolation in both directions ----
    let cow = mmap(2 * PAGE, PROT_READ | PROT_WRITE);
    if cow < 0 {
        fail("mmap-cow2");
    }
    let c = cow as *mut u8;
    unsafe {
        core::ptr::write_volatile(c, 0x11);
        core::ptr::write_volatile(c.add(PAGE), 0x21);
    }
    let mut go = [0i32; 2];
    let mut seen = [0i32; 2];
    if pipe(&mut go) < 0 || pipe(&mut seen) < 0 {
        fail("pipe-cow");
    }
    let pid = fork();
    if pid < 0 {
        fail("fork-cow");
    }
    if pid == 0 {
        // Wait until the parent has written its copy.
        let _ = read(go[0] as usize, &mut [0u8; 1]);
        let first = unsafe { core::ptr::read_volatile(c) };
        let second = unsafe { core::ptr::read_volatile(c.add(PAGE)) };
        // Child writes its own copies.
        unsafe {
            core::ptr::write_volatile(c, 0x33);
            core::ptr::write_volatile(c.add(PAGE), 0x43);
        }
        let _ = write(seen[1] as usize, &[first, second]);
        exit(0);
    }
    // Parent writes both pages after fork; each write must take a private copy.
    unsafe {
        core::ptr::write_volatile(c, 0x22);
        core::ptr::write_volatile(c.add(PAGE), 0x32);
    }
    let _ = write(go[1] as usize, &[1u8]);
    let mut got = [0u8; 2];
    if !read_exact(seen[0] as usize, &mut got) {
        fail("cow-report");
    }
    check(got[0] == 0x11 && got[1] == 0x21, "cow-child-saw-parent-write");
    check(unsafe { core::ptr::read_volatile(c) } == 0x22, "cow-parent-page0");
    check(unsafe { core::ptr::read_volatile(c.add(PAGE)) } == 0x32, "cow-parent-page1");
    check(wait_status_ok(pid as u32, 0), "wait-cow");
    println!("NATIVEFORK-OK COW");

    // ---- explicit fd-table copy: the child closes its copy ----
    let mut fdp = [0i32; 2];
    if pipe(&mut fdp) < 0 {
        fail("pipe-fd");
    }
    let pid = fork();
    if pid < 0 {
        fail("fork-fd");
    }
    if pid == 0 {
        // Drop the read end in the child and write on the copied write end.
        let _ = close(fdp[0] as usize);
        let _ = write(fdp[1] as usize, &[0x5a]);
        exit(0);
    }
    // Parent's read end is still valid: the child's close did not touch it.
    let mut b = [0u8; 1];
    if !read_exact(fdp[0] as usize, &mut b) || b[0] != 0x5a {
        fail("fd-copy");
    }
    let _ = close(fdp[1] as usize);
    check(wait_status_ok(pid as u32, 0), "wait-fd");
    println!("NATIVEFORK-OK FD");

    // ---- no eager copy: a sleeping child shares the 8 MiB mapping ----
    let big = mmap(EAGER_BYTES, PROT_READ | PROT_WRITE);
    if big < 0 {
        fail("mmap-eager");
    }
    touch(big as *mut u8, EAGER_BYTES, 0x7e);
    let mut stop = [0i32; 2];
    if pipe(&mut stop) < 0 {
        fail("pipe-stop");
    }
    let free_before = info_free();
    let pid = fork();
    if pid < 0 {
        fail("fork-eager");
    }
    if pid == 0 {
        // Hold the shared mapping live until the parent closes the pipe.
        let _ = read(stop[0] as usize, &mut [0u8; 1]);
        // Prove the child sees the parent's pre-fork contents.
        let ok = unsafe { core::ptr::read_volatile(big as *const u8) } == 0x7e;
        exit(if ok { 0 } else { 5 });
    }
    let free_after = info_free();
    let delta = free_before.saturating_sub(free_after);
    // A COW fork must not allocate EAGER_BYTES of data pages.  Generous bound:
    // the task stack, page tables and the fresh vDSO page are well under 1 MiB.
    check(delta < 1024 * 1024, "fork-eager-copied");
    let _ = write(stop[1] as usize, &[1u8]);
    check(wait_status_ok(pid as u32, 0), "wait-eager");
    let _ = munmap(big as usize, EAGER_BYTES);
    println!("NATIVEFORK-OK SHARE");

    let (fork_cow_ns, teardown_ns) = bench_fork_cow();
    let fork_empty_ns = bench_fork_empty();
    println!(
        "NATIVEFORK-METRIC fork_cow_ns={} iters={} bytes={} teardown_ns={} teardown_iters={} eager_delta_kb={} fork_empty_ns={}",
        Dec(fork_cow_ns as i64),
        Dec(FORK_ITERS as i64),
        Dec(COW_BYTES as i64),
        Dec(teardown_ns as i64),
        Dec(TEARDOWN_ITERS as i64),
        Dec((delta / 1024) as i64),
        Dec(fork_empty_ns as i64)
    );
    println!("NATIVEFORK-RESULT PASS");
    0
}
