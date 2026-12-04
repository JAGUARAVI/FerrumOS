/* Fully static Linux-ABI C gate: math (-lm), pthreads, dl-equivalent lookup,
 * qsort/bsearch, snprintf and errno, linked with -static so the result has
 * no PT_INTERP and no DT_NEEDED.
 *
 * This is the C counterpart of staticprobe.cpp.  It caught a real staging
 * bug: on Ubuntu 24.04 libm.a is a GNU ld script that GROUPs the real
 * libm-2.39.a, so staging only the script made every static math link fail
 * with "undefined reference to sqrt".
 */
#include <errno.h>
#include <math.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static atomic_long counter;

static void *worker(void *arg)
{
    long n = *(long *)arg;
    for (long i = 0; i < n; i++)
        atomic_fetch_add_explicit(&counter, 1, memory_order_relaxed);
    return (void *)(n * 2);
}

static int cmp_int(const void *a, const void *b)
{
    int x = *(const int *)a, y = *(const int *)b;
    return (x > y) - (x < y);
}

int main(void)
{
    pthread_t th[4];
    long per = 250;
    long joined = 0;
    for (int i = 0; i < 4; i++)
        if (pthread_create(&th[i], NULL, worker, &per) != 0)
            return 2;
    for (int i = 0; i < 4; i++) {
        void *ret = NULL;
        pthread_join(th[i], &ret);
        joined += (long)ret;
    }

    int vals[6] = {9, 2, 7, 1, 8, 3};
    qsort(vals, 6, sizeof vals[0], cmp_int);
    int key = 7;
    int *found = bsearch(&key, vals, 6, sizeof vals[0], cmp_int);

    char buf[64];
    snprintf(buf, sizeof buf, "%s-%d-%.2f", "static", found ? *found : -1,
             sqrt(2.0));

    errno = 0;
    (void)strtol("not-a-number", NULL, 10);

    const double root = sqrt(144.0);
    const int ok = atomic_load(&counter) == 1000 && joined == 2000 &&
                   vals[0] == 1 && vals[5] == 9 && found && *found == 7 &&
                   root == 12.0 && strcmp(buf, "static-7-1.41") == 0;
    printf("STATICC threads=%ld joined=%ld sorted=%d%d%d buf=%s sqrt=%.1f "
           "%s\n", (long)atomic_load(&counter), joined, vals[0], vals[2],
           vals[5], buf, root, ok ? "OK" : "FAIL");
    return ok ? 0 : 1;
}
