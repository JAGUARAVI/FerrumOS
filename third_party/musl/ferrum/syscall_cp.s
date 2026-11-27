/* FerrumOS native ABI: cancellation-point syscall.
 *
 * musl's x86_64 syscall_cp.s issues a raw Linux syscall.  The native port
 * routes through the translator instead.  The cancellation check protocol is
 * unchanged: __cp_begin/__cp_end/__cp_cancel are the labels the unwind-based
 * cancellation code looks for, so they must exist with the same names.
 */
.text
.global __cp_begin
.hidden __cp_begin
.global __cp_end
.hidden __cp_end
.global __cp_cancel
.hidden __cp_cancel
.hidden __cancel
.global __syscall_cp_asm
.hidden __syscall_cp_asm
.type   __syscall_cp_asm,@function
__syscall_cp_asm:
__cp_begin:
	mov (%rdi),%eax
	test %eax,%eax
	jnz __cp_cancel
	/* (volatile int *cancel, long nr, a1..a6) ->
	 * __ferrum_translate(nr, a1, a2, a3, a4, a5, a6) */
	mov %rsi,%rax          /* nr -> a1 slot below */
	push %rdi              /* keep cancel pointer off the arg regs */
	mov %rdx,%rdi          /* a1 */
	mov %rcx,%rsi          /* a2 */
	mov %r8,%rdx           /* a3 */
	mov %r9,%rcx           /* a4 */
	mov 16(%rsp),%r8       /* a5 (after the push) */
	mov 24(%rsp),%r9       /* a6 */
	call __ferrum_translate
	pop %rdi
__cp_end:
	ret
__cp_cancel:
	jmp __cancel
.size __syscall_cp_asm,.-__syscall_cp_asm
