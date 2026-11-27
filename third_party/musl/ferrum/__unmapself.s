/* FerrumOS native ABI: thread teardown.
 *
 * munmap the thread's stack, then exit only the calling thread.  Before the
 * stack disappears, emulate CLONE_CHILD_CLEARTID: clear the thread's exit
 * word (musl's __thread_list_lock) and wake anyone waiting on it.
 *
 * Native SYS_THREAD_EXIT (91) exits a worker; a leader gets EINVAL, so fall
 * back to SYS_EXIT (0) exactly as the SDK's own thread runtime does.
 */
.text
.global __unmapself
.type   __unmapself,@function
__unmapself:
	/* rdi = base, rsi = len */
	push %rbx
	push %rbp
	mov %rdi,%rbx
	mov %rsi,%rbp
	call __ferrum_ctid_clear_self
	mov %rbx,%rdi
	mov %rbp,%rsi
	mov $24,%eax          /* SYS_MUNMAP */
	syscall
	xor %rdi,%rdi
	mov $91,%eax          /* SYS_THREAD_EXIT */
	syscall
	xor %rdi,%rdi
	xor %eax,%eax         /* SYS_EXIT */
	syscall
	hlt
.size __unmapself,.-__unmapself
