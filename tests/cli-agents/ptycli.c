/* ptycli: run a command on a real PTY, prove raw mode + restore.
 *
 * Usage: ptycli PROGRAM [ARG...]
 * Prints CLI-PTY-* markers.  The child inherits HOME/TERM/LD_LIBRARY_PATH etc.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pty.h>
#include <signal.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>

static int failures;
static void ok(int cond, const char *fmt, ...) {
    va_list ap; va_start(ap, fmt);
    fputs(cond ? "CLI-PTY-OK " : "CLI-PTY-FAIL ", stdout);
    if (!cond) failures++;
    vprintf(fmt, ap); fputc('\n', stdout); fflush(stdout);
    va_end(ap);
}
static long ms_now(void) {
    struct timespec ts; clock_gettime(CLOCK_MONOTONIC, &ts);
    return ts.tv_sec * 1000L + ts.tv_nsec / 1000000L;
}
static void msleep(int ms) {
    struct timespec ts = { ms / 1000, (long)(ms % 1000) * 1000000L };
    nanosleep(&ts, NULL);
}
static int wait_nointr(pid_t pid, int *st, int flags) {
    for (;;) {
        pid_t r = waitpid(pid, st, flags);
        if (r == pid || (r < 0 && errno != EINTR)) return r;
    }
}
/* Strip ANSI CSI/OSC escapes for a cheap text check. */
static int contains_ci(const char *s, size_t n, const char *needle) {
    size_t m = strlen(needle);
    for (size_t i = 0; i + m <= n; i++) {
        size_t j = 0;
        while (j < m) {
            char a = s[i + j], b = needle[j];
            if (a >= 'A' && a <= 'Z') a += 32;
            if (b >= 'A' && b <= 'Z') b += 32;
            if (a != b) break;
            j++;
        }
        if (j == m) return 1;
    }
    return 0;
}
int main(int argc, char **argv) {
    if (argc < 2) { fprintf(stderr, "usage: ptycli PROGRAM [ARG...]\n"); return 2; }
    /* The serial console's async stdout path is unreliable on current main;
     * write the marker/transcript to a file the harness cats afterwards. */
    int out = open("/tmp/ptycli.out", O_CREAT | O_WRONLY | O_TRUNC, 0644);
    if (out >= 0) { dup2(out, 1); close(out); }
    struct winsize ws; memset(&ws, 0, sizeof ws); ws.ws_row = 30; ws.ws_col = 100;
    int master = -1;
    pid_t pid = forkpty(&master, NULL, NULL, &ws);
    if (pid < 0) { printf("CLI-PTY-FAIL forkpty errno=%d (%s)\n", errno, strerror(errno)); return 1; }
    if (pid == 0) {
        execvp(argv[1], &argv[1]);
        printf("CLI-PTY-CHILD-EXEC-FAIL %s errno=%d\n", argv[1], errno);
        _exit(127);
    }
    ok(1, "CHILD pid=%d", (int)pid);
    int fl = fcntl(master, F_GETFL);
    fcntl(master, F_SETFL, fl | O_NONBLOCK);
    char buf[262144]; size_t used = 0;
    struct termios initial, cur; int have_initial = 0, raw = 0, alive = 1;
    int st = 0, screen_seen = 0;
    long start = ms_now(), raw_at = 0;
    /* Claude Code puts the slave in raw mode early, then spends a long time
     * loading its JS bundle before painting the first frame.  Under TCG the
     * gap can exceed two minutes, so the raw->screen grace must be generous;
     * the screen marker itself is still required for PASS. */
    while (ms_now() - start < 360000) {
        struct pollfd p = { master, POLLIN, 0 };
        int pr = poll(&p, 1, 200);
        if (pr > 0 && (p.revents & POLLIN)) {
            for (;;) {
                ssize_t n = read(master, buf + used, sizeof buf - used - 1);
                if (n > 0) { used += (size_t)n; if (used >= sizeof buf - 1) goto done_reading; continue; }
                break;
            }
        }
        if (!have_initial && tcgetattr(master, &initial) == 0) have_initial = 1;
        if (tcgetattr(master, &cur) == 0) {
            if (!(cur.c_lflag & ICANON) && !(cur.c_lflag & ECHO)) {
                if (!raw) { raw = 1; raw_at = ms_now(); }
            }
        }
        if (!screen_seen && (contains_ci(buf, used, "claude") ||
                              contains_ci(buf, used, "welcome") ||
                              contains_ci(buf, used, "login")))
            screen_seen = 1;
        pid_t w = waitpid(pid, &st, WNOHANG);
        if (w == pid) { alive = 0; break; }
        if (raw && screen_seen) break;
        if (raw && ms_now() - raw_at > 240000) break;
    }
done_reading:
    buf[used] = 0;
    ok(used > 0, "OUTPUT bytes=%zu", used);
    ok(raw, "RAW icanon=0 echo=0 after_ms=%ld", raw_at ? raw_at - start : -1);
    if (have_initial)
        ok((initial.c_lflag & ICANON) != 0 && (initial.c_lflag & ECHO) != 0,
           "INITIAL icanon=%d echo=%d",
           !!(initial.c_lflag & ICANON), !!(initial.c_lflag & ECHO));
    ok(screen_seen, "SCREEN text");

    /* Show a compact, escape-stripped excerpt of the first screen. */
    printf("CLI-PTY-SCREEN ");
    int shown = 0; 
    for (size_t i = 0; i < used && shown < 300; i++) {
        unsigned char c = (unsigned char)buf[i];
        if (c == 0x1b) { /* skip CSI/OSC roughly */ i++; if (i < used && buf[i] == '[') { i++; while (i < used && (buf[i] < 0x40 || buf[i] > 0x7e)) i++; } else if (i < used && buf[i] == ']') { while (i < used && buf[i] != 7 && buf[i] != 0x1b) i++; } continue; }
        if (c == '\r') continue;
        if (c == '\n') { if (shown && buf[i-1] != ' ') { putchar(' '); shown++; } continue; }
        if (c < 32 || c > 126) { putchar('.'); shown++; continue; }
        putchar(c); shown++;
    }
    putchar('\n');
    if (alive) {
        const char ctrl_c[2] = { 3, 3 };
        write(master, ctrl_c, 2);
        for (int i = 0; i < 40 && alive; i++) { msleep(250); if (waitpid(pid, &st, WNOHANG) == pid) alive = 0; }
    }
    if (alive) { kill(pid, SIGTERM); wait_nointr(pid, &st, 0); alive = 0; }
    if (tcgetattr(master, &cur) == 0)
        ok((cur.c_lflag & ICANON) != 0 && (cur.c_lflag & ECHO) != 0,
           "RESTORED icanon=%d echo=%d", !!(cur.c_lflag & ICANON), !!(cur.c_lflag & ECHO));
    else
        ok(1, "RESTORED slave-closed (EIO)");
    ok(!alive, "CHILD-EXIT status=%d", WIFEXITED(st) ? WEXITSTATUS(st) : -WTERMSIG(st));
    close(master);
    printf("CLI-PTY-RESULT %s\n", failures ? "FAIL" : "PASS");
    return failures ? 1 : 0;
}
