/* linux_abi_bench.c: matched Linux x86_64 ABI workload timer.
 *
 * Built by tests/perf/run_bench.py as:
 *   gcc -static -O2 -no-pie linux_abi_bench.c -o abi-bench-linux
 *
 * Every timed loop uses the raw `syscall` instruction through the inline
 * helpers below; no glibc wrapper is inside a timed region.  printf() is only
 * used after a loop has finished, to emit one summary line.
 *
 * /disk probes hit the persistent FerrumFS on the ATA disk; one write costs
 * tens of milliseconds under QEMU TCG, so those use few iterations.  /tmp
 * probes use the heap-backed VFS and carry the high iteration counts.
 *
 * Modes (argv[1]):
 *   all    full iteration counts (default)
 *   quick  one tenth of the full counts, for smoke tests
 *   yield  only the two-runnable-task sched_yield probe
 */
#define _GNU_SOURCE
#include <stdint.h>
#include <stdio.h>
#include <string.h>

#define N_GETPID   100000
#define N_GETPPID  100000
#define N_OPEN_TMP 2000
#define N_WRITE_TMP 10000
#define N_READ_TMP 4000
#define N_OPEN_DISK 2000
#define N_WRITE_DISK 100
#define N_READ_DISK 1000
#define N_MMAP4K   2000
#define N_YIELD    10000
#define N_YIELD2   100
#define N_FUTEX    10000
#define N_CLOCK    10000

#define PAGE       4096
#define MMAP_BIG   (32u * 1024u * 1024u)
#define MMAP_HUGE  (64u * 1024u * 1024u)

#define SYS_READ       0
#define SYS_WRITE      1
#define SYS_CLOSE      3
#define SYS_MMAP       9
#define SYS_YIELD      24
#define SYS_GETPID     39
#define SYS_GETPPID    110
#define SYS_CLOCK_GETTIME 228
#define SYS_FUTEX      202
#define SYS_OPENAT     257

#define AT_FDCWD       (-100)
#define O_RDONLY       0
#define O_RDWR         2
#define O_CREAT        0x40
#define O_TRUNC        0x200

#define FUTEX_WAIT     0
#define FUTEX_WAKE     1

#define TMP_PATH  "/disk/abibench.tmp"
#define DAT_PATH  "/disk/abibench.dat"
#define TMP_FILE  "/tmp/abibench.tmp"
#define TMP_DATA  "/tmp/abibench.dat"

static inline uint64_t rdtsc_begin(void)
{
    uint32_t lo, hi;
    __asm__ __volatile__("lfence\n\trdtsc" : "=a"(lo), "=d"(hi)
                         : : "memory");
    return ((uint64_t)hi << 32) | lo;
}

static inline uint64_t rdtsc_end(void)
{
    uint32_t lo, hi;
    __asm__ __volatile__("rdtsc\n\tlfence" : "=a"(lo), "=d"(hi)
                         : : "memory");
    return ((uint64_t)hi << 32) | lo;
}

static inline long lsyscall0(long n)
{
    long ret;
    __asm__ __volatile__("syscall"
                         : "=a"(ret)
                         : "a"(n)
                         : "rcx", "r11", "memory");
    return ret;
}

static inline long lsyscall1(long n, long a)
{
    long ret;
    __asm__ __volatile__("syscall"
                         : "=a"(ret)
                         : "a"(n), "D"(a)
                         : "rcx", "r11", "memory");
    return ret;
}

static inline long lsyscall2(long n, long a, long b)
{
    long ret;
    __asm__ __volatile__("syscall"
                         : "=a"(ret)
                         : "a"(n), "D"(a), "S"(b)
                         : "rcx", "r11", "memory");
    return ret;
}

static inline long lsyscall3(long n, long a, long b, long c)
{
    long ret;
    __asm__ __volatile__("syscall"
                         : "=a"(ret)
                         : "a"(n), "D"(a), "S"(b), "d"(c)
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
    __asm__ __volatile__("syscall"
                         : "=a"(ret)
                         : "a"(n), "D"(a), "S"(b), "d"(c),
                           "r"(r10), "r"(r8), "r"(r9)
                         : "rcx", "r11", "memory");
    return ret;
}

static void report(const char *name, uint64_t n, uint64_t total)
{
    uint64_t cpo100 = n ? total * 100 / n : 0;
    printf("LINUX %s n=%llu total=%llu cpo100=%llu\n",
           name, (unsigned long long)n, (unsigned long long)total,
           (unsigned long long)cpo100);
}

/* Seed a 4 KiB heap-backed /tmp file through raw openat/write/close. */
static void seed_tmp(const char *path)
{
    static char data[PAGE];
    memset(data, 0x5a, sizeof(data));
    long fd = lsyscall3(SYS_OPENAT, AT_FDCWD, (long)path,
                        O_RDWR | O_CREAT | O_TRUNC);
    if (fd < 0) {
        printf("LINUX seed_tmp_bad_open err=%ld\n", fd);
        return;
    }
    long w = lsyscall3(SYS_WRITE, fd, (long)data, PAGE);
    if (w != PAGE)
        printf("LINUX seed_tmp_bad_write ret=%ld\n", w);
    lsyscall1(SYS_CLOSE, fd);
}

static void bench_ids(uint64_t scale)
{
    uint64_t n = N_GETPID / scale;
    uint64_t t0 = rdtsc_begin();
    long acc = 0;
    for (uint64_t i = 0; i < n; i++)
        acc += lsyscall0(SYS_GETPID);
    uint64_t t1 = rdtsc_end();
    __asm__ __volatile__("" : : "r"(acc) : "memory");
    report("getpid", n, t1 - t0);

    n = N_GETPPID / scale;
    t0 = rdtsc_begin();
    acc = 0;
    for (uint64_t i = 0; i < n; i++)
        acc += lsyscall0(SYS_GETPPID);
    t1 = rdtsc_end();
    __asm__ __volatile__("" : : "r"(acc) : "memory");
    report("getppid", n, t1 - t0);
}

static void bench_open_close_tmp(uint64_t scale)
{
    uint64_t n = N_OPEN_TMP / scale;
    uint64_t t0 = rdtsc_begin();
    long acc = 0;
    for (uint64_t i = 0; i < n; i++) {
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
    report("open_close_tmp", n, t1 - t0);
}

static void bench_open_close_disk(uint64_t scale)
{
    uint64_t n = N_OPEN_DISK / scale;
    if (n < 2)
        n = 2;
    uint64_t t0 = rdtsc_begin();
    long acc = 0;
    for (uint64_t i = 0; i < n; i++) {
        long fd = lsyscall3(SYS_OPENAT, AT_FDCWD, (long)TMP_PATH, O_RDWR);
        if (fd >= 0) {
            acc += fd;
            acc += lsyscall1(SYS_CLOSE, fd);
        } else {
            acc += fd;
        }
    }
    uint64_t t1 = rdtsc_end();
    __asm__ __volatile__("" : : "r"(acc) : "memory");
    report("open_close_disk", n, t1 - t0);
}

static void bench_write_tmp(uint64_t scale)
{
    long fd = lsyscall3(SYS_OPENAT, AT_FDCWD, (long)TMP_FILE, O_RDWR);
    if (fd < 0) {
        printf("LINUX write_tmp_bad_open err=%ld\n", fd);
        return;
    }
    uint64_t n = N_WRITE_TMP / scale;
    char buf[64];
    memset(buf, 0x5a, sizeof(buf));
    for (int len = 1; len <= 64; len *= 64) {
        uint64_t t0 = rdtsc_begin();
        long acc = 0;
        for (uint64_t i = 0; i < n; i++)
            acc += lsyscall3(SYS_WRITE, fd, (long)buf, len);
        uint64_t t1 = rdtsc_end();
        __asm__ __volatile__("" : : "r"(acc), "r"((long)buf) : "memory");
        report(len == 1 ? "write1_tmp" : "write64_tmp", n, t1 - t0);
    }
    lsyscall1(SYS_CLOSE, fd);
}

static void bench_write_disk(uint64_t scale)
{
    long fd = lsyscall3(SYS_OPENAT, AT_FDCWD, (long)TMP_PATH, O_RDWR);
    if (fd < 0) {
        printf("LINUX write_disk_bad_open err=%ld\n", fd);
        return;
    }
    uint64_t n = N_WRITE_DISK / scale;
    if (n < 2)
        n = 2;
    char buf[64];
    memset(buf, 0x5a, sizeof(buf));
    for (int len = 1; len <= 64; len *= 64) {
        uint64_t t0 = rdtsc_begin();
        long acc = 0;
        for (uint64_t i = 0; i < n; i++)
            acc += lsyscall3(SYS_WRITE, fd, (long)buf, len);
        uint64_t t1 = rdtsc_end();
        __asm__ __volatile__("" : : "r"(acc), "r"((long)buf) : "memory");
        report(len == 1 ? "write1_disk" : "write64_disk", n, t1 - t0);
    }
    lsyscall1(SYS_CLOSE, fd);
}

static void bench_read(uint64_t scale)
{
    /* /disk: required 64-byte probe, ATA-bound, few iterations. */
    uint64_t n = N_READ_DISK / scale;
    if (n < 2)
        n = 2;
    long fd = lsyscall3(SYS_OPENAT, AT_FDCWD, (long)DAT_PATH, O_RDONLY);
    if (fd < 0) {
        printf("LINUX read_disk_bad_open err=%ld\n", fd);
    } else {
        char buf[64];
        uint64_t t0 = rdtsc_begin();
        long acc = 0;
        for (uint64_t i = 0; i < n; i++)
            acc += lsyscall3(SYS_READ, fd, (long)buf, 64);
        uint64_t t1 = rdtsc_end();
        __asm__ __volatile__("" : : "r"(acc), "r"((long)buf) : "memory");
        report("read64_disk", n, t1 - t0);
        lsyscall1(SYS_CLOSE, fd);
    }

    /* /tmp: 1-byte reads from a 4 KiB heap-backed file. */
    fd = lsyscall3(SYS_OPENAT, AT_FDCWD, (long)TMP_DATA, O_RDONLY);
    if (fd < 0) {
        printf("LINUX read_tmp_bad_open err=%ld\n", fd);
        return;
    }
    n = N_READ_TMP / scale;
    char byte;
    uint64_t t0 = rdtsc_begin();
    long acc = 0;
    for (uint64_t i = 0; i < n; i++)
        acc += lsyscall3(SYS_READ, fd, (long)&byte, 1);
    uint64_t t1 = rdtsc_end();
    __asm__ __volatile__("" : : "r"(acc), "r"((long)&byte) : "memory");
    report("read1_tmp", n, t1 - t0);
    lsyscall1(SYS_CLOSE, fd);
}

static void bench_mmap(uint64_t scale)
{
    uint64_t n = N_MMAP4K / scale;
    uint64_t t0 = rdtsc_begin();
    long acc = 0;
    for (uint64_t i = 0; i < n; i++) {
        acc += lsyscall6(SYS_MMAP, 0, PAGE, 3, 0x22, -1, 0);
    }
    uint64_t t1 = rdtsc_end();
    __asm__ __volatile__("" : : "r"(acc) : "memory");
    report("mmap4k", n, t1 - t0);

    t0 = rdtsc_begin();
    long addr = lsyscall6(SYS_MMAP, 0, MMAP_BIG, 3, 0x22, -1, 0);
    t1 = rdtsc_end();
    if (addr < 0) {
        printf("LINUX mmap32_bad err=%ld\n", addr);
        return;
    }
    report("mmap32", 1, t1 - t0);

    volatile unsigned char *p = (volatile unsigned char *)(uintptr_t)addr;
    uint64_t pages = MMAP_BIG / PAGE;
    t0 = rdtsc_begin();
    for (uint64_t i = 0; i < pages; i++)
        p[i * PAGE] = (unsigned char)i;
    t1 = rdtsc_end();
    report("touch32", pages, t1 - t0);

    /* Extra reference point: the native mmap window is capped at 40 MiB, so
     * this one is Linux-only and not part of the ratio table. */
    t0 = rdtsc_begin();
    long huge = lsyscall6(SYS_MMAP, 0, MMAP_HUGE, 3, 0x22, -1, 0);
    t1 = rdtsc_end();
    if (huge >= 0) {
        report("mmap64_linuxonly", 1, t1 - t0);
        volatile unsigned char *q = (volatile unsigned char *)(uintptr_t)huge;
        uint64_t hpages = MMAP_HUGE / PAGE;
        t0 = rdtsc_begin();
        for (uint64_t i = 0; i < hpages; i++)
            q[i * PAGE] = (unsigned char)i;
        t1 = rdtsc_end();
        report("touch64_linuxonly", hpages, t1 - t0);
    }
}

static void bench_yield(const char *label, uint64_t n)
{
    uint64_t t0 = rdtsc_begin();
    long acc = 0;
    for (uint64_t i = 0; i < n; i++)
        acc += lsyscall0(SYS_YIELD);
    uint64_t t1 = rdtsc_end();
    __asm__ __volatile__("" : : "r"(acc) : "memory");
    report(label, n, t1 - t0);
}

static void bench_linux_only(uint64_t scale)
{
    uint64_t n = N_FUTEX / scale;
    static volatile int futex_word;
    futex_word = 0;

    uint64_t t0 = rdtsc_begin();
    long acc = 0;
    for (uint64_t i = 0; i < n; i++)
        acc += lsyscall6(SYS_FUTEX, (long)&futex_word, FUTEX_WAKE, 1, 0, 0, 0);
    uint64_t t1 = rdtsc_end();
    __asm__ __volatile__("" : : "r"(acc) : "memory");
    report("futex_wake_linuxonly", n, t1 - t0);

    /* Expected value mismatch: the kernel returns EAGAIN without queueing,
     * so this measures the syscall + user-word read, not a blocking wait. */
    t0 = rdtsc_begin();
    acc = 0;
    for (uint64_t i = 0; i < n; i++)
        acc += lsyscall6(SYS_FUTEX, (long)&futex_word, FUTEX_WAIT,
                         0x12345678, 0, 0, 0);
    t1 = rdtsc_end();
    __asm__ __volatile__("" : : "r"(acc) : "memory");
    report("futex_eagain_linuxonly", n, t1 - t0);

    /* clock_gettime writes two u64 (16 bytes).  Native SYS_UPTIME returns a
     * scalar with no user copy, so this is Linux-only. */
    n = N_CLOCK / scale;
    unsigned long ts[2];
    t0 = rdtsc_begin();
    acc = 0;
    for (uint64_t i = 0; i < n; i++)
        acc += lsyscall2(SYS_CLOCK_GETTIME, 1 /* CLOCK_MONOTONIC */, (long)ts);
    t1 = rdtsc_end();
    __asm__ __volatile__("" : : "r"(acc), "r"(ts[0]) : "memory");
    report("clock_gettime_linuxonly", n, t1 - t0);
}

static int arg_is(int argc, char **argv, const char *want)
{
    return argc > 1 && strcmp(argv[1], want) == 0;
}

int main(int argc, char **argv)
{
    int quick = arg_is(argc, argv, "quick");
    int yield_only = arg_is(argc, argv, "yield");

    printf("LINUX-BENCH start mode=%s\n",
           quick ? "quick" : yield_only ? "yield" : "all");

    if (yield_only) {
        bench_yield("yield2", N_YIELD2);
        printf("LINUX-BENCH done\n");
        return 0;
    }

    uint64_t scale = quick ? 10 : 1;
    seed_tmp(TMP_FILE);
    seed_tmp(TMP_DATA);
    bench_ids(scale);
    bench_open_close_tmp(scale);
    bench_open_close_disk(scale);
    bench_write_tmp(scale);
    bench_write_disk(scale);
    bench_read(scale);
    bench_mmap(scale);
    bench_yield("yield", N_YIELD / scale);
    bench_linux_only(scale);
    printf("LINUX-BENCH done\n");
    return 0;
}
