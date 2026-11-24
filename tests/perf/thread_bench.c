/*
 * Task-creation benchmark (Linux ABI): create+join short-lived pthreads.
 *
 * Each thread needs a kernel stack and a task slot; each join reaps the
 * task.  Before kernel-stack reuse the reap path unmapped the 15 stack pages
 * and issued a global TLB shootdown, so this row is the direct A/B for the
 * kernel-stack cache.  The address space is shared (CLONE_VM), so no page
 * table copy is measured here.
 *
 *   LINUX thread_cj n=<N> total=<cycles> cpo100=<cycles*100/N>
 */
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>

#define NTHREADS 24

static inline uint64_t rdtsc_now(void)
{
    uint32_t lo, hi;
    __asm__ __volatile__("rdtsc" : "=a"(lo), "=d"(hi));
    return ((uint64_t)hi << 32) | lo;
}

static void *noop(void *arg)
{
    return arg;
}

int main(int argc, char **argv)
{
    int rounds = argc > 1 ? atoi(argv[1]) : 3;
    if (rounds <= 0)
        rounds = 3;
    uint64_t best = ~0ULL;
    for (int r = 0; r < rounds; r++) {
        pthread_t th[NTHREADS];
        uint64_t t0 = rdtsc_now();
        int made = 0;
        for (int i = 0; i < NTHREADS; i++) {
            if (pthread_create(&th[i], NULL, noop, NULL) != 0)
                break;
            made++;
        }
        for (int i = 0; i < made; i++)
            pthread_join(th[i], NULL);
        uint64_t elapsed = rdtsc_now() - t0;
        if (made != NTHREADS) {
            printf("THREAD-BENCH-FAIL made=%d\n", made);
            return 1;
        }
        if (elapsed < best)
            best = elapsed;
    }
    uint64_t cpo100 = best * 100 / NTHREADS;
    printf("LINUX thread_cj n=%d total=%lu cpo100=%lu\n", NTHREADS,
           (unsigned long)best, (unsigned long)cpo100);
    printf("THREAD-BENCH done\n");
    return 0;
}
