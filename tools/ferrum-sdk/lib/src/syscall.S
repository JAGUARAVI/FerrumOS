/*
 * FerrumOS native ABI v2 syscall entry points.
 *
 * C prototypes in <ferrum/abi.h>:
 *   long ferrum_syscallN(long nr, long a1, ... aN);
 *
 * Register mapping for the `syscall` instruction:
 *   RAX = number, RDI/RSI/RDX/R10/R8/R9 = arguments, RAX = result.
 * The CPU clobbers RCX (return RIP) and R11 (RFLAGS).  Everything else,
 * including the callee-saved registers, is preserved by the kernel's native
 * entry path, so these stubs need no extra saving.
 *
 * A native task cannot reach the Linux table through this instruction: the
 * kernel checks `Task.abi` at the entry and returns ENOSYS on mismatch.
 */

    .section .text, "ax", @progbits

/* A distinct marker string keeps the "this binary uses the native ABI"
 * evidence visible to `strings`/the ELF guard (see elfguard.py). */
    .section .ferrum_abi_marker, "a", @progbits
    .globl __ferrum_native_abi_marker
__ferrum_native_abi_marker:
    .asciz "FERRUMOS-NATIVE-ABI-V2"
    .size __ferrum_native_abi_marker, . - __ferrum_native_abi_marker

    .section .text, "ax", @progbits

    .globl ferrum_syscall0
    .type ferrum_syscall0, @function
ferrum_syscall0:
    movq %rdi, %rax
    syscall
    ret
    .size ferrum_syscall0, . - ferrum_syscall0

    .globl ferrum_syscall1
    .type ferrum_syscall1, @function
ferrum_syscall1:
    movq %rdi, %rax
    movq %rsi, %rdi
    syscall
    ret
    .size ferrum_syscall1, . - ferrum_syscall1

    .globl ferrum_syscall2
    .type ferrum_syscall2, @function
ferrum_syscall2:
    movq %rdi, %rax
    movq %rsi, %rdi
    movq %rdx, %rsi
    syscall
    ret
    .size ferrum_syscall2, . - ferrum_syscall2

    .globl ferrum_syscall3
    .type ferrum_syscall3, @function
ferrum_syscall3:
    movq %rdi, %rax
    movq %rsi, %rdi
    movq %rdx, %rsi
    movq %rcx, %rdx
    syscall
    ret
    .size ferrum_syscall3, . - ferrum_syscall3

    .globl ferrum_syscall4
    .type ferrum_syscall4, @function
ferrum_syscall4:
    movq %rdi, %rax
    movq %rsi, %rdi
    movq %rdx, %rsi
    movq %rcx, %rdx
    movq %r8, %r10
    syscall
    ret
    .size ferrum_syscall4, . - ferrum_syscall4

    .globl ferrum_syscall5
    .type ferrum_syscall5, @function
ferrum_syscall5:
    movq %rdi, %rax
    movq %rsi, %rdi
    movq %rdx, %rsi
    movq %rcx, %rdx
    movq %r8, %r10
    movq %r9, %r8
    syscall
    ret
    .size ferrum_syscall5, . - ferrum_syscall5

    .globl ferrum_syscall6
    .type ferrum_syscall6, @function
ferrum_syscall6:
    movq %rdi, %rax
    movq %rsi, %rdi
    movq %rdx, %rsi
    movq %rcx, %rdx
    movq %r8, %r10
    movq %r9, %r8
    movq 8(%rsp), %r9
    syscall
    ret
    .size ferrum_syscall6, . - ferrum_syscall6

    .section .note.GNU-stack, "", @progbits
