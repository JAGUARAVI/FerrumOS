/* Linux pidfd probe for FerrumOS.
 *
 * Proves:
 *   - pidfd_open(pid, 0) and CLOEXEC
 *   - pidfd_send_signal(fd, 0) probe and real SIGTERM
 *   - invalid pid/flags return ESRCH/EINVAL
 *   - pidfd poll readiness after the target exits
 *   - waitid(P_PIDFD) reaps and reports the signal status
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
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef SYS_pidfd_open
#define SYS_pidfd_open 434
#endif
#ifndef SYS_pidfd_send_signal
#define SYS_pidfd_send_signal 424
#endif
#ifndef P_PIDFD
#define P_PIDFD 3
#endif

static int fail(const char *what) {
    printf("PIDFD-FAIL %s errno=%d\n", what, errno);
    fflush(stdout);
    return 1;
}

int main(void) {
    int self = (int)syscall(SYS_pidfd_open, getpid(), 0);
    if (self < 0)
        return fail("pidfd_open(self)");
    int fdflags = fcntl(self, F_GETFD);
    if (fdflags < 0 || !(fdflags & FD_CLOEXEC))
        return fail("pidfd not CLOEXEC");
    if (syscall(SYS_pidfd_send_signal, self, 0, NULL, 0) != 0)
        return fail("pidfd_send_signal(0)");

    errno = 0;
    if (syscall(SYS_pidfd_open, 0, 0) != -1 || errno != EINVAL)
        return fail("pidfd_open(0)");
    errno = 0;
    if (syscall(SYS_pidfd_open, 999999, 0) != -1 || errno != ESRCH)
        return fail("pidfd_open(missing)");
    errno = 0;
    if (syscall(SYS_pidfd_open, getpid(), 1) != -1 || errno != EINVAL)
        return fail("pidfd_open(flags)");
    errno = 0;
    if (syscall(SYS_pidfd_send_signal, self, 0, (void *)1, 0) != -1
        || errno != EINVAL)
        return fail("pidfd_send_signal(siginfo)");
    printf("PIDFD-SELF-OK\n");
    fflush(stdout);

    pid_t child = fork();
    if (child < 0)
        return fail("fork");
    if (child == 0) {
        for (;;)
            syscall(SYS_getpid);
    }

    int pfd = (int)syscall(SYS_pidfd_open, child, 0);
    if (pfd < 0) {
        kill(child, SIGKILL);
        return fail("pidfd_open(child)");
    }
    struct pollfd p = { .fd = pfd, .events = POLLIN };
    if (poll(&p, 1, 0) != 0) {
        kill(child, SIGKILL);
        return fail("pidfd ready before exit");
    }
    if (syscall(SYS_pidfd_send_signal, pfd, SIGTERM, NULL, 0) != 0) {
        kill(child, SIGKILL);
        return fail("pidfd_send_signal(SIGTERM)");
    }
    int pr = poll(&p, 1, 5000);
    if (pr != 1 || !(p.revents & POLLIN)) {
        kill(child, SIGKILL);
        return fail("pidfd not ready after exit");
    }

    siginfo_t si;
    memset(&si, 0, sizeof(si));
    if (waitid(P_PIDFD, (id_t)pfd, &si, WEXITED) != 0) {
        kill(child, SIGKILL);
        return fail("waitid(P_PIDFD)");
    }
    if (si.si_pid != child)
        return fail("waitid pid");
    if (si.si_code != CLD_KILLED || si.si_status != SIGTERM) {
        printf("PIDFD-FAIL waitid code=%d status=%d\n", si.si_code, si.si_status);
        fflush(stdout);
        return 1;
    }
    close(pfd);
    close(self);
    printf("PIDFD-OK child=%d code=%d status=%d\n",
           (int)child, si.si_code, si.si_status);
    fflush(stdout);
    return 0;
}
