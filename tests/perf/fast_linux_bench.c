/* fast_linux_bench.c: matched Linux-side microbenchmark for run_fast.py.
 *
 * Static glibc only for printf(); every timed loop uses the raw `syscall`
 * instruction so it is the same entry the kernel's LSTAR path serves.
 * Output format matches tests/perf/run_bench.py's parser.
 */
#define _GNU_SOURCE
#include <stdint.h>
#include <stdio.h>

#define N_PID   100000
#define N_YIELD 10000

#define SYS_YIELD 24
#define SYS_GETPID 39
#define SYS_GETPPID 110
#define SYS_CLOCK_GETTIME 228
#define SYS_READ 0
#define SYS_CLOSE 3
#define SYS_OPENAT 257
#define AT_FDCWD (-100)
#define O_RDONLY 0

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

static inline long lsyscall3(long n, long a, long b, long c)
{
    long ret;
    __asm__ __volatile__("syscall"
                         : "=a"(ret)
                         : "a"(n), "D"(a), "S"(b), "d"(c)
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

static void report(const char *name, uint64_t n, uint64_t total)
{
    uint64_t cpo100 = n ? total * 100 / n : 0;
    printf("LINUX %s n=%lu total=%lu cpo100=%lu\n",
           name, (unsigned long)n, (unsigned long)total,
           (unsigned long)cpo100);
}

int main(void)
{
    volatile long sink = 0;
    uint64_t t0, t1, acc;
    long n;

    printf("LINUX-FAST-BENCH start\n");

    {
        uint64_t x = 1;
        t0 = rdtsc_begin();
        for (n = 0; n < 1000000; n++) {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
        }
        t1 = rdtsc_end();
        sink += (long)x;
        report("spin_control", 1000000, t1 - t0);
    }

    t0 = rdtsc_begin();
    acc = 0;
    for (n = 0; n < N_PID; n++)
        acc += lsyscall0(SYS_GETPID);
    t1 = rdtsc_end();
    sink += (long)acc;
    report("getpid", N_PID, t1 - t0);

    t0 = rdtsc_begin();
    acc = 0;
    for (n = 0; n < N_PID; n++)
        acc += lsyscall0(SYS_GETPPID);
    t1 = rdtsc_end();
    sink += (long)acc;
    report("getppid", N_PID, t1 - t0);

    {
        struct { long sec; long nsec; } ts;
        t0 = rdtsc_begin();
        acc = 0;
        for (n = 0; n < N_PID; n++)
            acc += lsyscall2(SYS_CLOCK_GETTIME, 1, (long)&ts);
        t1 = rdtsc_end();
        sink += (long)acc;
        report("clock_gettime", N_PID, t1 - t0);
    }

    t0 = rdtsc_begin();
    acc = 0;
    for (n = 0; n < N_PID; n++)
        acc += rdtsc_begin();
    t1 = rdtsc_end();
    sink += (long)acc;
    report("ticks_rdtsc", N_PID, t1 - t0);

    {
        long fd = lsyscall3(SYS_OPENAT, AT_FDCWD, (long)"/tmp/fastbench.dat",
                            O_RDONLY);
        if (fd >= 0) {
            char b[8];
            t0 = rdtsc_begin();
            acc = 0;
            for (n = 0; n < 4000; n++)
                acc += lsyscall3(SYS_READ, fd, (long)b, 1);
            t1 = rdtsc_end();
            sink += (long)acc + (long)b[0];
            report("read1", 4000, t1 - t0);
            lsyscall1(SYS_CLOSE, fd);
        } else {
            printf("LINUX-FAST-BENCH read1_open_failed err=%ld\n", fd);
        }
    }

    t0 = rdtsc_begin();
    acc = 0;
    for (n = 0; n < N_YIELD; n++)
        acc += lsyscall0(SYS_YIELD);
    t1 = rdtsc_end();
    sink += (long)acc;
    report("yield", N_YIELD, t1 - t0);

    printf("LINUX-FAST-BENCH done sink=%ld\n", sink);
    return 0;
}
