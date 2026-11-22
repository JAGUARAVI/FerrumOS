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
 * The native ABI promises that every register except rax survives a syscall.
 * The entry builds the same 144-byte `syscall::NativeRegs` used by the
 * `syscall` MSR path, so SYS_SIGRETURN can restore an interrupted context
 * from either entry:
 *
 *   T+0   rax (syscall nr)   T+8   rdi
 *   T+16  rsi                T+24  rdx
 *   T+32  r10                T+40  r8
 *   T+48  r9                 T+56  user rsp
 *   T+64  user rip           T+72  rflags
 *   T+80  rbx                T+88  rbp
 *   T+96  r12                T+104 r13
 *   T+112 r14                T+120 r15
 *   T+128 rcx                T+136 r11
 *
 * 152 bytes are subtracted (not 144) so rsp is 16-byte aligned at the call;
 * the hardware frame starts at T+152: rip, cs, rflags, rsp, ss. */
.global isr128
.type isr128, @function
isr128:
    CLAC_IF_SMAP
    /* int 0x80 from ring 0 (should not happen) still has to return safely;
       the hardware frame has only three qwords in that case. */
    test byte ptr [rsp + 8], 3
    jz 0f
    swapgs
    sub rsp, 152
    mov [rsp + 0], rax
    mov [rsp + 8], rdi
    mov [rsp + 16], rsi
    mov [rsp + 24], rdx
    mov [rsp + 32], r10
    mov [rsp + 40], r8
    mov [rsp + 48], r9
    mov rax, [rsp + 176]
    mov [rsp + 56], rax
    mov rax, [rsp + 152]
    mov [rsp + 64], rax
    mov rax, [rsp + 168]
    mov [rsp + 72], rax
    mov [rsp + 80], rbx
    mov [rsp + 88], rbp
    mov [rsp + 96], r12
    mov [rsp + 104], r13
    mov [rsp + 112], r14
    mov [rsp + 120], r15
    mov [rsp + 128], rcx
    mov [rsp + 136], r11

    mov rdi, rsp
    call dispatch_native_frame
    mov [rsp + 0], rax

    mov rdi, [rsp + 8]
    mov rsi, [rsp + 16]
    mov rdx, [rsp + 24]
    mov r10, [rsp + 32]
    mov r8,  [rsp + 40]
    mov r9,  [rsp + 48]
    mov rbx, [rsp + 80]
    mov rbp, [rsp + 88]
    mov r12, [rsp + 96]
    mov r13, [rsp + 104]
    mov r14, [rsp + 112]
    mov r15, [rsp + 120]
    mov rcx, [rsp + 128]
    mov r11, [rsp + 136]
    mov rax, [rsp + 64]
    mov [rsp + 152], rax
    mov rax, [rsp + 56]
    mov [rsp + 176], rax
    mov rax, [rsp + 72]
    mov [rsp + 168], rax
    mov rax, [rsp + 0]
    add rsp, 152
    test byte ptr [rsp + 8], 3
    jz 2f
    swapgs
2:
    iretq
0:
    push rax
    mov qword ptr [rsp], -8
    pop rax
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
