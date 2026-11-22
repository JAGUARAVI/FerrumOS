/*
 * FerrumOS Linux-ABI sandbox probe.
 *
 * Proves the real PR_SET_NO_NEW_PRIVS/PR_SET_DUMPABLE state, inherited
 * no_new_privs across fork, strict seccomp mode (read/write/_exit/sigreturn
 * only), SIGKILL on a disallowed syscall, and the explicit refusal of filter
 * mode until a BPF verifier exists.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef SYS_seccomp
#define SYS_seccomp 317
#endif
#ifndef SECCOMP_SET_MODE_STRICT
#define SECCOMP_SET_MODE_STRICT 0
#define SECCOMP_SET_MODE_FILTER 1
#endif

static int failures;

static void fail(const char *what, long got) {
    int e = errno;
    printf("SECCOMP-FAIL %s got=%ld errno=%d (%s)\n",
           what, got, e, strerror(e));
    failures++;
}

#define CHECK(cond, what)                                                      \
    do {                                                                       \
        if (!(cond)) {                                                         \
            errno = 0;                                                         \
            fail(what, (long)(cond));                                          \
        }                                                                      \
    } while (0)

static void test_flags(void) {
    int v = prctl(PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0);
    CHECK(v == 0, "no_new_privs initially clear");
    CHECK(prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == 0,
          "PR_SET_NO_NEW_PRIVS succeeds");
    v = prctl(PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0);
    CHECK(v == 1, "no_new_privs readback");
    errno = 0;
    CHECK(prctl(PR_SET_NO_NEW_PRIVS, 0, 0, 0, 0) == -1 && errno == EINVAL,
          "no_new_privs cannot be cleared");

    v = prctl(PR_GET_DUMPABLE, 0, 0, 0, 0);
    CHECK(v == 1, "dumpable initially set");
    CHECK(prctl(PR_SET_DUMPABLE, 0, 0, 0, 0) == 0, "PR_SET_DUMPABLE 0");
    CHECK(prctl(PR_GET_DUMPABLE, 0, 0, 0, 0) == 0, "dumpable readback 0");
    CHECK(prctl(PR_SET_DUMPABLE, 2, 0, 0, 0) == 0, "PR_SET_DUMPABLE 2");
    CHECK(prctl(PR_GET_DUMPABLE, 0, 0, 0, 0) == 2, "dumpable readback 2");
    errno = 0;
    CHECK(prctl(PR_SET_DUMPABLE, 3, 0, 0, 0) == -1 && errno == EINVAL,
          "PR_SET_DUMPABLE invalid value");
    CHECK(prctl(PR_GET_DUMPABLE, 0, 0, 0, 0) == 2, "dumpable unchanged after EINVAL");
    CHECK(prctl(PR_SET_DUMPABLE, 1, 0, 0, 0) == 0, "PR_SET_DUMPABLE 1");
    CHECK(prctl(PR_GET_DUMPABLE, 0, 0, 0, 0) == 1, "dumpable readback 1");
    puts("SECCOMP-FLAGS-OK");
}

static void test_nnp_inherit(void) {
    pid_t p = fork();
    if (p == 0) {
        if (prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0) _exit(10);
        pid_t g = fork();
        if (g == 0) {
            _exit(prctl(PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0) == 1 ? 0 : 11);
        }
        int st = 0;
        if (g < 0 || waitpid(g, &st, 0) != g) _exit(12);
        _exit(WIFEXITED(st) && WEXITSTATUS(st) == 0 ? 0 : 13);
    }
    CHECK(p > 0, "nnp fork");
    if (p > 0) {
        int st = 0;
        CHECK(waitpid(p, &st, 0) == p && WIFEXITED(st) && WEXITSTATUS(st) == 0,
              "no_new_privs inherited by fork");
    }
    puts("SECCOMP-NNP-INHERIT-OK");
}

static void test_strict_kill(void) {
    pid_t p = fork();
    if (p == 0) {
        if (syscall(SYS_seccomp, SECCOMP_SET_MODE_STRICT, 0, 0) != 0) {
            _exit(20);
        }
        (void)syscall(SYS_getpid);
        _exit(21); /* must not be reached */
    }
    CHECK(p > 0, "strict fork");
    if (p > 0) {
        int st = 0;
        CHECK(waitpid(p, &st, 0) == p, "strict waitpid");
        CHECK(WIFSIGNALED(st) && WTERMSIG(st) == SIGKILL,
              "strict disallowed syscall killed by SIGKILL");
    }
    puts("SECCOMP-STRICT-KILL-OK");
}

static void test_strict_allowed(void) {
    int fds[2];
    CHECK(pipe(fds) == 0, "strict pipe");
    if (fds[0] < 0) return;
    pid_t p = fork();
    if (p == 0) {
        close(fds[0]);
        if (syscall(SYS_seccomp, SECCOMP_SET_MODE_STRICT, 0, 0) != 0) {
            _exit(30);
        }
        static const char msg[] = "SECCOMP-STRICT-WRITE-OK\n";
        long w = syscall(SYS_write, fds[1], msg, sizeof(msg) - 1);
        syscall(SYS_exit, w == (long)(sizeof(msg) - 1) ? 0 : 31);
    }
    close(fds[1]);
    CHECK(p > 0, "strict allowed fork");
    if (p > 0) {
        char buf[64];
        ssize_t n = read(fds[0], buf, sizeof(buf) - 1);
        if (n > 0) buf[n] = 0;
        CHECK(n > 0 && strstr(buf, "SECCOMP-STRICT-WRITE-OK") != NULL,
              "strict allows write");
        int st = 0;
        CHECK(waitpid(p, &st, 0) == p && WIFEXITED(st) && WEXITSTATUS(st) == 0,
              "strict allows _exit");
    }
    close(fds[0]);
    puts("SECCOMP-STRICT-ALLOWED-OK");
}

static void test_action_avail(void) {
    uint32_t action;
    action = 0x7fff0000u; /* SECCOMP_RET_ALLOW */
    CHECK(syscall(SYS_seccomp, 2, 0, &action) == 0,
          "SECCOMP_GET_ACTION_AVAIL allows ALLOW");
    action = 0x80000000u; /* SECCOMP_RET_KILL_PROCESS */
    CHECK(syscall(SYS_seccomp, 2, 0, &action) == 0,
          "SECCOMP_GET_ACTION_AVAIL allows KILL_PROCESS");
    action = 0xdeadbeefu;
    errno = 0;
    CHECK(syscall(SYS_seccomp, 2, 0, &action) == -1 && errno == EOPNOTSUPP,
          "unknown seccomp action refused");
    errno = 0;
    CHECK(syscall(SYS_seccomp, 2, 1, &action) == -1 && errno == EINVAL,
          "SECCOMP_GET_ACTION_AVAIL rejects flags");
    puts("SECCOMP-ACTION-OK");
}

static void test_filter_refused(void) {
    errno = 0;
    long r = syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, 0, 0);
    CHECK(r == -1 && errno == EOPNOTSUPP,
          "SECCOMP_SET_MODE_FILTER explicitly refused");
    puts("SECCOMP-FILTER-REFUSED-OK");
}

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    puts("SECCOMP-PROBE start");
    test_flags();
    test_nnp_inherit();
    test_strict_kill();
    test_strict_allowed();
    test_action_avail();
    test_filter_refused();
    if (failures != 0) {
        printf("SECCOMP-FAILED failures=%d\n", failures);
        return 1;
    }
    puts("SECCOMP-OK");
    return 0;
}
