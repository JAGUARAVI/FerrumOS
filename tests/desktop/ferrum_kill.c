/* ferrum-kill: send one POSIX signal from a Linux-ABI task.
 *
 * The kernel monitor's `kill <pid>` terminates a task with exit code 130; a
 * desktop session needs a real SIGTERM for its supervisor/cleanup path.  This
 * tiny static helper is installed only in the GNOME package gate image and is
 * invoked as `linux /disk/bin/ferrum-kill <pid> <signo>`.
 */
#include <errno.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

int main(int argc, char **argv)
{
    if (argc != 3) {
        fprintf(stderr, "usage: ferrum-kill PID SIGNAL\n");
        return 2;
    }
    char *end = NULL;
    long pid = strtol(argv[1], &end, 10);
    if (!end || *end || pid <= 0) {
        fprintf(stderr, "ferrum-kill: bad pid %s\n", argv[1]);
        return 2;
    }
    end = NULL;
    long sig = strtol(argv[2], &end, 10);
    if (!end || *end || sig <= 0 || sig > 64) {
        fprintf(stderr, "ferrum-kill: bad signal %s\n", argv[2]);
        return 2;
    }
    if (kill((pid_t)pid, (int)sig) != 0) {
        fprintf(stderr, "ferrum-kill: kill(%ld, %ld): %s\n", pid, sig,
                strerror(errno));
        return 1;
    }
    printf("FERRUM-KILL pid=%ld sig=%ld\n", pid, sig);
    return 0;
}
