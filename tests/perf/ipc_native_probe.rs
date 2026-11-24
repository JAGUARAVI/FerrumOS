// ipc-native-probe: native-ABI IPC and file-I/O throughput probe.
//
// The same binary is booted on a baseline kernel and on a candidate kernel so
// every row is measured with identical code and the ratio is within-boot
// hardware (QEMU/TCG).  Output is parsed by tests/perf/ipc_perf.py:
//
//   IPCPERF native <name> n=<iterations> cycles=<total> bytes=<payload>
//
// Nothing here allocates on the kernel side implicitly: the 1 MiB scratch
// buffer comes from the native `mmap` arena.
#![no_std]
#![no_main]

include!("../../user/userlib.rs");

const PIPE_ITERS: u64 = 2_000;
const FILE_MIB: usize = 1;
const READ_CHUNK: usize = 64 * 1024;

#[inline(always)]
fn rdtsc() -> u64 {
    let lo: u32;
    let hi: u32;
    unsafe {
        core::arch::asm!("rdtsc", out("eax") lo, out("edx") hi, options(nostack, preserves_flags));
    }
    ((hi as u64) << 32) | lo as u64
}

#[inline(always)]
fn black(v: u64) {
    unsafe { core::ptr::read_volatile(&v as *const u64) };
}

fn report(name: &str, n: u64, cycles: u64, bytes: u64) {
    println!(
        "IPCPERF native {} n={} cycles={} bytes={}",
        name,
        Dec(n as i64),
        Dec(cycles as i64),
        Dec(bytes as i64)
    );
}

fn bench_pipe(buf: &mut [u8]) {
    let mut fds = [0i32; 2];
    if pipe(&mut fds) < 0 {
        println!("IPCPERF native pipe_ring n=0 cycles=0 bytes=0 error=pipe");
        return;
    }
    // Pipe capacity is 4096 bytes, so one full write followed by one full read
    // never blocks and measures the ring copy plus wake bookkeeping.
    let n = PIPE_ITERS;
    let chunk = 4096usize;
    for b in buf[..chunk].iter_mut() {
        *b = 0x5a;
    }
    let mut acc = 0u64;
    let t0 = rdtsc();
    for _ in 0..n {
        let w = write(fds[1] as usize, &buf[..chunk]);
        let mut got = 0usize;
        while got < chunk {
            let r = read(fds[0] as usize, &mut buf[got..chunk]);
            if r <= 0 {
                break;
            }
            got += r as usize;
        }
        if w != chunk as isize || got != chunk {
            acc = acc.wrapping_add(1);
        }
        acc = acc.wrapping_add(buf[0] as u64);
    }
    let elapsed = rdtsc().wrapping_sub(t0);
    black(acc);
    report("pipe_ring", n, elapsed, (n * chunk as u64) * 2);
    close(fds[0] as usize);
    close(fds[1] as usize);
}

fn bench_memfd(buf: &mut [u8]) {
    let fd = memfd_create(b"ipc-native", 0);
    if fd < 0 {
        report("memfd_write_1m", 0, 0, 0);
        report("memfd_read_1m", 0, 0, 0);
        return;
    }
    let fd = fd as usize;
    let len = FILE_MIB * 1024 * 1024;
    for b in buf[..len].iter_mut() {
        *b = 0xa5;
    }

    let t0 = rdtsc();
    let mut done = 0usize;
    let mut calls = 0u64;
    while done < len {
        let w = write(fd, &buf[done..len]);
        calls += 1;
        if w <= 0 {
            break;
        }
        done += w as usize;
    }
    let write_cyc = rdtsc().wrapping_sub(t0);
    report("memfd_write_1m", calls, write_cyc, done as u64);
    println!("IPCPERF-native-check memfd_write={}", Dec(done as i64));

    if lseek(fd as usize, 0, SEEK_SET) < 0 {
        report("memfd_read_1m", 0, 0, 0);
        return;
    }
    let mut got = 0usize;
    let mut calls = 0u64;
    let t0 = rdtsc();
    while got < len {
        let want = (len - got).min(READ_CHUNK);
        let n = read(fd, &mut buf[got..got + want]);
        calls += 1;
        if n <= 0 {
            break;
        }
        got += n as usize;
    }
    let read_cyc = rdtsc().wrapping_sub(t0);
    report("memfd_read_1m", calls, read_cyc, got as u64);
    println!("IPCPERF-native-check memfd_read={}", Dec(got as i64));
    close(fd);
}

fn bench_file(buf: &mut [u8]) {
    let path: &[u8] = b"/tmp/ipc-native.bin";
    let _ = unlink(path);
    let fd = open(path, O_CREAT | O_TRUNC | O_RDWR);
    if fd < 0 {
        report("file_write_1m", 0, 0, 0);
        report("file_read_1m", 0, 0, 0);
        return;
    }
    let fd = fd as usize;
    let len = FILE_MIB * 1024 * 1024;
    for b in buf[..len].iter_mut() {
        *b = 0x3c;
    }

    let t0 = rdtsc();
    let mut done = 0usize;
    let mut calls = 0u64;
    while done < len {
        let w = write(fd, &buf[done..len]);
        calls += 1;
        if w <= 0 {
            break;
        }
        done += w as usize;
    }
    let write_cyc = rdtsc().wrapping_sub(t0);
    report("file_write_1m", calls, write_cyc, done as u64);
    println!("IPCPERF-native-check file_write={}", Dec(done as i64));

    if lseek(fd, 0, SEEK_SET) < 0 {
        report("file_read_1m", 0, 0, 0);
        close(fd);
        return;
    }
    let mut got = 0usize;
    let mut calls = 0u64;
    let t0 = rdtsc();
    while got < len {
        let want = (len - got).min(READ_CHUNK);
        let n = read(fd, &mut buf[got..got + want]);
        calls += 1;
        if n <= 0 {
            break;
        }
        got += n as usize;
    }
    let read_cyc = rdtsc().wrapping_sub(t0);
    report("file_read_1m", calls, read_cyc, got as u64);
    println!("IPCPERF-native-check file_read={}", Dec(got as i64));
    close(fd);
    let _ = unlink(path);
}

/// Within-boot feature A/B: same 64 KiB payload, one large request versus the
/// old small-request pattern.  Both rows run on both kernels, so host-speed
/// drift cancels in `2k_pattern / 64k_request`.
fn bench_file_pair(buf: &mut [u8]) {
    const TOTAL: usize = 64 * 1024;
    let big_path: &[u8] = b"/tmp/ipc-pair64.bin";
    let small_path: &[u8] = b"/tmp/ipc-pair2k.bin";
    let _ = unlink(big_path);
    let _ = unlink(small_path);
    for b in buf[..TOTAL].iter_mut() {
        *b = 0x6b;
    }

    // One 64 KiB write, then a read loop that asks for 64 KiB each time (the
    // baseline kernel returns 512-byte short reads, the candidate 64 KiB).
    if let Ok(fd) = {
        let f = open(big_path, O_CREAT | O_TRUNC | O_RDWR);
        if f < 0 { Err(()) } else { Ok(f as usize) }
    } {
        let t0 = rdtsc();
        let w = write(fd, &buf[..TOTAL]);
        let dt = rdtsc().wrapping_sub(t0);
        report("file_write_64k_1call", 1, dt, w.max(0) as u64);
        let _ = lseek(fd, 0, SEEK_SET);
        let mut got = 0usize;
        let mut calls = 0u64;
        let t0 = rdtsc();
        while got < TOTAL {
            let n = read(fd, &mut buf[got..TOTAL]);
            calls += 1;
            if n <= 0 {
                break;
            }
            got += n as usize;
        }
        let dt = rdtsc().wrapping_sub(t0);
        report("file_read_64k_loop", calls, dt, got as u64);
        close(fd);
    } else {
        report("file_write_64k_1call", 0, 0, 0);
        report("file_read_64k_loop", 0, 0, 0);
    }

    // The old native shape: 32 x 2 KiB writes and 128 x 512-byte reads.
    if let Ok(fd) = {
        let f = open(small_path, O_CREAT | O_TRUNC | O_RDWR);
        if f < 0 { Err(()) } else { Ok(f as usize) }
    } {
        let mut sent = 0usize;
        let mut calls = 0u64;
        let t0 = rdtsc();
        while sent < TOTAL {
            let n = write(fd, &buf[sent..sent + 2048]);
            calls += 1;
            if n <= 0 {
                break;
            }
            sent += n as usize;
        }
        let dt = rdtsc().wrapping_sub(t0);
        report("file_write_2k_pattern", calls, dt, sent as u64);
        let _ = lseek(fd, 0, SEEK_SET);
        let mut got = 0usize;
        let mut calls = 0u64;
        let t0 = rdtsc();
        while got < TOTAL {
            let n = read(fd, &mut buf[got..got + 512]);
            calls += 1;
            if n <= 0 {
                break;
            }
            got += n as usize;
        }
        let dt = rdtsc().wrapping_sub(t0);
        report("file_read_512_pattern", calls, dt, got as u64);
        close(fd);
    } else {
        report("file_write_2k_pattern", 0, 0, 0);
        report("file_read_512_pattern", 0, 0, 0);
    }
    let _ = unlink(big_path);
    let _ = unlink(small_path);
}

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    println!("IPCPERF native start");
    let area = mmap(2 * 1024 * 1024, PROT_READ | PROT_WRITE);
    if area < 0 {
        println!("IPCPERF native abort mmap");
        return 1;
    }
    let base = area as usize;
    let buf = unsafe { core::slice::from_raw_parts_mut(base as *mut u8, 2 * 1024 * 1024) };
    bench_pipe(buf);
    bench_memfd(buf);
    bench_file(buf);
    bench_file_pair(buf);
    println!("IPCPERF native done");
    0
}
