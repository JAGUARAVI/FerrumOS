/*
 * Modern Linux ABI gap probe for FerrumOS.
 *
 * Exercises the calls added by the linuxabi3 audit:
 *   rseq(334) registration/unregistration and sched_getcpu,
 *   epoll_pwait2(441) with a real timespec deadline,
 *   faccessat2(439) with AT_EACCESS/AT_SYMLINK_NOFOLLOW/AT_EMPTY_PATH,
 *   fchmodat2(452) with AT_SYMLINK_NOFOLLOW/AT_EMPTY_PATH,
 *   sched_setparam(142)/sched_getparam(143)/sched_setscheduler(144)/
 *   sched_getscheduler(145),
 *   getpriority(140)/setpriority(141),
 *   sendmmsg(307)/recvmmsg(299).
 *
 * Positive and negative cases both matter: glibc feature-probes these calls
 * and treats EINVAL differently from ENOSYS.  The binary is static and runs as
 * a real Linux ELF under FerrumOS with no Linux kernel or emulator involved.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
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
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef SYS_rseq
#define SYS_rseq 334
#endif
#ifndef SYS_faccessat2
#define SYS_faccessat2 439
#endif
#ifndef SYS_epoll_pwait2
#define SYS_epoll_pwait2 441
#endif
#ifndef SYS_fchmodat2
#define SYS_fchmodat2 452
#endif
#ifndef SYS_sched_getparam
#define SYS_sched_getparam 143
#endif
#ifndef SYS_sched_getscheduler
#define SYS_sched_getscheduler 145
#endif
#ifndef SYS_sched_getattr
#define SYS_sched_getattr 315
#endif
#ifndef SYS_sched_setscheduler
#define SYS_sched_setscheduler 144
#endif
#ifndef SYS_sched_setparam
#define SYS_sched_setparam 142
#endif
#ifndef SYS_getpriority
#define SYS_getpriority 140
#endif

#ifndef AT_EACCESS
#define AT_EACCESS 0x200
#endif
#ifndef AT_SYMLINK_NOFOLLOW
#define AT_SYMLINK_NOFOLLOW 0x100
#endif
#ifndef AT_EMPTY_PATH
#define AT_EMPTY_PATH 0x1000
#endif
#ifndef RSEQ_FLAG_UNREGISTER
#define RSEQ_FLAG_UNREGISTER 1
#endif
#define F_RSEQ_SIG 0x53053053u

static int failures;

static void fail(const char *what) {
    int e = errno;
    printf("GAP-FAIL %s errno=%d (%s)\n", what, e, strerror(e));
    failures++;
}

#define CHECK(cond, what)                                                      \
    do {                                                                       \
        if (!(cond)) {                                                         \
            fail(what);                                                        \
        }                                                                      \
    } while (0)

#define CHECK_ERR(expr, want, what)                                            \
    do {                                                                       \
        errno = 0;                                                             \
        long _r = (long)(expr);                                                \
        if (_r != -1 || errno != (want)) {                                     \
            printf("GAP-MISMATCH %s got=%ld errno=%d want_errno=%d\n",         \
                   (what), _r, errno, (want));                                 \
            failures++;                                                        \
        }                                                                      \
    } while (0)

#define CHECK_OK(expr, what)                                                   \
    do {                                                                       \
        errno = 0;                                                             \
        long _r = (long)(expr);                                                \
        if (_r != 0) {                                                         \
            printf("GAP-MISMATCH %s got=%ld errno=%d want=0\n",                \
                   (what), _r, errno);                                         \
            failures++;                                                        \
        }                                                                      \
    } while (0)

/* Linux x86_64 struct rseq is 32 bytes and must be 32-byte aligned. */
struct gap_rseq_area {
    uint32_t cpu_id_start;
    uint32_t cpu_id;
    uint64_t rseq_cs;
    uint32_t flags;
    uint32_t padding[3];
} __attribute__((aligned(32)));

static struct gap_rseq_area rseq_area;

static void test_rseq(void) {
    memset(&rseq_area, 0xcd, sizeof(rseq_area));
    errno = 0;
    long r = syscall(SYS_rseq, &rseq_area, sizeof(rseq_area), 0, F_RSEQ_SIG);
    if (r == 0) {
        CHECK(rseq_area.cpu_id_start == 0 && rseq_area.cpu_id == 0,
              "rseq registration initialises cpu_id fields");
        CHECK(sched_getcpu() == 0, "sched_getcpu after rseq registration");
        CHECK_OK(syscall(SYS_rseq, &rseq_area, sizeof(rseq_area),
                         RSEQ_FLAG_UNREGISTER, F_RSEQ_SIG),
                 "rseq unregister with registered area");
        CHECK_ERR(syscall(SYS_rseq, 0, 0, RSEQ_FLAG_UNREGISTER, F_RSEQ_SIG),
                  EINVAL, "rseq second unregister EINVAL");
        /* Re-register and exercise the legacy NULL/0 unregister form. */
        CHECK_OK(syscall(SYS_rseq, &rseq_area, sizeof(rseq_area), 0,
                         F_RSEQ_SIG),
                 "rseq re-register");
        CHECK_OK(syscall(SYS_rseq, 0, 0, RSEQ_FLAG_UNREGISTER, F_RSEQ_SIG),
                 "rseq legacy NULL/0 unregister");
        printf("GAP-RSEQ-OK\n");
    } else if (errno == EINVAL || errno == EBUSY) {
        /* glibc registers rseq on this thread at startup, so this call is a
         * second registration.  Linux answers EINVAL (`sys_rseq`: a nonzero
         * rseq_len on an already-registered thread); an older kernel answered
         * EBUSY.  Both mean the area is live, so sched_getcpu() must be
         * consistent with it. */
        CHECK(sched_getcpu() == 0, "sched_getcpu with glibc rseq area");
        printf("GAP-RSEQ-BUSY-OK\n");
    } else {
        fail("rseq first registration");
    }

    /* Argument validation is independent of the registered state. */
    CHECK_ERR(syscall(SYS_rseq, ((char *)&rseq_area) + 8, 32, 0, F_RSEQ_SIG),
              EINVAL, "rseq misaligned area");
    CHECK_ERR(syscall(SYS_rseq, &rseq_area, 0, 0, F_RSEQ_SIG),
              EINVAL, "rseq short length");
    CHECK_ERR(syscall(SYS_rseq, &rseq_area, 32, 2, F_RSEQ_SIG),
              EINVAL, "rseq unknown flags");
    CHECK_ERR(syscall(SYS_rseq, 0, 32, 0, F_RSEQ_SIG),
              EINVAL, "rseq NULL area");
}

static void test_epoll_pwait2(void) {
    int p[2];
    CHECK(pipe(p) == 0, "epoll_pwait2 pipe");
    if (p[0] < 0) return;

    int ep = epoll_create1(0);
    CHECK(ep >= 0, "epoll_pwait2 epoll_create1");
    if (ep < 0) {
        close(p[0]);
        close(p[1]);
        return;
    }
    struct epoll_event ev;
    memset(&ev, 0, sizeof(ev));
    ev.events = EPOLLIN;
    ev.data.u64 = 0x47504f4c4c32ULL;
    CHECK(epoll_ctl(ep, EPOLL_CTL_ADD, p[0], &ev) == 0,
          "epoll_pwait2 epoll_ctl add");

    struct timespec short_wait = { .tv_sec = 0, .tv_nsec = 20 * 1000 * 1000 };
    memset(&ev, 0, sizeof(ev));
    errno = 0;
    long n = syscall(SYS_epoll_pwait2, ep, &ev, 1, &short_wait, NULL);
    CHECK(n == 0, "epoll_pwait2 timespec timeout returns 0");

    struct timespec bad_nsec = { .tv_sec = 0, .tv_nsec = 1000000000L };
    CHECK_ERR(syscall(SYS_epoll_pwait2, ep, &ev, 1, &bad_nsec, NULL),
              EINVAL, "epoll_pwait2 tv_nsec EINVAL");
    struct timespec neg_sec = { .tv_sec = -1, .tv_nsec = 0 };
    CHECK_ERR(syscall(SYS_epoll_pwait2, ep, &ev, 1, &neg_sec, NULL),
              EINVAL, "epoll_pwait2 negative tv_sec EINVAL");
    CHECK_ERR(syscall(SYS_epoll_pwait2, ep, &ev, 0, &short_wait, NULL),
              EINVAL, "epoll_pwait2 maxevents 0 EINVAL");
    CHECK_ERR(syscall(SYS_epoll_pwait2, -1, &ev, 1, &short_wait, NULL),
              EBADF, "epoll_pwait2 bad epfd EBADF");

    CHECK(write(p[1], "x", 1) == 1, "epoll_pwait2 pipe write");
    memset(&ev, 0, sizeof(ev));
    n = syscall(SYS_epoll_pwait2, ep, &ev, 1, NULL, NULL);
    CHECK(n == 1 && ev.data.u64 == 0x47504f4c4c32ULL &&
              (ev.events & EPOLLIN) != 0,
          "epoll_pwait2 NULL timeout readiness");
    char c;
    CHECK(read(p[0], &c, 1) == 1 && c == 'x', "epoll_pwait2 pipe read");

    close(ep);
    close(p[0]);
    close(p[1]);
    printf("GAP-EPOLL-PWAIT2-OK\n");
}

static int write_text(const char *path, const char *text) {
    int fd = open(path, O_CREAT | O_TRUNC | O_WRONLY, 0600);
    if (fd < 0) return -1;
    size_t len = strlen(text);
    ssize_t w = write(fd, text, len);
    close(fd);
    return w == (ssize_t)len ? 0 : -1;
}

static int mode_of(const char *path) {
    struct stat st;
    if (stat(path, &st) != 0) return -1;
    return st.st_mode & 07777;
}

static void test_faccessat2(void) {
    (void)unlink("/tmp/gap-file");
    (void)unlink("/tmp/gap-link");
    (void)unlink("/tmp/gap-dangling");
    CHECK(write_text("/tmp/gap-file", "gap") == 0, "faccessat2 create file");
    CHECK(symlink("/tmp/gap-file", "/tmp/gap-link") == 0,
          "faccessat2 symlink");
    CHECK(symlink("/tmp/gap-missing", "/tmp/gap-dangling") == 0,
          "faccessat2 dangling symlink");

    CHECK_OK(syscall(SYS_faccessat2, AT_FDCWD, "/tmp/gap-file", R_OK | W_OK,
                     0),
             "faccessat2 flags 0");
    CHECK_OK(syscall(SYS_faccessat2, AT_FDCWD, "/tmp/gap-file", R_OK,
                     AT_EACCESS),
             "faccessat2 AT_EACCESS");
    CHECK_ERR(syscall(SYS_faccessat2, AT_FDCWD, "/tmp/gap-file", 0x100, 0),
              EINVAL, "faccessat2 mode bits EINVAL");
    CHECK_ERR(syscall(SYS_faccessat2, AT_FDCWD, "/tmp/gap-file", R_OK, 0x8000),
              EINVAL, "faccessat2 unknown flags EINVAL");
    CHECK_ERR(syscall(SYS_faccessat2, AT_FDCWD, "/tmp/gap-missing", F_OK, 0),
              ENOENT, "faccessat2 missing ENOENT");

    /* Following a dangling symlink fails; nofollow checks the link itself. */
    CHECK_ERR(syscall(SYS_faccessat2, AT_FDCWD, "/tmp/gap-dangling", F_OK, 0),
              ENOENT, "faccessat2 dangling follow ENOENT");
    CHECK_OK(syscall(SYS_faccessat2, AT_FDCWD, "/tmp/gap-dangling", F_OK,
                     AT_SYMLINK_NOFOLLOW),
             "faccessat2 AT_SYMLINK_NOFOLLOW");

    int fd = open("/tmp/gap-file", O_RDONLY);
    CHECK(fd >= 0, "faccessat2 open for AT_EMPTY_PATH");
    if (fd >= 0) {
        CHECK_OK(syscall(SYS_faccessat2, fd, "", R_OK, AT_EMPTY_PATH),
                 "faccessat2 AT_EMPTY_PATH fd");
        CHECK_ERR(syscall(SYS_faccessat2, fd, "", R_OK, 0), ENOENT,
                  "faccessat2 empty path without AT_EMPTY_PATH");
        close(fd);
    }

    int dfd = open("/tmp", O_RDONLY | O_DIRECTORY);
    CHECK(dfd >= 0, "faccessat2 open dirfd");
    if (dfd >= 0) {
        CHECK_OK(syscall(SYS_faccessat2, dfd, "gap-file", R_OK, 0),
                 "faccessat2 relative dirfd");
        close(dfd);
    }

    /* glibc itself must route flags through faccessat2 (or a working
       fallback).  This is the path applications actually take. */
    CHECK_OK(faccessat(AT_FDCWD, "/tmp/gap-link", F_OK, AT_SYMLINK_NOFOLLOW),
             "glibc faccessat AT_SYMLINK_NOFOLLOW");

    /* access(2) uses real IDs, AT_EACCESS uses effective IDs.  Run the
       credential transition in a child so the rest of the probe stays root. */
    pid_t child = fork();
    if (child == 0) {
        if (setresuid(1000, 0, 0) != 0) _exit(10);
        errno = 0;
        if (access("/tmp/gap-file", R_OK) != -1 || errno != EACCES) _exit(11);
        if (syscall(SYS_faccessat2, AT_FDCWD, "/tmp/gap-file", R_OK,
                    AT_EACCESS) != 0)
            _exit(12);
        _exit(0);
    }
    CHECK(child > 0, "faccessat2 credential fork");
    if (child > 0) {
        int status = 0;
        CHECK(waitpid(child, &status, 0) == child, "faccessat2 waitpid");
        if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) {
            printf("GAP-MISMATCH faccessat2 real/effective child status=%x\n",
                   status);
            failures++;
        }
    }

    (void)unlink("/tmp/gap-link");
    (void)unlink("/tmp/gap-dangling");
    (void)unlink("/tmp/gap-file");
    printf("GAP-FACCESSAT2-OK\n");
}

static void test_fchmodat2(void) {
    const char *path = "/tmp/gap-chmod";
    const char *link = "/tmp/gap-chmod-link";
    (void)unlink(path);
    (void)unlink(link);
    CHECK(write_text(path, "gap") == 0, "fchmodat2 create file");
    CHECK(mode_of(path) == 0600, "fchmodat2 initial mode 0600");

    CHECK_OK(syscall(SYS_fchmodat2, AT_FDCWD, path, 0640, 0),
             "fchmodat2 flags 0");
    CHECK(mode_of(path) == 0640, "fchmodat2 mode applied");
    CHECK_ERR(syscall(SYS_fchmodat2, AT_FDCWD, path, 0604, 0x8000), EINVAL,
              "fchmodat2 unknown flags EINVAL");
    CHECK_ERR(syscall(SYS_fchmodat2, AT_FDCWD, "/tmp/gap-missing", 0644, 0),
              ENOENT, "fchmodat2 missing ENOENT");

    /* AT_SYMLINK_NOFOLLOW on a symlink reports EOPNOTSUPP like Linux. */
    CHECK(symlink(path, link) == 0, "fchmodat2 symlink");
    CHECK_ERR(syscall(SYS_fchmodat2, AT_FDCWD, link, 0644,
                      AT_SYMLINK_NOFOLLOW),
              EOPNOTSUPP, "fchmodat2 symlink EOPNOTSUPP");
    CHECK(mode_of(path) == 0640, "fchmodat2 symlink target unchanged");
    CHECK_OK(fchmodat(AT_FDCWD, path, 0620, AT_SYMLINK_NOFOLLOW),
             "glibc fchmodat AT_SYMLINK_NOFOLLOW regular file");
    CHECK(mode_of(path) == 0620, "glibc fchmodat mode applied");

    int fd = open(path, O_RDONLY);
    CHECK(fd >= 0, "fchmodat2 open for AT_EMPTY_PATH");
    if (fd >= 0) {
        CHECK_OK(syscall(SYS_fchmodat2, fd, "", 0644, AT_EMPTY_PATH),
                 "fchmodat2 AT_EMPTY_PATH");
        CHECK(mode_of(path) == 0644, "fchmodat2 AT_EMPTY_PATH mode applied");
        close(fd);
    }

    (void)unlink(link);
    (void)unlink(path);
    printf("GAP-FCHMODAT2-OK\n");
}

static volatile pid_t sibling_tid;
static volatile int sibling_stop;

static void *sibling_thread(void *arg) {
    (void)arg;
    sibling_tid = gettid();
    while (!sibling_stop) sched_yield();
    return NULL;
}

static void test_sched(void) {
    struct sched_param sp;
    memset(&sp, 0, sizeof(sp));
    CHECK(sched_getparam(0, &sp) == 0 && sp.sched_priority == 0,
          "sched_getparam self");
    CHECK(sched_getscheduler(0) == SCHED_OTHER, "sched_getscheduler self");
    CHECK(sched_getparam(getpid(), &sp) == 0,
          "sched_getparam tgid accepted");

    /* A sibling thread's TID is allocated separately from its task slot; the
       kernel must match tid/tgid, not index the task table with the TID. */
    sibling_tid = 0;
    sibling_stop = 0;
    pthread_t th;
    if (pthread_create(&th, NULL, sibling_thread, NULL) == 0) {
        for (int i = 0; i < 100000 && sibling_tid == 0; i++) sched_yield();
        if (sibling_tid > 0) {
            memset(&sp, 0, sizeof(sp));
            CHECK(sched_getparam(sibling_tid, &sp) == 0,
                  "sched_getparam sibling tid");
            CHECK(sched_getscheduler(sibling_tid) == SCHED_OTHER,
                  "sched_getscheduler sibling tid");
        } else {
            fail("sibling tid was not published");
        }
        sibling_stop = 1;
        pthread_join(th, NULL);
    } else {
        fail("sched sibling pthread_create");
    }
    sp.sched_priority = 0;
    CHECK(sched_setparam(0, &sp) == 0, "sched_setparam priority 0");
    CHECK(sched_setscheduler(0, SCHED_OTHER, &sp) == 0,
          "sched_setscheduler SCHED_OTHER");

    /* SCHED_BATCH and SCHED_IDLE need no privilege on Linux, and this kernel
     * grants them for real (lowest nice bucket).  Crucially, the getter must
     * report back what was set: it used to be hardcoded to SCHED_OTHER, so a
     * caller could set a policy and read a different one. */
    CHECK(sched_setscheduler(0, SCHED_BATCH, &sp) == 0,
          "sched_setscheduler SCHED_BATCH");
    CHECK(sched_getscheduler(0) == SCHED_BATCH,
          "sched_getscheduler reports SCHED_BATCH");
    CHECK(getpriority(PRIO_PROCESS, 0) == 10,
          "SCHED_BATCH deprioritises the task");
    CHECK(sched_setscheduler(0, SCHED_IDLE, &sp) == 0,
          "sched_setscheduler SCHED_IDLE");
    CHECK(sched_getscheduler(0) == SCHED_IDLE,
          "sched_getscheduler reports SCHED_IDLE");
    CHECK(getpriority(PRIO_PROCESS, 0) == 19,
          "SCHED_IDLE is the lowest bucket");
    /* sched_getattr must agree with sched_getscheduler for the same task. */
    {
        /* Declared locally: this probe builds against whatever host headers
         * are present, and `struct sched_attr` moved between glibc versions. */
        struct ferrum_sched_attr {
            unsigned int size;
            unsigned int sched_policy;
            unsigned long long sched_flags;
            int sched_nice;
            unsigned int sched_priority;
            unsigned long long sched_runtime;
            unsigned long long sched_deadline;
            unsigned long long sched_period;
            unsigned int sched_util_min;
            unsigned int sched_util_max;
        } attr;
        memset(&attr, 0, sizeof(attr));
        if (syscall(SYS_sched_getattr, 0, &attr, sizeof(attr), 0) == 0) {
            CHECK(attr.sched_policy == SCHED_IDLE,
                  "sched_getattr agrees with sched_getscheduler");
        }
    }
    /* Restore, so the rest of the probe runs as SCHED_OTHER. */
    CHECK(sched_setscheduler(0, SCHED_OTHER, &sp) == 0,
          "sched_setscheduler restore SCHED_OTHER");
    CHECK(sched_getscheduler(0) == SCHED_OTHER,
          "sched_getscheduler restored");

    sp.sched_priority = 1;
    CHECK_ERR(sched_setparam(0, &sp), EINVAL,
              "sched_setparam SCHED_OTHER priority 1 EINVAL");
    CHECK_ERR(sched_setscheduler(0, SCHED_OTHER, &sp), EINVAL,
              "sched_setscheduler SCHED_OTHER priority 1 EINVAL");
    CHECK_ERR(sched_setscheduler(0, SCHED_FIFO, &sp), EPERM,
              "sched_setscheduler SCHED_FIFO EPERM");
    CHECK_ERR(sched_setscheduler(0, 99, &sp), EINVAL,
              "sched_setscheduler unknown policy EINVAL");
    CHECK_ERR(sched_setscheduler(0, SCHED_OTHER, NULL), EFAULT,
              "sched_setscheduler NULL param EFAULT");

    sp.sched_priority = 0;
    CHECK_ERR(sched_getparam(-1, &sp), EINVAL, "sched_getparam negative pid");
    CHECK_ERR(sched_getparam(0, NULL), EFAULT, "sched_getparam NULL param");
    CHECK_ERR(sched_getscheduler(-1), EINVAL,
              "sched_getscheduler negative pid");
    CHECK_ERR(sched_getscheduler(999999), ESRCH,
              "sched_getscheduler unknown pid ESRCH");
    printf("GAP-SCHED-OK\n");
}

static void test_priority(void) {
    errno = 0;
    int base = getpriority(PRIO_PROCESS, 0);
    CHECK(base == 0, "getpriority default nice 0");
    CHECK(setpriority(PRIO_PROCESS, 0, 5) == 0, "setpriority raise nice");
    CHECK(getpriority(PRIO_PROCESS, 0) == 5, "getpriority nice 5");
    CHECK(setpriority(PRIO_PROCESS, 0, -99) == 0, "setpriority clamps low");
    {
        long raw = syscall(SYS_getpriority, PRIO_PROCESS, 0);
        int wrapped = getpriority(PRIO_PROCESS, 0);
        printf("PRIO-NICE low raw=%ld glibc=%d\n", raw, wrapped);
    }
    CHECK(getpriority(PRIO_PROCESS, 0) == -20, "nice -20");
    CHECK(setpriority(PRIO_PROCESS, 0, 99) == 0, "setpriority clamps high");
    CHECK(getpriority(PRIO_PROCESS, 0) == 19, "nice 19");
    CHECK(setpriority(PRIO_PROCESS, 0, 0) == 0, "restore nice 0");
    CHECK(getpriority(PRIO_PROCESS, 0) == 0, "restored getpriority");
    errno = 0;
    CHECK(setpriority(99, 0, 0) == -1 && errno == EINVAL,
          "setpriority bad which EINVAL");
    errno = 0;
    CHECK(setpriority(PRIO_PROCESS, 999999, 0) == -1 && errno == ESRCH,
          "setpriority unknown tid ESRCH");
    errno = 0;
    CHECK(getpriority(PRIO_PROCESS, 999999) == -1 && errno == ESRCH,
          "getpriority unknown tid ESRCH");
    printf("GAP-PRIORITY-OK\n");
}

static void test_sendmmsg(void) {
    int sv[2];
    CHECK(socketpair(AF_UNIX, SOCK_DGRAM, 0, sv) == 0, "sendmmsg socketpair");
    char a[] = "one", b[] = "two";
    char ra[8] = {0}, rb[8] = {0};
    struct iovec iov[2] = {{a, 3}, {b, 3}};
    struct iovec riov[2] = {{ra, sizeof(ra)}, {rb, sizeof(rb)}};
    struct mmsghdr mm[2];
    memset(mm, 0, sizeof(mm));
    mm[0].msg_hdr.msg_iov = &iov[0];
    mm[0].msg_hdr.msg_iovlen = 1;
    mm[1].msg_hdr.msg_iov = &iov[1];
    mm[1].msg_hdr.msg_iovlen = 1;
    CHECK(sendmmsg(sv[0], mm, 2, 0) == 2, "sendmmsg batch count");
    CHECK(mm[0].msg_len == 3 && mm[1].msg_len == 3,
          "sendmmsg msg_len writeback");
    struct mmsghdr rm[2];
    memset(rm, 0, sizeof(rm));
    rm[0].msg_hdr.msg_iov = &riov[0];
    rm[0].msg_hdr.msg_iovlen = 1;
    rm[1].msg_hdr.msg_iov = &riov[1];
    rm[1].msg_hdr.msg_iovlen = 1;
    CHECK(recvmmsg(sv[1], rm, 2, 0, NULL) == 2, "recvmmsg batch count");
    CHECK(rm[0].msg_len == 3 && rm[1].msg_len == 3, "recvmmsg msg_len");
    CHECK(memcmp(ra, "one", 3) == 0 && memcmp(rb, "two", 3) == 0,
          "sendmmsg payload order");
    errno = 0;
    CHECK(sendmmsg(-1, mm, 1, 0) == -1 && errno == EBADF,
          "sendmmsg EBADF");
    CHECK_ERR(sendmmsg(sv[0], mm, 1025, 0), EINVAL,
              "sendmmsg vlen EINVAL");
    close(sv[0]);
    close(sv[1]);
    printf("GAP-SENDMMSG-OK\n");
}

int main(void) {
    test_rseq();
    test_epoll_pwait2();
    test_faccessat2();
    test_fchmodat2();
    test_sched();
    test_priority();
    test_sendmmsg();

    if (failures) {
        printf("GAP-FAILED failures=%d\n", failures);
        return 1;
    }
    printf("GAP-OK\n");
    return 0;
}
