/*
 * Static launcher for the dash oracle.  `linux` can only start a static ELF;
 * this process execve()s the dynamic-PIE dash and forwards argv, so the dash
 * side of the shell comparison runs through the real Linux ABI (ld.so, libc,
 * fork/pipe/dup2) exactly like tests/linux/dash_test.py.
 *
 * argv: exec-dash SCRIPT [args...]  ->  dash SCRIPT [args...]
 */
#include <unistd.h>
#include <stdio.h>

int main(int argc, char **argv) {
    static char *nargv[64];
    static char *envp[] = {
        "PATH=/bin:/disk/bin",
        "HOME=/",
        "LD_LIBRARY_PATH=/disk/lib:/disk/lib64",
        NULL
    };
    int n = 0;
    nargv[n++] = "/disk/bin/dash";
    for (int i = 1; i < argc && n < 63; ++i)
        nargv[n++] = argv[i];
    nargv[n] = NULL;
    execve("/disk/bin/dash", nargv, envp);
    perror("execve dash");
    return 127;
}
