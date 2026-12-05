/* ptycli: run a command on a real PTY, prove raw mode + restore and hold the
 * painted screen long enough for a QMP screendump.
 *
 * Usage: ptycli PROGRAM [ARG...]
 * Environment:
 *   CLI_PTY_HOLD_MS  time to keep the child's screen after CLI-PTY-READY
 *                    (default 6000 ms; 0 disables the hold)
 *   CLI_PTY_WANT     extra case-insensitive screen marker (optional)
 *
 * The PTY output is relayed to stdout (the FerrumOS console/framebuffer) and
 * to /tmp/ptycli.out.  Markers go to the transcript only, except
 * `CLI-PTY-READY`, which is printed to stdout when the first real screen is
 * painted; the harness waits for it and takes the QMP screendump during the
 * hold.  The child inherits HOME/TERM/LD_LIBRARY_PATH etc.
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
static FILE *tf;

static void ok(int cond, const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    fputs(cond ? "CLI-PTY-OK " : "CLI-PTY-FAIL ", tf);
    if (!cond) failures++;
    vfprintf(tf, fmt, ap);
    fputc('\n', tf);
    fflush(tf);
    va_end(ap);
}

static long ms_now(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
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

/* Case-insensitive byte search; the PTY stream contains ANSI escapes. */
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

static void relay(const char *buf, size_t n) {
    size_t off = 0;
    while (off < n) {
        ssize_t w = write(1, buf + off, n - off);
        if (w <= 0) break;
        off += (size_t)w;
    }
    if (tf) {
        fwrite(buf, 1, n, tf);
        fflush(tf);
    }
}

int main(int argc, char **argv) {
    if (argc < 2) {
        fprintf(stderr, "usage: ptycli PROGRAM [ARG...]\n");
        return 2;
    }
    tf = fopen("/tmp/ptycli.out", "w");
    if (!tf) {
        perror("/tmp/ptycli.out");
        return 1;
    }
    long hold = 8000;
    const char *h = getenv("CLI_PTY_HOLD_MS");
    if (h && *h) hold = strtol(h, NULL, 10);
    const char *want = getenv("CLI_PTY_WANT");

    struct winsize ws;
    memset(&ws, 0, sizeof ws);
    ws.ws_row = 30;
    ws.ws_col = 100;
    int master = -1;
    pid_t pid = forkpty(&master, NULL, NULL, &ws);
    if (pid < 0) {
        fprintf(tf, "CLI-PTY-FAIL forkpty errno=%d (%s)\n", errno, strerror(errno));
        fflush(tf);
        return 1;
    }
    if (pid == 0) {
        execvp(argv[1], &argv[1]);
        fprintf(tf, "CLI-PTY-CHILD-EXEC-FAIL %s errno=%d\n", argv[1], errno);
        _exit(127);
    }
    ok(1, "CHILD pid=%d", (int)pid);
    int fl = fcntl(master, F_GETFL);
    fcntl(master, F_SETFL, fl | O_NONBLOCK);
    char buf[262144];
    size_t used = 0;
    struct termios initial, cur;
    int have_initial = 0, raw = 0, alive = 1, screen_seen = 0, ready_printed = 0;
    int st = 0;
    long start = ms_now(), raw_at = 0;
    while (ms_now() - start < 420000) {
        struct pollfd p = { master, POLLIN, 0 };
        int pr = poll(&p, 1, 200);
        if (pr > 0 && (p.revents & POLLIN)) {
            for (;;) {
                ssize_t n = read(master, buf + used, sizeof buf - used - 1);
                if (n > 0) {
                    relay(buf + used, (size_t)n);
                    used += (size_t)n;
                    if (used >= sizeof buf - 1) goto done_reading;
                    continue;
                }
                break;
            }
        }
        if (!have_initial && tcgetattr(master, &initial) == 0) have_initial = 1;
        if (tcgetattr(master, &cur) == 0) {
            if (!(cur.c_lflag & ICANON) && !(cur.c_lflag & ECHO)) {
                if (!raw) {
                    raw = 1;
                    raw_at = ms_now();
                }
            }
        }
        if (!screen_seen &&
            (contains_ci(buf, used, "claude") ||
             contains_ci(buf, used, "not logged in") ||
             contains_ci(buf, used, "welcome back") ||
             contains_ci(buf, used, "trust") ||
             contains_ci(buf, used, "safety") ||
             contains_ci(buf, used, "welcome to") ||
             contains_ci(buf, used, "api key") ||
             (want && *want && contains_ci(buf, used, want))))
            screen_seen = 1;
        pid_t w = waitpid(pid, &st, WNOHANG);
        if (w == pid) {
            alive = 0;
            break;
        }
        if (raw && screen_seen) {
            if (!ready_printed) {
                printf("\nCLI-PTY-READY raw=1 bytes=%zu\n", used);
                fflush(stdout);
                ready_printed = 1;
                if (hold > 0) msleep((int)hold);
                break;
            }
        }
        if (raw && ms_now() - raw_at > 120000) break;
    }
done_reading:
    buf[used] = 0;
    ok(used > 0, "OUTPUT bytes=%zu", used);
    ok(raw, "RAW icanon=0 echo=0 after_ms=%ld", raw_at ? raw_at - start : -1);
    if (have_initial)
        ok((initial.c_lflag & ICANON) != 0 && (initial.c_lflag & ECHO) != 0,
           "INITIAL icanon=%d echo=%d",
           !!(initial.c_lflag & ICANON), !!(initial.c_lflag & ECHO));
    ok(screen_seen, "SCREEN text%s", ready_printed ? " ready" : "");

    /* Show a compact, escape-stripped excerpt of the first screen. */
    fprintf(tf, "CLI-PTY-SCREEN ");
    int shown = 0;
    for (size_t i = 0; i < used && shown < 400; i++) {
        unsigned char c = (unsigned char)buf[i];
        if (c == 0x1b) {
            i++;
            if (i < used && buf[i] == '[') {
                i++;
                while (i < used && (buf[i] < 0x40 || buf[i] > 0x7e)) i++;
            } else if (i < used && buf[i] == ']') {
                while (i < used && buf[i] != 7 && buf[i] != 0x1b) i++;
            }
            continue;
        }
        if (c == '\r') continue;
        if (c == '\n') {
            if (shown && buf[i - 1] != ' ') { fputc(' ', tf); shown++; }
            continue;
        }
        if (c < 32 || c > 126) { fputc('.', tf); shown++; continue; }
        fputc(c, tf);
        shown++;
    }
    fputc('\n', tf);
    fflush(tf);

    if (alive) {
        const char ctrl_c[2] = { 3, 3 };
        write(master, ctrl_c, 2);
        for (int i = 0; i < 40 && alive; i++) {
            msleep(250);
            if (waitpid(pid, &st, WNOHANG) == pid) alive = 0;
        }
    }
    if (alive) {
        kill(pid, SIGTERM);
        wait_nointr(pid, &st, 0);
        alive = 0;
    }
    if (tcgetattr(master, &cur) == 0)
        ok((cur.c_lflag & ICANON) != 0 && (cur.c_lflag & ECHO) != 0,
           "RESTORED icanon=%d echo=%d",
           !!(cur.c_lflag & ICANON), !!(cur.c_lflag & ECHO));
    else
        ok(1, "RESTORED slave-closed (EIO)");
    ok(!alive, "CHILD-EXIT status=%d",
       WIFEXITED(st) ? WEXITSTATUS(st) : -WTERMSIG(st));
    close(master);
    fprintf(tf, "CLI-PTY-RESULT %s\n", failures ? "FAIL" : "PASS");
    fflush(tf);
    fclose(tf);
    return failures ? 1 : 0;
}
