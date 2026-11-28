// Raw Linux io_uring M1 probe: no liburing, only the ABI structures and the
// three io_uring syscalls.  Proves real file data I/O, CQE ordering, error
// paths, registered files/buffers, POLL_ADD and ring teardown.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define IORING_OFF_SQ_RING 0ULL
#define IORING_OFF_CQ_RING 0x08000000ULL
#define IORING_OFF_SQES 0x10000000ULL
#define IORING_FEAT_SINGLE_MMAP (1U << 0)
#define IORING_ENTER_GETEVENTS (1U << 0)
#define IORING_SETUP_CQSIZE (1U << 3)

#define IORING_OP_NOP 0
#define IORING_OP_READV 1
#define IORING_OP_WRITEV 2
#define IORING_OP_FSYNC 3
#define IORING_OP_READ_FIXED 4
#define IORING_OP_WRITE_FIXED 5
#define IORING_OP_POLL_ADD 6
#define IORING_OP_POLL_REMOVE 7
#define IOSQE_FIXED_FILE (1U << 0)

#define IORING_REGISTER_BUFFERS 0
#define IORING_UNREGISTER_BUFFERS 1
#define IORING_REGISTER_FILES 2
#define IORING_UNREGISTER_FILES 3
#define IORING_REGISTER_FILES_UPDATE 6
#define IORING_REGISTER_FILES_UPDATE2 14

#define IORING_ENTER_EXT_ARG (1U << 3)
#define IORING_ENTER_REGISTERED_RING (1U << 4)
#define IORING_ENTER_ABS_TIMER (1U << 5)

struct getevents_arg {
    uint64_t sigmask;
    uint32_t sigmask_sz;
    uint32_t min_wait_usec;
    uint64_t ts;
};

struct files_update {
    uint32_t offset;
    uint32_t resv;
    uint64_t fds;
};

struct rsrc_update2 {
    uint32_t offset;
    uint32_t resv;
    uint64_t data;
    uint64_t tags;
    uint32_t nr;
    uint32_t resv2;
};

struct kernel_timespec {
    int64_t tv_sec;
    int64_t tv_nsec;
};

_Static_assert(sizeof(struct getevents_arg) == 24, "io_uring_getevents_arg ABI");
_Static_assert(sizeof(struct files_update) == 16, "io_uring_files_update ABI");
_Static_assert(sizeof(struct rsrc_update2) == 32, "io_uring_rsrc_update2 ABI");

struct sqring_offsets {
    uint32_t head, tail, ring_mask, ring_entries, flags, dropped, array;
    uint32_t resv1;
    uint64_t user_addr;
};

struct cqring_offsets {
    uint32_t head, tail, ring_mask, ring_entries, overflow, cqes, flags;
    uint32_t resv1;
    uint64_t user_addr;
};

struct uring_params {
    uint32_t sq_entries, cq_entries, flags, sq_thread_cpu, sq_thread_idle;
    uint32_t features, wq_fd, resv[3];
    struct sqring_offsets sq_off;
    struct cqring_offsets cq_off;
};

struct uring_sqe {
    uint8_t opcode, flags;
    uint16_t ioprio;
    int32_t fd;
    uint64_t off;
    uint64_t addr;
    uint32_t len;
    uint32_t op_flags;
    uint64_t user_data;
    uint16_t buf_index;
    uint16_t personality;
    uint32_t file_index;
    uint64_t addr3;
    uint64_t pad;
};

struct uring_cqe {
    uint64_t user_data;
    int32_t res;
    uint32_t flags;
};

_Static_assert(sizeof(struct uring_params) == 120, "io_uring_params ABI");
_Static_assert(sizeof(struct uring_sqe) == 64, "io_uring_sqe ABI");
_Static_assert(sizeof(struct uring_cqe) == 16, "io_uring_cqe ABI");

static int failures;

static void fail(const char *what, long got, long want) {
    printf("URING-FAIL %s got=%ld want=%ld errno=%d\n", what, got, want, errno);
    failures++;
}

static void expect_ok(const char *what, long v) {
    if (v < 0) fail(what, v, 0);
}

static void expect_err(const char *what, long v, int want_errno) {
    if (v != -1 || errno != want_errno) {
        printf("URING-FAIL %s v=%ld errno=%d want_errno=%d\n",
               what, v, errno, want_errno);
        failures++;
    }
}

struct ring {
    int fd;
    struct uring_params p;
    uint8_t *sq_map;
    uint8_t *cq_map;
    struct uring_sqe *sqes;
    size_t ring_len;
    size_t sqes_len;
    volatile uint32_t *sq_head, *sq_tail;
    volatile uint32_t *sq_mask, *sq_entries;
    volatile uint32_t *sq_array;
    volatile uint32_t *cq_head, *cq_tail;
    volatile uint32_t *cq_mask, *cq_entries;
    struct uring_cqe *cqes;
};

static int ring_init(struct ring *r, uint32_t entries, uint32_t cqsize) {
    memset(r, 0, sizeof(*r));
    r->fd = syscall(SYS_io_uring_setup, entries, &r->p);
    if (r->fd < 0) return -1;
    if (!(r->p.features & IORING_FEAT_SINGLE_MMAP)) return -1;
    r->ring_len = (size_t)r->p.cq_off.cqes + (size_t)r->p.cq_entries * 16;
    r->sqes_len = (size_t)r->p.sq_entries * 64;
    r->sq_map = mmap(NULL, r->ring_len, PROT_READ | PROT_WRITE,
                     MAP_SHARED | MAP_POPULATE, r->fd, IORING_OFF_SQ_RING);
    if (r->sq_map == MAP_FAILED) return -1;
    r->cq_map = r->sq_map; /* SINGLE_MMAP */
    r->sqes = mmap(NULL, r->sqes_len, PROT_READ | PROT_WRITE,
                   MAP_SHARED | MAP_POPULATE, r->fd, IORING_OFF_SQES);
    if (r->sqes == MAP_FAILED) return -1;
    r->sq_head = (volatile uint32_t *)(r->sq_map + r->p.sq_off.head);
    r->sq_tail = (volatile uint32_t *)(r->sq_map + r->p.sq_off.tail);
    r->sq_mask = (volatile uint32_t *)(r->sq_map + r->p.sq_off.ring_mask);
    r->sq_entries = (volatile uint32_t *)(r->sq_map + r->p.sq_off.ring_entries);
    r->sq_array = (volatile uint32_t *)(r->sq_map + r->p.sq_off.array);
    r->cq_head = (volatile uint32_t *)(r->cq_map + r->p.cq_off.head);
    r->cq_tail = (volatile uint32_t *)(r->cq_map + r->p.cq_off.tail);
    r->cq_mask = (volatile uint32_t *)(r->cq_map + r->p.cq_off.ring_mask);
    r->cq_entries = (volatile uint32_t *)(r->cq_map + r->p.cq_off.ring_entries);
    r->cqes = (struct uring_cqe *)(r->cq_map + r->p.cq_off.cqes);
    (void)cqsize;
    return 0;
}

static void ring_destroy(struct ring *r) {
    if (r->sqes && r->sqes != MAP_FAILED) munmap(r->sqes, r->sqes_len);
    if (r->sq_map && r->sq_map != MAP_FAILED) munmap(r->sq_map, r->ring_len);
    if (r->fd >= 0) close(r->fd);
    r->fd = -1;
}

static int submit_one(struct ring *r, struct uring_sqe *sqe) {
    uint32_t tail = *r->sq_tail;
    uint32_t idx = tail & *r->sq_mask;
    sqe->addr3 = 0;
    sqe->pad = 0;
    memcpy(&r->sqes[idx], sqe, sizeof(*sqe));
    r->sq_array[idx] = idx;
    __sync_synchronize();
    *r->sq_tail = tail + 1;
    return (int)syscall(SYS_io_uring_enter, r->fd, 1, 0, 0, NULL, 0);
}

static int wait_cqe(struct ring *r, struct uring_cqe *out) {
    for (;;) {
        if (*r->cq_head != *r->cq_tail) {
            *out = r->cqes[*r->cq_head & *r->cq_mask];
            __sync_synchronize();
            *r->cq_head = *r->cq_head + 1;
            return 0;
        }
        long v = syscall(SYS_io_uring_enter, r->fd, 0, 1,
                         IORING_ENTER_GETEVENTS, NULL, 0);
        if (v < 0 && errno == EINTR) continue;
        if (v < 0) return -1;
    }
}

static void cqe_expect(struct ring *r, const char *what, uint64_t user_data,
                       long want_res) {
    struct uring_cqe cqe;
    if (wait_cqe(r, &cqe) < 0) {
        fail(what, -1, 0);
        return;
    }
    if (cqe.user_data != user_data || cqe.res != want_res) {
        printf("URING-FAIL %s ud=%llu/%llu res=%d/%ld\n", what,
               (unsigned long long)cqe.user_data, (unsigned long long)user_data,
               cqe.res, want_res);
        failures++;
    }
}

static int enter_get(struct ring *r, uint32_t submit, uint32_t min) {
    return (int)syscall(SYS_io_uring_enter, r->fd, submit, min,
                        IORING_ENTER_GETEVENTS, NULL, 0);
}

/* Current time in milliseconds, from CLOCK_MONOTONIC. */
static int64_t now_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (int64_t)ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
}

/* Enter with IORING_ENTER_EXT_ARG: `ms` is a relative deadline, `sigmask`
 * (or NULL) temporarily replaces the blocked set for the wait. */
static long enter_ext(struct ring *r, uint32_t submit, uint32_t min,
                      const struct kernel_timespec *ts, const sigset_t *sigmask) {
    struct getevents_arg arg;
    memset(&arg, 0, sizeof(arg));
    if (sigmask) {
        arg.sigmask = (uint64_t)(uintptr_t)sigmask;
        arg.sigmask_sz = 8;
    }
    arg.ts = (uint64_t)(uintptr_t)ts;
    return syscall(SYS_io_uring_enter, r->fd, submit, min,
                   IORING_ENTER_GETEVENTS | IORING_ENTER_EXT_ARG, &arg,
                   sizeof(arg));
}

static void test_setup_errors(void) {
    struct uring_params p;
    memset(&p, 0, sizeof(p));
    expect_err("setup-entries-1",
               syscall(SYS_io_uring_setup, 1, &p), EINVAL);
    expect_err("setup-entries-4097",
               syscall(SYS_io_uring_setup, 4097, &p), EINVAL);
}

static void test_setup_flags(void) {
    struct uring_params p;
    memset(&p, 0, sizeof(p));
    p.flags = 1U << 1; /* IORING_SETUP_SQPOLL */
    expect_err("setup-sqpoll", syscall(SYS_io_uring_setup, 8, &p), EINVAL);
    memset(&p, 0, sizeof(p));
    p.flags = 1U << 2; /* IORING_SETUP_IOPOLL */
    expect_err("setup-iopoll", syscall(SYS_io_uring_setup, 8, &p), EINVAL);
    expect_err("setup-null-params", syscall(SYS_io_uring_setup, 8, 0), EFAULT);
    memset(&p, 0, sizeof(p));
    p.flags = IORING_SETUP_CQSIZE;
    p.cq_entries = 4; /* smaller than 8 SQ entries */
    expect_err("setup-cqsize-small", syscall(SYS_io_uring_setup, 8, &p), EINVAL);
}

static void test_nop_order(struct ring *r) {
    struct uring_sqe sqe;
    uint64_t i;
    for (i = 1; i <= 3; i++) {
        memset(&sqe, 0, sizeof(sqe));
        sqe.opcode = IORING_OP_NOP;
        sqe.user_data = 0x1000 + i;
        expect_ok("nop-submit", submit_one(r, &sqe));
    }
    /* Drain one CQE at a time; order must match submission order. */
    struct uring_cqe cqe;
    for (i = 1; i <= 3; i++) {
        if (wait_cqe(r, &cqe) < 0 || cqe.user_data != 0x1000 + i ||
            cqe.res != 0) {
            printf("URING-FAIL order i=%llu ud=%llu res=%d\n",
                   (unsigned long long)i, (unsigned long long)cqe.user_data,
                   cqe.res);
            failures++;
        }
    }
    printf("URING-NOP-OK\n");
    printf("URING-ORDER-OK\n");
}

static void test_file_io(struct ring *r) {
    char tmpl[] = "/tmp/uring-XXXXXX";
    int ffd = mkstemp(tmpl);
    if (ffd < 0) { fail("mkstemp", -1, 0); return; }
    unlink(tmpl);

    const char *part1 = "io_uring-";
    const char *part2 = "data-0123456789";
    size_t total = strlen(part1) + strlen(part2);
    struct iovec iov[2];
    iov[0].iov_base = (void *)part1;
    iov[0].iov_len = strlen(part1);
    iov[1].iov_base = (void *)part2;
    iov[1].iov_len = strlen(part2);

    struct uring_sqe sqe;
    memset(&sqe, 0, sizeof(sqe));
    sqe.opcode = IORING_OP_WRITEV;
    sqe.fd = ffd;
    sqe.off = 0;
    sqe.addr = (uintptr_t)iov;
    sqe.len = 2;
    sqe.user_data = 0x2001;
    {
        uint32_t tail = *r->sq_tail;
        uint32_t idx = tail & *r->sq_mask;
        memcpy(&r->sqes[idx], &sqe, sizeof(sqe));
        r->sq_array[idx] = idx;
        __sync_synchronize();
        *r->sq_tail = tail + 1;
    }
    if (enter_get(r, 1, 1) < 0) fail("writev-submit", -1, 0);
    cqe_expect(r, "writev", 0x2001, (long)total);

    char host[64];
    memset(host, 0, sizeof(host));
    if (pread(ffd, host, total, 0) != (ssize_t)total ||
        memcmp(host, "io_uring-data-0123456789", total) != 0) {
        fail("writev-data", (long)pread(ffd, host, total, 0), (long)total);
    }
    printf("URING-WRITEV-OK\n");

    char rb[64];
    memset(rb, 0, sizeof(rb));
    struct iovec riov[1];
    riov[0].iov_base = rb;
    riov[0].iov_len = total;
    memset(&sqe, 0, sizeof(sqe));
    sqe.opcode = IORING_OP_READV;
    sqe.fd = ffd;
    sqe.off = 0;
    sqe.addr = (uintptr_t)riov;
    sqe.len = 1;
    sqe.user_data = 0x2002;
    if (submit_one(r, &sqe) < 0) fail("readv-enter", -1, 0);
    cqe_expect(r, "readv", 0x2002, (long)total);
    if (memcmp(rb, "io_uring-data-0123456789", total) != 0) {
        fail("readv-data", 0, (long)total);
    }

    /* Explicit offset: read only the 9-byte second chunk from offset 9. */
    memset(rb, 0, sizeof(rb));
    riov[0].iov_len = 9;
    memset(&sqe, 0, sizeof(sqe));
    sqe.opcode = IORING_OP_READV;
    sqe.fd = ffd;
    sqe.off = 9;
    sqe.addr = (uintptr_t)riov;
    sqe.len = 1;
    sqe.user_data = 0x2003;
    if (submit_one(r, &sqe) < 0) fail("readv-off-enter", -1, 0);
    cqe_expect(r, "readv-off", 0x2003, 9);
    if (memcmp(rb, "data-0123", 9) != 0) fail("readv-off-data", 0, 9);
    printf("URING-READV-OK\n");

    memset(&sqe, 0, sizeof(sqe));
    sqe.opcode = IORING_OP_FSYNC;
    sqe.fd = ffd;
    sqe.op_flags = 1; /* IORING_FSYNC_DATASYNC */
    sqe.user_data = 0x2004;
    if (submit_one(r, &sqe) < 0) fail("fsync-enter", -1, 0);
    cqe_expect(r, "fsync", 0x2004, 0);
    printf("URING-FSYNC-OK\n");

    /* Registered-file phase: keep the OpenFile alive after close(fd). */
    int regfd = ffd;
    expect_ok("register-files",
              syscall(SYS_io_uring_register, r->fd, IORING_REGISTER_FILES,
                      &regfd, 1));
    close(ffd);
    ffd = -1;

    memset(rb, 0, sizeof(rb));
    riov[0].iov_len = total;
    memset(&sqe, 0, sizeof(sqe));
    sqe.opcode = IORING_OP_READV;
    sqe.flags = IOSQE_FIXED_FILE;
    sqe.fd = 0; /* with IOSQE_FIXED_FILE the slot comes from sqe->fd */
    sqe.off = 0;
    sqe.addr = (uintptr_t)riov;
    sqe.len = 1;
    sqe.user_data = 0x2005;
    if (submit_one(r, &sqe) < 0) fail("fixed-readv-enter", -1, 0);
    cqe_expect(r, "fixed-readv", 0x2005, (long)total);
    if (memcmp(rb, "io_uring-data-0123456789", total) != 0) {
        fail("fixed-readv-data", 0, (long)total);
    }
    expect_ok("unregister-files",
              syscall(SYS_io_uring_register, r->fd, IORING_UNREGISTER_FILES,
                      0, 0));
    memset(rb, 0, sizeof(rb));
    memset(&sqe, 0, sizeof(sqe));
    sqe.opcode = IORING_OP_READV;
    sqe.flags = IOSQE_FIXED_FILE;
    sqe.fd = 0; /* with IOSQE_FIXED_FILE the slot comes from sqe->fd */
    sqe.off = 0;
    sqe.addr = (uintptr_t)riov;
    sqe.len = 1;
    sqe.user_data = 0x2006;
    if (submit_one(r, &sqe) < 0) fail("fixed-readv-gone-enter", -1, 0);
    cqe_expect(r, "fixed-readv-gone", 0x2006, -EBADF);
    printf("URING-FILES-OK\n");
}

static void test_buffers(struct ring *r, int ffd) {
    static uint8_t buf[64] __attribute__((aligned(4096)));
    memset(buf, 0, sizeof(buf));
    struct iovec iov;
    iov.iov_base = buf;
    iov.iov_len = sizeof(buf);
    expect_ok("register-buffers",
              syscall(SYS_io_uring_register, r->fd, IORING_REGISTER_BUFFERS,
                      &iov, 1));
    struct uring_sqe sqe;
    memset(&sqe, 0, sizeof(sqe));
    sqe.opcode = IORING_OP_READ_FIXED;
    sqe.fd = ffd;
    sqe.off = 0;
    sqe.addr = 4;
    sqe.len = 8;
    sqe.buf_index = 0;
    sqe.user_data = 0x3001;
    if (submit_one(r, &sqe) < 0) fail("read-fixed-enter", -1, 0);
    cqe_expect(r, "read-fixed", 0x3001, 8);
    if (memcmp(buf + 4, "io_uring", 8) != 0) fail("read-fixed-data", 0, 8);
    expect_ok("unregister-buffers",
              syscall(SYS_io_uring_register, r->fd, IORING_UNREGISTER_BUFFERS,
                      0, 0));
    memset(&sqe, 0, sizeof(sqe));
    sqe.opcode = IORING_OP_READ_FIXED;
    sqe.fd = ffd;
    sqe.off = 0;
    sqe.len = 8;
    sqe.buf_index = 0;
    sqe.user_data = 0x3002;
    if (submit_one(r, &sqe) < 0) fail("read-fixed-gone-enter", -1, 0);
    cqe_expect(r, "read-fixed-gone", 0x3002, -EINVAL);
    printf("URING-BUFFERS-OK\n");
}

static void test_poll(struct ring *r) {
    int p[2];
    if (pipe(p) != 0) { fail("pipe", -1, 0); return; }
    struct uring_sqe sqe;
    memset(&sqe, 0, sizeof(sqe));
    sqe.opcode = IORING_OP_POLL_ADD;
    sqe.fd = p[0];
    sqe.op_flags = 0x1; /* POLLIN */
    sqe.user_data = 0x4001;
    if (submit_one(r, &sqe) < 0) fail("poll-enter", -1, 0);
    if (*r->cq_head != *r->cq_tail) fail("poll-early-cqe", 1, 0);
    if (write(p[1], "x", 1) != 1) fail("poll-write", -1, 0);
    cqe_expect(r, "poll", 0x4001, 0x1);
    close(p[1]);
    close(p[0]);

    memset(&sqe, 0, sizeof(sqe));
    sqe.opcode = IORING_OP_POLL_ADD;
    sqe.fd = 9999;
    sqe.op_flags = 0x1;
    sqe.user_data = 0x4002;
    if (submit_one(r, &sqe) < 0) fail("poll-bad-enter", -1, 0);
    cqe_expect(r, "poll-bad", 0x4002, -EBADF);
    printf("URING-POLL-OK\n");
}

/// `IORING_ENTER_EXT_ARG`: the `ts` is a real relative deadline, the sigmask
/// applies to the wait, and a pending-but-blocked signal must not cut the
/// wait short.  Every expectation here was checked against Linux 7.0 first;
/// note that `nsec >= 1e9` and a negative relative timeout are normalised,
/// not rejected.
static void test_ext_arg(void) {
    struct ring r;
    if (ring_init(&r, 8, 0) < 0) {
        fail("ext-ring-init", r.fd, 0);
        return;
    }
    /* No completions are possible: only the deadline can end the wait. */
    struct kernel_timespec ts = {0, 100 * 1000000LL};
    int64_t t0 = now_ms();
    errno = 0;
    long v = enter_ext(&r, 0, 1, &ts, NULL);
    int64_t elapsed = now_ms() - t0;
    if (v != -1 || errno != ETIME) {
        printf("URING-FAIL ext-timeout v=%ld errno=%d\n", v, errno);
        failures++;
    } else if (elapsed < 80 || elapsed > 15000) {
        /* The ETIME result above is the contract.  The wall-clock bound only
         * rejects an immediate or wildly late return; a shared KVM host can
         * deschedule the vCPU for several seconds, which is not a kernel
         * sleep.  Keep a generous ceiling so host load cannot fail the ABI
         * test while still catching a missed deadline. */
        printf("URING-FAIL ext-timeout-elapsed ms=%lld\n", (long long)elapsed);
        failures++;
    } else {
        printf("URING-EXTARG-TIMEOUT-OK ms=%lld\n", (long long)elapsed);
    }

    /* The struct size is part of the ABI: a wrong `argsz` is EINVAL. */
    struct getevents_arg arg;
    memset(&arg, 0, sizeof(arg));
    expect_err("ext-bad-argsz",
               syscall(SYS_io_uring_enter, r.fd, 0, 1,
                       IORING_ENTER_GETEVENTS | IORING_ENTER_EXT_ARG,
                       &arg, sizeof(arg) - 1), EINVAL);
    /* A non-NULL sigmask whose size this kernel does not know is EINVAL. */
    arg.sigmask = (uint64_t)(uintptr_t)&arg;
    arg.sigmask_sz = 4;
    expect_err("ext-bad-sigmask-sz",
               syscall(SYS_io_uring_enter, r.fd, 0, 1,
                       IORING_ENTER_GETEVENTS | IORING_ENTER_EXT_ARG,
                       &arg, sizeof(arg)), EINVAL);
    /* A NULL sigmask ignores `sigmask_sz`, exactly like `set_user_sigmask`:
     * the wait still honours its deadline instead of failing. */
    arg.sigmask = 0;
    arg.sigmask_sz = 4;
    arg.ts = (uint64_t)(uintptr_t)&ts;
    v = syscall(SYS_io_uring_enter, r.fd, 0, 1,
                IORING_ENTER_GETEVENTS | IORING_ENTER_EXT_ARG, &arg,
                sizeof(arg));
    if (v != -1 || errno != ETIME) {
        printf("URING-FAIL ext-null-sigmask v=%ld errno=%d\n", v, errno);
        failures++;
    }

    /* A negative relative timeout is an already-expired deadline (verified
     * on Linux: ETIME at once, not EINVAL). */
    struct kernel_timespec bad = {-1, 0};
    t0 = now_ms();
    errno = 0;
    v = enter_ext(&r, 0, 1, &bad, NULL);
    elapsed = now_ms() - t0;
    if (v != -1 || errno != ETIME) {
        printf("URING-FAIL ext-negative-ts v=%ld errno=%d\n", v, errno);
        failures++;
    } else if (elapsed > 500) {
        printf("URING-FAIL ext-negative-ts-slow ms=%lld\n", (long long)elapsed);
        failures++;
    }

    /* `nsec >= 1e9` carries into seconds instead of being rejected: Linux
     * waits the full second, so the deadline must not fire early. */
    struct kernel_timespec carry = {0, 1000000000LL};
    t0 = now_ms();
    errno = 0;
    v = enter_ext(&r, 0, 1, &carry, NULL);
    elapsed = now_ms() - t0;
    if (v != -1 || errno != ETIME) {
        printf("URING-FAIL ext-nsec-carry v=%ld errno=%d\n", v, errno);
        failures++;
    } else if (elapsed < 900) {
        printf("URING-FAIL ext-nsec-carry-early ms=%lld\n", (long long)elapsed);
        failures++;
    }

    /* A pending, blocked SIGUSR1 does NOT interrupt the wait. */
    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = SIG_IGN;
    sigaction(SIGUSR1, &sa, NULL);
    sigset_t block, old, empty;
    sigemptyset(&block);
    sigaddset(&block, SIGUSR1);
    sigemptyset(&empty);
    sigprocmask(SIG_BLOCK, &block, &old);
    kill(getpid(), SIGUSR1);

    struct kernel_timespec short_ts = {0, 100 * 1000000LL};
    t0 = now_ms();
    errno = 0;
    v = enter_ext(&r, 0, 1, &short_ts, NULL);
    elapsed = now_ms() - t0;
    if (v != -1 || errno != ETIME) {
        printf("URING-FAIL ext-blocked-signal v=%ld errno=%d\n", v, errno);
        failures++;
    } else if (elapsed < 80) {
        printf("URING-FAIL ext-blocked-signal-early ms=%lld\n",
               (long long)elapsed);
        failures++;
    } else {
        printf("URING-EXTARG-BLOCKED-OK ms=%lld\n", (long long)elapsed);
    }

    /* The EXT_ARG sigmask *replaces* the blocked set for this wait.  Passing
     * the empty set unblocks the pending SIGUSR1, so the wait must return
     * EINTR immediately instead of sleeping out the 5 s deadline. */
    struct kernel_timespec long_ts = {5, 0};
    t0 = now_ms();
    errno = 0;
    v = enter_ext(&r, 0, 1, &long_ts, &empty);
    elapsed = now_ms() - t0;
    if (v != -1 || errno != EINTR) {
        printf("URING-FAIL ext-mask-unblocks v=%ld errno=%d\n", v, errno);
        failures++;
    } else if (elapsed > 2000) {
        printf("URING-FAIL ext-mask-unblocks-late ms=%lld\n",
               (long long)elapsed);
        failures++;
    } else {
        printf("URING-EXTARG-MASK-OK ms=%lld\n", (long long)elapsed);
    }
    /* Passing the *blocking* set instead keeps it blocked, so the deadline
     * is what ends the wait and the signal stays pending. */
    errno = 0;
    v = enter_ext(&r, 0, 1, &short_ts, &block);
    if (v != -1 || errno != ETIME) {
        printf("URING-FAIL ext-mask-keeps-blocked v=%ld errno=%d\n", v, errno);
        failures++;
    }
    sigprocmask(SIG_SETMASK, &old, NULL);

    /* Unblock so the signal is consumed instead of leaking into the rest of
     * the probe.  Where exactly it is dequeued is deliberately not asserted:
     * Linux dequeues it while interrupting the wait, this kernel defers
     * delivery to the syscall exit, and both are valid. */
    sigprocmask(SIG_UNBLOCK, &block, NULL);

    /* `IORING_ENTER_ABS_TIMER` (bit 5) is not modelled: an app asking for an
     * absolute deadline must be told, not silently given a relative one.
     * `IORING_ENTER_REGISTERED_RING` (bit 4) is worse to ignore, because it
     * reinterprets `fd` as a table index. */
    memset(&arg, 0, sizeof(arg));
    expect_err("ext-abs-timer",
               syscall(SYS_io_uring_enter, r.fd, 0, 0,
                       IORING_ENTER_ABS_TIMER, &arg, sizeof(arg)), EOPNOTSUPP);
    expect_err("ext-registered-ring",
               syscall(SYS_io_uring_enter, r.fd, 0, 0,
                       IORING_ENTER_REGISTERED_RING, &arg, sizeof(arg)),
               EOPNOTSUPP);
    /* `min_wait_usec` (bytes 12..15, not padding) has no meaning without
     * IORING_FEAT_MIN_TIMEOUT; refusing it beats returning early. */
    memset(&arg, 0, sizeof(arg));
    arg.min_wait_usec = 1000;
    expect_err("ext-min-wait",
               syscall(SYS_io_uring_enter, r.fd, 0, 1,
                       IORING_ENTER_GETEVENTS | IORING_ENTER_EXT_ARG, &arg,
                       sizeof(arg)), EOPNOTSUPP);

    /* A timeout that a real completion beats: the wait returns 0 and the
     * CQE is available, not ETIME. */
    struct uring_sqe sqe;
    memset(&sqe, 0, sizeof(sqe));
    sqe.opcode = IORING_OP_NOP;
    sqe.user_data = 0x6101;
    if (submit_one(&r, &sqe) < 0) fail("ext-satisfied-enter", -1, 0);
    struct kernel_timespec generous = {5, 0};
    errno = 0;
    v = enter_ext(&r, 0, 1, &generous, NULL);
    if (v != 0) {
        printf("URING-FAIL ext-satisfied v=%ld errno=%d\n", v, errno);
        failures++;
    }
    cqe_expect(&r, "ext-satisfied", 0x6101, 0);

    ring_destroy(&r);
    printf("URING-EXTARG-OK\n");
}

/// Submit one fixed-file READV against slot `idx` and return its CQE result.
static long read_fixed_slot(struct ring *r, uint32_t idx, char *buf, uint64_t ud) {
    struct iovec iov = {buf, 4};
    struct uring_sqe sqe;
    memset(&sqe, 0, sizeof(sqe));
    sqe.opcode = IORING_OP_READV;
    sqe.flags = IOSQE_FIXED_FILE;
    /* With IOSQE_FIXED_FILE, Linux reads the slot from `sqe->fd`. */
    sqe.fd = (int32_t)idx;
    sqe.off = 0;
    sqe.addr = (uintptr_t)&iov;
    sqe.len = 1;
    sqe.user_data = ud;
    if (submit_one(r, &sqe) < 0) return -9999;
    /* Several phases share one ring.  Drain any completion that does not
     * belong to this request (Linux posts deferred resource-release CQEs after
     * a tagged `FILES_UPDATE2`) and return the matching one. */
    for (unsigned spin = 0; spin < 64; spin++) {
        struct uring_cqe cqe;
        if (wait_cqe(r, &cqe) < 0) return -9998;
        if (cqe.user_data == ud) return cqe.res;
    }
    return -9997;
}

/// `IORING_REGISTER_FILES_UPDATE`/`_UPDATE2`: replace fixed-file slots in
/// place.  Every expectation was verified against Linux first: `-2` skips,
/// `-1` clears, a bad fd clears its slot and stops the update with a partial
/// success count, and an unregistered ring reports ENXIO.
static void test_files_update(void) {
    struct ring r;
    if (ring_init(&r, 8, 0) < 0) {
        fail("upd-ring-init", r.fd, 0);
        return;
    }
    char ta[] = "/tmp/uring-upd-a-XXXXXX";
    char tb[] = "/tmp/uring-upd-b-XXXXXX";
    char tc[] = "/tmp/uring-upd-c-XXXXXX";
    int fa = mkstemp(ta);
    int fb = mkstemp(tb);
    int fc = mkstemp(tc);
    if (fa < 0 || fb < 0 || fc < 0) {
        fail("upd-mkstemp", -1, 0);
        if (fa >= 0) { close(fa); unlink(ta); }
        if (fb >= 0) { close(fb); unlink(tb); }
        if (fc >= 0) { close(fc); unlink(tc); }
        ring_destroy(&r);
        return;
    }
    unlink(ta);
    unlink(tb);
    unlink(tc);
    if (write(fa, "AAAA", 4) != 4) fail("upd-write-a", -1, 0);
    if (write(fb, "BBBB", 4) != 4) fail("upd-write-b", -1, 0);
    if (write(fc, "CCCC", 4) != 4) fail("upd-write-c", -1, 0);

    int reg[3] = {fa, fb, fc};
    expect_ok("upd-register",
              syscall(SYS_io_uring_register, r.fd, IORING_REGISTER_FILES, reg, 3));

    /* The fixed-file slot comes from `sqe->fd`, so index 1 must read "BBBB".
     * Using `file_index` instead (all zeroes here) would read slot 0. */
    char buf[8];
    memset(buf, 0, sizeof(buf));
    long got = read_fixed_slot(&r, 1, buf, 0x6001);
    if (got != 4 || memcmp(buf, "BBBB", 4) != 0) {
        printf("URING-FAIL upd-fixed-index res=%ld data=%.4s\n", got, buf);
        failures++;
    }
    memset(buf, 0, sizeof(buf));
    if (read_fixed_slot(&r, 3, buf, 0x6002) != -EBADF)
        fail("upd-fixed-out-of-range", 0, -EBADF);

    /* Replace slot 0 with file C through the legacy 16-byte struct; the
     * return value is the number of entries processed, not 0. */
    int only_c[1] = {fc};
    struct files_update up;
    memset(&up, 0, sizeof(up));
    up.offset = 0;
    up.fds = (uint64_t)(uintptr_t)only_c;
    errno = 0;
    long ret = syscall(SYS_io_uring_register, r.fd, IORING_REGISTER_FILES_UPDATE,
                       &up, 1);
    if (ret != 1) {
        printf("URING-FAIL upd-files-update ret=%ld errno=%d\n", ret, errno);
        failures++;
    }
    memset(buf, 0, sizeof(buf));
    got = read_fixed_slot(&r, 0, buf, 0x6003);
    if (got != 4 || memcmp(buf, "CCCC", 4) != 0) {
        printf("URING-FAIL upd-read-c res=%ld data=%.4s\n", got, buf);
        failures++;
    }

    /* `-2` leaves the slot alone, so the data must not change. */
    int skip[1] = {-2};
    up.fds = (uint64_t)(uintptr_t)skip;
    errno = 0;
    ret = syscall(SYS_io_uring_register, r.fd, IORING_REGISTER_FILES_UPDATE,
                  &up, 1);
    if (ret != 1) {
        printf("URING-FAIL upd-skip ret=%ld errno=%d\n", ret, errno);
        failures++;
    }
    memset(buf, 0, sizeof(buf));
    got = read_fixed_slot(&r, 0, buf, 0x6004);
    if (got != 4 || memcmp(buf, "CCCC", 4) != 0) {
        printf("URING-FAIL upd-skip-read res=%ld data=%.4s\n", got, buf);
        failures++;
    }

    /* `[valid, bad]` is a *partial* success on Linux: entry 0 is replaced,
     * entry 1 is cleared, and the call returns 1 (the processed count). */
    int part[2] = {fb, 9999};
    up.offset = 0;
    up.fds = (uint64_t)(uintptr_t)part;
    errno = 0;
    ret = syscall(SYS_io_uring_register, r.fd, IORING_REGISTER_FILES_UPDATE,
                  &up, 2);
    if (ret != 1) {
        printf("URING-FAIL upd-partial ret=%ld errno=%d\n", ret, errno);
        failures++;
    }
    memset(buf, 0, sizeof(buf));
    got = read_fixed_slot(&r, 0, buf, 0x6005);
    if (got != 4 || memcmp(buf, "BBBB", 4) != 0) {
        printf("URING-FAIL upd-partial-read0 res=%ld data=%.4s\n", got, buf);
        failures++;
    }
    if (read_fixed_slot(&r, 1, buf, 0x6006) != -EBADF)
        fail("upd-partial-cleared", 0, -EBADF);

    /* `-1` clears a slot; a fixed read on it then reports EBADF. */
    int clear[1] = {-1};
    up.offset = 0;
    up.fds = (uint64_t)(uintptr_t)clear;
    errno = 0;
    ret = syscall(SYS_io_uring_register, r.fd, IORING_REGISTER_FILES_UPDATE,
                  &up, 1);
    if (ret != 1) {
        printf("URING-FAIL upd-clear ret=%ld errno=%d\n", ret, errno);
        failures++;
    }
    if (read_fixed_slot(&r, 0, buf, 0x6007) != -EBADF)
        fail("upd-clear-read", 0, -EBADF);

    /* Bounds: an update past the registered length is EINVAL, `nr_args == 0`
     * is EINVAL, and a non-zero `resv` is EINVAL. */
    up.offset = 2;
    up.fds = (uint64_t)(uintptr_t)only_c;
    expect_err("upd-past-end",
               syscall(SYS_io_uring_register, r.fd, IORING_REGISTER_FILES_UPDATE,
                       &up, 2), EINVAL);
    up.offset = 0;
    expect_err("upd-nr0",
               syscall(SYS_io_uring_register, r.fd, IORING_REGISTER_FILES_UPDATE,
                       &up, 0), EINVAL);
    struct files_update bad_up;
    memset(&bad_up, 0, sizeof(bad_up));
    bad_up.resv = 1;
    bad_up.fds = (uint64_t)(uintptr_t)only_c;
    expect_err("upd-resv",
               syscall(SYS_io_uring_register, r.fd, IORING_REGISTER_FILES_UPDATE,
                       &bad_up, 1), EINVAL);

    /* The 32-byte UPDATE2 form carries its own count. */
    int two_c[2] = {fc, fb};
    struct rsrc_update2 up2;
    memset(&up2, 0, sizeof(up2));
    up2.offset = 0;
    up2.data = (uint64_t)(uintptr_t)two_c;
    up2.nr = 2;
    errno = 0;
    ret = syscall(SYS_io_uring_register, r.fd, IORING_REGISTER_FILES_UPDATE2,
                  &up2, sizeof(up2));
    if (ret != 2) {
        printf("URING-FAIL upd-update2 ret=%ld errno=%d\n", ret, errno);
        failures++;
    }
    memset(buf, 0, sizeof(buf));
    got = read_fixed_slot(&r, 0, buf, 0x6008);
    if (got != 4 || memcmp(buf, "CCCC", 4) != 0) {
        printf("URING-FAIL upd-update2-read0 res=%ld data=%.4s\n", got, buf);
        failures++;
    }
    memset(buf, 0, sizeof(buf));
    got = read_fixed_slot(&r, 1, buf, 0x6009);
    if (got != 4 || memcmp(buf, "BBBB", 4) != 0) {
        printf("URING-FAIL upd-update2-read1 res=%ld data=%.4s\n", got, buf);
        failures++;
    }
    /* `nr_args` must be exactly the 32-byte struct and `nr` non-zero. */
    expect_err("upd-update2-size",
               syscall(SYS_io_uring_register, r.fd, IORING_REGISTER_FILES_UPDATE2,
                       &up2, 31), EINVAL);
    up2.nr = 0;
    expect_err("upd-update2-nr0",
               syscall(SYS_io_uring_register, r.fd, IORING_REGISTER_FILES_UPDATE2,
                       &up2, sizeof(up2)), EINVAL);
    up2.nr = 2;
    /* Tags are accepted (this model does not advertise IORING_FEAT_RSRC_TAGS
     * and never reads them back), which is what Linux does as well.  Note
     * that Linux queues the replaced files' release as task_work and posts
     * those CQEs at a later ring operation, so a tagged update is only
     * checked for its return value here; the ring stays usable either way. */
    uint64_t tags[2] = {11, 12};
    up2.tags = (uint64_t)(uintptr_t)tags;
    errno = 0;
    ret = syscall(SYS_io_uring_register, r.fd, IORING_REGISTER_FILES_UPDATE2,
                  &up2, sizeof(up2));
    if (ret != 2) {
        printf("URING-FAIL upd-update2-tags ret=%ld errno=%d\n", ret, errno);
        failures++;
    }
    up2.tags = 0;
    /* The slots themselves are still the two files we just installed. */
    memset(buf, 0, sizeof(buf));
    got = read_fixed_slot(&r, 0, buf, 0x600a);
    if (got != 4 || memcmp(buf, "CCCC", 4) != 0) {
        printf("URING-FAIL upd-update2-tags-read res=%ld data=%.4s\n", got, buf);
        failures++;
    }

    expect_ok("upd-unregister",
              syscall(SYS_io_uring_register, r.fd, IORING_UNREGISTER_FILES, 0, 0));
    /* Unregistering again with no table is ENXIO, like Linux. */
    expect_err("upd-unregister-twice",
               syscall(SYS_io_uring_register, r.fd, IORING_UNREGISTER_FILES, 0, 0),
               ENXIO);
    /* With no table registered an update is ENXIO, not EINVAL. */
    up.offset = 0;
    up.fds = (uint64_t)(uintptr_t)only_c;
    expect_err("upd-unregistered",
               syscall(SYS_io_uring_register, r.fd, IORING_REGISTER_FILES_UPDATE,
                       &up, 1), ENXIO);

    /* A sparse set: Linux accepts `-1` entries and leaves those slots empty
     * (`io_sqe_files_register`: "allow sparse sets"), so registering it must
     * succeed and a fixed read on the empty slot must be EBADF. */
    int sparse[2] = {fc, -1};
    expect_ok("upd-register-sparse",
              syscall(SYS_io_uring_register, r.fd, IORING_REGISTER_FILES, sparse, 2));
    /* A second table while one is registered is EBUSY, not a silent reset. */
    expect_err("upd-register-twice",
               syscall(SYS_io_uring_register, r.fd, IORING_REGISTER_FILES,
                       sparse, 2), EBUSY);
    memset(buf, 0, sizeof(buf));
    got = read_fixed_slot(&r, 0, buf, 0x6010);
    if (got != 4 || memcmp(buf, "CCCC", 4) != 0) {
        printf("URING-FAIL upd-sparse-read0 res=%ld data=%.4s\n", got, buf);
        failures++;
    }
    if (read_fixed_slot(&r, 1, buf, 0x6011) != -EBADF)
        fail("upd-sparse-empty", 0, -EBADF);
    expect_ok("upd-unregister-sparse",
              syscall(SYS_io_uring_register, r.fd, IORING_UNREGISTER_FILES, 0, 0));

    close(fa);
    close(fb);
    close(fc);
    ring_destroy(&r);
    printf("URING-FILES-UPDATE-OK\n");
}

/// `IORING_OP_POLL_REMOVE`: disarm a queued poll by its `user_data`.  Linux
/// completes the remove itself with 0 *first*, then the cancelled poll with
/// -ECANCELED; an unknown target is -ENOENT and malformed update fields are
/// -EINVAL.  Verified against Linux before being encoded here.
static void test_poll_remove(void) {
    struct ring r;
    if (ring_init(&r, 8, 0) < 0) {
        fail("rm-ring-init", r.fd, 0);
        return;
    }
    int p[2];
    if (pipe(p) != 0) {
        fail("rm-pipe", -1, 0);
        ring_destroy(&r);
        return;
    }
    struct uring_sqe sqe;
    memset(&sqe, 0, sizeof(sqe));
    sqe.opcode = IORING_OP_POLL_ADD;
    sqe.fd = p[0];
    sqe.op_flags = 0x1; /* POLLIN */
    sqe.user_data = 0x7001;
    if (submit_one(&r, &sqe) < 0) fail("rm-add-enter", -1, 0);
    if (*r.cq_head != *r.cq_tail) fail("rm-add-early-cqe", 1, 0);

    memset(&sqe, 0, sizeof(sqe));
    sqe.opcode = IORING_OP_POLL_REMOVE;
    sqe.addr = 0x7001; /* target poll's user_data */
    sqe.user_data = 0x7002;
    if (submit_one(&r, &sqe) < 0) fail("rm-enter", -1, 0);
    /* The remove completes 0, then the cancelled poll completes -ECANCELED. */
    cqe_expect(&r, "rm-result", 0x7002, 0);
    cqe_expect(&r, "rm-cancelled", 0x7001, -ECANCELED);
    if (*r.cq_head != *r.cq_tail) fail("rm-extra-cqe", (long)(*r.cq_tail - *r.cq_head), 0);

    /* Nothing is queued for that user_data any more. */
    memset(&sqe, 0, sizeof(sqe));
    sqe.opcode = IORING_OP_POLL_REMOVE;
    sqe.addr = 0x7001;
    sqe.user_data = 0x7003;
    if (submit_one(&r, &sqe) < 0) fail("rm-missing-enter", -1, 0);
    cqe_expect(&r, "rm-missing", 0x7003, -ENOENT);

    /* A replacement user_data is only valid with IORING_POLL_UPDATE_USER_DATA,
     * a replacement event mask only with IORING_POLL_UPDATE_EVENTS, and a
     * non-zero buf_index is always invalid (Linux `io_poll_remove_prep`). */
    memset(&sqe, 0, sizeof(sqe));
    sqe.opcode = IORING_OP_POLL_REMOVE;
    sqe.addr = 0x7001;
    sqe.off = 9;
    sqe.user_data = 0x7004;
    if (submit_one(&r, &sqe) < 0) fail("rm-off-enter", -1, 0);
    cqe_expect(&r, "rm-off", 0x7004, -EINVAL);

    memset(&sqe, 0, sizeof(sqe));
    sqe.opcode = IORING_OP_POLL_REMOVE;
    sqe.addr = 0x7001;
    sqe.op_flags = 0x1;
    sqe.user_data = 0x7005;
    if (submit_one(&r, &sqe) < 0) fail("rm-events-enter", -1, 0);
    cqe_expect(&r, "rm-events", 0x7005, -EINVAL);

    memset(&sqe, 0, sizeof(sqe));
    sqe.opcode = IORING_OP_POLL_REMOVE;
    sqe.addr = 0x7001;
    sqe.buf_index = 1;
    sqe.user_data = 0x7006;
    if (submit_one(&r, &sqe) < 0) fail("rm-bufidx-enter", -1, 0);
    cqe_expect(&r, "rm-bufidx", 0x7006, -EINVAL);

    /* Re-arming an armed poll with new events/user_data is a different
     * request; this bounded model refuses it instead of silently turning it
     * into a cancellation. */
    memset(&sqe, 0, sizeof(sqe));
    sqe.opcode = IORING_OP_POLL_ADD;
    sqe.fd = p[0];
    sqe.op_flags = 0x1;
    sqe.user_data = 0x7010;
    if (submit_one(&r, &sqe) < 0) fail("rm-readd-enter", -1, 0);
    memset(&sqe, 0, sizeof(sqe));
    sqe.opcode = IORING_OP_POLL_REMOVE;
    sqe.addr = 0x7010;
    sqe.len = 1u << 2; /* IORING_POLL_UPDATE_USER_DATA */
    sqe.off = 0x7011;
    sqe.user_data = 0x7012;
    if (submit_one(&r, &sqe) < 0) fail("rm-update-enter", -1, 0);
    cqe_expect(&r, "rm-update", 0x7012, -EOPNOTSUPP);
    /* The original poll is still armed, so a plain remove still disarms it. */
    memset(&sqe, 0, sizeof(sqe));
    sqe.opcode = IORING_OP_POLL_REMOVE;
    sqe.addr = 0x7010;
    sqe.user_data = 0x7013;
    if (submit_one(&r, &sqe) < 0) fail("rm-readd-rm-enter", -1, 0);
    cqe_expect(&r, "rm-readd-result", 0x7013, 0);
    cqe_expect(&r, "rm-readd-cancelled", 0x7010, -ECANCELED);

    close(p[1]);
    close(p[0]);
    ring_destroy(&r);
    printf("URING-POLL-REMOVE-OK\n");
}

static void test_errors(struct ring *r) {
    struct uring_sqe sqe;
    memset(&sqe, 0, sizeof(sqe));
    sqe.opcode = 250;
    sqe.user_data = 0x5001;
    if (submit_one(r, &sqe) < 0) fail("bad-op-enter", -1, 0);
    cqe_expect(r, "bad-op", 0x5001, -EINVAL);

    memset(&sqe, 0, sizeof(sqe));
    sqe.opcode = IORING_OP_NOP;
    sqe.flags = 0x4; /* IOSQE_IO_LINK */
    sqe.user_data = 0x5002;
    if (submit_one(r, &sqe) < 0) fail("bad-flags-enter", -1, 0);
    cqe_expect(r, "bad-flags", 0x5002, -EINVAL);

    memset(&sqe, 0, sizeof(sqe));
    sqe.opcode = IORING_OP_READV;
    sqe.fd = 9999;
    sqe.off = 0;
    sqe.len = 0;
    sqe.user_data = 0x5003;
    if (submit_one(r, &sqe) < 0) fail("bad-fd-enter", -1, 0);
    cqe_expect(r, "bad-fd", 0x5003, -EBADF);

    expect_err("enter-bad-fd",
               syscall(SYS_io_uring_enter, 9999, 0, 0, 0, NULL, 0), EBADF);
    expect_err("enter-bad-flags",
               syscall(SYS_io_uring_enter, r->fd, 0, 0, 2, NULL, 0), EINVAL);
    expect_err("register-bad-op",
               syscall(SYS_io_uring_register, r->fd, 99, 0, 0), EINVAL);
    expect_err("register-too-many-buffers",
               syscall(SYS_io_uring_register, r->fd, IORING_REGISTER_BUFFERS,
                       0, 17), EINVAL);
    printf("URING-ERROR-OK\n");
}

struct enter_arg { int fd; };

static void *enter_thread(void *p) {
    struct enter_arg *a = (struct enter_arg *)p;
    syscall(SYS_io_uring_enter, a->fd, 16, 0, 0, NULL, 0);
    return NULL;
}

static void test_threads(void) {
    struct ring r;
    if (ring_init(&r, 16, 0) < 0) { fail("thread-ring-setup", -1, 0); return; }
    struct uring_sqe sqe;
    for (int i = 0; i < 16; i++) {
        memset(&sqe, 0, sizeof(sqe));
        sqe.opcode = IORING_OP_NOP;
        sqe.user_data = 0x6000 + (uint64_t)i;
        uint32_t tail = *r.sq_tail;
        uint32_t idx = tail & *r.sq_mask;
        memcpy(&r.sqes[idx], &sqe, sizeof(sqe));
        r.sq_array[idx] = idx;
        __sync_synchronize();
        *r.sq_tail = tail + 1;
    }
    struct enter_arg a = { r.fd };
    pthread_t t1, t2;
    pthread_create(&t1, NULL, enter_thread, &a);
    pthread_create(&t2, NULL, enter_thread, &a);
    pthread_join(t1, NULL);
    pthread_join(t2, NULL);
    int seen = 0;
    for (int i = 0; i < 16; i++) {
        struct uring_cqe cqe;
        if (wait_cqe(&r, &cqe) < 0 || cqe.res != 0) {
            fail("thread-cqe", cqe.res, 0);
            continue;
        }
        seen++;
    }
    if (seen != 16) fail("thread-count", seen, 16);
    ring_destroy(&r);
    printf("URING-THREAD-OK\n");
}

static void test_teardown(void) {
    for (int i = 0; i < 20; i++) {
        struct uring_params p;
        memset(&p, 0, sizeof(p));
        int fd = syscall(SYS_io_uring_setup, 2, &p);
        if (fd < 0) { fail("teardown-setup", fd, 0); return; }
        if (close(fd) != 0) { fail("teardown-close", -1, 0); return; }
    }
    printf("URING-CLOSE-OK\n");
}

/* Exec-child mode: the inherited CLOEXEC ring fd and mapping are gone, and
 * the bounded ring slot can be reused 20 times. */
static int exec_child(const char *fdstr) {
    int oldfd = atoi(fdstr);
    errno = 0;
    long v = syscall(SYS_io_uring_enter, oldfd, 0, 0, 0, NULL, 0);
    if (v != -1 || errno != EBADF) {
        printf("URING-FAIL exec-fd v=%ld errno=%d\n", v, errno);
        failures++;
    }
    for (int i = 0; i < 20; i++) {
        struct uring_params p;
        memset(&p, 0, sizeof(p));
        int fd = syscall(SYS_io_uring_setup, 2, &p);
        if (fd < 0) {
            fail("exec-reuse-setup", fd, 0);
            return 1;
        }
        if (close(fd) != 0) {
            fail("exec-reuse-close", -1, 0);
            return 1;
        }
    }
    if (failures) return 1;
    printf("URING-EXEC-OK\n");
    return 0;
}

static void test_exec_teardown(void) {
    struct ring r;
    if (ring_init(&r, 8, 0) < 0) {
        fail("exec-ring-setup", -1, 0);
        return;
    }
    struct uring_sqe sqe;
    memset(&sqe, 0, sizeof(sqe));
    sqe.opcode = IORING_OP_NOP;
    sqe.user_data = 0x7001;
    if (submit_one(&r, &sqe) < 0) fail("exec-nop", -1, 0);
    cqe_expect(&r, "exec-nop", 0x7001, 0);

    pid_t pid = fork();
    if (pid < 0) {
        fail("exec-fork", -1, 0);
        ring_destroy(&r);
        return;
    }
    if (pid == 0) {
        /* Child shares the ring through fork; submit one NOP through the
         * inherited fd/mapping, then exec and let CLOEXEC drop it. */
        struct uring_sqe csqe;
        memset(&csqe, 0, sizeof(csqe));
        csqe.opcode = IORING_OP_NOP;
        csqe.user_data = 0x7002;
        if (submit_one(&r, &csqe) < 0) _exit(2);
        struct uring_cqe ccqe;
        if (wait_cqe(&r, &ccqe) < 0 || ccqe.user_data != 0x7002 ||
            ccqe.res != 0) {
            _exit(3);
        }
        char fdstr[16];
        snprintf(fdstr, sizeof(fdstr), "%d", r.fd);
        execl("/disk/bin/io-uring-probe", "io-uring-probe",
              "exec-child", fdstr, (char *)NULL);
        _exit(127);
    }
    /* Parent drops its fd/mapping; the child still owns both until exec. */
    ring_destroy(&r);
    int status = 0;
    if (waitpid(pid, &status, 0) != pid) {
        fail("exec-wait", -1, 0);
    } else if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        printf("URING-FAIL exec-child-status=%d\n", status);
        failures++;
    }
}

int main(int argc, char **argv) {
    if (argc == 3 && strcmp(argv[1], "exec-child") == 0) {
        return exec_child(argv[2]);
    }
    test_setup_errors();
    test_setup_flags();

    struct ring r;
    if (ring_init(&r, 8, 0) < 0) {
        fail("ring-init", r.fd, 0);
        return 1;
    }
    if (r.p.sq_entries != 8 || r.p.cq_entries < 8 ||
        *r.sq_entries != 8 || *r.cq_entries < 8 ||
        *r.sq_mask != 7 || *r.cq_mask != r.p.cq_entries - 1) {
        fail("setup-fields", r.p.sq_entries, 8);
    }
    printf("URING-SETUP-OK\n");

    test_nop_order(&r);
    test_file_io(&r);

    /* Re-open a file for the registered-buffer phase. */
    int ffd = open("/tmp/uring-buffer-file", O_CREAT | O_RDWR | O_TRUNC, 0600);
    if (ffd < 0) {
        fail("buffer-open", -1, 0);
    } else {
        if (write(ffd, "io_uring-buffer-data", 21) != 21)
            fail("buffer-write", -1, 0);
        test_buffers(&r, ffd);
        close(ffd);
        unlink("/tmp/uring-buffer-file");
    }

    test_poll(&r);
    test_errors(&r);
    ring_destroy(&r);
    /* Each new phase gets its own ring so a failure cannot cascade. */
    test_ext_arg();
    test_files_update();
    test_poll_remove();
    test_threads();
    test_exec_teardown();
    test_teardown();

    if (failures) {
        printf("URING-FAILED %d\n", failures);
        return 1;
    }
    printf("URING-OK\n");
    return 0;
}
