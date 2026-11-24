// ffs2_write_probe: native-ABI (int 0x80) FerrumFS2 write latency probe.
//
// Every native write(2) is copied to the VFS in 2048-byte chunks, and each
// chunk is one FFS2 COW commit, so these rows measure the exact hot path the
// storage stream targets:
//
//   nw1    - 1-byte write          (1 commit: commit floor)
//   nw2k   - 2048-byte write       (1 commit: the native chunk size)
//   nw64k  - 65536-byte write      (32 commits: 32 chunk transactions)
//
// Cycles come from rdtsc in user mode; each row prints right after its timed
// region so the harness can also measure host wall time per row.
#![no_std]
#![no_main]

include!("../../user/userlib.rs");

const BIG: usize = 65536;
const MID: usize = 2048;

static mut BUF: [u8; BIG] = [0; BIG];

#[inline(always)]
fn rdtsc() -> u64 {
    let lo: u32;
    let hi: u32;
    unsafe {
        core::arch::asm!("rdtsc", out("eax") lo, out("edx") hi, options(nostack, preserves_flags));
    }
    ((hi as u64) << 32) | lo as u64
}

fn report(name: &[u8], len: usize, n: usize, cycles: u64) {
    print!("FFS2PERF-NATIVE ");
    write_all(1, name);
    println!(
        " bytes={} n={} total_cyc={} per_cyc={}",
        Dec(len as i64),
        Dec(n as i64),
        Dec(cycles as i64),
        Dec((cycles / n as u64) as i64)
    );
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let path: &[u8] = b"/disk/ffs2perf-native.bin";
    let only = unsafe { argv_get(argc, argv, 1) }.unwrap_or(b"all");
    let scale = unsafe { argv_get(argc, argv, 2) }
        .and_then(|s| core::str::from_utf8(s).ok())
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(1)
        .max(1);
    let buf = unsafe { &mut *core::ptr::addr_of_mut!(BUF) };
    let mut i = 0usize;
    while i < BIG {
        buf[i] = (i * 31 + 7) as u8;
        i += 1;
    }
    let _ = unlink(path);

    for &(name, len, n) in &[
        (&b"nw1"[..], 1usize, 30 * scale),
        (&b"nw2k"[..], MID, 30 * scale),
        (&b"nw64k"[..], BIG, 10 * scale),
    ] {
        if only != b"all" && only != name {
            continue;
        }
        let fd = open(path, O_WRONLY | O_CREAT | O_TRUNC);
        if fd < 0 {
            println!("FFS2PERF-NATIVE open-failed");
            return 1;
        }
        let fd = fd as usize;
        let t0 = rdtsc();
        let mut done = 0usize;
        while done < n {
            let r = write(fd, &buf[..len]);
            if r != len as isize {
                println!("FFS2PERF-NATIVE write-failed");
                let _ = close(fd);
                return 1;
            }
            done += 1;
        }
        let cycles = rdtsc().wrapping_sub(t0);
        let _ = close(fd);
        report(name, len, n, cycles);
    }
    0
}
