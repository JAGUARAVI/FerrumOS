/*
 * Native-vs-Linux matched fork/thread workload (Linux ABI side).
 *
 * The same explicit work as /bin/forkprobe and /bin/threadprobe:
 *   - touch 4 MiB, then 6 x (fork child rewrites every page, exit, wait)
 *   - 6 x (fork child allocates/touches 8 MiB, exit, wait)
 *   - 3 x (create 16 noop pthreads, join all)
 *
 * Static glibc, run as `linux /disk/bin/forkbench-linux`.  Timings use
 * CLOCK_MONOTONIC; no console I/O is inside a timed region.  The runner
 * compares these rows with the native probe rows from the same boot image.
 */
#define _GNU_SOURCE
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define PAGE 4096u
#define FORK_BYTES (4u * 1024u * 1024u)
#define FORK_ITERS 6
#define TEARDOWN_BYTES (8u * 1024u * 1024u)
#define TEARDOWN_ITERS 6
#define BENCH_THREADS 16
#define BENCH_ROUNDS 3

static uint64_t now_ns(void)
{
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000000ull + (uint64_t)ts.tv_nsec;
}

static void touch(void *p, size_t bytes, unsigned char v)
{
    volatile unsigned char *q = p;
    for (size_t off = 0; off < bytes; off += PAGE)
        q[off] = v;
}

static int wait_ok(pid_t pid)
{
    int st;
    for (;;) {
        pid_t r = waitpid(pid, &st, 0);
        if (r == pid)
            return WIFEXITED(st) && WEXITSTATUS(st) == 0;
        if (r < 0)
            return 0;
    }
}

static void *noop(void *arg)
{
    return arg;
}

static int bench_fork_empty(void)
{
    uint64_t t0 = now_ns();
    int fail = 0;
    for (int i = 0; i < FORK_ITERS; i++) {
        pid_t pid = fork();
        if (pid == 0)
            _exit(0);
        if (pid < 0 || !wait_ok(pid)) {
            fail = 1;
            break;
        }
    }
    printf("LINUXFORK fork_empty_ns=%llu iters=%d fail=%d\n",
           (unsigned long long)(now_ns() - t0), FORK_ITERS, fail);
    return fail;
}

static int bench_fork_cow(void)
{
    unsigned char *p = mmap(NULL, FORK_BYTES, PROT_READ | PROT_WRITE,
                            MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (p == MAP_FAILED)
        return 1;
    touch(p, FORK_BYTES, 0x5a);
    uint64_t t0 = now_ns();
    int fail = 0;
    for (int i = 0; i < FORK_ITERS; i++) {
        pid_t pid = fork();
        if (pid == 0) {
            touch(p, FORK_BYTES, 0x3c);
            _exit(0);
        }
        if (pid < 0 || !wait_ok(pid)) {
            fail = 1;
            break;
        }
    }
    printf("LINUXFORK fork_cow_ns=%llu iters=%d bytes=%u fail=%d\n",
           (unsigned long long)(now_ns() - t0), FORK_ITERS, FORK_BYTES, fail);
    munmap(p, FORK_BYTES);
    return fail;
}

static int bench_teardown(void)
{
    uint64_t t0 = now_ns();
    int fail = 0;
    for (int i = 0; i < TEARDOWN_ITERS; i++) {
        pid_t pid = fork();
        if (pid == 0) {
            void *q = mmap(NULL, TEARDOWN_BYTES, PROT_READ | PROT_WRITE,
                           MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
            if (q == MAP_FAILED)
                _exit(2);
            touch(q, TEARDOWN_BYTES, 0x31);
            _exit(0);
        }
        if (pid < 0 || !wait_ok(pid)) {
            fail = 1;
            break;
        }
    }
    printf("LINUXFORK teardown_ns=%llu iters=%d bytes=%u fail=%d\n",
           (unsigned long long)(now_ns() - t0), TEARDOWN_ITERS,
           TEARDOWN_BYTES, fail);
    return fail;
}

static int bench_threads(void)
{
    uint64_t best = ~0ull;
    int fail = 0;
    for (int r = 0; r < BENCH_ROUNDS; r++) {
        pthread_t th[BENCH_THREADS];
        uint64_t t0 = now_ns();
        int made = 0;
        for (int i = 0; i < BENCH_THREADS; i++) {
            if (pthread_create(&th[i], NULL, noop, NULL) != 0)
                break;
            made++;
        }
        for (int i = 0; i < made; i++)
            pthread_join(th[i], NULL);
        uint64_t dt = now_ns() - t0;
        if (made != BENCH_THREADS)
            fail = 1;
        if (dt < best)
            best = dt;
    }
    printf("LINUXTHREAD create_join_ns=%llu threads=%d iters=%d fail=%d\n",
           (unsigned long long)best, BENCH_THREADS, BENCH_ROUNDS, fail);
    return fail;
}

int main(void)
{
    setvbuf(stdout, NULL, _IONBF, 0);
    int fail = 0;
    fail |= bench_fork_empty();
    fail |= bench_fork_cow();
    fail |= bench_teardown();
    fail |= bench_threads();
    printf("LINUXFORK-RESULT %s\n", fail ? "FAIL" : "PASS");
    return fail;
}
