// probe_static: static ET_EXEC baseline for the dynamic-link benchmark.
//
// Same TLS/auxv/call measurements as the shared-object probe, but no DSO and
// no loader.  Also acts as the static -> dynamic exec test (`exec-dyn`).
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

    let mut ok = true;
    ok &= check(argc >= 1, b"STATIC-STACK");
    ok &= check(tls_ok(), b"STATIC-TLS");
    let phdr = unsafe { auxv_find(argc, argv, 3) };
    ok &= check(phdr.is_none(), b"STATIC-AUXV");

    // Indirect call through relocated read-only data: on a static ET_EXEC the
    // pointer is link-time absolute, so the check also proves the historical
    // layout still works.
    let v = WORK_FN(5);
    ok &= check(v == 6, b"STATIC-CALL");

    let n = 20_000u64;
    let b = bench_calls(WORK_FN, n);
    println!(
        "NATIVEDYN-BENCH static load_cycles={} kernel_cycles={} call_cyc100={} call_min_cyc100={} calls={} chk={} tsc_hz={}",
        Dec(load_cycles as i64),
        Dec(kernel_cycles as i64),
        Dec(cyc100(&b) as i64),
        Dec(b.min_cyc100 as i64),
        Dec(b.calls as i64),
        Dec(b.acc as i64),
        Dec(tsc_hz() as i64),
    );

    if argc > 1 {
        if let Some(a) = unsafe { argv_get(argc, argv, 1) } {
            if a == b"exec-dyn" {
                write_all(1, b"NATIVEDYN-OK STATIC-EXEC-DYN\n");
                let path = b"/disk/bin/dynhello";
                let args: [&[u8]; 2] = [b"/disk/bin/dynhello", b"noexec"];
                let r = unsafe { exec_native(path, &args) };
                println!("NATIVEDYN-FAIL EXEC code={}", Dec(r as i64));
                return 1;
            }
        }
    }

    if ok {
        println!("NATIVEDYN-RESULT PASS static");
        0
    } else {
        println!("NATIVEDYN-RESULT FAIL static");
        1
    }
}
