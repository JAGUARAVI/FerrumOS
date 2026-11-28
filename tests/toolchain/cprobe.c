/* Nontrivial in-guest C gate: pthreads, libm, dlopen/dlsym and file I/O.
 *
 * Compiled by the in-guest Clang through the Linux ABI, linked with
 * libstdc++'s C library (glibc 2.39) and run as a Linux task.  The point is
 * to exercise more than a hello-world translation unit: a real thread pool,
 * a shared mutex, floating point from libm, a run-time symbol lookup and a
 * write/read/stat/unlink cycle on the persistent FFS2 volume.
 */
#include <dlfcn.h>
#include <math.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static long counter;

static void *worker(void *arg)
{
    long id = (long)arg;
    for (int i = 0; i < 1000; i++) {
        pthread_mutex_lock(&lock);
        counter++;
        pthread_mutex_unlock(&lock);
    }
    return (void *)(id * 11);
}

static int cmpi(const void *a, const void *b)
{
    return *(const int *)a - *(const int *)b;
}

int main(void)
{
    pthread_t t[4];
    void *ret;
    long sum = 0;
    for (long i = 0; i < 4; i++) {
        if (pthread_create(&t[i], NULL, worker, (void *)i) != 0)
            return 2;
    }
    for (int i = 0; i < 4; i++) {
        if (pthread_join(t[i], &ret) != 0)
            return 3;
        sum += (long)ret;
    }

    int v[8] = {7, 2, 5, 1, 8, 3, 6, 4};
    qsort(v, 8, sizeof v[0], cmpi);

    /* Run-time symbol lookup: libm is already a dependency of the program,
     * but dlopen/dlsym must still resolve a fresh handle and function. */
    void *h = dlopen("libm.so.6", RTLD_NOW);
    double (*cosine)(double) = h ? (double (*)(double))dlsym(h, "cos") : NULL;
    double c = cosine ? cosine(0.0) : -1.0;
    if (h)
        dlclose(h);

    const char *path = "/disk/tc/out/cprobe.txt";
    FILE *f = fopen(path, "w");
    if (!f)
        return 4;
    fputs("written by an in-guest clang pthread program\n", f);
    fclose(f);
    char buf[96] = {0};
    f = fopen(path, "r");
    if (!f)
        return 5;
    if (!fgets(buf, sizeof buf, f)) {
        fclose(f);
        return 6;
    }
    fclose(f);
    struct stat st;
    if (stat(path, &st) != 0)
        return 7;
    unlink(path);

    printf("CPROBE threads=%ld joins=%ld sorted=%d%d%d%d math=%.3f "
           "dlsym=%.3f file=%zu\n",
           (long)counter, sum, v[0], v[1], v[6], v[7], sqrt(2.0), c,
           strlen(buf));
    const int ok = counter == 4000 && sum == 66 && v[0] == 1 && v[7] == 8 &&
                   fabs(sqrt(2.0) - 1.41421356) < 1e-6 &&
                   fabs(c - 1.0) < 1e-9 && strlen(buf) == 45;
    puts(ok ? "CPROBE OK" : "CPROBE FAIL");
    return ok ? 0 : 1;
}
