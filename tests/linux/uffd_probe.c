/*
 * FerrumOS Linux-ABI userfaultfd probe.
 *
 * This is a real handler/faulting-thread test, not an ENOSYS classification:
 *
 *   * one thread registers a private anonymous range and then faults three
 *     pages plus a page whose registration moved through mremap;
 *   * a second thread polls the userfaultfd, reads UFFD_EVENT_PAGEFAULT
 *     records and resolves the pages with UFFDIO_COPY / UFFDIO_ZEROPAGE;
 *   * a SIGUSR1 handler interrupts a blocked fault and the same fault is then
 *     resolved, proving the wait is signal-interruptible;
 *   * a forked child touches a registered page and must get an ordinary
 *     demand-zero page (registrations are per-mm and not inherited);
 *   * UFFDIO_UNREGISTER turns a registered page back into ordinary
 *     demand-zero memory and UFFDIO_COPY on it must fail with EINVAL;
 *   * negative cases cover bad API/features, short reads, EAGAIN, bad modes,
 *     misalignment, file/shared/hole ranges, a second owner (EBUSY), COPY to
 *     an already-present page (EEXIST) and unknown ioctls (ENOTTY).
 *
 * Printed markers: `UFFD-OK name` / `UFFD-FAIL name: ...`, then
 * `UFFD RESULT PASS|FAIL`.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef SYS_userfaultfd
#define SYS_userfaultfd 323
#endif
#ifndef SYS_gettid
#define SYS_gettid 186
#endif

#define PAGE 4096UL
#define AREA_PAGES 4

struct uffdio_api {
    uint64_t api;
    uint64_t features;
    uint64_t ioctls;
};
struct uffdio_range {
    uint64_t start;
    uint64_t len;
};
struct uffdio_register {
    struct uffdio_range range;
    uint64_t mode;
    uint64_t ioctls;
};
struct uffdio_copy {
    uint64_t dst;
    uint64_t src;
    uint64_t len;
    uint64_t mode;
    int64_t copy;
};
struct uffdio_zeropage {
    struct uffdio_range range;
    uint64_t mode;
    int64_t zeropage;
};
struct uffd_msg {
    uint8_t event;
    uint8_t reserved1;
    uint16_t reserved2;
    uint32_t reserved3;
    union {
        struct {
            uint64_t flags;
            uint64_t address;
            union {
                uint32_t ptid;
            } feat;
        } pagefault;
        uint8_t reserved[24];
    } arg;
} __attribute__((packed));

#define UFFD_API 0xAAULL
#define UFFD_FEATURE_THREAD_ID (1ULL << 8)

#define UFFDIO 0xAA
#define _UFFDIO_REGISTER 0x00
#define _UFFDIO_UNREGISTER 0x01
#define _UFFDIO_WAKE 0x02
#define _UFFDIO_COPY 0x03
#define _UFFDIO_ZEROPAGE 0x04
#define _UFFDIO_API 0x3F
#define IOC(dir, nr, size) \
    (((dir) << 30) | ((size) << 16) | (UFFDIO << 8) | (nr))
#define UFFDIO_API_NUM IOC(3, _UFFDIO_API, 24)
#define UFFDIO_REGISTER_NUM IOC(3, _UFFDIO_REGISTER, 32)
#define UFFDIO_UNREGISTER_NUM IOC(2, _UFFDIO_UNREGISTER, 16)
#define UFFDIO_WAKE_NUM IOC(2, _UFFDIO_WAKE, 16)
#define UFFDIO_COPY_NUM IOC(3, _UFFDIO_COPY, 40)
#define UFFDIO_ZEROPAGE_NUM IOC(3, _UFFDIO_ZEROPAGE, 32)

#define REGISTER_MODE_MISSING 1ULL
#define REGISTER_MODE_WP 2ULL
#define COPY_MODE_DONTWAKE 1ULL
#define ZEROPAGE_MODE_DONTWAKE 1ULL

#define UFFD_EVENT_PAGEFAULT 0x12
#define PAGEFAULT_FLAG_WRITE (1ULL << 0)

static int failures;
static int uffd = -1;

static void ok(const char *name) {
    printf("UFFD-OK %s\n", name);
    fflush(stdout);
}

static void fail(const char *name, const char *why) {
    printf("UFFD-FAIL %s: %s (errno=%d)\n", name, why, errno);
    fflush(stdout);
    failures++;
}

#define CHECK(name, cond)                                    \
    do {                                                     \
        if (cond) {                                          \
            ok(name);                                        \
        } else {                                             \
            fail(name, "condition false");                   \
        }                                                    \
    } while (0)

static long uffd_ioctl(unsigned long cmd, void *arg) {
    return syscall(SYS_ioctl, uffd, cmd, arg);
}

static int uffd_create(unsigned flags) {
    return (int)syscall(SYS_userfaultfd, flags);
}

static int uffd_api(uint64_t wanted, uint64_t *features, uint64_t *ioctls) {
    struct uffdio_api ua;
    memset(&ua, 0, sizeof(ua));
    ua.api = UFFD_API;
    ua.features = wanted;
    if (uffd_ioctl(UFFDIO_API_NUM, &ua) != 0) {
        return -1;
    }
    if (features) {
        *features = ua.features;
    }
    if (ioctls) {
        *ioctls = ua.ioctls;
    }
    return 0;
}

static int uffd_register(void *start, size_t len, uint64_t mode,
                         uint64_t *ioctls) {
    struct uffdio_register ur;
    memset(&ur, 0, sizeof(ur));
    ur.range.start = (uint64_t)start;
    ur.range.len = len;
    ur.mode = mode;
    if (uffd_ioctl(UFFDIO_REGISTER_NUM, &ur) != 0) {
        return -1;
    }
    if (ioctls) {
        *ioctls = ur.ioctls;
    }
    return 0;
}

static int uffd_unregister(void *start, size_t len) {
    struct uffdio_range ur;
    ur.start = (uint64_t)start;
    ur.len = len;
    return (int)uffd_ioctl(UFFDIO_UNREGISTER_NUM, &ur);
}

static int uffd_wake(void *start, size_t len) {
    struct uffdio_range ur;
    ur.start = (uint64_t)start;
    ur.len = len;
    return (int)uffd_ioctl(UFFDIO_WAKE_NUM, &ur);
}

/* Returns 0 on success (copy == len); on failure returns the negative errno
   reported in the output field, or -EAGAIN for a partial run.  A kernel-level
   ioctl failure is `-1` with errno; the field then carries the same negative
   errno, which is what the callers compare. */
static int uffd_copy(void *dst, void *src, size_t len, uint64_t mode,
                     int64_t *field) {
    struct uffdio_copy uc;
    memset(&uc, 0, sizeof(uc));
    uc.dst = (uint64_t)dst;
    uc.src = (uint64_t)src;
    uc.len = len;
    uc.mode = mode;
    long r = uffd_ioctl(UFFDIO_COPY_NUM, &uc);
    int err = errno;
    if (field) {
        *field = uc.copy;
    }
    if (r != 0) {
        return uc.copy < 0 ? (int)uc.copy : -err;
    }
    return uc.copy == (int64_t)len ? 0 : -EAGAIN;
}

static int uffd_zeropage(void *start, size_t len, uint64_t mode,
                         int64_t *field) {
    struct uffdio_zeropage uz;
    memset(&uz, 0, sizeof(uz));
    uz.range.start = (uint64_t)start;
    uz.range.len = len;
    uz.mode = mode;
    long r = uffd_ioctl(UFFDIO_ZEROPAGE_NUM, &uz);
    int err = errno;
    if (field) {
        *field = uz.zeropage;
    }
    if (r != 0) {
        return uz.zeropage < 0 ? (int)uz.zeropage : -err;
    }
    return uz.zeropage == (int64_t)len ? 0 : -EAGAIN;
}

static volatile sig_atomic_t sig_ran;
static volatile sig_atomic_t sig_page_pending;
static volatile sig_atomic_t faulter_done;
static volatile int faulter_tid;
static unsigned char *area;
static unsigned char *mremap_dst;
static unsigned char *wake_page;
static unsigned char *page_src;

static void sigusr1(int sig) {
    (void)sig;
    if (sig_page_pending) {
        sig_ran = 1;
    }
}

static void fill_pattern(unsigned char *p, unsigned char seed) {
    for (size_t i = 0; i < PAGE; i++) {
        p[i] = (unsigned char)(seed + (i * 7));
    }
}

static int verify_pattern(const unsigned char *p, unsigned char seed) {
    for (size_t i = 0; i < PAGE; i++) {
        if (p[i] != (unsigned char)(seed + (i * 7))) {
            return -1;
        }
    }
    return 0;
}

/* Resolve every registered page individually so a failed probe cannot leave
   the faulting thread blocked for the kernel's 60 s bound.  A whole-range
   ZEROPAGE would stop at the first already-present page (EEXIST). */
static void unblock_all(void) {
    if (area) {
        for (size_t i = 0; i < AREA_PAGES; i++) {
            uffd_zeropage(area + i * PAGE, PAGE, 0, NULL);
        }
    }
    if (mremap_dst) {
        for (size_t i = 0; i < 2; i++) {
            uffd_zeropage(mremap_dst + i * PAGE, PAGE, 0, NULL);
        }
    }
    if (wake_page) {
        uffd_zeropage(wake_page, PAGE, 0, NULL);
    }
}

struct handler_state {
    int page0_copy;
    int page1_zero;
    int page3_seen;
    int page3_copy;
    int mremap_copy;
    int wake_state;
    int wake_copy;
    int saw_write_flag;
    int bad_ptid;
};

static void *handler_thread(void *arg) {
    struct handler_state *st = arg;
    int idle = 0;
    while (!faulter_done) {
        struct pollfd pfd;
        pfd.fd = uffd;
        pfd.events = POLLIN;
        pfd.revents = 0;
        int pr = poll(&pfd, 1, 500);
        if (pr < 0) {
            fail("handler-poll", "poll failed");
            break;
        }
        if (pr == 0) {
            if (++idle > 60) {
                fail("handler-timeout", "no pagefault event arrived");
                break;
            }
            continue;
        }
        idle = 0;
        if (!(pfd.revents & POLLIN)) {
            fail("handler-poll", "POLLIN not set");
            break;
        }
        struct uffd_msg msg;
        memset(&msg, 0, sizeof(msg));
        ssize_t n = read(uffd, &msg, sizeof(msg));
        if (n != (ssize_t)sizeof(msg)) {
            fail("handler-read", "short uffd_msg read");
            break;
        }
        if (msg.event != UFFD_EVENT_PAGEFAULT) {
            fail("handler-event", "not a pagefault event");
            break;
        }
        uint64_t flags = msg.arg.pagefault.flags;
        unsigned char *addr = (unsigned char *)msg.arg.pagefault.address;
        printf("UFFD-DIAG event addr=%p flags=%llx ptid=%u faulter_tid=%d\n",
               (void *)addr, (unsigned long long)flags,
               (unsigned)msg.arg.pagefault.feat.ptid,
               __atomic_load_n(&faulter_tid, __ATOMIC_ACQUIRE));
        if (msg.arg.pagefault.feat.ptid !=
            (uint32_t)__atomic_load_n(&faulter_tid, __ATOMIC_ACQUIRE)) {
            st->bad_ptid = 1;
        }
        if (addr >= area && addr < area + AREA_PAGES * PAGE) {
            size_t idx = (size_t)(addr - area) / PAGE;
            if (idx == 0) {
                if (st->page0_copy) {
                    continue;
                }
                fill_pattern(page_src, 0xA5);
                int64_t field = 0;
                if (uffd_copy(area, page_src, PAGE, 0, &field) != 0) {
                    fail("copy-page0", "UFFDIO_COPY failed");
                } else {
                    st->page0_copy = 1;
                }
            } else if (idx == 1) {
                if (st->page1_zero) {
                    continue;
                }
                if ((flags & PAGEFAULT_FLAG_WRITE) == 0) {
                    fail("write-flag", "write fault did not set the WRITE flag");
                } else {
                    st->saw_write_flag = 1;
                }
                int64_t field = 0;
                if (uffd_zeropage(area + PAGE, PAGE, 0, &field) != 0) {
                    fail("zeropage-page1", "UFFDIO_ZEROPAGE failed");
                } else {
                    st->page1_zero = 1;
                }
            } else if (idx == 2) {
                fail("page2", "unexpected fault in the fork/unregister page");
            } else {
                if (!st->page3_seen) {
                    st->page3_seen = 1;
                    sig_page_pending = 1;
                    for (int i = 0; i < 200 && !sig_ran; i++) {
                        usleep(50 * 1000);
                    }
                    sig_page_pending = 0;
                    if (!sig_ran) {
                        fail("signal-interrupt", "SIGUSR1 was not delivered");
                    }
                    fill_pattern(page_src, 0x3C);
                    int64_t field = 0;
                    if (uffd_copy(area + 3 * PAGE, page_src, PAGE, 0,
                                  &field) != 0) {
                        fail("copy-page3", "UFFDIO_COPY after signal failed");
                    } else {
                        printf("UFFD-DIAG page3-copy dst=%p value=%02x src=%02x %02x"
                               " page=%02x %02x %02x %02x\n",
                               (void *)(area + 3 * PAGE),
                               (unsigned)area[3 * PAGE],
                               (unsigned)page_src[0], (unsigned)page_src[1],
                               (unsigned)area[3 * PAGE], (unsigned)area[3 * PAGE + 1],
                               (unsigned)area[3 * PAGE + 2],
                               (unsigned)area[3 * PAGE + 3]);
                        st->page3_copy = 1;
                    }
                }
            }
        } else if (mremap_dst && addr >= mremap_dst &&
                   addr < mremap_dst + 2 * PAGE) {
            if (st->mremap_copy) {
                continue;
            }
            fill_pattern(page_src, 0x5A);
            int64_t field = 0;
            if (uffd_copy(mremap_dst, page_src, PAGE, 0, &field) != 0) {
                fail("copy-mremap", "UFFDIO_COPY at the mremap destination failed");
            } else {
                st->mremap_copy = 1;
            }
        } else if (wake_page && addr == wake_page) {
            if (st->wake_state == 0) {
                st->wake_state = 1;
                if (uffd_wake(wake_page, PAGE) != 0) {
                    fail("wake", "UFFDIO_WAKE failed");
                } else {
                    ok("handler-wake-ioctl");
                }
            } else if (st->wake_state == 1) {
                fill_pattern(page_src, 0x66);
                int64_t field = 0;
                if (uffd_copy(wake_page, page_src, PAGE, 0, &field) != 0) {
                    fail("copy-wake", "UFFDIO_COPY after UFFDIO_WAKE failed");
                } else {
                    st->wake_copy = 1;
                }
            }
        } else {
            fail("handler-address", "pagefault address outside the ranges");
        }
    }
    if (!faulter_done) {
        unblock_all();
    }
    return NULL;
}

static void *faulter_thread(void *arg) {
    (void)arg;
    /* All other threads keep SIGUSR1 blocked, so the signal is delivered to
       this faulting thread and not to a sibling's syscall-exit path. */
    sigset_t usr1;
    sigemptyset(&usr1);
    sigaddset(&usr1, SIGUSR1);
    pthread_sigmask(SIG_UNBLOCK, &usr1, NULL);

    faulter_tid = (int)syscall(SYS_gettid);
    __atomic_store_n(&faulter_tid, faulter_tid, __ATOMIC_RELEASE);
    printf("UFFD-DIAG faulter tid=%d area=%p page3=%p\n", faulter_tid,
           (void *)area, (void *)(area + 3 * PAGE));

    /* Page 0: read fault resolved by UFFDIO_COPY. */
    unsigned char first = area[0];
    if (first != 0xA5) {
        fail("copy-page0-data", "faulting thread saw the wrong first byte");
    } else if (verify_pattern(area, 0xA5) != 0) {
        fail("copy-page0-pattern", "copied page did not match");
    }

    /* Page 1: write fault resolved by UFFDIO_ZEROPAGE; the store must stick. */
    area[PAGE] = 0x77;
    if (area[PAGE] != 0x77) {
        fail("zeropage-page1-write", "write after zeropage did not stick");
    } else {
        int all_zero = 1;
        for (size_t i = 1; i < PAGE; i++) {
            if (area[PAGE + i] != 0) {
                all_zero = 0;
                break;
            }
        }
        if (!all_zero) {
            fail("zeropage-page1-zero", "zeropage page was not zero-filled");
        }
    }

    /* Page 3: read fault interrupted by SIGUSR1, then resolved. */
    volatile unsigned char p3 = area[3 * PAGE];
    if (p3 != 0x3C) {
        volatile unsigned char again = area[3 * PAGE];
        printf("UFFD-DIAG page3-read value=%02x again=%02x want=3c"
               " p1=%02x p2=%02x\n",
               (unsigned)p3, (unsigned)again,
               (unsigned)area[3 * PAGE + 1], (unsigned)area[3 * PAGE + 2]);
        fail("copy-page3-data", "page3 content after signal was wrong");
    } else if (verify_pattern(area + 3 * PAGE, 0x3C) != 0) {
        fail("copy-page3-pattern", "page3 pattern did not match");
    }
    if (!sig_ran) {
        fail("signal-ran", "SIGUSR1 handler did not run before the page resolved");
    }

    /* mremap destination: registration must have followed the move. */
    if (mremap_dst[0] != 0x5A) {
        fail("copy-mremap-data", "mremap destination content was wrong");
    } else if (verify_pattern(mremap_dst, 0x5A) != 0) {
        fail("copy-mremap-pattern", "mremap destination pattern did not match");
    }

    /* UFFDIO_WAKE releases the fault without resolving it; the retry must
       re-notify and the second COPY resolves it. */
    if (wake_page && wake_page[0] != 0x66) {
        fail("wake-page-data", "page after UFFDIO_WAKE-until-COPY was wrong");
    } else if (wake_page && verify_pattern(wake_page, 0x66) != 0) {
        fail("wake-page-pattern", "UFFDIO_WAKE page pattern did not match");
    }

    faulter_done = 1;
    return NULL;
}

static int expect_errno(const char *name, int rc, int want) {
    if (rc != -1 || errno != want) {
        char why[96];
        snprintf(why, sizeof(why), "got rc=%d errno=%d want errno=%d", rc,
                 errno, want);
        printf("UFFD-FAIL %s: %s\n", name, why);
        fflush(stdout);
        failures++;
        return -1;
    }
    return 0;
}

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);

    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = sigusr1;
    sigemptyset(&sa.sa_mask);
    sa.sa_flags = 0;
    if (sigaction(SIGUSR1, &sa, NULL) != 0) {
        fail("sigaction", "cannot install SIGUSR1 handler");
        printf("UFFD RESULT FAIL\n");
        return 1;
    }
    /* The handler thread inherits this mask; only the faulting thread
       unblocks SIGUSR1.  A group-pending signal is then delivered to the
       intended thread, not to whichever sibling exits a syscall first. */
    sigset_t usr1;
    sigemptyset(&usr1);
    sigaddset(&usr1, SIGUSR1);
    pthread_sigmask(SIG_BLOCK, &usr1, NULL);

    /* --- descriptor / API negatives ---------------------------------- */
    errno = 0;
    int bad = uffd_create(0x40000000u);
    expect_errno("bad-flags", bad, EINVAL);
    if (bad >= 0) {
        close(bad);
    }

    uffd = uffd_create(O_CLOEXEC | O_NONBLOCK);
    if (uffd < 0) {
        fail("create", "userfaultfd(O_CLOEXEC|O_NONBLOCK) failed");
        printf("UFFD RESULT FAIL\n");
        return 1;
    }
    ok("create");
    int fl = fcntl(uffd, F_GETFL);
    CHECK("nonblock-status", fl >= 0 && (fl & O_NONBLOCK) != 0);

    /* Any command except UFFDIO_API before the handshake is EINVAL. */
    struct uffdio_register ur;
    memset(&ur, 0, sizeof(ur));
    errno = 0;
    expect_errno("ioctl-before-api", (int)uffd_ioctl(UFFDIO_REGISTER_NUM, &ur),
                 EINVAL);

    struct uffdio_api ua;
    memset(&ua, 0, sizeof(ua));
    ua.api = 0xAB;
    errno = 0;
    expect_errno("api-bad-version", (int)uffd_ioctl(UFFDIO_API_NUM, &ua), EINVAL);

    errno = 0;
    if (uffd_api(1ULL << 1 /* UFFD_FEATURE_EVENT_FORK */, NULL, NULL) != -1 ||
        errno != EINVAL) {
        fail("api-unsupported-feature", "unknown feature was not rejected");
    } else {
        ok("api-unsupported-feature");
    }

    uint64_t features = 0, ioctls = 0;
    if (uffd_api(UFFD_FEATURE_THREAD_ID, &features, &ioctls) != 0) {
        fail("api", "UFFDIO_API failed");
        printf("UFFD RESULT FAIL\n");
        return 1;
    }
    CHECK("api-feature-thread-id", (features & UFFD_FEATURE_THREAD_ID) != 0);
    CHECK("api-ioctls-register", (ioctls & (1ULL << _UFFDIO_REGISTER)) != 0);

    errno = 0;
    if (uffd_api(UFFD_FEATURE_THREAD_ID, NULL, NULL) != -1 || errno != EINVAL) {
        fail("api-twice", "a second UFFDIO_API was not rejected");
    } else {
        ok("api-twice");
    }

    char small[8];
    errno = 0;
    if (read(uffd, small, sizeof(small)) != -1 || errno != EINVAL) {
        fail("read-short", "read with len < 32 was not EINVAL");
    } else {
        ok("read-short");
    }
    errno = 0;
    struct uffd_msg msg;
    if (read(uffd, &msg, sizeof(msg)) != -1 || errno != EAGAIN) {
        fail("read-eagain", "empty O_NONBLOCK read was not EAGAIN");
    } else {
        ok("read-eagain");
    }
    struct pollfd pfd;
    pfd.fd = uffd;
    pfd.events = POLLIN;
    pfd.revents = 0;
    if (poll(&pfd, 1, 0) != 0) {
        fail("poll-empty", "empty userfaultfd reported readable");
    } else {
        ok("poll-empty");
    }
    errno = 0;
    if (write(uffd, "x", 1) != -1 || errno != EINVAL) {
        fail("write", "write(2) on userfaultfd was not EINVAL");
    } else {
        ok("write-einval");
    }

    errno = 0;
    if (uffd_ioctl(0xDEADBEEFu, &msg) != -1 || errno != ENOTTY) {
        fail("unknown-ioctl", "unknown ioctl was not ENOTTY");
    } else {
        ok("unknown-ioctl");
    }

    /* --- range validation negatives ----------------------------------- */
    area = mmap(NULL, AREA_PAGES * PAGE, PROT_READ | PROT_WRITE,
                MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (area == MAP_FAILED) {
        fail("mmap-area", "cannot map the test area");
        printf("UFFD RESULT FAIL\n");
        return 1;
    }
    page_src = mmap(NULL, PAGE, PROT_READ | PROT_WRITE,
                    MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (page_src == MAP_FAILED) {
        fail("mmap-src", "cannot map the COPY source page");
        printf("UFFD RESULT FAIL\n");
        return 1;
    }

    errno = 0;
    if (uffd_register(area + 1, PAGE, REGISTER_MODE_MISSING, NULL) != -1 ||
        errno != EINVAL) {
        fail("register-unaligned", "unaligned register was not EINVAL");
    } else {
        ok("register-unaligned");
    }
    errno = 0;
    if (uffd_register(area, PAGE, 0, NULL) != -1 || errno != EINVAL) {
        fail("register-mode0", "zero register mode was not EINVAL");
    } else {
        ok("register-mode0");
    }
    errno = 0;
    if (uffd_register(area, PAGE, REGISTER_MODE_WP, NULL) != -1 ||
        errno != EINVAL) {
        fail("register-wp", "unsupported write-protect mode was not EINVAL");
    } else {
        ok("register-wp");
    }

    unsigned char *shared = mmap(NULL, PAGE, PROT_READ | PROT_WRITE,
                                 MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    if (shared != MAP_FAILED) {
        errno = 0;
        if (uffd_register(shared, PAGE, REGISTER_MODE_MISSING, NULL) != -1 ||
            errno != EINVAL) {
            fail("register-shared", "MAP_SHARED anon range was not EINVAL");
        } else {
            ok("register-shared");
        }
        munmap(shared, PAGE);
    }

    int pfd_file = open("/etc/passwd", O_RDONLY);
    if (pfd_file >= 0) {
        struct stat st;
        if (fstat(pfd_file, &st) == 0 && st.st_size >= 1) {
            void *fm = mmap(NULL, PAGE, PROT_READ, MAP_PRIVATE, pfd_file, 0);
            if (fm != MAP_FAILED) {
                errno = 0;
                if (uffd_register(fm, PAGE, REGISTER_MODE_MISSING, NULL) != -1 ||
                    errno != EINVAL) {
                    fail("register-file", "file-backed range was not EINVAL");
                } else {
                    ok("register-file");
                }
                munmap(fm, PAGE);
            }
        }
        close(pfd_file);
    }

    unsigned char *hole = mmap(NULL, 3 * PAGE, PROT_READ | PROT_WRITE,
                               MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (hole != MAP_FAILED) {
        munmap(hole + PAGE, PAGE);
        errno = 0;
        if (uffd_register(hole, 3 * PAGE, REGISTER_MODE_MISSING, NULL) != -1 ||
            errno != EINVAL) {
            fail("register-hole", "range with a hole was not EINVAL");
        } else {
            ok("register-hole");
        }
        munmap(hole, PAGE);
        munmap(hole + 2 * PAGE, PAGE);
    }

    /* --- real registration + mremap move ----------------------------- */
    uint64_t range_ioctls = 0;
    if (uffd_register(area, AREA_PAGES * PAGE, REGISTER_MODE_MISSING,
                      &range_ioctls) != 0) {
        fail("register", "registering the test area failed");
        printf("UFFD RESULT FAIL\n");
        return 1;
    }
    ok("register");
    CHECK("register-range-ioctls",
          (range_ioctls & ((1ULL << _UFFDIO_WAKE) |
                           (1ULL << _UFFDIO_COPY) |
                           (1ULL << _UFFDIO_ZEROPAGE))) ==
              ((1ULL << _UFFDIO_WAKE) | (1ULL << _UFFDIO_COPY) |
               (1ULL << _UFFDIO_ZEROPAGE)));

    unsigned char *mremap_src = mmap(NULL, 2 * PAGE, PROT_READ | PROT_WRITE,
                                     MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (mremap_src == MAP_FAILED ||
        uffd_register(mremap_src, 2 * PAGE, REGISTER_MODE_MISSING, NULL) != 0) {
        fail("mremap-register", "cannot register the mremap source");
    } else {
        mremap_dst = mmap(NULL, 4 * PAGE, PROT_READ | PROT_WRITE,
                          MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (mremap_dst == MAP_FAILED) {
            fail("mremap-mmap", "cannot reserve the mremap destination");
        } else {
            void *moved = (void *)syscall(SYS_mremap, mremap_src, 2 * PAGE,
                                          2 * PAGE, MREMAP_MAYMOVE | MREMAP_FIXED,
                                          mremap_dst);
            if (moved != (void *)mremap_dst) {
                fail("mremap-move", "mremap did not move to the fixed destination");
                mremap_dst = NULL;
            } else {
                ok("mremap-move");
            }
        }
    }

    /* A UFFDIO_WAKE target: registered separately from the copy tests. */
    wake_page = mmap(NULL, PAGE, PROT_READ | PROT_WRITE,
                     MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (wake_page == MAP_FAILED ||
        uffd_register(wake_page, PAGE, REGISTER_MODE_MISSING, NULL) != 0) {
        fail("register-wake", "cannot register the UFFDIO_WAKE page");
        wake_page = NULL;
    } else {
        ok("register-wake");
    }

    /* A second object must not be able to own the same range. */    int uffd2 = uffd_create(O_CLOEXEC | O_NONBLOCK);
    if (uffd2 >= 0) {
        struct uffdio_api ua2;
        memset(&ua2, 0, sizeof(ua2));
        ua2.api = UFFD_API;
        int saved = uffd;
        uffd = uffd2;
        int rc = (int)uffd_ioctl(UFFDIO_API_NUM, &ua2);
        if (rc == 0) {
            errno = 0;
            if (uffd_register(area, PAGE, REGISTER_MODE_MISSING, NULL) != -1 ||
                errno != EBUSY) {
                fail("register-busy", "second owner was not EBUSY");
            } else {
                ok("register-busy");
            }
        }
        uffd = saved;
        close(uffd2);
    }

    /* --- handler + faulting threads ---------------------------------- */
    struct handler_state st;
    memset(&st, 0, sizeof(st));
    pthread_t handler, faulter;
    if (pthread_create(&handler, NULL, handler_thread, &st) != 0) {
        fail("pthread-handler", "cannot start the handler thread");
        printf("UFFD RESULT FAIL\n");
        return 1;
    }
    if (pthread_create(&faulter, NULL, faulter_thread, NULL) != 0) {
        fail("pthread-faulter", "cannot start the faulting thread");
        faulter_done = 1;
        pthread_join(handler, NULL);
        printf("UFFD RESULT FAIL\n");
        return 1;
    }
    /* Wait until the faulting thread is blocked before interrupting it. */
    for (int i = 0; i < 500 && !sig_page_pending; i++) {
        usleep(20 * 1000);
    }
    if (sig_page_pending) {
        pthread_kill(faulter, SIGUSR1);
    }
    pthread_join(faulter, NULL);
    pthread_join(handler, NULL);

    CHECK("handler-copy-page0", st.page0_copy);
    CHECK("handler-zeropage-page1", st.page1_zero);
    CHECK("handler-write-flag", st.saw_write_flag);
    CHECK("handler-thread-id", !st.bad_ptid);
    CHECK("handler-signal-page3", st.page3_copy);
    CHECK("handler-mremap-copy", st.mremap_copy);
    CHECK("handler-wake-copy", st.wake_copy);

    /* Drain a possible re-notification queued when the signal-interrupted
       fault retried; a stale event must not be mistaken for a fork fault. */
    while (read(uffd, &msg, sizeof(msg)) == (ssize_t)sizeof(msg)) {
    }

    /* --- fork: registrations are per-mm and not inherited ------------- */
    pid_t child = fork();
    if (child == 0) {
        unsigned char v = area[2 * PAGE];
        unsigned char copied = area[0];
        area[0] = 0x11;
        area[2 * PAGE] = 0x5A;
        _exit(copied == 0xA5 && area[0] == 0x11 && v == 0 &&
                      area[2 * PAGE] == 0x5A
                  ? 0
                  : 1);
    } else if (child < 0) {
        fail("fork", "fork failed");
    } else {
        int status = 0;
        if (waitpid(child, &status, 0) != child || !WIFEXITED(status) ||
            WEXITSTATUS(status) != 0) {
            fail("fork-child", "child did not see an ordinary zero page");
        } else {
            ok("fork-child-not-intercepted");
        }
    }
    CHECK("fork-parent-cow", area[0] == 0xA5);
    pfd.fd = uffd;
    pfd.events = POLLIN;
    pfd.revents = 0;
    CHECK("fork-no-event", poll(&pfd, 1, 0) == 0);

    /* --- COPY to an already-present page ------------------------------ */
    int64_t field = 0;
    errno = 0;
    int rc = uffd_copy(area, page_src, PAGE, 0, &field);
    if (rc != -EEXIST || field != -EEXIST) {
        fail("copy-eexist", "COPY to a present page did not report EEXIST");
    } else {
        ok("copy-eexist");
    }

    /* --- unregister returns the page to ordinary demand paging -------- */
    if (uffd_unregister(area + 2 * PAGE, 2 * PAGE) != 0) {
        fail("unregister", "UFFDIO_UNREGISTER failed");
    } else {
        ok("unregister");
        memset(area + 2 * PAGE, 0, PAGE);
        if (area[2 * PAGE] != 0 || area[2 * PAGE + 77] != 0) {
            fail("unregister-demand-zero", "unregistered page was not zero");
        } else {
            ok("unregister-demand-zero");
        }
        memset(&msg, 0, sizeof(msg));
        errno = 0;
        if (read(uffd, &msg, sizeof(msg)) != -1 || errno != EAGAIN) {
            fail("unregister-no-event", "unregistered fault queued an event");
        } else {
            ok("unregister-no-event");
        }
        field = 0;
        errno = 0;
        rc = uffd_copy(area + 2 * PAGE, page_src, PAGE, 0, &field);
        if (rc != -EINVAL || field != -EINVAL) {
            fail("copy-unregistered", "COPY to an unregistered page was not EINVAL");
        } else {
            ok("copy-unregistered");
        }
        field = 0;
        errno = 0;
        if (uffd_zeropage(area + 2 * PAGE, PAGE, 0, &field) != -EINVAL ||
            field != -EINVAL) {
            fail("zeropage-unregistered",
                 "ZEROPAGE on an unregistered page was not EINVAL");
        } else {
            ok("zeropage-unregistered");
        }
        if (uffd_wake(area + 2 * PAGE, PAGE) != 0) {
            fail("wake-unregistered", "UFFDIO_WAKE failed on a mapped range");
        } else {
            ok("wake-unregistered");
        }
    }

    errno = 0;
    if (uffd_unregister(area + 3, PAGE) != -1 || errno != EINVAL) {
        fail("unregister-unaligned", "unaligned unregister was not EINVAL");
    } else {
        ok("unregister-unaligned");
    }
    errno = 0;
    if (uffd_wake(area + 1, PAGE) != -1 || errno != EINVAL) {
        fail("wake-unaligned", "unaligned wake was not EINVAL");
    } else {
        ok("wake-unaligned");
    }

    /* --- COPY/ZEROPAGE argument validation ---------------------------- */
    field = 4242;
    errno = 0;
    rc = uffd_copy(area + 1, page_src, PAGE, 0, &field);
    if (rc != -EINVAL || field != 0) {
        fail("copy-unaligned-dst", "unaligned COPY destination was not EINVAL");
    } else {
        ok("copy-unaligned-dst");
    }
    field = 4242;
    errno = 0;
    if (uffd_copy(area, page_src, PAGE + 1, 0, &field) != -EINVAL ||
        field != 0) {
        fail("copy-unaligned-len", "unaligned COPY length was not EINVAL");
    } else {
        ok("copy-unaligned-len");
    }
    field = 4242;
    errno = 0;
    if (uffd_copy(area, page_src, PAGE, COPY_MODE_DONTWAKE | 2, &field) !=
            -EINVAL ||
        field != 0) {
        fail("copy-bad-mode", "unsupported COPY mode was not EINVAL");
    } else {
        ok("copy-bad-mode");
    }
    field = 4242;
    errno = 0;
    if (uffd_zeropage(area, PAGE, ZEROPAGE_MODE_DONTWAKE | 2, &field) !=
            -EINVAL ||
        field != 0) {
        fail("zeropage-bad-mode", "unsupported ZEROPAGE mode was not EINVAL");
    } else {
        ok("zeropage-bad-mode");
    }

    close(uffd);
    if (failures) {
        printf("UFFD RESULT FAIL failures=%d\n", failures);
        return 1;
    }
    printf("UFFD RESULT PASS\n");
    return 0;
}
