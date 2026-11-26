/* Focused probe: a user-mode fault must be reported to the process as the
 * Linux signal, not silently converted into a thread death.
 *
 * The multi-process Firefox content process dies in practice by MOZ_CRASH,
 * which on x86_64 is a store to address 0 (`mov %1, (%0)`).  That raises #PF
 * with error=0x7 (present|write|user), cr2=0.  Linux delivers SIGSEGV (11) to
 * the faulting thread, whose default action kills the whole thread group; the
 * parent's wait4 then reports WIFSIGNALED/SIGSEGV.  Before this probe the
 * FerrumOS exception handler had no mapping for vector 14, so it killed the
 * faulting thread with the synthetic exit code `0x80 | 14` instead: no
 * SIGSEGV, no SIGSEGV in the parent's wait status, and (because the exit path
 * only reaped the one thread) a content process that stayed "runnable" with a
 * dead renderer.  Every other fatal vector was already mapped.
 *
 * Each case forks; the child installs SIG_DFL for the signal, faults, and the
 * parent checks WIFSIGNALED and WTERMSIG.  A child that dies with the old
 * synthetic code (or blocks forever) fails the case.
 *
 * usage: /bin/fault-signal-probe
 */
#include <errno.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/wait.h>
#include <unistd.h>

static int failures;

static void fail(const char *what, int got)
{
    printf("FAULT-SIGNAL FAIL %s got=%d errno=%d\n", what, got, errno);
    failures++;
}

static void ok(const char *what, int sig)
{
    printf("FAULT-SIGNAL OK %s sig=%d\n", what, sig);
}

/* Fork a child that executes `body`; the parent verifies WIFSIGNALED/sig. */
static void expect_fault(const char *what, int want, void (*body)(void))
{
    fflush(NULL);
    pid_t pid = fork();
    if (pid < 0) {
        fail(what, -1);
        return;
    }
    if (pid == 0) {
        /* The default disposition is what makes the signal fatal; a handler
         * installed by the C runtime would hide the kernel behaviour. */
        signal(want, SIG_DFL);
        body();
        /* Not reached for a fatal fault.  If it is, the fault did not
         * happen at all. */
        _exit(90);
    }
    int status = 0;
    if (waitpid(pid, &status, 0) != pid) {
        fail(what, -2);
        return;
    }
    if (!WIFSIGNALED(status)) {
        fail(what, WIFEXITED(status) ? WEXITSTATUS(status) : -3);
        return;
    }
    if (WTERMSIG(status) != want) {
        fail(what, WTERMSIG(status));
        return;
    }
    ok(what, want);
}

/* MOZ_CRASH's x86_64 sequence: a volatile store to the null page. */
static void fault_null_write(void)
{
    volatile int *p = (volatile int *)0;
    *p = 1;
    _exit(91);
}

/* A read of an unmapped address: #PF with error=0x4 (not-present, user). */
static void fault_null_read(void)
{
    volatile int *p = (volatile int *)0;
    (void)*p;
    _exit(92);
}

/* Executing an unmapped page: #PF with error=0x5 (present, user, fetch). */
static void fault_exec_unmapped(void)
{
    void (*fn)(void) = (void (*)(void))0x1000;
    fn();
    _exit(93);
}

/* #UD: the invalid-opcode vector, which was already mapped; keep it as a
 * control so a probe failure cannot be blamed on "signals do not work". */
static void fault_ud2(void)
{
    __asm__ volatile("ud2");
    _exit(94);
}

/* #DE: integer divide by zero, also already mapped.  `div` is written as
 * inline asm because a C expression with constants is folded away. */
static void fault_div0(void)
{
    __asm__ volatile("xor %%rdx, %%rdx\n\t"
                     "xor %%rcx, %%rcx\n\t"
                     "mov $1, %%rax\n\t"
                     "div %%rcx"
                     : : : "rax", "rcx", "rdx");
    _exit(95);
}

int main(void)
{
    /* Control cases first: if these fail the harness itself is wrong. */
    expect_fault("ud2", SIGILL, fault_ud2);
    expect_fault("div0", SIGFPE, fault_div0);

    /* The real cases.  All three are #PF and must be SIGSEGV. */
    expect_fault("null-write", SIGSEGV, fault_null_write);
    expect_fault("null-read", SIGSEGV, fault_null_read);
    expect_fault("exec-unmapped", SIGSEGV, fault_exec_unmapped);

    if (failures) {
        printf("FAULT-SIGNAL RESULT FAIL failures=%d\n", failures);
        return 1;
    }
    printf("FAULT-SIGNAL RESULT PASS\n");
    return 0;
}
