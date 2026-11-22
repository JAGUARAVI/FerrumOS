/*
 * FerrumOS Linux ABI process/signal/pipe multiplexer gate.
 *
 * Static glibc.  Exercises the surface needed by a real shell:
 *   fork (deep-copied address space, child returns 0)
 *   wait4 (normal exit, WNOHANG, WIFSIGNALED)
 *   execve (static low ELF, ENOENT, close-on-exec)
 *   pipe/pipe2 + dup2 + read/write through redirected fd 1
 *   rt_sigaction/rt_sigreturn/kill/tgkill (SIGUSR1, SIGCHLD, SIGTERM default)
 *   eventfd2/epoll_create1/epoll_ctl/epoll_wait/timerfd_create+settime
 *   poll on a pipe
 *
 * Every phase prints "NAME-OK"; the parent exits 0 only if all pass.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/eventfd.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/timerfd.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static volatile sig_atomic_t usr1_got;
static volatile sig_atomic_t chld_got;

static void on_usr1(int sig) { (void)sig; usr1_got = 1; }
static void on_chld(int sig) { (void)sig; chld_got = 1; }

static int fail(const char *what, long v)
{
    fprintf(stderr, "PROC-FAIL %s (%ld, errno=%d)\n", what, v, errno);
    return 1;
}

static int test_fork(void)
{
    pid_t pid = fork();
    if (pid < 0)
        return fail("fork", pid);
    if (pid == 0) {
        /* Child: independent copy of the address space. */
        _exit(42);
    }
    int st = 0;
    pid_t w = waitpid(pid, &st, 0);
    if (w != pid)
        return fail("waitpid", w);
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 42)
        return fail("exit status", st);
    /* WNOHANG with no child left must report ECHILD. */
    w = waitpid(-1, &st, WNOHANG);
    if (w != -1 || errno != ECHILD)
        return fail("wait ECHILD", w);
    printf("FORK-OK\n");
    return 0;
}

static int test_pipe(void)
{
    int p[2];
    if (pipe(p) != 0)
        return fail("pipe", -1);
    pid_t pid = fork();
    if (pid < 0)
        return fail("pipe fork", pid);
    if (pid == 0) {
        close(p[0]);
        if (write(p[1], "PIPE-DATA", 9) != 9)
            _exit(2);
        close(p[1]);
        _exit(0);
    }
    close(p[1]);
    char buf[32];
    ssize_t n = read(p[0], buf, sizeof(buf));
    close(p[0]);
    int st = 0;
    waitpid(pid, &st, 0);
    if (n != 9 || memcmp(buf, "PIPE-DATA", 9) != 0)
        return fail("pipe read", n);
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 0)
        return fail("pipe child", st);
    printf("PIPE-OK\n");
    return 0;
}

static int test_dup2(void)
{
    int p[2];
    if (pipe(p) != 0)
        return fail("dup2 pipe", -1);
    pid_t pid = fork();
    if (pid < 0)
        return fail("dup2 fork", pid);
    if (pid == 0) {
        close(p[0]);
        if (dup2(p[1], 1) != 1)
            _exit(3);
        close(p[1]);
        /* write through the redirected stdout */
        write(1, "DUP2-DATA", 9);
        _exit(0);
    }
    close(p[1]);
    char buf[32];
    ssize_t n = read(p[0], buf, sizeof(buf));
    close(p[0]);
    int st = 0;
    waitpid(pid, &st, 0);
    if (n != 9 || memcmp(buf, "DUP2-DATA", 9) != 0)
        return fail("dup2 data", n);
    printf("DUP2-OK\n");
    return 0;
}

static int test_exec(const char *path)
{
    pid_t pid = fork();
    if (pid < 0)
        return fail("exec fork", pid);
    if (pid == 0) {
        char *argv[] = { (char *)path, NULL };
        char *envp[] = { "PATH=/disk/bin", NULL };
        execve(path, argv, envp);
        _exit(100 + (errno & 0x3f));
    }
    int st = 0;
    pid_t w = waitpid(pid, &st, 0);
    if (w != pid)
        return fail("exec wait", w);
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 0)
        return fail("exec child", st);
    printf("EXEC-OK\n");
    return 0;
}

static int test_exec_enoent(const char *path)
{
    pid_t pid = fork();
    if (pid < 0)
        return fail("enoent fork", pid);
    if (pid == 0) {
        char *argv[] = { (char *)path, NULL };
        char *envp[] = { NULL };
        execve(path, argv, envp);
        _exit(errno == ENOENT ? 7 : 8);
    }
    int st = 0;
    waitpid(pid, &st, 0);
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 7)
        return fail("enoent child", st);
    printf("EXEC-ENOENT-OK\n");
    return 0;
}

static int test_cloexec(void)
{
    int p[2];
    if (pipe2(p, O_CLOEXEC) != 0)
        return fail("pipe2", -1);
    int a = fcntl(p[0], F_GETFD);
    int b = fcntl(p[1], F_GETFD);
    close(p[0]);
    close(p[1]);
    if (!(a & FD_CLOEXEC) || !(b & FD_CLOEXEC))
        return fail("cloexec flags", (a << 8) | b);
    printf("CLOEXEC-OK\n");
    return 0;
}

/* The exec target reports EXEC-CLOEXEC-OK when fd 3 was closed by execve. */
static int test_cloexec_across_exec(const char *target)
{
    int p[2];
    if (pipe2(p, O_CLOEXEC) != 0)
        return fail("cloexec exec pipe", -1);
    pid_t pid = fork();
    if (pid < 0)
        return fail("cloexec exec fork", pid);
    if (pid == 0) {
        /* Leave p[0]/p[1] (fd 3/4, O_CLOEXEC) open across exec. */
        char *argv[] = { (char *)target, "cloexec", NULL };
        char *envp[] = { "PATH=/disk/bin", NULL };
        execve(target, argv, envp);
        _exit(120);
    }
    close(p[0]);
    close(p[1]);
    int st = 0;
    waitpid(pid, &st, 0);
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 0)
        return fail("cloexec exec child", st);
    printf("EXEC-CLOEXEC-RAN\n");
    return 0;
}

/* Raw fork-like clone with CLONE_CHILD_SETTID|CLEARTID.  The child returns
 * from syscall() with 0 and must see its own TID in its private copy of
 * clone_tid; the parent's copy stays 0. */
static int clone_tid;
static int test_clone_raw(void)
{
    clone_tid = 0;
    long c = syscall(SYS_clone, SIGCHLD | CLONE_CHILD_SETTID | CLONE_CHILD_CLEARTID,
                     0, 0, &clone_tid, 0);
    if (c < 0)
        return fail("raw clone", c);
    if (c == 0) {
        int tid = (int)syscall(SYS_gettid);
        _exit(clone_tid == tid ? 0 : 1);
    }
    int st = 0;
    pid_t w = waitpid((pid_t)c, &st, 0);
    if (w != (pid_t)c || !WIFEXITED(st) || WEXITSTATUS(st) != 0)
        return fail("raw clone child", st);
    if (clone_tid != 0)
        return fail("parent tid leaked", clone_tid);
    printf("CLONE-RAW-OK\n");
    return 0;
}

static int test_wnohang(void)
{
    int p[2];
    if (pipe(p) != 0)
        return fail("wnohang pipe", -1);
    pid_t pid = fork();
    if (pid < 0)
        return fail("wnohang fork", pid);
    if (pid == 0) {
        close(p[1]);
        char c;
        /* Block until the parent has observed WNOHANG == 0. */
        if (read(p[0], &c, 1) != 1)
            _exit(5);
        _exit(4);
    }
    close(p[0]);
    int st = 0;
    pid_t w = waitpid(pid, &st, WNOHANG);
    if (w != 0)
        return fail("WNOHANG live child", w);
    if (write(p[1], "x", 1) != 1)
        return fail("wnohang wake", -1);
    close(p[1]);
    w = waitpid(pid, &st, 0);
    if (w != pid || !WIFEXITED(st) || WEXITSTATUS(st) != 4)
        return fail("WNOHANG then wait", st);
    printf("WNOHANG-OK\n");
    return 0;
}

/* fork must inherit both the memfd descriptor and MAP_SHARED mappings. */
static int test_memfd_fork(void)
{
    int fd = syscall(SYS_memfd_create, "forkmem", 0);
    if (fd < 0)
        return fail("memfd_create", fd);
    if (ftruncate(fd, 4096) != 0)
        return fail("memfd ftruncate", -1);
    char *p = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (p == MAP_FAILED)
        return fail("memfd mmap", -1);
    strcpy(p, "MEMFD-PARENT");
    pid_t pid = fork();
    if (pid < 0)
        return fail("memfd fork", pid);
    if (pid == 0) {
        if (strcmp(p, "MEMFD-PARENT") != 0)
            _exit(1);
        strcpy(p, "MEMFD-CHILD");
        char *q = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
        if (q == MAP_FAILED || strcmp(q, "MEMFD-CHILD") != 0)
            _exit(2);
        _exit(0);
    }
    int st = 0;
    waitpid(pid, &st, 0);
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 0)
        return fail("memfd child", st);
    if (strcmp(p, "MEMFD-CHILD") != 0)
        return fail("memfd parent not coherent", 0);
    munmap(p, 4096);
    close(fd);
    printf("MEMFD-FORK-OK\n");
    return 0;
}

static int test_pgrp(void)
{
    if (setpgid(0, 0) != 0)
        return fail("setpgid", -1);
    if (getpgrp() != getpid())
        return fail("getpgrp", getpgrp());
    pid_t pid = fork();
    if (pid < 0)
        return fail("pgrp fork", pid);
    if (pid == 0) {
        if (setpgid(0, 0) != 0)
            _exit(5);
        _exit(getpgrp() == getpid() ? 0 : 6);
    }
    int st = 0;
    waitpid(pid, &st, 0);
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 0)
        return fail("child pgid", st);
    printf("PGRP-OK\n");
    return 0;
}

static int test_sigpipe(void)
{
    int p[2];
    if (pipe(p) != 0)
        return fail("sigpipe pipe", -1);
    /* Remove the only read end before forking, so the child's write has no
     * reader and must raise SIGPIPE with the default disposition. */
    close(p[0]);
    pid_t pid = fork();
    if (pid < 0)
        return fail("sigpipe fork", pid);
    if (pid == 0) {
        ssize_t n = write(p[1], "x", 1);
        _exit(n == -1 ? 0 : 7); /* a successful write would be a bug */
    }
    int st = 0;
    waitpid(pid, &st, 0);
    close(p[1]);
    if (!WIFSIGNALED(st) || WTERMSIG(st) != SIGPIPE)
        return fail("SIGPIPE status", st);
    printf("SIGPIPE-OK\n");
    return 0;
}

static int test_shebang(void)
{
    const char *script = "/disk/bin/shebang.sh";
    pid_t pid = fork();
    if (pid < 0)
        return fail("shebang fork", pid);
    if (pid == 0) {
        char *argv[] = { (char *)script, NULL };
        char *envp[] = { "PATH=/disk/bin", NULL };
        execve(script, argv, envp);
        _exit(errno == ENOEXEC ? 9 : 8);
    }
    int st = 0;
    waitpid(pid, &st, 0);
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 0)
        return fail("shebang child", st);
    printf("SHEBANG-EXEC-OK\n");
    return 0;
}

static int test_signal(void)
{
    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = on_usr1;
    sigemptyset(&sa.sa_mask);
    if (sigaction(SIGUSR1, &sa, NULL) != 0)
        return fail("sigaction", -1);
    usr1_got = 0;
    if (kill(getpid(), SIGUSR1) != 0)
        return fail("kill self", -1);
    if (!usr1_got)
        return fail("handler not run", 0);
    /* raise() goes through tgkill on glibc. */
    usr1_got = 0;
    if (raise(SIGUSR1) != 0)
        return fail("raise", -1);
    if (!usr1_got)
        return fail("tgkill handler not run", 0);
    printf("SIGNAL-OK\n");
    return 0;
}

static int test_sigchld(void)
{
    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = on_chld;
    sigemptyset(&sa.sa_mask);
    if (sigaction(SIGCHLD, &sa, NULL) != 0)
        return fail("sigchld action", -1);
    chld_got = 0;
    pid_t pid = fork();
    if (pid < 0)
        return fail("sigchld fork", pid);
    if (pid == 0)
        _exit(9);
    int st = 0;
    for (;;) {
        pid_t w = waitpid(pid, &st, 0);
        if (w == pid)
            break;
        if (w < 0 && errno == EINTR)
            continue;
        return fail("sigchld wait", w);
    }
    if (!chld_got)
        return fail("SIGCHLD handler", 0);
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 9)
        return fail("sigchld status", st);
    printf("SIGCHLD-OK\n");
    return 0;
}

static int test_sigterm(void)
{
    pid_t pid = fork();
    if (pid < 0)
        return fail("sigterm fork", pid);
    if (pid == 0) {
        kill(getpid(), SIGTERM);
        _exit(0); /* must not be reached */
    }
    int st = 0;
    waitpid(pid, &st, 0);
    if (!WIFSIGNALED(st) || WTERMSIG(st) != SIGTERM)
        return fail("sigterm status", st);
    printf("SIGTERM-OK\n");
    return 0;
}

static int test_eventfd(void)
{
    int efd = eventfd(0, 0);
    if (efd < 0)
        return fail("eventfd", efd);
    uint64_t v = 5;
    if (write(efd, &v, 8) != 8)
        return fail("eventfd write", -1);
    int ep = epoll_create1(0);
    if (ep < 0)
        return fail("epoll_create1", ep);
    struct epoll_event ev;
    memset(&ev, 0, sizeof(ev));
    ev.events = EPOLLIN;
    ev.data.u64 = 0x12345678;
    if (epoll_ctl(ep, EPOLL_CTL_ADD, efd, &ev) != 0)
        return fail("epoll_ctl", -1);
    struct epoll_event out;
    memset(&out, 0, sizeof(out));
    int n = epoll_wait(ep, &out, 1, 1000);
    if (n != 1 || out.data.u64 != 0x12345678 || !(out.events & EPOLLIN))
        return fail("epoll_wait eventfd", n);
    uint64_t got = 0;
    if (read(efd, &got, 8) != 8 || got != 5)
        return fail("eventfd read", (long)got);
    /* Counter is now zero: a short epoll timeout must expire. */
    memset(&out, 0, sizeof(out));
    n = epoll_wait(ep, &out, 1, 20);
    if (n != 0)
        return fail("epoll timeout", n);
    close(ep);
    close(efd);
    printf("EVENTFD-OK\n");
    printf("EVENTFD-TIMEOUT-OK\n");
    return 0;
}

static int test_timerfd(void)
{
    int tfd = timerfd_create(CLOCK_MONOTONIC, 0);
    if (tfd < 0)
        return fail("timerfd_create", tfd);
    struct itimerspec its;
    memset(&its, 0, sizeof(its));
    its.it_value.tv_nsec = 50 * 1000 * 1000; /* 50 ms */
    if (timerfd_settime(tfd, 0, &its, NULL) != 0)
        return fail("timerfd_settime", -1);
    struct pollfd pfd = { .fd = tfd, .events = POLLIN };
    int n = poll(&pfd, 1, 2000);
    if (n != 1 || !(pfd.revents & POLLIN))
        return fail("timerfd poll", n);
    uint64_t exp = 0;
    if (read(tfd, &exp, 8) != 8 || exp < 1)
        return fail("timerfd read", (long)exp);
    close(tfd);
    printf("TIMERFD-OK\n");
    return 0;
}

static int test_poll(void)
{
    int p[2];
    if (pipe(p) != 0)
        return fail("poll pipe", -1);
    if (write(p[1], "x", 1) != 1)
        return fail("poll write", -1);
    struct pollfd pfd = { .fd = p[0], .events = POLLIN };
    int n = poll(&pfd, 1, 1000);
    if (n != 1 || !(pfd.revents & POLLIN))
        return fail("poll", n);
    char c;
    if (read(p[0], &c, 1) != 1)
        return fail("poll read", -1);
    close(p[0]);
    close(p[1]);
    printf("POLL-OK\n");
    return 0;
}

int main(int argc, char **argv)
{
    const char *target = "/disk/bin/exec-target";
    if (argc > 1)
        target = argv[1];
    int rc = 0;
    rc |= test_fork();
    rc |= test_pipe();
    rc |= test_dup2();
    rc |= test_cloexec();
    rc |= test_cloexec_across_exec(target);
    rc |= test_clone_raw();
    rc |= test_wnohang();
    rc |= test_memfd_fork();
    rc |= test_pgrp();
    rc |= test_sigpipe();
    rc |= test_shebang();
    rc |= test_exec(target);
    rc |= test_exec_enoent("/disk/bin/definitely-missing");
    rc |= test_signal();
    rc |= test_sigchld();
    rc |= test_sigterm();
    rc |= test_eventfd();
    rc |= test_timerfd();
    rc |= test_poll();
    if (rc == 0)
        printf("PROCESS-ALL-OK\n");
    else
        printf("PROCESS-FAILED\n");
    return rc ? 1 : 0;
}
