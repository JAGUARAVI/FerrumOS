/*
 * Modern Linux x86_64 ABI probes for FerrumOS.
 *
 * Exercises the calls browsers/toolkits expect from a current kernel:
 *   signalfd4(289) / signalfd(282), openat2(437), clone3(435),
 *   clone3(CLONE_PIDFD), pidfd_getfd(438), level-triggered epoll readiness,
 *   EPOLLET readiness transitions, EPOLLONESHOT re-arm and the
 *   EPOLLEXCLUSIVE refusal path.
 *
 * The binary is intentionally static: the probe runs as a real Linux ELF
 * under FerrumOS with no Linux kernel or emulator in the guest.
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
#include <sys/epoll.h>
#include <sys/signalfd.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef SYS_signalfd4
#define SYS_signalfd4 289
#endif
#ifndef SYS_signalfd
#define SYS_signalfd 282
#endif
#ifndef SYS_openat2
#define SYS_openat2 437
#endif
#ifndef SYS_clone3
#define SYS_clone3 435
#endif
#ifndef SYS_pidfd_open
#define SYS_pidfd_open 434
#endif
#ifndef SYS_pidfd_getfd
#define SYS_pidfd_getfd 438
#endif
#ifndef SYS_pidfd_send_signal
#define SYS_pidfd_send_signal 424
#endif
#ifndef P_PIDFD
#define P_PIDFD 3
#endif
#ifndef O_TMPFILE
#define O_TMPFILE 020200000
#endif
#ifndef O_DIRECT
#define O_DIRECT 040000
#endif

#ifndef SFD_NONBLOCK
#define SFD_NONBLOCK O_NONBLOCK
#endif
#ifndef SFD_CLOEXEC
#define SFD_CLOEXEC O_CLOEXEC
#endif

/* Linux x86_64 struct open_how (24 bytes). */
struct ferrum_open_how {
    uint64_t flags;
    uint64_t mode;
    uint64_t resolve;
};

/* Linux x86_64 struct clone_args (88 bytes). */
struct ferrum_clone_args {
    uint64_t flags;
    uint64_t pidfd;
    uint64_t child_tid;
    uint64_t parent_tid;
    uint64_t exit_signal;
    uint64_t stack;
    uint64_t stack_size;
    uint64_t tls;
    uint64_t set_tid;
    uint64_t set_tid_size;
    uint64_t cgroup;
};

#define F_CLONE_VM        0x00000100ULL
#define F_CLONE_FS        0x00000200ULL
#define F_CLONE_FILES     0x00000400ULL
#define F_CLONE_SIGHAND   0x00000800ULL
#define F_CLONE_SYSVSEM   0x00040000ULL
#define F_CLONE_THREAD    0x00010000ULL
#define F_CLONE_PARENT_SETTID 0x00100000ULL
#define F_CLONE_PIDFD     0x00001000ULL
#define F_CLONE_VFORK     0x00004000ULL
#define F_CLONE_CLEAR_SIGHAND 0x100000000ULL

#define RESOLVE_NO_XDEV       0x01ULL
#define RESOLVE_NO_MAGICLINKS 0x02ULL
#define RESOLVE_NO_SYMLINKS   0x04ULL
#define RESOLVE_BENEATH       0x08ULL
#define RESOLVE_IN_ROOT       0x10ULL
#define RESOLVE_CACHED        0x20ULL

static int failures;

static void fail(const char *what) {
    int e = errno;
    printf("MODERN-FAIL %s errno=%d (%s)\n", what, e, strerror(e));
    failures++;
}

#define CHECK(cond, what)                                                      \
    do {                                                                       \
        if (!(cond)) {                                                         \
            errno = 0;                                                         \
            fail(what);                                                        \
        }                                                                      \
    } while (0)

#define CHECK_ERR(expr, want, what)                                            \
    do {                                                                       \
        errno = 0;                                                             \
        long _r = (long)(expr);                                                \
        if (_r != -1 || errno != (want)) {                                     \
            printf("MODERN-MISMATCH %s got=%ld errno=%d want_errno=%d\n",      \
                   (what), _r, errno, (want));                                 \
            failures++;                                                        \
        }                                                                      \
    } while (0)

static int write_text(const char *path, const char *text) {
    int fd = open(path, O_CREAT | O_TRUNC | O_WRONLY, 0600);
    if (fd < 0) return -1;
    size_t n = strlen(text);
    ssize_t w = write(fd, text, n);
    close(fd);
    return w == (ssize_t)n ? 0 : -1;
}

/* --------------------------------------------------------------------- */
/* signalfd(282) / signalfd4(289)                                        */
/* --------------------------------------------------------------------- */
static void test_signalfd(void) {
    sigset_t mask, oldmask, only_usr1;
    sigemptyset(&mask);
    sigaddset(&mask, SIGUSR1);
    sigaddset(&mask, SIGUSR2);
    sigaddset(&mask, SIGCHLD);
    CHECK(sigprocmask(SIG_BLOCK, &mask, &oldmask) == 0, "sigprocmask block");

    int sfd = signalfd(-1, &mask, SFD_NONBLOCK | SFD_CLOEXEC);
    CHECK(sfd >= 0, "signalfd create");
    if (sfd < 0) {
        sigprocmask(SIG_SETMASK, &oldmask, NULL);
        return;
    }
    CHECK((fcntl(sfd, F_GETFD) & FD_CLOEXEC) != 0, "signalfd SFD_CLOEXEC");
    CHECK(sizeof(struct signalfd_siginfo) == 128, "signalfd_siginfo size");

    /* Standard signal -> real 128-byte siginfo through poll readiness. */
    CHECK(kill(getpid(), SIGUSR1) == 0, "kill SIGUSR1");
    struct pollfd pfd = { .fd = sfd, .events = POLLIN, .revents = 0 };
    CHECK(poll(&pfd, 1, 1000) == 1 && (pfd.revents & POLLIN),
          "signalfd poll SIGUSR1 readable");
    struct signalfd_siginfo si;
    memset(&si, 0, sizeof(si));
    ssize_t r = read(sfd, &si, sizeof(si));
    CHECK(r == (ssize_t)sizeof(si) && si.ssi_signo == SIGUSR1,
          "signalfd read SIGUSR1 siginfo");
    errno = 0;
    r = read(sfd, &si, sizeof(si));
    CHECK(r == -1 && errno == EAGAIN, "signalfd nonblocking EAGAIN");

    /* epoll readiness on the same signalfd. */
    int ep = epoll_create1(0);
    CHECK(ep >= 0, "signalfd epoll_create1");
    if (ep >= 0) {
        struct epoll_event ev;
        memset(&ev, 0, sizeof(ev));
        ev.events = EPOLLIN;
        ev.data.u64 = 0x5346;
        CHECK(epoll_ctl(ep, EPOLL_CTL_ADD, sfd, &ev) == 0,
              "signalfd epoll add");
        CHECK(kill(getpid(), SIGUSR2) == 0, "kill SIGUSR2");
        memset(&ev, 0, sizeof(ev));
        int n = epoll_wait(ep, &ev, 1, 1000);
        CHECK(n == 1 && ev.data.u64 == 0x5346 && (ev.events & EPOLLIN),
              "signalfd epoll readiness");
        r = read(sfd, &si, sizeof(si));
        CHECK(r == (ssize_t)sizeof(si) && si.ssi_signo == SIGUSR2,
              "signalfd read SIGUSR2");
        close(ep);
    }

    /* SIGCHLD from a real child exit is queued on the process and read here
       after waitpid has reaped the child. */
    pid_t child = fork();
    if (child == 0) {
        _exit(0);
    }
    CHECK(child > 0, "signalfd fork");
    if (child > 0) {
        int status = 0;
        CHECK(waitpid(child, &status, 0) == child, "signalfd waitpid");
        memset(&si, 0, sizeof(si));
        r = read(sfd, &si, sizeof(si));
        CHECK(r == (ssize_t)sizeof(si) && si.ssi_signo == SIGCHLD,
              "signalfd SIGCHLD siginfo");
    }

    /* Updating the mask stops reporting signals that are no longer selected,
       even though SIGUSR2 remains pending and blocked. */
    sigemptyset(&only_usr1);
    sigaddset(&only_usr1, SIGUSR1);
    CHECK(signalfd(sfd, &only_usr1, 0) == sfd, "signalfd mask update");
    CHECK(kill(getpid(), SIGUSR2) == 0, "kill SIGUSR2 after update");
    pfd.fd = sfd;
    pfd.events = POLLIN;
    pfd.revents = 0;
    CHECK(poll(&pfd, 1, 100) == 0, "signalfd updated mask not ready");

    /* Negative paths. */
    errno = 0;
    r = read(sfd, &si, 64);
    CHECK(r == -1 && errno == EINVAL, "signalfd short read EINVAL");
    sigset_t any;
    sigemptyset(&any);
    sigaddset(&any, SIGUSR1);
    errno = 0;
    int bad = signalfd(-1, &any, SFD_NONBLOCK | 0x40000000);
    CHECK(bad == -1 && errno == EINVAL, "signalfd bad flags EINVAL");
    errno = 0;
    r = read(-1, &si, sizeof(si));
    CHECK(r == -1 && errno == EBADF, "signalfd bad fd EBADF");
    errno = 0;
    bad = signalfd(999, &any, 0);
    CHECK(bad == -1 && errno == EBADF, "signalfd update bad fd EBADF");

    /* Consume the SIGUSR2 left pending above before unblocking it: restoring
       the old mask with a pending default-action signal would terminate the
       probe (and lose buffered output). */
    CHECK(signalfd(sfd, &mask, 0) == sfd, "signalfd restore mask");
    memset(&si, 0, sizeof(si));
    r = read(sfd, &si, sizeof(si));
    CHECK(r == (ssize_t)sizeof(si) && si.ssi_signo == SIGUSR2,
          "signalfd drain pending SIGUSR2");

    close(sfd);
    sigprocmask(SIG_SETMASK, &oldmask, NULL);
}

/* --------------------------------------------------------------------- */
/* openat2(437)                                                          */
/* --------------------------------------------------------------------- */
static void test_openat2(void) {
    const char *dir = "/tmp";
    const char *name = "modern-openat2";
    char path[128];
    snprintf(path, sizeof(path), "%s/%s", dir, name);
    unlink(path);

    int dirfd = open(dir, O_RDONLY | O_DIRECTORY);
    CHECK(dirfd >= 0, "openat2 dirfd");
    if (dirfd < 0) return;

    struct ferrum_open_how how;
    memset(&how, 0, sizeof(how));
    how.flags = O_CREAT | O_RDWR;
    how.mode = 0600;
    int fd = syscall(SYS_openat2, dirfd, name, &how, sizeof(how));
    CHECK(fd >= 0, "openat2 O_CREAT relative dirfd");
    if (fd >= 0) {
        CHECK(write(fd, "openat2-ok", 10) == 10, "openat2 write");
        close(fd);
    }

    memset(&how, 0, sizeof(how));
    how.flags = O_RDONLY;
    fd = syscall(SYS_openat2, AT_FDCWD, path, &how, sizeof(how));
    CHECK(fd >= 0, "openat2 absolute O_RDONLY");
    if (fd >= 0) {
        char buf[16] = {0};
        ssize_t n = read(fd, buf, sizeof(buf) - 1);
        CHECK(n == 10 && memcmp(buf, "openat2-ok", 10) == 0,
              "openat2 read content");
        close(fd);
    }

    /* A larger size is accepted only with zero trailing bytes. */
    struct {
        struct ferrum_open_how how;
        uint64_t extra;
    } sized;
    memset(&sized, 0, sizeof(sized));
    sized.how.flags = O_RDONLY;
    fd = syscall(SYS_openat2, AT_FDCWD, path, &sized, sizeof(sized));
    CHECK(fd >= 0, "openat2 zero tail accepted");
    if (fd >= 0) close(fd);
    sized.extra = 1;
    CHECK_ERR(syscall(SYS_openat2, AT_FDCWD, path, &sized, sizeof(sized)),
              E2BIG, "openat2 nonzero tail");

    /* Short size, unknown flag, unsupported known flag, bad resolve bits. */
    CHECK_ERR(syscall(SYS_openat2, AT_FDCWD, path, &how, 16), EINVAL,
              "openat2 short size");
    memset(&how, 0, sizeof(how));
    how.flags = O_RDONLY | (1ULL << 63);
    CHECK_ERR(syscall(SYS_openat2, AT_FDCWD, path, &how, sizeof(how)), EINVAL,
              "openat2 unknown flag");
    memset(&how, 0, sizeof(how));
    how.flags = O_PATH | O_DIRECTORY;
    fd = syscall(SYS_openat2, AT_FDCWD, dir, &how, sizeof(how));
    CHECK(fd >= 0, "openat2 O_PATH directory");
    if (fd >= 0) {
        char c;
        CHECK_ERR(read(fd, &c, 1), EBADF, "openat2 O_PATH read EBADF");
        close(fd);
    }
    /* O_TMPFILE is __O_TMPFILE|O_DIRECTORY, and neither O_TMPFILE nor
       O_DIRECT is supported.  O_PATH|O_DIRECTORY above must not alias it. */
    memset(&how, 0, sizeof(how));
    how.flags = O_RDONLY | O_TMPFILE;
    CHECK_ERR(syscall(SYS_openat2, AT_FDCWD, dir, &how, sizeof(how)),
              EOPNOTSUPP, "openat2 O_TMPFILE unsupported");
    memset(&how, 0, sizeof(how));
    how.flags = O_RDONLY | 0x400000;
    CHECK_ERR(syscall(SYS_openat2, AT_FDCWD, dir, &how, sizeof(how)), EINVAL,
              "openat2 bare __O_TMPFILE EINVAL");
    memset(&how, 0, sizeof(how));
    how.flags = O_RDONLY | O_DIRECT;
    CHECK_ERR(syscall(SYS_openat2, AT_FDCWD, path, &how, sizeof(how)),
              EOPNOTSUPP, "openat2 O_DIRECT unsupported");
    memset(&how, 0, sizeof(how));
    how.flags = O_RDONLY;
    how.resolve = 1ULL << 63;
    CHECK_ERR(syscall(SYS_openat2, AT_FDCWD, path, &how, sizeof(how)), EINVAL,
              "openat2 unknown resolve");
    /* RESOLVE_IN_ROOT treats the dirfd as `/`; a relative name inside it
       resolves normally. */
    how.resolve = RESOLVE_IN_ROOT;
    fd = syscall(SYS_openat2, dirfd, name, &how, sizeof(how));
    CHECK(fd >= 0, "openat2 RESOLVE_IN_ROOT relative success");
    if (fd >= 0) close(fd);
    /* RESOLVE_NO_XDEV accepts a walk inside one mount and rejects a mount
       crossing with EXDEV. */
    how.resolve = RESOLVE_NO_XDEV;
    fd = syscall(SYS_openat2, dirfd, name, &how, sizeof(how));
    CHECK(fd >= 0, "openat2 RESOLVE_NO_XDEV same-mount success");
    if (fd >= 0) close(fd);
    how.flags = O_RDONLY | O_DIRECTORY;
    CHECK_ERR(syscall(SYS_openat2, AT_FDCWD, "/disk/etc", &how,
                      sizeof(how)), EXDEV, "openat2 RESOLVE_NO_XDEV mount crossing");
    how.flags = O_RDONLY;
    how.resolve = RESOLVE_CACHED;
    fd = syscall(SYS_openat2, AT_FDCWD, path, &how, sizeof(how));
    CHECK(fd >= 0, "openat2 RESOLVE_CACHED hint accepted");
    if (fd >= 0) close(fd);

    /* Bounded RESOLVE_BENEATH: absolute paths and any ".." are EXDEV. */
    memset(&how, 0, sizeof(how));
    how.flags = O_RDONLY;
    how.resolve = RESOLVE_BENEATH;
    CHECK_ERR(syscall(SYS_openat2, dirfd, path, &how, sizeof(how)), EXDEV,
              "openat2 BENEATH absolute");
    CHECK_ERR(syscall(SYS_openat2, dirfd, "../modern-openat2", &how,
                      sizeof(how)), EXDEV, "openat2 BENEATH dotdot");

    /* Bounded RESOLVE_NO_SYMLINKS: final component is checked. */
    char linkpath[128];
    snprintf(linkpath, sizeof(linkpath), "%s/modern-openat2-link", dir);
    unlink(linkpath);
    if (symlink(path, linkpath) == 0) {
        memset(&how, 0, sizeof(how));
        how.flags = O_RDONLY;
        how.resolve = RESOLVE_NO_SYMLINKS;
        CHECK_ERR(syscall(SYS_openat2, AT_FDCWD, linkpath, &how,
                          sizeof(how)), ELOOP,
                  "openat2 NO_SYMLINKS final component");
        /* Without the flag the same symlink follows normally. */
        how.resolve = 0;
        fd = syscall(SYS_openat2, AT_FDCWD, linkpath, &how, sizeof(how));
        CHECK(fd >= 0, "openat2 symlink follows without flag");
        if (fd >= 0) close(fd);
        unlink(linkpath);
    } else {
        fail("openat2 symlink setup");
    }
    unlink(path);
    close(dirfd);
}

/* --------------------------------------------------------------------- */
/* clone3(435)                                                           */
/* --------------------------------------------------------------------- */
static volatile int clone3_child_ran;
static volatile int clone3_child_tid;

static int clone3_thread_child(void *arg) {
    (void)arg;
    clone3_child_tid = (int)syscall(SYS_gettid);
    clone3_child_ran = 1;
    return 0;
}

static volatile int clone3_clear_state;
static void clone3_clear_handler(int sig) { (void)sig; }

static int clone3_clear_child(void *arg) {
    (void)arg;
    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    if (sigaction(SIGUSR1, NULL, &sa) == 0) {
        clone3_clear_state = (sa.sa_handler == SIG_DFL) ? 1 : 2;
    }
    return 0;
}

/*
 * Raw clone3 with a new stack cannot return through glibc's generic syscall()
 * wrapper: the child's RSP is the new stack, so the wrapper's `ret` would pop
 * whatever happens to be there.  This trampoline mirrors glibc's own clone3
 * wrapper: the child calls the start routine and exits without returning.
 */
static long clone3_thread_call(struct ferrum_clone_args *args,
                               int (*fn)(void *), void *arg) {
    register long rax __asm__("rax") = SYS_clone3;
    register long rdi __asm__("rdi") = (long)args;
    register long rsi __asm__("rsi") = sizeof(*args);
    register long rdx __asm__("rdx") = (long)fn;
    register long r8 __asm__("r8") = (long)arg;
    __asm__ volatile(
        "syscall\n\t"
        "testq %%rax, %%rax\n\t"
        "jne 1f\n\t"
        "xorl %%ebp, %%ebp\n\t"
        "movq %%r8, %%rdi\n\t"
        "call *%%rdx\n\t"
        "movq %%rax, %%rdi\n\t"
        "movl $60, %%eax\n\t"
        "syscall\n"
        "1:\n\t"
        : "+a"(rax)
        : "D"(rdi), "S"(rsi), "d"(rdx), "r"(r8)
        : "rcx", "r11", "memory");
    return rax;
}

static void test_clone3(void) {
    /* Thread-like clone3 with CLONE_VM|CLONE_THREAD. */
    size_t stack_size = 64 * 1024;
    char *stack = malloc(stack_size);
    CHECK(stack != NULL, "clone3 stack alloc");
    if (stack != NULL) {
        clone3_child_ran = 0;
        clone3_child_tid = 0;
        struct ferrum_clone_args a;
        memset(&a, 0, sizeof(a));
        a.flags = F_CLONE_VM | F_CLONE_FS | F_CLONE_FILES
                | F_CLONE_SIGHAND | F_CLONE_THREAD | F_CLONE_SYSVSEM;
        a.exit_signal = 0;
        a.stack = (uint64_t)(uintptr_t)stack;
        a.stack_size = (uint64_t)stack_size;
        errno = 0;
        long r = clone3_thread_call(&a, clone3_thread_child, NULL);
        CHECK(r > 0, "clone3 thread create");
        for (int i = 0; i < 2000 && !clone3_child_ran; i++) usleep(1000);
        CHECK(clone3_child_ran == 1, "clone3 thread child ran");
        free(stack);
    }

    /* Fork-like clone3 with exit_signal=SIGCHLD. */
    struct ferrum_clone_args f;
    memset(&f, 0, sizeof(f));
    f.exit_signal = SIGCHLD;
    errno = 0;
    long pid = syscall(SYS_clone3, &f, sizeof(f));
    if (pid == 0) {
        syscall(SYS_exit, 42);
        __builtin_unreachable();
    }
    CHECK(pid > 0, "clone3 fork create");
    if (pid > 0) {
        int status = 0;
        CHECK(waitpid((pid_t)pid, &status, 0) == pid, "clone3 waitpid");
        CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 42,
              "clone3 child exit code");
    }

    /* CLONE_CLEAR_SIGHAND: a vfork-like child must start with SIG_DFL
       handlers even though the parent installed one. */
    {
        struct sigaction sa;
        memset(&sa, 0, sizeof(sa));
        sa.sa_handler = clone3_clear_handler;
        CHECK(sigaction(SIGUSR1, &sa, NULL) == 0, "install SIGUSR1 handler");
        char *cstack = malloc(stack_size);
        CHECK(cstack != NULL, "clear-sighand stack alloc");
        if (cstack != NULL) {
            struct ferrum_clone_args c;
            memset(&c, 0, sizeof(c));
            c.flags = F_CLONE_VM | F_CLONE_VFORK | F_CLONE_CLEAR_SIGHAND;
            c.stack = (uint64_t)(uintptr_t)cstack;
            c.stack_size = (uint64_t)stack_size;
            clone3_clear_state = 0;
            errno = 0;
            long cr = clone3_thread_call(&c, clone3_clear_child, NULL);
            CHECK(cr > 0, "clone3 clear-sighand create");
            CHECK(clone3_clear_state == 1,
                  "clone3 clear-sighand child got SIG_DFL");
            /* Reap the vfork-like child before later waitpid(-1) checks. */
            int cstatus = 0;
            CHECK(waitpid((pid_t)cr, &cstatus, 0) == (pid_t)cr,
                  "clone3 clear-sighand waitpid");
            CHECK(WIFEXITED(cstatus) && WEXITSTATUS(cstatus) == 0,
                  "clone3 clear-sighand child exit");
            free(cstack);
        }
        signal(SIGUSR1, SIG_DFL);
    }

    /* CLONE_CLEAR_SIGHAND is incompatible with CLONE_SIGHAND. */
    {
        struct ferrum_clone_args conflict;
        memset(&conflict, 0, sizeof(conflict));
        conflict.flags = F_CLONE_VM | F_CLONE_SIGHAND | F_CLONE_THREAD
                       | F_CLONE_CLEAR_SIGHAND;
        CHECK_ERR(syscall(SYS_clone3, &conflict, sizeof(conflict)), EINVAL,
                  "clone3 clear-sighand + sighand");
    }

    /* Validation: short size, reserved CSIGNAL bits, unknown flags,
       unsupported known fields. */
    struct ferrum_clone_args bad;
    memset(&bad, 0, sizeof(bad));
    CHECK_ERR(syscall(SYS_clone3, &bad, 32), EINVAL, "clone3 short size");
    bad.flags = SIGCHLD; /* exit signal must not live in flags */
    CHECK_ERR(syscall(SYS_clone3, &bad, sizeof(bad)), EINVAL,
              "clone3 CSIGNAL in flags");
    memset(&bad, 0, sizeof(bad));
    bad.flags = 1ULL << 63;
    CHECK_ERR(syscall(SYS_clone3, &bad, sizeof(bad)), EINVAL,
              "clone3 unknown flag");
    memset(&bad, 0, sizeof(bad));
    bad.flags = F_CLONE_VM | F_CLONE_THREAD | F_CLONE_SIGHAND | F_CLONE_FILES;
    bad.exit_signal = SIGCHLD;
    CHECK_ERR(syscall(SYS_clone3, &bad, sizeof(bad)), EINVAL,
              "clone3 thread exit_signal");
    memset(&bad, 0, sizeof(bad));
    bad.flags = F_CLONE_VM | F_CLONE_THREAD | F_CLONE_SIGHAND | F_CLONE_FILES;
    bad.stack = 0x10000;
    bad.stack_size = 0x10000;
    bad.set_tid = 0x2000;
    bad.set_tid_size = 1;
    CHECK_ERR(syscall(SYS_clone3, &bad, sizeof(bad)), EOPNOTSUPP,
              "clone3 set_tid unsupported");
}

/* clone3(CLONE_PIDFD): allocate a leader-only pidfd atomically with the
 * child, publish it in the pidfd field, and prove the returned handle drives
 * poll, pidfd_send_signal and waitid(P_PIDFD).  Also cover the Linux flag and
 * pointer rejections, and the "ignore pidfd unless requested" rule glibc
 * relies on. */
static void test_clone3_pidfd(void) {
    struct ferrum_clone_args a;
    int pfd = -1;
    int ptid = 0;

    memset(&a, 0, sizeof(a));
    a.flags = F_CLONE_PIDFD | F_CLONE_PARENT_SETTID;
    a.pidfd = (uint64_t)(uintptr_t)&pfd;
    a.parent_tid = (uint64_t)(uintptr_t)&ptid;
    a.exit_signal = SIGCHLD;
    errno = 0;
    long pid = syscall(SYS_clone3, &a, sizeof(a));
    if (pid == 0) {
        for (;;)
            syscall(SYS_getpid);
    }
    CHECK(pid > 0, "clone3 CLONE_PIDFD create");
    if (pid > 0) {
        CHECK(pfd >= 0, "clone3 CLONE_PIDFD fd value");
        CHECK(ptid == (int)pid, "clone3 CLONE_PIDFD parent_tid");
        if (pfd >= 0) {
            CHECK((fcntl(pfd, F_GETFD) & FD_CLOEXEC) != 0,
                  "clone3 pidfd CLOEXEC");
            struct pollfd p = { .fd = pfd, .events = POLLIN, .revents = 0 };
            CHECK(poll(&p, 1, 0) == 0, "clone3 pidfd not ready while live");
            errno = 0;
            long sigret = syscall(SYS_pidfd_send_signal, pfd, SIGTERM, NULL, 0);
            CHECK(sigret == 0, "clone3 pidfd_send_signal SIGTERM");
            p.revents = 0;
            CHECK(poll(&p, 1, 5000) == 1 && (p.revents & POLLIN),
                  "clone3 pidfd ready after signal");
            siginfo_t si;
            memset(&si, 0, sizeof(si));
            CHECK(waitid(P_PIDFD, (id_t)pfd, &si, WEXITED) == 0,
                  "clone3 waitid(P_PIDFD)");
            CHECK(si.si_pid == pid && si.si_code == CLD_KILLED &&
                  si.si_status == SIGTERM,
                  "clone3 waitid pid/status");
            close(pfd);
        } else {
            kill((pid_t)pid, SIGKILL);
            waitpid((pid_t)pid, NULL, 0);
        }
    }

    memset(&a, 0, sizeof(a));
    a.flags = F_CLONE_PIDFD;
    a.pidfd = 0;
    a.exit_signal = SIGCHLD;
    CHECK_ERR(syscall(SYS_clone3, &a, sizeof(a)), EFAULT,
              "clone3 CLONE_PIDFD NULL pidfd");

    memset(&a, 0, sizeof(a));
    a.flags = F_CLONE_PIDFD;
    a.pidfd = 8; /* unmapped user address */
    a.exit_signal = SIGCHLD;
    CHECK_ERR(syscall(SYS_clone3, &a, sizeof(a)), EFAULT,
              "clone3 CLONE_PIDFD unmapped pidfd");
    /* The failed copy-out must kill and reap the already-created child. */
    int wstatus = 0;
    errno = 0;
    long leaked = waitpid(-1, &wstatus, WNOHANG);
    CHECK(leaked == -1 && errno == ECHILD,
          "clone3 pidfd copy-out failure child cleanup");

    char *stack = malloc(4096);
    CHECK(stack != NULL, "clone3 pidfd thread stack");
    if (stack != NULL) {
        memset(&a, 0, sizeof(a));
        a.flags = F_CLONE_PIDFD | F_CLONE_VM | F_CLONE_THREAD |
                  F_CLONE_SIGHAND | F_CLONE_FILES;
        a.pidfd = (uint64_t)(uintptr_t)&pfd;
        a.stack = (uint64_t)(uintptr_t)stack;
        a.stack_size = 4096;
        CHECK_ERR(syscall(SYS_clone3, &a, sizeof(a)), EINVAL,
                  "clone3 CLONE_PIDFD|CLONE_THREAD");
        free(stack);
    }

    memset(&a, 0, sizeof(a));
    a.flags = F_CLONE_PIDFD | F_CLONE_PARENT_SETTID;
    a.pidfd = (uint64_t)(uintptr_t)&pfd;
    a.parent_tid = (uint64_t)(uintptr_t)&pfd; /* same destination */
    a.exit_signal = SIGCHLD;
    CHECK_ERR(syscall(SYS_clone3, &a, sizeof(a)), EINVAL,
              "clone3 CLONE_PIDFD same result pointer");

    int sentinel = 0x5a5a;
    int ignored = sentinel;
    memset(&a, 0, sizeof(a));
    a.pidfd = (uint64_t)(uintptr_t)&ignored;
    a.exit_signal = SIGCHLD;
    pid = syscall(SYS_clone3, &a, sizeof(a));
    if (pid == 0)
        syscall(SYS_exit, 0);
    CHECK(pid > 0, "clone3 pidfd field without flag");
    if (pid > 0) {
        int status = 0;
        CHECK(waitpid((pid_t)pid, &status, 0) == pid,
              "clone3 ignored pidfd waitpid");
        CHECK(ignored == sentinel, "clone3 ignored pidfd unchanged");
    }
    printf("CLONE3-PIDFD-OK\n");
}

/* --------------------------------------------------------------------- */
/* pidfd_getfd(438)                                                      */
/* --------------------------------------------------------------------- */
static void test_pidfd_getfd(void) {
    char path[128];
    snprintf(path, sizeof(path), "/tmp/modern-pidfd-getfd");
    const char *text = "pidfd-getfd-ok";
    CHECK(write_text(path, text) == 0, "pidfd_getfd create file");

    int fd = open(path, O_RDONLY);
    CHECK(fd >= 0, "pidfd_getfd source open");
    if (fd < 0) return;

    int pidfd = (int)syscall(SYS_pidfd_open, getpid(), 0);
    CHECK(pidfd >= 0, "pidfd_open self");
    if (pidfd >= 0) {
        int dupfd = (int)syscall(SYS_pidfd_getfd, pidfd, fd, 0);
        CHECK(dupfd >= 0, "pidfd_getfd self");
        if (dupfd >= 0) {
            char buf[32] = {0};
            ssize_t n = pread(dupfd, buf, sizeof(buf) - 1, 0);
            CHECK(n == (ssize_t)strlen(text) &&
                  memcmp(buf, text, strlen(text)) == 0,
                  "pidfd_getfd duplicated content");
            CHECK((fcntl(dupfd, F_GETFD) & FD_CLOEXEC) != 0,
                  "pidfd_getfd duplicate is CLOEXEC");
            close(dupfd);
        }
        CHECK_ERR(syscall(SYS_pidfd_getfd, pidfd, fd, 1), EINVAL,
                  "pidfd_getfd flags");
        CHECK_ERR(syscall(SYS_pidfd_getfd, pidfd, 9999, 0), EBADF,
                  "pidfd_getfd bad target fd");
        CHECK_ERR(syscall(SYS_pidfd_getfd, -1, fd, 0), EBADF,
                  "pidfd_getfd bad pidfd");
        /* Linux pidfd_getfd: a non-pidfd descriptor is EBADF. */
        CHECK_ERR(syscall(SYS_pidfd_getfd, fd, fd, 0), EBADF,
                  "pidfd_getfd non-pidfd");
        close(pidfd);
    }
    close(fd);
    unlink(path);
}

/* --------------------------------------------------------------------- */
/* epoll level readiness, edge transitions and one-shot re-arming        */
/* --------------------------------------------------------------------- */
static void test_epoll_level(void) {
    int p[2];
    CHECK(pipe(p) == 0, "epoll pipe");
    if (p[0] < 0) return;
    char byte = 'a';
    char got = 0;

    /* Edge-triggered: one delivery per readiness transition, no repeat while
       the pipe remains readable, and a new delivery after a drain. */
    int ep = epoll_create1(0);
    CHECK(ep >= 0, "epoll_create1");
    if (ep >= 0) {
        struct epoll_event ev;
        memset(&ev, 0, sizeof(ev));
        ev.events = EPOLLIN | EPOLLET;
        ev.data.u64 = 0x1234;
        CHECK(epoll_ctl(ep, EPOLL_CTL_ADD, p[0], &ev) == 0,
              "EPOLLET add");
        byte = 'e';
        CHECK(write(p[1], &byte, 1) == 1, "EPOLLET write");
        int n = epoll_wait(ep, &ev, 1, 500);
        CHECK(n == 1 && ev.data.u64 == 0x1234 && (ev.events & EPOLLIN),
              "EPOLLET first readiness");
        n = epoll_wait(ep, &ev, 1, 150);
        CHECK(n == 0, "EPOLLET does not repeat while unread");
        CHECK(read(p[0], &got, 1) == 1 && got == 'e', "EPOLLET drain");
        n = epoll_wait(ep, &ev, 1, 100);
        CHECK(n == 0, "EPOLLET observes not-ready");
        byte = 'f';
        CHECK(write(p[1], &byte, 1) == 1, "EPOLLET second write");
        n = epoll_wait(ep, &ev, 1, 500);
        CHECK(n == 1 && (ev.events & EPOLLIN), "EPOLLET second edge");
        CHECK(read(p[0], &got, 1) == 1 && got == 'f', "EPOLLET second drain");
        close(ep);
    }

    /* Level-triggered readiness repeats while the pipe has data. */
    int ep2 = epoll_create1(0);
    if (ep2 >= 0) {
        struct epoll_event ev;
        memset(&ev, 0, sizeof(ev));
        ev.events = EPOLLIN;
        ev.data.u64 = 0x5678;
        CHECK(epoll_ctl(ep2, EPOLL_CTL_ADD, p[0], &ev) == 0,
              "epoll_ctl ADD level");
        byte = 'c';
        CHECK(write(p[1], &byte, 1) == 1, "epoll level write");
        int n = epoll_wait(ep2, &ev, 1, 500);
        CHECK(n == 1 && ev.data.u64 == 0x5678 && (ev.events & EPOLLIN),
              "level first readiness");
        n = epoll_wait(ep2, &ev, 1, 500);
        CHECK(n == 1, "level repeats while unread");
        CHECK(read(p[0], &got, 1) == 1 && got == 'c', "epoll level drain");
        close(ep2);
    }

    /* One-shot: one delivery, disabled until EPOLL_CTL_MOD re-arms it. */
    int ep3 = epoll_create1(0);
    if (ep3 >= 0) {
        struct epoll_event ev;
        memset(&ev, 0, sizeof(ev));
        ev.events = EPOLLIN | EPOLLONESHOT;
        ev.data.u64 = 0x9abc;
        CHECK(epoll_ctl(ep3, EPOLL_CTL_ADD, p[0], &ev) == 0,
              "EPOLLONESHOT add");
        byte = 'o';
        CHECK(write(p[1], &byte, 1) == 1, "EPOLLONESHOT write");
        int n = epoll_wait(ep3, &ev, 1, 500);
        CHECK(n == 1 && ev.data.u64 == 0x9abc && (ev.events & EPOLLIN),
              "EPOLLONESHOT first readiness");
        n = epoll_wait(ep3, &ev, 1, 150);
        CHECK(n == 0, "EPOLLONESHOT disarmed");
        CHECK(epoll_ctl(ep3, EPOLL_CTL_MOD, p[0], &ev) == 0,
              "EPOLLONESHOT re-arm");
        n = epoll_wait(ep3, &ev, 1, 500);
        CHECK(n == 1 && (ev.events & EPOLLIN),
              "EPOLLONESHOT re-armed readiness");
        CHECK(read(p[0], &got, 1) == 1 && got == 'o', "EPOLLONESHOT drain");
        close(ep3);
    }

    /* EPOLLEXCLUSIVE requires cross-waiter wakeup semantics this single-BSP
       polling epoll does not implement; the kernel must say so. */
    int ep4 = epoll_create1(0);
    if (ep4 >= 0) {
        struct epoll_event ev;
        memset(&ev, 0, sizeof(ev));
        ev.events = EPOLLIN | EPOLLEXCLUSIVE;
        CHECK_ERR(epoll_ctl(ep4, EPOLL_CTL_ADD, p[0], &ev), EOPNOTSUPP,
                  "EPOLLEXCLUSIVE unsupported");
        close(ep4);
    }
    close(p[0]);
    close(p[1]);
}

/* O_PATH: path-only descriptors used by container/toolkit code. */
static void test_open_path(void) {
    const char *file = "/tmp/o-path-probe";
    unlink(file);
    if (write_text(file, "path-only") != 0) {
        fail("O_PATH setup");
        return;
    }

    int fd = open(file, O_PATH | O_CLOEXEC);
    CHECK(fd >= 0, "O_PATH regular file open");
    if (fd >= 0) {
        struct stat st;
        char c;
        CHECK(fstat(fd, &st) == 0 && S_ISREG(st.st_mode),
              "O_PATH regular fstat");
        CHECK_ERR(read(fd, &c, 1), EBADF, "O_PATH regular read EBADF");
        CHECK_ERR(write(fd, "x", 1), EBADF, "O_PATH regular write EBADF");
        CHECK_ERR(fchmod(fd, 0600), EBADF, "O_PATH fchmod EBADF");
        close(fd);
    }

    int dfd = open("/tmp", O_PATH | O_DIRECTORY);
    CHECK(dfd >= 0, "O_PATH directory open");
    if (dfd >= 0) {
        struct stat st;
        CHECK(fstat(dfd, &st) == 0 && S_ISDIR(st.st_mode),
              "O_PATH directory fstat");
        int f = openat(dfd, "o-path-probe", O_RDONLY);
        CHECK(f >= 0, "O_PATH dirfd openat");
        if (f >= 0) {
            char buf[16] = {0};
            CHECK(read(f, buf, sizeof(buf)) == 9 &&
                      memcmp(buf, "path-only", 9) == 0,
                  "O_PATH dirfd openat read");
            close(f);
        }
        close(dfd);
    }
    unlink(file);
}

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    printf("MODERN-PROBE start\n");
    test_signalfd();
    test_openat2();
    test_open_path();
    test_clone3();
    test_clone3_pidfd();
    test_pidfd_getfd();
    test_epoll_level();
    if (failures != 0) {
        printf("MODERN-FAILED failures=%d\n", failures);
        return 1;
    }
    printf("SIGNALFD-OK\n");
    printf("OPENAT2-OK\n");
    printf("CLONE3-OK\n");
    printf("PIDFD-GETFD-OK\n");
    printf("EPOLL-OK\n");
    printf("MODERN-OK\n");
    return 0;
}
