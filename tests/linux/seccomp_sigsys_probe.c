/*
 * FerrumOS `SECCOMP_RET_TRAP` SIGSYS ABI probe.
 *
 * A `SECCOMP_RET_TRAP` handler is the only way a userspace sandbox can
 * emulate a blocked syscall, and every real consumer (Chromium's
 * `sandbox::Trap::SigSys`, and therefore Firefox/Gecko, plus anything built
 * on `libseccomp`'s trap support) reads the trap out of `siginfo_t` and the
 * register file in `ucontext_t`.  This probe pins that contract down:
 *
 *   1. `si_code` is `SYS_SECCOMP`, not `SI_USER`.
 *   2. `si_errno` is the filter's 16-bit `SECCOMP_RET_DATA`.
 *   3. `si_call_addr` is the faulting instruction (the `syscall`
 *      instruction's address), `si_syscall` is the trapped number and
 *      `si_arch` is `AUDIT_ARCH_X86_64`.
 *   4. `ucontext_t` is the real 968-byte x86_64 layout: `uc_mcontext.gregs`
 *      holds the interrupted registers, with `REG_RAX` == `si_syscall` and
 *      `REG_RIP` == `si_call_addr`.
 *   5. Rewriting `REG_RAX` in the handler changes the trapped syscall's
 *      return value, which is the whole point of the mechanism.
 *   6. A SIGSYS blocked in the *trapping thread* is reset to SIG_DFL by
 *      `force_sig_info` and is fatal; a SIGSYS blocked only in a sibling
 *      leaves the trapping thread's handler working.  (The blocked mask is
 *      per thread on Linux.)
 *
 * Any failure prints `SECCOMP-SIGSYS-FAIL: ...` and exits non-zero.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <sched.h>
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
#include <ucontext.h>

#ifndef SYS_seccomp
#define SYS_seccomp 317
#endif
#ifndef SYS_getpid
#define SYS_getpid 39
#endif
#ifndef SYS_getppid
#define SYS_getppid 110
#endif
#ifndef SECCOMP_SET_MODE_FILTER
#define SECCOMP_SET_MODE_FILTER 1
#endif
#ifndef SECCOMP_RET_TRAP
#define SECCOMP_RET_TRAP 0x00030000u
#endif
#ifndef SECCOMP_RET_ALLOW
#define SECCOMP_RET_ALLOW 0x7fff0000u
#endif
#ifndef AUDIT_ARCH_X86_64
#define AUDIT_ARCH_X86_64 0xC000003Eu
#endif
#ifndef SYS_SECCOMP
#define SYS_SECCOMP 1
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
#define BPF_JMP 0x05
#define BPF_RET 0x06
#define BPF_W 0x00
#define BPF_ABS 0x20
#define BPF_JEQ 0x10
#define BPF_K 0x00
#define BPF_STMT(code, k) { (uint16_t)(code), 0, 0, k }
#define BPF_JUMP(code, k, jt, jf) { (uint16_t)(code), jt, jf, k }

#define FAILF(...)                                                    \
    do {                                                              \
        fprintf(stderr, "SECCOMP-SIGSYS-FAIL: " __VA_ARGS__);          \
        fprintf(stderr, "\n");                                        \
        _exit(90);                                                    \
    } while (0)

/* The filter's RET_DATA.  Chromium numbers its traps from 1; a consumer that
 * sees 0 rejects the signal outright, so 3 also proves the data is carried
 * through rather than being a constant 1. */
#define TRAP_TAG 3

static volatile int handler_calls;
static volatile int seen_si_code;
static volatile int seen_si_errno;
static volatile int seen_si_syscall;
static volatile unsigned int seen_si_arch;
static volatile void *seen_call_addr;
static volatile unsigned long seen_ip;
static volatile unsigned long seen_ax;
static volatile unsigned long long seen_gregs_ok;

/* A replacement value the handler puts into REG_RAX.  It is not a plausible
 * syscall result, so seeing it in the caller proves the ucontext rewrite is
 * what took effect. */
#define EMULATED_RESULT 0x5eed1234L

/* Markers must survive `_exit()` in a forked child: `_exit` does not flush
 * stdio, so `puts()` there can be discarded before the parent's harness ever
 * sees it.  Write straight to the unbuffered stderr stream instead. */
static void say(const char *s) {
    size_t n = strlen(s);
    if (write(2, s, n) < 0) { /* marker is best-effort */ }
    if (write(2, "\n", 1) < 0) { /* marker is best-effort */ }
}

static void sigsys_handler(int sig, siginfo_t *si, void *vctx) {
    (void)sig;
    ucontext_t *uc = (ucontext_t *)vctx;
    if (!si || !uc) FAILF("handler got a NULL siginfo/ucontext");

    handler_calls++;
    seen_si_code = si->si_code;
    seen_si_errno = si->si_errno;
    seen_si_syscall = si->si_syscall;
    seen_si_arch = si->si_arch;
    seen_call_addr = si->si_call_addr;
    seen_ip = (unsigned long)uc->uc_mcontext.gregs[REG_RIP];
    seen_ax = (unsigned long)uc->uc_mcontext.gregs[REG_RAX];

    /* The sandbox contract: emulate the trapped syscall by writing the
     * result into the saved register file. */
    uc->uc_mcontext.gregs[REG_RAX] = EMULATED_RESULT;
}

static int install_trap_filter(int syscall_nr, int data) {
    struct sock_filter f[] = {
        BPF_STMT(BPF_LD | BPF_W | BPF_ABS, 0), /* seccomp_data.nr */
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, (uint32_t)syscall_nr, 0, 1),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_TRAP | (uint32_t)data),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
    };
    struct sock_fprog prog;
    prog.len = (unsigned short)(sizeof(f) / sizeof(f[0]));
    prog.filter = f;
    if (prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0) return -1;
    return (int)syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, 0, &prog);
}

/* ------------------------------------------------------------------ */
/* 1. siginfo + ucontext contents, and the emulated return value.     */
/* ------------------------------------------------------------------ */
static void test_siginfo_and_emulation(void) {
    pid_t p = fork();
    if (p == 0) {
        struct sigaction sa;
        memset(&sa, 0, sizeof(sa));
        sa.sa_sigaction = sigsys_handler;
        sa.sa_flags = SA_SIGINFO | SA_NODEFER;
        sigemptyset(&sa.sa_mask);
        if (sigaction(SIGSYS, &sa, NULL) != 0) FAILF("sigaction(SIGSYS)");

        if (install_trap_filter(SYS_getppid, TRAP_TAG) != 0)
            FAILF("installing the TRAP filter failed: %s", strerror(errno));

        errno = 0;
        long r = syscall(SYS_getppid);

        if (handler_calls != 1) FAILF("handler ran %d times, expected 1", handler_calls);

        if (seen_si_code != SYS_SECCOMP)
            FAILF("si_code=%d, expected SYS_SECCOMP(%d) - not a seccomp signal",
                  seen_si_code, SYS_SECCOMP);
        if (seen_si_errno != TRAP_TAG)
            FAILF("si_errno=%d, expected the filter's RET_DATA (%d)",
                  seen_si_errno, TRAP_TAG);
        if (seen_si_syscall != SYS_getppid)
            FAILF("si_syscall=%d, expected %d", seen_si_syscall, SYS_getppid);
        if (seen_si_arch != (unsigned int)AUDIT_ARCH_X86_64)
            FAILF("si_arch=%#x, expected AUDIT_ARCH_X86_64(%#x)",
                  seen_si_arch, (unsigned int)AUDIT_ARCH_X86_64);

        /* The saved register file must describe the interrupted syscall. */
        if ((int)seen_ax != SYS_getppid)
            FAILF("ucontext REG_RAX=%#lx, expected the trapped syscall number %d",
                  seen_ax, SYS_getppid);
        if (seen_call_addr == NULL)
            FAILF("si_call_addr is NULL");
        if ((unsigned long)seen_call_addr != seen_ip)
            FAILF("si_call_addr=%p != ucontext REG_RIP=%#lx",
                  (void *)seen_call_addr, seen_ip);

        /* Chromium's handler rejects a mismatched pair outright. */
        if ((long)r != EMULATED_RESULT)
            FAILF("trapped syscall returned %ld (errno=%d), expected the "
                  "handler's REG_RAX value %ld - the ucontext rewrite was lost",
                  r, errno, EMULATED_RESULT);

        say("SECCOMP-SIGSYS-INFO-OK");
        say("SECCOMP-SIGSYS-EMULATE-OK");
        _exit(0);
    }
    if (p < 0) FAILF("fork");
    int st = 0;
    if (waitpid(p, &st, 0) != p) FAILF("waitpid");
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 0)
        FAILF("siginfo/emulation child failed (status %#x)", st);
}

/* ------------------------------------------------------------------ */
/* 2. A SIGSYS blocked in the trapping thread is forced to SIG_DFL.   */
/* ------------------------------------------------------------------ */
/* Linux `force_sig_seccomp()` calls
 * `force_sig_info_to_task(..., HANDLER_CURRENT)`, which resets an ignored
 * *or blocked* SIGSYS to SIG_DFL and unblocks it.  The signal is then the
 * fatal default action, so neither a signal mask nor `SIG_IGN` can be used to
 * switch trap delivery off.  The mask consulted is the *trapping thread's*:
 * Linux keeps `blocked` per task, so a sibling's mask cannot disarm it. */
static void test_blocked_sigsys_is_fatal(void) {
    pid_t p = fork();
    if (p == 0) {
        struct sigaction sa;
        memset(&sa, 0, sizeof(sa));
        sa.sa_sigaction = sigsys_handler;
        sa.sa_flags = SA_SIGINFO | SA_NODEFER;
        sigemptyset(&sa.sa_mask);
        if (sigaction(SIGSYS, &sa, NULL) != 0) _exit(60);

        sigset_t block;
        sigemptyset(&block);
        sigaddset(&block, SIGSYS);
        if (sigprocmask(SIG_BLOCK, &block, NULL) != 0) _exit(61);

        if (install_trap_filter(SYS_getppid, TRAP_TAG) != 0) _exit(62);
        (void)syscall(SYS_getppid);
        _exit(0); /* not reached: the default action is fatal */
    }
    if (p < 0) FAILF("fork");
    int st = 0;
    if (waitpid(p, &st, 0) != p) FAILF("waitpid");
    if (!WIFSIGNALED(st) || WTERMSIG(st) != SIGSYS)
        FAILF("SIGSYS blocked in the trapping thread: status %#x, "
              "expected WIFSIGNALED(SIGSYS)", st);
    say("SECCOMP-SIGSYS-BLOCKED-FATAL-OK");
}

/* ------------------------------------------------------------------ */
/* 3. A sibling's block must not disarm the trapping thread.           */
/* ------------------------------------------------------------------ */
/* This is the Firefox content-process shape: glibc's `pthread_create`
 * blocks every signal in the *creating thread* around `clone`, and a worker
 * may block SIGSYS itself.  Linux delivers the seccomp trap to the thread
 * that executed the syscall, whose own mask is clear, so the handler must
 * run.  A group-wide mask turns that sibling block into a fatal SIGSYS. */
static volatile int sibling_ready;
static void *blocking_sibling(void *arg) {
    (void)arg;
    sigset_t set;
    sigemptyset(&set);
    sigaddset(&set, SIGSYS);
    if (pthread_sigmask(SIG_BLOCK, &set, NULL) != 0) _exit(71);
    __atomic_store_n(&sibling_ready, 1, __ATOMIC_RELEASE);
    for (;;) pause();
    return NULL;
}

static void test_sibling_block_does_not_disarm(void) {
    pid_t p = fork();
    if (p == 0) {
        struct sigaction sa;
        memset(&sa, 0, sizeof(sa));
        sa.sa_sigaction = sigsys_handler;
        sa.sa_flags = SA_SIGINFO | SA_NODEFER;
        sigemptyset(&sa.sa_mask);
        if (sigaction(SIGSYS, &sa, NULL) != 0) _exit(70);

        pthread_t th;
        if (pthread_create(&th, NULL, blocking_sibling, NULL) != 0)
            _exit(71);
        while (!__atomic_load_n(&sibling_ready, __ATOMIC_ACQUIRE)) sched_yield();

        if (install_trap_filter(SYS_getppid, TRAP_TAG) != 0) _exit(72);
        handler_calls = 0;
        long r = syscall(SYS_getppid);
        if (handler_calls != 1) _exit(73);
        if (r != EMULATED_RESULT) _exit(74);
        say("SECCOMP-SIGSYS-SIBLING-BLOCK-OK");
        _exit(0);
    }
    if (p < 0) FAILF("fork");
    int st = 0;
    if (waitpid(p, &st, 0) != p) FAILF("waitpid");
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 0)
        FAILF("a sibling's SIGSYS block disarmed the trapping thread "
              "(status %#x)", st);
}

static void test_ignored_sigsys_is_fatal(void) {
    pid_t p = fork();
    if (p == 0) {
        struct sigaction sa;
        memset(&sa, 0, sizeof(sa));
        sa.sa_handler = SIG_IGN;
        sigemptyset(&sa.sa_mask);
        if (sigaction(SIGSYS, &sa, NULL) != 0) _exit(80);
        if (install_trap_filter(SYS_getppid, TRAP_TAG) != 0) _exit(81);
        (void)syscall(SYS_getppid);
        _exit(82); /* not reached */
    }
    if (p < 0) FAILF("fork");
    int st = 0;
    if (waitpid(p, &st, 0) != p) FAILF("waitpid");
    if (!WIFSIGNALED(st) || WTERMSIG(st) != SIGSYS)
        FAILF("ignored SIGSYS: status %#x, expected WIFSIGNALED(SIGSYS)", st);
    say("SECCOMP-SIGSYS-IGNORED-FATAL-OK");
}

/* ------------------------------------------------------------------ */
/* 4. A trap inside the handler must not recurse unboundedly.         */
/* ------------------------------------------------------------------ */
static void test_no_recursion(void) {
    pid_t p = fork();
    if (p == 0) {
        struct sigaction sa;
        memset(&sa, 0, sizeof(sa));
        sa.sa_sigaction = sigsys_handler;
        sa.sa_flags = SA_SIGINFO | SA_NODEFER;
        sigemptyset(&sa.sa_mask);
        if (sigaction(SIGSYS, &sa, NULL) != 0) _exit(70);
        if (install_trap_filter(SYS_getppid, TRAP_TAG) != 0) _exit(71);
        /* The handler does no syscalls which are trapped, so a single call
         * must produce exactly one delivery even with SA_NODEFER set. */
        for (int i = 0; i < 4; i++) {
            errno = 0;
            long r = syscall(SYS_getppid);
            if ((long)r != EMULATED_RESULT) _exit(72);
        }
        if (handler_calls != 4) _exit(73);
        say("SECCOMP-SIGSYS-REPEAT-OK");
        _exit(0);
    }
    if (p < 0) FAILF("fork");
    int st = 0;
    if (waitpid(p, &st, 0) != p) FAILF("waitpid");
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 0)
        FAILF("repeat child failed (status %#x)", st);
}

/* ------------------------------------------------------------------ */
/* 5. The 16-bit RET_DATA is passed through unchanged, including 0.   */
/* ------------------------------------------------------------------ */
/* Linux `force_sig_seccomp()` copies `data & SECCOMP_RET_DATA` into
 * `si_errno` with no substitution.  A consumer that requires a nonzero value
 * (Chromium/Gecko does) is a *consumer* policy; the kernel must not invent a
 * value.  This pins the raw pass-through. */
static volatile int zero_data_calls;
static void zero_handler(int sig, siginfo_t *si, void *vctx) {
    (void)sig;
    if (si) zero_data_calls = si->si_errno + 1; /* +1 so 0 is distinguishable */
    ((ucontext_t *)vctx)->uc_mcontext.gregs[REG_RAX] = 0;
}

static void test_zero_trap_data_is_preserved(void) {
    pid_t p = fork();
    if (p == 0) {
        struct sigaction sa;
        memset(&sa, 0, sizeof(sa));
        sa.sa_sigaction = zero_handler;
        sa.sa_flags = SA_SIGINFO | SA_NODEFER;
        sigemptyset(&sa.sa_mask);
        if (sigaction(SIGSYS, &sa, NULL) != 0) _exit(50);
        /* install_trap_filter with data 0 must still trap. */
        if (install_trap_filter(SYS_getppid, 0) != 0) _exit(51);
        (void)syscall(SYS_getppid);
        if (zero_data_calls != 1)
            FAILF("si_errno for RET_DATA 0 was %d, expected 0",
                  zero_data_calls - 1);
        say("SECCOMP-SIGSYS-ZERODATA-OK");
        _exit(0);
    }
    if (p < 0) FAILF("fork");
    int st = 0;
    if (waitpid(p, &st, 0) != p) FAILF("waitpid");
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 0)
        FAILF("zero-data child failed (status %#x)", st);
}

int main(void) {
    /* glibc must expose the Linux siginfo/ucontext layout this probe reads;
     * if the host headers hide it the test would not be testing the kernel. */
    if (sizeof(siginfo_t) != 128) FAILF("sizeof(siginfo_t)=%zu", sizeof(siginfo_t));
    if (sizeof(ucontext_t) != 968) FAILF("sizeof(ucontext_t)=%zu", sizeof(ucontext_t));

    test_siginfo_and_emulation();
    test_blocked_sigsys_is_fatal();
    test_sibling_block_does_not_disarm();
    test_ignored_sigsys_is_fatal();
    test_no_recursion();
    test_zero_trap_data_is_preserved();
    say("SECCOMP-SIGSYS-OK");
    return 0;
}
