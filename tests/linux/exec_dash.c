/*
 * Static launcher that execve()s a dynamically linked PIE dash.  This is the
 * only Linux task the FerrumOS shell spawns directly; everything after it
 * goes through the kernel's execve + in-tree ld.so path.
 */
#include <errno.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

int main(void)
{
    static char *envp[] = { "PATH=/disk/bin", "HOME=/", "TERM=dumb", 0 };
    static char *argv[] = { "/disk/bin/dash", "/disk/dash.sh", 0 };
    execve("/disk/bin/dash", argv, envp);
    printf("EXEC-DASH-FAIL errno=%d (%s)\n", errno, strerror(errno));
    return 111;
}
