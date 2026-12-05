/* hypr-session: FerrumOS Hyprland session helper (Linux ABI).
 *
 * A real Hyprland session starts more than one client: a terminal, a status
 * bar and the session shell.  Hyprland's own `exec`/`exec-once` run
 * `/bin/sh -c`, and /bin/sh on FerrumOS is the native shell, so a Linux-ABI
 * Hyprland cannot use them to start Linux-ABI clients.  This helper starts
 * the additional clients directly, then replaces itself with the GTK session
 * client.  All children keep the session launcher's environment
 * (WAYLAND_DISPLAY, XDG_RUNTIME_DIR, HYPRLAND_INSTANCE_SIGNATURE).
 *
 * Markers:
 *   HYPR-SESSION-TERMINAL pid=N
 *   HYPR-SESSION-TERMINAL2 pid=N
 *   HYPR-SESSION-BAR pid=N
 *   HYPR-SESSION-CLIENT pid=N
 * A missing optional client (bar) logs HYPR-SESSION-SKIP and does not abort
 * the session.
 */
#define _GNU_SOURCE 1
#include <errno.h>
#include <stdlib.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>
#include <sys/types.h>
#include <signal.h>
#include <sys/wait.h>
#include <time.h>

#define TERMINAL "/disk/bin/foot"
#define TERM_TITLE "FERRUM TERMINAL"
#define BAR "/disk/bin/de-layer-bar"
#define BAR_CONFIG "/disk/etc/xdg/waybar/config.jsonc"
#define BAR_STYLE "/disk/etc/xdg/waybar/style.css"
#define CLIENT "/disk/bin/de-session-client"
#define TERM_SHELL "/disk/bin/sh"

/* Capture a client's stderr to a file: foot's own log is the only place its
 * teardown reason appears, and the serial console is too contended to keep
 * it reliably. */
static void redirect_stderr(const char *path)
{
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    if (fd >= 0) {
        dup2(fd, STDERR_FILENO);
        close(fd);
    }
}

static pid_t spawn(char *const argv[], const char *what, const char *shell)
{
    pid_t pid = fork();
    if (pid == 0) {
        if (strcmp(what, "TERMINAL") == 0)
            redirect_stderr("/tmp/foot.log");
        else if (strcmp(what, "TERMINAL2") == 0)
            redirect_stderr("/tmp/foot2.log");
        /* A terminal runs $SHELL.  The display manager sets SHELL from the
         * account database, which is /bin/sh -- the *native* FerrumOS shell
         * and not executable through the Linux ABI.  A Linux-ABI terminal
         * needs the packaged /disk/bin/sh (BusyBox). */
        if (shell)
            setenv("SHELL", shell, 1);
        /* A Linux-ABI client's locale data lives under /disk/lib/locale (the
         * guest's /usr is the read-only initrd), and foot aborts when
         * setlocale(LC_ALL, "") cannot find a UTF-8 locale. */
        setenv("LANG", "C.UTF-8", 1);
        setenv("LC_ALL", "C.UTF-8", 1);
        setenv("LOCPATH", "/disk/lib/locale", 1);
        execv(argv[0], argv);
        fprintf(stderr, "hypr-session: exec %s: %s\n", what, strerror(errno));
        _exit(127);
    }
    if (pid < 0) {
        /* Keep the failure on stdout: the session launcher's stderr can be
         * redirected by the compositor and a silent missing client would look
         * like a gate bug rather than a resource limit. */
        printf("HYPR-SESSION-FAIL what=%s fork=%s\n", what, strerror(errno));
        fflush(stdout);
        return -1;
    }
    printf("HYPR-SESSION-%s pid=%d\n", what, (int)pid);
    fflush(stdout);
    return pid;
}

int main(void)
{
    /* Two terminals tile under `layout = master`: with a single tiled
     * client there is no stack, so the Super+J master/stack swap would be
     * unobservable.  Both are real foot clients with a Linux-ABI shell. */
    /* `sh` with a pipe stdin reads EOF and exits, and foot then tears the
     * window down; give the terminal a long-lived child so the window is a
     * stable session member the gate can see in Hyprland's client list.
     * `-H` additionally keeps foot open after that child exits. */
    char *term1[] = {
        (char *)TERMINAL,
        (char *)"-T", (char *)TERM_TITLE,
        (char *)"-a", (char *)"foot",
        (char *)"-c", (char *)"/disk/etc/xdg/foot/foot.ini",
        (char *)"-w", (char *)"600x360",
        (char *)"-H",
        (char *)"--",
        (char *)"/disk/bin/sh", (char *)"-c", (char *)"while :; do :; done",
        NULL,
    };
    pid_t term1_pid = spawn(term1, "TERMINAL", TERM_SHELL);
    char *term2[] = {
        (char *)TERMINAL,
        (char *)"-T", (char *)"FERRUM TERMINAL 2",
        (char *)"-a", (char *)"foot",
        (char *)"-c", (char *)"/disk/etc/xdg/foot/foot.ini",
        (char *)"-w", (char *)"600x360",
        (char *)"-H",
        (char *)"--",
        (char *)"/disk/bin/sh", (char *)"-c", (char *)"while :; do :; done",
        NULL,
    };
    pid_t term2_pid = spawn(term2, "TERMINAL2", TERM_SHELL);

    if (access(BAR, X_OK) == 0) {
        char *bar[] = {
            (char *)BAR,
            (char *)"-c", (char *)BAR_CONFIG,
            (char *)"-s", (char *)BAR_STYLE,
            NULL,
        };
        spawn(bar, "BAR", (const char *)0);
    } else {
        printf("HYPR-SESSION-SKIP bar=%s\n", BAR);
        fflush(stdout);
    }

    /* Direct check of the terminal's shell contract, independent of foot:
     * a BusyBox `sh -c` pure-shell loop must stay alive on the Linux ABI. */
    {
        pid_t probe = fork();
        if (probe == 0) {
            execl(TERM_SHELL, "sh", "-c", "while :; do :; done", (char *)0);
            _exit(127);
        }
        if (probe > 0) {
            struct timespec ts = { .tv_sec = 2, .tv_nsec = 0 };
            nanosleep(&ts, NULL);
            int st = 0;
            pid_t r = waitpid(probe, &st, WNOHANG);
            if (r == probe)
                printf("HYPR-SESSION-SHELL-EXITED status=%d signaled=%d signal=%d\n",
                       WIFEXITED(st) ? WEXITSTATUS(st) : -1,
                       WIFSIGNALED(st) ? 1 : 0,
                       WIFSIGNALED(st) ? WTERMSIG(st) : 0);
            else
                printf("HYPR-SESSION-SHELL-ALIVE pid=%d\n", (int)probe);
            fflush(stdout);
            if (r != probe)
                kill(probe, SIGKILL);
        }
    }

    /* Supervise the terminals.  A client that exits mid-session is a real
     * defect; report its wait status so the gate transcript carries the
     * reason instead of only a missing window.  The supervisor is a child so
     * this helper can still replace itself with the session client. */
    {
        pid_t sup = fork();
        if (sup == 0) {
            for (int i = 0; i < 2; i++) {
                pid_t p = i == 0 ? term1_pid : term2_pid;
                if (p <= 0)
                    continue;
                int status = 0;
                pid_t r = waitpid(p, &status, 0);
                if (r == p) {
                    printf("HYPR-SESSION-EXITED what=TERMINAL%d status=%d "
                           "signaled=%d signal=%d\n",
                           i + 1,
                           WIFEXITED(status) ? WEXITSTATUS(status) : -1,
                           WIFSIGNALED(status) ? 1 : 0,
                           WIFSIGNALED(status) ? WTERMSIG(status) : 0);
                    fflush(stdout);
                }
            }
            _exit(0);
        }
    }

    /* The session client is the process the launcher reaps and the DM logs
     * out; replace this helper so its exit status is the client's. */
    dup2(STDOUT_FILENO, STDERR_FILENO);
    char *args[] = { (char *)CLIENT, NULL };
    execv(CLIENT, args);
    fprintf(stderr, "hypr-session: exec %s: %s\n", CLIENT, strerror(errno));
    return 127;
}
