/*
 * FerrumOS native SDK C/C++ startup.
 *
 * Kernel entry contract (docs/SYSCALL_ABI.md, user/userlib.rs):
 *   RDI = argc, RSI = &argv[0],
 *   RSP -> [argc][argv0..argvN-1][NULL][envp0..envpM-1][NULL][auxv...]
 * The stack copy is authoritative; the registers are only a hint.  The in-tree
 * runtime therefore re-reads argc/argv from RSP, and so does this crt0.
 *
 * The stack is 16-byte aligned at entry modulo the return-address slot the
 * kernel does not push; `and $-16, %rsp` gives the SysV call alignment used by
 * the rest of the runtime.  RBX/RBP/R12-R15 are callee-saved and cleared here
 * so a frame-pointer walk at exit cannot leave userland.
 *
 * `__ferrum_start` never returns: it calls main, then exit().
 */

    .section .text.start, "ax", @progbits
    .globl _start
    .type _start, @function
_start:
    .cfi_startproc
    movq %rsp, %rdi          /* stack copy: [argc][argv...] authoritative */
    xorl %ebp, %ebp
    andq $-16, %rsp
    /* The minimal runtime has no libunwind FDE cache, so there is nothing to
     * register here.  The musl/libc++ runtime has its own crt0
     * (third_party/musl/ferrum/crt0.S) and registers .eh_frame from a
     * constructor, after __libc_start_main has installed the thread pointer. */
    call __ferrum_start
    ud2
    .cfi_endproc
    .size _start, . - _start

/*
 * `__ferrum_crt_enter(argc, argv, envp)` is the C++/C shared entry invoked by
 * __ferrum_start once the stack layout has been decoded.  It exists as a
 * separate symbol so both the assembler stub and future Rust/`no_std`
 * runtimes can call one stable ABI.
 */
    .section .text, "ax", @progbits
    .globl __ferrum_start
    .type __ferrum_start, @function
__ferrum_start:
    .cfi_startproc
    /* RDI = stack pointer copy.  Decode argc/argv/envp per the ABI. */
    movq (%rdi), %rsi        /* argc */
    leaq 8(%rdi), %rdx       /* argv */
    leaq 8(%rdx,%rsi,8), %rcx/* envp = argv + argc + 1 */
    movq %rsi, %rdi          /* argc */
    movq %rdx, %rsi          /* argv */
    movq %rcx, %rdx          /* envp */
    andq $-16, %rsp
    call __ferrum_crt_enter
    ud2
    .cfi_endproc
    .size __ferrum_start, . - __ferrum_start

    .section .note.GNU-stack, "", @progbits
