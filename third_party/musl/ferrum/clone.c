/* FerrumOS native ABI: pthread creation and thread exit for musl.
 *
 * Replaces musl's src/thread/x86_64/clone.s.  musl's pthread_create computes
 * the TLS block, the stack and the start routine and then calls
 *
 *     __clone(func, stack, flags, arg, ptid, tls, ctid)
 *
 * The native ABI has a dedicated thread call,
 *
 *     SYS_THREAD_CREATE(entry, arg, stack_top, tls_base)
 *
 * with no clone flags.  This file implements __clone on top of it.
 *
 * Semantics preserved:
 *   * the child runs `func(arg)` on the supplied stack;
 *   * the child's FS.base is the TLS block musl computed;
 *   * the child exits with func's return value as the join status;
 *   * the parent gets the new tid (>= 0) or -errno.
 *
 * musl always passes CLONE_VM|CLONE_FS|CLONE_FILES|CLONE_SIGHAND|
 * CLONE_THREAD|CLONE_SYSVSEM|CLONE_SETTLS|CLONE_PARENT_SETTID|
 * CLONE_CHILD_CLEARTID|CLONE_DETACHED.  SYS_THREAD_CREATE creates exactly a
 * thread that shares address space, fd table and signal dispositions, so that
 * set is satisfied by construction.  A call without CLONE_VM (fork-like) is
 * not a thread: it returns ENOSYS rather than pretending to fork.
 */

#define _GNU_SOURCE 1
#include <errno.h>
#include <stdarg.h>
#include <stdint.h>
#include "pthread_impl.h"

#ifndef CLONE_VM
#define CLONE_VM 0x00000100
#endif

struct ferrum_thread_start {
	int (*func)(void *);
	void *arg;
};

/* First ring-3 code of the child.  rdi = &start record. */
static void ferrum_thread_trampoline(void *p)
{
	struct ferrum_thread_start *s = p;
	int code = s->func(s->arg);
	/* SYS_THREAD_EXIT (91): exit this worker, keep the process alive. */
	__asm__ __volatile__ ("syscall"
		: : "a"(91L), "D"((long)code) : "rcx", "r11", "memory");
	for (;;) { }
}

static long ferrum_thread_create(long entry, long arg, long top, long tls)
{
	long r;
	__asm__ __volatile__ ("syscall"
		: "=a"(r)
		: "a"(84L), "D"(entry), "S"(arg), "d"(top), "r"((long)tls)
		: "rcx", "r11", "memory");
	return r;
}

int __clone(int (*func)(void *), void *stack, int flags, void *arg, ...)
{
	va_list ap;
	pid_t *ptid, *ctid;
	void *tls;
	struct ferrum_thread_start *s;
	uintptr_t top;
	long tid;

	va_start(ap, arg);
	ptid = va_arg(ap, pid_t *);
	tls = va_arg(ap, void *);
	ctid = va_arg(ap, pid_t *);
	va_end(ap);

	if (!(flags & CLONE_VM))
		return -ENOSYS;

	/* The start record lives just below the child's initial stack top.
	 * The kernel starts the child with rsp = top, so nothing is pushed
	 * there before the entry function runs. */
	top = ((uintptr_t)stack) & ~(uintptr_t)15;
	s = (void *)(top - sizeof *s);
	s->func = func;
	s->arg = arg;

	tid = ferrum_thread_create((long)ferrum_thread_trampoline, (long)s,
	                           (long)top, (long)tls);
	if (tid < 0)
		return (int)tid;
	if (ptid) *ptid = (pid_t)tid;
	if (ctid) *ctid = (pid_t)tid;
	return (int)tid;
}
