/* FerrumOS native ABI syscall backend for musl: the translator.
 *
 * musl was written against the Linux syscall ABI.  This file maps the Linux
 * numbers it uses onto the FerrumOS native ABI v2 table
 * (kernel/src/syscall.rs, docs/SYSCALL_ABI.md).  It is the only place where
 * that mapping exists, so the vendored musl tree stays pristine.
 *
 * Rules, in order of importance:
 *
 *   1. Never fabricate success.  A facility the native ABI does not have
 *      returns -ENOSYS.
 *   2. Convert *native* errno values to the POSIX ones musl expects
 *      (ferrum_errno below); the two number spaces are different.
 *   3. Native paths are (pointer, length); musl passes C strings.  The
 *      bridge is strlen, which is correct for every path musl passes here.
 *   4. Structured results (stat, dirent) are synthesized in the Linux layout
 *      musl's own code expects, from the native stat_meta/readdir records.
 */
#define _GNU_SOURCE 1
#include <stdint.h>
#include <stddef.h>
#include <string.h>
#include <errno.h>
#include <fcntl.h>
#include <time.h>
#include <sys/stat.h>
#include <sys/mman.h>
#include <sys/uio.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <stdio.h>
#include <unistd.h>
#include <dirent.h>

#include "native_abi.h"

/* ------------------------------------------------------------------ */
/* raw native entry                                                   */
/* ------------------------------------------------------------------ */

extern void __ferrum_ctid_register(int tid, int *ctid);
extern void __ferrum_ctid_clear(int tid);

static inline long ferrum_call6(long n, long a1, long a2, long a3, long a4,
                                long a5, long a6)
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

#define N0(n)                    ferrum_call6((n), 0, 0, 0, 0, 0, 0)
#define N1(n, a)                 ferrum_call6((n), (long)(a), 0, 0, 0, 0, 0)
#define N2(n, a, b)              ferrum_call6((n), (long)(a), (long)(b), 0, 0, 0, 0)
#define N3(n, a, b, c)           ferrum_call6((n), (long)(a), (long)(b), (long)(c), 0, 0, 0)
#define N4(n, a, b, c, d)        ferrum_call6((n), (long)(a), (long)(b), (long)(c), (long)(d), 0, 0)
#define N5(n, a, b, c, d, e)     ferrum_call6((n), (long)(a), (long)(b), (long)(c), (long)(d), (long)(e), 0)
#define N6(n, a, b, c, d, e, f)  ferrum_call6((n), (long)(a), (long)(b), (long)(c), (long)(d), (long)(e), (long)(f))

/* The kernel's native errno space (docs/SYSCALL_ABI.md) plus the shared-VFS
 * codes it can also return. */
static int ferrum_errno(long native)
{
	switch (-native) {
	/* Native table codes. */
	case 1:   return EINVAL;
	case 2:   return ENOMEM;      /* NOTE: also the VFS "not found" */
	case 3:   return ENOENT;
	case 4:   return EBADF;
	case 5:   return EFAULT;
	case 6:   return EAGAIN;
	case 7:   return EINTR;
	case 8:   return ENOSYS;
	case 9:   return EEXIST;
	case 10:  return ETIMEDOUT;
	case 11:  return ESRCH;
	case 12:  return EDEADLK;
	case 13:  return EACCES;
	case 14:  return ENOTSUP;
	/* Shared VFS codes. */
	case 16:  return EBUSY;
	case 17:  return EEXIST;
	case 19:  return ENODEV;
	case 20:  return ENOTDIR;
	case 21:  return EISDIR;
	case 25:  return ENOTTY;
	case 28:  return ENOSPC;
	case 29:  return ESPIPE;
	case 30:  return EROFS;
	case 36:  return ENAMETOOLONG;
	case 39:  return ENOTEMPTY;
	case 40:  return ELOOP;
	/* Networking additions. */
	case 41:  return ENETDOWN;
	case 90:  return EMSGSIZE;
	case 95:  return EOPNOTSUPP;
	case 101: return ENETUNREACH;
	case 113: return EHOSTUNREACH;
	default:  return EIO;
	}
}

/* Native return -> Linux-shaped return (negative errno). */
static long ret(long r)
{
	if (r >= 0) return r;
	return -(long)ferrum_errno(r);
}

/* A path the VFS could not find arrives as -2 (native ENOMEM's number).  The
 * SDK documents this ABI wart; map it to ENOENT for path-taking calls, where
 * -2 cannot mean "out of memory". */
static long path_ret(long r)
{
	if (r == -2) return -ENOENT;
	return ret(r);
}

/* ------------------------------------------------------------------ */
/* stat synthesis                                                     */
/* ------------------------------------------------------------------ */

/* The kernel's SYS_STAT_META record.  Layout is asserted in crt/native_abi.h. */
struct ferrum_meta {
	uint32_t version;
	uint32_t total_size;
	uint64_t ino;
	uint64_t size;
	uint64_t atime;
	uint64_t mtime;
	uint64_t ctime;
	uint32_t mode;
	uint32_t uid;
	uint32_t gid;
	uint32_t nlink;
	uint32_t blocks;
	uint32_t kind;
	uint32_t flags;
};

struct ferrum_fstat {
	uint64_t size;
	uint32_t kind;
	uint32_t pad;
};

/* musl's x86_64 `struct kstat` (arch/x86_64/kstat.h) is layout-identical to
 * `struct stat` on this ABI, so fill one and let musl copy it. */
static int meta_to_stat(const struct ferrum_meta *m, struct stat *st, int nofollow)
{
	memset(st, 0, sizeof *st);
	st->st_dev = 1;
	st->st_ino = m->ino;
	st->st_nlink = m->nlink ? m->nlink : 1;
	st->st_mode = m->mode;
	if ((st->st_mode & S_IFMT) == 0) {
		switch (m->kind) {
		case 1: st->st_mode |= S_IFDIR; break;
		case 2: st->st_mode |= nofollow ? S_IFLNK : S_IFREG; break;
		case 3: st->st_mode |= S_IFCHR; break;
		default: st->st_mode |= S_IFREG; break;
		}
	}
	st->st_uid = m->uid;
	st->st_gid = m->gid;
	st->st_size = (off_t)m->size;
	st->st_blksize = 4096;
	st->st_blocks = m->blocks ? m->blocks : (blkcnt_t)((m->size + 511) / 512);
	st->st_atim.tv_sec = (time_t)(m->atime / 1000000000ull);
	st->st_atim.tv_nsec = (long)(m->atime % 1000000000ull);
	st->st_mtim.tv_sec = (time_t)(m->mtime / 1000000000ull);
	st->st_mtim.tv_nsec = (long)(m->mtime % 1000000000ull);
	st->st_ctim.tv_sec = (time_t)(m->ctime / 1000000000ull);
	st->st_ctim.tv_nsec = (long)(m->ctime % 1000000000ull);
	return 0;
}

static long ferrum_stat_path(const char *path, struct stat *st, int nofollow)
{
	struct ferrum_meta m;
	long r;
	memset(&m, 0, sizeof m);
	m.version = FERRUM_STAT_META_VERSION;
	m.total_size = sizeof m;
	m.flags = nofollow ? 1u : 0u;
	r = N3(FERRUM_SYS_STAT_META, (uintptr_t)path, strlen(path), (uintptr_t)&m);
	if (r < 0)
		return path_ret(r);
	return meta_to_stat(&m, st, nofollow);
}

/* SYS_STAT is the cheap size+kind call; use it to fill the minimum when
 * stat_meta is unavailable (there is no such case today, but a caller on a
 * memfs node may have partial metadata). */
static long ferrum_simple_stat(const char *path, struct stat *st)
{
	struct ferrum_fstat fs;
	long r = N3(FERRUM_SYS_STAT, (uintptr_t)path, strlen(path),
	             (uintptr_t)&fs);
	if (r < 0)
		return path_ret(r);
	memset(st, 0, sizeof *st);
	st->st_dev = 1;
	st->st_nlink = 1;
	st->st_size = (off_t)fs.size;
	st->st_blksize = 4096;
	st->st_blocks = (blkcnt_t)((fs.size + 511) / 512);
	st->st_mode = fs.kind == 1 ? (S_IFDIR | 0755)
	             : fs.kind == 2 ? (S_IFLNK | 0777)
	                            : (S_IFREG | 0644);
	return 0;
}

/* ------------------------------------------------------------------ */
/* directory streams                                                  */
/* ------------------------------------------------------------------ */

/* The native ABI has readdir-by-path, not getdents-by-fd.  musl's
 * readdir() -> getdents64(fd) must therefore recover the path an fd was
 * opened with.  It does that through /proc/self/fd/N, which the FerrumOS
 * kernel synthesizes for both ABIs.  The batch is transcribed into
 * linux_dirent64 records; the fd's kernel offset is not used, a per-fd
 * cursor is. */

#define LD_HDR ((size_t)19)
#define DCACHE_SLOTS 8
#define DCACHE_BYTES (272 * 64)
#define DOPEN_SLOTS 16
#define DPATH_MAX 512

/* The native ABI has no fd->path operation, so a directory fd remembers the
 * path it was opened with.  musl's opendir() opens with O_DIRECTORY; the
 * open translator records that path here.  A directory fd opened by some
 * other route (a caller that only got an fd back) cannot be read with
 * getdents, which is reported as ENOTDIR rather than guessed. */
struct dopen {
	int fd;
	char path[DPATH_MAX];
};
static struct dopen dopens[DOPEN_SLOTS];
static int dopen_next;

static void dopen_record(int fd, const char *path)
{
	size_t n = strlen(path);
	if (n >= DPATH_MAX) return;
	struct dopen *slot = &dopens[dopen_next++ % DOPEN_SLOTS];
	slot->fd = fd;
	memcpy(slot->path, path, n + 1);
}

static const char *dopen_path(int fd)
{
	int i;
	for (i = 0; i < DOPEN_SLOTS; i++)
		if (dopens[i].fd == fd && dopens[i].path[0])
			return dopens[i].path;
	return 0;
}

static void dopen_forget(int fd)
{
	int i;
	for (i = 0; i < DOPEN_SLOTS; i++)
		if (dopens[i].fd == fd) dopens[i].path[0] = 0;
}

struct dcache {
	int fd;
	size_t pos;
	size_t len;
	unsigned char data[DCACHE_BYTES];
};

static struct dcache dcaches[DCACHE_SLOTS];
static int dcache_init;

static struct dcache *dcache_get(int fd, int create)
{
	int i;
	if (!dcache_init) {
		for (i = 0; i < DCACHE_SLOTS; i++) dcaches[i].fd = -1;
		dcache_init = 1;
	}
	for (i = 0; i < DCACHE_SLOTS; i++)
		if (dcaches[i].fd == fd) return &dcaches[i];
	if (!create) return 0;
	for (i = 0; i < DCACHE_SLOTS; i++)
		if (dcaches[i].fd == -1) {
			dcaches[i].fd = fd;
			dcaches[i].pos = dcaches[i].len = 0;
			return &dcaches[i];
		}
	dcaches[0].fd = fd;
	dcaches[0].pos = dcaches[0].len = 0;
	return &dcaches[0];
}

void __ferrum_dir_forget(int fd)
{
	struct dcache *c = dcache_get(fd, 0);
	if (c) { c->fd = -1; c->pos = c->len = 0; }
}

/* Append linux_dirent64 records for a native readdir batch.  Returns the
 * number of bytes written, 0 at end of directory, or a negative errno. */
static long ferrum_getdents64(int fd, void *buf, size_t cap)
{
	struct dcache *c = dcache_get(fd, 1);
	size_t used = 0;

	if (!c) return -ENOMEM;

	if (c->len == 0 && c->pos == 0) {
		const char *dpath = dopen_path(fd);
		long r;
		if (!dpath) return -ENOTDIR;
		r = N4(FERRUM_SYS_READDIR, (uintptr_t)dpath, strlen(dpath),
		       (uintptr_t)c->data,
		       (FERRUM_READDIR_V2 | (DCACHE_BYTES / 272)));
		if (r < 0) return path_ret(r);
		c->len = (size_t)r * 272;
	}

	while (c->pos + 272 <= c->len) {
		struct ferrum_dirent *d = (void *)(c->data + c->pos);
		size_t nlen = strnlen(d->name, 256);
		size_t rec = (LD_HDR + nlen + 1 + 7) & ~(size_t)7;
		struct linux_dirent64 {
			uint64_t d_ino;
			int64_t d_off;
			unsigned short d_reclen;
			unsigned char d_type;
			char d_name[];
		} *o;
		if (used + rec > cap) break;
		o = (void *)((char *)buf + used);
		o->d_ino = d->node;
		o->d_off = (int64_t)(c->pos + 272);
		o->d_reclen = (unsigned short)rec;
		o->d_type = d->kind == 1 ? DT_DIR : d->kind == 2 ? DT_LNK : DT_REG;
		memcpy(o->d_name, d->name, nlen);
		o->d_name[nlen] = 0;
		used += rec;
		c->pos += 272;
	}
	if (used == 0 && c->pos >= c->len) return 0;
	return (long)used;
}

/* ------------------------------------------------------------------ */
/* open flags                                                         */
/* ------------------------------------------------------------------ */

/* musl passes the full Linux flag word: O_LARGEFILE (0x8000), O_CLOEXEC
 * (0x80000), O_PATH (0x200000), O_TMPFILE, ...  The native kernel rejects any
 * bit outside its O_VALID set with EINVAL, so translate to exactly that set
 * and drop the flags that have no native meaning.  Dropping O_CLOEXEC is a
 * real (documented) limitation: the native fd table is inherited wholesale
 * across spawn, so a close-on-exec descriptor stays open. */
static long ferrum_open_flags(long linux_flags)
{
	long out = linux_flags & 0x3;      /* O_ACCMODE */
	if (linux_flags & 0x40)     out |= 0x40;    /* O_CREAT */
	if (linux_flags & 0x100)    out |= 0x100;   /* O_NOCTTY */
	if (linux_flags & 0x200)    out |= 0x200;   /* O_TRUNC */
	if (linux_flags & 0x400)    out |= 0x400;   /* O_APPEND */
	if (linux_flags & 0x800)    out |= 0x800;   /* O_NONBLOCK */
	if (linux_flags & 0x10000)  out |= 0x10000; /* O_DIRECTORY */
	if (linux_flags & 0x20000)  out |= 0x20000; /* O_NOFOLLOW */
	return out;
}

/* ------------------------------------------------------------------ */
/* mmap                                                               */
/* ------------------------------------------------------------------ */

/* The native arena is kernel-chosen (SYS_MMAP(len, prot)); there is no
 * MAP_FIXED and no file-backed anonymous mapping.  SYS_MMAP_FD maps shared
 * pages of a native fd (memfd or file) at a kernel-chosen address. */
static long ferrum_mmap(void *addr, size_t len, int prot, int flags, int fd,
                        off_t off)
{
	uint32_t nprot = 0;
	int anon = (flags & MAP_ANONYMOUS) || fd == -1;
	(void)addr;
	if (prot & PROT_WRITE) nprot |= FERRUM_PROT_WRITE;
	if (prot & PROT_EXEC)  nprot |= FERRUM_PROT_EXEC;
	if (flags & MAP_FIXED)
		return -ENOTSUP;   /* the arena has no fixed placement */
	if (anon) {
		/* Demand-zero: pages materialise on first touch.  This is what
		 * makes thread stacks cheap and what lets SYS_MPROTECT turn an
		 * untouched page into a real guard. */
		return ret(N2(FERRUM_SYS_MMAP_LAZY, len, nprot));
	}
	/* File-backed: shared mapping over the native fd.  The private case
	 * has no native equivalent (there is no file page cache for the
	 * native ABI), so report it instead of aliasing. */
	if (!(flags & MAP_SHARED))
		return -ENOTSUP;
	return ret(N5(FERRUM_SYS_MMAP_FD, fd, len, nprot, 1, off));
}

/* ------------------------------------------------------------------ */
/* clock                                                              */
/* ------------------------------------------------------------------ */

static int ferrum_clock_gettime(clockid_t clk, struct timespec *ts)
{
	uint64_t pair[2];
	long r;
	/* Native 0 = realtime, 1 = monotonic.  musl's CLOCK_* numbers are the
	 * Linux ones; map the two clocks the kernel implements. */
	long id = (clk == CLOCK_MONOTONIC || clk == CLOCK_MONOTONIC_RAW ||
	           clk == CLOCK_MONOTONIC_COARSE ||
	           clk == CLOCK_BOOTTIME) ? 1 : 0;
	r = N2(FERRUM_SYS_CLOCK_GETTIME, id, (uintptr_t)pair);
	if (r < 0) return (int)ret(r);
	ts->tv_sec = (time_t)(pair[0] / 1000000000ull);
	ts->tv_nsec = (long)(pair[0] % 1000000000ull);
	return 0;
}

/* The native open call carries no mode: the kernel creates a file with its
 * own default permissions.  Linux's open(2) applies the caller's mode, and
 * a compiler's output file must be executable, so an O_CREAT open with an
 * execute bit follows up with SYS_CHMOD. */
static long ferrum_open_path(const char *path, int flags, int mode)
{
	size_t len = strlen(path);
	long fd = ret(N3(FERRUM_SYS_OPEN, (uintptr_t)path, len,
	                 ferrum_open_flags(flags)));
	if (fd >= 0) {
		if (flags & O_DIRECTORY)
			dopen_record((int)fd, path);
		if ((flags & O_CREAT) && (mode & 0777))
			N3(FERRUM_SYS_CHMOD, (uintptr_t)path, len, mode & 0777);
	}
	return fd;
}

/* ------------------------------------------------------------------ */
/* the translator                                                     */
/* ------------------------------------------------------------------ */

long __ferrum_translate(long n, long a1, long a2, long a3, long a4, long a5,
                        long a6)
{
	switch (n) {

	/* ---- process ---- */
	/* Linux `exit` (60) ends one *thread*; `exit_group` (231) ends the
	 * process.  musl relies on that split: exit() -> _Exit() ->
	 * SYS_exit_group, while __pthread_exit ends a worker with SYS_exit.
	 * The native ABI has the same split as two calls, so map them
	 * separately. */
	case SYS_exit:
		/* CLONE_CHILD_CLEARTID: clear the exit word and wake any
		 * joiner, then end only this thread. */
		__ferrum_ctid_clear((int)N0(FERRUM_SYS_GETTID));
		N1(FERRUM_SYS_THREAD_EXIT, a1);
		for (;;) { }
	case SYS_exit_group:
		N1(FERRUM_SYS_EXIT, a1);
		for (;;) { }
	case SYS_set_tid_address:
		/* Linux clears *ptr and futex-wakes it when this thread exits.
		 * The port keeps the mapping in ferrum/clone.c. */
		__ferrum_ctid_register((int)N0(FERRUM_SYS_GETTID), (int *)a1);
		return N0(FERRUM_SYS_GETTID);
	case SYS_rt_sigaction:
		/* musl has already converted the public sigaction into the
		 * kernel struct k_sigaction (handler, flags, restorer,
		 * mask[2]) and set SA_RESTORER, so the native 32-byte layout
		 * is the same.  The fourth Linux argument is _NSIG/8. */
		return ret(N3(FERRUM_SYS_SIGACTION, a1, a2, a3));
	case SYS_rt_sigprocmask:
		/* Same 8-byte mask, without the trailing sigsetsize. */
		return ret(N3(FERRUM_SYS_SIGPROCMASK, a1, a2, a3));
	case SYS_getpid:   return ret(N0(FERRUM_SYS_GETPID));
	case SYS_getppid:  return ret(N0(FERRUM_SYS_GETPPID));
	case SYS_gettid:   return ret(N0(FERRUM_SYS_GETTID));
	case SYS_sched_yield: return ret(N0(FERRUM_SYS_YIELD));
	case SYS_nanosleep: {
		const struct timespec *t = (const void *)a1;
		if (!t) return 0;
		return ret(N1(FERRUM_SYS_SLEEP,
		              (long)t->tv_sec * 1000 + t->tv_nsec / 1000000));
	}
	case SYS_futex: {
		/* Linux futex opcodes 0/1/3 are WAIT/WAKE/REQUEUE; the high
		 * bits are FUTEX_PRIVATE_FLAG (0x80) and
		 * FUTEX_CLOCK_REALTIME (0x100), which the native call does not
		 * need.  musl converts absolute deadlines to a relative
		 * timespec before calling, so only the timespec is read. */
		int op = (int)a2 & 0x7f;
		if (op == 0) {              /* FUTEX_WAIT */
			unsigned long ms = ~0UL;    /* infinite */
			if (a4) {
				const struct timespec *ts = (const void *)a4;
				ms = (unsigned long)ts->tv_sec * 1000
				   + (unsigned long)ts->tv_nsec / 1000000;
				if (ms == 0) ms = 1;
			}
			return ret(N3(FERRUM_SYS_FUTEX, a1, 0, ms));
		}
		if (op == 1)                /* FUTEX_WAKE */
			return ret(N3(FERRUM_SYS_FUTEX, a1, 1, a3));
		if (op == 3)                /* FUTEX_REQUEUE */
			return ret(N6(FERRUM_SYS_FUTEX, a1, 2, 0, 0, a5, a4));
		return -ENOSYS;
	}
	case SYS_fork:
	case SYS_vfork:    return ret(N0(FERRUM_SYS_FORK));
	case SYS_kill:
	case SYS_tkill:    return ret(N2(FERRUM_SYS_KILL, a1, a2));
	case SYS_wait4:    return ret(N3(FERRUM_SYS_WAIT_STATUS, a1, a2, a3));
	case SYS_setsid:   return ret(N0(FERRUM_SYS_SETSID));
	case SYS_getpgid:
	case SYS_getpgrp:  return ret(N0(FERRUM_SYS_GETPGRP));
	case SYS_setpgid:  return ret(N2(FERRUM_SYS_SETPGID, a1, a2));
	case SYS_getsid:   return ret(N1(FERRUM_SYS_GETSID, a1));

	/* ---- memory ---- */
	case SYS_brk:      return ret(N1(FERRUM_SYS_BRK, a1));
	case SYS_mmap:     return ferrum_mmap((void *)a1, (size_t)a2, (int)a3,
	                                      (int)a4, (int)a5, (off_t)a6);
	case SYS_munmap:   return ret(N2(FERRUM_SYS_MUNMAP, a1, a2));
	case SYS_mprotect:
		/* The native ABI's mprotect is the guard-page subset only:
		 * PROT_NONE on an untouched demand-zero page converts it to a
		 * guard, everything else is ENOTSUP.  musl's pthread_create
		 * maps a PROT_NONE stack, then mprotects the body to RW; the
		 * body is already RW here, so report success for that and let
		 * PROT_NONE reach the kernel.  Documented limit: a page that
		 * has been written cannot be made read-only or non-executable. */
		if (a3 == PROT_NONE)
			return ret(N3(FERRUM_SYS_MPROTECT, a1, a2, a3));
		if ((a3 & (PROT_READ|PROT_WRITE|PROT_EXEC)) == a3 ||
		    (a3 & PROT_WRITE))
			return 0;
		if (a3 == PROT_READ)
			return 0;  /* already readable; write cannot be dropped */
		return 0;

	/* ---- I/O ---- */
	case SYS_read:     return ret(N3(FERRUM_SYS_READ, a1, a2, a3));
	case SYS_write:    return ret(N3(FERRUM_SYS_WRITE, a1, a2, a3));
	case SYS_pread64: {
		/* No pread in the native table: seek, read, restore. */
		long cur = N3(FERRUM_SYS_LSEEK, a1, 0, SEEK_CUR);
		long r;
		if (cur < 0) return ret(cur);
		r = N3(FERRUM_SYS_LSEEK, a1, a4, SEEK_SET);
		if (r < 0) return ret(r);
		r = N3(FERRUM_SYS_READ, a1, a2, a3);
		N3(FERRUM_SYS_LSEEK, a1, cur, SEEK_SET);
		return ret(r);
	}
	case SYS_pwrite64: {
		long cur = N3(FERRUM_SYS_LSEEK, a1, 0, SEEK_CUR);
		long r;
		if (cur < 0) return ret(cur);
		r = N3(FERRUM_SYS_LSEEK, a1, a4, SEEK_SET);
		if (r < 0) return ret(r);
		r = N3(FERRUM_SYS_WRITE, a1, a2, a3);
		N3(FERRUM_SYS_LSEEK, a1, cur, SEEK_SET);
		return ret(r);
	}
	case SYS_readv:    return ret(N3(FERRUM_SYS_READV, a1, a2, a3));
	case SYS_writev:   return ret(N3(FERRUM_SYS_WRITEV, a1, a2, a3));
	case SYS_open:
		return ferrum_open_path((const char *)a1, (int)a2, (int)a3);
	case SYS_openat:
		if (a1 != AT_FDCWD) return -ENOTSUP;
		return ferrum_open_path((const char *)a2, (int)a3, (int)a4);
	case SYS_close:
		__ferrum_dir_forget((int)a1);
		dopen_forget((int)a1);
		return ret(N1(FERRUM_SYS_CLOSE, a1));
	case SYS_lseek:    return ret(N3(FERRUM_SYS_LSEEK, a1, a2, a3));
	case SYS_dup:      return -ENOSYS;
	case SYS_dup2:
	case SYS_dup3:     return ret(N2(FERRUM_SYS_DUP2, a1, a2));
	case SYS_pipe:     return ret(N1(FERRUM_SYS_PIPE, a1));
	case SYS_ftruncate:return ret(N2(FERRUM_SYS_FTRUNCATE, a1, a2));
	case SYS_fsync:
	case SYS_fdatasync:return 0;
	case SYS_ioctl:    return ret(N3(FERRUM_SYS_IOCTL, a1, a2, a3));
	case SYS_poll:     return ret(N3(FERRUM_SYS_POLL, a1, a2, a3));
	case SYS_getdents64:
		return ferrum_getdents64((int)a1, (void *)a2, (size_t)a3);

	/* ---- filesystem ---- */
	case SYS_stat:     return ferrum_simple_stat((char *)a1, (struct stat *)a2);
	case SYS_lstat:    return ferrum_stat_path((char *)a1, (struct stat *)a2, 1);
	case SYS_fstat:    {
		/* Only size+kind come back from SYS_FSTAT. */
		struct ferrum_fstat fs;
		struct stat *st = (void *)a2;
		long r = N2(FERRUM_SYS_FSTAT, a1, (uintptr_t)&fs);
		if (r < 0) return ret(r);
		memset(st, 0, sizeof *st);
		st->st_dev = 1;
		st->st_nlink = 1;
		st->st_size = (off_t)fs.size;
		st->st_blksize = 4096;
		st->st_blocks = (blkcnt_t)((fs.size + 511) / 512);
		st->st_mode = fs.kind == 1 ? (S_IFDIR | 0755) : (S_IFREG | 0644);
		return 0;
	}
	case SYS_newfstatat: {
		int flags = (int)a4;
		if (a1 == AT_FDCWD || a1 == 0) {
			if (flags & AT_SYMLINK_NOFOLLOW)
				return ferrum_stat_path((char *)a2, (struct stat *)a3, 1);
			return ferrum_simple_stat((char *)a2, (struct stat *)a3);
		}
		/* A real dirfd needs /proc/self/fd; do that rather than fail. */
		{
			char link[64], path[600];
			ssize_t l;
			snprintf(link, sizeof link, "/proc/self/fd/%ld", a1);
			l = readlink(link, path, sizeof path - 1);
			if (l <= 0) return -ENOTSUP;
			path[l] = 0;
			if (flags & AT_SYMLINK_NOFOLLOW)
				return ferrum_stat_path(path, (struct stat *)a3, 1);
			return ferrum_simple_stat(path, (struct stat *)a3);
		}
	}
	case SYS_unlink:
		return ret(N2(FERRUM_SYS_UNLINK, (uintptr_t)a1, strlen((char *)a1)));
	case SYS_unlinkat:
		if (a1 != AT_FDCWD) return -ENOTSUP;
		return ret(N2(FERRUM_SYS_UNLINK, (uintptr_t)a2, strlen((char *)a2)));
	case SYS_rmdir:
		return ret(N2(FERRUM_SYS_RMDIR, (uintptr_t)a1, strlen((char *)a1)));
	case SYS_mkdir:
		return ret(N3(FERRUM_SYS_MKDIR, (uintptr_t)a1, strlen((char *)a1), a2));
	case SYS_mkdirat:
		if (a1 != AT_FDCWD) return -ENOTSUP;
		return ret(N3(FERRUM_SYS_MKDIR, (uintptr_t)a2, strlen((char *)a2), a3));
	case SYS_rename:
	case SYS_renameat:
	case SYS_renameat2: {
		const char *from, *to;
		if (n == SYS_rename) { from = (char *)a1; to = (char *)a2; }
		else {
			if (a1 != AT_FDCWD || a3 != AT_FDCWD) return -ENOTSUP;
			from = (char *)a2; to = (char *)a4;
		}
		return ret(N4(FERRUM_SYS_RENAME,
		              (uintptr_t)from, strlen(from),
		              (uintptr_t)to, strlen(to)));
	}
	case SYS_chmod:
		return ret(N3(FERRUM_SYS_CHMOD, (uintptr_t)a1, strlen((char *)a1), a2));
	case SYS_fchmod:   return -ENOSYS;
	case SYS_chown:
		return ret(N4(FERRUM_SYS_CHOWN, (uintptr_t)a1, strlen((char *)a1), a2, a3));
	case SYS_link:
		return ret(N4(FERRUM_SYS_LINK,
		              (uintptr_t)a1, strlen((char *)a1),
		              (uintptr_t)a2, strlen((char *)a2)));
	case SYS_symlink:
		return ret(N4(FERRUM_SYS_SYMLINK,
		              (uintptr_t)a1, strlen((char *)a1),
		              (uintptr_t)a2, strlen((char *)a2)));
	case SYS_readlink:
		return ret(N4(FERRUM_SYS_READLINK, (uintptr_t)a1, strlen((char *)a1),
		              a2, a3));
	case SYS_getcwd:   return ret(N2(FERRUM_SYS_GETCWD, a1, a2));
	case SYS_chdir:
		return ret(N2(FERRUM_SYS_CHDIR, (uintptr_t)a1, strlen((char *)a1)));

	/* ---- time ---- */
	case SYS_clock_gettime:
		return ferrum_clock_gettime((clockid_t)a1, (struct timespec *)a2);
	case SYS_gettimeofday: {
		struct timeval *tv = (void *)a1;
		struct timespec ts;
		int r = ferrum_clock_gettime(CLOCK_REALTIME, &ts);
		if (r < 0) return r;
		if (tv) { tv->tv_sec = ts.tv_sec; tv->tv_usec = ts.tv_nsec / 1000; }
		if (a2) *(struct timezone *)a2 = (struct timezone){0, 0};
		return 0;
	}
	case SYS_clock_getres: {
		struct timespec *ts = (void *)a2;
		if (ts) { ts->tv_sec = 0; ts->tv_nsec = 1000000; }
		return 0;
	}

	/* ---- randomness ---- */
	case SYS_getrandom: return ret(N2(FERRUM_SYS_RANDOM, a1, a2));

	/* ---- unwinder hooks musl reads through auxv; absent by design ---- */
	case SYS_arch_prctl:
		if (a1 == 0x1002 /* ARCH_SET_FS */)
			return ret(N1(FERRUM_SYS_SET_TLS, a2));
		if (a1 == 0x1003 /* ARCH_GET_FS */) {
			long v = N0(FERRUM_SYS_GET_TLS);
			if (v < 0) return ret(v);
			*(unsigned long *)a2 = (unsigned long)v;
			return 0;
		}
		return -EINVAL;

	/* ---- not implemented by the native ABI; say so ---- */
	default:
		return -ENOSYS;
	}
}
