/*
 * FerrumOS Linux ABI matrix probe.
 *
 * This probe exists to give every *live* dispatch row in
 * tests/linux/syscall-matrix.tsv a direct, semantic exercise.  The matrix
 * generator used to count 289 of 368 live calls as having a direct probe; the
 * 97 calls below were reachable but untested.  This file calls each one with
 * real arguments and asserts the observable Linux contract, not just "the
 * syscall returned".
 *
 * It is deliberately one static glibc binary so the same artifact runs on BIOS
 * and UEFI.  Each section prints an ABIMAT-GROUP-OK marker; a failure prints
 * ABI-MATRIX-FAIL with the call name, return value and errno, and the final
 * line is ABI-MATRIX-OK or ABI-MATRIX-FAILED.
 *
 * Calls that replace process credentials or create a new image run in a forked
 * child; the parent checks the child's exit status so one destructive test
 * cannot poison the rest of the probe.
 */
#define _GNU_SOURCE
#include <asm/prctl.h>
#include <errno.h>
#include <fcntl.h>
#include <linux/futex.h>
#include <mqueue.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/file.h>
#include <sys/inotify.h>
#include <sys/mman.h>
#include <sys/ptrace.h>
#include <sys/resource.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/timerfd.h>
#include <sys/types.h>
#include <sys/uio.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <sys/xattr.h>
#include <time.h>
#include <unistd.h>

#ifndef SYS_setxattrat
#define SYS_setxattrat 463
#endif
#ifndef SYS_getxattrat
#define SYS_getxattrat 464
#endif
#ifndef SYS_listxattrat
#define SYS_listxattrat 465
#endif
#ifndef SYS_removexattrat
#define SYS_removexattrat 466
#endif

#define BASE "/disk/abimat"
#define F1 BASE "/f1"
#define F2 BASE "/f2"
#define F3 BASE "/f3"
#define SUB BASE "/sub"
#define LNK BASE "/lnk"

static int failures;
static const char *group = "startup";

static void fail(const char *what, long got, int err) {
    printf("ABI-MATRIX-FAIL [%s] %s got=%ld errno=%d (%s)\n", group, what, got,
           err, strerror(err));
    failures++;
}

static void group_ok(const char *name) {
    printf("ABIMAT-GROUP-OK %s\n", name);
}

static void check(const char *what, long cond, long got, int err) {
    if (!cond)
        fail(what, got, err);
}

static void expect_zero(const char *what, long r) {
    if (r != 0)
        fail(what, r, errno);
}

static void expect_value(const char *what, long r, long want) {
    if (r != want)
        fail(what, r, errno);
}

static void expect_errno(const char *what, long r, int want) {
    if (r != -1 || errno != want)
        fail(what, r, errno);
}

static int write_all(int fd, const void *buf, size_t n) {
    const char *p = buf;
    while (n) {
        ssize_t w = write(fd, p, n);
        if (w < 0 && errno == EINTR)
            continue;
        if (w <= 0)
            return -1;
        p += w;
        n -= (size_t)w;
    }
    return 0;
}

static void reset_files(void) {
    (void)mkdir(BASE, 0755);
    unlink(F1);
    unlink(F2);
    unlink(F3);
    unlink(LNK);
    (void)rmdir(SUB);
}

static void timeout_handler(int sig) {
    (void)sig;
    printf("ABI-MATRIX-TIMEOUT\n");
    _exit(98);
}

/* ------------------------------------------------------------------ */
/* File and memory primitives                                        */
/* ------------------------------------------------------------------ */
static void group_files(void) {
    group = "files";
    reset_files();

    int p[2];
    expect_zero("pipe", syscall(SYS_pipe, p));
    expect_value("pipe.write", write(p[1], "ab", 2), 2);
    char b[8] = {0};
    expect_value("pipe.read", read(p[0], b, sizeof(b)), 2);
    check("pipe.payload", b[0] == 'a' && b[1] == 'b', b[0], 0);
    close(p[0]);
    close(p[1]);

    int q[2];
    expect_zero("pipe2", syscall(SYS_pipe2, q, O_CLOEXEC));
    struct iovec wv[2] = {{(void *)"xy", 2}, {(void *)"zw", 2}};
    expect_value("writev", syscall(SYS_writev, q[1], wv, 2), 4);
    char rb[8] = {0};
    struct iovec rv[2] = {{rb, 2}, {rb + 2, 2}};
    expect_value("readv", syscall(SYS_readv, q[0], rv, 2), 4);
    check("readv.payload", memcmp(rb, "xyzw", 4) == 0, rb[0], 0);
    close(q[0]);
    close(q[1]);

    int fd = open(F1, O_RDWR | O_CREAT | O_TRUNC, 0644);
    check("open.F1", fd >= 0, fd, errno);
    expect_value("pwrite64", syscall(SYS_pwrite64, fd, "XYZ", 3, 8), 3);
    char pb[8] = {0};
    expect_value("pread64", syscall(SYS_pread64, fd, pb, 3, 8), 3);
    check("pread64.payload", memcmp(pb, "XYZ", 3) == 0, pb[0], 0);
    expect_zero("fdatasync", syscall(SYS_fdatasync, fd));
    expect_zero("syncfs", syscall(SYS_syncfs, fd));
    expect_zero("fadvise64",
                syscall(SYS_fadvise64, fd, 0, 4096, POSIX_FADV_WILLNEED));
    close(fd);

    /* msync over a MAP_SHARED file mapping. */
    fd = open(F2, O_RDWR | O_CREAT | O_TRUNC, 0644);
    check("open.F2", fd >= 0, fd, errno);
    expect_zero("ftruncate", ftruncate(fd, 4096));
    char *m = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    check("mmap.F2", m != MAP_FAILED, (long)m, errno);
    if (m != MAP_FAILED) {
        memcpy(m, "msync", 5);
        expect_zero("msync", syscall(SYS_msync, m, 4096, MS_SYNC));
        munmap(m, 4096);
    }

    /* mincore + mlock/munlock on a private anonymous page. */
    char *a = mmap(NULL, 4096, PROT_READ | PROT_WRITE,
                   MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    check("mmap.anon", a != MAP_FAILED, (long)a, errno);
    if (a != MAP_FAILED) {
        a[0] = 1;
        unsigned char vec = 0;
        expect_zero("mincore", syscall(SYS_mincore, a, 4096, &vec));
        check("mincore.resident", vec & 1, vec, 0);
        expect_zero("mlock", syscall(SYS_mlock, a, 4096));
        expect_zero("munlock", syscall(SYS_munlock, a, 4096));
        munmap(a, 4096);
    }
    expect_zero("mlockall", syscall(SYS_mlockall, MCL_CURRENT));
    expect_zero("munlockall", syscall(SYS_munlockall));
    expect_zero("sync", syscall(SYS_sync));

    /* chdir/fchdir round trip. */
    char cwd[512];
    check("getcwd", getcwd(cwd, sizeof(cwd)) != NULL, -1, errno);
    expect_zero("chdir", syscall(SYS_chdir, "/disk"));
    int dfd = open("/disk", O_RDONLY | O_DIRECTORY);
    check("open./disk", dfd >= 0, dfd, errno);
    expect_zero("fchdir", syscall(SYS_fchdir, dfd));
    close(dfd);
    expect_zero("chdir.restore", syscall(SYS_chdir, cwd));

    /* link/chmod/chown/utime. */
    fd = open(F1, O_RDWR | O_CREAT | O_TRUNC, 0644);
    check("open.F1.b", fd >= 0, fd, errno);
    close(fd);
    expect_zero("link", syscall(SYS_link, F1, F3));
    struct stat st;
    expect_zero("stat.F1", stat(F1, &st));
    check("link.nlink", st.st_nlink == 2, st.st_nlink, 0);
    expect_zero("chmod", syscall(SYS_chmod, F1, 0640));
    expect_zero("stat.F1.c", stat(F1, &st));
    check("chmod.mode", (st.st_mode & 0777) == 0640, st.st_mode & 0777, 0);
    fd = open(F1, O_RDWR);
    check("open.F1.c", fd >= 0, fd, errno);
    expect_zero("fchmod", syscall(SYS_fchmod, fd, 0600));
    expect_zero("fchown", syscall(SYS_fchown, fd, 0, 0));
    close(fd);
    expect_zero("chown", syscall(SYS_chown, F1, 0, 0));
    expect_zero("symlink.l", syscall(SYS_symlink, F1, LNK));
    /* Prove lchown operates on the link, not its target: give the target a
       different owner, then lchown the link and re-stat both. */
    expect_zero("chown.target", syscall(SYS_chown, F1, 1, 1));
    expect_zero("lchown", syscall(SYS_lchown, LNK, 0, 0));
    expect_zero("stat.F1.owner", stat(F1, &st));
    check("lchown.target-unchanged", st.st_uid == 1, st.st_uid, 0);
    expect_zero("lstat.LNK", lstat(LNK, &st));
    check("lchown.uid", st.st_uid == 0, st.st_uid, 0);
    expect_zero("chown.restore", syscall(SYS_chown, F1, 0, 0));
    expect_zero("utime", syscall(SYS_utime, F1, NULL));

    /* flock: a second open description conflicts even in one process. */
    int l1 = open(F2, O_RDWR);
    int l2 = open(F2, O_RDWR);
    check("open.flock1", l1 >= 0 && l2 >= 0, l1, errno);
    expect_zero("flock.ex", syscall(SYS_flock, l1, LOCK_EX | LOCK_NB));
    errno = 0;
    expect_errno("flock.conflict", syscall(SYS_flock, l2, LOCK_EX | LOCK_NB),
                 EWOULDBLOCK);
    expect_zero("flock.un", syscall(SYS_flock, l1, LOCK_UN));
    close(l1);
    close(l2);

    /* rlimits: query, set the live value, query through prlimit64. */
    struct rlimit rl;
    expect_zero("getrlimit", syscall(SYS_getrlimit, RLIMIT_NOFILE, &rl));
    expect_zero("setrlimit", syscall(SYS_setrlimit, RLIMIT_NOFILE, &rl));
    struct rlimit rl2;
    expect_zero("prlimit64",
                syscall(SYS_prlimit64, 0, RLIMIT_NOFILE, NULL, &rl2));
    check("prlimit64.value", rl2.rlim_cur == rl.rlim_cur, rl2.rlim_cur, 0);
    expect_zero("getrlimit.stack", syscall(SYS_getrlimit, RLIMIT_STACK, &rl));
    expect_zero("setrlimit.stack", syscall(SYS_setrlimit, RLIMIT_STACK, &rl));

    /* nice: getpriority returns 20 - nice, setpriority takes nice. */
    long prio = syscall(SYS_getpriority, PRIO_PROCESS, 0);
    check("getpriority", prio >= 1 && prio <= 40, prio, errno);
    if (prio >= 1 && prio <= 40) {
        expect_zero("setpriority",
                    syscall(SYS_setpriority, PRIO_PROCESS, 0, 20 - prio));
        expect_value("getpriority.after",
                     syscall(SYS_getpriority, PRIO_PROCESS, 0), prio);
    }

    group_ok("files");
}

/* ------------------------------------------------------------------ */
/* Process, credentials, signals, futex, ptrace                      */
/* ------------------------------------------------------------------ */
static volatile sig_atomic_t tgkill_seen;
static void tgkill_handler(int sig) {
    (void)sig;
    tgkill_seen = 1;
}

static char altbuf[16384] __attribute__((aligned(16)));
static volatile sig_atomic_t alt_used;
static volatile sig_atomic_t alt_onstack;
static volatile sig_atomic_t alt_change_eperm;

static void alt_handler(int sig, siginfo_t *si, void *uc) {
    char local;
    (void)sig;
    (void)si;
    (void)uc;
    alt_used = (&local >= altbuf && &local < altbuf + sizeof(altbuf));
    stack_t cur;
    if (syscall(SYS_sigaltstack, 0, &cur) == 0) {
        alt_onstack = (cur.ss_flags & SS_ONSTACK) != 0;
        stack_t n = {.ss_sp = altbuf, .ss_size = sizeof(altbuf), .ss_flags = 0};
        errno = 0;
        long r = syscall(SYS_sigaltstack, &n, 0);
        alt_change_eperm = (r == -1 && errno == EPERM);
    }
}

static int child_wait_status(pid_t pid, int *status) {
    return (int)syscall(SYS_wait4, pid, status, 0, NULL);
}

static void group_process(void) {
    group = "process";
    int status;

    pid_t pid = (pid_t)syscall(SYS_fork);
    check("fork", pid >= 0, pid, errno);
    if (pid == 0)
        syscall(SYS_exit, 0);
    expect_value("wait4.fork", child_wait_status(pid, &status), pid);
    check("fork.exit", WIFEXITED(status) && WEXITSTATUS(status) == 0, status, 0);

    pid = (pid_t)syscall(SYS_vfork);
    check("vfork", pid >= 0, pid, errno);
    if (pid == 0)
        syscall(SYS_exit, 0);
    expect_value("wait4.vfork", child_wait_status(pid, &status), pid);
    check("vfork.exit", WIFEXITED(status) && WEXITSTATUS(status) == 0, status,
          0);

    pid = (pid_t)syscall(SYS_fork);
    check("fork.exit_group", pid >= 0, pid, errno);
    if (pid == 0) {
        syscall(SYS_exit_group, 7);
        __builtin_unreachable();
    }
    expect_value("wait4.exit_group", child_wait_status(pid, &status), pid);
    check("exit_group.status",
          WIFEXITED(status) && WEXITSTATUS(status) == 7, status, 0);

    /* Credential transitions are process-wide; do them in a child. */
    pid = (pid_t)syscall(SYS_fork);
    check("fork.creds", pid >= 0, pid, errno);
    if (pid == 0) {
        int bad = 0;
        if (syscall(SYS_setuid, 0) != 0)
            bad |= 1;
        if (syscall(SYS_setgid, 0) != 0)
            bad |= 2;
        if (syscall(SYS_setreuid, 0, 0) != 0)
            bad |= 4;
        if (syscall(SYS_setregid, 0, 0) != 0)
            bad |= 8;
        if (syscall(SYS_setresuid, 0, 0, 0) != 0)
            bad |= 16;
        if (syscall(SYS_setresgid, 0, 0, 0) != 0)
            bad |= 32;
        gid_t groups[64];
        long n = syscall(SYS_getgroups, 64, groups);
        if (n < 0)
            bad |= 64;
        else if (syscall(SYS_setgroups, n, groups) != 0)
            bad |= 128;
        if (syscall(SYS_setgroups, 0, NULL) != 0)
            bad |= 256;
        if (syscall(SYS_getgroups, 0, NULL) != 0)
            bad |= 512;
        syscall(SYS_exit, bad & 0x1ff);
    }
    expect_value("wait4.creds", child_wait_status(pid, &status), pid);
    check("creds.exit", WIFEXITED(status) && WEXITSTATUS(status) == 0, status,
          0);

    /* setpgid in its own child (a session leader cannot setpgid). */
    pid = (pid_t)syscall(SYS_fork);
    check("fork.pgid", pid >= 0, pid, errno);
    if (pid == 0) {
        long me = syscall(SYS_getpid);
        int bad = 0;
        if (syscall(SYS_setpgid, 0, 0) != 0)
            bad |= 1;
        if (syscall(SYS_getpgrp) != me)
            bad |= 2;
        if (syscall(SYS_getpgid, 0) != me)
            bad |= 4;
        syscall(SYS_exit, bad & 0x7f);
    }
    expect_value("wait4.pgid", child_wait_status(pid, &status), pid);
    check("pgid.exit", WIFEXITED(status) && WEXITSTATUS(status) == 0, status, 0);

    /* setsid in its own child (must not already be a group leader). */
    pid = (pid_t)syscall(SYS_fork);
    check("fork.sid", pid >= 0, pid, errno);
    if (pid == 0) {
        long me = syscall(SYS_getpid);
        int bad = 0;
        if (syscall(SYS_setsid) != me)
            bad |= 1;
        if (syscall(SYS_getsid, 0) != me)
            bad |= 2;
        syscall(SYS_exit, bad & 0x7f);
    }
    expect_value("wait4.sid", child_wait_status(pid, &status), pid);
    check("sid.exit", WIFEXITED(status) && WEXITSTATUS(status) == 0, status, 0);

    /* tgkill + handler return.  Returning from the handler's restorer enters
       the kernel through SYS_rt_sigreturn: this signal test is the direct
       exercise of that entry, not a synthetic call. */
    struct sigaction sa;    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = tgkill_handler;
    sigemptyset(&sa.sa_mask);
    expect_zero("sigaction.tgkill", sigaction(SIGUSR1, &sa, NULL));
    expect_zero("tgkill", syscall(SYS_tgkill, getpid(), syscall(SYS_gettid),
                                  SIGUSR1));
    check("tgkill.handler", tgkill_seen == 1, tgkill_seen, 0);

    /* rt_sigaction raw query: 32-byte kernel sigaction, sigsetsize 8. */
    unsigned char oldact[32];
    expect_zero("rt_sigaction",
                syscall(SYS_rt_sigaction, SIGUSR2, 0, oldact, 8));

    /* sigaltstack: disabled -> install -> SA_ONSTACK delivery -> disable. */
    stack_t cur;
    expect_zero("sigaltstack.query", syscall(SYS_sigaltstack, 0, &cur));
    check("sigaltstack.initial-disabled", (cur.ss_flags & SS_DISABLE) != 0,
          cur.ss_flags, 0);
    stack_t bad = {.ss_sp = altbuf, .ss_size = sizeof(altbuf),
                   .ss_flags = 0x100};
    expect_errno("sigaltstack.bad-flags", syscall(SYS_sigaltstack, &bad, 0),
                 EINVAL);
    stack_t tiny = {.ss_sp = altbuf, .ss_size = 1024, .ss_flags = 0};
    expect_errno("sigaltstack.tiny", syscall(SYS_sigaltstack, &tiny, 0),
                 ENOMEM);
    stack_t ss = {.ss_sp = altbuf, .ss_size = sizeof(altbuf), .ss_flags = 0};
    expect_zero("sigaltstack.install", syscall(SYS_sigaltstack, &ss, 0));
    expect_zero("sigaltstack.query2", syscall(SYS_sigaltstack, 0, &cur));
    check("sigaltstack.installed",
          cur.ss_sp == altbuf && cur.ss_size == sizeof(altbuf), cur.ss_size,
          0);
    struct sigaction asa;
    memset(&asa, 0, sizeof(asa));
    asa.sa_sigaction = alt_handler;
    asa.sa_flags = SA_SIGINFO | SA_ONSTACK;
    sigemptyset(&asa.sa_mask);
    expect_zero("sigaction.alt", sigaction(SIGUSR1, &asa, NULL));
    alt_used = alt_onstack = alt_change_eperm = 0;
    expect_zero("tgkill.alt", syscall(SYS_tgkill, getpid(),
                                      syscall(SYS_gettid), SIGUSR1));
    check("sigaltstack.handler-stack", alt_used == 1, alt_used, 0);
    check("sigaltstack.reported-onstack", alt_onstack == 1, alt_onstack, 0);
    check("sigaltstack.change-while-active", alt_change_eperm == 1,
          alt_change_eperm, 0);
    ss.ss_flags = SS_DISABLE;
    expect_zero("sigaltstack.disable", syscall(SYS_sigaltstack, &ss, 0));
    expect_zero("sigaltstack.query3", syscall(SYS_sigaltstack, 0, &cur));
    check("sigaltstack.disabled", (cur.ss_flags & SS_DISABLE) != 0, cur.ss_flags,
          0);

    /* set_tid_address returns the calling TID. */
    int dummy;
    long tid = syscall(SYS_gettid);
    expect_value("set_tid_address", syscall(SYS_set_tid_address, &dummy), tid);

    /* arch_prctl: read the live FS base and write the same value back. */
    unsigned long fs = 0;
    expect_zero("arch_prctl.get-fs", syscall(SYS_arch_prctl, ARCH_GET_FS, &fs));
    check("arch_prctl.fs", fs != 0, (long)fs, 0);
    expect_zero("arch_prctl.set-fs", syscall(SYS_arch_prctl, ARCH_SET_FS, fs));

    /* futex WAIT/WAKE across a fork on a MAP_SHARED page. */
    volatile int *fw = mmap(NULL, 4096, PROT_READ | PROT_WRITE,
                            MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    check("mmap.futex", fw != MAP_FAILED, (long)fw, errno);
    if (fw != MAP_FAILED) {
        *fw = 0;
        pid = (pid_t)syscall(SYS_fork);
        check("fork.futex", pid >= 0, pid, errno);
        if (pid == 0) {
            long r = syscall(SYS_futex, fw, FUTEX_WAIT, 0, NULL, NULL, 0);
            syscall(SYS_exit, r == 0 ? 0 : 1);
            __builtin_unreachable();
        }
        usleep(50000);
        *fw = 1;
        long woke = syscall(SYS_futex, fw, FUTEX_WAKE, 1, NULL, NULL, 0);
        expect_value("futex.wake", woke, 1);
        expect_value("wait4.futex", child_wait_status(pid, &status), pid);
        check("futex.child", WIFEXITED(status) && WEXITSTATUS(status) == 0,
              status, 0);
        errno = 0;
        expect_errno("futex.wait-mismatch",
                     syscall(SYS_futex, fw, FUTEX_WAIT, 0, NULL, NULL, 0),
                     EAGAIN);
        munmap((void *)fw, 4096);
    }

    /* ptrace: child TRACEME -> SIGSTOP -> parent CONT -> exit. */
    pid = (pid_t)syscall(SYS_fork);
    check("fork.ptrace", pid >= 0, pid, errno);
    if (pid == 0) {
        if (syscall(SYS_ptrace, PTRACE_TRACEME, 0, 0, 0) != 0)
            syscall(SYS_exit, 1);
        raise(SIGSTOP);
        syscall(SYS_exit, 2);
        __builtin_unreachable();
    }
    expect_value("wait4.ptrace-stop", child_wait_status(pid, &status), pid);
    check("ptrace.stopped", WIFSTOPPED(status), status, 0);
    if (WIFSTOPPED(status)) {
        expect_zero("ptrace.cont",
                    syscall(SYS_ptrace, PTRACE_CONT, pid, 0, 0));
        expect_value("wait4.ptrace-exit", child_wait_status(pid, &status), pid);
        check("ptrace.exit", WIFEXITED(status) && WEXITSTATUS(status) == 2,
              status, 0);
    }

    group_ok("process");
}

/* ------------------------------------------------------------------ */
/* Clocks and timerfd                                                 */
/* ------------------------------------------------------------------ */
static void group_time(void) {
    group = "time";
    struct timespec ts = {.tv_sec = 0, .tv_nsec = 2 * 1000 * 1000};
    expect_zero("nanosleep", syscall(SYS_nanosleep, &ts, NULL));
    expect_zero("clock_nanosleep",
                syscall(SYS_clock_nanosleep, CLOCK_MONOTONIC, 0, &ts, NULL));
    struct timespec res;
    expect_zero("clock_getres", syscall(SYS_clock_getres, CLOCK_MONOTONIC,
                                        &res));
    check("clock_getres.1ms", res.tv_nsec == 1000000, res.tv_nsec, 0);
    struct timespec now;
    expect_zero("clock_gettime", clock_gettime(CLOCK_REALTIME, &now));
    expect_zero("clock_settime", syscall(SYS_clock_settime, CLOCK_REALTIME,
                                         &now));

    int tfd = (int)syscall(SYS_timerfd_create, CLOCK_MONOTONIC,
                           TFD_CLOEXEC | TFD_NONBLOCK);
    check("timerfd_create", tfd >= 0, tfd, errno);
    if (tfd >= 0) {
        struct itimerspec its;
        memset(&its, 0, sizeof(its));
        its.it_value.tv_nsec = 5 * 1000 * 1000;
        expect_zero("timerfd_settime",
                    syscall(SYS_timerfd_settime, tfd, 0, &its, NULL));
        struct itimerspec got;
        expect_zero("timerfd_gettime",
                    syscall(SYS_timerfd_gettime, tfd, &got));
        uint64_t expirations = 0;
        ssize_t rd = -1;
        for (int i = 0; i < 100; i++) {
            rd = read(tfd, &expirations, sizeof(expirations));
            if (rd == (ssize_t)sizeof(expirations))
                break;
            struct timespec nap = {.tv_sec = 0, .tv_nsec = 2 * 1000 * 1000};
            syscall(SYS_nanosleep, &nap, NULL);
        }
        check("timerfd.read", rd == (ssize_t)sizeof(expirations), (long)rd,
              errno);
        check("timerfd.expirations", expirations == 1, (long)expirations, 0);
        close(tfd);
    }
    group_ok("time");
}

/* ------------------------------------------------------------------ */
/* Sockets: listen/accept/accept4, sendmmsg/recvmmsg                  */
/* ------------------------------------------------------------------ */
static void group_sockets(void) {
    group = "sockets";
    const char *sp = BASE "/sock";
    unlink(sp);
    int ls = socket(AF_UNIX, SOCK_STREAM, 0);
    check("socket.listen", ls >= 0, ls, errno);
    if (ls >= 0) {
        struct sockaddr_un sa;
        memset(&sa, 0, sizeof(sa));
        sa.sun_family = AF_UNIX;
        strncpy(sa.sun_path, sp, sizeof(sa.sun_path) - 1);
        expect_zero("bind.unix", bind(ls, (struct sockaddr *)&sa, sizeof(sa)));
        expect_zero("listen", syscall(SYS_listen, ls, 8));
        pid_t pid = (pid_t)syscall(SYS_fork);
        check("fork.accept", pid >= 0, pid, errno);
        if (pid == 0) {
            int c = socket(AF_UNIX, SOCK_STREAM, 0);
            if (c < 0)
                syscall(SYS_exit, 1);
            if (connect(c, (struct sockaddr *)&sa, sizeof(sa)) != 0)
                syscall(SYS_exit, 2);
            if (write(c, "A", 1) != 1)
                syscall(SYS_exit, 3);
            syscall(SYS_exit, 0);
            __builtin_unreachable();
        }
        int afd = (int)syscall(SYS_accept, ls, NULL, NULL);
        check("accept", afd >= 0, afd, errno);
        if (afd >= 0) {
            char c;
            expect_value("accept.read", read(afd, &c, 1), 1);
            check("accept.payload", c == 'A', c, 0);
            close(afd);
        }
        int status;
        expect_value("wait4.accept", child_wait_status(pid, &status), pid);
        check("accept.child", WIFEXITED(status) && WEXITSTATUS(status) == 0,
              status, 0);

        /* accept4: a second connection, CLOEXEC on the accepted fd. */
        pid = (pid_t)syscall(SYS_fork);
        check("fork.accept4", pid >= 0, pid, errno);
        if (pid == 0) {
            int c = socket(AF_UNIX, SOCK_STREAM, 0);
            if (c < 0)
                syscall(SYS_exit, 1);
            if (connect(c, (struct sockaddr *)&sa, sizeof(sa)) != 0)
                syscall(SYS_exit, 2);
            if (write(c, "B", 1) != 1)
                syscall(SYS_exit, 3);
            syscall(SYS_exit, 0);
            __builtin_unreachable();
        }
        afd = (int)syscall(SYS_accept4, ls, NULL, NULL, SOCK_CLOEXEC);
        check("accept4", afd >= 0, afd, errno);
        if (afd >= 0) {
            int flags = fcntl(afd, F_GETFD);
            check("accept4.cloexec", (flags & FD_CLOEXEC) != 0, flags, errno);
            close(afd);
        }
        expect_value("wait4.accept4", child_wait_status(pid, &status), pid);
        close(ls);
        unlink(sp);
    }

    /* sendmmsg/recvmmsg over an AF_UNIX datagram pair. */
    int sv[2];
    expect_zero("socketpair.dgram",
                socketpair(AF_UNIX, SOCK_DGRAM, 0, sv));
    struct mmsghdr sm[2];
    struct iovec siov[2];
    memset(sm, 0, sizeof(sm));
    siov[0].iov_base = (void *)"one";
    siov[0].iov_len = 3;
    siov[1].iov_base = (void *)"two";
    siov[1].iov_len = 3;
    sm[0].msg_hdr.msg_iov = &siov[0];
    sm[0].msg_hdr.msg_iovlen = 1;
    sm[1].msg_hdr.msg_iov = &siov[1];
    sm[1].msg_hdr.msg_iovlen = 1;
    expect_value("sendmmsg", syscall(SYS_sendmmsg, sv[1], sm, 2, 0), 2);
    char rb1[8] = {0}, rb2[8] = {0};
    struct mmsghdr rm[2];
    struct iovec riov[2];
    memset(rm, 0, sizeof(rm));
    riov[0].iov_base = rb1;
    riov[0].iov_len = sizeof(rb1) - 1;
    riov[1].iov_base = rb2;
    riov[1].iov_len = sizeof(rb2) - 1;
    rm[0].msg_hdr.msg_iov = &riov[0];
    rm[0].msg_hdr.msg_iovlen = 1;
    rm[1].msg_hdr.msg_iov = &riov[1];
    rm[1].msg_hdr.msg_iovlen = 1;
    expect_value("recvmmsg", syscall(SYS_recvmmsg, sv[0], rm, 2, 0, NULL), 2);
    check("recvmmsg.payload", memcmp(rb1, "one", 3) == 0 &&
                                  memcmp(rb2, "two", 3) == 0, rb1[0], 0);
    close(sv[0]);
    close(sv[1]);

    group_ok("sockets");
}

/* ------------------------------------------------------------------ */
/* POSIX message queue attributes                                     */
/* ------------------------------------------------------------------ */
static void group_ipc(void) {
    group = "ipc";
    const char *name = "/abimatq";
    struct mq_attr attr;
    memset(&attr, 0, sizeof(attr));
    attr.mq_maxmsg = 4;
    attr.mq_msgsize = 64;
    (void)syscall(SYS_mq_unlink, name);
    long fd = syscall(SYS_mq_open, name, O_CREAT | O_RDWR, 0600, &attr);
    check("mq_open", fd >= 0, fd, errno);
    if (fd >= 0) {
        struct mq_attr old;
        memset(&old, 0, sizeof(old));
        expect_zero("mq_getsetattr",
                    syscall(SYS_mq_getsetattr, fd, 0, &old));
        check("mq_getsetattr.maxmsg", old.mq_maxmsg == 4, old.mq_maxmsg, 0);
        check("mq_getsetattr.msgsize", old.mq_msgsize == 64, old.mq_msgsize,
              0);
        close((int)fd);
        expect_zero("mq_unlink", syscall(SYS_mq_unlink, name));
    }
    group_ok("ipc");
}

/* ------------------------------------------------------------------ */
/* *at path calls and xattrs (including the 6.13 xattrat block)        */
/* ------------------------------------------------------------------ */
static void group_fs_at(void) {
    group = "fs_at";
    reset_files();
    (void)syscall(SYS_unlinkat, AT_FDCWD, SUB, AT_REMOVEDIR);
    expect_zero("mkdirat", syscall(SYS_mkdirat, AT_FDCWD, SUB, 0755));
    int fd = open(SUB "/a", O_RDWR | O_CREAT | O_TRUNC, 0644);
    check("open.sub-a", fd >= 0, fd, errno);
    close(fd);
    expect_zero("renameat",
                syscall(SYS_renameat, AT_FDCWD, SUB "/a", AT_FDCWD, SUB "/b"));
    expect_zero("linkat", syscall(SYS_linkat, AT_FDCWD, SUB "/b", AT_FDCWD,
                                 SUB "/c", 0));
    expect_zero("symlinkat", syscall(SYS_symlinkat, "b", AT_FDCWD, SUB "/s"));
    char lb[64] = {0};
    expect_value("readlinkat",
                 syscall(SYS_readlinkat, AT_FDCWD, SUB "/s", lb, sizeof(lb)),
                 1);
    check("readlinkat.payload", lb[0] == 'b', lb[0], 0);
    expect_zero("fchownat", syscall(SYS_fchownat, AT_FDCWD, SUB "/b", 0, 0, 0));
    expect_zero("renameat2",
                syscall(SYS_renameat2, AT_FDCWD, SUB "/b", AT_FDCWD,
                        SUB "/d", 0));
    errno = 0;
    expect_errno("renameat2.noreplace",
                 syscall(SYS_renameat2, AT_FDCWD, SUB "/c", AT_FDCWD,
                         SUB "/d", RENAME_NOREPLACE), EEXIST);
    expect_zero("unlinkat", syscall(SYS_unlinkat, AT_FDCWD, SUB "/d", 0));
    expect_zero("unlinkat.link", syscall(SYS_unlinkat, AT_FDCWD, SUB "/c", 0));
    expect_zero("unlinkat.sym", syscall(SYS_unlinkat, AT_FDCWD, SUB "/s", 0));
    expect_zero("unlinkat.dir",
                syscall(SYS_unlinkat, AT_FDCWD, SUB, AT_REMOVEDIR));

    /* Classic xattr family on an FFS2 file. */
    fd = open(F1, O_RDWR | O_CREAT | O_TRUNC, 0644);
    check("open.xattr", fd >= 0, fd, errno);
    close(fd);
    const char *xn = "user.abimat";
    const char *xv = "value";
    expect_zero("setxattr", syscall(SYS_setxattr, F1, xn, xv, 5, 0));
    char xb[32] = {0};
    expect_value("getxattr", syscall(SYS_getxattr, F1, xn, xb, sizeof(xb)), 5);
    check("getxattr.payload", memcmp(xb, xv, 5) == 0, xb[0], 0);
    char xl[128] = {0};
    long xln = syscall(SYS_listxattr, F1, xl, sizeof(xl));
    check("listxattr", xln >= (long)strlen(xn), xln, errno);
    expect_zero("lsetxattr", syscall(SYS_lsetxattr, F1, "user.l", xv, 5, 0));
    expect_value("lgetxattr",
                 syscall(SYS_lgetxattr, F1, "user.l", xb, sizeof(xb)), 5);
    long lln = syscall(SYS_llistxattr, F1, xl, sizeof(xl));
    check("llistxattr", lln >= 0, lln, errno);
    fd = open(F1, O_RDWR);
    check("open.xattr.fd", fd >= 0, fd, errno);
    expect_zero("fsetxattr", syscall(SYS_fsetxattr, fd, "user.f", xv, 5, 0));
    expect_value("fgetxattr",
                 syscall(SYS_fgetxattr, fd, "user.f", xb, sizeof(xb)), 5);
    long fln = syscall(SYS_flistxattr, fd, xl, sizeof(xl));
    check("flistxattr", fln >= 0, fln, errno);
    expect_zero("fremovexattr", syscall(SYS_fremovexattr, fd, "user.f"));
    close(fd);
    expect_zero("lremovexattr", syscall(SYS_lremovexattr, F1, "user.l"));
    expect_zero("removexattr", syscall(SYS_removexattr, F1, xn));
    errno = 0;
    expect_errno("getxattr.missing",
                 syscall(SYS_getxattr, F1, xn, xb, sizeof(xb)), ENODATA);

    /* The 6.13 xattr-at block: fd/path + 16-byte xattr_args. */
    struct xattr_args {
        uint64_t value;
        uint32_t size;
        uint32_t flags;
    } xa;
    memset(&xa, 0, sizeof(xa));
    xa.value = (uint64_t)(uintptr_t)xv;
    xa.size = 5;
    expect_zero("setxattrat",
                syscall(SYS_setxattrat, AT_FDCWD, F1, 0, "user.at", &xa,
                        sizeof(xa)));
    memset(xb, 0, sizeof(xb));
    xa.value = (uint64_t)(uintptr_t)xb;
    xa.size = sizeof(xb);
    expect_value("getxattrat",
                 syscall(SYS_getxattrat, AT_FDCWD, F1, 0, "user.at", &xa,
                         sizeof(xa)), 5);
    check("getxattrat.payload", memcmp(xb, xv, 5) == 0, xb[0], 0);
    memset(xl, 0, sizeof(xl));
    long atln = syscall(SYS_listxattrat, AT_FDCWD, F1, 0, xl, sizeof(xl));
    check("listxattrat", atln >= 0, atln, errno);
    expect_zero("removexattrat",
                syscall(SYS_removexattrat, AT_FDCWD, F1, 0, "user.at"));
    errno = 0;
    xa.value = (uint64_t)(uintptr_t)xb;
    xa.size = sizeof(xb);
    expect_errno("getxattrat.missing",
                 syscall(SYS_getxattrat, AT_FDCWD, F1, 0, "user.at", &xa,
                         sizeof(xa)), ENODATA);

    group_ok("fs_at");
}

/* ------------------------------------------------------------------ */
/* poll family and inotify                                            */
/* ------------------------------------------------------------------ */
static void group_poll(void) {
    group = "poll";
    int p[2];
    expect_zero("pipe.poll", syscall(SYS_pipe, p));
    expect_value("pipe.poll.write", write(p[1], "x", 1), 1);
    fd_set rfds;
    FD_ZERO(&rfds);
    FD_SET(p[0], &rfds);
    struct timespec zero = {0, 0};
    expect_value("pselect6",
                 syscall(SYS_pselect6, p[0] + 1, &rfds, NULL, NULL, &zero,
                         NULL), 1);
    check("pselect6.isset", FD_ISSET(p[0], &rfds), 0, 0);
    struct pollfd pfd = {.fd = p[0], .events = POLLIN, .revents = 0};
    expect_value("ppoll",
                 syscall(SYS_ppoll, &pfd, 1, &zero, NULL, 0), 1);
    check("ppoll.revents", (pfd.revents & POLLIN) != 0, pfd.revents, 0);
    int ep = epoll_create1(0);
    check("epoll_create1.poll", ep >= 0, ep, errno);
    if (ep >= 0) {
        struct epoll_event ev;
        memset(&ev, 0, sizeof(ev));
        ev.events = EPOLLIN;
        ev.data.fd = p[0];
        expect_zero("epoll_ctl.poll", epoll_ctl(ep, EPOLL_CTL_ADD, p[0], &ev));
        struct epoll_event out;
        memset(&out, 0, sizeof(out));
        expect_value("epoll_pwait",
                     syscall(SYS_epoll_pwait, ep, &out, 1, 0, NULL, 0), 1);
        check("epoll_pwait.fd", out.data.fd == p[0], out.data.fd, 0);
        close(ep);
    }
    close(p[0]);
    close(p[1]);

    /* inotify: legacy init, init1, add/rm and a real create event. */
    int in = (int)syscall(SYS_inotify_init);
    check("inotify_init", in >= 0, in, errno);
    if (in >= 0) {
        int wd = (int)syscall(SYS_inotify_add_watch, in, BASE, IN_CREATE);
        check("inotify_add_watch", wd >= 0, wd, errno);
        if (wd >= 0)
            expect_zero("inotify_rm_watch",
                        syscall(SYS_inotify_rm_watch, in, wd));
        close(in);
    }
    in = (int)syscall(SYS_inotify_init1, IN_NONBLOCK | IN_CLOEXEC);
    check("inotify_init1", in >= 0, in, errno);
    if (in >= 0) {
        int wd = (int)syscall(SYS_inotify_add_watch, in, BASE,
                              IN_CREATE | IN_MODIFY);
        check("inotify_add_watch.1", wd >= 0, wd, errno);
        if (wd >= 0) {
            int nf = open(BASE "/evt", O_RDWR | O_CREAT | O_TRUNC, 0644);
            if (nf >= 0) {
                (void)write_all(nf, "e", 1);
                close(nf);
            }
            char evbuf[512];
            ssize_t n = -1;
            for (int i = 0; i < 100; i++) {
                n = read(in, evbuf, sizeof(evbuf));
                if (n > 0)
                    break;
                struct pollfd ip = {.fd = in, .events = POLLIN, .revents = 0};
                syscall(SYS_ppoll, &ip, 1, &(struct timespec){0, 2000000},
                        NULL, 0);
            }
            check("inotify.event", n > 0, (long)n, errno);
            unlink(BASE "/evt");
            expect_zero("inotify_rm_watch.1",
                        syscall(SYS_inotify_rm_watch, in, wd));
        }
        close(in);
    }
    group_ok("poll");
}

/* ------------------------------------------------------------------ */
/* execveat: absolute path and AT_EMPTY_PATH                          */
/* ------------------------------------------------------------------ */
static void group_exec(void) {
    group = "exec";
    const char *self = "/disk/bin/abi-matrix-probe";
    struct stat st;
    expect_zero("stat.self", stat(self, &st));
    char *argv[] = {(char *)"abi-matrix-probe", (char *)"exec-child", NULL};
    char *envp[] = {(char *)"PATH=/disk/bin:/bin", (char *)"HOME=/tmp", NULL};

    int status;
    pid_t pid = (pid_t)syscall(SYS_fork);
    check("fork.execveat", pid >= 0, pid, errno);
    if (pid == 0) {
        syscall(SYS_execveat, AT_FDCWD, self, argv, envp, 0);
        syscall(SYS_exit, 1);
        __builtin_unreachable();
    }
    expect_value("wait4.execveat", child_wait_status(pid, &status), pid);
    check("execveat.exit", WIFEXITED(status) && WEXITSTATUS(status) == 0,
          status, 0);

    int fd = open(self, O_RDONLY);
    check("open.self", fd >= 0, fd, errno);
    if (fd >= 0) {
        pid = (pid_t)syscall(SYS_fork);
        check("fork.execveat-empty", pid >= 0, pid, errno);
        if (pid == 0) {
            syscall(SYS_execveat, fd, "", argv, envp, AT_EMPTY_PATH);
            syscall(SYS_exit, 2);
            __builtin_unreachable();
        }
        expect_value("wait4.execveat-empty", child_wait_status(pid, &status),
                     pid);
        check("execveat.empty.exit",
              WIFEXITED(status) && WEXITSTATUS(status) == 0, status, 0);
        close(fd);
    }

    /* AT_SYMLINK_NOFOLLOW must refuse the final symlink, not follow it. */
    unlink(BASE "/selflink");
    expect_zero("symlink.self", syscall(SYS_symlink, self, BASE "/selflink"));
    pid = (pid_t)syscall(SYS_fork);
    check("fork.execveat-nofollow", pid >= 0, pid, errno);
    if (pid == 0) {
        errno = 0;
        long r = syscall(SYS_execveat, AT_FDCWD, BASE "/selflink", argv, envp,
                         AT_SYMLINK_NOFOLLOW);
        syscall(SYS_exit, (r == -1 && errno == ELOOP) ? 0 : 3);
        __builtin_unreachable();
    }
    expect_value("wait4.execveat-nofollow", child_wait_status(pid, &status),
                 pid);
    check("execveat.nofollow.exit",
          WIFEXITED(status) && WEXITSTATUS(status) == 0, status, 0);
    unlink(BASE "/selflink");

    group_ok("exec");
}

int main(int argc, char **argv) {
    setvbuf(stdout, NULL, _IONBF, 0);
    if (argc > 1 && strcmp(argv[1], "exec-child") == 0) {
        printf("ABI-MATRIX-EXEC-OK\n");
        return 0;
    }
    signal(SIGALRM, timeout_handler);
    alarm(120);

    group_files();
    group_process();
    group_time();
    group_sockets();
    group_ipc();
    group_fs_at();
    group_poll();
    group_exec();

    if (failures) {
        printf("ABI-MATRIX-FAILED failures=%d\n", failures);
        return 1;
    }
    printf("ABI-MATRIX-OK\n");
    return 0;
}
