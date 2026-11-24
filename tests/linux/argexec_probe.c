/*
 * FerrumOS Linux ABI: execve argv/envp string bound.
 *
 * The first invocation installs an 8191-byte environment value and execs
 * itself.  The child exits 42 only when the whole value survives; a 512-byte
 * path-buffer cap or any truncation returns 43, and an execve failure returns
 * 44.  The shell's `linux` wrapper observes the exec'd process exit status.
 */
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

extern char **environ;

int main(int argc, char **argv) {
    (void)argc;
    (void)argv;
    const char *e = getenv("FERRUM_BIG");
    if (e != NULL) {
        size_t n = strlen(e);
        if (n == 8191 && e[0] == 'B' && e[8190] == 'E') {
            puts("ARGEXEC-OK 8191");
            return 42;
        }
        printf("ARGEXEC-BAD len=%zu\n", n);
        return 43;
    }

    char *big = malloc(8192);
    if (big == NULL) return 45;
    memset(big, 'A', 8191);
    big[0] = 'B';
    big[8190] = 'E';
    big[8191] = 0;
    if (setenv("FERRUM_BIG", big, 1) != 0) return 46;

    char *av[] = { "/disk/bin/argexec-probe", "child", 0 };
    execve(av[0], av, environ);
    perror("execve");
    return 44;
}
