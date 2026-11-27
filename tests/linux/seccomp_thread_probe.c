/*
 * FerrumOS `SECCOMP_RET_TRAP` thread-directed delivery probe.
 *
 * Linux delivers a `SECCOMP_RET_TRAP` verdict with
 * `force_sig_info_to_task(..., current, HANDLER_CURRENT)`, i.e. with
 * `PIDTYPE_PID`: the signal belongs to the *thread that executed the trapped
 * syscall*.  It is not a thread-group signal, and it must not be visible in a
 * sibling's pending set.
 *
 * This probe pins that contract, because a kernel that queues the trap on the
 * group leader still passes a single-threaded test while:
 *
 *   - a sibling can observe (or be expected to deliver) a signal whose
 *     `siginfo` describes another thread's `REG_RIP`/`REG_RAX`;
 *   - a trap whose trapping thread never returns through the syscall-return
 *     path is stranded in the group's pending set forever, which is exactly
 *     the `pending=0x40000000` (SIGSYS) state seen in a live run;
 *   - a process-wide `sigpending()` reports a signal that no thread can take.
 *
 * It passes on real Linux (host oracle) and must pass here.
 *
 * Checks:
 *   T1  a worker thread's trap is delivered to that worker (`gettid` match)
 *   T2  the handler's `REG_RAX` rewrite is the trapped call's result
 *   T3  the leader's `sigpending()` is empty after the trap is handled
 *   T4  two workers trapping concurrently each get their own trap, and the
 *       handler never runs on the leader
 */
#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <ucontext.h>
#include <unistd.h>

#ifndef SYS_seccomp
#define SYS_seccomp 317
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

#define FAILF(...)                                                     \
    do {                                                               \
        fprintf(stderr, "SECCOMP-THREAD-FAIL: " __VA_ARGS__);           \
        fprintf(stderr, "\n");                                         \
        _exit(90);                                                     \
    } while (0)

/* Per-trap tag, so two concurrent workers cannot be confused for each other. */
#define TRAP_TAG_A 11
#define TRAP_TAG_B 12

/* The value the handler writes into REG_RAX.  Not a plausible getpid()
 * result, so seeing it in the caller proves the ucontext rewrite took effect
 * rather than the call having really run. */
#define EMULATED_A 0x5eed0011L
#define EMULATED_B 0x5eed0022L

static volatile pid_t handler_tid;      /* tid the handler ran on */
static volatile int handler_calls;
static volatile int handler_errno;
static volatile int handler_syscall;
static volatile pid_t leader_tid;
static volatile int handler_on_leader;

static void sigsys_handler(int sig, siginfo_t *si, void *vctx) {
    (void)sig;
    ucontext_t *uc = (ucontext_t *)vctx;
    if (!si || !uc) FAILF("handler got a NULL siginfo/ucontext");

    pid_t me = (pid_t)syscall(SYS_gettid);
    handler_tid = me;
    handler_calls++;
    handler_errno = si->si_errno;
    handler_syscall = si->si_syscall;
    if (me == leader_tid) handler_on_leader = 1;

    /* The sandbox contract: emulate the trapped call by rewriting the saved
     * register file.  The tag selects which worker this trap belongs to. */
    if (si->si_errno == TRAP_TAG_A) {
        uc->uc_mcontext.gregs[REG_RAX] = EMULATED_A;
    } else if (si->si_errno == TRAP_TAG_B) {
        uc->uc_mcontext.gregs[REG_RAX] = EMULATED_B;
    } else {
        FAILF("unexpected si_errno=%d (expected %d or %d)",
              si->si_errno, TRAP_TAG_A, TRAP_TAG_B);
    }
}

/* Install a filter that TRAPs exactly one syscall number and allows the rest. */
static int install_trap_filter(long nr, unsigned tag) {
    struct sock_filter code[] = {
        BPF_STMT(BPF_LD | BPF_W | BPF_ABS, 0 /* seccomp_data.nr */),
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, (uint32_t)nr, 0, 1),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_TRAP | tag),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
    };
    struct sock_fprog prog;
    prog.len = (unsigned short)(sizeof(code) / sizeof(code[0]));
    prog.filter = code;
    if (prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0) return -1;
    return (int)syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, 0, &prog);
}

struct worker_arg {
    long nr;
    unsigned tag;
    long want;
    int rc;
    pid_t tid;
};

static void *worker(void *p) {
    struct worker_arg *a = (struct worker_arg *)p;
    a->tid = (pid_t)syscall(SYS_gettid);
    if (install_trap_filter(a->nr, a->tag) != 0) {
        a->rc = -1000 - errno;
        return NULL;
    }
    /* This is the trapped call.  With the filter installed the kernel must
     * deliver SIGSYS here and the handler's REG_RAX value is what we see. */
    long got = syscall(a->nr);
    a->rc = (got == a->want) ? 0 : (int)(got & 0xffff);
    return NULL;
}

static void check_pending_empty(const char *where) {
    sigset_t set;
    sigemptyset(&set);
    if (sigpending(&set) != 0) FAILF("%s: sigpending failed errno=%d", where, errno);
    if (sigismember(&set, SIGSYS)) {
        FAILF("%s: SIGSYS is pending on the leader after the trap was handled "
              "-- a thread-directed trap leaked into the group's pending set",
              where);
    }
}

int main(void) {
    leader_tid = (pid_t)syscall(SYS_gettid);

    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_sigaction = sigsys_handler;
    sa.sa_flags = SA_SIGINFO;
    sigemptyset(&sa.sa_mask);
    if (sigaction(SIGSYS, &sa, NULL) != 0) FAILF("sigaction errno=%d", errno);

    /* T1/T2/T3: one worker traps getpid(). */
    pthread_t th;
    struct worker_arg a = { .nr = SYS_getpid, .tag = TRAP_TAG_A,
                            .want = EMULATED_A, .rc = 1, .tid = 0 };
    if (pthread_create(&th, NULL, worker, &a) != 0) FAILF("pthread_create");
    pthread_join(th, NULL);
    if (a.rc != 0) FAILF("T1/T2 worker rc=%d (want %ld)", a.rc, a.want);
    if (handler_calls != 1) FAILF("T1 handler ran %d times, want 1", handler_calls);
    if (handler_tid != a.tid) {
        FAILF("T1 trap delivered to tid %d, trapping thread was %d",
              (int)handler_tid, (int)a.tid);
    }
    if (handler_syscall != SYS_getpid) {
        FAILF("T1 si_syscall=%d, want %d", handler_syscall, (int)SYS_getpid);
    }
    if (handler_errno != TRAP_TAG_A) {
        FAILF("T1 si_errno=%d, want %d", handler_errno, TRAP_TAG_A);
    }
    if (handler_on_leader) FAILF("T1 handler ran on the leader thread");
    check_pending_empty("T3");
    puts("SECCOMP-THREAD-DIRECTED-OK");
    puts("SECCOMP-THREAD-PENDING-CLEAN-OK");

    /* T4: two workers trapping concurrently.  Each must get its own trap and
     * the leader must never run the handler. */
    handler_calls = 0;
    handler_tid = 0;
    pthread_t t1, t2;
    struct worker_arg b = { .nr = SYS_getpid, .tag = TRAP_TAG_B,
                            .want = EMULATED_B, .rc = 1, .tid = 0 };
    if (pthread_create(&t1, NULL, worker, &a) != 0) FAILF("pthread_create t1");
    if (pthread_create(&t2, NULL, worker, &b) != 0) FAILF("pthread_create t2");
    pthread_join(t1, NULL);
    pthread_join(t2, NULL);
    if (a.rc != 0) FAILF("T4 worker A rc=%d (want %ld)", a.rc, a.want);
    if (b.rc != 0) FAILF("T4 worker B rc=%d (want %ld)", b.rc, b.want);
    if (handler_calls != 2) FAILF("T4 handler ran %d times, want 2", handler_calls);
    if (handler_on_leader) FAILF("T4 handler ran on the leader thread");
    check_pending_empty("T4");
    puts("SECCOMP-THREAD-CONCURRENT-OK");

    puts("SECCOMP-THREAD-OK");
    return 0;
}
