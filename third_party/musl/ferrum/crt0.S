/*
 * FerrumOS native SDK startup for the musl/libc++ runtime.
 *
 * Same kernel entry contract as lib/crt0.S:
 *   RDI = argc, RSI = &argv[0],
 *   RSP -> [argc][argv0..][NULL][envp0..][NULL][auxv...]
 *
 * The difference is the C runtime underneath: this path enters musl's
 * __libc_start_main (from ferrum/start.c), which initialises the TCB, TLS,
 * stdio, locale and the constructors, then calls main.
 *
 * __ferrum_register_eh_frame is called from a constructor (see
 * ferrum/cxx_frame_register.cpp) rather than here: libunwind's FDE cache is
 * a pthread mutex and must not be touched before __libc_start_main has
 * installed the thread pointer.
 */
    .section .text.start, "ax", @progbits
    .globl _start
    .type _start, @function
_start:
    .cfi_startproc
    movq %rsp, %rdi
    xorl %ebp, %ebp
    andq $-16, %rsp
    call __ferrum_musl_start
    ud2
    .cfi_endproc
    .size _start, . - _start

    .section .note.GNU-stack, "", @progbits
