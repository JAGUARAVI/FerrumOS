/*
 * Tiny freestanding Linux x86_64 program for the FerrumOS loader tests.
 *
 * It deliberately uses only three syscalls (write, exit, exit_group is not
 * needed) and no libc, so its dependency closure is empty.  The linker script
 * places it at 0x400000, the address that conflicts with the FerrumOS kernel's
 * current .bss and motivates the 4..16 MiB reservation plan.
 *
 * This is a *Linux* ELF.  It executes on a Linux host as a validity check; it
 * does not run on FerrumOS yet.
 */

.section .text.start, "ax"
.global _start
.type _start, @function
_start:
    /* write(1, msg, msg_len) */
    mov $1, %rax
    mov $1, %rdi
    lea msg(%rip), %rsi
    mov $msg_len, %rdx
    syscall

    /* A second write proves the syscall return path is usable. */
    mov $1, %rax
    mov $1, %rdi
    lea msg2(%rip), %rsi
    mov $msg2_len, %rdx
    syscall

    /* exit(0) */
    mov $60, %rax
    xor %rdi, %rdi
    syscall

    /* Unreachable; keeps the disassembler honest if exit ever returns. */
    hlt

.size _start, . - _start

.section .rodata, "a"
msg:
    .ascii "FerrumOS linux ABI fixture: hello from a static Linux ELF at 0x400000\n"
.set msg_len, . - msg
msg2:
    .ascii "fixture: write/exit syscall path complete\n"
.set msg2_len, . - msg2

.section .note.GNU-stack, "", @progbits
