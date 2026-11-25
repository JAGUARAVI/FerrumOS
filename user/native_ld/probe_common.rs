// Shared probe helpers for the native dynamic-linking tests.
//
// Included after user/userlib.rs.  Every probe has its own .tdata canary and
// its own local call target so the static, static-PIE and dynamic paths are
// exercised by the same measurement code.

pub const AT_FERRUM_LOAD_TSC: u64 = 0x4653_0001;
pub const AT_FERRUM_KERNEL_CYCLES: u64 = 0x4653_0002;

#[inline(always)]
pub fn rdtsc() -> u64 {
    let lo: u32;
    let hi: u32;
    unsafe {
        core::arch::asm!("rdtsc", out("eax") lo, out("edx") hi, options(nostack, preserves_flags));
    }
    ((hi as u64) << 32) | lo as u64
}

/// Walk [argc][argv...][NULL][envp...][NULL][auxv...] from the entry stack.
pub unsafe fn auxv_find(argc: usize, argv: *const *const u8, tag: u64) -> Option<u64> {
    let envp = argv.add(argc + 1);
    let mut p = envp;
    let mut n = 0usize;
    while n < 64 {
        if core::ptr::read_volatile(p).is_null() {
            break;
        }
        p = p.add(1);
        n += 1;
    }
    if n == 64 || !core::ptr::read_volatile(p).is_null() {
        return None;
    }
    p = p.add(1);
    let a = p as *const u64;
    for i in 0..32 {
        let t = core::ptr::read_volatile(a.add(i * 2));
        let v = core::ptr::read_volatile(a.add(i * 2 + 1));
        if t == 0 {
            return None;
        }
        if t == tag {
            return Some(v);
        }
    }
    None
}

// A TLS canary in .tdata.  The linker emits a PT_TLS segment and resolves
// @TPOFF against the block size; the kernel places the block so TP points at
// the TCB that follows it (x86_64 variant II).  A wrong PT_TLS layout or a
// wrong FS.base produces a visible mismatch, not a silent pass.
//
// Two access shapes are tested because compilers emit both:
//   * `fs:[sym@TPOFF]`              -- one instruction, no TCB access;
//   * `mov %fs:0, %rcx; mov (%rcx,%rax)` -- reads the thread pointer from the
//     first TCB word and adds a negative @TPOFF.  This shape only works when
//     the TCB page is mapped and `%fs:0` holds TP; the SDK's clang large-code-
//     model TLS sample found the kernel leaving that page unmapped, so the
//     regression is checked here for the in-tree runtime too.
core::arch::global_asm!(
    ".section .tdata,\"awT\",@progbits",
    ".global dyn_tls_canary",
    ".type dyn_tls_canary, @object",
    ".size dyn_tls_canary, 8",
    "dyn_tls_canary:",
    ".quad 0x1122334455667788",
    ".text",
    ".global dyn_tls_read",
    ".type dyn_tls_read, @function",
    "dyn_tls_read:",
    "mov rax, qword ptr fs:[dyn_tls_canary@TPOFF]",
    "ret",
    ".size dyn_tls_read, . - dyn_tls_read",
    // TCB-indirect read: materialise TP from %fs:0 and add the negative
    // offset, exactly like clang's large code model.
    ".global dyn_tls_read_tcb",
    ".type dyn_tls_read_tcb, @function",
    "dyn_tls_read_tcb:",
    "mov rcx, qword ptr fs:[0]",
    "mov rax, rcx",
    "lea rax, [rax + dyn_tls_canary@TPOFF]",
    "mov rax, qword ptr [rax]",
    "ret",
    ".size dyn_tls_read_tcb, . - dyn_tls_read_tcb",
);

extern "C" {
    fn dyn_tls_read() -> u64;
    fn dyn_tls_read_tcb() -> u64;
}

pub fn tls_ok() -> bool {
    unsafe {
        dyn_tls_read() == 0x1122334455667788
            && dyn_tls_read_tcb() == 0x1122334455667788
    }
}

#[inline(never)]
pub extern "C" fn local_work(x: u64) -> u64 {
    // The same shape as the shared library's demo_counter_add, but without a
    // shared object: the static/static-PIE baseline for the call benchmark.
    static mut ACC: u64 = 1;
    unsafe {
        ACC = ACC.wrapping_add(x);
        ACC
    }
}

pub struct Bench {
    pub cycles: u64,
    /// Minimum cycles for one 64-call batch, scaled to 100 calls.  A host
    /// preemption can only raise a batch, so the minimum is the robust
    /// TCG-friendly lower bound; the total/mean are still reported.
    pub min_cyc100: u64,
    pub calls: u64,
    pub acc: u64,
}

pub fn bench_calls(f: unsafe extern "C" fn(u64) -> u64, n: u64) -> Bench {
    const BATCH: u64 = 64;
    let mut acc = 0u64;
    let t0 = rdtsc();
    let mut min_batch = u64::MAX;
    let mut done = 0u64;
    while done + BATCH <= n {
        let b0 = rdtsc();
        let mut k = 0u64;
        while k < BATCH {
            acc = acc.wrapping_add(unsafe { f(1) });
            k += 1;
        }
        let b1 = rdtsc();
        if b1.wrapping_sub(b0) < min_batch {
            min_batch = b1.wrapping_sub(b0);
        }
        done += BATCH;
    }
    let t1 = rdtsc();
    let min_cyc100 = if min_batch == u64::MAX {
        0
    } else {
        min_batch.saturating_mul(100) / BATCH
    };
    Bench { cycles: t1.wrapping_sub(t0), min_cyc100, calls: done, acc }
}

pub fn cyc100(b: &Bench) -> u64 {
    if b.calls == 0 {
        return 0;
    }
    b.cycles.saturating_mul(100) / b.calls
}

/// `SYS_EXEC` through userlib's existing request types.  No new userlib
/// export is needed for the dynamic tests.
pub unsafe fn exec_native(path: &[u8], args: &[&[u8]]) -> isize {
    let mut strs = [ExecString { ptr: 0, len: 0 }; 8];
    if args.len() > strs.len() {
        return -1;
    }
    for i in 0..args.len() {
        strs[i] = ExecString {
            ptr: args[i].as_ptr() as usize,
            len: args[i].len(),
        };
    }
    let req = ExecReq {
        path_ptr: path.as_ptr() as usize,
        path_len: path.len(),
        argv_ptr: strs.as_ptr() as usize,
        argc: args.len(),
        envp_ptr: 0,
        envc: 0,
        flags: 0,
    };
    syscall1(SYS_EXEC, &req as *const ExecReq as usize)
}
