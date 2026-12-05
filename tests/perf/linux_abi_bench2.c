/* linux_abi_bench2.c: Linux x86_64 side of the native-performance lane suite.
 *
 * Matched against tests/perf/abibench2.rs.  Every timed loop issues raw
 * `syscall` instructions; printf() is only used after the loop.  The rows are
 * the same workload shape and iteration counts as the native probe so the
 * comparison is per-operation cost, not per-API.
 *
 * The io_uring row uses the real Linux io_uring UAPI (setup + mmap + enter)
 * and submits the same 16 small reads per enter as the native ring row, so
 * "batched completion ring" is compared against Linux's own batched interface.
 *
 * Built by tests/perf/bench2.py as:
 *   gcc -static -O2 -no-pie linux_abi_bench2.c -o abi2-bench-linux
 */
#define _GNU_SOURCE
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>
#include <sys/mman.h>
#include <fcntl.h>

#define N_PID   20000
#define N_TID   20000
#define N_CLOCK 20000
#define N_UNAME 20000
#define N_OPEN_CLOSE 20000
#define N_READ1 4000
#define N_WRITE8 4000
#define N_STAT 20000
#define N_DUP 20000
#define N_MMAP4K 1000
#define N_PIPE 200
#define N_FUTEX 10000
#define N_MANYFD 512
#define N_RING_IO 2560
#define N_RING_BATCH 16

#define PAGE 4096

#define SYS_READ 0
#define SYS_WRITE 1
#define SYS_CLOSE 3
#define SYS_STAT 4
#define SYS_FSTAT 5
#define SYS_MMAP 9
#define SYS_DUP 32
#define SYS_PIPE 22
#define SYS_UNAME 63
#define SYS_GETPID 39
#define SYS_GETTID 186
#define SYS_CLOCK_GETTIME 228
#define SYS_FUTEX 202
#define SYS_OPENAT 257
#define SYS_IO_URING_SETUP 425
#define SYS_IO_URING_ENTER 426
#define SYS_IO_URING_REGISTER 427

#define AT_FDCWD (-100)
#define O_RDONLY 0
#define O_RDWR 2
#define O_CREAT 0100
#define O_TRUNC 01000

#define FUTEX_WAKE 1

#define TMP_FILE "/tmp/abi2.dat"

static inline uint64_t rdtsc_begin(void)
{
    uint32_t lo, hi;
    __asm__ __volatile__("lfence\n\trdtsc" : "=a"(lo), "=d"(hi) : : "memory");
    return ((uint64_t)hi << 32) | lo;
}

static inline uint64_t rdtsc_end(void)
{
    uint32_t lo, hi;
    __asm__ __volatile__("rdtsc\n\tlfence" : "=a"(lo), "=d"(hi) : : "memory");
    return ((uint64_t)hi << 32) | lo;
}

static inline long lsyscall0(long n)
{
    long ret;
    __asm__ __volatile__("syscall" : "=a"(ret) : "a"(n)
                         : "rcx", "r11", "memory");
    return ret;
}

static inline long lsyscall1(long n, long a)
{
    long ret;
    __asm__ __volatile__("syscall" : "=a"(ret) : "a"(n), "D"(a)
                         : "rcx", "r11", "memory");
    return ret;
}

static inline long lsyscall2(long n, long a, long b)
{
    long ret;
    __asm__ __volatile__("syscall" : "=a"(ret) : "a"(n), "D"(a), "S"(b)
                         : "rcx", "r11", "memory");
    return ret;
}

static inline long lsyscall3(long n, long a, long b, long c)
{
    long ret;
    __asm__ __volatile__("syscall" : "=a"(ret) : "a"(n), "D"(a), "S"(b), "d"(c)
                         : "rcx", "r11", "memory");
    return ret;
}

static inline long lsyscall6(long n, long a, long b, long c,
                             long d, long e, long f)
{
    register long r10 __asm__("r10") = d;
    register long r8 __asm__("r8") = e;
    register long r9 __asm__("r9") = f;
    long ret;
    __asm__ __volatile__("syscall" : "=a"(ret)
                         : "a"(n), "D"(a), "S"(b), "d"(c),
                           "r"(r10), "r"(r8), "r"(r9)
                         : "rcx", "r11", "memory");
    return ret;
}

/* Emit one line with a raw write(2).  glibc stdio is block-buffered when the
 * guest console is not a tty, and the process exits through the guest's
 * _exit path, so buffered printf output can be lost before the harness reads
 * the transcript.  Every report is therefore one unbuffered write. */
static void emit(const char *s, size_t n)
{
    while (n > 0) {
        long w = lsyscall3(SYS_WRITE, 1, (long)s, (long)n);
        if (w <= 0)
            return;
        s += w;
        n -= (size_t)w;
    }
}

static void report(const char *name, uint64_t n, uint64_t total)
{
    char buf[160];
    uint64_t cpo100 = n ? total * 100 / n : 0;
    int len = snprintf(buf, sizeof(buf),
                       "LINUX %s n=%llu total=%llu cpo100=%llu\n",
                       name, (unsigned long long)n, (unsigned long long)total,
                       (unsigned long long)cpo100);
    if (len > 0)
        emit(buf, (size_t)len < sizeof(buf) ? (size_t)len : sizeof(buf) - 1);
}

static void seed_tmp(void)
{
    static char data[PAGE];
    memset(data, 0x5a, sizeof(data));
    long fd = lsyscall3(SYS_OPENAT, AT_FDCWD, (long)TMP_FILE,
                        O_RDWR | O_CREAT | O_TRUNC);
    if (fd < 0) {
        printf("LINUX seed_bad_open err=%ld\n", fd);
        return;
    }
    if (lsyscall3(SYS_WRITE, fd, (long)data, PAGE) != PAGE)
        printf("LINUX seed_bad_write\n");
    lsyscall1(SYS_CLOSE, fd);
}

static void bench_identity(void)
{
    uint64_t t0 = rdtsc_begin();
    long acc = 0;
    for (uint64_t i = 0; i < N_PID; i++)
        acc += lsyscall0(SYS_GETPID);
    uint64_t t1 = rdtsc_end();
    __asm__ __volatile__("" : : "r"(acc) : "memory");
    report("getpid", N_PID, t1 - t0);

    t0 = rdtsc_begin();
    acc = 0;
    for (uint64_t i = 0; i < N_TID; i++)
        acc += lsyscall0(SYS_GETTID);
    t1 = rdtsc_end();
    __asm__ __volatile__("" : : "r"(acc) : "memory");
    report("gettid", N_TID, t1 - t0);
}

static void bench_clock(void)
{
    unsigned long ts[2];
    uint64_t t0 = rdtsc_begin();
    long acc = 0;
    for (uint64_t i = 0; i < N_CLOCK; i++)
        acc += lsyscall2(SYS_CLOCK_GETTIME, 1 /* CLOCK_MONOTONIC */, (long)ts);
    uint64_t t1 = rdtsc_end();
    __asm__ __volatile__("" : : "r"(acc), "r"(ts[0]) : "memory");
    report("clock_gettime", N_CLOCK, t1 - t0);
}

struct utsname_shim { char buf[390]; };

static void bench_uname(void)
{
    static struct utsname_shim u;
    uint64_t t0 = rdtsc_begin();
    long acc = 0;
    for (uint64_t i = 0; i < N_UNAME; i++)
        acc += lsyscall1(SYS_UNAME, (long)&u);
    uint64_t t1 = rdtsc_end();
    __asm__ __volatile__("" : : "r"(acc), "r"(u.buf[0]) : "memory");
    report("uname", N_UNAME, t1 - t0);
}

static void bench_open_close(void)
{
    uint64_t t0 = rdtsc_begin();
    long acc = 0;
    for (uint64_t i = 0; i < N_OPEN_CLOSE; i++) {
        long fd = lsyscall3(SYS_OPENAT, AT_FDCWD, (long)TMP_FILE, O_RDWR);
        if (fd >= 0) {
            acc += fd;
            acc += lsyscall1(SYS_CLOSE, fd);
        } else {
            acc += fd;
        }
    }
    uint64_t t1 = rdtsc_end();
    __asm__ __volatile__("" : : "r"(acc) : "memory");
    report("open_close", N_OPEN_CLOSE, t1 - t0);
}

static void bench_stat(void)
{
    static unsigned char st[256];
    uint64_t t0 = rdtsc_begin();
    long acc = 0;
    for (uint64_t i = 0; i < N_STAT; i++)
        acc += lsyscall2(SYS_STAT, (long)TMP_FILE, (long)st);
    uint64_t t1 = rdtsc_end();
    __asm__ __volatile__("" : : "r"(acc), "r"(st[0]) : "memory");
    report("stat_path", N_STAT, t1 - t0);

    long fd = lsyscall3(SYS_OPENAT, AT_FDCWD, (long)TMP_FILE, O_RDWR);
    if (fd < 0) {
        printf("LINUX fstat_bad_open err=%ld\n", fd);
        return;
    }
    t0 = rdtsc_begin();
    acc = 0;
    for (uint64_t i = 0; i < N_STAT; i++)
        acc += lsyscall2(SYS_FSTAT, fd, (long)st);
    t1 = rdtsc_end();
    __asm__ __volatile__("" : : "r"(acc), "r"(st[0]) : "memory");
    report("fstat", N_STAT, t1 - t0);
    lsyscall1(SYS_CLOSE, fd);
}

static void bench_read1(void)
{
    long fd = lsyscall3(SYS_OPENAT, AT_FDCWD, (long)TMP_FILE, O_RDONLY);
    if (fd < 0) {
        printf("LINUX read_bad_open err=%ld\n", fd);
        return;
    }
    char b[8];
    uint64_t t0 = rdtsc_begin();
    long acc = 0;
    for (uint64_t i = 0; i < N_READ1; i++)
        acc += lsyscall3(SYS_READ, fd, (long)b, 1);
    uint64_t t1 = rdtsc_end();
    __asm__ __volatile__("" : : "r"(acc), "r"(b[0]) : "memory");
    report("read1", N_READ1, t1 - t0);
    lsyscall1(SYS_CLOSE, fd);
}

static void bench_write8(void)
{
    long fd = lsyscall3(SYS_OPENAT, AT_FDCWD, (long)TMP_FILE, O_RDWR);
    if (fd < 0) {
        printf("LINUX write_bad_open err=%ld\n", fd);
        return;
    }
    char buf[8];
    memset(buf, 0x5a, sizeof(buf));
    uint64_t t0 = rdtsc_begin();
    long acc = 0;
    for (uint64_t i = 0; i < N_WRITE8; i++)
        acc += lsyscall3(SYS_WRITE, fd, (long)buf, 8);
    uint64_t t1 = rdtsc_end();
    __asm__ __volatile__("" : : "r"(acc), "r"((long)buf) : "memory");
    report("write8", N_WRITE8, t1 - t0);
    lsyscall1(SYS_CLOSE, fd);
}

static void bench_dup(void)
{
    long fd = lsyscall3(SYS_OPENAT, AT_FDCWD, (long)TMP_FILE, O_RDWR);
    if (fd < 0) {
        printf("LINUX dup_bad_open err=%ld\n", fd);
        return;
    }
    uint64_t t0 = rdtsc_begin();
    long acc = 0;
    for (uint64_t i = 0; i < N_DUP; i++) {
        long d = lsyscall1(SYS_DUP, fd);
        if (d >= 0)
            acc += lsyscall1(SYS_CLOSE, d);
        else
            acc += d;
    }
    uint64_t t1 = rdtsc_end();
    __asm__ __volatile__("" : : "r"(acc) : "memory");
    report("dup_close", N_DUP, t1 - t0);
    lsyscall1(SYS_CLOSE, fd);
}

static void bench_manyfd(void)
{
    static int fds[N_MANYFD];
    uint64_t t0 = rdtsc_begin();
    for (int round = 0; round < 4; round++) {
        /* `fds` is only written for a successful open, so a failure mid-loop
         * must not be counted as live: the old code closed fds[i] for i <
         * live, where live != index once an open failed. */
        int live = 0;
        for (int i = 0; i < N_MANYFD; i++) {
            long fd = lsyscall3(SYS_OPENAT, AT_FDCWD, (long)TMP_FILE, O_RDWR);
            if (fd >= 0) {
                fds[live++] = (int)fd;
            }
        }
        for (int i = 0; i < live; i++)
            lsyscall1(SYS_CLOSE, fds[i]);
    }
    uint64_t t1 = rdtsc_end();
    __asm__ __volatile__("" : : "r"((long)fds) : "memory");
    report("manyfd_512x4", (uint64_t)N_MANYFD * 4, t1 - t0);
}

static void bench_mmap(void)
{
    uint64_t t0 = rdtsc_begin();
    long acc = 0;
    for (uint64_t i = 0; i < N_MMAP4K; i++)
        acc += lsyscall6(SYS_MMAP, 0, PAGE, 3, 0x22, -1, 0);
    uint64_t t1 = rdtsc_end();
    __asm__ __volatile__("" : : "r"(acc) : "memory");
    report("mmap4k", N_MMAP4K, t1 - t0);
}

static void bench_pipe(void)
{
    int fds[2];
    if (lsyscall1(SYS_PIPE, (long)fds) < 0) {
        printf("LINUX pipe_failed\n");
        return;
    }
    char byte = (char)0xa5, out = 0;
    uint64_t t0 = rdtsc_begin();
    long acc = 0;
    for (uint64_t i = 0; i < N_PIPE; i++) {
        acc += lsyscall3(SYS_WRITE, fds[1], (long)&byte, 1);
        acc += lsyscall3(SYS_READ, fds[0], (long)&out, 1);
    }
    uint64_t t1 = rdtsc_end();
    __asm__ __volatile__("" : : "r"(acc), "r"(out) : "memory");
    report("pipe_pingpong", N_PIPE, t1 - t0);
    lsyscall1(SYS_CLOSE, fds[0]);
    lsyscall1(SYS_CLOSE, fds[1]);
}

static void bench_futex(void)
{
    static volatile int word;
    word = 0;
    uint64_t t0 = rdtsc_begin();
    long acc = 0;
    for (uint64_t i = 0; i < N_FUTEX; i++)
        acc += lsyscall6(SYS_FUTEX, (long)&word, FUTEX_WAKE, 1, 0, 0, 0);
    uint64_t t1 = rdtsc_end();
    __asm__ __volatile__("" : : "r"(acc) : "memory");
    report("futex_wake", N_FUTEX, t1 - t0);
}

/* ---- Linux io_uring: setup a 8-entry ring and submit 16 reads per enter --- */

struct io_uring_params_shim {
    uint32_t sq_entries, cq_entries, flags, sq_thread_cpu, sq_thread_idle;
    uint32_t features, wq_fd, resv[3];
    struct { uint32_t head, tail, ring_mask, ring_entries, flags, dropped, array; } sq_off;
    struct { uint32_t head, tail, ring_mask, ring_entries, overflow, cqes; } cq_off;
};

struct io_uring_sqe_shim {
    uint8_t opcode, flags;
    uint16_t ioprio;
    int32_t fd;
    uint64_t off, addr;
    uint32_t len;
    uint32_t op_flags;
    uint64_t user_data;
    uint16_t buf_index, personality;
    int32_t splice_fd_in;
    uint64_t addr3;
    uint64_t pad[1];
};

struct io_uring_cqe_shim { uint64_t user_data; int32_t res; uint32_t flags; };

#define IORING_OP_READV 1
#define IORING_OP_READ 22

static void bench_ring(void)
{
    struct io_uring_params_shim p;
    memset(&p, 0, sizeof(p));
    long ring_fd = lsyscall2(SYS_IO_URING_SETUP, 8, (long)&p);
    if (ring_fd < 0) {
        printf("LINUX ring_unsupported err=%ld\n", ring_fd);
        return;
    }
    size_t sq_sz = p.sq_off.array + p.sq_entries * sizeof(uint32_t);
    size_t cq_sz = p.cq_off.cqes + p.cq_entries * sizeof(struct io_uring_cqe_shim);
    if (cq_sz > sq_sz) sq_sz = cq_sz;
    void *sq = mmap(0, sq_sz, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_POPULATE,
                    (int)ring_fd, 0 /* IORING_OFF_SQ_RING */);
    void *cq = mmap(0, cq_sz, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_POPULATE,
                    (int)ring_fd, 0x8000000 /* IORING_OFF_CQ_RING */);
    void *sqes = mmap(0, p.sq_entries * sizeof(struct io_uring_sqe_shim),
                      PROT_READ | PROT_WRITE, MAP_SHARED | MAP_POPULATE,
                      (int)ring_fd, 0x10000000 /* IORING_OFF_SQES */);
    if (sq == MAP_FAILED || cq == MAP_FAILED || sqes == MAP_FAILED) {
        printf("LINUX ring_mmap_failed\n");
        return;
    }
    uint32_t *sq_head = (uint32_t *)((char *)sq + p.sq_off.head);
    uint32_t *sq_tail = (uint32_t *)((char *)sq + p.sq_off.tail);
    uint32_t *sq_mask = (uint32_t *)((char *)sq + p.sq_off.ring_mask);
    uint32_t *sq_array = (uint32_t *)((char *)sq + p.sq_off.array);
    uint32_t *cq_head = (uint32_t *)((char *)cq + p.cq_off.head);
    uint32_t *cq_tail = (uint32_t *)((char *)cq + p.cq_off.tail);
    uint32_t *cq_mask = (uint32_t *)((char *)cq + p.cq_off.ring_mask);
    struct io_uring_cqe_shim *cqes =
        (struct io_uring_cqe_shim *)((char *)cq + p.cq_off.cqes);

    long fd = lsyscall3(SYS_OPENAT, AT_FDCWD, (long)TMP_FILE, O_RDONLY);
    if (fd < 0) {
        printf("LINUX ring_bad_open err=%ld\n", fd);
        return;
    }
    static char bytes[64];
    uint64_t t0 = rdtsc_begin();
    long acc = 0;
    for (uint64_t iter = 0; iter < N_RING_IO / N_RING_BATCH; iter++) {
        for (int i = 0; i < N_RING_BATCH; i++) {
            uint32_t tail = *sq_tail;
            uint32_t idx = tail & *sq_mask;
            struct io_uring_sqe_shim *sqe =
                &((struct io_uring_sqe_shim *)sqes)[idx];
            memset(sqe, 0, sizeof(*sqe));
            sqe->opcode = IORING_OP_READ;
            sqe->fd = (int32_t)fd;
            sqe->addr = (uint64_t)(uintptr_t)bytes;
            sqe->len = 1;
            sqe->off = 0;
            sqe->user_data = iter * N_RING_BATCH + i;
            sq_array[idx] = idx;
            __atomic_store_n(sq_tail, tail + 1, __ATOMIC_RELEASE);
        }
        long r = lsyscall6(SYS_IO_URING_ENTER, ring_fd, N_RING_BATCH,
                           N_RING_BATCH, 1 /* GETEVENTS */, 0, 0);
        acc += r;
        uint32_t head = *cq_head;
        uint32_t tail = __atomic_load_n(cq_tail, __ATOMIC_ACQUIRE);
        acc += (long)(tail - head);
        __atomic_store_n(cq_head, tail, __ATOMIC_RELEASE);
    }
    uint64_t t1 = rdtsc_end();
    __asm__ __volatile__("" : : "r"(acc), "r"(bytes[0]) : "memory");
    report("ring_read_batch16", N_RING_IO, t1 - t0);
    lsyscall1(SYS_CLOSE, fd);
    lsyscall1(SYS_CLOSE, ring_fd);
}

int main(void)
{
    emit("LINUX2-BENCH start\n", 21);
    seed_tmp();
    bench_identity();
    bench_clock();
    bench_uname();
    bench_open_close();
    bench_stat();
    bench_read1();
    bench_write8();
    bench_dup();
    bench_manyfd();
    bench_mmap();
    bench_pipe();
    bench_futex();
    bench_ring();
    emit("LINUX2-BENCH done\n", 20);
    return 0;
}
