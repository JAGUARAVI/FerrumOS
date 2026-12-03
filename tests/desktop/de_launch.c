/* de-launch: static Linux-ABI exec shim for FerrumOS sessions.
 *
 * The native session launcher spawns this static binary (the native ->
 * Linux static spawn path is the tested one), and it replaces itself with
 * the real session compositor/client via execve.  This keeps the session
 * environment intact and avoids depending on the native->Linux dynamic
 * spawn path for a 24 MiB dynamic closure.
 *
 * usage: de-launch PROGRAM [ARGS...]
 */
#include <errno.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

int main(int argc, char **argv)
{
    if (argc < 2) {
        fprintf(stderr, "de-launch: usage: de-launch PROGRAM [ARGS...]\n");
        return 2;
    }
    /* Session compositors log to stderr; the serial console is stdout. */
    dup2(STDOUT_FILENO, STDERR_FILENO);
    fprintf(stderr, "DE-LAUNCH exec %s argc=%d\n", argv[1], argc - 1);
    fflush(stderr);
    execv(argv[1], &argv[1]);
    fprintf(stderr, "de-launch: execv %s: %s\n", argv[1], strerror(errno));
    return 127;
}
