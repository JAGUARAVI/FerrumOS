/* ptyrun: run a command on a real PTY, relay its output to stdout and to a
 * transcript file.  Usage: ptyrun PROGRAM [ARG...]
 * The transcript is /tmp/ptyrun.out (fixed path; the harness cats it).
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pty.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <termios.h>
#include <unistd.h>
static int outfd = -1;
static void emit(const char *buf, size_t n) {
    if (outfd >= 0) { ssize_t off = 0; while (off < (ssize_t)n) { ssize_t w = write(outfd, buf + off, n - (size_t)off); if (w <= 0) break; off += w; } }
    ssize_t off = 0;
    while (off < (ssize_t)n) { ssize_t w = write(1, buf + off, n - (size_t)off); if (w <= 0) break; off += w; }
}
int main(int argc, char **argv) {
    if (argc < 2) { fprintf(stderr, "usage: ptyrun PROGRAM [ARG...]\n"); return 2; }
    outfd = open("/tmp/ptyrun.out", O_CREAT | O_WRONLY | O_TRUNC, 0644);
    struct winsize ws; memset(&ws, 0, sizeof ws); ws.ws_row = 40; ws.ws_col = 120;
    int master = -1;
    pid_t pid = forkpty(&master, NULL, NULL, &ws);
    if (pid < 0) { printf("PTYRUN-FAIL forkpty %d\n", errno); return 1; }
    if (pid == 0) {
        execvp(argv[1], &argv[1]);
        printf("PTYRUN-EXEC-FAIL %s errno=%d\n", argv[1], errno);
        _exit(127);
    }
    int fl = fcntl(master, F_GETFL);
    fcntl(master, F_SETFL, fl | O_NONBLOCK);
    char buf[65536];
    int st = 0, eof = 0;
    for (;;) {
        struct pollfd p = { master, POLLIN, 0 };
        int pr = poll(&p, 1, 100);
        if (pr > 0) {
            for (;;) {
                ssize_t n = read(master, buf, sizeof buf);
                if (n > 0) { emit(buf, (size_t)n); continue; }
                if (n == 0) eof = 1;
                break;
            }
        }
        pid_t w = waitpid(pid, &st, WNOHANG);
        if (w == pid) break;
        if (eof && pr <= 0) break;
    }
    for (;;) {
        ssize_t n = read(master, buf, sizeof buf);
        if (n <= 0) break;
        emit(buf, (size_t)n);
    }
    close(master);
    char tail[64];
    int m = snprintf(tail, sizeof tail, "\nPTYRUN-EXIT %d\n",
                     WIFEXITED(st) ? WEXITSTATUS(st) : 128 + WTERMSIG(st));
    emit(tail, (size_t)m);
    if (outfd >= 0) close(outfd);
    return WIFEXITED(st) ? WEXITSTATUS(st) : 1;
}
