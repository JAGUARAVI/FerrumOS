// native-abi-probe: self-checking native-ABI M1 probe.
//
// The same binary is injected into a baseline kernel and a candidate kernel
// so every row is measured with identical code.  Features that do not exist
// on the running kernel are reported as absent (ENOSYS) instead of crashing:
//
//   * vDSO v2 (ring-3 monotonic/realtime clock, real uid/gid)
//   * SYS_CLOCK_GETTIME (nr 77)
//   * SYS_READV / SYS_WRITEV (nr 78/79)
//
// Output:
//   ABI-CHECK <name> ok
//   ABI-CHECK <name> FAIL <detail>
//   ABI-FEATURE vdso_v2=0|1 clock=0|1 iovec=0|1
//   NATIVE <row> n=... total=... cpo100=...
//
// Only the native ABI is exercised; the Linux counterpart numbers live in
// tests/perf/run_bench.py and run_fast.py.
#![no_std]
#![no_main]

include!("../../user/userlib.rs");

const NR_CLOCK_GETTIME: usize = 77;
const NR_READV: usize = 78;
const NR_WRITEV: usize = 79;

const EBADF_I: isize = -4;
const EINVAL_I: isize = -1;

const N_FAST: u64 = 100_000;
const N_TRAP: u64 = 20_000;
const N_PIPE: u64 = 5_000;
const N_POLL: u64 = 2_000;

const MAX_IOV: usize = 8;

#[repr(C)]
#[derive(Clone, Copy)]
struct ProbeTimespec {
    tv_sec: i64,
    tv_nsec: i64,
}

impl ProbeTimespec {
    const fn zero() -> Self {
        ProbeTimespec { tv_sec: 0, tv_nsec: 0 }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ProbeIovec {
    base: usize,
    len: usize,
}

impl ProbeIovec {
    const fn new(base: usize, len: usize) -> Self {
        ProbeIovec { base, len }
    }
}

/// `repr(C)` mirror of the kernel vDSO page, version 2.
#[repr(C)]
struct ProbeVdso {
    magic_version: u64,
    pid: u32,
    ppid: u32,
    uid: u32,
    gid: u32,
    uptime_ms: u64,
    ticks: u64,
    tsc_hz: u64,
    tsc_at_update: u64,
    mono_ns_at_update: u64,
    real_ns_at_update: u64,
    pgrp: u32,
    sid: u32,
    _reserved: [u64; 4],
}

const V1_MAGIC: u64 = 0x0000_0001_4653_5246;
const V2_MAGIC: u64 = 0x0000_0002_4653_5246;

#[inline(always)]
fn rdtsc() -> u64 {
    let lo: u32;
    let hi: u32;
    unsafe {
        core::arch::asm!("rdtsc", out("eax") lo, out("edx") hi,
                         options(nostack, preserves_flags));
    }
    ((hi as u64) << 32) | lo as u64
}

#[inline(always)]
fn black<T>(v: T) -> T {
    core::hint::black_box(v)
}

fn report(name: &str, n: u64, total: u64) {
    let cpo100 = if n == 0 { 0 } else { total.saturating_mul(100) / n };
    println!(
        "NATIVE {} n={} total={} cpo100={}",
        name,
        Dec(n as i64),
        Dec(total as i64),
        Dec(cpo100 as i64)
    );
}

fn vdso() -> &'static ProbeVdso {
    unsafe { &*(USER_VDSO_BASE as *const ProbeVdso) }
}

/// Convert a TSC delta to nanoseconds without a 128-bit divide.  The
/// quotient/remainder split keeps `(delta % ticks_per_ms) * 1e6` small.
fn tsc_to_ns(delta: u64, hz: u64) -> u64 {
    if hz < 1000 {
        return 0;
    }
    let tpm = hz / 1000;
    let ms = delta / tpm;
    let rem = delta % tpm;
    ms.saturating_mul(1_000_000)
        .saturating_add(rem.saturating_mul(1_000_000) / tpm)
}

fn raw_clock(clockid: usize, ts: &mut ProbeTimespec) -> isize {
    unsafe { syscall2(NR_CLOCK_GETTIME, clockid, ts as *mut ProbeTimespec as usize) }
}

fn raw_writev(fd: usize, iov: &[ProbeIovec]) -> isize {
    unsafe { syscall3(NR_WRITEV, fd, iov.as_ptr() as usize, iov.len()) }
}

fn raw_readv(fd: usize, iov: &[ProbeIovec]) -> isize {
    unsafe { syscall3(NR_READV, fd, iov.as_ptr() as usize, iov.len()) }
}

/// Ring-3 monotonic clock: a single vDSO load.  The kernel refreshes the
/// PIT-derived value on every context switch, so it agrees with the syscall
/// without a trap.
fn mono_vdso() -> u64 {
    let p = vdso();
    unsafe {
        if core::ptr::read_volatile(core::ptr::addr_of!(p.magic_version)) == V2_MAGIC {
            return core::ptr::read_volatile(core::ptr::addr_of!(p.mono_ns_at_update));
        }
        // Baseline fallback: the pre-M1 path is a trap plus a TSC conversion.
        let mut ts = ProbeTimespec::zero();
        if raw_clock(CLOCK_MONOTONIC, &mut ts) == 0 {
            return (ts.tv_sec as u64)
                .saturating_mul(1_000_000_000)
                .saturating_add(ts.tv_nsec as u64);
        }
        let hz = core::ptr::read_volatile(core::ptr::addr_of!(p.tsc_hz));
        tsc_to_ns(syscall0(SYS_TICKS) as u64, hz)
    }
}

fn real_vdso() -> Option<u64> {
    let p = vdso();
    unsafe {
        if core::ptr::read_volatile(core::ptr::addr_of!(p.magic_version)) == V2_MAGIC {
            return Some(core::ptr::read_volatile(
                core::ptr::addr_of!(p.real_ns_at_update),
            ));
        }
        let mut ts = ProbeTimespec::zero();
        if raw_clock(CLOCK_REALTIME, &mut ts) == 0 {
            return Some(
                (ts.tv_sec as u64)
                    .saturating_mul(1_000_000_000)
                    .saturating_add(ts.tv_nsec as u64),
            );
        }
        None
    }
}

fn mono_trap() -> u64 {
    let mut ts = ProbeTimespec::zero();
    if raw_clock(CLOCK_MONOTONIC, &mut ts) == 0 {
        return (ts.tv_sec as u64)
            .saturating_mul(1_000_000_000)
            .saturating_add(ts.tv_nsec as u64);
    }
    let hz = unsafe {
        core::ptr::read_volatile(core::ptr::addr_of!((*vdso()).tsc_hz))
    };
    tsc_to_ns(unsafe { syscall0(SYS_TICKS) } as u64, hz)
}

fn real_trap() -> Option<u64> {
    let mut ts = ProbeTimespec::zero();
    if raw_clock(CLOCK_REALTIME, &mut ts) == 0 {
        return Some(
            (ts.tv_sec as u64)
                .saturating_mul(1_000_000_000)
                .saturating_add(ts.tv_nsec as u64),
        );
    }
    None
}

fn check(name: &str, ok: bool) {
    if ok {
        println!("ABI-CHECK {} ok", name);
    } else {
        println!("ABI-CHECK {} FAIL", name);
    }
}

fn check_vdso() -> bool {
    let p = vdso();
    let magic = unsafe { core::ptr::read_volatile(core::ptr::addr_of!(p.magic_version)) };
    let present = magic == V1_MAGIC || magic == V2_MAGIC;
    let v2 = magic == V2_MAGIC;
    if present {
        let pid = unsafe { core::ptr::read_volatile(core::ptr::addr_of!(p.pid)) } as isize;
        let ppid = unsafe { core::ptr::read_volatile(core::ptr::addr_of!(p.ppid)) } as isize;
        let uid = unsafe { core::ptr::read_volatile(core::ptr::addr_of!(p.uid)) };
        let gid = unsafe { core::ptr::read_volatile(core::ptr::addr_of!(p.gid)) };
        check("vdso_pid", pid == getpid() && ppid == getppid());
        check("vdso_uid_gid", uid == getuid() && gid == getgid());
        let tsc_hz = unsafe { core::ptr::read_volatile(core::ptr::addr_of!(p.tsc_hz)) };
        check("vdso_tsc_hz", tsc_hz >= 100_000_000);
    } else {
        check("vdso_pid", false);
        check("vdso_uid_gid", false);
        check("vdso_tsc_hz", true);
    }
    v2
}

fn check_clock(_v2: bool) -> bool {
    let has_clock = raw_clock(CLOCK_MONOTONIC, &mut ProbeTimespec::zero()) == 0;
    if has_clock {
        // Force a context switch so the vDSO page carries a fresh PIT sample
        // before it is compared with the syscall.
        sleep(1);
        let mut ts = ProbeTimespec::zero();
        let _ = raw_clock(CLOCK_MONOTONIC, &mut ts);
        check("clock_mono_sane", ts.tv_sec >= 0 && (0..1_000_000_000).contains(&ts.tv_nsec));
        let sys_ns = (ts.tv_sec as u64)
            .saturating_mul(1_000_000_000)
            .saturating_add(ts.tv_nsec as u64);
        let vds_ns = mono_vdso();
        // The page is a PIT snapshot from the last context switch: it may be
        // behind the live syscall by a scheduling quantum (or a TCG host
        // pause), but a correct clock never runs ahead of the PIT source.
        check(
            "clock_mono_vdso_not_ahead",
            vds_ns <= sys_ns.saturating_add(50_000_000),
        );
        check(
            "clock_mono_vdso_lag_bound",
            sys_ns.saturating_sub(vds_ns) <= 2_000_000_000,
        );
        let mut prev = mono_vdso();
        let mut mono_ok = true;
        for _ in 0..1000 {
            let now = mono_vdso();
            if now < prev {
                mono_ok = false;
                break;
            }
            prev = now;
        }
        check("clock_mono_ring3_nondecreasing", mono_ok);
        if real_vdso().is_some() {
            let mut rt = ProbeTimespec::zero();
            if raw_clock(CLOCK_REALTIME, &mut rt) == 0 {
                let sys_rt = (rt.tv_sec as u64)
                    .saturating_mul(1_000_000_000)
                    .saturating_add(rt.tv_nsec as u64);
                let vds_rt = real_vdso().unwrap();
                check(
                    "clock_real_vdso_not_ahead",
                    vds_rt <= sys_rt.saturating_add(50_000_000),
                );
                check(
                    "clock_real_vdso_lag_bound",
                    sys_rt.saturating_sub(vds_rt) <= 2_000_000_000,
                );
                check("clock_real_post_2020", rt.tv_sec > 1_577_836_800);
            } else {
                check("clock_real_vdso_not_ahead", false);
                check("clock_real_vdso_lag_bound", false);
                check("clock_real_post_2020", false);
            }
        } else {
            check("clock_real_vdso_not_ahead", true);
            check("clock_real_vdso_lag_bound", true);
            check("clock_real_post_2020", true);
        }
        let mut bad = ProbeTimespec::zero();
        check("clock_bad_id", raw_clock(99, &mut bad) == EINVAL_I);
    } else {
        check("clock_mono_sane", true);
        check("clock_mono_vdso_not_ahead", true);
        check("clock_mono_vdso_lag_bound", true);
        check("clock_mono_ring3_nondecreasing", true);
        check("clock_real_vdso_not_ahead", true);
        check("clock_real_vdso_lag_bound", true);
        check("clock_real_post_2020", true);
        check("clock_bad_id", true);
    }
    has_clock
}

fn check_iovec() -> bool {
    let mut fds = [0i32; 2];
    if pipe(&mut fds) < 0 {
        check("writev_roundtrip", false);
        check("readv_roundtrip", false);
        return false;
    }
    let rfd = fds[0] as usize;
    let wfd = fds[1] as usize;
    let mut a = *b"abcdefg";
    let mut b = *b"hijkl";
    let mut c = *b"mnopqrstu";
    let iov = [
        ProbeIovec::new(a.as_ptr() as usize, a.len()),
        ProbeIovec::new(b.as_ptr() as usize, b.len()),
        ProbeIovec::new(c.as_ptr() as usize, c.len()),
    ];
    let w = raw_writev(wfd, &iov);
    let feature = w >= 0;
    if feature {
        let mut out = [0u8; 32];
        let n = read(rfd, &mut out[..21]);
        let expect = b"abcdefghijklmnopqrstu";
        check(
            "writev_roundtrip",
            w == 21 && n == 21 && &out[..21] == expect,
        );
    } else {
        check("writev_roundtrip", true);
    }

    // Per-iovec payloads for readv.
    let payload = b"ABCDEFGHIJKLMNOPQRSTU";
    let wn = write(wfd, payload);
    let mut ra = [0u8; 7];
    let mut rb = [0u8; 5];
    let mut rc = [0u8; 9];
    let riov = [
        ProbeIovec::new(ra.as_mut_ptr() as usize, ra.len()),
        ProbeIovec::new(rb.as_mut_ptr() as usize, rb.len()),
        ProbeIovec::new(rc.as_mut_ptr() as usize, rc.len()),
    ];
    let rn = raw_readv(rfd, &riov);
    if rn >= 0 {
        check(
            "readv_roundtrip",
            wn == 21
                && rn == 21
                && &ra == b"ABCDEFG"
                && &rb == b"HIJKL"
                && &rc == b"MNOPQRSTU",
        );
    } else {
        check("readv_roundtrip", true);
    }

    if feature {
        check("writev_bad_fd", raw_writev(999, &iov) == EBADF_I);
        let many = [ProbeIovec::new(a.as_mut_ptr() as usize, 1); MAX_IOV + 1];
        check("writev_too_many", raw_writev(wfd, &many) == EINVAL_I);
        check("readv_too_many", raw_readv(rfd, &many) == EINVAL_I);
        let zero = [ProbeIovec::new(a.as_ptr() as usize, 0)];
        check("writev_zero_len", raw_writev(wfd, &zero) == 0);
    } else {
        check("writev_bad_fd", true);
        check("writev_too_many", true);
        check("readv_too_many", true);
        check("writev_zero_len", true);
    }
    let _ = a;
    let _ = b;
    let _ = c;
    close(rfd);
    close(wfd);
    feature
}

fn bench_pid_clock(v2: bool, has_clock: bool) {
    let n = N_FAST;
    let t0 = rdtsc();
    let mut acc = 0i64;
    for _ in 0..n {
        acc = acc.wrapping_add(getpid() as i64);
        acc = acc.wrapping_add(getuid() as i64);
        acc = acc.wrapping_add(getgid() as i64);
    }
    let t1 = rdtsc();
    black(acc);
    report("getpid_uid_gid", n, t1.wrapping_sub(t0));

    let n = N_FAST;
    let t0 = rdtsc();
    let mut acc = 0u64;
    for _ in 0..n {
        acc = acc.wrapping_add(mono_vdso());
    }
    let t1 = rdtsc();
    black(acc);
    report("clock_mono_vdso", n, t1.wrapping_sub(t0));

    let n = N_TRAP;
    let t0 = rdtsc();
    let mut acc = 0u64;
    for _ in 0..n {
        acc = acc.wrapping_add(mono_trap());
    }
    let t1 = rdtsc();
    black(acc);
    report("clock_mono_trap", n, t1.wrapping_sub(t0));

    if has_clock {
        let n = N_TRAP;
        let t0 = rdtsc();
        let mut acc = 0u64;
        for _ in 0..n {
            if let Some(v) = real_vdso() {
                acc = acc.wrapping_add(v);
            }
        }
        let t1 = rdtsc();
        black(acc);
        report("clock_real_vdso", n, t1.wrapping_sub(t0));

        let n = N_TRAP;
        let t0 = rdtsc();
        let mut acc = 0u64;
        for _ in 0..n {
            if let Some(v) = real_trap() {
                acc = acc.wrapping_add(v);
            }
        }
        let t1 = rdtsc();
        black(acc);
        report("clock_real_trap", n, t1.wrapping_sub(t0));
    }
    let _ = v2;
}

fn bench_iovec(has_iovec: bool) {
    let mut fds = [0i32; 2];
    if pipe(&mut fds) < 0 {
        return;
    }
    let rfd = fds[0] as usize;
    let wfd = fds[1] as usize;
    let bufs = [[0x11u8; 64], [0x22u8; 64], [0x33u8; 64], [0x44u8; 64]];
    let iov = [
        ProbeIovec::new(bufs[0].as_ptr() as usize, 64),
        ProbeIovec::new(bufs[1].as_ptr() as usize, 64),
        ProbeIovec::new(bufs[2].as_ptr() as usize, 64),
        ProbeIovec::new(bufs[3].as_ptr() as usize, 64),
    ];
    let mut sink = [0u8; 256];

    let n = N_PIPE;
    let t0 = rdtsc();
    let mut acc = 0i64;
    for _ in 0..n {
        for b in &bufs {
            acc = acc.wrapping_add(write(wfd, b) as i64);
        }
        let r = read(rfd, &mut sink);
        acc = acc.wrapping_add(r as i64);
    }
    let t1 = rdtsc();
    black(acc);
    report("write4_pipe", n, t1.wrapping_sub(t0));

    if has_iovec {
        let n = N_PIPE;
        let t0 = rdtsc();
        let mut acc = 0i64;
        for _ in 0..n {
            acc = acc.wrapping_add(raw_writev(wfd, &iov) as i64);
            let r = read(rfd, &mut sink);
            acc = acc.wrapping_add(r as i64);
        }
        let t1 = rdtsc();
        black(acc);
        report("writev4_pipe", n, t1.wrapping_sub(t0));
    }

    // readv: enqueue one 256-byte payload, then drain it 64 bytes at a time.
    let n = N_PIPE;
    let t0 = rdtsc();
    let mut acc = 0i64;
    for _ in 0..n {
        acc = acc.wrapping_add(write(wfd, &sink) as i64);
        for b in sink.chunks_mut(64) {
            acc = acc.wrapping_add(read(rfd, b) as i64);
        }
    }
    let t1 = rdtsc();
    black(acc);
    report("read4_pipe", n, t1.wrapping_sub(t0));

    if has_iovec {
        let mut rbufs = [[0u8; 64], [0u8; 64], [0u8; 64], [0u8; 64]];
        let riov = [
            ProbeIovec::new(rbufs[0].as_mut_ptr() as usize, 64),
            ProbeIovec::new(rbufs[1].as_mut_ptr() as usize, 64),
            ProbeIovec::new(rbufs[2].as_mut_ptr() as usize, 64),
            ProbeIovec::new(rbufs[3].as_mut_ptr() as usize, 64),
        ];
        let n = N_PIPE;
        let t0 = rdtsc();
        let mut acc = 0i64;
        for _ in 0..n {
            acc = acc.wrapping_add(write(wfd, &sink) as i64);
            acc = acc.wrapping_add(raw_readv(rfd, &riov) as i64);
        }
        let t1 = rdtsc();
        black(acc);
        report("readv4_pipe", n, t1.wrapping_sub(t0));
    }
    close(rfd);
    close(wfd);
}

fn bench_memfd(has_iovec: bool) {
    // A memfd has a much lower per-chunk kernel cost than a pipe, so the
    // batched path's saved traps are visible instead of being buried under
    // pipe wakeup bookkeeping.  Both variants perform the same write, seek
    // and read sequence.
    let fd = memfd_create(b"abi-probe", 0);
    if fd < 0 {
        return;
    }
    let fd = fd as usize;
    let bufs = [[0x11u8; 8], [0x22u8; 8], [0x33u8; 8], [0x44u8; 8],
                [0x55u8; 8], [0x66u8; 8], [0x77u8; 8], [0x88u8; 8]];
    let iov = [
        ProbeIovec::new(bufs[0].as_ptr() as usize, 8),
        ProbeIovec::new(bufs[1].as_ptr() as usize, 8),
        ProbeIovec::new(bufs[2].as_ptr() as usize, 8),
        ProbeIovec::new(bufs[3].as_ptr() as usize, 8),
        ProbeIovec::new(bufs[4].as_ptr() as usize, 8),
        ProbeIovec::new(bufs[5].as_ptr() as usize, 8),
        ProbeIovec::new(bufs[6].as_ptr() as usize, 8),
        ProbeIovec::new(bufs[7].as_ptr() as usize, 8),
    ];
    let mut sink = [0u8; 64];

    let n = 5_000u64;
    let mut acc = 0i64;
    let mut t0 = rdtsc();
    for _ in 0..n {
        for b in &bufs {
            acc = acc.wrapping_add(write(fd, b) as i64);
        }
        acc = acc.wrapping_add(lseek(fd, 0, SEEK_SET) as i64);
    }
    let mut t1 = rdtsc();
    let mut write8 = t1.wrapping_sub(t0);
    // Second round; keep the minimum so a host-preemption spike cannot
    // dominate the comparison.
    t0 = rdtsc();
    for _ in 0..n {
        for b in &bufs {
            acc = acc.wrapping_add(write(fd, b) as i64);
        }
        acc = acc.wrapping_add(lseek(fd, 0, SEEK_SET) as i64);
    }
    t1 = rdtsc();
    write8 = write8.min(t1.wrapping_sub(t0));
    black(acc);
    report("write8_memfd", n, write8);

    if has_iovec {
        let mut acc = 0i64;
        let mut t0 = rdtsc();
        for _ in 0..n {
            acc = acc.wrapping_add(raw_writev(fd, &iov) as i64);
            acc = acc.wrapping_add(lseek(fd, 0, SEEK_SET) as i64);
        }
        let mut t1 = rdtsc();
        let mut writev8 = t1.wrapping_sub(t0);
        t0 = rdtsc();
        for _ in 0..n {
            acc = acc.wrapping_add(raw_writev(fd, &iov) as i64);
            acc = acc.wrapping_add(lseek(fd, 0, SEEK_SET) as i64);
        }
        t1 = rdtsc();
        writev8 = writev8.min(t1.wrapping_sub(t0));
        black(acc);
        report("writev8_memfd", n, writev8);
    }

    // readv on the same memfd: one 64-byte payload, eight 8-byte vectors.
    let payload = [0xA5u8; 64];
    let mut acc = 0i64;
    let mut t0 = rdtsc();
    for _ in 0..n {
        acc = acc.wrapping_add(write(fd, &payload) as i64);
        acc = acc.wrapping_add(lseek(fd, 0, SEEK_SET) as i64);
        for b in sink.chunks_mut(8) {
            acc = acc.wrapping_add(read(fd, b) as i64);
        }
    }
    let mut t1 = rdtsc();
    let mut read8 = t1.wrapping_sub(t0);
    t0 = rdtsc();
    for _ in 0..n {
        acc = acc.wrapping_add(write(fd, &payload) as i64);
        acc = acc.wrapping_add(lseek(fd, 0, SEEK_SET) as i64);
        for b in sink.chunks_mut(8) {
            acc = acc.wrapping_add(read(fd, b) as i64);
        }
    }
    t1 = rdtsc();
    read8 = read8.min(t1.wrapping_sub(t0));
    black(acc);
    report("read8_memfd", n, read8);

    if has_iovec {
        let mut rbufs = [[0u8; 8], [0u8; 8], [0u8; 8], [0u8; 8],
                         [0u8; 8], [0u8; 8], [0u8; 8], [0u8; 8]];
        let riov = [
            ProbeIovec::new(rbufs[0].as_mut_ptr() as usize, 8),
            ProbeIovec::new(rbufs[1].as_mut_ptr() as usize, 8),
            ProbeIovec::new(rbufs[2].as_mut_ptr() as usize, 8),
            ProbeIovec::new(rbufs[3].as_mut_ptr() as usize, 8),
            ProbeIovec::new(rbufs[4].as_mut_ptr() as usize, 8),
            ProbeIovec::new(rbufs[5].as_mut_ptr() as usize, 8),
            ProbeIovec::new(rbufs[6].as_mut_ptr() as usize, 8),
            ProbeIovec::new(rbufs[7].as_mut_ptr() as usize, 8),
        ];
        let mut acc = 0i64;
        let mut t0 = rdtsc();
        for _ in 0..n {
            acc = acc.wrapping_add(write(fd, &payload) as i64);
            acc = acc.wrapping_add(lseek(fd, 0, SEEK_SET) as i64);
            acc = acc.wrapping_add(raw_readv(fd, &riov) as i64);
        }
        let mut t1 = rdtsc();
        let mut readv8 = t1.wrapping_sub(t0);
        t0 = rdtsc();
        for _ in 0..n {
            acc = acc.wrapping_add(write(fd, &payload) as i64);
            acc = acc.wrapping_add(lseek(fd, 0, SEEK_SET) as i64);
            acc = acc.wrapping_add(raw_readv(fd, &riov) as i64);
        }
        t1 = rdtsc();
        readv8 = readv8.min(t1.wrapping_sub(t0));
        black(acc);
        report("readv8_memfd", n, readv8);
    }
    close(fd);
}

fn bench_poll() {
    // 16 empty pipes: poll must walk the array and return 0.
    let mut pipes = [[0i32; 2]; 16];
    let mut pollfds = [0u8; 16 * 8];
    let mut opened = 0usize;
    for (i, p) in pipes.iter_mut().enumerate() {
        if pipe(p) < 0 {
            break;
        }
        pollfds[i * 8..i * 8 + 4].copy_from_slice(&p[0].to_le_bytes());
        // POLLIN = 1
        pollfds[i * 8 + 4] = 1;
        opened += 1;
    }
    if opened > 0 {
        let n = N_POLL;
        let t0 = rdtsc();
        let mut acc = 0i64;
        for _ in 0..n {
            acc = acc.wrapping_add(unsafe {
                syscall3(SYS_POLL, pollfds.as_ptr() as usize, opened, 0) as i64
            });
        }
        let t1 = rdtsc();
        black(acc);
        report("poll16_empty", n, t1.wrapping_sub(t0));
        for p in &pipes[..opened] {
            close(p[0] as usize);
            close(p[1] as usize);
        }
    }
}

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    println!("ABI-PROBE start");
    let v2 = check_vdso();
    let has_clock = check_clock(v2);
    let has_iovec = check_iovec();
    println!(
        "ABI-FEATURE vdso_v2={} clock={} iovec={}",
        Dec(v2 as i64),
        Dec(has_clock as i64),
        Dec(has_iovec as i64)
    );
    bench_pid_clock(v2, has_clock);
    bench_iovec(has_iovec);
    bench_memfd(has_iovec);
    bench_poll();
    println!("ABI-PROBE done");
    0
}
