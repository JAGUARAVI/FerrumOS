.intel_syntax noprefix
.section .text, "ax"

/* sched_switch(u64 *prev_rsp, u64 next_rsp)
 *
 * Save the outgoing task and load the incoming one in one asm block.  A
 * previous split save/restore implementation returned to Rust between the two
 * halves; the follow-up `call` then overwrote the saved return address on the
 * outgoing stack.  Keeping both halves here avoids that entirely.
 */
.global sched_switch
.type sched_switch, @function
sched_switch:
    push rbx
    push rbp
    push r12
    push r13
    push r14
    push r15
    mov [rdi], rsp
    mov rsp, rsi
    xor eax, eax
    pop r15
    pop r14
    pop r13
    pop r12
    pop rbp
    pop rbx
    ret
.size sched_switch, . - sched_switch

.global task_start_kernel
.type task_start_kernel, @function
task_start_kernel:
    call sched_publish_pending
    sti
    call kthread_bootstrap
    ud2
.size task_start_kernel, . - task_start_kernel

.global task_start_user
.type task_start_user, @function
task_start_user:
    call sched_publish_pending
    mov rdi, [rsp + 40]
    mov rsi, [rsp + 48]
    /* Do not leak kernel registers into user mode. */
    xor eax, eax
    xor ebx, ebx
    xor ecx, ecx
    xor edx, edx
    xor ebp, ebp
    xor r8d, r8d
    xor r9d, r9d
    xor r10d, r10d
    xor r11d, r11d
    xor r12d, r12d
    xor r13d, r13d
    xor r14d, r14d
    xor r15d, r15d
    swapgs
    iretq
.size task_start_user, . - task_start_user
