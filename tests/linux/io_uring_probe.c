// Raw Linux io_uring M1 probe: no liburing, only the ABI structures and the
// three io_uring syscalls.  Proves real file data I/O, CQE ordering, error
// paths, registered files/buffers, POLL_ADD and ring teardown.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <sys/wait.h>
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
#define IOSQE_FIXED_FILE (1U << 0)

#define IORING_REGISTER_BUFFERS 0
#define IORING_UNREGISTER_BUFFERS 1
#define IORING_REGISTER_FILES 2
#define IORING_UNREGISTER_FILES 3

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
    sqe.file_index = 0;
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
    sqe.file_index = 0;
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
