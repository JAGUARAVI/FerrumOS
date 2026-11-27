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
 *
 * Stack layout.  musl builds `struct start_args` at the very top of the new
 * stack and passes that address as `stack`; Linux's clone puts the child's
 * %rsp just below it.  The kernel here starts the child with
 * %rsp = stack_top - 8, so stack_top is `stack` rounded down to 16.  The
 * start record must NOT live on that stack: anything pushed at entry would
 * land inside musl's start_args.  It is heap-allocated and freed by the child
 * before the user entry runs.
 */

#define _GNU_SOURCE 1
#include <errno.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdlib.h>
#include <stdio.h>
#include "pthread_impl.h"

#ifndef CLONE_VM
#define CLONE_VM 0x00000100
#endif

struct ferrum_thread_start {
	int (*func)(void *);
	void *arg;
};

/* ------------------------------------------------------------------ */
/* CLONE_CHILD_CLEARTID emulation                                      */
/* ------------------------------------------------------------------ */
/*
 * Linux clears the `ctid` word and futex-wakes it when a thread exits; musl
 * uses that for `__thread_list_lock`, which the exiting thread still holds
 * while it unlinks itself from the thread list.  The native ABI has no clone
 * flags, so the port tracks (tid -> ctid) itself and clears the word on every
 * thread-exit path.
 *
 * The main thread registers through SYS_set_tid_address in __init_tls; a
 * pthread registers in __clone, because musl passes ctid to clone() instead.
 */
#define FERRUM_CTID_SLOTS 64
static struct { int tid; pid_t *ctid; } ctid_map[FERRUM_CTID_SLOTS];
static volatile int ctid_lock;

static void ctid_lock_acquire(void)
{
	while (__atomic_exchange_n(&ctid_lock, 1, __ATOMIC_ACQUIRE))
		while (__atomic_load_n(&ctid_lock, __ATOMIC_RELAXED))
			__asm__ __volatile__ ("pause");
}

static void ctid_lock_release(void)
{
	__atomic_store_n(&ctid_lock, 0, __ATOMIC_RELEASE);
}

void __ferrum_ctid_register(int tid, pid_t *ctid)
{
	ctid_lock_acquire();
	for (int i = 0; i < FERRUM_CTID_SLOTS; i++) {
		if (ctid_map[i].tid == 0 || ctid_map[i].tid == tid) {
			ctid_map[i].tid = tid;
			ctid_map[i].ctid = ctid;
			break;
		}
	}
	ctid_lock_release();
}

static long ferrum_syscall0(long n)
{
	unsigned long r;
	__asm__ __volatile__ ("syscall" : "=a"(r) : "a"(n) : "rcx", "r11", "memory");
	return (long)r;
}

static void ferrum_futex_wake(pid_t *addr)
{
	unsigned long r;
	register long r10 __asm__("r10") = 1;
	__asm__ __volatile__ ("syscall"
		: "=a"(r)
		: "a"(92L), "D"((long)addr), "S"(1L), "d"(1L), "r"(r10)
		: "rcx", "r11", "memory");
}

/* Clear this thread's ctid word, as CLONE_CHILD_CLEARTID would. */
void __ferrum_ctid_clear(int tid)
{
	pid_t *ctid = 0;
	ctid_lock_acquire();
	for (int i = 0; i < FERRUM_CTID_SLOTS; i++) {
		if (ctid_map[i].tid == tid) {
			ctid = ctid_map[i].ctid;
			ctid_map[i].tid = 0;
			ctid_map[i].ctid = 0;
			break;
		}
	}
	ctid_lock_release();
	if (ctid) {
		__atomic_store_n(ctid, 0, __ATOMIC_RELEASE);
		ferrum_futex_wake(ctid);
	}
}

/* Called by the asm thread-teardown paths, which do not know their tid. */
void __ferrum_ctid_clear_self(void)
{
	long tid = ferrum_syscall0(87L);   /* SYS_GETTID */
	if (tid > 0)
		__ferrum_ctid_clear((int)tid);
}

/* First ring-3 code of the child.  rdi = &start record. */
static void ferrum_thread_trampoline(void *p)
{
	struct ferrum_thread_start *s = p;
	int (*func)(void *) = s->func;
	void *arg = s->arg;
	free(s);
	/* SYS_THREAD_EXIT (91): exit this worker, keep the process alive. */
	__asm__ __volatile__ ("syscall"
		: : "a"(91L), "D"((long)func(arg)) : "rcx", "r11", "memory");
	for (;;) { }
}

static long ferrum_thread_create(long entry, long arg, long top, long tls)
{
	/* The native ABI takes its fourth argument in %r10, like Linux.  It
	 * must be pinned there explicitly: a plain "r" operand may be
	 * allocated to %rcx or %r11, which the `syscall` instruction itself
	 * clobbers before the kernel can read it. */
	unsigned long r;
	register long r10 __asm__("r10") = tls;
	__asm__ __volatile__ ("syscall"
		: "=a"(r)
		: "a"(84L), "D"(entry), "S"(arg), "d"(top), "r"(r10)
		: "rcx", "r11", "memory");
	return (long)r;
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

	s = malloc(sizeof *s);
	if (!s)
		return -ENOMEM;
	s->func = func;
	s->arg = arg;

	/* The kernel starts the child with %rsp = stack_top - 8.  musl passes
	 * the address of its start_args as `stack`; rounding down (never up)
	 * keeps the child's first push below them. */
	top = (uintptr_t)stack & ~(uintptr_t)15;
	tid = ferrum_thread_create((long)ferrum_thread_trampoline, (long)s,
	                           (long)top, (long)tls);
	if (tid < 0) {
		dprintf(2, "ferrum __clone: create -> %ld (top=%lx tls=%lx)\n",
		        tid, (unsigned long)top, (unsigned long)tls);
		free(s);
		return (int)tid;
	}
	if (ptid) *ptid = (pid_t)tid;
	if (ctid) {
		*ctid = (pid_t)tid;
		__ferrum_ctid_register((int)tid, ctid);
	}
	return (int)tid;
}
