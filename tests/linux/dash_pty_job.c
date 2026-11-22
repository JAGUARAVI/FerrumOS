/*
 * Drive an interactive `dash -i` through a real PTY and exercise job control.
 *
 * main() forks a non-session-leader driver D (the kernel shell starts every
 * Linux program in its own session; forkpty must not make the *driver* the
 * controlling-terminal owner).  D creates the PTY with forkpty(); the child
 * execve()s /disk/bin/dash -i, so dash becomes the session leader and
 * controlling-terminal owner exactly as a login shell would.
 *
 * D then:
 *   - waits for the interactive prompt
 *   - runs `sleep 30 &`
 *   - runs `jobs` and checks the job is listed as running
 *   - runs `kill %1` and checks dash reports the job as killed/terminated
 *   - runs `exit` and reaps dash
 * Every byte read from the master is echoed to the serial console and kept in
 * a bounded transcript for the marker checks.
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
#include <sys/types.h>
#include <sys/wait.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>

static char transcript[65536];
static size_t tlen;

static int contains_at(const char *needle, size_t from) {
    size_t n = strlen(needle);
    if (n == 0 || tlen < n)
        return 0;
    for (size_t i = from; i + n <= tlen; i++) {
        if (memcmp(transcript + i, needle, n) == 0)
            return 1;
    }
    return 0;
}

static void master_write(int fd, const char *s) {
    if (fd >= 0)
        write(fd, s, strlen(s));
}

static void msleep(int ms) {
    struct timespec ts;
    ts.tv_sec = ms / 1000;
    ts.tv_nsec = (long)(ms % 1000) * 1000000L;
    nanosleep(&ts, NULL);
}

/* Drain whatever the master has, echo it to the console and append it to the
 * transcript. */
static void pump(int master) {
    char buf[1024];
    for (;;) {
        ssize_t n = read(master, buf, sizeof buf);
        if (n <= 0)
            break;
        write(STDOUT_FILENO, buf, (size_t)n);
        if (tlen + (size_t)n < sizeof transcript) {
            memcpy(transcript + tlen, buf, (size_t)n);
            tlen += (size_t)n;
        }
    }
}

static int driver(void) {
    int master = -1;
    struct winsize ws;
    memset(&ws, 0, sizeof ws);
    ws.ws_row = 24;
    ws.ws_col = 80;

    pid_t pid = forkpty(&master, NULL, NULL, &ws);
    if (pid < 0) {
        printf("DASH-PTY-FAIL forkpty errno=%d\n", errno);
        return 2;
    }
    if (pid == 0) {
        static char *argv[] = { (char *)"/disk/bin/dash", (char *)"-i", NULL };
        static char *envp[] = {
            (char *)"PATH=/disk/bin",
            (char *)"HOME=/",
            (char *)"TERM=dumb",
            NULL,
        };
        execve("/disk/bin/dash", argv, envp);
        printf("DASH-PTY-EXEC-FAIL errno=%d\n", errno);
        _exit(127);
    }

    int fl = fcntl(master, F_GETFL);
    fcntl(master, F_SETFL, fl | O_NONBLOCK);

    int stage = 0;
    int prompt_ok = 0, echo_ok = 0, jobs_ok = 0, kill_ok = 0, exit_ok = 0;
    int waited = 0;
    size_t jobs_from = 0, kill_from = 0;

    for (int loops = 0; loops < 4000; loops++) { /* <= 80 s at 20 ms */
        struct pollfd pf = {.fd = master, .events = POLLIN};
        poll(&pf, 1, 20);
        pump(master);
        waited += 20;

        if (stage == 0) {
            if (contains_at("$ ", 0) || contains_at("# ", 0)) {
                prompt_ok = 1;
                printf("\nDASH-PTY-PROMPT\n");
                master_write(master, "sleep 30 &\n");
                stage = 1;
                waited = 0;
            }
        } else if (stage == 1 && waited >= 1500) {
            echo_ok = contains_at("sleep 30 &", 0);
            jobs_from = tlen;
            master_write(master, "jobs\n");
            stage = 2;
            waited = 0;
        } else if (stage == 2 && waited >= 2500) {
            jobs_ok = contains_at("sleep 30", jobs_from) &&
                      (contains_at("Running", jobs_from) ||
                       contains_at("running", jobs_from));
            if (jobs_ok)
                printf("\nDASH-PTY-JOBS-OK\n");
            kill_from = tlen;
            master_write(master, "kill %1 && echo DASH-KILL-OK\n");
            stage = 3;
            waited = 0;
        } else if (stage == 3 && waited >= 2500) {
            /* `kill %1` itself must succeed, and a second `jobs` must show
             * that the job is gone (dash prints Terminated asynchronously). */
            int signaled = contains_at("DASH-KILL-OK", kill_from) ||
                           contains_at("Killed", kill_from) ||
                           contains_at("Terminated", kill_from);
            kill_from = tlen;
            master_write(master, "jobs\n");
            stage = 5;
            waited = 0;
            kill_ok = signaled;
        } else if (stage == 5 && waited >= 2000) {
            int still_running = 0;
            for (size_t i = kill_from; i + 7 <= tlen; i++) {
                if (memcmp(transcript + i, "Running", 7) == 0) {
                    still_running = 1;
                    break;
                }
            }
            kill_ok = kill_ok && !still_running;
            if (kill_ok)
                printf("\nDASH-PTY-KILL-OK\n");
            master_write(master, "exit\n");
            stage = 4;
            waited = 0;
        } else if (stage == 4) {
            int st = 0;
            pid_t r = waitpid(pid, &st, WNOHANG);
            if (r == pid) {
                exit_ok = WIFEXITED(st) && WEXITSTATUS(st) == 0;
                printf("\nDASH-PTY-EXIT status=%d\n", st);
                break;
            }
            if (waited > 15000) {
                printf("\nDASH-PTY-TIMEOUT waiting for dash exit\n");
                kill(pid, SIGKILL);
                waitpid(pid, &st, 0);
                break;
            }
        }
        if (stage == 0 && waited > 30000) {
            printf("\nDASH-PTY-TIMEOUT waiting for prompt\n");
            break;
        }
    }

    if (master >= 0)
        close(master);
    printf("\nDASH-PTY-TRANSCRIPT-BEGIN\n");
    fwrite(transcript, 1, tlen, stdout);
    printf("\nDASH-PTY-TRANSCRIPT-END\n");
    printf("DASH-PTY-CHECKS prompt=%d echo=%d jobs=%d kill=%d exit=%d\n",
           prompt_ok, echo_ok, jobs_ok, kill_ok, exit_ok);
    int ok = prompt_ok && echo_ok && jobs_ok && kill_ok && exit_ok;
    printf("DASH-PTY-RESULT %s\n", ok ? "PASS" : "FAIL");
    return ok ? 0 : 1;
}

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    pid_t p = fork();
    if (p < 0) {
        printf("DASH-PTY-FAIL fork errno=%d\n", errno);
        return 2;
    }
    if (p == 0)
        _exit(driver());
    int st = 0;
    if (waitpid(p, &st, 0) != p)
        return 2;
    return (WIFEXITED(st) && WEXITSTATUS(st) == 0) ? 0 : 1;
}
