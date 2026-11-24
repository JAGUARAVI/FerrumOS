// probe_dyn: native dynamically linked executable.
//
// Linked with -pie against libferrumdemo.so and /bin/ld-ferrum as PT_INTERP.
// The kernel maps this image at USER_DYN_BASE, maps the loader at 4 MiB and
// hands over through the startup page.  The loader maps the DSO, resolves
// symbols in both directions and jumps here.
#![no_std]
#![no_main]

include!("../userlib.rs");
include!("probe_common.rs");

extern "C" {
    fn demo_counter_add(x: u64) -> u64;
    fn demo_counter_get() -> u64;
    fn demo_text_ptr() -> *const u8;
    fn demo_text_len() -> u64;
    fn demo_callback_sum(v: u64) -> u64;
    fn demo_callback_plt(v: u64) -> u64;
}

// A real PLT call: Rust emits GOT-indirect calls for extern "C", so this
// assembly wrapper forces the linker to create a JUMP_SLOT entry.  Eager
// binding patches it at load; lazy binding resolves it on first call through
// native_lazy_resolver.
core::arch::global_asm!(
    ".intel_syntax noprefix",
    ".section .text, \"ax\"",
    ".global call_add_plt",
    ".type call_add_plt, @function",
    "call_add_plt:",
    "jmp demo_counter_add@PLT",
    ".size call_add_plt, . - call_add_plt",
    ".att_syntax prefix",
);

extern "C" {
    fn call_add_plt(x: u64) -> u64;
    /// 64 calls to demo_counter_add@PLT per batch; returns
    /// (acc in low u64, minimum batch cycles in high u64).
    fn plt_batch_bench(batches: u64) -> u128;
}

core::arch::global_asm!(
    ".intel_syntax noprefix",
    ".section .text, \"ax\"",
    ".global plt_batch_bench",
    ".type plt_batch_bench, @function",
    "plt_batch_bench:",
    "push rbx",
    "push r12",
    "push r13",
    "push r14",
    "push r15",
    "mov r12, rdi",
    "mov r14, -1",
    "xor r15, r15",
    "1:",
    "rdtsc",
    "shl rdx, 32",
    "or rax, rdx",
    "mov r13, rax",
    "mov ebx, 64",
    "2:",
    "mov edi, 1",
    "call demo_counter_add@PLT",
    "add r15, rax",
    "dec ebx",
    "jnz 2b",
    "rdtsc",
    "shl rdx, 32",
    "or rax, rdx",
    "sub rax, r13",
    "cmp rax, r14",
    "cmovb r14, rax",
    "dec r12",
    "jnz 1b",
    "mov rax, r15",
    "mov rdx, r14",
    "pop r15",
    "pop r14",
    "pop r13",
    "pop r12",
    "pop rbx",
    "ret",
    ".size plt_batch_bench, . - plt_batch_bench",
    ".att_syntax prefix",
);

#[no_mangle]
pub extern "C" fn dyn_probe_callback(x: u64) -> u64 {
    // Called from the shared library through its own PLT.
    x.wrapping_mul(3).wrapping_add(7)
}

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

fn check_eq(got: u64, want: u64, what: &[u8]) -> bool {
    if got == want {
        check(true, what)
    } else {
        write_all(2, b"NATIVEDYN-FAIL ");
        write_all(2, what);
        println!(" got={} want={}", Dec(got as i64), Dec(want as i64));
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
    let mut arg1: &[u8] = b"";
    if argc > 1 {
        if let Some(a) = unsafe { argv_get(argc, argv, 1) } {
            arg1 = a;
        }
    }
    let lazy = arg1 == b"lazy";
    let do_exec = arg1 == b"exec";

    let mut ok = true;
    ok &= check(argc >= 1, b"DYN-STACK");
    let phdr = unsafe { auxv_find(argc, argv, 3) };
    ok &= check(phdr.is_some(), b"DYN-AUXV");
    ok &= check(tls_ok(), b"DYN-TLS");

    // First PLT call: this is the lazy-binding resolution point when the
    // loader ran with binding=lazy (argv[1] == "lazy").
    let tp0 = rdtsc();
    let first = unsafe { call_add_plt(1) };
    let tp1 = rdtsc();
    ok &= check_eq(first, 4, b"DYN-PLT");

    let a = unsafe { demo_counter_add(4) };
    ok &= check_eq(a, 8, b"DYN-LIB");
    let g = unsafe { demo_counter_get() };
    ok &= check_eq(g, 8, b"DYN-DATA");

    let bytes = unsafe {
        core::slice::from_raw_parts(demo_text_ptr(), demo_text_len() as usize)
    };
    ok &= check(bytes == b"native-shared-library", b"DYN-RODATA");

    // Two-way resolution: the DSO calls dyn_probe_callback through its PLT,
    // which the loader resolves against the executable's dynamic symbols.
    let cb = unsafe { demo_callback_sum(5) };
    ok &= check_eq(cb, 30, b"DYN-CALLBACK");
    let cb2 = unsafe { demo_callback_plt(7) };
    ok &= check_eq(cb2, 28, b"DYN-CALLBACK-PLT");

    let n = 20_000u64;
    let got_bench = bench_calls(demo_counter_add, n);
    let plt = unsafe { plt_batch_bench(n / 64) };
    let plt_acc = plt as u64;
    let plt_min = (plt >> 64) as u64;
    println!(
        "NATIVEDYN-BENCH dyn binding={} load_cycles={} kernel_cycles={} call_cyc100={} call_min_cyc100={} plt_min_cyc100={} first_plt_cycles={} chk={} tsc_hz={}",
        if lazy { "lazy" } else { "eager" },
        Dec(load_cycles as i64),
        Dec(kernel_cycles as i64),
        Dec(cyc100(&got_bench) as i64),
        Dec(got_bench.min_cyc100 as i64),
        Dec((plt_min.saturating_mul(100) / 64) as i64),
        Dec(tp1.wrapping_sub(tp0) as i64),
        Dec(got_bench.acc.wrapping_add(plt_acc) as i64),
        Dec(tsc_hz() as i64),
    );

    if do_exec {
        write_all(1, b"NATIVEDYN-OK DYN-EXEC\n");
        let path = b"/disk/bin/piehello";
        let args: [&[u8]; 2] = [b"/disk/bin/piehello", b"fromexec"];
        let r = unsafe { exec_native(path, &args) };
        println!("NATIVEDYN-FAIL EXEC code={}", Dec(r as i64));
        return 1;
    }

    if ok {
        println!("NATIVEDYN-RESULT PASS dyn");
        0
    } else {
        println!("NATIVEDYN-RESULT FAIL dyn");
        1
    }
}
