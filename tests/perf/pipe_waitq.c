/*
 * FerrumOS P8/O5 pipe wait-queue probe.
 *
 * Static glibc, runs through the Linux x86_64 ABI.  Two modes:
 *
 *   pipebench lat N   ping-pong one byte through two pipes for N round trips
 *                     and report per-round-trip median/min/max/p90
 *   pipebench thr B   push B bytes through one pipe and report MiB/s
 *   pipebench gate    multi-waiter / EOF / EPIPE / nonblock / poll checks
 *
 * The kernel exposes `pipewait legacy|waitq` so the very same binary and boot
 * can measure the historical block_ticks(2) polling path (legacy) and the
 * waiter path (waitq).  Rendering is line-buffered markers only.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/select.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define MAX_SAMPLES 20000

static uint64_t samples[MAX_SAMPLES];
static double tsc_per_us = 1.0;

static inline uint64_t rdtsc(void)
{
    unsigned lo, hi;
    __asm__ __volatile__("rdtsc" : "=a"(lo), "=d"(hi));
    return ((uint64_t)hi << 32) | lo;
}

static void calibrate_tsc(void)
{
    struct timespec a, b;
    clock_gettime(CLOCK_MONOTONIC, &a);
    uint64_t t0 = rdtsc();
    struct timespec req = {0, 20 * 1000 * 1000};
    nanosleep(&req, NULL);
    uint64_t t1 = rdtsc();
    clock_gettime(CLOCK_MONOTONIC, &b);
    double us = (double)(b.tv_sec - a.tv_sec) * 1e6
              + (double)(b.tv_nsec - a.tv_nsec) / 1e3;
    if (us > 1000.0 && t1 > t0)
        tsc_per_us = (double)(t1 - t0) / us;
}

static int cmp_u64(const void *a, const void *b)
{
    uint64_t x = *(const uint64_t *)a, y = *(const uint64_t *)b;
    return (x > y) - (x < y);
}

static ssize_t write_full(int fd, const void *buf, size_t len)
{
    const char *p = buf;
    size_t done = 0;
    while (done < len) {
        ssize_t n = write(fd, p + done, len - done);
        if (n < 0) {
            if (errno == EINTR)
                continue;
            return done ? (ssize_t)done : -1;
        }
        if (n == 0)
            break;
        done += (size_t)n;
    }
    return (ssize_t)done;
}

static ssize_t read_full(int fd, void *buf, size_t len)
{
    char *p = buf;
    size_t done = 0;
    while (done < len) {
        ssize_t n = read(fd, p + done, len - done);
        if (n < 0) {
            if (errno == EINTR)
                continue;
            return done ? (ssize_t)done : -1;
        }
        if (n == 0)
            break;
        done += (size_t)n;
    }
    return (ssize_t)done;
}

static int bench_lat(int n)
{
    if (n <= 0 || n > MAX_SAMPLES)
        n = 500;
    enum { WARM = 20 };
    int p2c[2], c2p[2];
    if (pipe(p2c) || pipe(c2p))
        return 1;
    pid_t pid = fork();
    if (pid < 0)
        return 1;
    if (pid == 0) {
        close(p2c[1]);
        close(c2p[0]);
        for (int i = 0; i < n + WARM; i++) {
            unsigned char b;
            if (read_full(p2c[0], &b, 1) != 1)
                _exit(11);
            if (write_full(c2p[1], &b, 1) != 1)
                _exit(12);
        }
        _exit(0);
    }
    close(p2c[0]);
    close(c2p[1]);
    unsigned char b = 0x5a;
    for (int i = 0; i < WARM; i++) {
        if (write_full(p2c[1], &b, 1) != 1 || read_full(c2p[0], &b, 1) != 1) {
            close(p2c[1]);
            close(c2p[0]);
            waitpid(pid, NULL, 0);
            return 1;
        }
    }
    for (int i = 0; i < n; i++) {
        uint64_t t0 = rdtsc();
        if (write_full(p2c[1], &b, 1) != 1 || read_full(c2p[0], &b, 1) != 1) {
            close(p2c[1]);
            close(c2p[0]);
            waitpid(pid, NULL, 0);
            return 1;
        }
        samples[i] = rdtsc() - t0;
    }
    int st = 0;
    waitpid(pid, &st, 0);
    close(p2c[1]);
    close(c2p[0]);
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 0) {
        printf("PIPEBENCH lat FAIL child=%d\n", st);
        return 1;
    }
    qsort(samples, (size_t)n, sizeof(samples[0]), cmp_u64);
    uint64_t med = samples[n / 2];
    uint64_t p90 = samples[(n * 90) / 100 < n ? (n * 90) / 100 : n - 1];
    uint64_t min = samples[0], max = samples[n - 1];
    uint64_t med_us = (uint64_t)((double)med / tsc_per_us + 0.5);
    uint64_t min_us = (uint64_t)((double)min / tsc_per_us + 0.5);
    uint64_t max_us = (uint64_t)((double)max / tsc_per_us + 0.5);
    uint64_t p90_us = (uint64_t)((double)p90 / tsc_per_us + 0.5);
    printf("PIPEBENCH lat n=%d median_us=%llu min_us=%llu max_us=%llu p90_us=%llu median_cyc=%llu tsc_per_us=%.3f\n",
           n, (unsigned long long)med_us, (unsigned long long)min_us,
           (unsigned long long)max_us, (unsigned long long)p90_us,
           (unsigned long long)med, tsc_per_us);
    return 0;
}

static int bench_thr(int bytes)
{
    if (bytes <= 0)
        bytes = 4 * 1024 * 1024;
    int p[2], ack[2];
    if (pipe(p) || pipe(ack))
        return 1;
    pid_t pid = fork();
    if (pid < 0)
        return 1;
    if (pid == 0) {
        close(p[1]);
        close(ack[0]);
        char *buf = malloc(64 * 1024);
        if (!buf)
            _exit(21);
        long got = 0;
        while (got < bytes) {
            int want = (int)((bytes - got) < (64 * 1024) ? (bytes - got) : (64 * 1024));
            ssize_t n = read_full(p[0], buf, (size_t)want);
            if (n <= 0)
                _exit(22);
            got += n;
        }
        unsigned char a = 1;
        if (write(ack[1], &a, 1) != 1)
            _exit(23);
        _exit(0);
    }
    close(p[0]);
    close(ack[1]);
    char *buf = malloc(64 * 1024);
    if (!buf) {
        close(p[1]);
        close(ack[0]);
        waitpid(pid, NULL, 0);
        return 1;
    }
    memset(buf, 0xa5, 64 * 1024);
    struct timespec a, b;
    clock_gettime(CLOCK_MONOTONIC, &a);
    int done = 0;
    while (done < bytes) {
        int chunk = (bytes - done) < (64 * 1024) ? (bytes - done) : (64 * 1024);
        if (write_full(p[1], buf, (size_t)chunk) != chunk) {
            close(p[1]);
            close(ack[0]);
            waitpid(pid, NULL, 0);
            return 1;
        }
        done += chunk;
    }
    unsigned char ackb = 0;
    if (read_full(ack[0], &ackb, 1) != 1) {
        close(p[1]);
        close(ack[0]);
        waitpid(pid, NULL, 0);
        return 1;
    }
    clock_gettime(CLOCK_MONOTONIC, &b);
    int st = 0;
    waitpid(pid, &st, 0);
    close(p[1]);
    close(ack[0]);
    double us = (double)(b.tv_sec - a.tv_sec) * 1e6
              + (double)(b.tv_nsec - a.tv_nsec) / 1e3;
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 0) {
        printf("PIPEBENCH thr FAIL child=%d\n", st);
        return 1;
    }
    double mb_s = us > 0 ? ((double)bytes / (1024.0 * 1024.0)) / (us / 1e6) : 0;
    printf("PIPEBENCH thr bytes=%d us=%.0f mb_s=%.3f\n", bytes, us, mb_s);
    return 0;
}

static int wait_ok(pid_t pid, int want)
{
    int st = 0;
    if (waitpid(pid, &st, 0) != pid)
        return 0;
    return WIFEXITED(st) && WEXITSTATUS(st) == want;
}

static void msleep(int ms)
{
    struct timespec req = {ms / 1000, (long)(ms % 1000) * 1000000L};
    nanosleep(&req, NULL);
}

static int gate_eof(void)
{
    int p[2];
    if (pipe(p))
        return 1;
    pid_t pid = fork();
    if (pid < 0)
        return 1;
    if (pid == 0) {
        close(p[1]);
        char c;
        ssize_t n = read(p[0], &c, 1);
        _exit(n == 0 ? 0 : 31);
    }
    close(p[0]);
    msleep(200);
    close(p[1]); /* must wake the blocked reader with EOF */
    return wait_ok(pid, 0) ? 0 : 1;
}

static int gate_epipe(void)
{
    int p[2];
    if (pipe(p))
        return 1;
    pid_t pid = fork();
    if (pid < 0)
        return 1;
    if (pid == 0) {
        signal(SIGPIPE, SIG_IGN);
        close(p[0]);
        char buf[8192];
        memset(buf, 0x44, sizeof(buf));
        ssize_t n = write(p[1], buf, sizeof(buf));
        _exit(n < 0 && errno == EPIPE ? 0 : 32);
    }
    close(p[1]);
    msleep(200);
    close(p[0]); /* must wake the blocked writer with EPIPE */
    return wait_ok(pid, 0) ? 0 : 1;
}

static int gate_multi(void)
{
    int p[2], rp[2];
    if (pipe(p) || pipe(rp))
        return 1;
    enum { N = 4 };
    pid_t kids[N];
    for (int i = 0; i < N; i++) {
        pid_t pid = fork();
        if (pid < 0)
            return 1;
        if (pid == 0) {
            close(p[1]);
            close(rp[0]);
            unsigned char c;
            ssize_t n = read(p[0], &c, 1);
            if (n != 1)
                _exit(41);
            if (write(rp[1], &c, 1) != 1)
                _exit(42);
            _exit(0);
        }
        kids[i] = pid;
    }
    close(p[0]);
    close(rp[1]);
    /* Let every reader block on the bounded waiter queue first. */
    msleep(300);
    unsigned char vals[N] = {10, 20, 30, 40};
    if (write_full(p[1], vals, N) != N)
        return 1;
    int sum = 0;
    for (int i = 0; i < N; i++) {
        unsigned char c;
        if (read_full(rp[0], &c, 1) != 1)
            return 1;
        sum += c;
    }
    int ok = (sum == 100);
    for (int i = 0; i < N; i++)
        ok = ok && wait_ok(kids[i], 0);
    close(p[1]);
    close(rp[0]);
    return ok ? 0 : 1;
}

static int gate_multi_writer(void)
{
    int p[2];
    if (pipe(p))
        return 1;
    char fill[4096];
    memset(fill, 0x33, sizeof(fill));
    if (write_full(p[1], fill, sizeof(fill)) != (ssize_t)sizeof(fill))
        return 1;
    enum { N = 4 };
    pid_t kids[N];
    for (int i = 0; i < N; i++) {
        pid_t pid = fork();
        if (pid < 0)
            return 1;
        if (pid == 0) {
            close(p[0]);
            unsigned char c = (unsigned char)(0x50 + i);
            _exit(write(p[1], &c, 1) == 1 ? 0 : 51);
        }
        kids[i] = pid;
    }
    close(p[1]);
    /* Every writer should be asleep on the full ring before we free space. */
    msleep(300);
    char buf[4];
    if (read_full(p[0], buf, sizeof(buf)) != (ssize_t)sizeof(buf))
        return 1;
    int ok = 1;
    for (int i = 0; i < N; i++)
        ok = ok && wait_ok(kids[i], 0);
    /* Let any writer that lost the race to finish, then close. */
    close(p[0]);
    return ok ? 0 : 1;
}

static int gate_nonblock(void)
{
    int p[2];
    if (pipe2(p, O_NONBLOCK))
        return 1;
    char c = 'x';
    if (read(p[0], &c, 1) != -1 || errno != EAGAIN)
        return 1;
    char buf[4096];
    memset(buf, 0x7e, sizeof(buf));
    if (write_full(p[1], buf, sizeof(buf)) != (ssize_t)sizeof(buf))
        return 1;
    if (write(p[1], &c, 1) != -1 || errno != EAGAIN)
        return 1;
    if (read(p[0], buf, sizeof(buf)) != (ssize_t)sizeof(buf))
        return 1;
    close(p[0]);
    close(p[1]);
    return 0;
}

static int gate_poll(void)
{
    int p[2];
    if (pipe(p))
        return 1;
    struct pollfd pfd = {.fd = p[0], .events = POLLIN};
    if (poll(&pfd, 1, 0) != 0)
        return 1;
    char c = 'z';
    if (write(p[1], &c, 1) != 1)
        return 1;
    pfd.revents = 0;
    if (poll(&pfd, 1, 0) != 1 || !(pfd.revents & POLLIN))
        return 1;
    if (read(p[0], &c, 1) != 1)
        return 1;
    close(p[1]);
    pfd.revents = 0;
    if (poll(&pfd, 1, 0) != 1 || !(pfd.revents & POLLHUP))
        return 1;
    fd_set rf;
    FD_ZERO(&rf);
    FD_SET(p[0], &rf);
    struct timeval tv = {0, 0};
    if (select(p[0] + 1, &rf, NULL, NULL, &tv) != 1)
        return 1;
    close(p[0]);
    return 0;
}

static int gate(void)
{
    int fails = 0;
    if (gate_eof()) {
        printf("PIPEGATE EOF-FAIL\n");
        fails++;
    } else {
        printf("PIPEGATE EOF-OK\n");
    }
    if (gate_epipe()) {
        printf("PIPEGATE EPIPE-FAIL\n");
        fails++;
    } else {
        printf("PIPEGATE EPIPE-OK\n");
    }
    if (gate_multi()) {
        printf("PIPEGATE MULTI-FAIL\n");
        fails++;
    } else {
        printf("PIPEGATE MULTI-OK\n");
    }
    if (gate_multi_writer()) {
        printf("PIPEGATE MULTIW-FAIL\n");
        fails++;
    } else {
        printf("PIPEGATE MULTIW-OK\n");
    }
    if (gate_nonblock()) {
        printf("PIPEGATE NONBLOCK-FAIL\n");
        fails++;
    } else {
        printf("PIPEGATE NONBLOCK-OK\n");
    }
    if (gate_poll()) {
        printf("PIPEGATE POLL-FAIL\n");
        fails++;
    } else {
        printf("PIPEGATE POLL-OK\n");
    }
    printf("PIPEGATE RESULT %s failures=%d\n", fails == 0 ? "PASS" : "FAIL", fails);
    return fails == 0 ? 0 : 1;
}

int main(int argc, char **argv)
{
    setvbuf(stdout, NULL, _IONBF, 0);
    calibrate_tsc();
    if (argc < 2) {
        printf("usage: pipebench lat|thr|gate [n]\n");
        return 2;
    }
    if (!strcmp(argv[1], "lat"))
        return bench_lat(argc > 2 ? atoi(argv[2]) : 500);
    if (!strcmp(argv[1], "thr"))
        return bench_thr(argc > 2 ? atoi(argv[2]) : 4 * 1024 * 1024);
    if (!strcmp(argv[1], "gate"))
        return gate();
    printf("pipebench: unknown mode %s\n", argv[1]);
    return 2;
}
