/* FerrumOS 64-bit kernel entry.
 * Loaders enter long mode and jump here with RDI = BootInfo*, paging on.
 * We save bootinfo, zero .bss, initialize SSE, set up the boot stack,
 * and call the Rust kernel.
 */
.intel_syntax noprefix
.section .text.entry, "ax"
.global _start
.type _start, @function
_start:
    cli
    cld
    mov r15, rdi

    /* Clear CR0.EM / CR0.TS, set CR0.MP */
    mov rax, cr0
    and rax, ~((1 << 2) | (1 << 3))
    or rax, (1 << 1)
    mov cr0, rax

    /* CR4.OSFXSR | CR4.OSXMMEXCPT */
    mov rax, cr4
    or rax, (1 << 9) | (1 << 10)
    mov cr4, rax
    fninit

    /* Zero BSS (this includes all static page tables and allocator state). */
    lea rdi, [rip + __bss_start]
    lea rcx, [rip + __bss_end]
    sub rcx, rdi
    xor eax, eax
    rep stosb

    lea rsp, [rip + __stack_top]
    and rsp, -16
    sub rsp, 8
    mov dword ptr [rsp], 0x1f80
    ldmxcsr [rsp]
    add rsp, 8

    mov rdi, r15
    xor ebp, ebp
    call kernel_main

.global halt_forever
halt_forever:
    cli
1:  hlt
    jmp 1b
.size _start, . - _start

/* Naked helper used by the panic path before the scheduler exists. */
.global jump_halt
jump_halt:
    jmp halt_forever
