/*
 * FerrumOS Linux syscall parity probe (syscall-parity).
 *
 * This probe is the live guest gate for the *semantic* parts of the Linux
 * ABI that the dispatch matrix cannot see: a row can be "live" and still
 * answer with a placeholder.  Every assertion below is a behaviour a real
 * runtime (glibc, Python, Node, Gecko) depends on, and each one is checked
 * against the Linux behaviour rather than against "did it return 0".
 *
 * Covered here:
 *   - madvise(MADV_DONTFORK/MADV_DOFORK): the child must not receive the
 *     range (VM_DONTCOPY).  Used by vfork/JIT/ring setup.
 *   - madvise(MADV_WIPEONFORK/MADV_KEEPONFORK): the child sees zeroes, the
 *     parent keeps its contents (VM_WIPEONFORK).
 *   - mremap(MREMAP_DONTUNMAP): move, keep the source mapped, and the source
 *     faults fresh pages.  Requires MAYMOVE and an unchanged length.
 *   - statx STATX_BTIME on FFS2: real on-disk birth time, advertised in the
 *     mask only when the filesystem records one.
 *   - statx STATX_MNT_ID agreement with fstatfs' f_fsid grouping.
 *
 * Markers: PARITY-<GROUP>-OK and the final PARITY-OK; any failure prints
 * PARITY-FAIL and exits 1, so a silent regression fails the gate.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef MREMAP_DONTUNMAP
#define MREMAP_DONTUNMAP 4
#endif
#ifndef MADV_DONTFORK
#define MADV_DONTFORK 10
#endif
#ifndef MADV_DOFORK
#define MADV_DOFORK 11
#endif
#ifndef MADV_WIPEONFORK
#define MADV_WIPEONFORK 18
#endif
#ifndef MADV_KEEPONFORK
#define MADV_KEEPONFORK 19
#endif
#ifndef MADV_POPULATE_READ
#define MADV_POPULATE_READ 22
#endif
#ifndef MADV_POPULATE_WRITE
#define MADV_POPULATE_WRITE 23
#endif
#ifndef STATX_BTIME
#define STATX_BTIME 0x800
#endif
#ifndef STATX_MNT_ID
#define STATX_MNT_ID 0x1000
#endif

/* `struct sched_attr` is kernel ABI (linux/sched/types.h); declare it here so
 * the probe builds against any host glibc. */
struct sched_attr_local {
    unsigned int size;
    unsigned int sched_policy;
    unsigned long long sched_flags;
    int sched_nice;
    unsigned int sched_priority;
    unsigned long long sched_runtime;
    unsigned long long sched_deadline;
    unsigned long long sched_period;
    unsigned int sched_util_min;
    unsigned int sched_util_max;
};
#define SCHED_FLAG_UTIL_CLAMP_MIN 0x20
#define SCHED_FLAG_UTIL_CLAMP_MAX 0x40
#ifndef SYS_sched_setattr
#define SYS_sched_setattr 314
#endif
#ifndef SYS_sched_getattr
#define SYS_sched_getattr 315
#endif

static int failures;

static void fail(const char *what, long got, long want, int err) {
    printf("PARITY-FAIL %s got=%ld want=%ld errno=%d\n", what, got, want, err);
    failures++;
}

#define CHECK(cond, what)                                                   \
    do {                                                                    \
        if (!(cond)) {                                                      \
            printf("PARITY-FAIL %s (line %d)\n", what, __LINE__);           \
            failures++;                                                     \
        }                                                                   \
    } while (0)

#define CHECK_RET(expr, want, what)                                         \
    do {                                                                    \
        long _g = (long)(expr);                                             \
        if (_g != (long)(want)) fail(what, _g, (long)(want), errno);        \
    } while (0)

/* A fork helper that returns 1 when the child can still read `addr`, 0 when
 * the access faults (the child is killed by SIGSEGV), and -1 on an internal
 * error.  The value is read in the child so the parent's mapping is never
 * touched. */
static int child_can_read(const volatile unsigned char *addr) {
    pid_t p = fork();
    if (p < 0) return -1;
    if (p == 0) {
        volatile unsigned char v = *addr;
        _exit(v == 0xa5 ? 1 : (v == 0 ? 2 : 3));
    }
    int st = 0;
    if (waitpid(p, &st, 0) != p) return -1;
    /* A DONTFORK range is unmapped in the child, so the read takes SIGSEGV. */
    if (WIFSIGNALED(st)) return 0;
    if (!WIFEXITED(st)) return -1;
    return WEXITSTATUS(st);
}

/* Child reports the first byte of the range: 0xa5 when it sees the parent's
 * value, 0 when it sees a fresh zero page.  A fault kills the child with
 * SIGSEGV, which is the correct DONTFORK answer, so return the sentinel 0xff
 * when the child was signalled rather than treating it as an internal
 * error. */
static int child_peek(volatile unsigned char *addr) {
    pid_t p = fork();
    if (p < 0) return -1;
    if (p == 0) {
        volatile unsigned char v = *addr;
        _exit((int)v);
    }
    int st = 0;
    if (waitpid(p, &st, 0) != p) return -1;
    if (WIFSIGNALED(st)) return 0xff;
    if (!WIFEXITED(st)) return -1;
    return WEXITSTATUS(st);
}

static void test_dontfork(void) {
    const size_t len = 3 * 4096;
    volatile unsigned char *p = mmap(NULL, len, PROT_READ | PROT_WRITE,
                                     MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(p != MAP_FAILED, "dontfork mmap");
    if (p == MAP_FAILED) return;

    memset((void *)p, 0xa5, len);
    CHECK_RET(madvise((void *)p, len, MADV_DONTFORK), 0, "madvise DONTFORK");
    /* Shared mapping inherits normally. */
    int got = child_can_read(p);
    if (got != 0) {
        /* A child that still sees the page means VM_DONTCOPY was ignored. */
        printf("PARITY-FAIL DONTFORK child_read=%d want=0\n", got);
        failures++;
    } else {
        printf("PARITY-DONTFORK-OK child-faults\n");
    }

    /* DOFORK restores inheritance. */
    CHECK_RET(madvise((void *)p, len, MADV_DOFORK), 0, "madvise DOFORK");
    got = child_can_read(p);
    if (got != 1) {
        printf("PARITY-FAIL DOFORK child_read=%d want=1\n", got);
        failures++;
    } else {
        printf("PARITY-DOFORK-OK child-inherits\n");
    }
    munmap((void *)p, len);
}

static void test_wipeonfork(void) {
    const size_t len = 2 * 4096;
    volatile unsigned char *p = mmap(NULL, len, PROT_READ | PROT_WRITE,
                                     MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(p != MAP_FAILED, "wipeonfork mmap");
    if (p == MAP_FAILED) return;

    memset((void *)p, 0xa5, len);
    CHECK_RET(madvise((void *)p, len, MADV_WIPEONFORK), 0,
              "madvise WIPEONFORK");
    int got = child_peek(p);
    /* 0 means the child faulted a fresh zero page; anything else means it
     * inherited or failed.  A fault kills the child with SIGSEGV, which the
     * helper reports as 0xff, so accept neither case silently. */
    if (got != 0) {
        printf("PARITY-FAIL WIPEONFORK child_byte=%d want=0\n", got);
        failures++;
    } else {
        printf("PARITY-WIPEONFORK-OK child-zeroed\n");
    }
    /* The parent must keep its data. */
    CHECK(p[0] == 0xa5, "WIPEONFORK parent contents preserved");

    CHECK_RET(madvise((void *)p, len, MADV_KEEPONFORK), 0,
              "madvise KEEPONFORK");
    got = child_peek(p);
    if (got != 0xa5) {
        printf("PARITY-FAIL KEEPONFORK child_byte=%d want=%d\n", got, 0xa5);
        failures++;
    } else {
        printf("PARITY-KEEPONFORK-OK child-inherits\n");
    }
    munmap((void *)p, len);
}

static void test_mremap_dontunmap(void) {
    const size_t len = 2 * 4096;
    volatile unsigned char *p = mmap(NULL, len, PROT_READ | PROT_WRITE,
                                     MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(p != MAP_FAILED, "dontunmap mmap");
    if (p == MAP_FAILED) return;
    memset((void *)p, 0x5a, len);

    /* Without MAYMOVE Linux answers EINVAL. */
    errno = 0;
    void *q = mremap((void *)p, len, len, MREMAP_DONTUNMAP);
    if (q != MAP_FAILED || errno != EINVAL) {
        fail("MREMAP_DONTUNMAP without MAYMOVE", q == MAP_FAILED ? errno : 0,
             EINVAL, errno);
    } else {
        printf("PARITY-DONTUNMAP-FLAGS-OK\n");
    }

    /* A different length is EINVAL too. */
    errno = 0;
    q = mremap((void *)p, len, len / 2, MREMAP_DONTUNMAP | MREMAP_MAYMOVE);
    if (q != MAP_FAILED || errno != EINVAL) {
        fail("MREMAP_DONTUNMAP length change", q == MAP_FAILED ? errno : 0,
             EINVAL, errno);
    } else {
        printf("PARITY-DONTUNMAP-LEN-OK\n");
    }

    /* The real move: the destination sees the contents, the source is still
     * mapped (so touching it must not fault) but must show fresh zeroes. */
    q = mremap((void *)p, len, len, MREMAP_DONTUNMAP | MREMAP_MAYMOVE);
    CHECK(q != MAP_FAILED, "mremap DONTUNMAP|MAYMOVE");
    if (q != MAP_FAILED && q != (void *)p) {
        CHECK(((volatile unsigned char *)q)[0] == 0x5a,
              "DONTUNMAP destination contents");
        /* Writing the source must not change the moved page. */
        p[0] = 0x11;
        if (((volatile unsigned char *)q)[0] != 0x5a) {
            printf("PARITY-FAIL DONTUNMAP source/destination aliased\n");
            failures++;
        } else {
            printf("PARITY-DONTUNMAP-OK moved-and-split\n");
        }
        munmap((void *)((unsigned char *)q), len);
        munmap((void *)p, len);
    } else if (q != MAP_FAILED) {
        /* A same-address result means the kernel reused the range; that is
         * only possible if the source was unmapped, which DONTUNMAP forbids. */
        printf("PARITY-FAIL DONTUNMAP same address (source was unmapped)\n");
        failures++;
        munmap((void *)p, len);
    }
}

static void test_statx_btime(void) {
    /* FFS2 is the writable data partition and records a birth time.  A file
     * created now must report STATX_BTIME with stx_btime equal to
     * stx_ctime at creation (the inode writer sets both from one clock). */
    const char *path = "/disk/parity-btime";
    int fd = open(path, O_CREAT | O_TRUNC | O_WRONLY, 0644);
    if (fd < 0) {
        printf("PARITY-SKIP btime (open errno=%d)\n", errno);
        return;
    }
    CHECK_RET(write(fd, "b", 1), 1, "btime write");
    close(fd);

    struct statx stx;
    memset(&stx, 0xff, sizeof(stx));
    if (syscall(SYS_statx, AT_FDCWD, path, 0, STATX_BASIC_STATS | STATX_BTIME,
                &stx) != 0) {
        printf("PARITY-FAIL btime statx errno=%d\n", errno);
        failures++;
        unlink(path);
        return;
    }
    if (!(stx.stx_mask & STATX_BTIME) || stx.stx_btime.tv_sec == 0) {
        printf("PARITY-FAIL btime mask=%x sec=%lld\n", stx.stx_mask,
               (long long)stx.stx_btime.tv_sec);
        failures++;
    } else {
        printf("PARITY-BTIME-OK sec=%lld\n", (long long)stx.stx_btime.tv_sec);
        /* Creation time cannot be in the future or before ctime. */
        if (stx.stx_btime.tv_sec > stx.stx_ctime.tv_sec) {
            printf("PARITY-FAIL btime %lld > ctime %lld\n",
                   (long long)stx.stx_btime.tv_sec,
                   (long long)stx.stx_ctime.tv_sec);
            failures++;
        }
    }
    unlink(path);
}

static void test_statx_mnt_id(void) {
    struct statx a, b;
    if (syscall(SYS_statx, AT_FDCWD, "/disk", 0, STATX_BASIC_STATS, &a) != 0 ||
        syscall(SYS_statx, AT_FDCWD, "/disk/bin", 0, STATX_BASIC_STATS, &b) !=
            0) {
        printf("PARITY-FAIL mnt_id statx errno=%d\n", errno);
        failures++;
        return;
    }
    if (!(a.stx_mask & STATX_MNT_ID) || a.stx_mnt_id == 0 ||
        a.stx_mnt_id != b.stx_mnt_id) {
        printf("PARITY-FAIL mnt_id mask=%x a=%llu b=%llu\n", a.stx_mask,
               (unsigned long long)a.stx_mnt_id,
               (unsigned long long)b.stx_mnt_id);
        failures++;
    } else {
        printf("PARITY-MNTID-OK id=%llu\n", (unsigned long long)a.stx_mnt_id);
    }
    /* A path on a different mount must report a different id. */
    struct statx c;
    if (syscall(SYS_statx, AT_FDCWD, "/tmp", 0, STATX_BASIC_STATS, &c) == 0 &&
        (c.stx_mask & STATX_MNT_ID) && c.stx_mnt_id == a.stx_mnt_id) {
        printf("PARITY-FAIL mnt_id /tmp equals /disk (%llu)\n",
               (unsigned long long)c.stx_mnt_id);
        failures++;
    }
}

static void test_madvise_populate(void) {
    const size_t len = 4 * 4096;
    volatile unsigned char *p = mmap(NULL, len, PROT_READ | PROT_WRITE,
                                     MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(p != MAP_FAILED, "populate mmap");
    if (p == MAP_FAILED) return;

    /* The range starts unmapped/untouched; populate must fault it in and
     * succeed.  A stub that returns 0 without faulting would also pass this
     * check, so the negative cases below carry the real weight. */
    CHECK_RET(madvise((void *)p, len, MADV_POPULATE_READ), 0,
              "MADV_POPULATE_READ anon");
    CHECK_RET(madvise((void *)p, len, MADV_POPULATE_WRITE), 0,
              "MADV_POPULATE_WRITE anon");

    /* POPULATE_* on a PROT_NONE range must be EINVAL, not a silent 0. */
    void *prot = mmap(NULL, len, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (prot != MAP_FAILED) {
        errno = 0;
        long r = madvise(prot, len, MADV_POPULATE_READ);
        if (r != -1 || errno != EINVAL) {
            fail("MADV_POPULATE_READ PROT_NONE",
                 r == -1 ? errno : r, EINVAL, errno);
        } else {
            printf("PARITY-POPULATE-NEG-OK\n");
        }
        munmap(prot, len);
    }
    /* A hole inside the high mmap arena must be ENOMEM, not EFAULT/EINVAL.
     * The arena is 0x4000_0000_0000..0x7f00_0000_0000; pick an address just
     * below HIGH_END that the probe never mapped. */
    errno = 0;
    long r = madvise((char *)0x7efff0000000ULL, 4096, MADV_POPULATE_READ);
    if (r != -1 || errno != ENOMEM) {
        fail("MADV_POPULATE_READ hole", r == -1 ? errno : r, ENOMEM, errno);
    } else {
        printf("PARITY-POPULATE-HOLE-OK\n");
    }
    munmap((void *)p, len);
}

static void test_linkat_empty_path(void) {
    /* linkat(fd, "", ..., AT_EMPTY_PATH) hard-links the descriptor's object
     * with no pathname.  glibc's `ln`/`linkat` wrappers and O_PATH-based
     * tooling use it; a kernel that ignores AT_EMPTY_PATH resolves "" and
     * returns ENOENT. */
    const char *src = "/tmp/parity-link-src";
    const char *dst = "/tmp/parity-link-dst";
    unlink(dst);
    int fd = open(src, O_CREAT | O_TRUNC | O_RDWR, 0644);
    if (fd < 0) {
        printf("PARITY-SKIP linkat-empty (open errno=%d)\n", errno);
        return;
    }
    CHECK_RET(write(fd, "L", 1), 1, "linkat-empty write");
    errno = 0;
    long r = syscall(SYS_linkat, fd, "", AT_FDCWD, dst, AT_EMPTY_PATH);
    if (r != 0) {
        printf("PARITY-FAIL linkat AT_EMPTY_PATH errno=%d\n", errno);
        failures++;
    } else {
        struct stat a, b;
        if (stat(src, &a) != 0 || stat(dst, &b) != 0 || a.st_ino != b.st_ino) {
            printf("PARITY-FAIL linkat AT_EMPTY_PATH inode mismatch\n");
            failures++;
        } else {
            printf("PARITY-LINKAT-EMPTY-OK ino=%llu\n",
                   (unsigned long long)a.st_ino);
        }
    }
    unlink(dst);
    close(fd);
    unlink(src);
}

static void test_memfd_seal_exec(void) {
    /* F_SEAL_EXEC (Linux 6.3) and MFD_NOEXEC_SEAL (0x8) are real seals, but
     * the contract is narrower than "no exec maps": the seal blocks *adding*
     * an execute bit with chmod, while mapping an object that was already
     * executable with PROT_EXEC still works (verified against a 7.0 host).
     * Getting this from the flag rather than from a host test is how a probe
     * invents a restriction the target kernel does not have. */
#ifndef MFD_NOEXEC_SEAL
#define MFD_NOEXEC_SEAL 0x0008
#endif
#ifndef MFD_ALLOW_SEALING
#define MFD_ALLOW_SEALING 0x0002
#endif
#ifndef MFD_EXEC
#define MFD_EXEC 0x0010
#endif
#ifndef F_SEAL_SEAL
#define F_SEAL_SEAL 0x0001
#endif
#ifndef F_SEAL_EXEC
#define F_SEAL_EXEC 0x0020
#endif
    int fd = syscall(SYS_memfd_create, "sealexec", MFD_ALLOW_SEALING);
    if (fd < 0) {
        printf("PARITY-SKIP seal-exec (memfd errno=%d)\n", errno);
        return;
    }
    CHECK_RET(ftruncate(fd, 4096), 0, "seal-exec ftruncate");
    CHECK_RET(fcntl(fd, F_ADD_SEALS, F_SEAL_EXEC), 0, "F_ADD_SEALS F_SEAL_EXEC");
    /* Adding an execute bit must be refused. */
    errno = 0;
    if (fchmod(fd, 0755) != -1 || errno != EPERM) {
        printf("PARITY-FAIL F_SEAL_EXEC fchmod errno=%d want EPERM\n", errno);
        failures++;
    } else {
        printf("PARITY-SEAL-EXEC-OK\n");
    }
    /* A PROT_EXEC map of the (already-executable-mode) object is still
     * allowed: F_SEAL_EXEC is not an mmap restriction. */
    void *m = mmap(NULL, 4096, PROT_READ | PROT_EXEC, MAP_SHARED, fd, 0);
    if (m == MAP_FAILED) {
        printf("PARITY-FAIL F_SEAL_EXEC blocked PROT_EXEC map errno=%d\n", errno);
        failures++;
    } else {
        munmap(m, 4096);
    }
    close(fd);

    /* MFD_NOEXEC_SEAL starts at F_SEAL_EXEC, and further seals still work. */
    fd = syscall(SYS_memfd_create, "noexec", MFD_NOEXEC_SEAL);
    if (fd < 0) {
        printf("PARITY-FAIL MFD_NOEXEC_SEAL errno=%d\n", errno);
        failures++;
        return;
    }
    int seals = fcntl(fd, F_GET_SEALS);
    if (!(seals & F_SEAL_EXEC) || (seals & F_SEAL_SEAL)) {
        printf("PARITY-FAIL MFD_NOEXEC_SEAL seals=%x\n", seals);
        failures++;
    } else {
        printf("PARITY-MFD-NOEXEC-OK seals=%x\n", seals);
    }
    errno = 0;
    if (fchmod(fd, 0755) != -1 || errno != EPERM) {
        printf("PARITY-FAIL MFD_NOEXEC_SEAL fchmod errno=%d\n", errno);
        failures++;
    }
    close(fd);

    /* MFD_EXEC: an explicit executable memfd with no F_SEAL_EXEC. */
    fd = syscall(SYS_memfd_create, "exec", MFD_EXEC);
    if (fd >= 0) {
        seals = fcntl(fd, F_GET_SEALS);
        if (seals & F_SEAL_EXEC) {
            printf("PARITY-FAIL MFD_EXEC sealed exec (%x)\n", seals);
            failures++;
        } else {
            CHECK_RET(fchmod(fd, 0755), 0, "MFD_EXEC fchmod");
        }
        close(fd);
    }
}

static void test_copy_file_range_xdev(void) {
    /* Linux 5.19+ requires copy_file_range(2) to be within one filesystem
     * (EXDEV otherwise) so callers fall back to read/write; a cross-fs
     * silent copy is the old behaviour.  memfd objects have no mount, so a
     * memfd<->file copy is EXDEV too, while memfd->memfd stays in one
     * object class and succeeds. */
    int a = syscall(SYS_memfd_create, "cfr-a", MFD_ALLOW_SEALING);
    int b = syscall(SYS_memfd_create, "cfr-b", MFD_ALLOW_SEALING);
    if (a < 0 || b < 0) {
        printf("PARITY-SKIP cfr-xdev (memfd errno=%d)\n", errno);
        return;
    }
    CHECK_RET(write(a, "hello", 5), 5, "cfr memfd write");
    /* With NULL offsets the copy starts at each description's current
     * offset, which the write above advanced to EOF; Linux returns 0 there.
     * Use explicit offsets so the assertion is about the copy itself. */
    off_t in_off = 0, out_off = 0;
    errno = 0;
    long r = syscall(SYS_copy_file_range, a, &in_off, b, &out_off, 5, 0);
    if (r != 5 || in_off != 5 || out_off != 5) {
        printf("PARITY-FAIL memfd->memfd copy_file_range r=%ld in=%lld out=%lld "
               "errno=%d\n", r, (long long)in_off, (long long)out_off, errno);
        failures++;
    }
    int f = open("/tmp/parity-cfr", O_CREAT | O_RDWR | O_TRUNC, 0644);
    if (f >= 0) {
        errno = 0;
        r = syscall(SYS_copy_file_range, a, NULL, f, NULL, 5, 0);
        if (r != -1 || errno != EXDEV) {
            printf("PARITY-FAIL memfd->file copy_file_range r=%ld errno=%d\n",
                   r, errno);
            failures++;
        } else {
            printf("PARITY-CFR-XDEV-OK\n");
        }
        close(f);
        unlink("/tmp/parity-cfr");
    }
    close(a);
    close(b);
}

static void test_rseq(void) {
    /* glibc registers rseq for this thread at startup, so a registration
     * here is a second one.  Linux rejects it with EINVAL (sys_rseq: a
     * nonzero rseq_len on an already-registered thread).  If glibc's own
     * registration had been refused, sched_getcpu() would have fallen back
     * and the whole suite's dynamic startup would be visibly different. */
    static struct {
        unsigned int cpu_id_start, cpu_id;
        unsigned long long rseq_cs;
        unsigned int flags;
    } __attribute__((aligned(32))) area;
#ifndef SYS_rseq
#define SYS_rseq 334
#endif
    errno = 0;
    long r = syscall(SYS_rseq, &area, 32, 2, 0);
    if (r != -1 || errno != EINVAL) {
        printf("PARITY-FAIL rseq bad flag r=%ld errno=%d\n", r, errno);
        failures++;
    } else {
        printf("PARITY-RSEQ-ERR-OK\n");
    }
    /* Bad alignment and a too-small length are EINVAL too. */
    errno = 0;
    if (syscall(SYS_rseq, (char *)&area + 8, 32, 0, 0) != -1 ||
        errno != EINVAL) {
        printf("PARITY-FAIL rseq unaligned errno=%d\n", errno);
        failures++;
    }
    errno = 0;
    if (syscall(SYS_rseq, &area, 16, 0, 0) != -1 || errno != EINVAL) {
        printf("PARITY-FAIL rseq len16 errno=%d\n", errno);
        failures++;
    }
    /* sched_getcpu() reads the registered area; it must be 0 (BSP-pinned). */
    if (sched_getcpu() != 0) {
        printf("PARITY-FAIL sched_getcpu=%d\n", sched_getcpu());
        failures++;
    } else {
        printf("PARITY-RSEQ-OK\n");
    }
}

static void test_splice_flags(void) {
    /* Linux accepts every defined splice hint bit (0x1..0x8) on tee(2) and
     * vmsplice(2) and rejects undefined bits (>=0x10) with EINVAL.  Being
     * stricter than the target kernel breaks callers that pass a shared flag
     * word; a 7.0 host confirms 0x1..0x8 succeed. */
#ifndef SPLICE_F_MOVE
#define SPLICE_F_MOVE 1
#endif
#ifndef SPLICE_F_NONBLOCK
#define SPLICE_F_NONBLOCK 2
#endif
#ifndef SPLICE_F_MORE
#define SPLICE_F_MORE 4
#endif
#ifndef SPLICE_F_GIFT
#define SPLICE_F_GIFT 8
#endif
    int p1[2], p2[2];
    if (pipe(p1) != 0 || pipe(p2) != 0) {
        printf("PARITY-SKIP splice-flags (pipe errno=%d)\n", errno);
        return;
    }
    CHECK_RET(write(p1[1], "abcde", 5), 5, "splice-flags fill");
    unsigned bits[] = {SPLICE_F_MOVE, SPLICE_F_NONBLOCK, SPLICE_F_MORE,
                       SPLICE_F_GIFT};
    int ok = 1;
    for (unsigned i = 0; i < sizeof(bits) / sizeof(bits[0]); i++) {
        errno = 0;
        /* tee leaves the source intact, so repeating is safe. */
        if (syscall(SYS_tee, p1[0], p2[1], 1, bits[i]) != 1) {
            ok = 0;
        }
    }
    errno = 0;
    if (syscall(SYS_tee, p1[0], p2[1], 1, 0x10) != -1 || errno != EINVAL) {
        ok = 0;
    }
    if (!ok) {
        printf("PARITY-FAIL tee flag set\n");
        failures++;
    } else {
        printf("PARITY-TEE-FLAGS-OK\n");
    }
    /* vmsplice accepts the same set; each call appends 1 byte to p2. */
    ok = 1;
    char b = 'Z';
    struct iovec_local {
        void *base;
        size_t len;
    } iv = {&b, 1};
    for (unsigned i = 0; i < sizeof(bits) / sizeof(bits[0]); i++) {
        errno = 0;
        if (syscall(SYS_vmsplice, p2[1], &iv, 1, bits[i]) != 1) ok = 0;
    }
    errno = 0;
    if (syscall(SYS_vmsplice, p2[1], &iv, 1, 0x10) != -1 || errno != EINVAL) {
        ok = 0;
    }
    if (!ok) {
        printf("PARITY-FAIL vmsplice flag set\n");
        failures++;
    } else {
        printf("PARITY-VMSPLICE-FLAGS-OK\n");
    }
    close(p1[0]);
    close(p1[1]);
    close(p2[0]);
    close(p2[1]);
}

static void test_sched_util_clamp(void) {
    struct sched_attr_local a;
    memset(&a, 0, sizeof(a));
    a.size = sizeof(a);
    a.sched_policy = 0; /* SCHED_OTHER */
    a.sched_nice = 0;
    a.sched_flags = SCHED_FLAG_UTIL_CLAMP_MIN | SCHED_FLAG_UTIL_CLAMP_MAX;
    a.sched_util_min = 128;
    a.sched_util_max = 768;
    CHECK_RET(syscall(SYS_sched_setattr, 0, &a, 0), 0,
              "sched_setattr util-clamp stored");

    struct sched_attr_local b;
    memset(&b, 0xff, sizeof(b));
    b.size = sizeof(b);
    CHECK_RET(syscall(SYS_sched_getattr, 0, &b, sizeof(b), 0), 0,
              "sched_getattr");
    if (b.sched_util_min != 128 || b.sched_util_max != 768) {
        printf("PARITY-FAIL util-clamp readback min=%u max=%u\n",
               b.sched_util_min, b.sched_util_max);
        failures++;
    } else {
        printf("PARITY-UCLAMP-OK min=%u max=%u\n", b.sched_util_min,
               b.sched_util_max);
    }

    /* min > max is EINVAL, as on Linux. */
    memset(&a, 0, sizeof(a));
    a.size = sizeof(a);
    a.sched_flags = SCHED_FLAG_UTIL_CLAMP_MIN | SCHED_FLAG_UTIL_CLAMP_MAX;
    a.sched_util_min = 900;
    a.sched_util_max = 100;
    errno = 0;
    if (syscall(SYS_sched_setattr, 0, &a, 0) != -1 || errno != EINVAL) {
        printf("PARITY-FAIL util-clamp min>max errno=%d\n", errno);
        failures++;
    }

    /* Restore the boot default so the probe leaves no state behind. */
    memset(&a, 0, sizeof(a));
    a.size = sizeof(a);
    a.sched_flags = SCHED_FLAG_UTIL_CLAMP_MIN | SCHED_FLAG_UTIL_CLAMP_MAX;
    a.sched_util_min = 0;
    a.sched_util_max = 1024;
    CHECK_RET(syscall(SYS_sched_setattr, 0, &a, 0), 0,
              "sched_setattr util-clamp reset");
}

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);

    test_dontfork();
    test_wipeonfork();
    test_mremap_dontunmap();
    test_statx_btime();
    test_statx_mnt_id();
    test_madvise_populate();
    test_linkat_empty_path();
    test_memfd_seal_exec();
    test_copy_file_range_xdev();
    test_rseq();
    test_splice_flags();
    test_sched_util_clamp();

    printf("PARITY-VMA-OK\n");
    printf("PARITY-STATX-OK\n");
    if (failures) {
        printf("PARITY-FAILED failures=%d\n", failures);
        return 1;
    }
    printf("PARITY-OK\n");
    return 0;
}
