/*
 * xfce-session: FerrumOS Xfce 4.18 session runner.
 *
 * The display manager starts rootless Xwayland and the Ferrum X11 WM shim,
 * then execs this program through the static de-launch shim.  It starts the
 * real xfconfd, starts xfwm4 for window management (when the shim did not
 * already claim WM_S0), starts the real xfce4-session, and finally tears the
 * helpers down when xfce4-session exits (including a panel/terminal logout).
 *
 * This is a session *runner*, not a replacement for Xfce: xfce4-session,
 * xfwm4, xfce4-panel, xfdesktop, xfsettingsd, xfconfd and xfce4-terminal are
 * the unmodified Ubuntu 24.04 Xfce 4.18 binaries.
 *
 * It is deliberately a normal Linux-ABI program (libX11 only); the native
 * session launcher starts it through de-launch.
 */
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

#include <X11/Xatom.h>
#include <X11/Xlib.h>

static volatile sig_atomic_t stopping;

static void marker(const char *fmt, ...)
{
    va_list ap;
    va_start(ap, fmt);
    vfprintf(stdout, fmt, ap);
    va_end(ap);
    fputc('\n', stdout);
    fflush(stdout);
}

static void on_signal(int sig)
{
    (void)sig;
    stopping = 1;
}

static void set_path_env(void)
{
    setenv("XKB_CONFIG_ROOT", "/disk/share/xkb", 1);
    setenv("XKB_CONFIG_EXTRA_PATH", "/disk/share/xkb", 1);
    setenv("XFCE4_PANEL_PLUGINS", "/disk/lib/xfce4/panel/plugins", 1);
    setenv("GDK_BACKEND", "x11", 1);
    setenv("QT_QPA_PLATFORM", "xcb", 1);
    setenv("GTK_A11Y", "none", 1);
    setenv("NO_AT_BRIDGE", "1", 1);
    setenv("GSETTINGS_BACKEND", "memory", 1);
    setenv("GIO_USE_VFS", "local", 1);
    setenv("SHELL", "/disk/bin/dash", 1);
    setenv("XDG_CURRENT_DESKTOP", "XFCE", 1);
    setenv("XDG_SESSION_DESKTOP", "xfce", 1);
    setenv("DESKTOP_SESSION", "xfce", 1);
    if (getenv("PATH") == NULL)
        setenv("PATH", "/bin:/disk/bin", 1);
    if (getenv("HOME") == NULL)
        setenv("HOME", "/tmp/home", 1);
    if (getenv("LANG") == NULL)
        setenv("LANG", "C", 1);
}

static Display *wait_for_x(void)
{
    int i;
    for (i = 0; i < 600; i++) {
        Display *dpy = XOpenDisplay(NULL);
        if (dpy != NULL) {
            marker("XFCE-X-DISPLAY display=%s", DisplayString(dpy));
            return dpy;
        }
        if (i == 0 || (i % 50) == 0)
            marker("XFCE-X-WAIT attempt=%d display=%s", i,
                   getenv("DISPLAY") ? getenv("DISPLAY") : "(default)");
        usleep(200000);
    }
    return NULL;
}

static int wm_present(Display *dpy)
{
    Atom atom = XInternAtom(dpy, "_NET_SUPPORTING_WM_CHECK", False);
    Atom type = None;
    int format = 0;
    unsigned long nitems = 0, after = 0;
    unsigned char *data = NULL;
    int ok = 0;

    if (XGetWindowProperty(dpy, DefaultRootWindow(dpy), atom, 0, 1, False,
                           XA_WINDOW, &type, &format, &nitems, &after,
                           &data) == Success) {
        if (type == XA_WINDOW && format == 32 && nitems >= 1) {
            Window w = ((Window *)data)[0];
            ok = w != None;
        }
        if (data != NULL)
            XFree(data);
    }
    return ok;
}

static pid_t start_program(const char *path, char *const argv[])
{
    pid_t pid = fork();
    if (pid < 0) {
        marker("XFCE-SPAWN-FAIL path=%s errno=%d", path, errno);
        return -1;
    }
    if (pid == 0) {
        execv(path, argv);
        fprintf(stderr, "xfce-session: execv %s: %s\n", path, strerror(errno));
        _exit(127);
    }
    return pid;
}

static void terminate(pid_t pid, const char *what)
{
    if (pid <= 0)
        return;
    marker("XFCE-TEARDOWN %s pid=%ld signal=15", what, (long)pid);
    kill(pid, SIGTERM);
    usleep(250000);
    marker("XFCE-TEARDOWN %s pid=%ld signal=9", what, (long)pid);
    kill(pid, SIGKILL);
    waitpid(pid, NULL, WNOHANG);
}

static int wait_xfconfd(void)
{
    int i;
    for (i = 0; i < 100; i++) {
        pid_t pid = fork();
        if (pid == 0) {
            int nullfd = open("/dev/null", O_WRONLY);
            if (nullfd >= 0) {
                dup2(nullfd, 1);
                dup2(nullfd, 2);
            }
            execl("/disk/bin/xfconf-query", "xfconf-query",
                  "-c", "xfce4-session", "-l", (char *)NULL);
            _exit(127);
        }
        if (pid > 0) {
            int status = 0;
            if (waitpid(pid, &status, 0) == pid && WIFEXITED(status)
                && WEXITSTATUS(status) == 0)
                return 0;
        }
        usleep(100000);
    }
    return -1;
}

int main(void)
{
    Display *dpy;
    pid_t conf_pid = -1, wm_pid = -1, session_pid = -1;
    int status = 0;

    setvbuf(stdout, NULL, _IOLBF, 0);
    signal(SIGTERM, on_signal);
    signal(SIGINT, on_signal);
    signal(SIGCHLD, SIG_DFL);
    set_path_env();
    marker("XFCE-SESSION-START display=%s wayland=%s",
           getenv("DISPLAY") ? getenv("DISPLAY") : "(default)",
           getenv("WAYLAND_DISPLAY") ? getenv("WAYLAND_DISPLAY") : "(none)");
    marker("XFCE-SESSION-ENV dbus=%s runtime=%s",
           getenv("DBUS_SESSION_BUS_ADDRESS") ? getenv("DBUS_SESSION_BUS_ADDRESS") : "(none)",
           getenv("XDG_RUNTIME_DIR") ? getenv("XDG_RUNTIME_DIR") : "(none)");

    dpy = wait_for_x();
    if (dpy == NULL) {
        marker("XFCE-SESSION-FAIL no-x-display");
        return 4;
    }

    /* xfconfd must be a real running daemon before xfce4-session, panel and
     * xfdesktop read the system channel files.  The Ferrum D-Bus broker can
     * activate services only as native ELF; xfconfd is a Linux ABI binary,
     * so start it explicitly instead of relying on org.xfce.Xfconf
     * activation. */
    {
        char *argv[] = { "/disk/lib/xfce4/xfconf/xfconfd", NULL };
        conf_pid = start_program(argv[0], argv);
        if (conf_pid > 0) {
            marker("XFCE-XFCONFD pid=%ld", (long)conf_pid);
            if (wait_xfconfd() == 0)
                marker("XFCE-XFCONFD-READY pid=%ld", (long)conf_pid);
            else
                marker("XFCE-XFCONFD-TIMEOUT pid=%ld", (long)conf_pid);
        } else {
            marker("XFCE-XFCONFD-MISSING path=/disk/lib/xfce4/xfconf/xfconfd");
        }
    }

    if (wm_present(dpy)) {
        marker("XFCE-WM mode=existing");
    } else {
        char *argv[] = { "/disk/bin/xfwm4", "--compositor=off",
                         "--vblank=off", NULL };
        wm_pid = start_program(argv[0], argv);
        if (wm_pid > 0) {
            int i;
            marker("XFCE-WM-START mode=xfwm4 pid=%ld", (long)wm_pid);
            for (i = 0; i < 300; i++) {
                if (wm_present(dpy)) {
                    marker("XFCE-WM-READY mode=xfwm4 pid=%ld", (long)wm_pid);
                    break;
                }
                usleep(100000);
            }
            if (i == 300)
                marker("XFCE-WM-TIMEOUT mode=xfwm4 pid=%ld", (long)wm_pid);
        } else {
            marker("XFCE-WM-UNAVAILABLE mode=xfwm4");
        }
    }

    {
        char *argv[] = { "/disk/bin/xfce4-session", NULL };
        session_pid = start_program(argv[0], argv);
    }
    if (session_pid <= 0) {
        marker("XFCE-SESSION-FAIL spawn-xfce4-session");
        terminate(wm_pid, "wm");
        terminate(conf_pid, "xfconfd");
        XCloseDisplay(dpy);
        return 5;
    }
    marker("XFCE-SESSION-READY pid=%ld", (long)session_pid);

    while (!stopping) {
        pid_t r = waitpid(session_pid, &status, 0);
        if (r == session_pid)
            break;
        if (r < 0 && errno == EINTR)
            continue;
        break;
    }
    if (stopping && session_pid > 0)
        terminate(session_pid, "xfce4-session");
    if (WIFEXITED(status))
        marker("XFCE-SESSION-EXIT status=%d", WEXITSTATUS(status));
    else if (WIFSIGNALED(status))
        marker("XFCE-SESSION-EXIT signal=%d", WTERMSIG(status));
    else
        marker("XFCE-SESSION-EXIT status=unknown");

    terminate(wm_pid, "wm");
    terminate(conf_pid, "xfconfd");
    XCloseDisplay(dpy);
    return WIFEXITED(status) ? WEXITSTATUS(status) : 5;
}
