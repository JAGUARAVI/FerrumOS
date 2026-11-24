/* Same dynamic-symbol call loop as the native probe, through glibc/ld.so. */
#include <stdint.h>
#include <stdio.h>

extern unsigned long bench_add(unsigned long);

static inline uint64_t rdtsc(void)
{
    uint32_t lo, hi;
    __asm__ __volatile__("rdtsc" : "=a"(lo), "=d"(hi));
    return ((uint64_t)hi << 32) | lo;
}

int main(void)
{
    const unsigned long n = 20000;
    uint64_t t0 = rdtsc();
    unsigned long first = bench_add(1);
    uint64_t t1 = rdtsc();
    uint64_t t2 = rdtsc();
    const unsigned long batch = 64;
    uint64_t min_batch = ~(uint64_t)0;
    unsigned long acc = 0;
    for (unsigned long b = 0; b + batch <= n; b += batch) {
        uint64_t b0 = rdtsc();
        for (unsigned long i = 0; i < batch; i++)
            acc += bench_add(1);
        uint64_t b1 = rdtsc();
        if (b1 - b0 < min_batch)
            min_batch = b1 - b0;
    }
    uint64_t t3 = rdtsc();
    printf("LINUXDYN-BENCH plt call_cyc100=%llu call_min_cyc100=%llu first_cyc=%llu calls=%lu chk=%lu\n",
           (unsigned long long)((t3 - t2) * 100 / n),
           (unsigned long long)(min_batch * 100 / batch),
           (unsigned long long)(t1 - t0), n, acc + first);
    printf("LINUXDYN-RESULT PASS\n");
    return 0;
}
