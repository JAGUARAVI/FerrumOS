/*
 * Process-control Linux ABI probe: real siginfo queueing and timeouts,
 * pause/sigsuspend, tkill/tgsigqueueinfo, a coherent ptrace stop/continue
 * subset, robust futex lists, kcmp, sched_setattr/getattr, personality,
 * process_madvise/process_mrelease and the futex2 syscalls.
 *
 * All calls use raw syscall numbers; the probe is a static ET_EXEC and is
 * also re-exec'd by its own TRACEME/exec test.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <asm/ldt.h>
#include <linux/futex.h>
#include <poll.h>
#include <signal.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/ptrace.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/uio.h>
#include <sys/user.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#ifndef KCMP_FILE
#define KCMP_FILE 0
#define KCMP_VM 1
#define KCMP_FILES 2
#define KCMP_FS 3
#define KCMP_SIGHAND 4
#define KCMP_IO 5
#define KCMP_SYSVSEM 6
#define KCMP_EPOLL_TFD 7
#endif

struct sched_attr {
    uint32_t size;
    uint32_t sched_policy;
    uint64_t sched_flags;
    int32_t sched_nice;
    uint32_t sched_priority;
    uint64_t sched_runtime;
    uint64_t sched_deadline;
    uint64_t sched_period;
    uint32_t sched_util_min;
    uint32_t sched_util_max;
};

static int failures;
static int checks;

static void check(int ok, const char *name) {
    checks++;
    if (!ok) {
        failures++;
        printf("PROCABI-FAIL %s (errno=%d %s)\n", name, errno,
               strerror(errno));
        fflush(stdout);
    }
    errno = 0;
}

/* Replace the signal mask with exactly `set`. */
static void set_mask(sigset_t *set) {
    syscall(SYS_rt_sigprocmask, SIG_SETMASK, set, NULL, 8);
}

static volatile sig_atomic_t usr1_count;
static volatile sig_atomic_t last_usr2;
static siginfo_t last_si;
static volatile sig_atomic_t last_pause_errno;

static void si_handler(int sig, siginfo_t *si, void *uc) {
    (void)uc;
    if (sig == SIGUSR1) {
        usr1_count++;
        last_si = *si;
    }
}

static void usr2_handler(int sig) {
    last_usr2 = sig;
}

static void install_si_handler(int sig) {
    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_sigaction = si_handler;
    sa.sa_flags = SA_SIGINFO;
    sigemptyset(&sa.sa_mask);
    sigaction(sig, &sa, NULL);
}

static void install_plain_handler(int sig, void (*fn)(int)) {
    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = fn;
    sa.sa_flags = 0;
    sigemptyset(&sa.sa_mask);
    sigaction(sig, &sa, NULL);
}

static pid_t wait_timeout(pid_t pid, int *st, int ms, int options) {
    while (ms > 0) {
        pid_t r = waitpid(pid, st, options | WNOHANG);
        if (r == pid || (r < 0 && errno == ECHILD)) {
            return r;
        }
        usleep(20000);
        ms -= 20;
    }
    return 0;
}

static int read_timeout(int fd, void *buf, size_t n, int ms) {
    while (ms > 0) {
        struct pollfd p;
        p.fd = fd;
        p.events = POLLIN;
        p.revents = 0;
        int r = poll(&p, 1, 50);
        if (r > 0) {
            return read(fd, buf, n);
        }
        if (r < 0 && errno != EINTR) {
            return -1;
        }
        ms -= 50;
    }
    return -2;
}

/* ------------------------------------------------------------------ */
/* Signals: siginfo queue, rt_sigtimedwait, rt_sigsuspend, pause      */
/* ------------------------------------------------------------------ */

static void test_signal_queue(void) {
    printf("PROCABI-PHASE signals\n");
    fflush(stdout);
    sigset_t pending;
    siginfo_t si, out;
    struct timespec zero = {0, 0};
    sigset_t set;
    long r;

    install_si_handler(SIGUSR1);
    sigemptyset(&set);
    sigaddset(&set, SIGUSR1);
    set_mask(&set);

    memset(&si, 0, sizeof(si));
    si.si_signo = SIGUSR1;
    si.si_code = SI_QUEUE;
    si.si_pid = getpid();
    si.si_uid = getuid();
    si.si_value.sival_int = 0x1234abcd;
    errno = 0;
    r = syscall(SYS_rt_sigqueueinfo, getpid(), SIGUSR1, &si);
    check(r == 0, "rt_sigqueueinfo self");

    memset(&pending, 0, sizeof(pending));
    errno = 0;
    r = syscall(SYS_rt_sigpending, &pending, 8);
    check(r == 0 && sigismember(&pending, SIGUSR1) == 1,
          "rt_sigpending contains blocked queued signal");

    memset(&out, 0, sizeof(out));
    errno = 0;
    r = syscall(SYS_rt_sigtimedwait, &set, &out, &zero, 8);
    check(r == SIGUSR1, "rt_sigtimedwait dequeues");
    check(out.si_signo == SIGUSR1 && out.si_code == SI_QUEUE &&
              out.si_value.sival_int == 0x1234abcd,
          "rt_sigtimedwait siginfo payload");
    check(out.si_pid == getpid(), "rt_sigtimedwait siginfo sender pid");

    errno = 0;
    r = syscall(SYS_rt_sigtimedwait, &set, &out, &zero, 8);
    check(r == -1 && errno == EAGAIN, "rt_sigtimedwait empty -> EAGAIN");

    errno = 0;
    r = syscall(SYS_rt_sigtimedwait, &set, &out, &zero, 4);
    check(r == -1 && errno == EINVAL, "rt_sigtimedwait sigsetsize EINVAL");

    errno = 0;
    r = syscall(SYS_rt_sigpending, &pending, 16);
    check(r == -1 && errno == EINVAL, "rt_sigpending oversized set EINVAL");

    /* Real-time signals queue separately and preserve order. */
    sigemptyset(&set);
    sigaddset(&set, SIGRTMIN);
    sigaddset(&set, SIGRTMIN + 1);
    set_mask(&set);
    memset(&si, 0, sizeof(si));
    si.si_code = SI_QUEUE;
    si.si_value.sival_int = 11;
    check(syscall(SYS_rt_sigqueueinfo, getpid(), SIGRTMIN, &si) == 0,
          "queue RT signal 1");
    si.si_value.sival_int = 22;
    check(syscall(SYS_rt_sigqueueinfo, getpid(), SIGRTMIN + 1, &si) == 0,
          "queue RT signal 2");
    memset(&out, 0, sizeof(out));
    r = syscall(SYS_rt_sigtimedwait, &set, &out, &zero, 8);
    check(r == SIGRTMIN && out.si_value.sival_int == 11, "RT dequeue 1");
    memset(&out, 0, sizeof(out));
    r = syscall(SYS_rt_sigtimedwait, &set, &out, &zero, 8);
    check(r == SIGRTMIN + 1 && out.si_value.sival_int == 22, "RT dequeue 2");

    sigemptyset(&set);
    set_mask(&set);

    /* SA_SIGINFO delivery: kill() fills SI_USER with the sender pid. */
    usr1_count = 0;
    memset(&last_si, 0, sizeof(last_si));
    errno = 0;
    check(kill(getpid(), SIGUSR1) == 0, "kill self");
    check(usr1_count == 1, "SA_SIGINFO handler ran");
    check(last_si.si_signo == SIGUSR1 && last_si.si_code == SI_USER &&
              last_si.si_pid == getpid(),
          "SA_SIGINFO SI_USER sender");

    /* tgkill-style self queue through rt_tgsigqueueinfo. */
    sigemptyset(&set);
    sigaddset(&set, SIGUSR1);
    set_mask(&set);
    memset(&si, 0, sizeof(si));
    si.si_code = SI_QUEUE;
    si.si_value.sival_int = 0x55aa;
    errno = 0;
    r = syscall(SYS_rt_tgsigqueueinfo, getpid(), getpid(), SIGUSR1, &si);
    check(r == 0, "rt_tgsigqueueinfo self");
    memset(&out, 0, sizeof(out));
    r = syscall(SYS_rt_sigtimedwait, &set, &out, &zero, 8);
    check(r == SIGUSR1 && out.si_value.sival_int == 0x55aa,
          "rt_tgsigqueueinfo payload");
    errno = 0;
    r = syscall(SYS_rt_tgsigqueueinfo, getpid(), 999999, SIGUSR1, &si);
    check(r == -1 && errno == ESRCH, "rt_tgsigqueueinfo bad tid ESRCH");
    sigemptyset(&set);
    set_mask(&set);
}

static void test_sigsuspend_pause(void) {
    printf("PROCABI-PHASE sigsuspend\n");
    fflush(stdout);
    int pfd[2];
    pid_t pid;
    int st = 0;

    /* rt_sigsuspend: a temporary empty mask is interrupted by SIGUSR1. */
    check(pipe(pfd) == 0, "sigsuspend pipe");
    pid = fork();
    if (pid == 0) {
        sigset_t set, empty;
        char c = 'r';
        close(pfd[0]);
        install_si_handler(SIGUSR1);
        sigemptyset(&set);
        sigaddset(&set, SIGUSR1);
        set_mask(&set);
        sigemptyset(&empty);
        write(pfd[1], &c, 1);
        usr1_count = 0;
        errno = 0;
        long r = syscall(SYS_rt_sigsuspend, &empty, 8);
        last_pause_errno = errno;
        _exit(r == -1 && errno == EINTR && usr1_count == 1 ? 0 : 1);
    }
    close(pfd[1]);
    {
        char c;
        (void)!read(pfd[0], &c, 1);
    }
    usleep(200000);
    kill(pid, SIGUSR1);
    wait_timeout(pid, &st, 5000, 0);
    check(WIFEXITED(st) && WEXITSTATUS(st) == 0, "rt_sigsuspend -> EINTR");
    close(pfd[0]);

    /* pause(): a caught signal returns EINTR; the handler runs first. */
    check(pipe(pfd) == 0, "pause pipe");
    pid = fork();
    if (pid == 0) {
        char c = 'p';
        close(pfd[0]);
        install_plain_handler(SIGUSR2, usr2_handler);
        sigset_t empty;
        sigemptyset(&empty);
        set_mask(&empty);
        last_usr2 = 0;
        write(pfd[1], &c, 1);
        errno = 0;
        long r = syscall(SYS_pause);
        _exit(r == -1 && errno == EINTR && last_usr2 == SIGUSR2 ? 0 : 1);
    }
    close(pfd[1]);
    {
        char c;
        (void)!read(pfd[0], &c, 1);
    }
    usleep(200000);
    kill(pid, SIGUSR2);
    wait_timeout(pid, &st, 5000, 0);
    check(WIFEXITED(st) && WEXITSTATUS(st) == 0, "pause -> EINTR");
    close(pfd[0]);

    /* error paths */
    errno = 0;
    check(syscall(SYS_rt_sigsuspend, NULL, 8) == -1 && errno == EINVAL,
          "rt_sigsuspend NULL EINVAL");
    errno = 0;
    check(syscall(SYS_rt_sigsuspend, &(sigset_t){0}, 4) == -1 &&
              errno == EINVAL,
          "rt_sigsuspend sigsetsize EINVAL");
}

static void test_tkill(void) {
    printf("PROCABI-PHASE tkill\n");
    fflush(stdout);
    pid_t pid;
    int st = 0;
    int pfd[2];
    check(pipe(pfd) == 0, "tkill pipe");
    pid = fork();
    if (pid == 0) {
        char c = 't';
        close(pfd[0]);
        install_plain_handler(SIGUSR1, usr2_handler);
        sigset_t empty;
        sigemptyset(&empty);
        set_mask(&empty);
        write(pfd[1], &c, 1);
        for (;;) {
            pause();
            if (last_usr2 == SIGUSR1) {
                _exit(7);
            }
        }
    }
    close(pfd[1]);
    {
        char c;
        (void)!read(pfd[0], &c, 1);
    }
    usleep(200000);
    errno = 0;
    long r = syscall(SYS_tkill, pid, SIGUSR1);
    check(r == 0, "tkill child");
    wait_timeout(pid, &st, 5000, 0);
    check(WIFEXITED(st) && WEXITSTATUS(st) == 7, "tkill delivered once");
    close(pfd[0]);

    errno = 0;
    check(syscall(SYS_tkill, 999999, SIGUSR1) == -1 && errno == ESRCH,
          "tkill bad tid ESRCH");
    errno = 0;
    check(syscall(SYS_tkill, 0, SIGUSR1) == -1 && errno == EINVAL,
          "tkill pid 0 EINVAL");
    errno = 0;
    check(syscall(SYS_tkill, getpid(), 999) == -1 && errno == EINVAL,
          "tkill bad signal EINVAL");
}

/* ------------------------------------------------------------------ */
/* ptrace                                                             */
/* ------------------------------------------------------------------ */

static volatile unsigned long ptrace_marker = 0x1111222233334444UL;

static void fill_child(void) {
    /* child side of the TRACEME test */
    if (ptrace(PTRACE_TRACEME, 0, 0, 0) != 0) {
        _exit(90);
    }
    raise(SIGSTOP);
    if (ptrace_marker != 0xaaaabbbbccccddddUL) {
        _exit(91);
    }
    for (int i = 0; i < 3; i++) {
        syscall(SYS_getpid);
    }
    _exit(42);
}

static void test_ptrace(void) {
    printf("PROCABI-PHASE ptrace\n");
    fflush(stdout);
    pid_t pid;
    int st = 0;
    struct user_regs_struct regs, back;

    pid = fork();
    if (pid == 0) {
        fill_child();
    }
    check(wait_timeout(pid, &st, 10000, WUNTRACED) == pid && WIFSTOPPED(st) &&
              WSTOPSIG(st) == SIGSTOP,
          "TRACEME initial SIGSTOP");

    memset(&regs, 0, sizeof(regs));
    errno = 0;
    check(ptrace(PTRACE_GETREGS, pid, 0, &regs) == 0, "GETREGS");
    check(regs.cs == 0x33 && regs.ss == 0x2b && regs.rip != 0,
          "GETREGS user segments");
    errno = 0;
    unsigned long word =
        ptrace(PTRACE_PEEKDATA, pid, (void *)&ptrace_marker, 0);
    check(word == 0x1111222233334444UL, "PEEKDATA marker");
    errno = 0;
    check(ptrace(PTRACE_POKEDATA, pid, (void *)&ptrace_marker,
                 (void *)0xaaaabbbbccccddddUL) == 0,
          "POKEDATA marker");
    errno = 0;
    unsigned long pc = ptrace(PTRACE_PEEKUSER, pid,
                              (void *)offsetof(struct user, regs.rip), 0);
    check(pc == regs.rip, "PEEKUSER rip");
    memset(&back, 0, sizeof(back));
    errno = 0;
    check(ptrace(PTRACE_SETREGS, pid, 0, &regs) == 0, "SETREGS");
    check(ptrace(PTRACE_GETREGS, pid, 0, &back) == 0 &&
              back.rip == regs.rip && back.rsp == regs.rsp &&
              back.orig_rax == regs.orig_rax,
          "SETREGS round-trip");
    errno = 0;
    check(ptrace(PTRACE_PEEKTEXT, pid, (void *)0xdead00000000UL, 0) == -1 &&
              errno == EIO,
          "PEEKTEXT unmapped EIO");
    errno = 0;
    check(ptrace(PTRACE_SETOPTIONS, pid, 0, (void *)0x2) == -1 &&
              errno == EINVAL,
          "SETOPTIONS unsupported EINVAL");
    errno = 0;
    check(ptrace(PTRACE_SETOPTIONS, pid, 0,
                 (void *)(unsigned long)PTRACE_O_TRACESYSGOOD) == 0,
          "SETOPTIONS TRACESYSGOOD");
    errno = 0;
    check(ptrace(PTRACE_SYSCALL, pid, 0, 0) == 0, "PTRACE_SYSCALL resume");
    st = 0;
    check(wait_timeout(pid, &st, 10000, WUNTRACED) == pid && WIFSTOPPED(st) &&
              WSTOPSIG(st) == (SIGTRAP | 0x80),
          "syscall-exit stop with TRACESYSGOOD");
    memset(&regs, 0, sizeof(regs));
    check(ptrace(PTRACE_GETREGS, pid, 0, &regs) == 0,
          "GETREGS at syscall stop");
    check(regs.orig_rax == SYS_getpid, "orig_rax is getpid");
    errno = 0;
    check(ptrace(PTRACE_GETSIGINFO, pid, 0, &last_si) == 0 &&
              last_si.si_signo == SIGTRAP,
          "GETSIGINFO syscall trap");
    errno = 0;
    check(ptrace(PTRACE_CONT, pid, 0, 0) == 0, "CONT after syscall stop");
    st = 0;
    wait_timeout(pid, &st, 10000, 0);
    check(WIFEXITED(st) && WEXITSTATUS(st) == 42,
          "traced child sees poked marker and exits 42");

    /* TRACEME + exec reports SIGTRAP on the new image. */
    pid = fork();
    if (pid == 0) {
        if (ptrace(PTRACE_TRACEME, 0, 0, 0) != 0) {
            _exit(92);
        }
        execl("/disk/bin/procabi-probe", "/disk/bin/procabi-probe", "exec-child",
              (char *)NULL);
        _exit(93);
    }
    st = 0;
    check(wait_timeout(pid, &st, 10000, WUNTRACED) == pid && WIFSTOPPED(st) &&
              WSTOPSIG(st) == SIGTRAP,
          "TRACEME exec SIGTRAP");
    memset(&regs, 0, sizeof(regs));
    check(ptrace(PTRACE_GETREGS, pid, 0, &regs) == 0 && regs.rip != 0,
          "GETREGS after exec");
    check(ptrace(PTRACE_CONT, pid, 0, 0) == 0, "CONT after exec");
    st = 0;
    wait_timeout(pid, &st, 10000, 0);
    check(WIFEXITED(st) && WEXITSTATUS(st) == 5, "exec child exited 5");

    /* PTRACE_ATTACH on a child blocked in pause(). */
    {
        int pfd[2];
        check(pipe(pfd) == 0, "attach pipe");
        pid = fork();
        if (pid == 0) {
            char c = 'a';
            close(pfd[0]);
            write(pfd[1], &c, 1);
            pause();
            _exit(0);
        }
        close(pfd[1]);
        {
            char c;
            (void)!read(pfd[0], &c, 1);
        }
        usleep(50000);
        errno = 0;
        check(ptrace(PTRACE_ATTACH, pid, 0, 0) == 0, "ATTACH");
        st = 0;
        check(wait_timeout(pid, &st, 10000, WUNTRACED) == pid && WIFSTOPPED(st) &&
                  WSTOPSIG(st) == SIGSTOP,
              "ATTACH stop");
        memset(&regs, 0, sizeof(regs));
        check(ptrace(PTRACE_GETREGS, pid, 0, &regs) == 0,
              "GETREGS after attach");
        check(ptrace(PTRACE_DETACH, pid, 0, 0) == 0, "DETACH");
        st = 0;
        wait_timeout(pid, &st, 10000, 0);
        check(WIFEXITED(st) && WEXITSTATUS(st) == 0, "detached child exits");
        close(pfd[0]);
    }

    /* error paths */
    errno = 0;
    check(ptrace(PTRACE_ATTACH, getpid(), 0, 0) == -1 && errno == EINVAL,
          "ATTACH self EINVAL");
    errno = 0;
    check(ptrace(PTRACE_ATTACH, 999999, 0, 0) == -1 && errno == ESRCH,
          "ATTACH bad pid ESRCH");
    errno = 0;
    check(ptrace(PTRACE_GETREGS, 999999, 0, &regs) == -1 && errno == ESRCH,
          "GETREGS bad pid ESRCH");
    errno = 0;
    check(ptrace(0x9999, pid, 0, 0) == -1, "unknown ptrace request");

    check(waitpid(-1, &st, WNOHANG) == -1 && errno == ECHILD,
          "no leftover children");
}

/* ------------------------------------------------------------------ */
/* Robust list, kcmp, sched_attr, personality, LDT classification     */
/* ------------------------------------------------------------------ */

static void test_robust_and_kcmp(void) {
    printf("PROCABI-PHASE robust\n");
    fflush(stdout);
    struct {
        unsigned long next;
        long futex_offset;
        unsigned long pending;
    } head = {0, 0, 0};
    unsigned long got_head = 0;
    size_t got_len = 0;

    errno = 0;
    check(syscall(SYS_get_robust_list, 0, &got_head, &got_len) == 0 &&
              got_len == 24,
          "get_robust_list initial");
    unsigned long orig_head = got_head;
    check(syscall(SYS_set_robust_list, &head, 24) == 0,
          "set_robust_list");
    got_head = 0;
    got_len = 0;
    check(syscall(SYS_get_robust_list, 0, &got_head, &got_len) == 0 &&
              got_head == (unsigned long)&head && got_len == 24,
          "get_robust_list reflects head");
    check(syscall(SYS_set_robust_list, orig_head, 24) == 0,
          "restore robust head");
    errno = 0;
    check(syscall(SYS_set_robust_list, &head, 8) == -1 && errno == EINVAL,
          "set_robust_list bad len EINVAL");
    errno = 0;
    check(syscall(SYS_get_robust_list, 999999, &got_head, &got_len) == -1 &&
              errno == ESRCH,
          "get_robust_list bad pid ESRCH");

    int fd1 = open("/dev/null", O_RDONLY);
    int fd2 = dup(fd1);
    int fd3 = open("/dev/null", O_RDONLY);
    check(fd1 >= 0 && fd2 >= 0 && fd3 >= 0, "kcmp fds");
    errno = 0;
    check(syscall(SYS_kcmp, getpid(), getpid(), KCMP_FILE, fd1, fd2) == 0,
          "kcmp FILE dup equal");
    errno = 0;
    check(syscall(SYS_kcmp, getpid(), getpid(), KCMP_FILE, fd1, fd3) != 0,
          "kcmp FILE distinct");
    check(syscall(SYS_kcmp, getpid(), getpid(), KCMP_FILES, 0, 0) == 0,
          "kcmp FILES");
    check(syscall(SYS_kcmp, getpid(), getpid(), KCMP_VM, 0, 0) == 0,
          "kcmp VM");
    check(syscall(SYS_kcmp, getpid(), getpid(), KCMP_SIGHAND, 0, 0) == 0,
          "kcmp SIGHAND");
    errno = 0;
    check(syscall(SYS_kcmp, getpid(), getpid(), 99, 0, 0) == -1 &&
              errno == EINVAL,
          "kcmp bad type EINVAL");
    errno = 0;
    check(syscall(SYS_kcmp, 999999, getpid(), KCMP_FILES, 0, 0) == -1 &&
              errno == ESRCH,
          "kcmp bad pid ESRCH");
    errno = 0;
    check(syscall(SYS_kcmp, getpid(), getpid(), KCMP_FILE, 999, fd1) == -1 &&
              errno == EBADF,
          "kcmp bad fd EBADF");
    close(fd1);
    close(fd2);
    close(fd3);
}

static void test_sched_and_personality(void) {
    printf("PROCABI-PHASE sched\n");
    fflush(stdout);
    struct sched_attr a;
    memset(&a, 0, sizeof(a));
    a.size = sizeof(a);
    errno = 0;
    check(syscall(SYS_sched_getattr, 0, &a, sizeof(a), 0) == 0,
          "sched_getattr");
    check(a.sched_policy == 0 && a.sched_priority == 0 &&
              a.sched_util_max == 1024,
          "sched_getattr defaults");
    int old_nice = a.sched_nice;
    a.sched_nice = 5;
    a.size = sizeof(a);
    errno = 0;
    check(syscall(SYS_sched_setattr, 0, &a, 0) == 0, "sched_setattr nice");
    memset(&a, 0, sizeof(a));
    a.size = sizeof(a);
    check(syscall(SYS_sched_getattr, 0, &a, sizeof(a), 0) == 0 &&
              a.sched_nice == 5,
          "sched_getattr sees nice");
    memset(&a, 0, sizeof(a));
    a.size = sizeof(a);
    a.sched_nice = old_nice;
    check(syscall(SYS_sched_setattr, 0, &a, 0) == 0, "restore nice");

    memset(&a, 0, sizeof(a));
    a.size = 8;
    errno = 0;
    check(syscall(SYS_sched_setattr, 0, &a, 0) == -1 && errno == E2BIG,
          "sched_setattr small E2BIG");
    memset(&a, 0, sizeof(a));
    a.size = sizeof(a);
    a.sched_policy = 99;
    errno = 0;
    check(syscall(SYS_sched_setattr, 0, &a, 0) == -1 && errno == EINVAL,
          "sched_setattr bad policy EINVAL");
    a.sched_policy = 0;
    a.sched_priority = 3;
    errno = 0;
    check(syscall(SYS_sched_setattr, 0, &a, 0) == -1 && errno == EINVAL,
          "sched_setattr priority EINVAL");
    memset(&a, 0, sizeof(a));
    a.size = sizeof(a);
    a.sched_flags = 0x80;
    errno = 0;
    check(syscall(SYS_sched_setattr, 0, &a, 0) == -1 && errno == EINVAL,
          "sched_setattr flag EINVAL");
    /* UTIL_CLAMP_MIN/MAX are real stored per-task state now (read back by
     * sched_getattr), not the old EOPNOTSUPP stub.  A single-sided request is
     * accepted; min > max with both flags is EINVAL; the value round-trips. */
    a.sched_flags = 0x20 | 0x40;
    a.sched_util_min = 128;
    a.sched_util_max = 768;
    errno = 0;
    check(syscall(SYS_sched_setattr, 0, &a, 0) == 0,
          "sched_setattr util clamp");
    struct sched_attr ua;
    memset(&ua, 0, sizeof(ua));
    ua.size = sizeof(ua);
    check(syscall(SYS_sched_getattr, 0, &ua, sizeof(ua), 0) == 0 &&
              ua.sched_util_min == 128 && ua.sched_util_max == 768,
          "sched_getattr util clamp readback");
    a.sched_util_min = 900;
    a.sched_util_max = 100;
    errno = 0;
    check(syscall(SYS_sched_setattr, 0, &a, 0) == -1 && errno == EINVAL,
          "sched_setattr util clamp min>max EINVAL");
    memset(&a, 0, sizeof(a));
    a.size = sizeof(a);
    a.sched_flags = 0x20 | 0x40;
    a.sched_util_min = 0;
    a.sched_util_max = 1024;
    check(syscall(SYS_sched_setattr, 0, &a, 0) == 0,
          "sched_setattr util clamp reset");
    memset(&a, 0, sizeof(a));
    a.size = sizeof(a);
    a.sched_flags = 0x20;
    errno = 0;
    check(syscall(SYS_sched_setattr, 999999, &a, 0) == -1 &&
              errno == ESRCH,
          "sched_setattr bad pid ESRCH");
    memset(&a, 0, sizeof(a));
    errno = 0;
    check(syscall(SYS_sched_getattr, 0, &a, 8, 0) == -1 && errno == EINVAL,
          "sched_getattr small EINVAL");

    /* personality is stored per task and 0xffffffff queries. */
    long p0 = syscall(SYS_personality, 0xffffffffUL);
    check(p0 >= 0, "personality query");
    long old = syscall(SYS_personality, 0x8UL);
    check(old == p0, "personality set returns old");
    check(syscall(SYS_personality, 0xffffffffUL) == 0x8,
          "personality stores PER_LINUX32");
    check(syscall(SYS_personality, 0) == 0x8, "personality restore old");
    check(syscall(SYS_personality, 0xffffffffUL) == 0,
          "personality restored");

    /* x86_64 set/get_thread_area are sys_ni_syscall; modify_ldt does exist
       and manages the per-task LDT. */
    errno = 0;
    check(syscall(SYS_set_thread_area, 0) == -1 && errno == ENOSYS,
          "set_thread_area ENOSYS");
    errno = 0;
    check(syscall(SYS_get_thread_area, 0) == -1 && errno == ENOSYS,
          "get_thread_area ENOSYS");
    errno = 0;
    check(syscall(SYS_modify_ldt, 0, NULL, 0) == 0,
          "modify_ldt empty read");
    {
        struct user_desc ud;
        unsigned char desc[8];
        memset(&ud, 0, sizeof(ud));
        ud.entry_number = (unsigned)-1; /* first free slot */
        ud.limit = 0xfffff;
        ud.seg_32bit = 1;
        ud.limit_in_pages = 1;
        ud.useable = 1;
        errno = 0;
        check(syscall(SYS_modify_ldt, 1, &ud, sizeof(ud)) == 0,
              "modify_ldt write allocates an entry");
        errno = 0;
        check(syscall(SYS_modify_ldt, 0, desc, sizeof(desc)) == 8,
              "modify_ldt reads the live LDT");
        errno = 0;
        check(syscall(SYS_modify_ldt, 2, NULL, 0) == 0,
              "modify_ldt read_default_ldt");
    }

    errno = 0;
    check(syscall(SYS_restart_syscall) == -1 && errno == EINTR,
          "restart_syscall EINTR");
}

/* ------------------------------------------------------------------ */
/* process_madvise / process_mrelease                                 */
/* ------------------------------------------------------------------ */

static void test_process_memory(void) {
    printf("PROCABI-PHASE mrelease\n");
    fflush(stdout);
    long page = (long)mmap(NULL, 4096, PROT_READ | PROT_WRITE,
                           MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    check(page > 0 && page != -1, "madvise page");
    memset((void *)page, 0x5a, 4096);
    int pidf = syscall(SYS_pidfd_open, getpid(), 0);
    check(pidf >= 0, "pidfd_open self");
    struct iovec io = {(void *)page, 4096};
    errno = 0;
    long r = syscall(SYS_process_madvise, pidf, &io, 1, MADV_DONTNEED, 0);
    check(r == 4096, "process_madvise DONTNEED self");
    check(*(volatile char *)page == 0, "process_madvise dropped page");
    errno = 0;
    check(syscall(SYS_process_madvise, pidf, &io, 1, MADV_DONTNEED, 1) ==
                  -1 &&
              errno == EINVAL,
          "process_madvise flags EINVAL");
    errno = 0;
    check(syscall(SYS_process_madvise, pidf, &io, 0, MADV_DONTNEED, 0) ==
                  -1 &&
              errno == EINVAL,
          "process_madvise vlen 0 EINVAL");
    errno = 0;
    check(syscall(SYS_process_madvise, pidf, &io, 1, 9, 0) == -1 &&
              errno == EINVAL,
          "process_madvise bad advice EINVAL");
    errno = 0;
    check(syscall(SYS_process_madvise, -1, &io, 1, MADV_DONTNEED, 0) == -1 &&
              errno == EBADF,
          "process_madvise bad pidfd EBADF");
    /* A hole in the target's address space is ENOMEM, not a silent success:
     * the caller uses the return to learn the range was not mapped. */
    struct iovec hole = {(void *)0x7efff0000000UL, 4096};
    errno = 0;
    check(syscall(SYS_process_madvise, pidf, &hole, 1, MADV_DONTNEED, 0) ==
                  -1 &&
              errno == ENOMEM,
          "process_madvise hole ENOMEM");
    close(pidf);
    munmap((void *)page, 4096);

    /* process_mrelease only acts on a dying process. */
    pid_t pid = fork();
    if (pid == 0) {
        pause();
        _exit(0);
    }
    int pfd = syscall(SYS_pidfd_open, pid, 0);
    check(pfd >= 0, "pidfd_open child");
    errno = 0;
    check(syscall(SYS_process_mrelease, pfd, 0) == -1 && errno == EINVAL,
          "process_mrelease live child EINVAL");
    errno = 0;
    check(syscall(SYS_process_mrelease, pfd, 1) == -1 && errno == EINVAL,
          "process_mrelease flags EINVAL");
    errno = 0;
    check(syscall(SYS_process_mrelease, -1, 0) == -1 && errno == EBADF,
          "process_mrelease bad pidfd EBADF");
    kill(pid, SIGKILL);
    errno = 0;
    check(syscall(SYS_process_mrelease, pfd, 0) == 0,
          "process_mrelease dying child");
    int st = 0;
    wait_timeout(pid, &st, 10000, 0);
    check(WIFSIGNALED(st) && WTERMSIG(st) == SIGKILL,
          "mrelease child was SIGKILLed");
    close(pfd);
}

/* ------------------------------------------------------------------ */
/* futex2: waitv / wake / wait / requeue                              */
/* ------------------------------------------------------------------ */

static uint32_t *shared_words(void) {
    void *p = mmap(NULL, 4096, PROT_READ | PROT_WRITE,
                   MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    return p == MAP_FAILED ? NULL : (uint32_t *)p;
}

static void test_futex2(void) {
    printf("PROCABI-PHASE futex\n");
    fflush(stdout);
    struct timespec zero = {0, 0};
    uint32_t *w = shared_words();
    check(w != NULL, "shared futex words");
    if (!w) {
        return;
    }
    struct futex_waitv v[2];
    memset(v, 0, sizeof(v));
    v[0].val = 0;
    v[0].uaddr = (uint64_t)(uintptr_t)&w[0];
    v[0].flags = FUTEX_32;
    v[1] = v[0];
    v[1].uaddr = (uint64_t)(uintptr_t)&w[1];

    errno = 0;
    check(syscall(SYS_futex_waitv, v, 2, 0, &zero, CLOCK_MONOTONIC) == -1 &&
              errno == ETIMEDOUT,
          "futex_waitv timeout");
    v[1].val = 1;
    errno = 0;
    long mr = syscall(SYS_futex_waitv, v, 2, 0, NULL, CLOCK_MONOTONIC);
    check(mr == -1 && errno == EAGAIN,
          "futex_waitv value mismatch EAGAIN");
    v[1].val = 0;
    errno = 0;
    check(syscall(SYS_futex_waitv, v, 0, 0, NULL, CLOCK_MONOTONIC) == -1 &&
              errno == EINVAL,
          "futex_waitv nr 0 EINVAL");
    errno = 0;
    check(syscall(SYS_futex_waitv, v, 129, 0, NULL, CLOCK_MONOTONIC) == -1 &&
              errno == EINVAL,
          "futex_waitv nr 129 EINVAL");
    errno = 0;
    check(syscall(SYS_futex_waitv, v, 2, 1, NULL, CLOCK_MONOTONIC) == -1 &&
              errno == EINVAL,
          "futex_waitv flags EINVAL");
    errno = 0;
    check(syscall(SYS_futex_waitv, v, 2, 0, NULL, 99) == -1 &&
              errno == EINVAL,
          "futex_waitv clockid EINVAL");
    uint32_t saved = v[1].flags;
    v[1].flags = 0;
    errno = 0;
    check(syscall(SYS_futex_waitv, v, 2, 0, NULL, CLOCK_MONOTONIC) == -1 &&
              errno == EINVAL,
          "futex_waitv size flag EINVAL");
    v[1].flags = saved;
    v[1].__reserved = 1;
    errno = 0;
    check(syscall(SYS_futex_waitv, v, 2, 0, NULL, CLOCK_MONOTONIC) == -1 &&
              errno == EINVAL,
          "futex_waitv reserved EINVAL");
    v[1].__reserved = 0;

    /* Real wake: a child blocks on two words, the parent wakes word 1. */
    for (int round = 0; round < 2; round++) {
        w[0] = 0;
        w[1] = 0;
        int pfd[2];
        check(pipe(pfd) == 0, "futex pipe");
        pid_t pid = fork();
        if (pid == 0) {
            struct futex_waitv cw[2];
            char c = 'f';
            close(pfd[0]);
            memcpy(cw, v, sizeof(cw));
            cw[0].val = 0;
            cw[1].val = 0;
            write(pfd[1], &c, 1);
            long r = syscall(SYS_futex_waitv, cw, 2, 0, NULL,
                             CLOCK_MONOTONIC);
            write(pfd[1], &r, sizeof(r));
            _exit(r >= 0 ? 0 : 1);
        }
        close(pfd[1]);
        {
            char c;
            int hr = read_timeout(pfd[0], &c, 1, 5000);
            if (hr != 1) {
                check(0, "futex child did not signal ready");
                kill(pid, SIGKILL);
                wait_timeout(pid, &((int){0}), 5000, 0);
                close(pfd[0]);
                break;
            }
        }
        usleep(100000);
        w[1] = 1;
        if (round == 0) {
            errno = 0;
            long n = syscall(SYS_futex_wake, &w[1], 0xffffffffUL, 1,
                             FUTEX_32);
            check(n == 1, "futex_wake wakes waitv");
        } else {
            /* Requeue A -> B, then wake B. */
            w[0] = 0;
            struct futex_waitv q[2];
            memset(q, 0, sizeof(q));
            q[0].val = 0;
            q[0].uaddr = (uint64_t)(uintptr_t)&w[0];
            q[0].flags = FUTEX_32;
            q[1].val = 0;
            q[1].uaddr = (uint64_t)(uintptr_t)&w[1];
            q[1].flags = FUTEX_32;
            errno = 0;
            long n = syscall(SYS_futex_requeue, q, 0, 0, 1);
            check(n == 0, "futex_requeue moves waiter");
            w[1] = 1;
            errno = 0;
            n = syscall(SYS_futex_wake, &w[1], 0xffffffffUL, 1, FUTEX_32);
            check(n == 1, "futex_wake after requeue");
        }
        long got = -100;
        int rr = read_timeout(pfd[0], &got, sizeof(got), 5000);
        if (rr != (int)sizeof(got)) {
            kill(pid, SIGKILL);
        }
        check(got == (round == 0 ? 1 : 0),
              round == 0 ? "waitv returns index 1"
                         : "requeued waiter returns index 0");
        int st = 0;
        wait_timeout(pid, &st, 10000, 0);
        check(WIFEXITED(st) && WEXITSTATUS(st) == 0, "waitv child exits");
        close(pfd[0]);
    }

    errno = 0;
    check(syscall(SYS_futex_wake, &w[0], 0, 1, FUTEX_32) == -1 &&
              errno == EINVAL,
          "futex_wake mask 0 EINVAL");
    errno = 0;
    check(syscall(SYS_futex_wake, &w[0], 0xffffffffUL, 1, 0) == -1 &&
              errno == EINVAL,
          "futex_wake missing size EINVAL");
    errno = 0;
    check(syscall(SYS_futex_wait, &w[0], 1, 0xffffffffUL, FUTEX_32,
                  &zero, CLOCK_MONOTONIC) == -1 &&
              errno == EAGAIN,
          "futex_wait mismatch EAGAIN");
    w[0] = 0;
    errno = 0;
    check(syscall(SYS_futex_wait, &w[0], 0, 0xffffffffUL, FUTEX_32, &zero,
                  CLOCK_MONOTONIC) == -1 &&
              errno == ETIMEDOUT,
          "futex_wait timeout");
    errno = 0;
    check(syscall(SYS_futex_wait, &w[0], 0, 0xffffffffUL, FUTEX_32, &zero,
                  99) == -1 &&
              errno == EINVAL,
          "futex_wait clockid EINVAL");
    errno = 0;
    check(syscall(SYS_futex_requeue, 0, 0, 1, 1) == -1 && errno == EINVAL,
          "futex_requeue null EINVAL");
    struct futex_waitv q[2];
    memset(q, 0, sizeof(q));
    q[0].uaddr = (uint64_t)(uintptr_t)&w[0];
    q[0].flags = FUTEX_32;
    q[1].uaddr = (uint64_t)(uintptr_t)&w[1];
    q[1].flags = FUTEX_32;
    errno = 0;
    check(syscall(SYS_futex_requeue, q, 1, 0, 1) == -1 && errno == EINVAL,
          "futex_requeue flags EINVAL");
    errno = 0;
    check(syscall(SYS_futex_requeue, q, 0, -1, 1) == -1 && errno == EINVAL,
          "futex_requeue negative EINVAL");
    munmap(w, 4096);
}

/* ------------------------------------------------------------------ */

int main(int argc, char **argv) {
    setvbuf(stdout, NULL, _IONBF, 0);
    if (argc > 1 && strcmp(argv[1], "exec-child") == 0) {
        _exit(5);
    }
    test_signal_queue();
    test_sigsuspend_pause();
    test_tkill();
    test_ptrace();
    test_robust_and_kcmp();
    test_sched_and_personality();
    test_process_memory();
    test_futex2();

    if (failures == 0) {
        printf("PROCABI-OK %d\n", checks);
    } else {
        printf("PROCABI-FAILED %d/%d\n", failures, checks);
    }
    fflush(stdout);
    return failures == 0 ? 0 : 1;
}
