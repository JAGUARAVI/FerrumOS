// native-abi-probe: self-checking native-ABI M1/M2 probe.
//
// The same binary is injected into a baseline kernel and a candidate kernel
// so every row is measured with identical code.  Features that do not exist
// on the running kernel are reported as absent (ENOSYS) instead of crashing:
//
//   * vDSO v2/v3 (ring-3 monotonic/realtime clock, real uid/gid, TSC slew)
//   * SYS_CLOCK_GETTIME (nr 77)
//   * SYS_READV / SYS_WRITEV (nr 78/79)
//   * SYS_POLLSET_REGISTER/WAIT/FREE (nr 80/81/82)
//
// Output:
//   ABI-CHECK <name> ok
//   ABI-CHECK <name> FAIL <detail>
//   ABI-FEATURE vdso_v2=0|1 vdso_v3=0|1 clock=0|1 iovec=0|1 pollset=0|1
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
const NR_POLLSET_REGISTER: usize = 80;
const NR_POLLSET_WAIT: usize = 81;
const NR_POLLSET_FREE: usize = 82;

const EBADF_I: isize = -4;
const EINVAL_I: isize = -1;
const ENOMEM_I: isize = -2;

const N_FAST: u64 = 50_000;
const N_TRAP: u64 = 20_000;
const N_PIPE: u64 = 5_000;
const N_POLL: u64 = 2_000;

/// Maximum iovec count the kernel accepts, matching Linux `IOV_MAX`.  This was
/// 8; the probe asserts the new limit is reachable and that more than 8
/// actually transfers data, which is what a writev-based client needs.
const MAX_IOV: usize = 1024;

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

/// `repr(C)` mirror of the kernel vDSO page, version 3.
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
    pit_ns_at_update: u64,
    ns_per_tsc_q32: u64,
    slew_q32: u64,
    slew_ppm: i64,
    extrap_max_ns: u64,
    lead_max_ns: u64,
    seq: u64,
    _reserved: [u64; 4],
}

const V1_MAGIC: u64 = 0x0000_0001_4653_5246;
const V2_MAGIC: u64 = 0x0000_0002_4653_5246;
const V3_MAGIC: u64 = 0x0000_0003_4653_5246;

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

/// Diagnostic row for the clock checks: `ABI-DIAG <name> k=v ...`.  Kept in
/// the transcript so a TCG flake can be explained from the log instead of
/// guessed at.
fn diag(name: &str, items: &[(&str, u64)]) {
    print!("ABI-DIAG {}", name);
    for (k, v) in items {
        print!(" {}={}", k, Dec(*v as i64));
    }
    println!();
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

#[inline(always)]
fn probe_mul_q32(value: u64, q32: u64) -> u64 {
    ((value as u128 * q32 as u128) >> 32) as u64
}

/// Ring-3 v3 clock: `anchor + min(dt_tsc * rate * slew, cap)`.  The seqlock
/// is retried a few times; a failed read returns `None` so the caller can
/// fall back instead of using a torn pair.
fn vdso_extrapolate(clockid: usize) -> Option<u64> {
    let p = vdso();
    unsafe {
        if core::ptr::read_volatile(core::ptr::addr_of!(p.magic_version)) != V3_MAGIC {
            return None;
        }
        for _ in 0..4 {
            let s1 = core::ptr::read_volatile(core::ptr::addr_of!(p.seq));
            if s1 & 1 != 0 {
                continue;
            }
            let anchor = if clockid == CLOCK_REALTIME {
                core::ptr::read_volatile(core::ptr::addr_of!(p.real_ns_at_update))
            } else {
                core::ptr::read_volatile(core::ptr::addr_of!(p.mono_ns_at_update))
            };
            let tsc0 = core::ptr::read_volatile(core::ptr::addr_of!(p.tsc_at_update));
            let rate = core::ptr::read_volatile(core::ptr::addr_of!(p.ns_per_tsc_q32));
            let slew = core::ptr::read_volatile(core::ptr::addr_of!(p.slew_q32));
            let cap = core::ptr::read_volatile(core::ptr::addr_of!(p.extrap_max_ns));
            let s2 = core::ptr::read_volatile(core::ptr::addr_of!(p.seq));
            if s1 != s2 {
                continue;
            }
            let dt = rdtsc().wrapping_sub(tsc0);
            let ns = probe_mul_q32(probe_mul_q32(dt, rate), slew);
            if rate == 0 || cap == 0 || ns >= cap {
                // Extrapolation window exhausted (or page not usable):
                // take the trap path, which re-anchors the page.
                return None;
            }
            return Some(anchor.saturating_add(ns));
        }
        None
    }
}

/// Ring-3 monotonic clock: v3 extrapolation, v2 PIT snapshot, or the
/// pre-M1 trap path on an older kernel.
fn mono_vdso() -> u64 {
    if let Some(ns) = vdso_extrapolate(CLOCK_MONOTONIC) {
        return ns;
    }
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
    if let Some(ns) = vdso_extrapolate(CLOCK_REALTIME) {
        return Some(ns);
    }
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

fn check_vdso() -> (bool, bool) {
    let p = vdso();
    let magic = unsafe { core::ptr::read_volatile(core::ptr::addr_of!(p.magic_version)) };
    let present = magic == V1_MAGIC || magic == V2_MAGIC || magic == V3_MAGIC;
    let v2 = magic == V2_MAGIC || magic == V3_MAGIC;
    let v3 = magic == V3_MAGIC;
    if present {
        let pid = unsafe { core::ptr::read_volatile(core::ptr::addr_of!(p.pid)) } as isize;
        let ppid = unsafe { core::ptr::read_volatile(core::ptr::addr_of!(p.ppid)) } as isize;
        let uid = unsafe { core::ptr::read_volatile(core::ptr::addr_of!(p.uid)) };
        let gid = unsafe { core::ptr::read_volatile(core::ptr::addr_of!(p.gid)) };
        check("vdso_pid", pid == getpid() && ppid == getppid());
        check("vdso_uid_gid", uid == getuid() && gid == getgid());
        let tsc_hz = unsafe { core::ptr::read_volatile(core::ptr::addr_of!(p.tsc_hz)) };
        check("vdso_tsc_hz", tsc_hz >= 100_000_000);
        let seq = unsafe { core::ptr::read_volatile(core::ptr::addr_of!(p.seq)) };
        let rate = unsafe { core::ptr::read_volatile(core::ptr::addr_of!(p.ns_per_tsc_q32)) };
        let cap = unsafe { core::ptr::read_volatile(core::ptr::addr_of!(p.extrap_max_ns)) };
        check("vdso_v3_seq_even", !v3 || seq & 1 == 0);
        check("vdso_v3_rate", !v3 || rate != 0);
        check("vdso_v3_extrap_cap", !v3 || (cap > 0 && cap <= 1_000_000_000));
    } else {
        check("vdso_pid", false);
        check("vdso_uid_gid", false);
        check("vdso_tsc_hz", true);
        check("vdso_v3_seq_even", true);
        check("vdso_v3_rate", true);
        check("vdso_v3_extrap_cap", true);
    }
    (v2, v3)
}

fn check_clock(_v2: bool, v3: bool) -> bool {
    let has_clock = raw_clock(CLOCK_MONOTONIC, &mut ProbeTimespec::zero()) == 0;
    if has_clock {
        // Force a context switch so the vDSO page carries a fresh PIT sample
        // before it is compared with the syscall.
        sleep(1);
        // Sample the ring-3 clock immediately *before* the reference trap and
        // take the earlier of the two ring-3 samples.  Sampling only after
        // the trap lets a TCG host preemption in between advance the ring-3
        // clock by part of its extrapolation window, which is not the
        // property under test.
        let vds_before = mono_vdso();
        let mut ts = ProbeTimespec::zero();
        let _ = raw_clock(CLOCK_MONOTONIC, &mut ts);
        check("clock_mono_sane", ts.tv_sec >= 0 && (0..1_000_000_000).contains(&ts.tv_nsec));
        let sys_ns = (ts.tv_sec as u64)
            .saturating_mul(1_000_000_000)
            .saturating_add(ts.tv_nsec as u64);
        let vds_ns = vds_before.min(mono_vdso());
        diag(
            "mono_agreement",
            &[("sys", sys_ns), ("vds_before", vds_before), ("vds_min", vds_ns)],
        );
        // The page is anchored at the last refresh: it may be behind the
        // live syscall by a scheduling quantum (or a TCG host pause), but a
        // correct clock never runs ahead of the kernel source.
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
        if v3 {
            // Resolution: the smallest positive delta between back-to-back
            // ring-3 reads must be well under a millisecond.  A PIT snapshot
            // would report zero (or 1 ms).
            let mut min_delta = u64::MAX;
            let mut max_delta = 0u64;
            let mut zeros = 0u64;
            let mut none = 0u64;
            let mut prev = mono_vdso();
            for _ in 0..64 {
                let raw = vdso_extrapolate(CLOCK_MONOTONIC);
                if raw.is_none() {
                    none += 1;
                }
                let now = raw.unwrap_or_else(|| prev);
                let d = now.saturating_sub(prev);
                if d == 0 {
                    zeros += 1;
                }
                if d > 0 && d < min_delta {
                    min_delta = d;
                }
                max_delta = max_delta.max(d);
                prev = now;
            }
            let p = vdso();
            let seq = unsafe { core::ptr::read_volatile(core::ptr::addr_of!(p.seq)) };
            let rate = unsafe {
                core::ptr::read_volatile(core::ptr::addr_of!(p.ns_per_tsc_q32))
            };
            let cap = unsafe {
                core::ptr::read_volatile(core::ptr::addr_of!(p.extrap_max_ns))
            };
            let anchor = unsafe {
                core::ptr::read_volatile(core::ptr::addr_of!(p.mono_ns_at_update))
            };
            let tsc0 = unsafe {
                core::ptr::read_volatile(core::ptr::addr_of!(p.tsc_at_update))
            };
            diag(
                "submillisecond",
                &[
                    ("min_delta", min_delta),
                    ("max_delta", max_delta),
                    ("zeros", zeros),
                    ("none", none),
                    ("seq", seq),
                    ("rate", rate),
                    ("cap", cap),
                    ("anchor", anchor),
                    ("tsc0", tsc0),
                    ("now_tsc", rdtsc()),
                ],
            );
            check(
                "clock_vdso_submillisecond",
                min_delta > 0 && min_delta < 1_000_000,
            );

            // Extrapolation: ring-3 time must advance during a pure busy
            // wait.  A v2 PIT snapshot stays frozen until the next switch.
            let hz = unsafe { core::ptr::read_volatile(core::ptr::addr_of!((*vdso()).tsc_hz)) };
            let t0 = mono_vdso();
            let tsc0 = rdtsc();
            let target = (hz / 1000).saturating_mul(3);
            let mut spins = 0u64;
            while rdtsc().wrapping_sub(tsc0) < target && spins < 20_000_000 {
                spins += 1;
                core::hint::spin_loop();
            }
            let spent = rdtsc().wrapping_sub(tsc0);
            let t1 = mono_vdso();
            let d = t1.saturating_sub(t0);
            diag(
                "extrapolates",
                &[
                    ("t0", t0),
                    ("t1", t1),
                    ("d", d),
                    ("hz", hz),
                    ("target", target),
                    ("spent", spent),
                    ("spins", spins),
                ],
            );
            check(
                "clock_vdso_extrapolates",
                d >= 1_000_000 && d <= 250_000_000,
            );

            // Agreement with the trap path at the same instant.  The tolerance
            // is deliberately loose because a TCG host preemption can stall
            // either side for milliseconds.
            let a = mono_vdso();
            let sys = mono_trap();
            let b = mono_vdso();
            let mid = a + (b - a) / 2;
            check(
                "clock_vdso_trap_agreement",
                sys.abs_diff(mid) <= 1_000_000_000,
            );
        } else {
            check("clock_vdso_submillisecond", true);
            check("clock_vdso_extrapolates", true);
            check("clock_vdso_trap_agreement", true);
        }
        let rt_before = real_vdso();
        if rt_before.is_some() {
            let mut rt = ProbeTimespec::zero();
            if raw_clock(CLOCK_REALTIME, &mut rt) == 0 {
                let sys_rt = (rt.tv_sec as u64)
                    .saturating_mul(1_000_000_000)
                    .saturating_add(rt.tv_nsec as u64);
                let vds_rt = rt_before
                    .unwrap()
                    .min(real_vdso().unwrap_or(rt_before.unwrap()));
                diag(
                    "real_agreement",
                    &[("sys", sys_rt), ("vds", vds_rt)],
                );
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
        check("clock_vdso_submillisecond", true);
        check("clock_vdso_extrapolates", true);
        check("clock_vdso_trap_agreement", true);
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

        // The old kernel rejected 9 iovecs with EINVAL.  Linux allows
        // IOV_MAX = 1024, and a writev-based client exceeds 8 routinely, so a
        // 9-iovec write must now transfer every byte.
        let mut p1 = *b"A";
        let mut p2 = *b"B";
        let mut p3 = *b"C";
        let mut p4 = *b"D";
        let mut p5 = *b"E";
        let mut p6 = *b"F";
        let mut p7 = *b"G";
        let mut p8 = *b"H";
        let mut p9 = *b"I";
        let nine = [
            ProbeIovec::new(p1.as_mut_ptr() as usize, 1),
            ProbeIovec::new(p2.as_mut_ptr() as usize, 1),
            ProbeIovec::new(p3.as_mut_ptr() as usize, 1),
            ProbeIovec::new(p4.as_mut_ptr() as usize, 1),
            ProbeIovec::new(p5.as_mut_ptr() as usize, 1),
            ProbeIovec::new(p6.as_mut_ptr() as usize, 1),
            ProbeIovec::new(p7.as_mut_ptr() as usize, 1),
            ProbeIovec::new(p8.as_mut_ptr() as usize, 1),
            ProbeIovec::new(p9.as_mut_ptr() as usize, 1),
        ];
        let w9 = raw_writev(wfd, &nine);
        let mut got9 = [0u8; 9];
        let r9 = read(rfd, &mut got9);
        check(
            "writev_nine_iovecs",
            w9 == 9 && r9 == 9 && &got9 == b"ABCDEFGHI",
        );

        // 1024 is the accepted maximum; 1025 must still be refused.
        let ok_iov = [ProbeIovec::new(p1.as_mut_ptr() as usize, 0); MAX_IOV];
        check("writev_iov_max", raw_writev(wfd, &ok_iov) == 0);
        let mut over = [ProbeIovec::new(p1.as_mut_ptr() as usize, 0); MAX_IOV + 1];
        check("writev_too_many", raw_writev(wfd, &over) == EINVAL_I);
        check("readv_too_many", raw_readv(rfd, &over) == EINVAL_I);

        let zero = [ProbeIovec::new(a.as_ptr() as usize, 0)];
        check("writev_zero_len", raw_writev(wfd, &zero) == 0);
        let _ = &mut over;
    } else {
        check("writev_bad_fd", true);
        check("writev_nine_iovecs", true);
        check("writev_iov_max", true);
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

fn raw_pollset_register(fds: &[PollFd]) -> isize {
    unsafe { syscall3(NR_POLLSET_REGISTER, fds.as_ptr() as usize, fds.len(), 0) }
}

fn raw_pollset_wait(handle: usize, revents: &mut [u16], timeout_ms: i64) -> isize {
    unsafe {
        syscall4(
            NR_POLLSET_WAIT,
            handle,
            revents.as_mut_ptr() as usize,
            revents.len(),
            timeout_ms as usize,
        )
    }
}

fn raw_pollset_free(handle: usize) -> isize {
    unsafe { syscall1(NR_POLLSET_FREE, handle) }
}

fn dec_to_str(mut v: u64, buf: &mut [u8; 24]) -> &[u8] {
    let mut n = 0usize;
    loop {
        buf[n] = b'0' + (v % 10) as u8;
        v /= 10;
        n += 1;
        if v == 0 || n == buf.len() {
            break;
        }
    }
    buf[..n].reverse();
    &buf[..n]
}

fn parse_dec(s: &[u8]) -> Option<u64> {
    if s.is_empty() || s.len() > 19 {
        return None;
    }
    let mut v = 0u64;
    for &c in s {
        if !c.is_ascii_digit() {
            return None;
        }
        v = v.saturating_mul(10).saturating_add((c - b'0') as u64);
    }
    Some(v)
}

/// Registered poll sets: empty/ready/writable readiness, closed-descriptor
/// detection, handle validation, size limits and free.
fn check_pollset() -> bool {
    let mut pipes = [[0i32; 2]; 2];
    if pipe(&mut pipes[0]) < 0 || pipe(&mut pipes[1]) < 0 {
        for name in [
            "pollset_empty",
            "pollset_ready",
            "pollset_writable",
            "pollset_closed_fd",
            "pollset_reuse_nval",
            "pollset_matches_poll",
            "pollset_close_releases",
            "pollset_free_releases",
            "pollset_bad_handle",
            "pollset_short_out",
            "pollset_free",
            "pollset_after_free",
            "pollset_double_free",
            "pollset_too_many",
            "pollset_bad_fd",
            "pollset_zero",
            "pollset_bad_flags",
            "pollset_set_limit",
        ] {
            check(name, false);
        }
        return false;
    }
    let mut pfds = [
        PollFd::new(pipes[0][0], POLLIN),
        PollFd::new(pipes[1][0], POLLIN),
        PollFd::new(pipes[0][1], POLLOUT),
    ];
    let h = raw_pollset_register(&pfds);
    let feature = h >= 0;
    if feature {
        let h = h as usize;
        let mut rev = [0u16; 3];
        let r0 = raw_pollset_wait(h, &mut rev, 0);
        // Both pipe read ends are empty; the registered write end is ready
        // for POLLOUT, so exactly one entry is ready.
        check(
            "pollset_empty",
            r0 == 1 && rev[0] == 0 && rev[1] == 0 && rev[2] & (POLLOUT as u16) != 0,
        );

        let n = write(pipes[0][1] as usize, b"x");
        let mut rev = [0u16; 3];
        let r1 = raw_pollset_wait(h, &mut rev, 0);
        check(
            "pollset_ready",
            n == 1 && r1 >= 1 && rev[0] & (POLLIN as u16) != 0 && rev[1] == 0,
        );
        let mut rev = [0u16; 3];
        let r2 = raw_pollset_wait(h, &mut rev, 0);
        check(
            "pollset_writable",
            r2 >= 1 && rev[2] & (POLLOUT as u16) != 0,
        );
        let mut sink = [0u8; 1];
        let _ = read(pipes[0][0] as usize, &mut sink);

        // Closing a registered descriptor must surface POLLNVAL, and the
        // registration must not follow a later descriptor reuse.
        close(pfds[1].fd as usize);
        let mut rev = [0u16; 3];
        let r3 = raw_pollset_wait(h, &mut rev, 0);
        check(
            "pollset_closed_fd",
            r3 >= 1 && rev[1] == POLLNVAL as u16,
        );

        // Reopen at (likely) the same number: the stale entry must stay
        // POLLNVAL instead of polling the replacement descriptor.
        let mut again = [0i32; 2];
        let reopened = pipe(&mut again) == 0;
        let reused_number = reopened && again[0] == pfds[1].fd;
        let mut rev = [0u16; 3];
        let r4 = raw_pollset_wait(h, &mut rev, 0);
        check(
            "pollset_reuse_nval",
            !reopened || (r4 >= 1 && rev[1] == POLLNVAL as u16),
        );

        // Readiness agreement: a registered wait must report the same
        // revents as SYS_POLL for the same unchanged descriptors.
        let mut match_pipe = [0i32; 2];
        if pipe(&mut match_pipe) < 0 {
            check("pollset_matches_poll", false);
        } else {
            let _ = write(match_pipe[1] as usize, b"z");
            let mh = raw_pollset_register(&[
                PollFd::new(match_pipe[0], POLLIN),
                PollFd::new(match_pipe[1], POLLOUT),
            ]);
            if mh < 0 {
                check("pollset_matches_poll", false);
            } else {
                let mut raw = [0u8; 16];
                raw[0..4].copy_from_slice(&match_pipe[0].to_le_bytes());
                raw[4..6].copy_from_slice(&(POLLIN as u16).to_le_bytes());
                raw[8..12].copy_from_slice(&match_pipe[1].to_le_bytes());
                raw[12..14].copy_from_slice(&(POLLOUT as u16).to_le_bytes());
                let pr = unsafe {
                    syscall3(SYS_POLL, raw.as_mut_ptr() as usize, 2, 0)
                };
                let mut preg = [0u16; 2];
                let rr = raw_pollset_wait(mh as usize, &mut preg, 0);
                let poll0 = u16::from_le_bytes([raw[6], raw[7]]);
                let poll1 = u16::from_le_bytes([raw[14], raw[15]]);
                check(
                    "pollset_matches_poll",
                    pr >= 0
                        && rr == pr
                        && preg[0] == poll0
                        && preg[1] == poll1
                        && preg[0] & (POLLIN as u16) != 0,
                );
                raw_pollset_free(mh as usize);
            }
            close(match_pipe[0] as usize);
            close(match_pipe[1] as usize);
        }

        // Close must release the registration's pinned reference: after
        // closing a registered write end, the read end must see EOF/HUP.
        let mut rel = [0i32; 2];
        if pipe(&mut rel) < 0 {
            check("pollset_close_releases", false);
        } else {
            let rh = raw_pollset_register(&[PollFd::new(rel[1], POLLOUT)]);
            close(rel[1] as usize);
            let mut pfd = [0u8; 8];
            pfd[0..4].copy_from_slice(&rel[0].to_le_bytes());
            pfd[4..6].copy_from_slice(&(POLLIN as u16).to_le_bytes());
            let n = unsafe { syscall3(SYS_POLL, pfd.as_mut_ptr() as usize, 1, 0) };
            let revents = u16::from_le_bytes([pfd[6], pfd[7]]);
            check(
                "pollset_close_releases",
                rh >= 0 && n >= 1 && revents & (POLLHUP as u16) != 0,
            );
            if rh >= 0 {
                raw_pollset_free(rh as usize);
            }
            close(rel[0] as usize);
        }

        // `pollset_free` must also release pins: free the set, close the
        // registered write end, and the read end must see HUP.
        let mut rel2 = [0i32; 2];
        if pipe(&mut rel2) < 0 {
            check("pollset_free_releases", false);
        } else {
            let fh = raw_pollset_register(&[PollFd::new(rel2[1], POLLOUT)]);
            let fr = raw_pollset_free(fh as usize);
            close(rel2[1] as usize);
            let mut pfd = [0u8; 8];
            pfd[0..4].copy_from_slice(&rel2[0].to_le_bytes());
            pfd[4..6].copy_from_slice(&(POLLIN as u16).to_le_bytes());
            let n = unsafe { syscall3(SYS_POLL, pfd.as_mut_ptr() as usize, 1, 0) };
            let revents = u16::from_le_bytes([pfd[6], pfd[7]]);
            check(
                "pollset_free_releases",
                fh >= 0 && fr == 0 && n >= 1 && revents & (POLLHUP as u16) != 0,
            );
            close(rel2[0] as usize);
        }
        let _ = (reopened, reused_number);
        if reopened {
            close(again[0] as usize);
            close(again[1] as usize);
        }

        let mut one = [0u16; 1];
        check(
            "pollset_bad_handle",
            raw_pollset_wait(h.wrapping_add(0x1000), &mut one, 0) == EINVAL_I,
        );
        check(
            "pollset_short_out",
            raw_pollset_wait(h, &mut one, 0) == EINVAL_I,
        );

        // Four sets per process is the documented bound.  `h` still owns a
        // slot here; fill the remaining three and require ENOMEM next.
        let mut extra = [0isize; 3];
        let mut extra_ok = true;
        for i in 0..3 {
            extra[i] = raw_pollset_register(&[PollFd::new(pipes[0][0], POLLIN)]);
            if extra[i] < 0 {
                extra_ok = false;
            }
        }
        let overflow = raw_pollset_register(&[PollFd::new(pipes[0][0], POLLIN)]);
        for h in &extra {
            if *h >= 0 {
                raw_pollset_free(*h as usize);
            }
        }
        diag(
            "pollset_limit",
            &[
                ("h", h as u64),
                ("e0", extra[0] as u64),
                ("e1", extra[1] as u64),
                ("e2", extra[2] as u64),
                ("overflow", overflow as u64),
                ("extra_ok", extra_ok as u64),
            ],
        );
        check(
            "pollset_set_limit",
            extra_ok && overflow == ENOMEM_I,
        );

        check("pollset_free", raw_pollset_free(h) == 0);
        let mut rev = [0u16; 3];
        check(
            "pollset_after_free",
            raw_pollset_wait(h, &mut rev, 0) == EINVAL_I,
        );
        check("pollset_double_free", raw_pollset_free(h) == EINVAL_I);
        let many = [PollFd::new(0, POLLIN); 65];
        check("pollset_too_many", raw_pollset_register(&many) == EINVAL_I);
        check(
            "pollset_bad_fd",
            raw_pollset_register(&[PollFd::new(999, POLLIN)]) == EBADF_I,
        );
        check("pollset_zero", raw_pollset_register(&[]) == EINVAL_I);
        check(
            "pollset_bad_flags",
            unsafe {
                syscall3(
                    NR_POLLSET_REGISTER,
                    pfds.as_ptr() as usize,
                    pfds.len(),
                    1,
                )
            } == EINVAL_I,
        );
        let _ = &mut pfds;
    } else {
        for name in [
            "pollset_empty",
            "pollset_ready",
            "pollset_writable",
            "pollset_closed_fd",
            "pollset_reuse_nval",
            "pollset_matches_poll",
            "pollset_close_releases",
            "pollset_free_releases",
            "pollset_bad_handle",
            "pollset_short_out",
            "pollset_free",
            "pollset_after_free",
            "pollset_double_free",
            "pollset_too_many",
            "pollset_bad_fd",
            "pollset_zero",
            "pollset_bad_flags",
            "pollset_set_limit",
        ] {
            check(name, true);
        }
    }
    close(pipes[0][0] as usize);
    close(pipes[0][1] as usize);
    close(pipes[1][0] as usize);
    close(pipes[1][1] as usize);
    feature
}

/// A spawned child must not inherit the parent's registered set.  The handle
/// is passed explicitly; the child checks that it is rejected.
fn check_pollset_spawn_scope(feature: bool) -> bool {
    if !feature {
        check("regpoll_spawn_child_exit", true);
        check("regpoll_spawn_parent_kept", true);
        return true;
    }
    let mut fds = [0i32; 2];
    if pipe(&mut fds) < 0 {
        check("regpoll_spawn_child_exit", false);
        check("regpoll_spawn_parent_kept", false);
        return false;
    }
    let set = [PollFd::new(fds[0], POLLIN)];
    let h = raw_pollset_register(&set);
    if h < 0 {
        check("regpoll_spawn_child_exit", false);
        check("regpoll_spawn_parent_kept", false);
        close(fds[0] as usize);
        close(fds[1] as usize);
        return false;
    }
    let mut hbuf = [0u8; 24];
    let hs = dec_to_str(h as u64, &mut hbuf);
    let argv: [&[u8]; 3] = [b"/disk/bin/abi-probe", b"--regpoll-child", hs];
    let pid = spawn_ex(b"/disk/bin/abi-probe", &argv, &[], -1, 1, 2);
    let mut child_ok = false;
    if pid >= 0 {
        child_ok = wait(pid as u32) == 0;
    }
    check("regpoll_spawn_child_exit", child_ok);
    let mut rev = [0u16; 1];
    check(
        "regpoll_spawn_parent_kept",
        raw_pollset_wait(h as usize, &mut rev, 0) >= 0,
    );
    raw_pollset_free(h as usize);
    close(fds[0] as usize);
    close(fds[1] as usize);
    child_ok
}

/// `exec` destroys the caller's address space; a handle registered before
/// the exec must not survive into the new image.  This function prints the
/// final "done" marker and never returns on success.
fn check_pollset_exec_scope(feature: bool) -> bool {
    if !feature {
        check("regpoll_exec_cleared", true);
        return true;
    }
    let set = [PollFd::new(1, POLLOUT)];
    let h = raw_pollset_register(&set);
    if h < 0 {
        check("regpoll_exec_cleared", false);
        return false;
    }
    let mut hbuf = [0u8; 24];
    let hs = dec_to_str(h as u64, &mut hbuf);
    let path = b"/disk/bin/abi-probe";
    let arg1 = b"--regpoll-exec";
    let argv = [
        ExecString {
            ptr: path.as_ptr() as usize,
            len: path.len(),
        },
        ExecString {
            ptr: arg1.as_ptr() as usize,
            len: arg1.len(),
        },
        ExecString {
            ptr: hs.as_ptr() as usize,
            len: hs.len(),
        },
    ];
    let r = exec(path, &argv, &[]);
    check("regpoll_exec_cleared", false);
    println!("ABI exec failed: {}", Dec(r as i64));
    false
}

fn child_mode(name: &str, handle: u64) -> i32 {
    let mut rev = [0u16; 1];
    let r = raw_pollset_wait(handle as usize, &mut rev, 0);
    check(name, r == EINVAL_I);
    println!("ABI-PROBE done");
    0
}

/// Minimum guest cycles over `rounds` identical executions.  A shared host
/// under TCG can stall one round for milliseconds; a minimum keeps the row
/// comparable across kernels without hiding a real regression.
macro_rules! best_of {
    ($rounds:expr, $body:block) => {{
        let mut best = u64::MAX;
        for _ in 0..$rounds {
            let t0 = rdtsc();
            $body
            let t1 = rdtsc();
            best = best.min(t1.wrapping_sub(t0));
        }
        best
    }};
}

fn bench_pid_clock(v2: bool, has_clock: bool) {
    let n = N_FAST;
    let mut acc = 0i64;
    let elapsed = best_of!(2, {
        for _ in 0..n {
            acc = acc.wrapping_add(getpid() as i64);
            acc = acc.wrapping_add(getuid() as i64);
            acc = acc.wrapping_add(getgid() as i64);
        }
    });
    black(acc);
    report("getpid_uid_gid", n, elapsed);

    let n = N_FAST;
    let mut acc = 0u64;
    let mut elapsed = u64::MAX;
    for _ in 0..3 {
        // A real program makes syscalls; one cheap native call re-anchors the
        // vDSO page (vdso_tick, at most every 2 ms) so this row measures
        // ring-3 reads, not the deliberate one-trap-per-window fallback.
        let _ = getpid();
        let t0 = rdtsc();
        for _ in 0..n {
            acc = acc.wrapping_add(mono_vdso());
        }
        let t1 = rdtsc();
        elapsed = elapsed.min(t1.wrapping_sub(t0));
    }
    black(acc);
    report("clock_mono_vdso", n, elapsed);

    let n = N_TRAP;
    let mut acc = 0u64;
    let elapsed = best_of!(2, {
        for _ in 0..n {
            acc = acc.wrapping_add(mono_trap());
        }
    });
    black(acc);
    report("clock_mono_trap", n, elapsed);

    if has_clock {
        let n = N_TRAP;
        let mut acc = 0u64;
        let elapsed = best_of!(2, {
            for _ in 0..n {
                if let Some(v) = real_vdso() {
                    acc = acc.wrapping_add(v);
                }
            }
        });
        black(acc);
        report("clock_real_vdso", n, elapsed);

        let n = N_TRAP;
        let mut acc = 0u64;
        let elapsed = best_of!(2, {
            for _ in 0..n {
                if let Some(v) = real_trap() {
                    acc = acc.wrapping_add(v);
                }
            }
        });
        black(acc);
        report("clock_real_trap", n, elapsed);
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
    let payload = [0xA5u8; 64];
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

    let n = 5_000u64;
    // Paired, alternated per-iteration timing.  A QEMU TCG host can change
    // speed by ~10x between 50 ms windows; measuring both variants in the
    // same window and alternating which goes first makes their sums see the
    // same host conditions.
    let mut write8 = u64::MAX;
    let mut writev8 = u64::MAX;
    let mut read8 = u64::MAX;
    let mut readv8 = u64::MAX;
    let mut acc = 0i64;
    for i in 0..n {
        let poll_first = i & 1 == 0;
        if poll_first {
            let t0 = rdtsc();
            for b in &bufs {
                acc = acc.wrapping_add(write(fd, b) as i64);
            }
            acc = acc.wrapping_add(lseek(fd, 0, SEEK_SET) as i64);
            let t1 = rdtsc();
            write8 = write8.min(t1.wrapping_sub(t0));

            if has_iovec {
                let t0 = rdtsc();
                acc = acc.wrapping_add(raw_writev(fd, &iov) as i64);
                acc = acc.wrapping_add(lseek(fd, 0, SEEK_SET) as i64);
                let t1 = rdtsc();
                writev8 = writev8.min(t1.wrapping_sub(t0));
            }
        } else {
            if has_iovec {
                let t0 = rdtsc();
                acc = acc.wrapping_add(raw_writev(fd, &iov) as i64);
                acc = acc.wrapping_add(lseek(fd, 0, SEEK_SET) as i64);
                let t1 = rdtsc();
                writev8 = writev8.min(t1.wrapping_sub(t0));
            }

            let t0 = rdtsc();
            for b in &bufs {
                acc = acc.wrapping_add(write(fd, b) as i64);
            }
            acc = acc.wrapping_add(lseek(fd, 0, SEEK_SET) as i64);
            let t1 = rdtsc();
            write8 = write8.min(t1.wrapping_sub(t0));
        }

        // readv on the same memfd: one 64-byte payload, eight 8-byte vectors.
        if poll_first {
            let t0 = rdtsc();
            acc = acc.wrapping_add(write(fd, &payload) as i64);
            acc = acc.wrapping_add(lseek(fd, 0, SEEK_SET) as i64);
            for b in sink.chunks_mut(8) {
                acc = acc.wrapping_add(read(fd, b) as i64);
            }
            let t1 = rdtsc();
            read8 = read8.min(t1.wrapping_sub(t0));

            if has_iovec {
                let t0 = rdtsc();
                acc = acc.wrapping_add(write(fd, &payload) as i64);
                acc = acc.wrapping_add(lseek(fd, 0, SEEK_SET) as i64);
                acc = acc.wrapping_add(raw_readv(fd, &riov) as i64);
                let t1 = rdtsc();
                readv8 = readv8.min(t1.wrapping_sub(t0));
            }
        } else {
            if has_iovec {
                let t0 = rdtsc();
                acc = acc.wrapping_add(write(fd, &payload) as i64);
                acc = acc.wrapping_add(lseek(fd, 0, SEEK_SET) as i64);
                acc = acc.wrapping_add(raw_readv(fd, &riov) as i64);
                let t1 = rdtsc();
                readv8 = readv8.min(t1.wrapping_sub(t0));
            }

            let t0 = rdtsc();
            acc = acc.wrapping_add(write(fd, &payload) as i64);
            acc = acc.wrapping_add(lseek(fd, 0, SEEK_SET) as i64);
            for b in sink.chunks_mut(8) {
                acc = acc.wrapping_add(read(fd, b) as i64);
            }
            let t1 = rdtsc();
            read8 = read8.min(t1.wrapping_sub(t0));
        }
    }
    black(acc);
    // n=1: the row is a minimum latency, not a sum over the loop.
    report("write8_memfd", 1, write8);
    if has_iovec {
        report("writev8_memfd", 1, writev8);
    }
    report("read8_memfd", 1, read8);
    if has_iovec {
        report("readv8_memfd", 1, readv8);
    }
    close(fd);
}

fn bench_poll() -> bool {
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
    if opened == 0 {
        return false;
    }
    let n = N_POLL;
    let mut set = [PollFd::new(0, POLLIN); 16];
    for i in 0..opened {
        set[i] = PollFd::new(pipes[i][0], POLLIN);
    }
    let h = raw_pollset_register(&set[..opened]);
    let feature = h >= 0;
    diag(
        "bench_poll",
        &[
            ("handle", h as u64),
            ("opened", opened as u64),
            ("feature", feature as u64),
        ],
    );
    let mut rev = [0u16; 16];
    // Alternating rounds, minimum per row: the first syscall loop in a
    // boot pays TCG translation/cache warmup, and a shared host can stall
    // one round for milliseconds.  Six rounds make the minimum comparable
    // across kernels.
    let mut poll_best = u64::MAX;
    let mut reg_best = u64::MAX;
    let mut acc = 0i64;
    for i in 0..n {
        let poll_first = i & 1 == 0;
        if poll_first {
            let t0 = rdtsc();
            acc = acc.wrapping_add(unsafe {
                syscall3(SYS_POLL, pollfds.as_ptr() as usize, opened, 0) as i64
            });
            let t1 = rdtsc();
            poll_best = poll_best.min(t1.wrapping_sub(t0));

            let t0 = rdtsc();
            let r = if feature {
                raw_pollset_wait(h as usize, &mut rev[..opened], 0)
            } else {
                unsafe { syscall3(SYS_POLL, pollfds.as_ptr() as usize, opened, 0) }
            };
            let t1 = rdtsc();
            reg_best = reg_best.min(t1.wrapping_sub(t0));
            acc = acc.wrapping_add(r as i64);
        } else {
            let t0 = rdtsc();
            let r = if feature {
                raw_pollset_wait(h as usize, &mut rev[..opened], 0)
            } else {
                unsafe { syscall3(SYS_POLL, pollfds.as_ptr() as usize, opened, 0) }
            };
            let t1 = rdtsc();
            reg_best = reg_best.min(t1.wrapping_sub(t0));
            acc = acc.wrapping_add(r as i64);

            let t0 = rdtsc();
            acc = acc.wrapping_add(unsafe {
                syscall3(SYS_POLL, pollfds.as_ptr() as usize, opened, 0) as i64
            });
            let t1 = rdtsc();
            poll_best = poll_best.min(t1.wrapping_sub(t0));
        }
    }
    black(acc);
    report("poll16_empty", 1, poll_best);
    report("regpoll16_empty", 1, reg_best);
    if feature {
        raw_pollset_free(h as usize);
    }
    for p in &pipes[..opened] {
        close(p[0] as usize);
        close(p[1] as usize);
    }
    feature
}

/// Registered poll on 64 cheap descriptions (dup'ed memfd entries).
///
/// With empty pipes almost all the time is the same per-descriptor pipe
/// readiness lock on both sides, so the registered path only saves the
/// fd-table refcount pair and the 8-byte copies (a few percent).  A memfd
/// reports readiness from a constant, so this workload isolates what
/// registration actually removes: one fd-table lookup + refcount pair and
/// 16 bytes of user copy-in/out per descriptor.
fn bench_poll_cheap() -> bool {
    let fd = memfd_create(b"abi-probe-poll", 0);
    if fd < 0 {
        return false;
    }
    let base = fd as usize;
    let mut pollfds = [0u8; 64 * 8];
    let mut set = [PollFd::new(0, POLLIN); 64];
    let mut opened = 0usize;
    for i in 0..64 {
        let target = 100 + i;
        if dup2(base, target) < 0 {
            break;
        }
        pollfds[i * 8..i * 8 + 4].copy_from_slice(&(target as i32).to_le_bytes());
        pollfds[i * 8 + 4..i * 8 + 6].copy_from_slice(&(POLLIN as u16).to_le_bytes());
        set[i] = PollFd::new(target as i32, POLLIN);
        opened += 1;
    }
    close(base);
    if opened < 2 {
        for i in 0..opened {
            close(100 + i);
        }
        return false;
    }
    let h = raw_pollset_register(&set[..opened]);
    let feature = h >= 0;
    let mut rev = [0u16; 64];
    let n = 1000u64;
    let mut poll_best = u64::MAX;
    let mut reg_best = u64::MAX;
    let mut acc = 0i64;
    for i in 0..n {
        let poll_first = i & 1 == 0;
        if poll_first {
            let t0 = rdtsc();
            acc = acc.wrapping_add(unsafe {
                syscall3(SYS_POLL, pollfds.as_ptr() as usize, opened, 0) as i64
            });
            let t1 = rdtsc();
            poll_best = poll_best.min(t1.wrapping_sub(t0));

            let t0 = rdtsc();
            let r = if feature {
                raw_pollset_wait(h as usize, &mut rev[..opened], 0)
            } else {
                unsafe { syscall3(SYS_POLL, pollfds.as_ptr() as usize, opened, 0) }
            };
            let t1 = rdtsc();
            reg_best = reg_best.min(t1.wrapping_sub(t0));
            acc = acc.wrapping_add(r as i64);
        } else {
            let t0 = rdtsc();
            let r = if feature {
                raw_pollset_wait(h as usize, &mut rev[..opened], 0)
            } else {
                unsafe { syscall3(SYS_POLL, pollfds.as_ptr() as usize, opened, 0) }
            };
            let t1 = rdtsc();
            reg_best = reg_best.min(t1.wrapping_sub(t0));
            acc = acc.wrapping_add(r as i64);

            let t0 = rdtsc();
            acc = acc.wrapping_add(unsafe {
                syscall3(SYS_POLL, pollfds.as_ptr() as usize, opened, 0) as i64
            });
            let t1 = rdtsc();
            poll_best = poll_best.min(t1.wrapping_sub(t0));
        }
    }
    black(acc);
    report("poll64_cheap", 1, poll_best);
    report("regpoll64_cheap", 1, reg_best);
    diag(
        "bench_poll_cheap",
        &[
            ("handle", h as u64),
            ("opened", opened as u64),
            ("feature", feature as u64),
        ],
    );
    if feature {
        raw_pollset_free(h as usize);
    }
    for i in 0..opened {
        close(100 + i);
    }
    feature
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    // Post-exec/post-spawn modes: the handle must be invalid in a new
    // address space.
    if argc >= 2 {
        if let Some(a1) = unsafe { argv_get(argc, argv, 1) } {
            let exec_mode = a1 == &b"--regpoll-exec"[..];
            let spawn_mode = a1 == &b"--regpoll-child"[..];
            if exec_mode || spawn_mode {
                let handle = unsafe { argv_get(argc, argv, 2) }
                    .and_then(parse_dec)
                    .unwrap_or(0);
                let name = if exec_mode {
                    "regpoll_exec_cleared"
                } else {
                    "regpoll_spawn_isolated"
                };
                return child_mode(name, handle);
            }
        }
    }

    println!("ABI-PROBE start");
    let (v2, v3) = check_vdso();
    let has_clock = check_clock(v2, v3);
    let has_iovec = check_iovec();
    let has_pollset = check_pollset();
    println!(
        "ABI-FEATURE vdso_v2={} vdso_v3={} clock={} iovec={} pollset={}",
        Dec(v2 as i64),
        Dec(v3 as i64),
        Dec(has_clock as i64),
        Dec(has_iovec as i64),
        Dec(has_pollset as i64)
    );
    bench_pid_clock(v2, has_clock);
    bench_iovec(has_iovec);
    bench_memfd(has_iovec);
    let regpoll_feature = bench_poll();
    let _ = bench_poll_cheap();
    let _ = check_pollset_spawn_scope(has_pollset && regpoll_feature);
    // On success this replaces the image and never returns; the exec target
    // prints its own check and the final marker.
    let _ = check_pollset_exec_scope(has_pollset);
    println!("ABI-PROBE done");
    0
}
