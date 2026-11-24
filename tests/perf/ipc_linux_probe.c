/* ipc_linux_probe.c: Linux-ABI IPC/syscall-path probe.
 *
 * Booted on a baseline kernel and a candidate kernel with the same static
 * binary.  Every row is a within-boot measurement; tests/perf/ipc_perf.py
 * compares the candidate against the baseline for identical code.
 *
 * Output:
 *   IPCPERF linux <name> n=<n> cycles=<c> bytes=<b> calls=<k>
 *   IPCPERF-TSC tsc_per_us=<float>
 *
 * TSC is calibrated against CLOCK_MONOTONIC in the same boot, so cycles can
 * be converted to microseconds without assuming the host clock.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#ifndef SYS_getdents64
#define SYS_getdents64 217
#endif

static double tsc_per_us = 1.0;

static inline uint64_t rdtsc(void) {
    uint32_t lo, hi;
    __asm__ __volatile__("rdtsc" : "=a"(lo), "=d"(hi));
    return ((uint64_t)hi << 32) | lo;
}

static uint64_t now_us(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000u + (uint64_t)ts.tv_nsec / 1000u;
}

static void calibrate(void) {
    struct timespec req = {.tv_sec = 0, .tv_nsec = 100 * 1000 * 1000};
    uint64_t t0 = rdtsc();
    uint64_t u0 = now_us();
    nanosleep(&req, NULL);
    uint64_t u1 = now_us();
    uint64_t t1 = rdtsc();
    uint64_t du = u1 - u0;
    if (du < 1000) du = 1000;
    tsc_per_us = (double)(t1 - t0) / (double)du;
    printf("IPCPERF-TSC tsc_per_us=%.3f\n", tsc_per_us);
    fflush(stdout);
}

static void report(const char *name, uint64_t n, uint64_t cycles,
                   uint64_t bytes, uint64_t calls) {
    printf("IPCPERF linux %s n=%llu cycles=%llu bytes=%llu calls=%llu\n",
           name, (unsigned long long)n, (unsigned long long)cycles,
           (unsigned long long)bytes, (unsigned long long)calls);
    fflush(stdout);
}

static void report_err(const char *name, const char *what, int err) {
    printf("IPCPERF linux %s n=0 cycles=0 bytes=0 calls=0 error=%s:%d\n",
           name, what, err);
    fflush(stdout);
}

/* 4 MiB through a pipe in 64 KiB user writes; the reader drains until EOF. */
static void bench_pipe_stream(void) {
    const size_t total = 4u * 1024u * 1024u;
    const size_t chunk = 64u * 1024u;
    int p[2];
    if (pipe(p) != 0) { report_err("pipe_stream", "pipe", errno); return; }
    pid_t pid = fork();
    if (pid < 0) { report_err("pipe_stream", "fork", errno); return; }
    if (pid == 0) {
        close(p[1]);
        char *buf = malloc(chunk);
        size_t got = 0;
        while (got < total) {
            ssize_t n = read(p[0], buf, chunk);
            if (n <= 0) break;
            got += (size_t)n;
        }
        _exit(got == total ? 0 : 1);
    }
    close(p[0]);
    char *buf = malloc(chunk);
    memset(buf, 0x5a, chunk);
    uint64_t t0 = rdtsc();
    size_t sent = 0;
    uint64_t calls = 0;
    while (sent < total) {
        ssize_t n = write(p[1], buf, chunk);
        calls++;
        if (n <= 0) break;
        sent += (size_t)n;
    }
    close(p[1]);
    int st = 0;
    waitpid(pid, &st, 0);
    uint64_t dt = rdtsc() - t0;
    free(buf);
    report("pipe_stream", calls, dt, sent, calls);
}

/* 1 MiB through an AF_UNIX SOCK_STREAM pair in 64 KiB sends. */
static void bench_unix_stream(void) {
    const size_t total = 1u * 1024u * 1024u;
    const size_t chunk = 64u * 1024u;
    int sv[2];
    if (socketpair(AF_UNIX, SOCK_STREAM, 0, sv) != 0) {
        report_err("unix_stream", "socketpair", errno);
        return;
    }
    pid_t pid = fork();
    if (pid < 0) { report_err("unix_stream", "fork", errno); return; }
    if (pid == 0) {
        close(sv[1]);
        char *buf = malloc(chunk);
        size_t got = 0;
        while (got < total) {
            ssize_t n = read(sv[0], buf, chunk);
            if (n <= 0) break;
            got += (size_t)n;
        }
        _exit(got == total ? 0 : 1);
    }
    close(sv[0]);
    char *buf = malloc(chunk);
    memset(buf, 0xa5, chunk);
    uint64_t t0 = rdtsc();
    size_t sent = 0;
    uint64_t calls = 0;
    while (sent < total) {
        ssize_t n = write(sv[1], buf, chunk);
        calls++;
        if (n <= 0) break;
        sent += (size_t)n;
    }
    close(sv[1]);
    int st = 0;
    waitpid(pid, &st, 0);
    uint64_t dt = rdtsc() - t0;
    free(buf);
    report("unix_stream", calls, dt, sent, calls);
}

/* Round-trip epoll wake: parent arms epoll on data pipe, pokes child on a
 * control pipe, child writes one byte, parent's epoll_wait must see it. */
static void bench_epoll_wake(void) {
    enum { N = 200 };
    int data[2], ctl[2];
    if (pipe(data) != 0 || pipe(ctl) != 0) {
        report_err("epoll_wake", "pipe", errno);
        return;
    }
    int ep = epoll_create1(0);
    if (ep < 0) { report_err("epoll_wake", "epoll_create1", errno); return; }
    struct epoll_event ev;
    memset(&ev, 0, sizeof(ev));
    ev.events = EPOLLIN;
    ev.data.u64 = 0x1234;
    if (epoll_ctl(ep, EPOLL_CTL_ADD, data[0], &ev) != 0) {
        report_err("epoll_wake", "epoll_ctl", errno);
        return;
    }
    pid_t pid = fork();
    if (pid < 0) { report_err("epoll_wake", "fork", errno); return; }
    if (pid == 0) {
        close(data[0]);
        close(ctl[1]);
        for (int i = 0; i < N; i++) {
            char c;
            if (read(ctl[0], &c, 1) != 1) _exit(2);
            if (write(data[1], "x", 1) != 1) _exit(3);
        }
        _exit(0);
    }
    close(data[1]);
    close(ctl[0]);
    char c = 'y';
    uint64_t t0 = rdtsc();
    int ok = 0;
    for (int i = 0; i < N; i++) {
        if (write(ctl[1], &c, 1) != 1) break;
        int n = epoll_wait(ep, &ev, 1, 2000);
        if (n == 1 && (ev.events & EPOLLIN) && ev.data.u64 == 0x1234) ok++;
        char d;
        if (read(data[0], &d, 1) != 1) break;
    }
    uint64_t dt = rdtsc() - t0;
    close(ctl[1]);
    int st = 0;
    waitpid(pid, &st, 0);
    close(ep);
    close(data[0]);
    close(ctl[0]);
    report("epoll_wake", N, dt, (uint64_t)ok, (uint64_t)ok);
}

/* poll(2) over 128 descriptors that are all empty: the timed path is the
 * per-fd user copy, not readiness. */
static void bench_poll_batch(void) {
    enum { PAIRS = 64, FDS = PAIRS * 2, N = 1000 };
    int pipes[PAIRS][2];
    struct pollfd pfd[FDS];
    int made = 0;
    for (int i = 0; i < PAIRS; i++) {
        if (pipe(pipes[i]) != 0) break;
        pfd[made].fd = pipes[i][0];
        pfd[made].events = POLLIN;
        pfd[made].revents = 0;
        made++;
        pfd[made].fd = pipes[i][1];
        pfd[made].events = POLLOUT | POLLIN;
        pfd[made].revents = 0;
        made++;
    }
    if (made < FDS) {
        report_err("poll_batch", "pipe", errno);
    } else {
        uint64_t t0 = rdtsc();
        int acc = 0;
        for (int i = 0; i < N; i++) {
            acc += poll(pfd, FDS, 0);
        }
        uint64_t dt = rdtsc() - t0;
        report("poll_batch", N, dt, (uint64_t)acc, FDS);
    }
    for (int i = 0; i < made / 2; i++) {
        close(pipes[i][0]);
        close(pipes[i][1]);
    }
}

/* mincore() over 4 MiB: one result byte per page. */
static void bench_mincore(void) {
    const size_t len = 4u * 1024u * 1024u;
    const size_t pages = len / 4096u;
    unsigned char *vec = malloc(pages);
    void *base = mmap(NULL, len, PROT_READ | PROT_WRITE,
                      MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (base == MAP_FAILED || !vec) {
        report_err("mincore", "mmap", errno);
        return;
    }
    memset(base, 1, len);
    enum { N = 50 };
    uint64_t t0 = rdtsc();
    int ok = 0;
    for (int i = 0; i < N; i++) {
        ok += mincore(base, len, vec);
    }
    uint64_t dt = rdtsc() - t0;
    report("mincore", N * pages, dt, pages * N, N);
    if (ok != 0) printf("IPCPERF-linux-check mincore_rc=%d\n", ok);
    munmap(base, len);
    free(vec);
}

struct linux_dirent64_local {
    uint64_t d_ino;
    int64_t d_off;
    unsigned short d_reclen;
    unsigned char d_type;
    char d_name[];
};

/* getdents64 over a 500-entry /tmp directory. */
static void bench_getdents(void) {
    enum { FILES = 500, REPS = 20 };
    const char *dir = "/tmp/ipc-dir";
    mkdir(dir, 0700);
    char path[128];
    for (int i = 0; i < FILES; i++) {
        snprintf(path, sizeof(path), "%s/f%04d", dir, i);
        int fd = open(path, O_CREAT | O_TRUNC | O_WRONLY, 0600);
        if (fd >= 0) close(fd);
    }
    int dfd = open(dir, O_RDONLY | O_DIRECTORY);
    if (dfd < 0) { report_err("getdents", "open", errno); return; }
    static char buf[32768];
    uint64_t total_entries = 0;
    uint64_t total_calls = 0;
    uint64_t t0 = rdtsc();
    for (int r = 0; r < REPS; r++) {
        lseek(dfd, 0, SEEK_SET);
        for (;;) {
            long n = syscall(SYS_getdents64, dfd, buf, (long)sizeof(buf));
            if (n <= 0) break;
            total_calls++;
            long off = 0;
            while (off < n) {
                struct linux_dirent64_local *d =
                    (struct linux_dirent64_local *)(buf + off);
                total_entries++;
                if (d->d_reclen == 0) break;
                off += d->d_reclen;
            }
        }
    }
    uint64_t dt = rdtsc() - t0;
    close(dfd);
    report("getdents", total_entries, dt, total_calls, total_calls);
    for (int i = 0; i < FILES; i++) {
        snprintf(path, sizeof(path), "%s/f%04d", dir, i);
        unlink(path);
    }
    rmdir(dir);
}

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    calibrate();
    printf("IPCPERF linux start\n");
    bench_pipe_stream();
    bench_unix_stream();
    bench_epoll_wake();
    bench_poll_batch();
    bench_mincore();
    bench_getdents();
    printf("IPCPERF linux done\n");
    return 0;
}
