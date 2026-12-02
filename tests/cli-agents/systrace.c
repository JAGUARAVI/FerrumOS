/* systrace: a minimal PTRACE_SYSCALL tracer for the FerrumOS Linux ABI.
 *
 * Full strace 6.8 refuses to start because the kernel's ptrace subset does
 * not implement PTRACE_O_TRACEFORK/TRACEVFORK/TRACECLONE (it returns EINVAL
 * from PTRACE_SETOPTIONS).  This tracer uses only PTRACE_TRACEME,
 * PTRACE_SYSCALL and PTRACE_GETREGS, so it can name the last syscall of a
 * startup stall.  It is a test/diagnostic helper, not shipped userland.
 *
 * Usage: systrace PROGRAM [ARG...]
 *        SYSTRACE_MAX=N     number of syscall entries (default 800)
 *        SYSTRACE_OUT=PATH  write the trace there instead of stdout
 */
#define _GNU_SOURCE
#include <errno.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ptrace.h>
#include <sys/types.h>
#include <sys/user.h>
#include <sys/wait.h>
#include <unistd.h>

static FILE *out;

static int resume(pid_t pid, int sig) {
    for (;;) {
        if (ptrace(PTRACE_SYSCALL, pid, 0, (void *)(long)sig) == 0) return 0;
        if (errno != EINTR) return -1;
    }
}

int main(int argc, char **argv) {
    if (argc < 2) {
        fprintf(stderr, "usage: systrace PROGRAM [ARG...]\n");
        return 2;
    }
    long limit = 800;
    const char *lim = getenv("SYSTRACE_MAX");
    if (lim && *lim) limit = strtol(lim, NULL, 10);
    if (limit <= 0) limit = 800;
    const char *path = getenv("SYSTRACE_OUT");
    out = path && *path ? fopen(path, "w") : stdout;
    if (!out) { perror(path); return 1; }

    pid_t pid = fork();
    if (pid < 0) { perror("fork"); return 1; }
    if (pid == 0) {
        if (ptrace(PTRACE_TRACEME, 0, 0, 0) != 0) _exit(126);
        execvp(argv[1], &argv[1]);
        _exit(127);
    }
    int st;
    if (waitpid(pid, &st, 0) < 0) { perror("waitpid"); return 1; }
    int entering = 1;
    long n = 0;
    while (n < limit) {
        if (resume(pid, 0) != 0) { perror("ptrace(SYSCALL)"); break; }
        if (waitpid(pid, &st, 0) < 0) {
            if (errno == EINTR) continue;
            perror("waitpid");
            break;
        }
        if (WIFEXITED(st) || WIFSIGNALED(st)) {
            fprintf(out, "SYSTRACE-EXIT %d\n",
                    WIFEXITED(st) ? WEXITSTATUS(st) : 128 + WTERMSIG(st));
            break;
        }
        if (!WIFSTOPPED(st)) continue;
        int sig = WSTOPSIG(st);
        if (sig != SIGTRAP) {
            if (resume(pid, sig) != 0) break;
            if (waitpid(pid, &st, 0) < 0) break;
            if (WIFEXITED(st) || WIFSIGNALED(st)) {
                fprintf(out, "SYSTRACE-EXIT %d\n",
                        WIFEXITED(st) ? WEXITSTATUS(st) : 128 + WTERMSIG(st));
                break;
            }
            if (!WIFSTOPPED(st) || WSTOPSIG(st) != SIGTRAP) continue;
        }
        struct user_regs_struct r;
        if (ptrace(PTRACE_GETREGS, pid, 0, &r) != 0) {
            fprintf(out, "SYSTRACE-GETREGS-FAIL errno=%d\n", errno);
            break;
        }
        if (entering) {
            fprintf(out, "SYSTRACE %ld nr=%lld a0=%llx a1=%llx a2=%llx a3=%llx\n",
                    n, (long long)r.orig_rax,
                    (unsigned long long)r.rdi, (unsigned long long)r.rsi,
                    (unsigned long long)r.rdx, (unsigned long long)r.r10);
            n++;
        } else {
            fprintf(out, "SYSTRACE-RET %ld %lld\n", n - 1, (long long)r.rax);
        }
        entering = !entering;
        if (out != stdout) fflush(out);
    }
    kill(pid, SIGKILL);
    waitpid(pid, &st, 0);
    fprintf(out, "SYSTRACE-DONE %ld\n", n);
    if (out != stdout) fclose(out);
    return 0;
}
