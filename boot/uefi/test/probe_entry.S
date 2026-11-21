/* Entry shim for the test probe: switch to a private stack and hand the
 * BootInfo pointer from RDI to the C verifier. */
    .intel_syntax noprefix
    .section .text.entry, "ax"
    .global _start
_start:
    cli
    cld
    mov     r15, rdi                 /* BootInfo from the loader             */

    /* The loader's flat-binary handoff does not zero NOLOAD .bss (the real
       kernel entry does this itself), so the probe must do it before using
       g_fail and the stack. */
    lea     rdi, [rip + __bss_start]
    lea     rcx, [rip + __bss_end]
    sub     rcx, rdi
    xor     eax, eax
    rep     stosb

    movabs  rsp, offset probe_stack_top
    xor     rbp, rbp
    mov     rdi, r15
    call    probe_main
1:  cli
    hlt
    jmp     1b

    .section .bss
    .balign 16
    .skip 4096
probe_stack_top:
