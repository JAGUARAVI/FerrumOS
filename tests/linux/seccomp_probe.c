/*
 * FerrumOS Linux-ABI sandbox probe.
 *
 * Covers PR_SET_NO_NEW_PRIVS/PR_SET_DUMPABLE, strict seccomp, and the
 * classic-BPF filter mode: allow/errno/kill/trap actions, argument and arch
 * checks, fork/clone/exec inheritance, copy-on-write per-task chains, invalid
 * programs and the explicit refusal of TSYNC.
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
#include <ucontext.h>
#include <unistd.h>

/* `SECCOMP_RET_TRAP` payload coverage needs REG_* and `siginfo_t.si_call_addr`
 * (glibc >= 2.17).  Both come from <ucontext.h>/<signal.h> with _GNU_SOURCE. */
#ifndef AUDIT_ARCH_X86_64
#define AUDIT_ARCH_X86_64 0xC000003Eu
#endif

#ifndef SYS_seccomp
#define SYS_seccomp 317
#endif
#ifndef SECCOMP_GET_NOTIF_SIZES
#define SECCOMP_GET_NOTIF_SIZES 3
#endif
#ifndef SECCOMP_FILTER_FLAG_TSYNC
#define SECCOMP_FILTER_FLAG_TSYNC 1
#endif
#ifndef SECCOMP_FILTER_FLAG_NEW_LISTENER
#define SECCOMP_FILTER_FLAG_NEW_LISTENER 8
#endif
#ifndef SECCOMP_FILTER_FLAG_TSYNC_ESRCH
#define SECCOMP_FILTER_FLAG_TSYNC_ESRCH 16
#endif
#ifndef SYS_getpid
#define SYS_getpid 39
#endif
#ifndef SYS_getuid
#define SYS_getuid 102
#endif
#ifndef SYS_getgid
#define SYS_getgid 104
#endif
#ifndef SYS_write
#define SYS_write 1
#endif
#ifndef SYS_capget
#define SYS_capget 125
#define SYS_capset 126
#endif

struct probe_cap_hdr {
    uint32_t version;
    int32_t pid;
};
struct probe_cap_data {
    uint32_t effective;
    uint32_t permitted;
    uint32_t inheritable;
};

/* Clear the effective set while keeping every permitted capability. */
static int drop_effective_caps(void) {
    struct probe_cap_hdr h = { 0x20080522U, 0 };
    struct probe_cap_data d[2];
    memset(d, 0, sizeof(d));
    d[0].permitted = 0xffffffffU;
    d[1].permitted = 0x1ffU;
    return (int)syscall(SYS_capset, &h, d);
}

#ifndef SYS_execve
#define SYS_execve 59
#endif
#ifndef SECCOMP_SET_MODE_STRICT
#define SECCOMP_SET_MODE_STRICT 0
#define SECCOMP_SET_MODE_FILTER 1
#define SECCOMP_GET_ACTION_AVAIL 2
#endif
#ifndef SECCOMP_RET_KILL_PROCESS
#define SECCOMP_RET_KILL_PROCESS 0x80000000u
#define SECCOMP_RET_KILL_THREAD 0x00000000u
#define SECCOMP_RET_TRAP 0x00030000u
#define SECCOMP_RET_ERRNO 0x00050000u
#define SECCOMP_RET_TRACE 0x7ff00000u
#define SECCOMP_RET_LOG 0x7ffc0000u
#define SECCOMP_RET_ALLOW 0x7fff0000u
#endif
#ifndef AUDIT_ARCH_X86_64
#define AUDIT_ARCH_X86_64 0xC000003Eu
#endif

/* <linux/filter.h> without depending on host header availability. */
struct sock_filter {
    uint16_t code;
    uint8_t jt;
    uint8_t jf;
    uint32_t k;
};
struct sock_fprog {
    unsigned short len;
    struct sock_filter *filter;
};

#define BPF_LD 0x00
#define BPF_LDX 0x01
#define BPF_ST 0x02
#define BPF_STX 0x03
#define BPF_ALU 0x04
#define BPF_JMP 0x05
#define BPF_RET 0x06
#define BPF_MISC 0x07
#define BPF_W 0x00
#define BPF_IMM 0x00
#define BPF_ABS 0x20
#define BPF_MEM 0x60
#define BPF_LEN 0x80
#define BPF_ADD 0x00
#define BPF_SUB 0x10
#define BPF_MUL 0x20
#define BPF_DIV 0x30
#define BPF_OR 0x40
#define BPF_AND 0x50
#define BPF_LSH 0x60
#define BPF_RSH 0x70
#define BPF_NEG 0x80
#define BPF_MOD 0x90
#define BPF_XOR 0xa0
#define BPF_JA 0x00
#define BPF_JEQ 0x10
#define BPF_JGT 0x20
#define BPF_JGE 0x30
#define BPF_JSET 0x40
#define BPF_K 0x00
#define BPF_X 0x08
#define BPF_A 0x10
#define BPF_TAX 0x00
#define BPF_TXA 0x80
#define BPF_STMT(code_, k_) { (uint16_t)(code_), 0, 0, (uint32_t)(k_) }
#define BPF_JUMP(code_, k_, jt_, jf_) \
    { (uint16_t)(code_), (uint8_t)(jt_), (uint8_t)(jf_), (uint32_t)(k_) }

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

static int install_filter(const struct sock_filter *f, unsigned short n) {
    struct sock_fprog prog;
    prog.len = n;
    prog.filter = (struct sock_filter *)f;
    return (int)syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, 0, &prog);
}

static int install_filter_flags(const struct sock_filter *f, unsigned short n,
                                unsigned long flags) {
    struct sock_fprog prog;
    prog.len = n;
    prog.filter = (struct sock_filter *)f;
    return (int)syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, flags, &prog);
}

static void test_nnp_required(void) {
    static const struct sock_filter allow[] = {
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
    };
    /* Linux lets a task with CAP_SYS_ADMIN install a filter without NNP. */
    pid_t p = fork();
    if (p == 0) {
        errno = 0;
        long r = install_filter(allow, 1);
        _exit(r == 0 ? 0 : 9);
    }
    CHECK(p > 0, "nnp-required fork");
    if (p > 0) {
        int st = 0;
        CHECK(waitpid(p, &st, 0) == p && WIFEXITED(st) && WEXITSTATUS(st) == 0,
              "CAP_SYS_ADMIN installs a filter without no_new_privs");
    }
    /* Without CAP_SYS_ADMIN in the effective set it is EACCES again. */
    p = fork();
    if (p == 0) {
        if (drop_effective_caps() != 0) _exit(11);
        errno = 0;
        long r = install_filter(allow, 1);
        _exit(r == -1 && errno == EACCES ? 0 : 10);
    }
    CHECK(p > 0, "nnp-required fork 2");
    if (p > 0) {
        int st = 0;
        CHECK(waitpid(p, &st, 0) == p && WIFEXITED(st) && WEXITSTATUS(st) == 0,
              "filter install without no_new_privs or CAP_SYS_ADMIN is EACCES");
    }
    puts("SECCOMP-NNP-REQUIRED-OK");
}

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
    static const uint32_t good[] = {
        SECCOMP_RET_KILL_PROCESS, SECCOMP_RET_KILL_THREAD,
        SECCOMP_RET_TRAP, SECCOMP_RET_ERRNO,
        SECCOMP_RET_TRACE, SECCOMP_RET_LOG, SECCOMP_RET_ALLOW,
    };
    for (unsigned i = 0; i < sizeof(good) / sizeof(good[0]); i++) {
        uint32_t action = good[i];
        errno = 0;
        long r = syscall(SYS_seccomp, SECCOMP_GET_ACTION_AVAIL, 0, &action);
        if (r != 0) fail("SECCOMP_GET_ACTION_AVAIL known action", r);
    }
    uint32_t action = 0xdeadbeefu;
    errno = 0;
    CHECK(syscall(SYS_seccomp, SECCOMP_GET_ACTION_AVAIL, 0, &action) == -1 &&
              errno == EOPNOTSUPP,
          "unknown seccomp action refused");
    errno = 0;
    CHECK(syscall(SYS_seccomp, SECCOMP_GET_ACTION_AVAIL, 1, &action) == -1 &&
              errno == EINVAL,
          "SECCOMP_GET_ACTION_AVAIL rejects flags");
    errno = 0;
    CHECK(syscall(SYS_seccomp, SECCOMP_GET_ACTION_AVAIL, 0, 0) == -1 &&
              errno == EFAULT,
          "SECCOMP_GET_ACTION_AVAIL rejects NULL");
    puts("SECCOMP-ACTION-OK");
}

static void test_notif_sizes(void) {
    uint16_t sizes[3] = { 0, 0, 0 };
    errno = 0;
    CHECK(syscall(SYS_seccomp, SECCOMP_GET_NOTIF_SIZES, 0, sizes, 0, 0) == 0,
          "GET_NOTIF_SIZES succeeds");
    CHECK(sizes[0] == 80 && sizes[1] == 24 && sizes[2] == 64,
          "GET_NOTIF_SIZES reports struct seccomp_notif/notif_resp/seccomp_data");
    errno = 0;
    CHECK(syscall(SYS_seccomp, SECCOMP_GET_NOTIF_SIZES, 1, sizes, 0, 0) == -1 &&
              errno == EINVAL,
          "GET_NOTIF_SIZES with flags is EINVAL");
    puts("SECCOMP-NOTIF-SIZES-OK");
}

static void test_invalid_filter(void) {
    static const struct sock_filter allow[] = {
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
    };
    static const struct sock_filter not_ret[] = {
        BPF_STMT(BPF_LD | BPF_W | BPF_ABS, 0),
    };
    static const struct sock_filter ja_oob[] = {
        BPF_STMT(BPF_JMP | BPF_JA, 5),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
    };
    static const struct sock_filter abs_oob[] = {
        BPF_STMT(BPF_LD | BPF_W | BPF_ABS, 64),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
    };
    static const struct sock_filter abs_unaligned[] = {
        BPF_STMT(BPF_LD | BPF_W | BPF_ABS, 2),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
    };
    static const struct sock_filter mem_oob[] = {
        BPF_STMT(BPF_LD | BPF_W | BPF_MEM, 16),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
    };
    static const struct sock_filter div_zero[] = {
        BPF_STMT(BPF_ALU | BPF_DIV | BPF_K, 0),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
    };
    static const struct sock_filter unknown[] = {
        BPF_STMT(0x99, 0),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
    };

    errno = 0;
    CHECK(install_filter(allow, 0) == -1 && errno == EINVAL,
          "zero-length filter rejected");
    errno = 0;
    CHECK(install_filter(not_ret, 1) == -1 && errno == EINVAL,
          "filter without final RET rejected");
    errno = 0;
    CHECK(install_filter(ja_oob, 2) == -1 && errno == EINVAL,
          "out-of-range JA rejected");
    errno = 0;
    CHECK(install_filter(abs_oob, 2) == -1 && errno == EINVAL,
          "seccomp_data load past 64 bytes rejected");
    errno = 0;
    CHECK(install_filter(abs_unaligned, 2) == -1 && errno == EINVAL,
          "unaligned seccomp_data load rejected");
    errno = 0;
    CHECK(install_filter(mem_oob, 2) == -1 && errno == EINVAL,
          "BPF memory index 16 rejected");
    errno = 0;
    CHECK(install_filter(div_zero, 2) == -1 && errno == EINVAL,
          "constant division by zero rejected");
    errno = 0;
    CHECK(install_filter(unknown, 2) == -1 && errno == EINVAL,
          "unknown BPF opcode rejected");

    struct sock_fprog bad;
    bad.len = 1;
    bad.filter = (struct sock_filter *)0x1;
    errno = 0;
    CHECK(syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, 0, &bad) == -1 &&
              errno == EFAULT,
          "bad filter pointer is EFAULT");

    errno = 0;
    CHECK(install_filter_flags(allow, 1, 0x40) == -1 && errno == EINVAL,
          "unknown filter flag refused with EINVAL");
    errno = 0;
    CHECK(install_filter_flags(allow, 1, SECCOMP_FILTER_FLAG_TSYNC_ESRCH) == -1 &&
              errno == EINVAL,
          "TSYNC_ESRCH without TSYNC is EINVAL");
    errno = 0;
    CHECK(install_filter_flags(allow, 1, SECCOMP_FILTER_FLAG_NEW_LISTENER) == -1 &&
              errno == EOPNOTSUPP,
          "NEW_LISTENER has no listener fd (EOPNOTSUPP)");
    /* TSYNC is implemented: a single-threaded install shares the chain with
     * the (only) thread of the group and succeeds. */
    errno = 0;
    CHECK(install_filter_flags(allow, 1, SECCOMP_FILTER_FLAG_TSYNC) == 0,
          "TSYNC filter install succeeds");
    puts("SECCOMP-FILTER-INVALID-OK");
}

static void test_filter_errno(void) {
    pid_t p = fork();
    if (p == 0) {
        static const struct sock_filter f[] = {
            BPF_STMT(BPF_LD | BPF_W | BPF_ABS, 0), /* seccomp_data.nr */
            BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, SYS_getpid, 0, 1),
            BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | EPERM),
            BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
        };
        if (install_filter(f, 4) != 0) _exit(40);
        errno = 0;
        if (syscall(SYS_getpid) != -1 || errno != EPERM) _exit(41);
        if (syscall(SYS_getuid) < 0) _exit(42);
        static const char msg[] = "SECCOMP-FILTER-ERRNO-OK\n";
        long w = syscall(SYS_write, 2, msg, sizeof(msg) - 1);
        _exit(w == (long)(sizeof(msg) - 1) ? 0 : 43);
    }
    CHECK(p > 0, "errno filter fork");
    if (p > 0) {
        int st = 0;
        CHECK(waitpid(p, &st, 0) == p && WIFEXITED(st) && WEXITSTATUS(st) == 0,
              "filter ERRNO action and default allow");
    }
    puts("SECCOMP-FILTER-ERRNO-OK");
}

static void test_filter_args(void) {
    pid_t p = fork();
    if (p == 0) {
        static const struct sock_filter f[] = {
            BPF_STMT(BPF_LD | BPF_W | BPF_ABS, 0),
            BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, SYS_write, 0, 3),
            BPF_STMT(BPF_LD | BPF_W | BPF_ABS, 16), /* args[0] */
            BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, 1, 0, 1),
            BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | EACCES),
            BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
        };
        if (install_filter(f, 6) != 0) _exit(50);
        static const char ch = 'X';
        errno = 0;
        if (syscall(SYS_write, 1, &ch, 1) != -1 || errno != EACCES) _exit(51);
        static const char msg[] = "SECCOMP-FILTER-ARG-OK\n";
        long w = syscall(SYS_write, 2, msg, sizeof(msg) - 1);
        _exit(w == (long)(sizeof(msg) - 1) ? 0 : 52);
    }
    CHECK(p > 0, "argument filter fork");
    if (p > 0) {
        int st = 0;
        CHECK(waitpid(p, &st, 0) == p && WIFEXITED(st) && WEXITSTATUS(st) == 0,
              "filter argument check (fd 1)");
    }
    puts("SECCOMP-FILTER-ARG-OK");
}

static void test_filter_arch(void) {
    pid_t p = fork();
    if (p == 0) {
        static const struct sock_filter f[] = {
            BPF_STMT(BPF_LD | BPF_W | BPF_ABS, 4), /* seccomp_data.arch */
            BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, AUDIT_ARCH_X86_64, 1, 0),
            BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_KILL_PROCESS),
            BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
        };
        if (install_filter(f, 4) != 0) _exit(60);
        if (syscall(SYS_getpid) <= 0) _exit(61);
        static const char msg[] = "SECCOMP-FILTER-ARCH-OK\n";
        long w = syscall(SYS_write, 2, msg, sizeof(msg) - 1);
        _exit(w == (long)(sizeof(msg) - 1) ? 0 : 62);
    }
    CHECK(p > 0, "arch filter fork");
    if (p > 0) {
        int st = 0;
        CHECK(waitpid(p, &st, 0) == p && WIFEXITED(st) && WEXITSTATUS(st) == 0,
              "seccomp_data.arch is AUDIT_ARCH_X86_64");
    }
    puts("SECCOMP-FILTER-ARCH-OK");
}

static void test_filter_kill(void) {
    pid_t p = fork();
    if (p == 0) {
        static const struct sock_filter f[] = {
            BPF_STMT(BPF_LD | BPF_W | BPF_ABS, 0),
            BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, SYS_getpid, 0, 1),
            BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_KILL_PROCESS),
            BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
        };
        if (install_filter(f, 4) != 0) _exit(70);
        (void)syscall(SYS_getpid);
        _exit(71); /* must not be reached */
    }
    CHECK(p > 0, "kill filter fork");
    if (p > 0) {
        int st = 0;
        CHECK(waitpid(p, &st, 0) == p, "kill filter waitpid");
        CHECK(WIFSIGNALED(st) && WTERMSIG(st) == SIGSYS,
              "SECCOMP_RET_KILL_PROCESS delivers SIGSYS");
    }
    puts("SECCOMP-FILTER-KILL-OK");
}

static volatile sig_atomic_t trap_seen;
static volatile long trap_saved_rax;

static void sigsys_handler(int sig, siginfo_t *si, void *vctx) {
    (void)sig;
    (void)si;
    trap_seen = 1;
    /* Linux leaves the trapped syscall's own number in the saved
     * `sigcontext.REG_RAX`, and the *handler body* runs with `%rax == 0`
     * (Linux `x64_setup_rt_frame`).  A handler that returns without
     * rewriting `REG_RAX` therefore lets that saved value become the call's
     * result -- it is NOT `-ENOSYS`.  Emitting the real Linux result keeps
     * this probe honest rather than pinning a FerrumOS-only behaviour. */
    if (vctx) {
        ucontext_t *uc = (ucontext_t *)vctx;
        trap_saved_rax = (long)uc->uc_mcontext.gregs[REG_RAX];
    }
}

static volatile int trap_code = -1, trap_errno = -1, trap_syscall = -1;
static volatile unsigned trap_arch;
static volatile unsigned long trap_call_addr, trap_uc_ip;
static volatile int trap_uc_nr = -1;

/*
 * The trap that matters: a `SECCOMP_RET_TRAP` filter carries a 16-bit
 * `SECCOMP_RET_DATA` payload, and Linux delivers it as `si_errno` together
 * with `si_code = SYS_SECCOMP` and `_sifields._sigsys = {call_addr, syscall,
 * arch}`.  Gecko's content sandbox (Chromium's `Trap::SigSys`) rejects a
 * SIGSYS whose `si_errno` is not a positive trap id, so a kernel that only
 * raises the signal without the payload silently turns every brokered
 * syscall into an errno the caller cannot interpret -- in Gecko's case bare
 * `NS_ERROR_FAILURE` (0x80004005), which is what a `file://` document load
 * dies with.
 *
 * The older check above (plain `sa_handler`, no `SA_SIGINFO`) could not see
 * any of that, so it passed on a kernel that never filled the payload in.
 */
static void sigsys_info_handler(int sig, siginfo_t *info, void *ctx) {
    (void)sig;
    trap_seen = 1;
    trap_code = info->si_code;
    trap_errno = info->si_errno;
    trap_syscall = info->si_syscall;
    trap_arch = info->si_arch;
    trap_call_addr = (unsigned long)info->si_call_addr;
    if (ctx) {
        ucontext_t *uc = (ucontext_t *)ctx;
        trap_uc_ip = (unsigned long)uc->uc_mcontext.gregs[REG_RIP];
        trap_uc_nr = (int)uc->uc_mcontext.gregs[REG_RAX];
    }
}

/* Chromium numbers its traps from 1; 7 is representative and non-zero. */
#define TRAP_PAYLOAD 7u

static void test_filter_trap_payload(void) {
    pid_t p = fork();
    if (p == 0) {
        struct sigaction sa;
        memset(&sa, 0, sizeof(sa));
        sa.sa_sigaction = sigsys_info_handler;
        sa.sa_flags = SA_SIGINFO;
        sigemptyset(&sa.sa_mask);
        if (sigaction(SIGSYS, &sa, NULL) != 0) _exit(85);
        static const struct sock_filter f[] = {
            BPF_STMT(BPF_LD | BPF_W | BPF_ABS, 0),
            BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, SYS_getpid, 0, 1),
            BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_TRAP | TRAP_PAYLOAD),
            BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
        };
        if (install_filter(f, 4) != 0) _exit(86);
        errno = 0;
        (void)syscall(SYS_getpid);
        if (!trap_seen) _exit(87);
        /* Linux: si_errno carries the filter's SECCOMP_RET_DATA. */
        if (trap_errno != (int)TRAP_PAYLOAD) _exit(88);
        if (trap_code != 1 /* SYS_SECCOMP */) _exit(89);
        if (trap_syscall != SYS_getpid) _exit(90);
        if (trap_arch != AUDIT_ARCH_X86_64) _exit(91);
        /* The siginfo and the ucontext must describe the same syscall. */
        if (trap_call_addr == 0 || trap_call_addr != trap_uc_ip) _exit(92);
        if (trap_uc_nr != SYS_getpid) _exit(93);
        _exit(0);
    }
    CHECK(p > 0, "trap payload fork");
    if (p > 0) {
        int st = 0;
        CHECK(waitpid(p, &st, 0) == p && WIFEXITED(st) && WEXITSTATUS(st) == 0,
              "SECCOMP_RET_TRAP siginfo carries the filter payload");
        if (WIFEXITED(st) && WEXITSTATUS(st) != 0) {
            printf("     trap payload child exit=%d "
                   "code=%d errno=%d syscall=%d arch=0x%x\n",
                   WEXITSTATUS(st), trap_code, trap_errno, trap_syscall,
                   trap_arch);
        }
    }
    puts("SECCOMP-FILTER-TRAP-PAYLOAD-OK");
}

static void test_filter_trap(void) {
    pid_t p = fork();
    if (p == 0) {
        struct sigaction sa;
        memset(&sa, 0, sizeof(sa));
        sa.sa_sigaction = sigsys_handler;
        sa.sa_flags = SA_SIGINFO;
        sigemptyset(&sa.sa_mask);
        if (sigaction(SIGSYS, &sa, NULL) != 0) _exit(80);
        static const struct sock_filter f[] = {
            BPF_STMT(BPF_LD | BPF_W | BPF_ABS, 0),
            BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, SYS_getpid, 0, 1),
            BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_TRAP),
            BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
        };
        if (install_filter(f, 4) != 0) _exit(81);
        errno = 0;
        long r = syscall(SYS_getpid);
        if (!trap_seen) _exit(83);
        /* The handler did not rewrite REG_RAX, so the call returns the saved
         * syscall number (Linux 6.6, verified on the host).  Accept that or
         * an explicit emulation; reject the old bare -ENOSYS. */
        if (r == -1 && errno == ENOSYS) _exit(82);
        if (trap_saved_rax != (long)SYS_getpid) _exit(85);
        static const char msg[] = "SECCOMP-FILTER-TRAP-OK\n";
        long w = syscall(SYS_write, 2, msg, sizeof(msg) - 1);
        _exit(w == (long)(sizeof(msg) - 1) ? 0 : 84);
    }
    CHECK(p > 0, "trap filter fork");
    if (p > 0) {
        int st = 0;
        CHECK(waitpid(p, &st, 0) == p && WIFEXITED(st) && WEXITSTATUS(st) == 0,
              "SECCOMP_RET_TRAP delivers SIGSYS carrying the trapped syscall number");
    }
    puts("SECCOMP-FILTER-TRAP-OK");
}

static void test_filter_inherit(void) {
    pid_t p = fork();
    if (p == 0) {
        static const struct sock_filter f[] = {
            BPF_STMT(BPF_LD | BPF_W | BPF_ABS, 0),
            BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, SYS_getpid, 0, 1),
            BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | EPERM),
            BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
        };
        if (install_filter(f, 4) != 0) _exit(90);
        errno = 0;
        if (syscall(SYS_getpid) != -1 || errno != EPERM) _exit(91);
        pid_t g = fork();
        if (g == 0) {
            errno = 0;
            _exit(syscall(SYS_getpid) == -1 && errno == EPERM ? 0 : 92);
        }
        int st = 0;
        if (g < 0 || waitpid(g, &st, 0) != g) _exit(93);
        static const char msg[] = "SECCOMP-FILTER-INHERIT-OK\n";
        long w = syscall(SYS_write, 2, msg, sizeof(msg) - 1);
        _exit(WIFEXITED(st) && WEXITSTATUS(st) == 0 &&
                      w == (long)(sizeof(msg) - 1)
                  ? 0
                  : 94);
    }
    CHECK(p > 0, "inherit filter fork");
    if (p > 0) {
        int st = 0;
        CHECK(waitpid(p, &st, 0) == p && WIFEXITED(st) && WEXITSTATUS(st) == 0,
              "filter chain inherited by fork");
    }
    puts("SECCOMP-FILTER-INHERIT-OK");
}

static void test_filter_exec(void) {
    pid_t p = fork();
    if (p == 0) {
        static const struct sock_filter f[] = {
            BPF_STMT(BPF_LD | BPF_W | BPF_ABS, 0),
            BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, SYS_getpid, 0, 1),
            BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | EPERM),
            BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
        };
        if (install_filter(f, 4) != 0) _exit(100);
        char *argv[] = { (char *)"seccompprobe", (char *)"exec-helper", NULL };
        char *envp[] = { NULL };
        syscall(SYS_execve, "/disk/bin/seccompprobe", argv, envp);
        _exit(101);
    }
    CHECK(p > 0, "exec filter fork");
    if (p > 0) {
        int st = 0;
        CHECK(waitpid(p, &st, 0) == p && WIFEXITED(st) && WEXITSTATUS(st) == 0,
              "filter chain preserved across execve");
    }
    puts("SECCOMP-FILTER-EXEC-OK");
}

static void test_filter_stack(void) {
    pid_t p = fork();
    if (p == 0) {
        static const struct sock_filter deny_pid[] = {
            BPF_STMT(BPF_LD | BPF_W | BPF_ABS, 0),
            BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, SYS_getpid, 0, 1),
            BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | EPERM),
            BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
        };
        static const struct sock_filter deny_uid[] = {
            BPF_STMT(BPF_LD | BPF_W | BPF_ABS, 0),
            BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, SYS_getuid, 0, 1),
            BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | EPERM),
            BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
        };
        if (install_filter(deny_pid, 4) != 0) _exit(110);
        if (install_filter(deny_uid, 4) != 0) _exit(111);
        errno = 0;
        if (syscall(SYS_getpid) != -1 || errno != EPERM) _exit(112);
        errno = 0;
        if (syscall(SYS_getuid) != -1 || errno != EPERM) _exit(113);
        if (syscall(SYS_getgid) < 0) _exit(114);
        static const char msg[] = "SECCOMP-FILTER-STACK-OK\n";
        long w = syscall(SYS_write, 2, msg, sizeof(msg) - 1);
        _exit(w == (long)(sizeof(msg) - 1) ? 0 : 115);
    }
    CHECK(p > 0, "stack filter fork");
    if (p > 0) {
        int st = 0;
        CHECK(waitpid(p, &st, 0) == p && WIFEXITED(st) && WEXITSTATUS(st) == 0,
              "two stacked filter programs are both enforced");
    }
    puts("SECCOMP-FILTER-STACK-OK");
}

static void test_filter_cow(void) {
    static const struct sock_filter deny_pid[] = {
        BPF_STMT(BPF_LD | BPF_W | BPF_ABS, 0),
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, SYS_getpid, 0, 1),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | EPERM),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
    };
    static const struct sock_filter deny_uid[] = {
        BPF_STMT(BPF_LD | BPF_W | BPF_ABS, 0),
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, SYS_getuid, 0, 1),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | EPERM),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
    };
    /* This installs on the probe itself; do it last. */
    CHECK(install_filter(deny_pid, 4) == 0, "cow parent install");
    pid_t p = fork();
    if (p == 0) {
        if (install_filter(deny_uid, 4) != 0) _exit(120);
        errno = 0;
        if (syscall(SYS_getpid) != -1 || errno != EPERM) _exit(121);
        errno = 0;
        if (syscall(SYS_getuid) != -1 || errno != EPERM) _exit(122);
        _exit(0);
    }
    CHECK(p > 0, "cow filter fork");
    if (p > 0) {
        int st = 0;
        CHECK(waitpid(p, &st, 0) == p && WIFEXITED(st) && WEXITSTATUS(st) == 0,
              "child filter install is copy-on-write");
    }
    errno = 0;
    CHECK(syscall(SYS_getpid) == -1 && errno == EPERM,
          "parent keeps its own filter after child install");
    if (syscall(SYS_getuid) < 0) {
        fail("parent getuid still allowed", -1);
    }
    puts("SECCOMP-FILTER-COW-OK");
}

int main(int argc, char **argv) {
    setvbuf(stdout, NULL, _IONBF, 0);
    if (argc > 1 && strcmp(argv[1], "exec-helper") == 0) {
        errno = 0;
        if (syscall(SYS_getpid) == -1 && errno == EPERM) return 0;
        return 1;
    }
    puts("SECCOMP-PROBE start");
    test_nnp_required();
    test_flags();
    test_nnp_inherit();
    test_strict_kill();
    test_strict_allowed();
    test_action_avail();
    test_notif_sizes();
    test_invalid_filter();
    test_filter_errno();
    test_filter_args();
    test_filter_arch();
    test_filter_kill();
    test_filter_trap();
    test_filter_trap_payload();
    test_filter_inherit();
    test_filter_exec();
    test_filter_stack();
    test_filter_cow();
    if (failures != 0) {
        printf("SECCOMP-FAILED failures=%d\n", failures);
        return 1;
    }
    puts("SECCOMP-OK");
    return 0;
}
