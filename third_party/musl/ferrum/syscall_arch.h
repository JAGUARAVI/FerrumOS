/* FerrumOS native ABI syscall backend for musl.
 *
 * musl expects `arch/x86_64/syscall_arch.h` to provide __syscall0..6/7 as
 * inline `syscall`-instruction wrappers taking *Linux* numbers.  This header
 * keeps the inline transport (the same `syscall` instruction, same register
 * mapping) but changes the number space: every call is translated to the
 * FerrumOS native ABI v2 table (kernel/src/syscall.rs) by
 * `__ferrum_translate`, which lives in ferrum/translate.c.
 *
 * Why a translation function instead of re-numbering musl's call sites:
 * musl uses ~350 Linux numbers across 266 files.  The native table is a
 * different, much smaller shape (path+length instead of NUL strings, a
 * mmap(len,prot) arena instead of addr/offset, no fstatat family, ...).  One
 * auditable translation layer is far easier to reason about than 266 edited
 * call sites, and it keeps the vendored musl tree diff-free so upstream
 * fixes can be re-vendored.
 *
 * The translator returns either a native result (>= 0 or a *negative native
 * errno*) or the sentinel FERRUM_SYSCALL_NATIVE to say "already a native
 * errno"; musl's __syscall_ret negates negative values into errno, and the
 * native negatives are re-mapped to the POSIX errno space in
 * ferrum/errno_map.c by `__ferrum_errno`.
 */

#ifndef _FERRUM_SYSCALL_ARCH_H
#define _FERRUM_SYSCALL_ARCH_H

#include <stdint.h>

/* 64-bit argument helpers musl's generic code expects from the arch header. */
#define __SYSCALL_LL_E(x) (x)
#define __SYSCALL_LL_O(x) (x)

/* Native ABI v2 entry.  Identical registers to Linux: rax=nr, rdi/rsi/rdx/
 * r10/r8/r9=args, rax=result.  The kernel dispatches on Task.abi and a
 * native task cannot reach the Linux table. */
static __inline long __ferrum_raw_syscall6(long n, long a1, long a2, long a3,
                                          long a4, long a5, long a6)
{
	unsigned long ret;
	register long r10 __asm__("r10") = a4;
	register long r8 __asm__("r8") = a5;
	register long r9 __asm__("r9") = a6;
	__asm__ __volatile__ ("syscall"
		: "=a"(ret)
		: "a"(n), "D"(a1), "S"(a2), "d"(a3), "r"(r10), "r"(r8), "r"(r9)
		: "rcx", "r11", "memory");
	return ret;
}

/* Implemented in ferrum/translate.c.  Takes a Linux number and its six
 * arguments and performs the native call(s), returning a value musl can
 * consume directly. */
hidden long __ferrum_translate(long n, long a1, long a2, long a3,
                               long a4, long a5, long a6);

static __inline long __syscall0(long n)
{
	return __ferrum_translate(n, 0, 0, 0, 0, 0, 0);
}

static __inline long __syscall1(long n, long a1)
{
	return __ferrum_translate(n, a1, 0, 0, 0, 0, 0);
}

static __inline long __syscall2(long n, long a1, long a2)
{
	return __ferrum_translate(n, a1, a2, 0, 0, 0, 0);
}

static __inline long __syscall3(long n, long a1, long a2, long a3)
{
	return __ferrum_translate(n, a1, a2, a3, 0, 0, 0);
}

static __inline long __syscall4(long n, long a1, long a2, long a3, long a4)
{
	return __ferrum_translate(n, a1, a2, a3, a4, 0, 0);
}

static __inline long __syscall5(long n, long a1, long a2, long a3, long a4,
                                long a5)
{
	return __ferrum_translate(n, a1, a2, a3, a4, a5, 0);
}

static __inline long __syscall6(long n, long a1, long a2, long a3, long a4,
                                long a5, long a6)
{
	return __ferrum_translate(n, a1, a2, a3, a4, a5, a6);
}

/* musl's x86_64 port never needs a 7-argument Linux call (the generic
 * fallback exists for other arches); keep the symbol for the generic code. */
static __inline long __syscall7(long n, long a1, long a2, long a3, long a4,
                                long a5, long a6, long a7)
{
	(void)a7;
	return __ferrum_translate(n, a1, a2, a3, a4, a5, a6);
}

/* The native ABI has no Linux vDSO.  musl's VDSO clock/getcpu fast paths are
 * compiled out; the SDK's own native vDSO page is reachable through
 * SYS_CLOCK_GETTIME and is used by translate.c instead. */

/* musl asks for AT_SYSINFO_EHDR only when this is defined; the native auxv
 * does not publish one. */

#define IPC_64 0

#endif
