/*
 * FerrumOS Linux-ABI probe: the `SECCOMP_RET_TRAP` siginfo contract.
 *
 * Gecko's content sandbox is Chromium's seccomp-bpf layer.  Its SIGSYS handler
 * (`Trap::SigSys` in security/sandbox/chromium/.../seccomp-bpf/trap.cc) does
 * this before it will run any brokered syscall handler:
 *
 *   if (nr != LINUX_SIGSYS || info->si_code != SYS_SECCOMP || !ctx ||
 *       info->si_errno <= 0 ||
 *       (size_t)info->si_errno > trap_array_size_)
 *     return;                          // "Unexpected SIGSYS received."
 *
 *   struct arch_sigsys sigsys;         // { void *ip; int nr; uint arch; }
 *   sigsys.ip   = info->si_call_addr;
 *   sigsys.nr   = info->si_syscall;
 *   sigsys.arch = info->si_arch;
 *   if (sigsys.ip != (void*)SECCOMP_IP(ctx) ||
 *       sigsys.nr != (int)SECCOMP_SYSCALL(ctx) ||
 *       sigsys.arch != SECCOMP_ARCH)
 *     SANDBOX_DIE("Sanity checks are failing after receiving SIGSYS.");
 *
 *   rc = trap.fnc(data, aux);
 *   Syscall::PutValueInUcontext(rc, ctx);   // SECCOMP_RESULT(ctx) = rc
 *
 * The kernel must therefore put the filter's 16-bit SECCOMP_RET_DATA payload
 * in `si_errno`, `SYS_SECCOMP` in `si_code`, and the trapping instruction
 * pointer / syscall number / AUDIT_ARCH_* in `_sifields._sigsys`.  A zero
 * `si_errno` makes the handler drop the trap, so a brokered `openat` becomes
 * an errno Gecko has no name for and `nsresultForErrno` maps it to bare
 * NS_ERROR_FAILURE (0x80004005) -- the code a `file://` document load dies
 * with.
 *
 * The expected values in this file were taken from a real Linux kernel with
 * `trap_siginfo_oracle.c` (see tests/firefox/NOTES-content-load.md):
 *
 *   si_code = 1 (SYS_SECCOMP), si_errno = filter payload,
 *   si_syscall = the trapping syscall, si_arch = AUDIT_ARCH_X86_64,
 *   si_call_addr = the trapping instruction pointer, and at handler entry
 *   RAX still holds the syscall number, which the handler replaces.
 *
 * This probe exits non-zero with a distinct code per broken field, so the
 * serial gate cannot pass on a partial contract.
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

#ifndef SYS_seccomp
#define SYS_seccomp 317
#endif
#ifndef SYS_getpid
#define SYS_getpid 39
#endif
#ifndef SYS_getppid
#define SYS_getppid 110
#endif
#define SECCOMP_SET_MODE_FILTER 1
#define SECCOMP_RET_TRAP 0x00030000u
#define SECCOMP_RET_ALLOW 0x7fff0000u
#ifndef SYS_SECCOMP
#define SYS_SECCOMP 1
#endif
#ifndef AUDIT_ARCH_X86_64
#define AUDIT_ARCH_X86_64 0xC000003Eu
#endif

struct sock_filter {
    uint16_t code;
    uint8_t jt;
    uint8_t jf;
    uint32_t k;
};
struct sock_fprog {
    uint16_t len;
    struct sock_filter *filter;
};
#define BPF_LD 0x00
#define BPF_W 0x00
#define BPF_ABS 0x20
#define BPF_JMP 0x05
#define BPF_JEQ 0x10
#define BPF_K 0x00
#define BPF_RET 0x06
#define BPF_STMT(code_, k_) { (uint16_t)(code_), 0, 0, (uint32_t)(k_) }
#define BPF_JUMP(code_, k_, jt_, jf_) \
    { (uint16_t)(code_), (uint8_t)(jt_), (uint8_t)(jf_), (uint32_t)(k_) }

/* Chromium numbers its traps from 1 and rejects 0, so a non-zero payload is
 * the representative case. */
#define TRAP_ID 7u

static int failures;

static void check(int ok, const char *what)
{
    if (!ok) {
        printf("FAIL %s\n", what);
        failures++;
    } else {
        printf("ok   %s\n", what);
    }
}

static volatile sig_atomic_t saw_sigsys;
static volatile int h_code = -1, h_errno = -1, h_syscall = -1;
static volatile unsigned h_arch;
static volatile unsigned long h_call_addr, h_uc_ip;
static volatile int h_uc_syscall = -1;
static volatile int h_errno_gate_ok, h_sanity_ok;

/* Chromium's SECCOMP_* accessors for x86_64. */
#define SECCOMP_RESULT(ctx) ((ctx)->uc_mcontext.gregs[REG_RAX])
#define SECCOMP_SYSCALL(ctx) ((ctx)->uc_mcontext.gregs[REG_RAX])
#define SECCOMP_IP(ctx) ((ctx)->uc_mcontext.gregs[REG_RIP])

static void sigsys_handler(int nr, siginfo_t *info, void *void_ctx)
{
    (void)nr;
    ucontext_t *ctx = (ucontext_t *)void_ctx;
    saw_sigsys = 1;

    h_code = info->si_code;
    h_errno = info->si_errno;
    h_syscall = info->si_syscall;
    h_arch = info->si_arch;
    h_call_addr = (unsigned long)info->si_call_addr;
    h_uc_ip = (unsigned long)SECCOMP_IP(ctx);
    h_uc_syscall = (int)SECCOMP_SYSCALL(ctx);

    /* Replay Chromium's first gate exactly. */
    h_errno_gate_ok = (h_code == SYS_SECCOMP) && (h_errno > 0) &&
                      (h_errno <= (int)TRAP_ID);
    /* And its sanity checks. */
    h_sanity_ok = (h_call_addr == h_uc_ip) &&
                  (h_syscall == h_uc_syscall) &&
                  (h_arch == AUDIT_ARCH_X86_64);
    if (!h_errno_gate_ok || !h_sanity_ok) {
        /* Chromium returns here without touching the ucontext. */
        return;
    }

    /* A working brokered trap rewrites the syscall result, which is how the
     * sandbox broker answers an `openat` it mediated.  Use a value the real
     * syscall can never produce so the test is unambiguous. */
    SECCOMP_RESULT(ctx) = 424242;
}

static int install(uint32_t action, int nr)
{
    struct sock_filter f[] = {
        BPF_STMT(BPF_LD | BPF_W | BPF_ABS, 0),
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, (uint32_t)nr, 0, 1),
        BPF_STMT(BPF_RET | BPF_K, action),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
    };
    struct sock_fprog prog;
    prog.len = (uint16_t)(sizeof(f) / sizeof(f[0]));
    prog.filter = f;
    return (int)syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, 0, &prog);
}

static void child_test(void)
{
    struct sigaction sa;

    memset(&sa, 0, sizeof(sa));
    sa.sa_sigaction = sigsys_handler;
    sa.sa_flags = SA_SIGINFO;
    sigemptyset(&sa.sa_mask);
    if (sigaction(SIGSYS, &sa, NULL) != 0) _exit(70);
    if (prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0) _exit(71);
    if (install(SECCOMP_RET_TRAP | TRAP_ID, SYS_getppid) != 0) _exit(72);

    errno = 0;
    long rc = syscall(SYS_getppid);

    /* Distinct exit codes so the failure names the broken field, and so the
     * parent's serial transcript is actionable without a debugger. */
    if (!saw_sigsys) _exit(73);
    if (h_errno <= 0) _exit(74);              /* si_errno payload missing */
    if (h_errno != (int)TRAP_ID) _exit(75);   /* payload wrong */
    if (h_code != SYS_SECCOMP) _exit(76);     /* si_code wrong */
    if (!h_errno_gate_ok) _exit(77);          /* Chromium drops the trap */
    if (!h_sanity_ok) _exit(78);              /* siginfo/ucontext disagree */
    if (rc != 424242) _exit(79);              /* handler's value not honoured */
    _exit(0);
}

int main(void)
{
    pid_t p;
    int st = 0;

    puts("SECCOMP-TRAP-SIGINFO-PROBE");

    p = fork();
    if (p == 0) child_test();
    check(p > 0, "trap fork");
    if (p > 0) {
        if (waitpid(p, &st, 0) != p) {
            check(0, "waitpid");
        } else if (WIFEXITED(st)) {
            int code = WEXITSTATUS(st);
            check(code == 0, "SECCOMP_RET_TRAP siginfo matches Linux");
            if (code != 0) printf("     child exit code=%d\n", code);
        } else {
            check(0, "trap child exited normally");
        }
    }

    if (failures) {
        printf("SECCOMP-TRAP-SIGINFO-FAIL (%d)\n", failures);
        return 1;
    }
    puts("SECCOMP-TRAP-SIGINFO-OK");
    return 0;
}
