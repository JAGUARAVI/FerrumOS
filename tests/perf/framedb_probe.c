/*
 * framedb_probe: fork/COW, teardown, exec and munmap timing for the dense
 * frame-database A/B.  Static glibc, Linux ABI, run as
 * `linux /disk/bin/framedb-probe` from the guest shell.
 *
 * Each scenario prints one `FRAMEDB key=value` line.  The probe does not
 * itself claim a speedup; tests/perf/framedb_ab.py compares the same probe
 * and image on the baseline and candidate kernels.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define PAGE 4096u
#define FORK_BYTES (8u * 1024u * 1024u)
#define FORK_ITERS 6
#define TEARDOWN_BYTES (8u * 1024u * 1024u)
#define TEARDOWN_ITERS 6
#define MUNMAP_BYTES (32u * 1024u * 1024u)
#define MUNMAP_ITERS 6
#define EXEC_ITERS 6

static const char *g_self = "/disk/framedb-probe";

static uint64_t now_ns(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) {
        return 0;
    }
    return (uint64_t)ts.tv_sec * 1000000000ull + (uint64_t)ts.tv_nsec;
}

static void touch_pages(void *p, size_t bytes) {
    volatile unsigned char *q = (volatile unsigned char *)p;
    for (size_t off = 0; off < bytes; off += PAGE) {
        q[off] = (unsigned char)(off / PAGE);
    }
}

static void cow_write_pages(void *p, size_t bytes) {
    volatile unsigned char *q = (volatile unsigned char *)p;
    for (size_t off = 0; off < bytes; off += PAGE) {
        q[off] ^= 0x5au;
    }
}

static int wait_ok(pid_t pid) {
    int status;
    for (;;) {
        pid_t r = waitpid(pid, &status, 0);
        if (r == pid) {
            return WIFEXITED(status) && WEXITSTATUS(status) == 0;
        }
        if (r < 0 && errno == EINTR) {
            continue;
        }
        return 0;
    }
}

static void bench_fork_cow(void) {
    unsigned char *p = mmap(NULL, FORK_BYTES, PROT_READ | PROT_WRITE,
                            MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (p == MAP_FAILED) {
        printf("FRAMEDB fork_cow_fail=mmap\n");
        return;
    }
    touch_pages(p, FORK_BYTES);
    int fail = 0;
    uint64_t t0 = now_ns();
    for (int i = 0; i < FORK_ITERS; i++) {
        pid_t pid = fork();
        if (pid == 0) {
            cow_write_pages(p, FORK_BYTES);
            _exit(0);
        }
        if (pid < 0) {
            fail++;
            break;
        }
        if (!wait_ok(pid)) {
            fail++;
        }
    }
    uint64_t dt = now_ns() - t0;
    printf("FRAMEDB fork_cow_ns=%llu iters=%d bytes=%u fail=%d\n",
           (unsigned long long)dt, FORK_ITERS, (unsigned)FORK_BYTES, fail);
    munmap(p, FORK_BYTES);
}

static void bench_teardown(void) {
    int fail = 0;
    uint64_t t0 = now_ns();
    for (int i = 0; i < TEARDOWN_ITERS; i++) {
        pid_t pid = fork();
        if (pid == 0) {
            void *q = mmap(NULL, TEARDOWN_BYTES, PROT_READ | PROT_WRITE,
                           MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
            if (q == MAP_FAILED) {
                _exit(2);
            }
            touch_pages(q, TEARDOWN_BYTES);
            _exit(0);
        }
        if (pid < 0) {
            fail++;
            break;
        }
        if (!wait_ok(pid)) {
            fail++;
        }
    }
    uint64_t dt = now_ns() - t0;
    printf("FRAMEDB teardown_ns=%llu iters=%d bytes=%u fail=%d\n",
           (unsigned long long)dt, TEARDOWN_ITERS, (unsigned)TEARDOWN_BYTES, fail);
}

static void bench_exec(void) {
    int fail = 0;
    uint64_t t0 = now_ns();
    for (int i = 0; i < EXEC_ITERS; i++) {
        pid_t pid = fork();
        if (pid == 0) {
            execl(g_self, g_self, "--child", (char *)NULL);
            _exit(127);
        }
        if (pid < 0) {
            fail++;
            break;
        }
        if (!wait_ok(pid)) {
            fail++;
        }
    }
    uint64_t dt = now_ns() - t0;
    printf("FRAMEDB exec_ns=%llu iters=%d fail=%d\n",
           (unsigned long long)dt, EXEC_ITERS, fail);
}

static void bench_munmap(void) {
    uint64_t total = 0;
    int fail = 0;
    for (int i = 0; i < MUNMAP_ITERS; i++) {
        unsigned char *p = mmap(NULL, MUNMAP_BYTES, PROT_READ | PROT_WRITE,
                                MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (p == MAP_FAILED) {
            fail++;
            break;
        }
        touch_pages(p, MUNMAP_BYTES);
        uint64_t t0 = now_ns();
        if (munmap(p, MUNMAP_BYTES) != 0) {
            fail++;
        }
        total += now_ns() - t0;
    }
    printf("FRAMEDB munmap_ns=%llu iters=%d bytes=%u fail=%d\n",
           (unsigned long long)total, MUNMAP_ITERS, (unsigned)MUNMAP_BYTES, fail);
}

int main(int argc, char **argv) {
    if (argc > 1 && strcmp(argv[1], "--child") == 0) {
        return 0;
    }
    if (argc > 0 && argv[0] && argv[0][0] == '/') {
        g_self = argv[0];
    }
    setvbuf(stdout, NULL, _IONBF, 0);
    printf("FRAMEDB start page=%u\n", (unsigned)PAGE);
    bench_fork_cow();
    bench_teardown();
    bench_exec();
    bench_munmap();
    printf("FRAMEDB-OK\n");
    return 0;
}
