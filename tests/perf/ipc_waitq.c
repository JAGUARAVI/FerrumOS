/*
 * FerrumOS P2 DP-2 IPC wait-queue probe.
 *
 * Static glibc, Linux x86_64 ABI.  The shell command
 *
 *   waitmode pty|unix legacy|waitq
 *
 * selects the historical single-waiter/2 ms poll path or the pinned intrusive
 * wait-queue path, so the same binary and the same boot can measure both.
 *
 *   ipcbench ptylat N    1-byte ping-pong through a PTY, N round trips
 *   ipcbench ptythr B    B bytes slave->master through a PTY
 *   ipcbench unixlat N   1-byte ping-pong through an AF_UNIX socketpair
 *   ipcbench unixthr B   B bytes through an AF_UNIX socketpair
 *   ipcbench gate        wake / cancel / lost-wakeup / EOF / EPIPE checks
 *
 * Every marker is line buffered; the Python harness parses the same lines.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/resource.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>

#define MAX_SAMPLES 20000

static uint64_t samples[MAX_SAMPLES];
static double tsc_per_us = 1.0;
static int failures;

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

/* CPU time of already-reaped children.  The legacy single-waiter path can
 * degrade to a busy retry when no other task is runnable; this makes that
 * cost visible separately from wall-clock latency. */
static unsigned long long child_cpu_us(void)
{
    struct rusage ru;
    if (getrusage(RUSAGE_CHILDREN, &ru) != 0)
        return 0;
    return (unsigned long long)ru.ru_utime.tv_sec * 1000000ull
         + (unsigned long long)ru.ru_utime.tv_usec
         + (unsigned long long)ru.ru_stime.tv_sec * 1000000ull
         + (unsigned long long)ru.ru_stime.tv_usec;
}

static int cmp_u64(const void *a, const void *b)
{
    uint64_t x = *(const uint64_t *)a, y = *(const uint64_t *)b;
    return (x > y) - (x < y);
}

static void check(int ok, const char *name)
{
    if (ok)
        printf("IPCWAIT-OK %s\n", name);
    else {
        printf("IPCWAIT-FAIL %s\n", name);
        failures++;
    }
    fflush(stdout);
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

static int read_exact(int fd, void *buf, size_t len)
{
    return read_full(fd, buf, len) == (ssize_t)len;
}

static int write_exact(int fd, const void *buf, size_t len)
{
    return write_full(fd, buf, len) == (ssize_t)len;
}

static void stop_hog(pid_t hog)
{
    if (hog > 0) {
        kill(hog, SIGKILL);
        waitpid(hog, NULL, 0);
    }
}

/* ------------------------------------------------------------------ PTY */

static int pty_pair(int *master, int *slave)
{
    *master = posix_openpt(O_RDWR | O_NOCTTY);
    if (*master < 0)
        return -1;
    if (grantpt(*master) != 0 || unlockpt(*master) != 0)
        return -1;
    char *name = ptsname(*master);
    if (!name)
        return -1;
    *slave = open(name, O_RDWR | O_NOCTTY);
    if (*slave < 0)
        return -1;
    struct termios t;
    if (tcgetattr(*slave, &t) != 0)
        return -1;
    cfmakeraw(&t);
    t.c_lflag &= ~(ECHO | ICANON | ISIG | IEXTEN);
    t.c_iflag &= ~(ICRNL | IXON | IXOFF);
    t.c_oflag &= ~OPOST;
    cfsetispeed(&t, B38400);
    cfsetospeed(&t, B38400);
    if (tcsetattr(*slave, TCSANOW, &t) != 0)
        return -1;
    return 0;
}

static int bench_pty_lat(int n, int load)
{
    if (n <= 0 || n > MAX_SAMPLES)
        n = 300;
    enum { WARM = 20 };
    int m, s;
    if (pty_pair(&m, &s) != 0) {
        printf("IPCWAIT ptylat setup-fail errno=%d\n", errno);
        return 1;
    }
    pid_t hog = 0;
    if (load) {
        hog = fork();
        if (hog == 0) {
            close(m);
            close(s);
            for (;;)
                sched_yield();
        }
    }
    pid_t pid = fork();
    if (pid < 0) {
        stop_hog(hog);
        close(m);
        close(s);
        return 1;
    }
    if (pid == 0) {
        close(m);
        unsigned char b;
        for (int i = 0; i < n + WARM; i++) {
            if (read_full(s, &b, 1) != 1)
                _exit(11);
            if (write_full(s, &b, 1) != 1)
                _exit(12);
        }
        _exit(0);
    }
    close(s);
    unsigned char b = 0x5a;
    for (int i = 0; i < WARM; i++) {
        if (!write_exact(m, &b, 1) || !read_exact(m, &b, 1)) {
            close(m);
            waitpid(pid, NULL, 0);
            stop_hog(hog);
            return 1;
        }
    }
    for (int i = 0; i < n; i++) {
        uint64_t t0 = rdtsc();
        if (!write_exact(m, &b, 1) || !read_exact(m, &b, 1)) {
            close(m);
            waitpid(pid, NULL, 0);
            stop_hog(hog);
            return 1;
        }
        samples[i] = rdtsc() - t0;
    }
    int st = 0;
    waitpid(pid, &st, 0);
    close(m);
    stop_hog(hog);
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 0) {
        printf("IPCWAIT ptylat FAIL child=%d\n", st);
        return 1;
    }
    qsort(samples, (size_t)n, sizeof(samples[0]), cmp_u64);
    uint64_t med = samples[n / 2];
    uint64_t p90 = samples[(n * 90) / 100 < n ? (n * 90) / 100 : n - 1];
    uint64_t min = samples[0], max = samples[n - 1];
    printf("IPCWAIT lat kind=pty load=%d n=%d median_us=%llu min_us=%llu "
           "max_us=%llu p90_us=%llu median_cyc=%llu tsc_per_us=%.3f\n",
           load, n,
           (unsigned long long)((double)med / tsc_per_us + 0.5),
           (unsigned long long)((double)min / tsc_per_us + 0.5),
           (unsigned long long)((double)max / tsc_per_us + 0.5),
           (unsigned long long)((double)p90 / tsc_per_us + 0.5),
           (unsigned long long)med, tsc_per_us);
    return 0;
}

/*
 * Multi-waiter delivery latency.  KIDS readers block on the same endpoint;
 * the writer sends one byte per reader and waits for one ack per reader on a
 * pipe.  This is the workload the single legacy waiter slot cannot represent:
 * in legacy mode only the last registered pid is woken directly and the other
 * readers pay the 2 ms retry.
 */
static int bench_pty_multi(int n)
{
    enum { KIDS = 4, WARM = 5 };
    if (n <= 0 || n > MAX_SAMPLES)
        n = 100;
    int m, s, ack[2], go[KIDS][2];
    if (pty_pair(&m, &s) != 0 || pipe(ack) != 0)
        return 1;
    for (int i = 0; i < KIDS; i++) {
        if (pipe(go[i]) != 0) {
            close(m);
            close(s);
            return 1;
        }
    }
    /* A runnable background task makes the legacy `block_ticks(2)` sleep
     * actually last until its timer instead of falling through the empty-run-
     * queue fast path; that is the case the single waiter slot cannot serve. */
    pid_t hog = fork();
    if (hog == 0) {
        close(m);
        close(s);
        close(ack[0]);
        close(ack[1]);
        for (int i = 0; i < KIDS; i++) {
            close(go[i][0]);
            close(go[i][1]);
        }
        for (;;)
            sched_yield();
    }
    pid_t kids[KIDS];
    for (int i = 0; i < KIDS; i++) {
        kids[i] = fork();
        if (kids[i] == 0) {
            close(m);
            close(ack[0]);
            for (int j = 0; j < KIDS; j++) {
                if (j == i) {
                    close(go[j][1]);
                } else {
                    close(go[j][0]);
                    close(go[j][1]);
                }
            }
            unsigned char b, token;
            for (int j = 0; j < n + WARM; j++) {
                if (read_full(s, &b, 1) != 1)
                    _exit(51);
                if (write_full(ack[1], &b, 1) != 1)
                    _exit(52);
                /* One data byte per reader per round: do not let a fast
                 * reader consume a second round's bytes before its peers. */
                if (read_full(go[i][0], &token, 1) != 1)
                    _exit(55);
            }
            _exit(0);
        }
    }
    close(s);
    close(ack[1]);
    for (int i = 0; i < KIDS; i++)
        close(go[i][0]);
    unsigned char out[KIDS], in[KIDS], token = 1;
    memset(out, 0x6d, sizeof out);
    int rounds = n + WARM;
    for (int i = 0; i < rounds; i++) {
        /* Give every reader time to reach its blocking read before the data
         * write: a pre-queued byte would let a legacy reader skip the wait
         * entirely and hide the single-waiter limitation. */
        usleep(1500);
        uint64_t t0 = 0;
        if (i >= WARM)
            t0 = rdtsc();
        if (!write_exact(m, out, KIDS) || !read_exact(ack[0], in, KIDS)) {
            close(m);
            close(ack[0]);
            stop_hog(hog);
            return 1;
        }
        if (i >= WARM)
            samples[i - WARM] = rdtsc() - t0;
        for (int k = 0; k < KIDS; k++) {
            if (write_exact(go[k][1], &token, 1) != 1) {
                close(m);
                close(ack[0]);
                stop_hog(hog);
                return 1;
            }
        }
    }
    int ok = 1;
    for (int i = 0; i < KIDS; i++) {
        int st = 0;
        waitpid(kids[i], &st, 0);
        if (!WIFEXITED(st) || WEXITSTATUS(st) != 0)
            ok = 0;
    }
    close(m);
    close(ack[0]);
    for (int i = 0; i < KIDS; i++)
        close(go[i][1]);
    stop_hog(hog);
    if (!ok)
        return 1;
    qsort(samples, (size_t)n, sizeof(samples[0]), cmp_u64);
    uint64_t med = samples[n / 2];
    uint64_t p90 = samples[(n * 90) / 100 < n ? (n * 90) / 100 : n - 1];
    printf("IPCWAIT multi kind=pty n=%d median_us=%llu min_us=%llu max_us=%llu "
           "p90_us=%llu cpu_us=%llu\n",
           n,
           (unsigned long long)((double)med / tsc_per_us + 0.5),
           (unsigned long long)((double)samples[0] / tsc_per_us + 0.5),
           (unsigned long long)((double)samples[n - 1] / tsc_per_us + 0.5),
           (unsigned long long)((double)p90 / tsc_per_us + 0.5),
           child_cpu_us());
    return 0;
}

static int bench_pty_thr(int bytes)
{
    if (bytes <= 0)
        bytes = 512 * 1024;
    int m, s;
    if (pty_pair(&m, &s) != 0)
        return 1;
    pid_t pid = fork();
    if (pid < 0)
        return 1;
    if (pid == 0) {
        close(m);
        char buf[4096];
        memset(buf, 0xa5, sizeof buf);
        long sent = 0;
        while (sent < bytes) {
            int want = (int)((bytes - sent) < (long)sizeof buf
                             ? (bytes - sent) : (long)sizeof buf);
            ssize_t n = write_full(s, buf, (size_t)want);
            if (n <= 0)
                _exit(21);
            sent += n;
        }
        _exit(0);
    }
    close(s);
    char buf[4096];
    long got = 0;
    struct timespec a, b;
    clock_gettime(CLOCK_MONOTONIC, &a);
    uint64_t t0 = rdtsc();
    while (got < bytes) {
        int want = (int)((bytes - got) < (long)sizeof buf
                         ? (bytes - got) : (long)sizeof buf);
        ssize_t n = read_full(m, buf, (size_t)want);
        if (n <= 0)
            break;
        got += n;
    }
    uint64_t t1 = rdtsc();
    clock_gettime(CLOCK_MONOTONIC, &b);
    int st = 0;
    waitpid(pid, &st, 0);
    close(m);
    double us = (double)(b.tv_sec - a.tv_sec) * 1e6
              + (double)(b.tv_nsec - a.tv_nsec) / 1e3;
    if (got != bytes || !WIFEXITED(st) || WEXITSTATUS(st) != 0) {
        printf("IPCWAIT ptythr FAIL got=%ld child=%d\n", got, st);
        return 1;
    }
    if (us < 1.0)
        us = (double)(t1 - t0) / tsc_per_us;
    printf("IPCWAIT thr kind=pty bytes=%d us=%llu mb_s=%.3f cpu_us=%llu\n",
           bytes, (unsigned long long)(us + 0.5),
           ((double)bytes / (1024.0 * 1024.0)) / (us / 1e6),
           child_cpu_us());
    return 0;
}

/* ------------------------------------------------------------- AF_UNIX */

static int socket_pair(int sv[2])
{
    return socketpair(AF_UNIX, SOCK_STREAM, 0, sv);
}

static int bench_unix_lat(int n, int load)
{
    if (n <= 0 || n > MAX_SAMPLES)
        n = 300;
    enum { WARM = 20 };
    int sv[2];
    if (socket_pair(sv) != 0) {
        printf("IPCWAIT unixlat setup-fail errno=%d\n", errno);
        return 1;
    }
    pid_t hog = 0;
    if (load) {
        hog = fork();
        if (hog == 0) {
            close(sv[0]);
            close(sv[1]);
            for (;;)
                sched_yield();
        }
    }
    pid_t pid = fork();
    if (pid < 0) {
        stop_hog(hog);
        close(sv[0]);
        close(sv[1]);
        return 1;
    }
    if (pid == 0) {
        close(sv[0]);
        unsigned char b;
        for (int i = 0; i < n + WARM; i++) {
            if (read_full(sv[1], &b, 1) != 1)
                _exit(11);
            if (write_full(sv[1], &b, 1) != 1)
                _exit(12);
        }
        _exit(0);
    }
    close(sv[1]);
    unsigned char b = 0x5a;
    for (int i = 0; i < WARM; i++) {
        if (!write_exact(sv[0], &b, 1) || !read_exact(sv[0], &b, 1)) {
            close(sv[0]);
            waitpid(pid, NULL, 0);
            stop_hog(hog);
            return 1;
        }
    }
    for (int i = 0; i < n; i++) {
        uint64_t t0 = rdtsc();
        if (!write_exact(sv[0], &b, 1) || !read_exact(sv[0], &b, 1)) {
            close(sv[0]);
            waitpid(pid, NULL, 0);
            stop_hog(hog);
            return 1;
        }
        samples[i] = rdtsc() - t0;
    }
    int st = 0;
    waitpid(pid, &st, 0);
    close(sv[0]);
    stop_hog(hog);
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 0) {
        printf("IPCWAIT unixlat FAIL child=%d\n", st);
        return 1;
    }
    qsort(samples, (size_t)n, sizeof(samples[0]), cmp_u64);
    uint64_t med = samples[n / 2];
    uint64_t p90 = samples[(n * 90) / 100 < n ? (n * 90) / 100 : n - 1];
    uint64_t min = samples[0], max = samples[n - 1];
    printf("IPCWAIT lat kind=unix load=%d n=%d median_us=%llu min_us=%llu "
           "max_us=%llu p90_us=%llu median_cyc=%llu tsc_per_us=%.3f\n",
           load, n,
           (unsigned long long)((double)med / tsc_per_us + 0.5),
           (unsigned long long)((double)min / tsc_per_us + 0.5),
           (unsigned long long)((double)max / tsc_per_us + 0.5),
           (unsigned long long)((double)p90 / tsc_per_us + 0.5),
           (unsigned long long)med, tsc_per_us);
    return 0;
}

static int bench_unix_multi(int n)
{
    enum { KIDS = 4, WARM = 5 };
    if (n <= 0 || n > MAX_SAMPLES)
        n = 100;
    int sv[2], ack[2], go[KIDS][2];
    if (socket_pair(sv) != 0 || pipe(ack) != 0)
        return 1;
    for (int i = 0; i < KIDS; i++) {
        if (pipe(go[i]) != 0) {
            close(sv[0]);
            close(sv[1]);
            return 1;
        }
    }
    pid_t hog = fork();
    if (hog == 0) {
        close(sv[0]);
        close(sv[1]);
        close(ack[0]);
        close(ack[1]);
        for (int i = 0; i < KIDS; i++) {
            close(go[i][0]);
            close(go[i][1]);
        }
        for (;;)
            sched_yield();
    }
    pid_t kids[KIDS];
    for (int i = 0; i < KIDS; i++) {
        kids[i] = fork();
        if (kids[i] == 0) {
            close(sv[0]);
            close(ack[0]);
            for (int j = 0; j < KIDS; j++) {
                if (j == i) {
                    close(go[j][1]);
                } else {
                    close(go[j][0]);
                    close(go[j][1]);
                }
            }
            unsigned char b, token;
            for (int j = 0; j < n + WARM; j++) {
                if (read_full(sv[1], &b, 1) != 1)
                    _exit(53);
                if (write_full(ack[1], &b, 1) != 1)
                    _exit(54);
                if (read_full(go[i][0], &token, 1) != 1)
                    _exit(56);
            }
            _exit(0);
        }
    }
    close(sv[1]);
    close(ack[1]);
    for (int i = 0; i < KIDS; i++)
        close(go[i][0]);
    unsigned char in[KIDS], token = 1;
    int rounds = n + WARM;
    for (int i = 0; i < rounds; i++) {
        usleep(1500);
        uint64_t t0 = 0;
        if (i >= WARM)
            t0 = rdtsc();
        for (int k = 0; k < KIDS; k++) {
            unsigned char b = 0x6d;
            if (!write_exact(sv[0], &b, 1)) {
                close(sv[0]);
                close(ack[0]);
                stop_hog(hog);
                return 1;
            }
        }
        if (!read_exact(ack[0], in, KIDS)) {
            close(sv[0]);
            close(ack[0]);
            stop_hog(hog);
            return 1;
        }
        if (i >= WARM)
            samples[i - WARM] = rdtsc() - t0;
        for (int k = 0; k < KIDS; k++) {
            if (write_exact(go[k][1], &token, 1) != 1) {
                close(sv[0]);
                close(ack[0]);
                stop_hog(hog);
                return 1;
            }
        }
    }
    int ok = 1;
    for (int i = 0; i < KIDS; i++) {
        int st = 0;
        waitpid(kids[i], &st, 0);
        if (!WIFEXITED(st) || WEXITSTATUS(st) != 0)
            ok = 0;
    }
    close(sv[0]);
    close(ack[0]);
    for (int i = 0; i < KIDS; i++)
        close(go[i][1]);
    stop_hog(hog);
    if (!ok)
        return 1;
    qsort(samples, (size_t)n, sizeof(samples[0]), cmp_u64);
    uint64_t med = samples[n / 2];
    uint64_t p90 = samples[(n * 90) / 100 < n ? (n * 90) / 100 : n - 1];
    printf("IPCWAIT multi kind=unix n=%d median_us=%llu min_us=%llu max_us=%llu "
           "p90_us=%llu cpu_us=%llu\n",
           n,
           (unsigned long long)((double)med / tsc_per_us + 0.5),
           (unsigned long long)((double)samples[0] / tsc_per_us + 0.5),
           (unsigned long long)((double)samples[n - 1] / tsc_per_us + 0.5),
           (unsigned long long)((double)p90 / tsc_per_us + 0.5),
           child_cpu_us());
    return 0;
}

static int bench_unix_thr(int bytes)
{
    if (bytes <= 0)
        bytes = 512 * 1024;
    int sv[2];
    if (socket_pair(sv) != 0)
        return 1;
    pid_t pid = fork();
    if (pid < 0)
        return 1;
    if (pid == 0) {
        close(sv[0]);
        char *buf = malloc(65536);
        if (!buf)
            _exit(21);
        memset(buf, 0xa5, 65536);
        long sent = 0;
        while (sent < bytes) {
            int want = (int)((bytes - sent) < 65536 ? (bytes - sent) : 65536);
            ssize_t n = write_full(sv[1], buf, (size_t)want);
            if (n <= 0)
                _exit(22);
            sent += n;
        }
        _exit(0);
    }
    close(sv[1]);
    char *buf = malloc(65536);
    if (!buf) {
        close(sv[0]);
        waitpid(pid, NULL, 0);
        return 1;
    }
    struct timespec a, b;
    clock_gettime(CLOCK_MONOTONIC, &a);
    uint64_t t0 = rdtsc();
    long got = 0;
    while (got < bytes) {
        int want = (int)((bytes - got) < 65536 ? (bytes - got) : 65536);
        ssize_t n = read_full(sv[0], buf, (size_t)want);
        if (n <= 0)
            break;
        got += n;
    }
    uint64_t t1 = rdtsc();
    clock_gettime(CLOCK_MONOTONIC, &b);
    int st = 0;
    waitpid(pid, &st, 0);
    close(sv[0]);
    free(buf);
    double us = (double)(b.tv_sec - a.tv_sec) * 1e6
              + (double)(b.tv_nsec - a.tv_nsec) / 1e3;
    if (got != bytes || !WIFEXITED(st) || WEXITSTATUS(st) != 0) {
        printf("IPCWAIT unixthr FAIL got=%ld child=%d\n", got, st);
        return 1;
    }
    if (us < 1.0)
        us = (double)(t1 - t0) / tsc_per_us;
    printf("IPCWAIT thr kind=unix bytes=%d us=%llu mb_s=%.3f cpu_us=%llu\n",
           bytes, (unsigned long long)(us + 0.5),
           ((double)bytes / (1024.0 * 1024.0)) / (us / 1e6),
           child_cpu_us());
    return 0;
}

/* ---------------------------------------------------------------- gate */

static volatile sig_atomic_t got_signal;

static void on_usr1(int sig)
{
    (void)sig;
    got_signal = 1;
}

static void install_usr1(void)
{
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = on_usr1;
    sigemptyset(&sa.sa_mask);
    sa.sa_flags = 0; /* no SA_RESTART: read must return EINTR */
    sigaction(SIGUSR1, &sa, NULL);
}

static void gate_socket_reader_wake(void)
{
    int sv[2];
    check(socket_pair(sv) == 0, "GATE SOCKETPAIR");
    pid_t pid = fork();
    if (pid == 0) {
        close(sv[0]);
        unsigned char b = 0;
        int ok = read_full(sv[1], &b, 1) == 1 && b == 0x41;
        _exit(ok ? 0 : 31);
    }
    close(sv[1]);
    usleep(20000);
    unsigned char b = 0x41;
    check(write_exact(sv[0], &b, 1), "GATE READER-WRITE");
    int st = 0;
    waitpid(pid, &st, 0);
    check(WIFEXITED(st) && WEXITSTATUS(st) == 0, "GATE READER-WAKE");
    close(sv[0]);
}

static void gate_socket_multi_waiter(void)
{
    enum { KIDS = 4 };
    int sv[2];
    check(socket_pair(sv) == 0, "GATE MULTI-SOCKETPAIR");
    pid_t kids[KIDS];
    for (int i = 0; i < KIDS; i++) {
        kids[i] = fork();
        if (kids[i] == 0) {
            close(sv[0]);
            unsigned char b = 0;
            /* Any of the four bytes is a valid delivery: scheduling decides
             * which child consumes which byte. */
            int ok = read_full(sv[1], &b, 1) == 1
                  && b >= 0x51 && b < 0x51 + KIDS;
            _exit(ok ? 0 : 32);
        }
    }
    close(sv[1]);
    usleep(30000);
    for (int i = 0; i < KIDS; i++) {
        unsigned char b = 0x51 + i;
        check(write_exact(sv[0], &b, 1), "GATE MULTI-WRITE");
        usleep(1000);
    }
    int ok = 1;
    for (int i = 0; i < KIDS; i++) {
        int st = 0;
        waitpid(kids[i], &st, 0);
        if (!WIFEXITED(st) || WEXITSTATUS(st) != 0)
            ok = 0;
    }
    close(sv[0]);
    check(ok, "GATE MULTI-WAKE");
}

static void gate_signal_cancel(void)
{
    int sv[2];
    check(socket_pair(sv) == 0, "GATE CANCEL-SOCKETPAIR");
    pid_t pid = fork();
    if (pid == 0) {
        close(sv[0]);
        install_usr1();
        unsigned char b = 0;
        ssize_t n = read(sv[1], &b, 1);
        int eintr = n < 0 && errno == EINTR && got_signal;
        close(sv[1]);
        _exit(eintr ? 0 : 33);
    }
    close(sv[1]);
    usleep(50000);
    kill(pid, SIGUSR1);
    int st = 0;
    waitpid(pid, &st, 0);
    check(WIFEXITED(st) && WEXITSTATUS(st) == 0, "GATE CANCEL-EINTR");
    close(sv[0]);

    /* The cancelled waiter must not swallow the next data wakeup. */
    check(socket_pair(sv) == 0, "GATE CANCEL-REUSE-PAIR");
    pid = fork();
    if (pid == 0) {
        close(sv[0]);
        install_usr1();
        unsigned char b = 0;
        ssize_t n = read(sv[1], &b, 1);
        if (!(n < 0 && errno == EINTR))
            _exit(34);
        n = read(sv[1], &b, 1);
        int ok = n == 1 && b == 0x62;
        close(sv[1]);
        _exit(ok ? 0 : 35);
    }
    close(sv[1]);
    usleep(50000);
    kill(pid, SIGUSR1);
    usleep(50000);
    unsigned char b = 0x62;
    check(write_exact(sv[0], &b, 1), "GATE CANCEL-REUSE-WRITE");
    st = 0;
    waitpid(pid, &st, 0);
    check(WIFEXITED(st) && WEXITSTATUS(st) == 0, "GATE CANCEL-REUSE-WAKE");
    close(sv[0]);
}

static void gate_lost_wakeup(void)
{
    enum { N = 200 };
    int sv[2];
    check(socket_pair(sv) == 0, "GATE LOST-SOCKETPAIR");
    pid_t pid = fork();
    if (pid == 0) {
        close(sv[0]);
        unsigned char b;
        for (int i = 0; i < N; i++) {
            if (read_full(sv[1], &b, 1) != 1 || b != (unsigned char)i)
                _exit(36);
        }
        _exit(0);
    }
    close(sv[1]);
    int ok = 1;
    for (int i = 0; i < N; i++) {
        unsigned char b = (unsigned char)i;
        /* Data is queued before the reader can be registered: the test and
         * the registration must observe the same condition under the lock. */
        if (!write_exact(sv[0], &b, 1))
            ok = 0;
        if ((i & 1) == 0)
            sched_yield();
    }
    int st = 0;
    waitpid(pid, &st, 0);
    close(sv[0]);
    check(ok && WIFEXITED(st) && WEXITSTATUS(st) == 0, "GATE LOST-WAKE");
}

static void gate_socket_eof(void)
{
    int sv[2];
    check(socket_pair(sv) == 0, "GATE EOF-SOCKETPAIR");
    pid_t pid = fork();
    if (pid == 0) {
        close(sv[0]);
        unsigned char b;
        ssize_t n = read(sv[1], &b, 1);
        close(sv[1]);
        _exit(n == 0 ? 0 : 37);
    }
    close(sv[1]);
    usleep(30000);
    close(sv[0]);
    int st = 0;
    waitpid(pid, &st, 0);
    check(WIFEXITED(st) && WEXITSTATUS(st) == 0, "GATE EOF-WAKE");
}

static void gate_socket_blocked_writer(void)
{
    enum { FILL = 16 * 1024 };
    int sv[2];
    check(socket_pair(sv) == 0, "GATE WRITER-SOCKETPAIR");
    int fl = fcntl(sv[0], F_GETFL, 0);
    fcntl(sv[0], F_SETFL, fl | O_NONBLOCK);
    char *buf = malloc(FILL);
    if (!buf) {
        failures++;
        printf("IPCWAIT-FAIL GATE WRITER-MALLOC\n");
        return;
    }
    memset(buf, 0x33, FILL);
    int filled = 0;
    while (filled < 200) {
        ssize_t n = write(sv[0], buf, FILL);
        if (n < 0) {
            if (errno == EAGAIN)
                break;
            if (errno == EINTR)
                continue;
            break;
        }
        filled++;
    }
    free(buf);
    fcntl(sv[0], F_SETFL, fl);
    check(filled > 0, "GATE WRITER-FILL");

    pid_t pid = fork();
    if (pid == 0) {
        close(sv[1]);
        unsigned char b = 0x63;
        int ok = write_full(sv[0], &b, 1) == 1;
        close(sv[0]);
        _exit(ok ? 0 : 38);
    }
    close(sv[0]);
    usleep(30000);
    /* Drain one segment's worth: the blocked writer must be woken by space. */
    char sink[FILL];
    ssize_t got = read_full(sv[1], sink, FILL);
    int st = 0;
    waitpid(pid, &st, 0);
    close(sv[1]);
    check(got > 0 && WIFEXITED(st) && WEXITSTATUS(st) == 0,
          "GATE WRITER-WAKE");
}

static void gate_pty_reader_wake(void)
{
    int m, s;
    if (pty_pair(&m, &s) != 0) {
        check(0, "GATE PTY-PAIR");
        return;
    }
    pid_t pid = fork();
    if (pid == 0) {
        close(m);
        unsigned char b = 0;
        int ok = read_full(s, &b, 1) == 1 && b == 0x70;
        _exit(ok ? 0 : 39);
    }
    close(s);
    usleep(20000);
    unsigned char b = 0x70;
    int st = 0;
    check(write_exact(m, &b, 1), "GATE PTY-WRITE");
    waitpid(pid, &st, 0);
    check(WIFEXITED(st) && WEXITSTATUS(st) == 0, "GATE PTY-READ-WAKE");
    close(m);
}

static void gate_pty_multi_waiter(void)
{
    int m, s;
    if (pty_pair(&m, &s) != 0) {
        check(0, "GATE PTY-MULTI-PAIR");
        return;
    }
    enum { KIDS = 2 };
    pid_t kids[KIDS];
    for (int i = 0; i < KIDS; i++) {
        kids[i] = fork();
        if (kids[i] == 0) {
            close(m);
            unsigned char b = 0;
            int ok = read_full(s, &b, 1) == 1
                  && b >= 0x74 && b < 0x74 + KIDS;
            _exit(ok ? 0 : 40);
        }
    }
    /* Keep the slave open in the parent: the children own the reads. */
    usleep(30000);
    unsigned char a = 0x74, b = 0x75;
    write_exact(m, &a, 1);
    usleep(1000);
    write_exact(m, &b, 1);
    int ok = 1;
    for (int i = 0; i < KIDS; i++) {
        int st = 0;
        waitpid(kids[i], &st, 0);
        if (!WIFEXITED(st) || WEXITSTATUS(st) != 0)
            ok = 0;
    }
    check(ok, "GATE PTY-MULTI-WAKE");
    close(s);
    close(m);
}

static void gate_pty_blocked_writer(void)
{
    int m, s;
    if (pty_pair(&m, &s) != 0) {
        check(0, "GATE PTY-WRITER-PAIR");
        return;
    }
    char fill[4096];
    memset(fill, 0x44, sizeof fill);
    check(write_exact(s, fill, sizeof fill), "GATE PTY-WRITER-FILL");
    pid_t pid = fork();
    if (pid == 0) {
        close(m);
        unsigned char b = 0x77;
        int ok = write_full(s, &b, 1) == 1;
        close(s);
        _exit(ok ? 0 : 41);
    }
    usleep(30000);
    char sink[4096];
    ssize_t got = read_full(m, sink, sizeof sink);
    int st = 0;
    waitpid(pid, &st, 0);
    check(got == (ssize_t)sizeof sink && WIFEXITED(st) && WEXITSTATUS(st) == 0,
          "GATE PTY-WRITER-WAKE");
    close(s);
    close(m);
}

static void gate_accept_wake(void)
{
    const char *path = "/tmp/ipcwait-accept.sock";
    unlink(path);
    int l = socket(AF_UNIX, SOCK_STREAM, 0);
    if (l < 0) {
        check(0, "GATE ACCEPT-SOCKET");
        return;
    }
    struct sockaddr_un addr;
    memset(&addr, 0, sizeof addr);
    addr.sun_family = AF_UNIX;
    strncpy(addr.sun_path, path, sizeof addr.sun_path - 1);
    if (bind(l, (struct sockaddr *)&addr, sizeof addr) != 0 ||
        listen(l, 8) != 0) {
        check(0, "GATE ACCEPT-BIND");
        close(l);
        return;
    }
    pid_t pid = fork();
    if (pid == 0) {
        int c = accept(l, NULL, NULL);
        int ok = c >= 0;
        if (ok)
            close(c);
        close(l);
        _exit(ok ? 0 : 42);
    }
    usleep(50000);
    int c = socket(AF_UNIX, SOCK_STREAM, 0);
    int ok = c >= 0 && connect(c, (struct sockaddr *)&addr, sizeof addr) == 0;
    if (c >= 0)
        close(c);
    int st = 0;
    waitpid(pid, &st, 0);
    close(l);
    unlink(path);
    check(ok && WIFEXITED(st) && WEXITSTATUS(st) == 0, "GATE ACCEPT-WAKE");
}

/* A server that blocks in epoll_wait on a listening AF_UNIX socket must be
 * woken by the next connection.  Direct accept() uses the listener's accept
 * queue; if the epoll watch path arms the data-read queue instead, the first
 * client can work only because its connection was already pending, while
 * every later client waits in connect() until the epoll timeout.  Xwayland
 * hit exactly this between the X11 probe and xeyes. */
static void gate_accept_epoll_wake(void)
{
    const char *path = "/tmp/ipcwait-epoll.sock";
    unlink(path);
    int l = socket(AF_UNIX, SOCK_STREAM, 0);
    struct sockaddr_un addr;
    memset(&addr, 0, sizeof addr);
    addr.sun_family = AF_UNIX;
    strncpy(addr.sun_path, path, sizeof addr.sun_path - 1);
    if (l < 0 || bind(l, (struct sockaddr *)&addr, sizeof addr) != 0 ||
        listen(l, 4) != 0) {
        check(0, "GATE ACCEPT-EPOLL-SOCKET");
        if (l >= 0)
            close(l);
        return;
    }

    /* Serve one client first so this reproduces the long-lived server state
     * rather than a listener that has never accepted. */
    pid_t first = fork();
    if (first == 0) {
        int c = socket(AF_UNIX, SOCK_STREAM, 0);
        int ok = c >= 0 && connect(c, (struct sockaddr *)&addr, sizeof addr) == 0;
        if (c >= 0)
            close(c);
        _exit(ok ? 0 : 41);
    }
    if (first < 0) {
        check(0, "GATE ACCEPT-EPOLL-FIRST-FORK");
        close(l);
        return;
    }
    usleep(50000);
    int c1 = accept(l, NULL, NULL);
    int st = 0;
    waitpid(first, &st, 0);
    if (c1 >= 0)
        close(c1);
    check(c1 >= 0 && WIFEXITED(st) && WEXITSTATUS(st) == 0,
          "GATE ACCEPT-EPOLL-FIRST");

    int ep = epoll_create1(0);
    struct epoll_event ev;
    memset(&ev, 0, sizeof ev);
    ev.events = EPOLLIN;
    ev.data.fd = l;
    if (ep < 0 || epoll_ctl(ep, EPOLL_CTL_ADD, l, &ev) != 0) {
        check(0, "GATE ACCEPT-EPOLL-ADD");
        close(l);
        if (ep >= 0)
            close(ep);
        return;
    }

    /* A runnable background task makes the epoll sleep actually switch away
     * instead of falling through the empty-run-queue fast path, which would
     * busy-retry and mask a missing wakeup.  This mirrors Xwayland sleeping
     * while xeyes is runnable in XOpenDisplay. */
    pid_t hog = fork();
    if (hog == 0) {
        close(ep);
        close(l);
        for (;;)
            sched_yield();
    }

    /* The child connects only after the parent has had time to sleep in
     * epoll_wait, then waits for an acknowledgement byte. */
    pid_t second = fork();
    if (second == 0) {
        usleep(300000);
        int c = socket(AF_UNIX, SOCK_STREAM, 0);
        int ok = c >= 0 && connect(c, (struct sockaddr *)&addr, sizeof addr) == 0;
        if (ok) {
            char b = 0;
            ok = read(c, &b, 1) == 1;
        }
        if (c >= 0)
            close(c);
        _exit(ok ? 0 : 42);
    }
    if (second < 0) {
        check(0, "GATE ACCEPT-EPOLL-SECOND-FORK");
        stop_hog(hog);
        close(ep);
        close(l);
        return;
    }
    struct epoll_event out;
    struct timespec t0, t1;
    clock_gettime(CLOCK_MONOTONIC, &t0);
    int n = epoll_wait(ep, &out, 1, 3000);
    clock_gettime(CLOCK_MONOTONIC, &t1);
    double wake_ms = (double)(t1.tv_sec - t0.tv_sec) * 1000.0
                   + (double)(t1.tv_nsec - t0.tv_nsec) / 1e6;
    int c2 = (n == 1 && (out.events & EPOLLIN)) ? accept(l, NULL, NULL) : -1;
    /* The client connects at 300 ms.  A missing accept-queue wake still
     * returns a ready event when the 3 s timeout expires and the loop
     * re-polls, so require the prompt wake, not just eventual readiness. */
    check(n == 1 && (out.events & EPOLLIN) && c2 >= 0 && wake_ms < 1500.0,
          "GATE ACCEPT-EPOLL-WAKE");
    printf("IPCWAIT accept-epoll wake_ms=%.1f\n", wake_ms);
    if (c2 >= 0) {
        char b = 0x45;
        if (!write_exact(c2, &b, 1))
            check(0, "GATE ACCEPT-EPOLL-ACK");
        close(c2);
    } else {
        /* Keep a regression from hanging the whole gate: the client is
         * blocked waiting for an acknowledgement that can never be sent
         * until the listener is accepted. */
        kill(second, SIGKILL);
    }
    st = 0;
    waitpid(second, &st, 0);
    check(WIFEXITED(st) && WEXITSTATUS(st) == 0, "GATE ACCEPT-EPOLL-CLIENT");

    stop_hog(hog);
    close(ep);
    close(l);
    unlink(path);
}

/* Edge-triggered listener refill: accept the first client, then let a second
 * client connect before the next epoll_wait.  Linux's edge callback fires on
 * the new connection; comparing only the user-visible readiness bit would see
 * the listener still "ready" and suppress the second edge forever.  This is
 * the second Xwayland connection (xeyes after the probe). */
static void gate_accept_epoll_et_refill(void)
{
    const char *path = "/tmp/ipcwait-epollet.sock";
    unlink(path);
    int l = socket(AF_UNIX, SOCK_STREAM, 0);
    struct sockaddr_un addr;
    memset(&addr, 0, sizeof addr);
    addr.sun_family = AF_UNIX;
    strncpy(addr.sun_path, path, sizeof addr.sun_path - 1);
    if (l < 0 || bind(l, (struct sockaddr *)&addr, sizeof addr) != 0 ||
        listen(l, 4) != 0) {
        check(0, "GATE ACCEPT-EPOLL-ET-SOCKET");
        if (l >= 0)
            close(l);
        return;
    }
    int ep = epoll_create1(0);
    struct epoll_event ev;
    memset(&ev, 0, sizeof ev);
    ev.events = EPOLLIN | EPOLLET;
    ev.data.fd = l;
    if (ep < 0 || epoll_ctl(ep, EPOLL_CTL_ADD, l, &ev) != 0) {
        check(0, "GATE ACCEPT-EPOLL-ET-ADD");
        close(l);
        if (ep >= 0)
            close(ep);
        return;
    }

    int c1 = socket(AF_UNIX, SOCK_STREAM, 0);
    int ok1 = c1 >= 0 && connect(c1, (struct sockaddr *)&addr, sizeof addr) == 0;
    struct epoll_event out;
    int n1;
    do {
        n1 = epoll_wait(ep, &out, 1, 1000);
    } while (n1 < 0 && errno == EINTR);
    int s1 = (n1 == 1 && (out.events & EPOLLIN)) ? accept(l, NULL, NULL) : -1;
    printf("IPCWAIT accept-epoll-et first connect=%d n=%d rev=0x%x errno=%d\n",
           ok1, n1, n1 == 1 ? out.events : 0, errno);
    check(ok1 && n1 == 1 && s1 >= 0, "GATE ACCEPT-EPOLL-ET-FIRST");
    if (s1 >= 0)
        close(s1);
    if (c1 >= 0)
        close(c1);

    /* Refill the accept queue before the next poll. */
    int c2 = socket(AF_UNIX, SOCK_STREAM, 0);
    int ok2 = c2 >= 0 && connect(c2, (struct sockaddr *)&addr, sizeof addr) == 0;
    struct epoll_event out2;
    int n2;
    do {
        n2 = epoll_wait(ep, &out2, 1, 1000);
    } while (n2 < 0 && errno == EINTR);
    int s2 = (n2 == 1 && (out2.events & EPOLLIN)) ? accept(l, NULL, NULL) : -1;
    printf("IPCWAIT accept-epoll-et refill connect=%d n=%d rev=0x%x errno=%d\n",
           ok2, n2, n2 == 1 ? out2.events : 0, errno);
    check(ok2 && n2 == 1 && s2 >= 0, "GATE ACCEPT-EPOLL-ET-REFILL");
    if (s2 >= 0)
        close(s2);
    if (c2 >= 0)
        close(c2);
    close(ep);
    close(l);
    unlink(path);
}

static void gate_pty_signal_cancel(void)
{
    int m, s;
    if (pty_pair(&m, &s) != 0) {
        check(0, "GATE PTY-CANCEL-PAIR");
        return;
    }
    pid_t pid = fork();
    if (pid == 0) {
        close(m);
        install_usr1();
        unsigned char b;
        ssize_t n = read(s, &b, 1);
        if (!(n < 0 && errno == EINTR && got_signal))
            _exit(43);
        n = read(s, &b, 1);
        int ok = n == 1 && b == 0x7a;
        close(s);
        _exit(ok ? 0 : 44);
    }
    close(s);
    usleep(50000);
    kill(pid, SIGUSR1);
    usleep(50000);
    unsigned char b = 0x7a;
    write_exact(m, &b, 1);
    int st = 0;
    waitpid(pid, &st, 0);
    check(WIFEXITED(st) && WEXITSTATUS(st) == 0, "GATE PTY-CANCEL-WAKE");
    close(m);
}

static int gate(void)
{
    failures = 0;
    gate_socket_reader_wake();
    gate_socket_multi_waiter();
    gate_signal_cancel();
    gate_lost_wakeup();
    gate_socket_eof();
    gate_socket_blocked_writer();
    gate_pty_reader_wake();
    gate_pty_multi_waiter();
    gate_pty_blocked_writer();
    gate_accept_wake();
    gate_accept_epoll_wake();
    gate_accept_epoll_et_refill();
    gate_pty_signal_cancel();
    printf("IPCWAIT-RESULT %s failures=%d\n",
           failures == 0 ? "PASS" : "FAIL", failures);
    return failures == 0 ? 0 : 1;
}

int main(int argc, char **argv)
{
    setvbuf(stdout, NULL, _IOLBF, 0);
    calibrate_tsc();
    if (argc < 2) {
        printf("IPCWAIT usage: ipcbench ptylat|ptythr|unixlat|unixthr|gate N\n");
        return 2;
    }
    int n = argc > 2 ? atoi(argv[2]) : 0;
    if (strcmp(argv[1], "ptylat") == 0)
        return bench_pty_lat(n, 0);
    if (strcmp(argv[1], "ptylatload") == 0)
        return bench_pty_lat(n, 1);
    if (strcmp(argv[1], "ptymulti") == 0)
        return bench_pty_multi(n);
    if (strcmp(argv[1], "ptythr") == 0)
        return bench_pty_thr(n);
    if (strcmp(argv[1], "unixlat") == 0)
        return bench_unix_lat(n, 0);
    if (strcmp(argv[1], "unixlatload") == 0)
        return bench_unix_lat(n, 1);
    if (strcmp(argv[1], "unixmulti") == 0)
        return bench_unix_multi(n);
    if (strcmp(argv[1], "unixthr") == 0)
        return bench_unix_thr(n);
    if (strcmp(argv[1], "gate") == 0)
        return gate();
    printf("IPCWAIT unknown mode %s\n", argv[1]);
    return 2;
}
