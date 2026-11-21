// bench: syscall latency (rdtsc), call rate vs uptime, and a brk-backed
// memory bandwidth test.  Integer math only, no allocation, <=8 KiB stack.
//
// Note on the 64 MiB target: docs/SYSCALL_ABI.md caps user VA at
// USER_BASE + 64 MiB while the image is linked at 0x400000 and the stack
// occupies the top of that window, so a flat 64 MiB heap cannot fit.  We ask
// for 64 MiB first and halve until the kernel grants something, reporting the
// size actually obtained.
#![no_std]
#![no_main]

include!("../userlib.rs");

const PID_CALLS: u64 = 200_000;
const WANT_MIB: usize = 64;
const MIN_MIB: usize = 1;
const PAGE: usize = 4096;

#[inline(always)]
fn rdtsc() -> u64 {
    let lo: u32;
    let hi: u32;
    unsafe {
        core::arch::asm!("rdtsc", out("eax") lo, out("edx") hi, options(nostack, preserves_flags));
    }
    ((hi as u64) << 32) | lo as u64
}

/// Store one byte pattern over every page, then read every byte back.
/// `len` must be a multiple of PAGE.
fn touch_and_sum(base: *mut u8, len: usize) -> u64 {
    let mut page = 0usize;
    while page + PAGE <= len {
        unsafe {
            core::ptr::write_bytes(base.add(page), 0xA5, PAGE);
        }
        page += PAGE;
    }
    let mut sum = 0u64;
    let mut i = 0usize;
    while i < len {
        sum = sum.wrapping_add(unsafe { core::ptr::read_volatile(base.add(i)) } as u64);
        i += 1;
    }
    sum
}

/// Top of the safe heap region.  docs/SYSCALL_ABI.md puts the stack at
/// USER_BASE + 0x01000000 with 16 mapped pages and a guard page below, so the
/// guard begins at USER_BASE + 0x00FF0000 - 0x1000.
const SAFE_TOP: usize = (USER_BASE as usize) + 0x00FE_F000;

/// Ask brk for `mib` MiB above the current break.  Returns (base, granted),
/// where `granted` is clamped to page-aligned memory below the stack guard.
fn grow(mib: usize) -> Option<(usize, usize)> {
    let cur = brk(0);
    if cur < 0 {
        return None;
    }
    let base = cur as usize;
    let want = base.checked_add(mib.checked_mul(1024 * 1024)?)?;
    if want >= SAFE_TOP {
        return None;
    }
    let got = brk(want);
    if got < 0 {
        return None;
    }
    let got = got as usize;
    if got <= base {
        return None;
    }
    let top = core::cmp::min(got, SAFE_TOP);
    let usable = top - base;
    let usable = usable & !(PAGE - 1);
    if usable == 0 {
        return None;
    }
    Some((base, usable))
}

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    println!("bench: pid={}", Dec(getpid() as i64));

    // ---- syscall latency -------------------------------------------------
    let t0 = rdtsc();
    let u0 = uptime();
    let mut acc = 0i64;
    for _ in 0..PID_CALLS {
        acc = acc.wrapping_add(getpid() as i64);
    }
    let t1 = rdtsc();
    let u1 = uptime();

    // Keep the accumulator observable so the loop cannot be elided.
    let total = t1.wrapping_sub(t0);
    let per_call_x100 = total.saturating_mul(100) / PID_CALLS;
    let elapsed_ms = u1.saturating_sub(u0);
    print!(
        "bench: getpid {} calls, {} cycles total, {}.{:02} cycles/call, ",
        Dec(PID_CALLS as i64),
        Dec(total as i64),
        Dec((per_call_x100 / 100) as i64),
        Dec((per_call_x100 % 100) as i64)
    );
    if elapsed_ms > 0 {
        let calls_per_sec = PID_CALLS.saturating_mul(1000) / elapsed_ms;
        println!(
            "{} calls/sec ({} ms, chk={})",
            Dec(calls_per_sec as i64),
            Dec(elapsed_ms as i64),
            Dec(acc as i64)
        );
    } else {
        println!("rate unavailable (<1 ms, chk={})", Dec(acc as i64));
    }

    // ---- memory bandwidth over brk --------------------------------------
    let mut mib = WANT_MIB;
    let mut region = None;
    while mib >= MIN_MIB {
        if let Some((base, granted)) = grow(mib) {
            region = Some((base, granted, mib));
            break;
        }
        mib /= 2;
    }

    match region {
        Some((base, granted, asked)) => {
            let granted_mib = granted / (1024 * 1024);
            if granted_mib < asked {
                println!(
                    "bench: brk got {} MiB of {} MiB requested (clamped below the stack guard)",
                    Dec(granted_mib as i64),
                    Dec(asked as i64)
                );
            } else {
                println!(
                    "bench: brk ok base={} size={} MiB",
                    Hex(base as u64),
                    Dec(granted_mib as i64)
                );
            }

            if granted_mib == 0 {
                println!("bench: memory test skipped, only {} bytes came back", Dec(granted as i64));
            } else {
                let m0 = rdtsc();
                let sum = touch_and_sum(base as *mut u8, granted_mib * 1024 * 1024);
                let m1 = rdtsc();
                let mcyc = m1.wrapping_sub(m0);
                let per_mib = mcyc / granted_mib as u64;
                println!(
                    "bench: memory {} MiB write+read, {} cycles, {} cycles/MiB (sum={})",
                    Dec(granted_mib as i64),
                    Dec(mcyc as i64),
                    Dec(per_mib as i64),
                    Hex(sum)
                );
            }
        }
        None => {
            println!("bench: memory test skipped, brk refused every size (>=1 MiB)");
        }
    }

    println!("BENCH OK");
    0
}
