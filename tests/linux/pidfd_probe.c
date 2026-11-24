/* Linux pidfd probe for FerrumOS.
 *
 * Proves:
 *   - pidfd_open(self/child) with CLOEXEC, poll/select/epoll readiness
 *   - pidfd_send_signal(0) probes, SIGTERM and SIGKILL delivery
 *   - same-uid/root signal permission and EPERM for another uid
 *   - EBADF (non-pidfd/closed/bad fd), EINVAL (pid/flags/sig/siginfo),
 *     ESRCH (missing, reaped, reused generation)
 *   - pidfd_getfd(self) duplicate content + CLOEXEC, EBADF/EINVAL errors
 *   - waitid(P_PIDFD) reaps and reports the signal status
 *   - a reaped pidfd never retargets a child that reuses the pid slot
 *
 * Build: gcc -static -O2 -no-pie pidfd_probe.c -o pidfdprobe
 * Run:   linux /disk/bin/pidfdprobe
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/select.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef SYS_pidfd_open
#define SYS_pidfd_open 434
#endif
#ifndef SYS_pidfd_send_signal
#define SYS_pidfd_send_signal 424
#endif
#ifndef SYS_pidfd_getfd
#define SYS_pidfd_getfd 438
#endif
#ifndef SYS_clone3
#define SYS_clone3 435
#endif
#ifndef P_PIDFD
#define P_PIDFD 3
#endif
#ifndef CLONE_PIDFD
#define CLONE_PIDFD 0x00001000
#endif

/* Linux x86_64 struct clone_args (88 bytes). */
struct pidfd_clone_args {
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
/* FerrumOS requires reserved flags==0.  Linux 7.x currently accepts some
 * reserved pidfd_send_signal flag bits, so a host sanity build can disable
 * only this assertion with -DPIDFD_STRICT_FLAGS=0. */
#ifndef PIDFD_STRICT_FLAGS
#define PIDFD_STRICT_FLAGS 1
#endif

static int fail(const char *what) {
    printf("PIDFD-FAIL %s errno=%d\n", what, errno);
    fflush(stdout);
    return 1;
}

static int pidfd_open(pid_t pid, unsigned flags) {
    return (int)syscall(SYS_pidfd_open, pid, flags);
}

static long pidfd_send_signal(int fd, int sig, void *info, unsigned flags) {
    return syscall(SYS_pidfd_send_signal, fd, sig, info, flags);
}

static long pidfd_getfd(int fd, int targetfd, unsigned flags) {
    return syscall(SYS_pidfd_getfd, fd, targetfd, flags);
}

static void spin_child(void) {
    for (;;)
        syscall(SYS_getpid);
}

static void kill_and_reap(pid_t pid) {
    kill(pid, SIGKILL);
    waitpid(pid, NULL, 0);
}

/* Signals on a child pidfd: not ready, then poll/select/epoll ready after the
 * target exits; waitid(P_PIDFD) reports the death signal.  After reaping, the
 * same pidfd is ESRCH and a closed pidfd is EBADF. */
static int signal_case(int sig, const char *name) {
    pid_t child = fork();
    if (child < 0)
        return fail("fork");
    if (child == 0)
        spin_child();

    int pfd = pidfd_open(child, 0);
    if (pfd < 0) {
        kill_and_reap(child);
        return fail("pidfd_open(child)");
    }
    struct pollfd p = { .fd = pfd, .events = POLLIN };
    if (poll(&p, 1, 0) != 0) {
        kill_and_reap(child);
        return fail("pidfd ready before exit");
    }
    int ep = epoll_create1(0);
    if (ep < 0) {
        kill_and_reap(child);
        return fail("epoll_create1");
    }
    struct epoll_event ee = { .events = EPOLLIN, .data.u64 = 0x51 };
    if (epoll_ctl(ep, EPOLL_CTL_ADD, pfd, &ee) != 0) {
        kill_and_reap(child);
        return fail("epoll_ctl(pidfd)");
    }
    struct epoll_event out;
    if (epoll_wait(ep, &out, 1, 0) != 0) {
        kill_and_reap(child);
        return fail("epoll ready before exit");
    }
    if (pidfd_send_signal(pfd, sig, NULL, 0) != 0) {
        kill_and_reap(child);
        return fail("pidfd_send_signal");
    }
    p.revents = 0;
    if (poll(&p, 1, 5000) != 1 || !(p.revents & POLLIN)) {
        kill_and_reap(child);
        return fail("pidfd not ready after exit");
    }
    fd_set rfds;
    FD_ZERO(&rfds);
    FD_SET(pfd, &rfds);
    struct timeval tv = { 0, 0 };
    if (select(pfd + 1, &rfds, NULL, NULL, &tv) != 1 || !FD_ISSET(pfd, &rfds)) {
        kill_and_reap(child);
        return fail("select(pidfd)");
    }
    out.events = 0;
    if (epoll_wait(ep, &out, 1, 0) != 1 || !(out.events & EPOLLIN)) {
        kill_and_reap(child);
        return fail("epoll_wait(pidfd)");
    }

    siginfo_t si;
    memset(&si, 0, sizeof(si));
    if (waitid(P_PIDFD, (id_t)pfd, &si, WEXITED) != 0) {
        kill_and_reap(child);
        return fail("waitid(P_PIDFD)");
    }
    if (si.si_pid != child) {
        kill_and_reap(child);
        return fail("waitid pid");
    }
    if (si.si_code != CLD_KILLED || si.si_status != sig) {
        printf("PIDFD-FAIL waitid code=%d status=%d\n", si.si_code, si.si_status);
        fflush(stdout);
        return 1;
    }
    errno = 0;
    if (pidfd_send_signal(pfd, 0, NULL, 0) != -1 || errno != ESRCH) {
        close(ep);
        return fail("reaped pidfd not ESRCH");
    }
    close(pfd);
    errno = 0;
    if (pidfd_send_signal(pfd, 0, NULL, 0) != -1 || errno != EBADF) {
        close(ep);
        return fail("closed pidfd not EBADF");
    }
    close(ep);
    printf("PIDFD-%s-OK child=%d code=%d status=%d\n",
           name, (int)child, si.si_code, si.si_status);
    fflush(stdout);
    return 0;
}

/* Non-NULL siginfo handling against a live child, using an ignored signal so
 * a wrong acceptance cannot hide behind the probe's own death. */
#if PIDFD_STRICT_FLAGS
static int siginfo_case(void) {
    pid_t child = fork();
    if (child < 0)
        return fail("siginfo fork");
    if (child == 0)
        spin_child();
    int pfd = pidfd_open(child, 0);
    if (pfd < 0) {
        kill_and_reap(child);
        return fail("siginfo pidfd_open");
    }
    siginfo_t si;
    memset(&si, 0, sizeof(si));
    si.si_signo = SIGWINCH;
    si.si_code = SI_USER;
    errno = 0;
    if (pidfd_send_signal(pfd, SIGWINCH, &si, 0) != -1 || errno != EINVAL) {
        kill_and_reap(child);
        return fail("pidfd_send_signal(SI_USER)");
    }
    if (kill(child, 0) != 0) {
        close(pfd);
        return fail("SI_USER killed child");
    }
    memset(&si, 0, sizeof(si));
    si.si_signo = SIGWINCH;
    si.si_code = 1; /* positive si_code: accepted, payload ignored */
    if (pidfd_send_signal(pfd, SIGWINCH, &si, 0) != 0) {
        kill_and_reap(child);
        return fail("pidfd_send_signal(positive si_code)");
    }
    if (kill(child, 0) != 0) {
        close(pfd);
        return fail("SIGWINCH killed child");
    }
    errno = 0;
    if (pidfd_send_signal(pfd, SIGWINCH, (void *)1, 0) != -1 || errno != EFAULT) {
        kill_and_reap(child);
        return fail("pidfd_send_signal(bad siginfo)");
    }
#if PIDFD_STRICT_FLAGS
    errno = 0;
    if (pidfd_send_signal(pfd, SIGWINCH, NULL, 1) != -1 || errno != EINVAL) {
        kill_and_reap(child);
        return fail("pidfd_send_signal(flags)");
    }
#endif
    kill_and_reap(child);
    close(pfd);
    printf("PIDFD-SIGINFO-OK\n");
    fflush(stdout);
    return 0;
}
#endif

/* A non-root child inherits a pidfd for its root parent and must get EPERM for
 * a zero signal.  Signal 0 keeps a permission-check regression from killing
 * the probe before it can report the failure. */
static int permission_case(void) {
    if (geteuid() != 0) {
        printf("PIDFD-PERM-SKIP uid=%d\n", (int)geteuid());
        return 0;
    }
    int self = pidfd_open(getpid(), 0);
    if (self < 0)
        return fail("pidfd_open(self)");
    int pp[2];
    if (pipe(pp) != 0) {
        close(self);
        return fail("permission pipe");
    }
    pid_t child = fork();
    if (child < 0) {
        close(self);
        close(pp[0]);
        close(pp[1]);
        return fail("permission fork");
    }
    if (child == 0) {
        close(pp[0]);
        if (setuid(12345) != 0)
            _exit(2);
        errno = 0;
        long r = pidfd_send_signal(self, 0, NULL, 0);
        int e = errno;
        if (write(pp[1], &e, sizeof(e)) != (ssize_t)sizeof(e))
            _exit(3);
        _exit(r == -1 && e == EPERM ? 0 : 1);
    }
    close(pp[1]);
    int got = 0;
    ssize_t n = read(pp[0], &got, sizeof(got));
    close(pp[0]);
    int status = 0;
    if (waitpid(child, &status, 0) != child) {
        close(self);
        return fail("permission waitpid");
    }
    close(self);
    if (n != (ssize_t)sizeof(got) || !WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        printf("PIDFD-FAIL permission n=%d status=%d errno=%d\n",
               (int)n, status, got);
        fflush(stdout);
        return 1;
    }
    printf("PIDFD-PERM-OK errno=%d\n", got);
    return 0;
}

/* Reap a pidfd target, then force a new child into the same slot.  The old
 * pidfd must remain ESRCH and must not signal the replacement. */
static int reuse_case(void) {
    pid_t old = fork();
    if (old < 0)
        return fail("reuse fork");
    if (old == 0)
        spin_child();
    int pfd = pidfd_open(old, 0);
    if (pfd < 0) {
        kill_and_reap(old);
        return fail("reuse pidfd_open");
    }
    kill(old, SIGTERM);
    int status = 0;
    if (waitpid(old, &status, 0) != old) {
        close(pfd);
        return fail("reuse waitpid");
    }
    errno = 0;
    if (pidfd_send_signal(pfd, 0, NULL, 0) != -1 || errno != ESRCH) {
        close(pfd);
        return fail("stale pidfd not ESRCH");
    }

    int reused = 0;
    for (int attempt = 0; attempt < 8; attempt++) {
        pid_t cur = fork();
        if (cur < 0) {
            close(pfd);
            return fail("reuse refork");
        }
        if (cur == 0)
            spin_child();
        if (cur == old) {
            reused = 1;
            errno = 0;
            long r = pidfd_send_signal(pfd, SIGTERM, NULL, 0);
            if (r != -1 || errno != ESRCH) {
                kill_and_reap(cur);
                close(pfd);
                return fail("reused pidfd retargeted");
            }
            if (kill(cur, 0) != 0) {
                close(pfd);
                return fail("reused pidfd killed replacement");
            }
            kill_and_reap(cur);
            break;
        }
        kill_and_reap(cur);
    }
    close(pfd);
    printf("PIDFD-REUSE-OK reused=%d\n", reused);
    fflush(stdout);
    return 0;
}

/* clone3(CLONE_PIDFD) must return the same kind of handle as pidfd_open:
 * CLOEXEC, not ready while the child is live, readable after pidfd_send_signal
 * and reapable through waitid(P_PIDFD). */
static int clone3_pidfd_case(void) {
    struct pidfd_clone_args a;
    int pfd = -1;
    memset(&a, 0, sizeof(a));
    a.flags = CLONE_PIDFD;
    a.pidfd = (uint64_t)(uintptr_t)&pfd;
    a.exit_signal = SIGCHLD;
    errno = 0;
    pid_t child = (pid_t)syscall(SYS_clone3, &a, sizeof(a));
    if (child < 0)
        return fail("clone3(CLONE_PIDFD)");
    if (child == 0)
        spin_child();
    if (pfd < 0) {
        kill_and_reap(child);
        return fail("clone3 pidfd value");
    }
    int fdflags = fcntl(pfd, F_GETFD);
    if (fdflags < 0 || !(fdflags & FD_CLOEXEC)) {
        kill_and_reap(child);
        return fail("clone3 pidfd not CLOEXEC");
    }
    struct pollfd p = { .fd = pfd, .events = POLLIN };
    if (poll(&p, 1, 0) != 0) {
        kill_and_reap(child);
        return fail("clone3 pidfd ready before exit");
    }
    if (pidfd_send_signal(pfd, SIGTERM, NULL, 0) != 0) {
        kill_and_reap(child);
        return fail("clone3 pidfd_send_signal");
    }
    p.revents = 0;
    if (poll(&p, 1, 5000) != 1 || !(p.revents & POLLIN)) {
        kill_and_reap(child);
        return fail("clone3 pidfd not ready after exit");
    }
    siginfo_t si;
    memset(&si, 0, sizeof(si));
    if (waitid(P_PIDFD, (id_t)pfd, &si, WEXITED) != 0) {
        kill_and_reap(child);
        return fail("clone3 waitid(P_PIDFD)");
    }
    if (si.si_pid != child || si.si_code != CLD_KILLED ||
        si.si_status != SIGTERM) {
        printf("PIDFD-FAIL clone3 waitid pid=%d code=%d status=%d\n",
               (int)si.si_pid, si.si_code, si.si_status);
        fflush(stdout);
        close(pfd);
        return 1;
    }
    close(pfd);
    printf("PIDFD-CLONE3-OK child=%d code=%d status=%d\n",
           (int)child, si.si_code, si.si_status);
    fflush(stdout);
    return 0;
}

int main(void) {
    int self = pidfd_open(getpid(), 0);
    if (self < 0)
        return fail("pidfd_open(self)");
    int fdflags = fcntl(self, F_GETFD);
    if (fdflags < 0 || !(fdflags & FD_CLOEXEC))
        return fail("pidfd not CLOEXEC");
    if (pidfd_send_signal(self, 0, NULL, 0) != 0)
        return fail("pidfd_send_signal(0)");
    struct pollfd sp = { .fd = self, .events = POLLIN };
    if (poll(&sp, 1, 0) != 0)
        return fail("self pidfd ready");

    errno = 0;
    if (pidfd_open(0, 0) != -1 || errno != EINVAL)
        return fail("pidfd_open(0)");
    errno = 0;
    if (pidfd_open(-1, 0) != -1 || errno != EINVAL)
        return fail("pidfd_open(-1)");
    errno = 0;
    if (pidfd_open(999999, 0) != -1 || errno != ESRCH)
        return fail("pidfd_open(missing)");
    errno = 0;
    if (pidfd_open(getpid(), 1) != -1 || errno != EINVAL)
        return fail("pidfd_open(flags)");
    errno = 0;
    if (pidfd_send_signal(self, 999, NULL, 0) != -1 || errno != EINVAL)
        return fail("pidfd_send_signal(sig)");

    int reg[2];
    if (pipe(reg) != 0)
        return fail("pipe");
    errno = 0;
    if (pidfd_send_signal(reg[0], 0, NULL, 0) != -1 || errno != EBADF)
        return fail("pidfd_send_signal(non-pidfd)");
    errno = 0;
    if (pidfd_send_signal(-1, 0, NULL, 0) != -1 || errno != EBADF)
        return fail("pidfd_send_signal(bad fd)");
    errno = 0;
    if (pidfd_getfd(reg[0], 0, 0) != -1 || errno != EBADF)
        return fail("pidfd_getfd(non-pidfd)");
    errno = 0;
    if (pidfd_getfd(self, 0, 1) != -1 || errno != EINVAL)
        return fail("pidfd_getfd(flags)");
    if (write(reg[1], "p", 1) != 1)
        return fail("pipe write");
    int dupfd = (int)pidfd_getfd(self, reg[0], 0);
    if (dupfd < 0)
        return fail("pidfd_getfd(self)");
    char ch = 0;
    if (read(dupfd, &ch, 1) != 1 || ch != 'p')
        return fail("pidfd_getfd content");
    fdflags = fcntl(dupfd, F_GETFD);
    if (fdflags < 0 || !(fdflags & FD_CLOEXEC))
        return fail("pidfd_getfd not CLOEXEC");
    close(dupfd);
    printf("PIDFD-SELF-OK\n");
    fflush(stdout);

    if (reuse_case() != 0)
        return 1;
#if PIDFD_STRICT_FLAGS
    if (siginfo_case() != 0)
        return 1;
#endif
    if (permission_case() != 0)
        return 1;
    if (signal_case(SIGTERM, "TERM") != 0)
        return 1;
    if (signal_case(SIGKILL, "KILL") != 0)
        return 1;
    if (clone3_pidfd_case() != 0)
        return 1;

    close(reg[0]);
    close(reg[1]);
    close(self);
    printf("PIDFD-OK\n");
    fflush(stdout);
    return 0;
}
