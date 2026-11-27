/* FerrumOS native ABI: install the thread pointer.
 *
 * musl's x86_64 port issues Linux arch_prctl(ARCH_SET_FS, arg) (number 158).
 * The native ABI exposes SYS_SET_TLS (88) for exactly this, so the port
 * issues that instead.  Returns 0 on success; musl treats >= 0 as success and
 * sets libc.can_do_threads.
 */
.text
.global __set_thread_area
.hidden __set_thread_area
.type __set_thread_area,@function
__set_thread_area:
	mov %rdi,%rsi
	mov $88,%eax          /* SYS_SET_TLS */
	mov %rsi,%rdi
	syscall
	ret
.size __set_thread_area,.-__set_thread_area
