/*
 * FerrumOS probe: does one thread's SIGSYS block disarm another thread's
 * seccomp-trap handler?
 *
 * Linux keeps the blocked mask per thread (`task_struct.blocked`), so a worker
 * that blocks SIGSYS must not affect the main thread.  A kernel that keeps one
 * mask per thread group (or one SigState per group) lets the worker's
 * `sigprocmask` disarm the main thread, and `force_sig_info`'s blocked-SIGSYS
 * rule then resets the handler to SIG_DFL: the trap is fatal.
 *
 * Two forked cases:
 *   control : worker does NOT block SIGSYS  -> handler must run
 *   test    : worker blocks SIGSYS          -> handler must still run (Linux)
 *
 * Prints SIGMASK-CONTROL-OK / SIGMASK-CONTROL-FATAL and
 * SIGMASK-THREAD-BLOCK-OK / SIGMASK-THREAD-BLOCK-FATAL.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <signal.h>
#include <stddef.h>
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
#include <linux/audit.h>
#include <linux/filter.h>
#include <linux/seccomp.h>

#ifndef SYS_seccomp
#define SYS_seccomp 317
#endif
#ifndef SYS_getppid
#define SYS_getppid 110
#endif
#ifndef SYS_SECCOMP
#define SYS_SECCOMP 1
#endif

static volatile int worker_ready;

static void sigsys_handler(int nr, siginfo_t *info, void *ctx) {
    ucontext_t *uc = (ucontext_t *)ctx;
    if (nr != SIGSYS || info == NULL || uc == NULL) return;
    if (info->si_code != SYS_SECCOMP) return;
    /* Emulate getppid() with a sentinel. */
    uc->uc_mcontext.gregs[REG_RAX] = 0x1234;
}

static void *worker(void *arg) {
    int block = (int)(intptr_t)arg;
    if (block) {
        sigset_t set;
        sigemptyset(&set);
        sigaddset(&set, SIGSYS);
        if (pthread_sigmask(SIG_BLOCK, &set, NULL) != 0) _exit(70);
    }
    __atomic_store_n(&worker_ready, 1, __ATOMIC_RELEASE);
    for (;;) pause();
    return NULL;
}

static int install_trap_filter(void) {
    struct sock_filter filter[] = {
        BPF_STMT(BPF_LD | BPF_W | BPF_ABS,
                 (uint32_t)offsetof(struct seccomp_data, nr)),
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, SYS_getppid, 0, 1),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_TRAP | 0x21),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
    };
    struct sock_fprog prog = { .len = 4, .filter = filter };
    if (prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0) return -1;
    return (int)syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, 0, &prog);
}

static int run_case(int worker_blocks) {
    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_sigaction = sigsys_handler;
    sa.sa_flags = SA_SIGINFO | SA_NODEFER;
    sigemptyset(&sa.sa_mask);
    if (sigaction(SIGSYS, &sa, NULL) != 0) _exit(60);

    sigset_t unblock;
    sigemptyset(&unblock);
    sigaddset(&unblock, SIGSYS);
    if (sigprocmask(SIG_UNBLOCK, &unblock, NULL) != 0) _exit(61);

    pthread_t th;
    if (pthread_create(&th, NULL, worker, (void *)(intptr_t)worker_blocks) != 0)
        _exit(62);
    while (!__atomic_load_n(&worker_ready, __ATOMIC_ACQUIRE)) sched_yield();

    if (install_trap_filter() != 0) _exit(63);
    long r = syscall(SYS_getppid);
    if (r == 0x1234) _exit(0);
    _exit(64);
}

static int check(const char *label, int worker_blocks, const char *ok,
                 const char *fatal) {
    pid_t p = fork();
    if (p == 0) _exit(run_case(worker_blocks));
    if (p < 0) { perror("fork"); return 1; }
    int st = 0;
    if (waitpid(p, &st, 0) != p) { perror("waitpid"); return 1; }
    if (WIFEXITED(st) && WEXITSTATUS(st) == 0) {
        printf("%s\n", ok);
        return 0;
    }
    if (WIFSIGNALED(st) && WTERMSIG(st) == SIGSYS) {
        printf("%s (killed by SIGSYS)\n", fatal);
        return 1;
    }
    printf("%s (status=%#x)\n", fatal, st);
    return 1;
}

int main(void) {
    printf("SIGMASK-PROBE start\n");
    fflush(stdout);
    int a = check("control", 0, "SIGMASK-CONTROL-OK",
                  "SIGMASK-CONTROL-FATAL");
    int b = check("thread-block", 1, "SIGMASK-THREAD-BLOCK-OK",
                  "SIGMASK-THREAD-BLOCK-FATAL");
    printf("SIGMASK-%s\n", (a == 0 && b == 0) ? "OK" : "FAIL");
    return (a == 0 && b == 0) ? 0 : 1;
}
