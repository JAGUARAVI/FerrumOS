/*
 * FerrumOS controlling-terminal and job-control probe (static glibc).
 *
 * The test process P creates a PTY with forkpty().  The child C becomes the
 * session leader and controlling-terminal owner (glibc login_tty does
 * setsid() + TIOCSCTTY + dup2).  P drives the master while C runs the checks:
 *
 *   - setsid/session leader, tcgetpgrp/tcsetpgrp, /dev/tty, TIOCGWINSZ
 *   - TIOCSWINSZ -> SIGWINCH to the foreground group
 *   - a background child reading the slave stops with SIGTTIN; moving it to
 *     the foreground, SIGCONT and wait4(WCONTINUED) resume it
 *   - Ctrl-C byte on the master terminates the foreground child with SIGINT
 *   - Ctrl-Z byte stops the foreground child with SIGTSTP; SIGCONT resumes it
 *   - tcsetpgrp(2) rejects a process group from another session with EPERM
 *   - closing the master sends SIGHUP, makes slave reads fail with EIO and
 *     makes /dev/tty fail with ENXIO
 *
 * Every observation is printed as a PROBE-OK/PROBE-FAIL marker through the
 * slave; P relays them (and the whole transcript) to the serial console.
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

static volatile sig_atomic_t got_int, got_tstp, got_winch, got_hup;
static int failures;
/* Separate pipe: after the PTY hangs up the slave cannot report anything. */
static int hup_report_fd = -1;
static int hres[2] = {-1, -1};

static void on_int(int s) { (void)s; got_int = 1; }
static void on_tstp(int s) { (void)s; got_tstp = 1; }
static void on_winch(int s) { (void)s; got_winch = 1; }
static void on_hup(int s) { (void)s; got_hup = 1; }

static void check(int ok, const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    if (ok) {
        fputs("PROBE-OK ", stdout);
    } else {
        fputs("PROBE-FAIL ", stdout);
        failures++;
    }
    vprintf(fmt, ap);
    fputc('\n', stdout);
    fflush(stdout);
    va_end(ap);
}

static void install(int sig, void (*fn)(int)) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = fn;
    sigemptyset(&sa.sa_mask);
    sigaction(sig, &sa, NULL);
}

static void reset_child_signals(void) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = SIG_DFL;
    sigemptyset(&sa.sa_mask);
    sigaction(SIGINT, &sa, NULL);
    sigaction(SIGTSTP, &sa, NULL);
    sigaction(SIGTTIN, &sa, NULL);
    sigaction(SIGTTOU, &sa, NULL);
    sigaction(SIGWINCH, &sa, NULL);
    sigaction(SIGHUP, &sa, NULL);
    sigaction(SIGCONT, &sa, NULL);
}

static void msleep(int ms) {
    struct timespec ts;
    ts.tv_sec = ms / 1000;
    ts.tv_nsec = (long)(ms % 1000) * 1000000L;
    nanosleep(&ts, NULL);
}

/* Wait for one child state change, retrying on EINTR (signals are part of
 * this test).  Returns the waitpid result. */
static pid_t wait_retry(pid_t pid, int *st, int options) {
    for (;;) {
        pid_t r = waitpid(pid, st, options);
        if (r == pid || (r < 0 && errno != EINTR))
            return r;
    }
}

static int child_main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    install(SIGINT, on_int);
    install(SIGTSTP, on_tstp);
    install(SIGWINCH, on_winch);
    install(SIGHUP, on_hup);

    /* Session, controlling terminal and process group. */
    check(getsid(0) == getpid(), "SETSID sid=%d pid=%d", (int)getsid(0),
          (int)getpid());
    check(getpgrp() == getpid(), "SETSID pgrp=%d", (int)getpgrp());
    check(isatty(STDIN_FILENO) == 1, "ISATTY stdin");
    int ttyfd = open("/dev/tty", O_RDWR | O_NOCTTY);
    check(ttyfd >= 0, "DEV-TTY open");
    check(ttyfd >= 0 && isatty(ttyfd) == 1, "DEV-TTY isatty");
    check(tcgetpgrp(STDIN_FILENO) == getpgrp(), "TCGETPGRP fg=%d pgrp=%d",
          (int)tcgetpgrp(STDIN_FILENO), (int)getpgrp());
    check(ttyfd < 0 || tcgetpgrp(ttyfd) == getpgrp(), "DEV-TTY pgrp");
    if (ttyfd >= 0)
        close(ttyfd);

    struct winsize ws;
    memset(&ws, 0, sizeof ws);
    int wr = ioctl(STDIN_FILENO, TIOCGWINSZ, &ws);
    check(wr == 0 && ws.ws_row == 40 && ws.ws_col == 100,
          "WINSZ initial %dx%d", ws.ws_row, ws.ws_col);

    printf("PROBE-READY\n");

    /* Parent changes the master winsize; the foreground group gets
     * SIGWINCH and TIOCGWINSZ reports the new geometry. */
    int winch_ok = 0;
    for (int i = 0; i < 50; i++) {
        msleep(100);
        if (got_winch) {
            winch_ok = 1;
            break;
        }
    }
    check(winch_ok, "SIGWINCH received");
    memset(&ws, 0, sizeof ws);
    wr = ioctl(STDIN_FILENO, TIOCGWINSZ, &ws);
    check(wr == 0 && ws.ws_row == 50 && ws.ws_col == 110,
          "WINSZ updated %dx%d", ws.ws_row, ws.ws_col);

    /* ---- background read: SIGTTIN stop, foreground move, SIGCONT ---- */
    pid_t w = fork();
    if (w < 0) {
        check(0, "BG fork");
    } else if (w == 0) {
        reset_child_signals();
        if (setpgid(0, 0) != 0)
            _exit(11);
        ssize_t n = write(STDOUT_FILENO, "BG-CHILD\n", 9);
        (void)n;
        char cb[2] = {0, 0};
        n = read(STDIN_FILENO, cb, 2);
        if (n == 2 && cb[0] == 'x') {
            write(STDOUT_FILENO, "BG-GOT\n", 7);
            _exit(0);
        }
        char msg[80];
        int mlen = snprintf(msg, sizeof msg, "BG-READ n=%ld c=%d errno=%d\n",
                            (long)n, (int)cb[0], errno);
        if (mlen > 0)
            write(STDOUT_FILENO, msg, (size_t)mlen);
        _exit(n == 2 ? 12 : 13);
    }
    if (w > 0) {
        int st = 0;
        pid_t r = wait_retry(w, &st, WUNTRACED);
        check(r == w && WIFSTOPPED(st) && WSTOPSIG(st) == SIGTTIN,
              "BG SIGTTIN stop st=%#x", st);
        check(tcgetpgrp(STDIN_FILENO) == getpgrp(), "BG fg unchanged");
        errno = 0;
        int sr = tcsetpgrp(STDIN_FILENO, w);
        check(sr == 0, "BG tcsetpgrp fg=%d errno=%d", (int)w, errno);
        if (sr == 0) {
            check(tcgetpgrp(STDIN_FILENO) == w, "BG tcgetpgrp new fg");
            kill(w, SIGCONT);
            memset(&st, 0, sizeof st);
            r = wait_retry(w, &st, WCONTINUED);
            check(r == w && WIFCONTINUED(st), "BG WCONTINUED st=%#x", st);
            printf("BG-CONTINUED\n");
            memset(&st, 0, sizeof st);
            r = wait_retry(w, &st, 0);
            check(r == w && WIFEXITED(st) && WEXITSTATUS(st) == 0,
                  "BG resumed read exit st=%#x", st);
            tcsetpgrp(STDIN_FILENO, getpgrp());
            check(tcgetpgrp(STDIN_FILENO) == getpgrp(), "BG fg restored");
            printf("BG-DONE\n");
        }
    }

    /* ---- Ctrl-C: SIGINT to the foreground group ---- */
    int fsync[2];
    if (pipe(fsync) != 0) {
        check(0, "INTR pipe");
        fsync[0] = fsync[1] = -1;
    }
    pid_t f = fork();
    if (f == 0) {
        reset_child_signals();
        if (fsync[1] >= 0) {
            char b = 'r';
            ssize_t n = write(fsync[1], &b, 1);
            (void)n;
            close(fsync[1]);
        }
        ssize_t n = write(STDOUT_FILENO, "INT-CHILD\n", 10);
        (void)n;
        char c;
        n = read(STDIN_FILENO, &c, 1);
        _exit(n == 1 ? 0 : 21);
    }
    if (fsync[0] >= 0) {
        char b;
        ssize_t n = read(fsync[0], &b, 1);
        (void)n;
        close(fsync[0]);
    }
    if (fsync[1] >= 0)
        close(fsync[1]);
    if (f > 0) {
        int st = 0;
        got_int = 0;
        printf("INTR-WAIT\n");
        pid_t r = wait_retry(f, &st, WUNTRACED);
        check(r == f && WIFSIGNALED(st) && WTERMSIG(st) == SIGINT,
              "INTR child st=%#x", st);
        check(got_int != 0, "INTR handler ran");
        printf("INTR-OK\n");
    }

    /* ---- Ctrl-Z: SIGTSTP stop, WUNTRACED, SIGCONT/WCONTINUED ---- */
    int gsync[2];
    if (pipe(gsync) != 0) {
        check(0, "SUSP pipe");
        gsync[0] = gsync[1] = -1;
    }
    pid_t g = fork();
    if (g == 0) {
        reset_child_signals();
        if (gsync[1] >= 0) {
            char b = 'r';
            ssize_t n = write(gsync[1], &b, 1);
            (void)n;
            close(gsync[1]);
        }
        ssize_t n = write(STDOUT_FILENO, "SUSP-CHILD\n", 11);
        (void)n;
        char cb[2] = {0, 0};
        n = read(STDIN_FILENO, cb, 2);
        if (n == 2 && cb[0] == 'g') {
            write(STDOUT_FILENO, "SUSP-GOT\n", 9);
            _exit(0);
        }
        char gm[80];
        int gl = snprintf(gm, sizeof gm, "SUSP-READ n=%ld b0=%d b1=%d errno=%d\n",
                          (long)n, (int)cb[0], (int)cb[1], errno);
        if (gl > 0)
            write(STDOUT_FILENO, gm, (size_t)gl);
        _exit(n == 2 ? 31 : 32);
    }
    if (gsync[0] >= 0) {
        char b;
        ssize_t n = read(gsync[0], &b, 1);
        (void)n;
        close(gsync[0]);
    }
    if (gsync[1] >= 0)
        close(gsync[1]);
    if (g > 0) {
        int st = 0;
        got_tstp = 0;
        printf("SUSP-WAIT\n");
        pid_t r = wait_retry(g, &st, WUNTRACED);
        check(r == g && WIFSTOPPED(st) && WSTOPSIG(st) == SIGTSTP,
              "SUSP stop st=%#x", st);
        check(got_tstp != 0, "SUSP handler ran");
        kill(g, SIGCONT);
        memset(&st, 0, sizeof st);
        r = wait_retry(g, &st, WCONTINUED);
        check(r == g && WIFCONTINUED(st), "SUSP WCONTINUED st=%#x", st);
        printf("SUSP-CONTINUED\n");
        printf("CONT-WAIT\n");
        memset(&st, 0, sizeof st);
        r = wait_retry(g, &st, 0);
        check(r == g && WIFEXITED(st) && WEXITSTATUS(st) == 0,
              "SUSP resumed read exit st=%#x", st);
        printf("SUSP-DONE\n");
    }

    /* ---- tcsetpgrp from another session must fail with EPERM ---- */
    int sync_pipe[2];
    if (pipe(sync_pipe) != 0) {
        check(0, "EPERM pipe");
    } else {
        pid_t x = fork();
        if (x == 0) {
            reset_child_signals();
            close(sync_pipe[0]);
            if (setsid() < 0)
                _exit(41);
            char b = 's';
            ssize_t n = write(sync_pipe[1], &b, 1);
            (void)n;
            close(sync_pipe[1]);
            for (;;)
                msleep(1000);
        }
        close(sync_pipe[1]);
        if (x > 0) {
            char b;
            ssize_t n = read(sync_pipe[0], &b, 1);
            check(n == 1, "EPERM child session ready");
            errno = 0;
            int sr = tcsetpgrp(STDIN_FILENO, x);
            check(sr < 0 && errno == EPERM,
                  "FOREIGN-SESSION tcsetpgrp errno=%d", errno);
            kill(x, SIGKILL);
            int st = 0;
            wait_retry(x, &st, 0);
        }
        close(sync_pipe[0]);
    }
    int pfd[2];
    if (pipe(pfd) == 0) {
        errno = 0;
        int r = tcgetpgrp(pfd[0]);
        check(r < 0 && errno == ENOTTY, "NONTTY tcgetpgrp errno=%d", errno);
        close(pfd[0]);
        close(pfd[1]);
    }
    printf("EPERM-OK\n");

    /* ---- TOSTOP: background write stops with SIGTTOU ---- */
    struct termios tio;
    memset(&tio, 0, sizeof tio);
    if (tcgetattr(STDIN_FILENO, &tio) == 0) {
        tio.c_lflag |= TOSTOP;
        tcsetattr(STDIN_FILENO, TCSANOW, &tio);
        pid_t h = fork();
        if (h == 0) {
            reset_child_signals();
            if (setpgid(0, 0) != 0)
                _exit(61);
            char b = 't';
            ssize_t n = write(STDOUT_FILENO, &b, 1);
            _exit(n == 1 ? 0 : 62);
        }
        if (h > 0) {
            int st = 0;
            int stop_ok = 0, cont_ok = 0, exit_ok = 0;
            pid_t r = wait_retry(h, &st, WUNTRACED);
            stop_ok = (r == h && WIFSTOPPED(st) && WSTOPSIG(st) == SIGTTOU);
            if (tcsetpgrp(STDIN_FILENO, h) == 0) {
                kill(h, SIGCONT);
                memset(&st, 0, sizeof st);
                r = wait_retry(h, &st, WCONTINUED);
                cont_ok = (r == h && WIFCONTINUED(st));
                /* No tty writes while C is background with TOSTOP set. */
                memset(&st, 0, sizeof st);
                r = wait_retry(h, &st, 0);
                exit_ok = (r == h && WIFEXITED(st) && WEXITSTATUS(st) == 0);
                tcsetpgrp(STDIN_FILENO, getpgrp());
            }
            check(stop_ok, "TOSTOP SIGTTOU stop");
            check(cont_ok, "TOSTOP WCONTINUED");
            check(exit_ok, "TOSTOP foreground write exit");
        }
        tio.c_lflag &= ~TOSTOP;
        tcsetattr(STDIN_FILENO, TCSANOW, &tio);
    } else {
        check(0, "TOSTOP tcgetattr");
    }
    printf("TOSTOP-OK\n");

    /* ---- SIGSTOP/SIGCONT sent with kill(2) ---- */
    pid_t s = fork();
    if (s == 0) {
        reset_child_signals();
        for (;;)
            msleep(100);
    }
    if (s > 0) {
        int st = 0;
        kill(s, SIGSTOP);
        pid_t r = wait_retry(s, &st, WUNTRACED);
        check(r == s && WIFSTOPPED(st) && WSTOPSIG(st) == SIGSTOP,
              "SIGSTOP stop st=%#x", st);
        kill(s, SIGCONT);
        memset(&st, 0, sizeof st);
        r = wait_retry(s, &st, WCONTINUED);
        check(r == s && WIFCONTINUED(st), "SIGSTOP WCONTINUED st=%#x", st);
        kill(s, SIGKILL);
        memset(&st, 0, sizeof st);
        r = wait_retry(s, &st, 0);
        check(r == s && WIFSIGNALED(st) && WTERMSIG(st) == SIGKILL,
              "SIGKILL stopped task st=%#x", st);
    }
    printf("SIGSTOP-OK\n");

    /* ---- session leader opening /dev/ptmx without O_NOCTTY acquires ---- */
    pid_t y = fork();
    if (y == 0) {
        reset_child_signals();
        if (setsid() < 0)
            _exit(71);
        int m = open("/dev/ptmx", O_RDWR);
        if (m < 0)
            _exit(72);
        int zero = 0;
        ioctl(m, TIOCSPTLCK, &zero);
        int fg = tcgetpgrp(m);
        int t = open("/dev/tty", O_RDWR | O_NOCTTY);
        int ok = (fg == getpgrp()) && t >= 0 && isatty(t) == 1;
        if (t >= 0)
            close(t);
        close(m);
        _exit(ok ? 0 : 73);
    }
    if (y > 0) {
        int st = 0;
        pid_t r = wait_retry(y, &st, 0);
        check(r == y && WIFEXITED(st) && WEXITSTATUS(st) == 0,
              "AUTO-CTTY ptmx acquire st=%#x", st);
        printf("AUTOCTTY-OK\n");
    }

    /* ---- TIOCNOTTY: release, /dev/tty ENXIO, SIGHUP, reacquire ---- */
    got_hup = 0;
    errno = 0;
    int nr = ioctl(STDIN_FILENO, TIOCNOTTY, 0);
    check(nr == 0, "NOTTY ioctl errno=%d", errno);
    int nfd = open("/dev/tty", O_RDWR | O_NOCTTY);
    int nerr = errno;
    if (nfd >= 0)
        close(nfd);
    check(nfd < 0 && nerr == ENXIO, "NOTTY /dev/tty errno=%d", nerr);
    check(got_hup != 0, "NOTTY SIGHUP handler ran");
    errno = 0;
    int ar = ioctl(STDIN_FILENO, TIOCSCTTY, 0);
    check(ar == 0, "NOTTY reacquire errno=%d", errno);
    int afd = open("/dev/tty", O_RDWR | O_NOCTTY);
    check(afd >= 0, "NOTTY /dev/tty after reacquire");
    if (afd >= 0)
        close(afd);
    got_hup = 0;
    printf("NOTTY-OK\n");

    /* ---- master close: SIGHUP, EIO on read, ENXIO on /dev/tty ---- */
    printf("HUP-READY\n");
    char c = 0;
    errno = 0;
    ssize_t n = read(STDIN_FILENO, &c, 1);
    int rerr = errno;
    int tfd = open("/dev/tty", O_RDWR | O_NOCTTY);
    int terr = errno;
    if (tfd >= 0)
        close(tfd);
    check(n < 0 && rerr == EIO, "HUP slave read n=%ld errno=%d", (long)n, rerr);
    check(got_hup != 0, "HUP SIGHUP handler ran");
    check(tfd < 0 && terr == ENXIO, "HUP /dev/tty errno=%d", terr);
    if (hup_report_fd >= 0) {
        char rep[160];
        int rl = snprintf(rep, sizeof rep,
                          "PTYJOB-HUP n=%ld c=%d errno=%d hup=%d tty=%d terr=%d ok=%d failures=%d\n",
                          (long)n, (int)c, rerr, (int)got_hup, tfd, terr,
                          (n < 0 && rerr == EIO && got_hup && tfd < 0 &&
                           terr == ENXIO) ? 1 : 0,
                          failures);
        if (rl > 0) {
            ssize_t w = write(hup_report_fd, rep, (size_t)rl);
            (void)w;
        }
        close(hup_report_fd);
        hup_report_fd = -1;
    }
    return failures == 0 ? 0 : 1;
}

/* ---- parent: master driver ------------------------------------------------ */

static int contains(const char *buf, size_t len, const char *needle) {
    size_t n = strlen(needle);
    if (n == 0 || len < n)
        return 0;
    for (size_t i = 0; i + n <= len; i++) {
        if (memcmp(buf + i, needle, n) == 0)
            return 1;
    }
    return 0;
}

static void master_write(int fd, const char *data, size_t n) {
    if (fd >= 0)
        write(fd, data, n);
}

static int driver(void);

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    /* The kernel starts this program as a process-group/session leader; a
     * second setsid() must fail with EPERM (POSIX). */
    errno = 0;
    pid_t self_sid = setsid();
    if (self_sid < 0 && errno == EPERM)
        printf("PTYJOB-LEADER-SETSID OK\n");
    else
        printf("PTYJOB-LEADER-SETSID FAIL ret=%d errno=%d\n", (int)self_sid, errno);
    /* Run the forkpty driver in a non-session-leader child.  The kernel shell
     * starts each Linux program in its own session; forkpty must not acquire
     * the master as the *driver's* controlling terminal (real terminal
     * emulators are not session leaders either).  The child P inherits the
     * parent's session and process group, so the session leader that
     * login_tty creates below can acquire the new slave. */
    if (pipe(hres) != 0)
        hres[0] = hres[1] = -1;
    pid_t p = fork();
    if (p < 0) {
        printf("PTYJOB-FAIL fork errno=%d (%s)\n", errno, strerror(errno));
        return 2;
    }
    if (p == 0) {
        /* Keep the read end here; the PTY driver passes the write end to the
         * grandchild and only then closes its own copy. */
        hup_report_fd = hres[1];
        _exit(driver());
    }
    if (hres[1] >= 0)
        close(hres[1]);
    int st = 0;
    if (waitpid(p, &st, 0) != p) {
        printf("PTYJOB-FAIL wait errno=%d (%s)\n", errno, strerror(errno));
        return 2;
    }
    if (!(WIFEXITED(st) && WEXITSTATUS(st) == 0)) {
        printf("PTYJOB-DRIVER-STATUS %#x\n", st);
        return 1;
    }
    return 0;
}

static int driver(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    struct winsize ws;
    memset(&ws, 0, sizeof ws);
    ws.ws_row = 40;
    ws.ws_col = 100;
    int master = -1;
    pid_t pid = forkpty(&master, NULL, NULL, &ws);
    if (pid < 0) {
        printf("PTYJOB-FAIL forkpty errno=%d (%s)\n", errno, strerror(errno));
        return 2;
    }
    if (pid == 0) {
        _exit(child_main());
    }
    if (hup_report_fd >= 0) {
        close(hup_report_fd);
        hup_report_fd = -1;
    }
    int fl = fcntl(master, F_GETFL);
    fcntl(master, F_SETFL, fl | O_NONBLOCK);
    if (hres[0] >= 0) {
        int rf = fcntl(hres[0], F_GETFL);
        fcntl(hres[0], F_SETFL, rf | O_NONBLOCK);
    }

    static char transcript[65536];
    size_t tlen = 0;
    static char report[512];
    size_t rlen = 0;
    int acted_ready = 0, acted_bg = 0, acted_intr = 0, acted_susp = 0;
    int acted_cont = 0, acted_hup = 0;
    int timed_out = 0;
    struct timespec tick = {0, 50 * 1000 * 1000};

    for (int loops = 0; loops < 2400; loops++) { /* <= 120 s */
        if (master >= 0) {
            struct pollfd pf = {.fd = master, .events = POLLIN};
            int pr = poll(&pf, 1, 50);
            if (pr > 0 && (pf.revents & (POLLIN | POLLHUP))) {
                char buf[1024];
                for (;;) {
                    ssize_t n = read(master, buf, sizeof buf);
                    if (n <= 0)
                        break;
                    if (tlen + (size_t)n < sizeof transcript) {
                        memcpy(transcript + tlen, buf, (size_t)n);
                        tlen += (size_t)n;
                    }
                }
            }
        } else {
            nanosleep(&tick, NULL);
        }

        if (!acted_ready && contains(transcript, tlen, "PROBE-READY")) {
            struct winsize nw;
            memset(&nw, 0, sizeof nw);
            nw.ws_row = 50;
            nw.ws_col = 110;
            ioctl(master, TIOCSWINSZ, &nw);
            acted_ready = 1;
        }
        if (!acted_bg && contains(transcript, tlen, "BG-CONTINUED")) {
            master_write(master, "x\n", 2);
            acted_bg = 1;
        }
        if (!acted_intr && contains(transcript, tlen, "INTR-WAIT")) {
            master_write(master, "\x03", 1);
            acted_intr = 1;
        }
        if (!acted_susp && contains(transcript, tlen, "SUSP-WAIT")) {
            master_write(master, "\x1a", 1);
            acted_susp = 1;
        }
        if (!acted_cont && contains(transcript, tlen, "CONT-WAIT")) {
            master_write(master, "g\n", 2);
            acted_cont = 1;
        }
        if (!acted_hup && contains(transcript, tlen, "HUP-READY")) {
            close(master);
            master = -1;
            acted_hup = 1;
        }

        if (hres[0] >= 0) {
            char rb[128];
            ssize_t rn = read(hres[0], rb, sizeof rb);
            if (rn > 0 && rlen + (size_t)rn < sizeof report) {
                memcpy(report + rlen, rb, (size_t)rn);
                rlen += (size_t)rn;
            } else if (rn == 0) {
                close(hres[0]);
                hres[0] = -1;
            }
        }

        int st = 0;
        pid_t r = waitpid(pid, &st, WNOHANG);
        if (r == pid) {
            printf("\nPTYJOB-TRANSCRIPT-BEGIN\n");
            fwrite(transcript, 1, tlen, stdout);
            printf("\nPTYJOB-TRANSCRIPT-END\n");
            printf("PTYJOB-REPORT-BEGIN\n");
            fwrite(report, 1, rlen, stdout);
            printf("PTYJOB-REPORT-END\n");
            printf("PTYJOB-CHILD-STATUS %#x\n", st);
            int ok = WIFEXITED(st) && WEXITSTATUS(st) == 0;
            printf("PTYJOB-RESULT %s\n", ok ? "PASS" : "FAIL");
            return ok ? 0 : 1;
        }
        if (loops == 2399)
            timed_out = 1;
    }
    if (timed_out) {
        printf("\nPTYJOB-TRANSCRIPT-BEGIN\n");
        fwrite(transcript, 1, tlen, stdout);
        printf("\nPTYJOB-TRANSCRIPT-END\n");
        printf("PTYJOB-FAIL timeout\n");
        if (master >= 0)
            close(master);
        kill(pid, SIGKILL);
    }
    return 1;
}
