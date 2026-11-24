/*
 * Lazy-reservation entry benchmark (Linux ABI).
 *
 * A private anonymous PROT_NONE mmap is metadata-only: the kernel must not
 * walk every 4 KiB page before returning.  The historical loop did, so a
 * 64 GiB reservation cost 16.7M iterations with interrupts disabled.
 *
 *   LINUX reserve64g n=<reps> total=<cycles> cpo100=<cycles*100/n>
 *   LINUX reserve4k  n=<reps> total=<cycles> cpo100=<cycles*100/n>
 *
 * The control row (4 KiB) is one loop iteration; the ratio reserve64g /
 * reserve4k is the per-page validation cost the fix removes.
 */
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/mman.h>

static inline uint64_t rdtsc_now(void)
{
    uint32_t lo, hi;
    __asm__ __volatile__("rdtsc" : "=a"(lo), "=d"(hi));
    return ((uint64_t)hi << 32) | lo;
}

static void report(const char *name, uint64_t n, uint64_t total)
{
    uint64_t cpo100 = n ? total * 100 / n : 0;
    printf("LINUX %s n=%lu total=%lu cpo100=%lu\n",
           name, (unsigned long)n, (unsigned long)total,
           (unsigned long)cpo100);
}

static uint64_t reserve(uint64_t len, int reps)
{
    uint64_t best = ~0ULL;
    for (int i = 0; i < reps; i++) {
        uint64_t t0 = rdtsc_now();
        void *p = mmap(NULL, len, PROT_NONE,
                       MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0);
        uint64_t t1 = rdtsc_now();
        if (p == MAP_FAILED) {
            printf("RESERVE-FAIL len=%llu\n", (unsigned long long)len);
            exit(1);
        }
        if (munmap(p, len) != 0) {
            printf("RESERVE-UNMAP-FAIL len=%llu\n", (unsigned long long)len);
            exit(1);
        }
        if (t1 - t0 < best)
            best = t1 - t0;
    }
    return best;
}

int main(int argc, char **argv)
{
    int reps = argc > 1 ? atoi(argv[1]) : 3;
    if (reps <= 0)
        reps = 3;
    uint64_t big = reserve(64ULL << 30, reps);
    uint64_t small = reserve(4096, reps);
    report("reserve64g", (uint64_t)reps, big * (uint64_t)reps);
    report("reserve4k", (uint64_t)reps, small * (uint64_t)reps);
    printf("RESERVE-BENCH done\n");
    return 0;
}
