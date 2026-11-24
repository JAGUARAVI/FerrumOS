// probe_pie: native static-PIE (ET_DYN, no PT_INTERP).
//
// The kernel maps this image at USER_IMAGE_BASE and applies its
// R_X86_64_RELATIVE relocations in place.  No interpreter runs and no extra
// syscall is made, so it is the zero-overhead dynamic path.  The probe proves
// relocation by calling through a function pointer stored in .data.rel.ro.
#![no_std]
#![no_main]

include!("../userlib.rs");
include!("probe_common.rs");

static WORK_FN: extern "C" fn(u64) -> u64 = local_work;

fn check(cond: bool, what: &[u8]) -> bool {
    if cond {
        write_all(1, b"NATIVEDYN-OK ");
        write_all(1, what);
        write_all(1, b"\n");
        true
    } else {
        write_all(2, b"NATIVEDYN-FAIL ");
        write_all(2, what);
        write_all(2, b"\n");
        false
    }
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let t_entry = rdtsc();
    let load_tsc = unsafe { auxv_find(argc, argv, AT_FERRUM_LOAD_TSC) }.unwrap_or(0);
    let load_cycles = if load_tsc != 0 {
        t_entry.wrapping_sub(load_tsc)
    } else {
        0
    };
    let kernel_cycles = unsafe { auxv_find(argc, argv, AT_FERRUM_KERNEL_CYCLES) }.unwrap_or(0);
    let fromexec = argc > 1
        && unsafe { argv_get(argc, argv, 1) }
            .map(|a| a == b"fromexec")
            .unwrap_or(false);

    let mut ok = true;
    ok &= check(argc >= 1, b"PIE-STACK");
    let phdr = unsafe { auxv_find(argc, argv, 3) };
    ok &= check(phdr.is_some(), b"PIE-AUXV");
    // The kernel's relocation must have replaced the link-time low address
    // in .data.rel.ro with an absolute pointer into this image.
    ok &= check(WORK_FN as usize > 0x100_0000_0000, b"PIE-RELOC");
    ok &= check(tls_ok(), b"PIE-TLS");

    let v = WORK_FN(5);
    ok &= check(v == 6, b"PIE-CALL");

    let n = 20_000u64;
    let b = bench_calls(WORK_FN, n);
    println!(
        "NATIVEDYN-BENCH pie load_cycles={} kernel_cycles={} call_cyc100={} call_min_cyc100={} calls={} chk={} tsc_hz={}",
        Dec(load_cycles as i64),
        Dec(kernel_cycles as i64),
        Dec(cyc100(&b) as i64),
        Dec(b.min_cyc100 as i64),
        Dec(b.calls as i64),
        Dec(b.acc as i64),
        Dec(tsc_hz() as i64),
    );

    if fromexec {
        write_all(1, b"NATIVEDYN-OK PIE-EXEC\n");
    }

    if ok {
        println!("NATIVEDYN-RESULT PASS pie");
        0
    } else {
        println!("NATIVEDYN-RESULT FAIL pie");
        1
    }
}
