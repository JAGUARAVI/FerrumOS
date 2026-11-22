.intel_syntax noprefix
.section .text, "ax"

/* Clear AC only when the CPU implements SMAP: CLAC is #UD on CPUs without
 * it.  SMAP_ACTIVE is set once in vmm::init after CPUID/CR4 setup, so the
 * check is safe on every boot path before that point (it reads 0). */
.macro CLAC_IF_SMAP
    cmp byte ptr [rip + SMAP_ACTIVE], 0
    je 9f
    clac
9:
.endm

.macro ISR_NOERR n
.global isr\n
.type isr\n, @function
isr\n:
    push 0
    push \n
    jmp isr_common
.endm

.macro ISR_ERR n
.global isr\n
.type isr\n, @function
isr\n:
    push \n
    jmp isr_common
.endm

ISR_NOERR 0
ISR_NOERR 1
ISR_NOERR 2
ISR_NOERR 3
ISR_NOERR 4
ISR_NOERR 5
ISR_NOERR 6
ISR_NOERR 7
ISR_ERR   8
ISR_NOERR 9
ISR_ERR   10
ISR_ERR   11
ISR_ERR   12
ISR_ERR   13
ISR_ERR   14
ISR_NOERR 15
ISR_NOERR 16
ISR_ERR   17
ISR_NOERR 18
ISR_NOERR 19
ISR_NOERR 20
ISR_ERR   21
ISR_NOERR 22
ISR_NOERR 23
ISR_NOERR 24
ISR_NOERR 25
ISR_NOERR 26
ISR_NOERR 27
ISR_NOERR 28
ISR_ERR   29
ISR_ERR   30
ISR_NOERR 31
ISR_NOERR 32
ISR_NOERR 33
ISR_NOERR 34
ISR_NOERR 35
ISR_NOERR 36
ISR_NOERR 37
ISR_NOERR 38
ISR_NOERR 39
ISR_NOERR 40
ISR_NOERR 41
ISR_NOERR 42
ISR_NOERR 43
ISR_NOERR 44
ISR_NOERR 45
ISR_NOERR 46
ISR_NOERR 47

/* Native ABI trap entry (int 0x80).
 *
 * This does NOT go through isr_common/interrupt_dispatch: the native ABI
 * promises that every register except rax survives a syscall, and SysV
 * already makes the compiler preserve rbx/rbp/r12-r15 across the Rust call.
 * Saving the nine caller-saved registers plus the hardware frame is enough.
 *
 * Stack layout after the pushes (rsp = T):
 *   T+0  rax (syscall nr)      T+8  rcx
 *   T+16 rdx                   T+24 rsi
 *   T+32 rdi                   T+40 r8
 *   T+48 r9                    T+56 r10
 *   T+64 r11                   T+72 rip
 *   T+80 cs                    T+88 rflags
 *   T+96 rsp                   T+104 ss
 *
 * The kernel stack top (TSS.rsp0) is 16-byte aligned, the CPU pushes five
 * qwords and we push nine: rsp is 16-byte aligned at the `call`, exactly what
 * SysV requires. */
.global isr128
.type isr128, @function
isr128:
    CLAC_IF_SMAP
    push r11
    push r10
    push r9
    push r8
    push rdi
    push rsi
    push rdx
    push rcx
    push rax

    /* int 0x80 from ring 0 (should not happen) still has to return safely;
       the hardware frame has only three qwords in that case. */
    test byte ptr [rsp + 80], 3
    jz 1f
    swapgs

    /* dispatch_native(nr, a, b, c, d, e, &rip, &rsp, &rflags)
     *
     * The three frame-slot pointers let SYS_EXEC rewrite the return target
     * in place.  They are kernel stack addresses and survive the CR3 switch
     * because the kernel stack is identity mapped in every address space.
     * Three stack arguments keep rsp 16-byte aligned at the call. */
    mov rdi, rax
    mov rsi, [rsp + 32]
    mov rdx, [rsp + 24]
    mov rcx, [rsp + 16]
    mov r8,  [rsp + 56]
    mov r9,  [rsp + 40]
    lea r10, [rsp + 72]
    lea r11, [rsp + 96]
    lea rax, [rsp + 88]
    sub rsp, 32
    mov [rsp], r10
    mov [rsp + 8], r11
    mov [rsp + 16], rax
    call dispatch_native
    add rsp, 32
    mov [rsp], rax
    jmp 2f
1:
    mov qword ptr [rsp], -8
2:
    pop rax
    pop rcx
    pop rdx
    pop rsi
    pop rdi
    pop r8
    pop r9
    pop r10
    pop r11
    test byte ptr [rsp + 8], 3
    jz 3f
    swapgs
3:
    iretq
.size isr128, . - isr128

.global isr_default
.type isr_default, @function
isr_default:
    push 0
    push 255
    jmp isr_common

isr_common:
    test byte ptr [rsp + 24], 3
    jz 4f
    swapgs
4:
    CLAC_IF_SMAP
    push r15
    push r14
    push r13
    push r12
    push r11
    push r10
    push r9
    push r8
    push rbp
    push rdi
    push rsi
    push rdx
    push rcx
    push rbx
    push rax

    /* SysV requires 16-byte stack alignment at a call. Keep the trap frame
       pointer in r15; its original value is already saved in the frame. */
    mov rdi, rsp
    mov r15, rsp
    and rsp, -16
    call interrupt_dispatch
    mov rsp, r15

    pop rax
    pop rbx
    pop rcx
    pop rdx
    pop rsi
    pop rdi
    pop rbp
    pop r8
    pop r9
    pop r10
    pop r11
    pop r12
    pop r13
    pop r14
    pop r15
    add rsp, 16
    test byte ptr [rsp + 8], 3
    jz 5f
    swapgs
5:
    iretq

.section .rodata
.global isr_table
.align 8
isr_table:
    .quad isr0, isr1, isr2, isr3, isr4, isr5, isr6, isr7
    .quad isr8, isr9, isr10, isr11, isr12, isr13, isr14, isr15
    .quad isr16, isr17, isr18, isr19, isr20, isr21, isr22, isr23
    .quad isr24, isr25, isr26, isr27, isr28, isr29, isr30, isr31
    .quad isr32, isr33, isr34, isr35, isr36, isr37, isr38, isr39
    .quad isr40, isr41, isr42, isr43, isr44, isr45, isr46, isr47
