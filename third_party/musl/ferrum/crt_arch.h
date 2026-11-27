/* FerrumOS native ABI startup + architecture glue for musl.
 *
 * musl's x86_64 port expects `crt_arch.h` to define _start and call
 * __libc_start_main.  The native ABI entry state (docs/SYSCALL_ABI.md) is:
 *
 *   RSP -> [argc][argv0..argvN-1][NULL][envp0..envpM-1][NULL][auxv...]
 *   RDI = argc, RSI = &argv[0]
 *
 * That is the same stack shape Linux uses, so the only change from musl's
 * own crt_arch.h is the `_DYNAMIC` reference: the native static ET_EXEC has
 * no PT_DYNAMIC, and musl's __init_libc treats a null dynamic vector as
 * "static image".  We pass 0 explicitly.
 */
__asm__(
".text \n"
".global " START " \n"
START ": \n"
"	xor %rbp,%rbp \n"
"	mov %rsp,%rdi \n"
"	xor %esi,%esi \n"
"	andq $-16,%rsp \n"
"	xor %edx,%edx \n"
"	call " START "_c \n"
);
