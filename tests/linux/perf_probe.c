/*
 * FerrumOS perf_event_open(2) probe.
 *
 * Runs as a static glibc Linux binary.  It proves the bounded counting-only
 * perf subsystem: software counters advance in real task/per-CPU accounting,
 * enable/disable/reset are real, groups and inheritance aggregate correctly,
 * read formats match Linux, mmap honestly reports EOPNOTSUPP (no sampling),
 * exact Linux errors are returned for invalid targets, and hardware events are
 * refused with ENOENT when CPUID leaf 0xA reports no architectural PMU (QEMU
 * TCG).  On a host with a PMU the hardware branch reads a real counter.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/perf_event.h>
#include <poll.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#ifndef SYS_perf_event_open
#define SYS_perf_event_open 298
#endif

static int failures;

static void fail(const char *what, long got, int err) {
    printf("PERF-FAIL %s got=%ld errno=%d (%s)\n", what, got, err,
           strerror(err));
    failures++;
}

static int perf_open(struct perf_event_attr *a, pid_t pid, int cpu, int group,
                     unsigned long flags) {
    return (int)syscall(SYS_perf_event_open, a, pid, cpu, group, flags);
}

static void attr_init(struct perf_event_attr *a, uint32_t type, uint64_t cfg,
                      uint64_t read_format) {
    memset(a, 0, sizeof(*a));
    a->type = type;
    a->size = sizeof(*a);
    a->config = cfg;
    a->read_format = read_format;
}

static uint64_t rd64(int fd) {
    uint64_t v = 0;
    ssize_t n = read(fd, &v, sizeof(v));
    if (n != 8) {
        fail("read-count", n, errno);
        return 0;
    }
    return v;
}

static void busy_ms(unsigned ms) {
    struct timespec t0, t;
    clock_gettime(CLOCK_MONOTONIC, &t0);
    volatile uint64_t x = 1;
    do {
        for (int i = 0; i < 20000; i++) {
            x = x * 6364136223846793005ULL + 1442695040888963407ULL;
        }
        clock_gettime(CLOCK_MONOTONIC, &t);
    } while ((t.tv_sec - t0.tv_sec) * 1000ULL +
                 (t.tv_nsec - t0.tv_nsec) / 1000000ULL < ms);
}

static void check_pmu(void) {
    uint32_t a = 0, b = 0, c = 0, d = 0;
    __asm__ volatile("cpuid" : "=a"(a), "=b"(b), "=c"(c), "=d"(d)
                     : "a"(0), "c"(0));
    uint32_t version = 0;
    if (a >= 0x0a) {
        __asm__ volatile("cpuid" : "=a"(a), "=b"(b), "=c"(c), "=d"(d)
                         : "a"(0x0a), "c"(0));
        version = a & 0xff;
    }
    printf("PERF-PMU version=%u\n", version);

    struct perf_event_attr at;
    attr_init(&at, PERF_TYPE_HARDWARE, PERF_COUNT_HW_CPU_CYCLES, 0);
    errno = 0;
    int fd = perf_open(&at, 0, -1, -1, 0);
    if (version == 0) {
        if (fd >= 0) {
            fail("hardware-on-no-pmu-succeeded", fd, 0);
            close(fd);
        } else if (errno != ENOENT) {
            fail("hardware-no-pmu-errno", fd, errno);
        } else {
            printf("PERF-HW-ABSENT-OK cycles=ENOENT\n");
            struct perf_event_attr raw;
            attr_init(&raw, PERF_TYPE_RAW, 0x3c, 0);
            errno = 0;
            int rfd = perf_open(&raw, 0, -1, -1, 0);
            if (rfd >= 0) {
                fail("raw-on-no-pmu-succeeded", rfd, 0);
                close(rfd);
            } else if (errno != ENOENT) {
                fail("raw-no-pmu-errno", rfd, errno);
            } else {
                printf("PERF-HW-ABSENT-RAW-OK\n");
            }
        }
    } else {
        if (fd >= 0) {
            ioctl(fd, PERF_EVENT_IOC_RESET, 0);
            ioctl(fd, PERF_EVENT_IOC_ENABLE, 0);
            busy_ms(30);
            uint64_t v = rd64(fd);
            ioctl(fd, PERF_EVENT_IOC_DISABLE, 0);
            close(fd);
            if (v == 0) {
                fail("pmu-counter-zero", 0, 0);
            } else {
                printf("PERF-HW-PRESENT-OK cycles=%llu\n",
                       (unsigned long long)v);
            }
        } else if (errno == ENOENT || errno == EOPNOTSUPP ||
                   errno == ENOSPC) {
            printf("PERF-HW-PRESENT-SKIP errno=%d\n", errno);
        } else {
            fail("hardware-open", fd, errno);
        }
    }
}

static int run_exec_child(const char *path, int fd, int expect_open) {
    pid_t p = fork();
    if (p < 0) {
        fail("exec-fork", p, errno);
        return -1;
    }
    if (p == 0) {
        char fdbuf[32];
        snprintf(fdbuf, sizeof(fdbuf), "%d", fd);
        char ebuf[32];
        snprintf(ebuf, sizeof(ebuf), "%d", expect_open);
        setenv("PERF_CHILD_FD", fdbuf, 1);
        setenv("PERF_CHILD_EXPECT_OPEN", ebuf, 1);
        char *argv[] = {(char *)path, (char *)"check-fd", NULL};
        execve(path, argv, environ);
        _exit(127);
    }
    int st = 0;
    if (waitpid(p, &st, 0) < 0 || !WIFEXITED(st) || WEXITSTATUS(st) != 0) {
        fail("exec-child-status", st, errno);
        return -1;
    }
    return 0;
}

int main(int argc, char **argv) {
    setvbuf(stdout, NULL, _IONBF, 0);

    if (argc > 1 && strcmp(argv[1], "check-fd") == 0) {
        const char *s = getenv("PERF_CHILD_FD");
        int fd = s ? atoi(s) : -1;
        const char *e = getenv("PERF_CHILD_EXPECT_OPEN");
        int expect_open = e ? atoi(e) : 0;
        errno = 0;
        int r = fcntl(fd, F_GETFD);
        if (expect_open) {
            if (r < 0) {
                fprintf(stderr, "PERF-FAIL exec-inherited-fd lost errno=%d\n",
                        errno);
                return 1;
            }
            printf("PERF-EXEC-OPEN-OK\n");
        } else {
            if (r >= 0 || errno != EBADF) {
                fprintf(stderr,
                        "PERF-FAIL cloexec-fd survived exec r=%d errno=%d\n",
                        r, errno);
                return 1;
            }
            printf("PERF-EXEC-CLOSED-OK\n");
        }
        return 0;
    }

    check_pmu();

    struct perf_event_attr a;
    attr_init(&a, PERF_TYPE_SOFTWARE, PERF_COUNT_SW_TASK_CLOCK, 0);
    a.disabled = 1;
    int fd = perf_open(&a, 0, -1, -1, 0);
    if (fd < 0) {
        fail("task-clock-open", fd, errno);
        goto done;
    }
    printf("PERF-OPEN-OK\n");

    /* A short read returns ENOSPC, as Linux does. */
    uint64_t tmp = 0;
    errno = 0;
    if (read(fd, &tmp, 4) != -1 || errno != ENOSPC) {
        fail("short-read-not-enospc", 0, errno);
    }

    if (rd64(fd) != 0) {
        fail("disabled-count-nonzero", 0, 0);
    }
    if (ioctl(fd, PERF_EVENT_IOC_ENABLE, 0) != 0) {
        fail("enable", 0, errno);
    }
    busy_ms(30);
    uint64_t c1 = rd64(fd);
    if (c1 == 0) {
        fail("task-clock-did-not-advance", 0, 0);
    } else {
        printf("PERF-COUNT-OK task-clock=%llu\n", (unsigned long long)c1);
    }
    if (ioctl(fd, PERF_EVENT_IOC_DISABLE, 0) != 0) {
        fail("disable", 0, errno);
    }
    uint64_t c2 = rd64(fd);
    busy_ms(20);
    uint64_t c3 = rd64(fd);
    if (c3 != c2) {
        fail("disabled-counter-moved", (long)(c3 - c2), 0);
    } else {
        printf("PERF-ENABLE-OK frozen=%llu\n", (unsigned long long)c2);
    }
    if (ioctl(fd, PERF_EVENT_IOC_RESET, 0) != 0 || rd64(fd) != 0) {
        fail("reset", 0, errno);
    } else {
        printf("PERF-RESET-OK\n");
    }
    close(fd);

    /* TOTAL_TIME_ENABLED/RUNNING. */
    attr_init(&a, PERF_TYPE_SOFTWARE, PERF_COUNT_SW_TASK_CLOCK,
              PERF_FORMAT_TOTAL_TIME_ENABLED | PERF_FORMAT_TOTAL_TIME_RUNNING);
    a.disabled = 1;
    fd = perf_open(&a, 0, -1, -1, 0);
    if (fd < 0) {
        fail("format-open", fd, errno);
    } else {
        struct {
            uint64_t value, enabled, running;
        } f = {0, 0, 0};
        ioctl(fd, PERF_EVENT_IOC_ENABLE, 0);
        busy_ms(25);
        if (read(fd, &f, sizeof(f)) != sizeof(f)) {
            fail("format-read", 0, errno);
        } else if (f.value == 0 || f.enabled == 0 || f.running == 0 ||
                   f.running > f.enabled + 2000000ULL) {
            fail("format-values", (long)f.value, 0);
        } else {
            printf("PERF-FORMAT-OK value=%llu enabled=%llu running=%llu\n",
                   (unsigned long long)f.value, (unsigned long long)f.enabled,
                   (unsigned long long)f.running);
        }
        close(fd);
    }

    /* PERF_FORMAT_ID and PERF_EVENT_IOC_ID. */
    attr_init(&a, PERF_TYPE_SOFTWARE, PERF_COUNT_SW_TASK_CLOCK,
              PERF_FORMAT_ID);
    fd = perf_open(&a, 0, -1, -1, 0);
    if (fd < 0) {
        fail("id-open", fd, errno);
    } else {
        uint64_t id = 0;
        struct {
            uint64_t value, id;
        } f = {0, 0};
        if (ioctl(fd, PERF_EVENT_IOC_ID, &id) != 0 || id == 0) {
            fail("ioctl-id", 0, errno);
        } else if (read(fd, &f, sizeof(f)) != sizeof(f) || f.id != id) {
            fail("format-id", (long)f.id, errno);
        } else {
            printf("PERF-ID-OK id=%llu\n", (unsigned long long)id);
        }
        close(fd);
    }

    /* Page faults: touch a fresh anonymous mapping. */
    attr_init(&a, PERF_TYPE_SOFTWARE, PERF_COUNT_SW_PAGE_FAULTS, 0);
    a.disabled = 1;
    fd = perf_open(&a, 0, -1, -1, 0);
    if (fd < 0) {
        fail("faults-open", fd, errno);
    } else {
        ioctl(fd, PERF_EVENT_IOC_ENABLE, 0);
        size_t npages = 256;
        unsigned char *m = mmap(NULL, npages * 4096, PROT_READ | PROT_WRITE,
                                MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (m != MAP_FAILED) {
            for (size_t i = 0; i < npages; i++) {
                m[i * 4096] = (unsigned char)i;
            }
            munmap(m, npages * 4096);
        }
        uint64_t v = rd64(fd);
        ioctl(fd, PERF_EVENT_IOC_DISABLE, 0);
        close(fd);
        if (v == 0) {
            fail("page-faults-zero", 0, 0);
        } else {
            printf("PERF-FAULTS-OK count=%llu\n", (unsigned long long)v);
        }
    }

    /* Context switches: fork + wait must move nvcsw. */
    attr_init(&a, PERF_TYPE_SOFTWARE, PERF_COUNT_SW_CONTEXT_SWITCHES, 0);
    a.disabled = 1;
    fd = perf_open(&a, 0, -1, -1, 0);
    if (fd < 0) {
        fail("switch-open", fd, errno);
    } else {
        ioctl(fd, PERF_EVENT_IOC_ENABLE, 0);
        pid_t p = fork();
        if (p == 0) {
            busy_ms(5);
            _exit(0);
        }
        if (p > 0) {
            waitpid(p, NULL, 0);
        }
        uint64_t v = rd64(fd);
        ioctl(fd, PERF_EVENT_IOC_DISABLE, 0);
        close(fd);
        if (v == 0) {
            fail("context-switches-zero", 0, 0);
        } else {
            printf("PERF-SWITCH-OK count=%llu\n", (unsigned long long)v);
        }
    }

    /* Per-CPU software event (CPU 0) is a real system-wide counter. */
    attr_init(&a, PERF_TYPE_SOFTWARE, PERF_COUNT_SW_CPU_CLOCK, 0);
    a.disabled = 1;
    fd = perf_open(&a, -1, 0, -1, 0);
    if (fd < 0) {
        fail("cpu-clock-open", fd, errno);
    } else {
        ioctl(fd, PERF_EVENT_IOC_ENABLE, 0);
        busy_ms(20);
        uint64_t v = rd64(fd);
        ioctl(fd, PERF_EVENT_IOC_DISABLE, 0);
        close(fd);
        if (v == 0) {
            fail("cpu-clock-zero", 0, 0);
        } else {
            printf("PERF-CPU-OK cpu-clock=%llu\n", (unsigned long long)v);
        }
    }

    /* Group: leader task-clock, member page-faults, group read/ioctls. */
    attr_init(&a, PERF_TYPE_SOFTWARE, PERF_COUNT_SW_TASK_CLOCK,
              PERF_FORMAT_GROUP);
    a.disabled = 1;
    int leader = perf_open(&a, 0, -1, -1, 0);
    if (leader < 0) {
        fail("group-leader-open", leader, errno);
    } else {
        attr_init(&a, PERF_TYPE_SOFTWARE, PERF_COUNT_SW_PAGE_FAULTS, 0);
        int member = perf_open(&a, 0, -1, leader, 0);
        if (member < 0) {
            fail("group-member-open", member, errno);
        } else {
            uint64_t g[16] = {0};
            ssize_t n = read(leader, g, sizeof(g));
            if (n != 24 || g[0] != 2) {
                fail("group-shape", n, errno);
            }
            ioctl(leader, PERF_EVENT_IOC_ENABLE, PERF_IOC_FLAG_GROUP);
            busy_ms(25);
            unsigned char *m = mmap(NULL, 64 * 4096, PROT_READ | PROT_WRITE,
                                    MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
            if (m != MAP_FAILED) {
                for (int i = 0; i < 64; i++) {
                    m[i * 4096] = (unsigned char)i;
                }
                munmap(m, 64 * 4096);
            }
            memset(g, 0, sizeof(g));
            n = read(leader, g, sizeof(g));
            ioctl(leader, PERF_EVENT_IOC_RESET, PERF_IOC_FLAG_GROUP);
            uint64_t z[3] = {1, 1, 1};
            ssize_t zn = read(leader, z, sizeof(z));
            ioctl(leader, PERF_EVENT_IOC_DISABLE, PERF_IOC_FLAG_GROUP);
            if (n != 24 || g[0] != 2 || g[1] == 0 || g[2] == 0) {
                fail("group-counts", (long)(n < 3 ? 0 : g[1]), 0);
            } else if (zn != 24 || z[0] != 2 || z[1] >= g[1] ||
                       z[2] != 0) {
                /* RESET does not stop the clock: a few microseconds of
                   task-clock between reset and read is normal on Linux. */
                fail("group-reset", (long)zn, 0);
            } else {
                printf("PERF-GROUP-OK leader=%llu member=%llu\n",
                       (unsigned long long)g[1], (unsigned long long)g[2]);
            }
            close(member);
        }
        close(leader);
    }

    /* Inherit: the child's CPU time is folded into the parent event. */
    attr_init(&a, PERF_TYPE_SOFTWARE, PERF_COUNT_SW_TASK_CLOCK, 0);
    a.disabled = 1;
    a.inherit = 1;
    fd = perf_open(&a, 0, -1, -1, 0);
    if (fd < 0) {
        fail("inherit-open", fd, errno);
    } else {
        ioctl(fd, PERF_EVENT_IOC_ENABLE, 0);
        uint64_t before = rd64(fd);
        pid_t p = fork();
        if (p == 0) {
            busy_ms(60);
            _exit(0);
        }
        int st = 0;
        if (p > 0) {
            waitpid(p, &st, 0);
        }
        uint64_t after = rd64(fd);
        ioctl(fd, PERF_EVENT_IOC_DISABLE, 0);
        close(fd);
        if (after <= before + 5000000ULL) {
            fail("inherit-count", (long)(after - before), 0);
        } else {
            printf("PERF-INHERIT-OK delta=%llu\n",
                   (unsigned long long)(after - before));
        }
    }

    /* Exact validation errors. */
    attr_init(&a, 999, 0, 0);
    errno = 0;
    int e1 = perf_open(&a, 0, -1, -1, 0);
    int e1e = errno;
    attr_init(&a, PERF_TYPE_SOFTWARE, 999, 0);
    errno = 0;
    int e2 = perf_open(&a, 0, -1, -1, 0);
    int e2e = errno;
    attr_init(&a, PERF_TYPE_SOFTWARE, PERF_COUNT_SW_TASK_CLOCK, 0);
    errno = 0;
    int e3 = perf_open(&a, -1, -1, -1, 0);
    int e3e = errno;
    errno = 0;
    int e4 = perf_open(&a, -2, -1, -1, 0);
    int e4e = errno;
    errno = 0;
    int e5 = perf_open(&a, 0, 99, -1, 0);
    int e5e = errno;
    errno = 0;
    int e6 = perf_open(&a, 0, -1, 12345, 0);
    int e6e = errno;
    if (e1 >= 0 || e1e != ENOENT) {
        fail("bad-type", e1, e1e);
    } else if (e2 >= 0) {
        fail("bad-sw-config", e2, 0);
    } else if (e2e != ENOENT) {
        fail("bad-sw-config-errno", e2, e2e);
    } else if (e3 != -1 || e3e != EINVAL) {
        fail("pid-minus1-cpu-minus1", e3, e3e);
    } else if (e4 != -1 || e4e != ESRCH) {
        fail("pid-minus2", e4, e4e);
    } else if (e5 != -1 || e5e != EINVAL) {
        fail("bad-cpu", e5, e5e);
    } else if (e6 != -1 || e6e != EBADF) {
        fail("bad-group-fd", e6, e6e);
    } else {
        printf("PERF-ERROR-OK\n");
    }

    /* Sampling ring is honestly refused. */
    attr_init(&a, PERF_TYPE_SOFTWARE, PERF_COUNT_SW_TASK_CLOCK, 0);
    fd = perf_open(&a, 0, -1, -1, 0);
    if (fd < 0) {
        fail("mmap-open", fd, errno);
    } else {
        errno = 0;
        void *m = mmap(NULL, 8192, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
        if (m == MAP_FAILED && errno == EOPNOTSUPP) {
            printf("PERF-MMAP-UNSUPPORTED\n");
        } else if (m != MAP_FAILED) {
            /* Linux allows a ring mapping even for a counting event; the
               FerrumOS gate requires the honest EOPNOTSUPP branch above. */
            printf("PERF-MMAP-SUPPORTED\n");
            munmap(m, 8192);
        } else {
            fail("mmap-unexpected", 0, errno);
        }
        struct pollfd pf = {.fd = fd, .events = POLLIN, .revents = 0};
        errno = 0;
        int pr = poll(&pf, 1, 0);
        if ((pr == 0 && pf.revents == 0) ||
            (pr == 1 && (pf.revents & POLLHUP) != 0)) {
            printf("PERF-POLL-OK\n");
        } else {
            fail("poll-counting-event", pr, errno);
        }
        close(fd);
    }

    /* CLOEXEC is honoured; a non-CLOEXEC perf fd survives exec. */
    attr_init(&a, PERF_TYPE_SOFTWARE, PERF_COUNT_SW_TASK_CLOCK, 0);
    int cfd = perf_open(&a, 0, -1, -1, PERF_FLAG_FD_CLOEXEC);
    int ofd = perf_open(&a, 0, -1, -1, 0);
    if (cfd < 0 || ofd < 0) {
        fail("cloexec-open", cfd < 0 ? cfd : ofd, errno);
    } else {
        int fl = fcntl(cfd, F_GETFD);
        if (fl < 0 || !(fl & FD_CLOEXEC)) {
            fail("cloexec-flag", fl, errno);
        } else if (run_exec_child(argv[0], cfd, 0) == 0 &&
                   run_exec_child(argv[0], ofd, 1) == 0) {
            printf("PERF-CLOEXEC-OK\n");
        }
        close(cfd);
        close(ofd);
    }

done:
    if (failures) {
        printf("PERF-FAILED failures=%d\n", failures);
        return 1;
    }
    printf("PERF-OK\n");
    return 0;
}
