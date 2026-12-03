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
#include <sys/stat.h>
#include <sys/wait.h>
#include <time.h>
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
    setenv("PANEL_DEBUG", "positioning,application,main", 1);
    setenv("GDK_BACKEND", "x11", 1);
    setenv("QT_QPA_PLATFORM", "xcb", 1);
    setenv("GTK_A11Y", "none", 1);
    setenv("GTK_ICON_THEME", "hicolor", 1);
    setenv("NO_AT_BRIDGE", "1", 1);
    setenv("GSETTINGS_BACKEND", "memory", 1);
    setenv("GIO_USE_VFS", "local", 1);
    setenv("SHELL", "/disk/bin/dash", 1);
    /* XFCE is an X11 session.  The display manager exports the greeter's
     * Wayland socket to the session; remove it (and Wayland-only backend
     * selection) from every child so GTK/Xfce clients cannot connect to the
     * greeter compositor instead of DISPLAY=:0.  Xwayland was already
     * started by the DM and keeps its own environment. */
    setenv("XDG_SESSION_TYPE", "x11", 1);
    setenv("XDG_CURRENT_DESKTOP", "XFCE", 1);
    setenv("XDG_SESSION_DESKTOP", "xfce", 1);
    setenv("DESKTOP_SESSION", "xfce", 1);
    unsetenv("WAYLAND_DISPLAY");
    unsetenv("WAYLAND_SOCKET");
    if (getenv("PATH") == NULL)
        setenv("PATH", "/bin:/disk/bin", 1);
    if (getenv("HOME") == NULL)
        setenv("HOME", "/tmp/home", 1);
    if (getenv("LANG") == NULL)
        setenv("LANG", "C", 1);
}

static long now_ms(void);

/* Read the live root-window geometry and the size Xlib saw when this
 * connection was established.  Xwayland can accept X connections before its
 * RandR output has a mode; the root is 0x0 at that point and xfwm4 exits with
 * "Could not find a screen to manage".  Requiring both values to be non-zero
 * rejects that half-initialised server. */
static int x_root_size(Display *dpy, unsigned long *root_id,
                       int *root_w, int *root_h,
                       int *display_w, int *display_h)
{
    Window root = DefaultRootWindow(dpy);
    Window parent = None;
    int x = 0, y = 0;
    unsigned int w = 0, h = 0, border = 0, depth = 0;
    Status got = XGetGeometry(dpy, root, &parent, &x, &y, &w, &h,
                              &border, &depth);

    (void)parent;
    (void)x;
    (void)y;
    (void)border;
    (void)depth;
    *root_id = (unsigned long)root;
    *root_w = got ? (int)w : 0;
    *root_h = got ? (int)h : 0;
    *display_w = DisplayWidth(dpy, DefaultScreen(dpy));
    *display_h = DisplayHeight(dpy, DefaultScreen(dpy));
    return *root_w > 0 && *root_h > 0 && *display_w > 0 && *display_h > 0;
}

static Display *wait_for_x(void)
{
    int i;
    long start = now_ms();

    for (i = 0; i < 9000; i++) {
        Display *dpy = XOpenDisplay(NULL);
        if (dpy != NULL) {
            unsigned long root = 0;
            int rw = 0, rh = 0, dw = 0, dh = 0;
            if (x_root_size(dpy, &root, &rw, &rh, &dw, &dh)) {
                marker("XFCE-X-DISPLAY display=%s", DisplayString(dpy));
                marker("XFCE-X-ROOT w=%d h=%d display_w=%d display_h=%d "
                       "root=0x%lx attempt=%d elapsed_ms=%ld",
                       rw, rh, dw, dh, root, i, now_ms() - start);
                return dpy;
            }
            if (i == 0 || (i % 25) == 0)
                marker("XFCE-X-ROOT-WAIT attempt=%d w=%d h=%d display_w=%d "
                       "display_h=%d elapsed_ms=%ld",
                       i, rw, rh, dw, dh, now_ms() - start);
            /* DisplayWidth/Height are fixed at connection setup, so a size
             * that arrives after this XOpenDisplay needs a fresh connection
             * to be observed. */
            XCloseDisplay(dpy);
        } else if (i == 0 || (i % 50) == 0) {
            marker("XFCE-X-WAIT attempt=%d display=%s", i,
                   getenv("DISPLAY") ? getenv("DISPLAY") : "(default)");
        }
        usleep(200000);
    }
    marker("XFCE-X-ROOT-TIMEOUT attempts=%d elapsed_ms=%ld",
           i, now_ms() - start);
    return NULL;
}

static Window wm_check_window(Display *dpy)
{
    Atom atom = XInternAtom(dpy, "_NET_SUPPORTING_WM_CHECK", False);
    Atom type = None;
    int format = 0;
    unsigned long nitems = 0, after = 0;
    unsigned char *data = NULL;
    Window check = None;

    if (XGetWindowProperty(dpy, DefaultRootWindow(dpy), atom, 0, 1, False,
                           XA_WINDOW, &type, &format, &nitems, &after,
                           &data) == Success) {
        if (type == XA_WINDOW && format == 32 && nitems >= 1)
            check = ((Window *)data)[0];
        if (data != NULL)
            XFree(data);
    }
    return check;
}

static int wm_present(Display *dpy)
{
    return wm_check_window(dpy) != None;
}

static long now_ms(void)
{
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0)
        return 0;
    return (long)ts.tv_sec * 1000L + (long)(ts.tv_nsec / 1000000L);
}

static void proc_field(pid_t pid, const char *leaf, char *buf, size_t n)
{
    char path[64];
    int fd;
    ssize_t r;

    snprintf(path, sizeof(path), "/proc/%ld/%s", (long)pid, leaf);
    fd = open(path, O_RDONLY);
    buf[0] = '\0';
    if (fd < 0)
        return;
    r = read(fd, buf, n - 1);
    close(fd);
    if (r <= 0) {
        buf[0] = '\0';
        return;
    }
    buf[r] = '\0';
    while (r > 0 && (buf[r - 1] == '\n' || buf[r - 1] == '\r'))
        buf[--r] = '\0';
}

/* /proc/PID/stat field 3, without trusting the executable name (which can
 * contain spaces and parentheses); the last ')' ends the name field. */
static char proc_state(pid_t pid)
{
    char stat[512];
    char *p;

    proc_field(pid, "stat", stat, sizeof(stat));
    p = strrchr(stat, ')');
    if (p == NULL || p[1] != ' ' || p[2] == '\0')
        return '?';
    return p[2];
}

/* Pull the two scheduler counters that tell a spinning client from one that
 * is blocked in a syscall.  `/proc/PID/sched` is this kernel's real sched
 * summary, not a fabricated Linux CFS dump. */
static void proc_sched_counters(pid_t pid, unsigned long *switches,
                                unsigned long *runtime_ms)
{
    char buf[2048];
    char *p;

    *switches = 0;
    *runtime_ms = 0;
    proc_field(pid, "sched", buf, sizeof(buf));
    p = strstr(buf, ".nr_switches");
    if (p != NULL && (p = strchr(p, ':')) != NULL)
        *switches = strtoul(p + 1, NULL, 10);
    p = strstr(buf, ".se.sum_exec_runtime");
    if (p != NULL && (p = strchr(p, ':')) != NULL) {
        unsigned long sec = strtoul(p + 1, &p, 10);
        unsigned long usec = 0;
        if (*p == '.')
            usec = strtoul(p + 1, NULL, 10);
        *runtime_ms = sec * 1000UL + usec / 1000UL;
    }
}

static int wm_diag(Display *dpy, pid_t pid, pid_t conf_pid, long start_ms)
{
    Window check = wm_check_window(dpy);
    Window wm_s0 = XGetSelectionOwner(
        dpy, XInternAtom(dpy, "WM_S0", False));
    char wchan[32];
    char xfconfd[32] = "not-started";
    unsigned long switches, runtime_ms;
    int status = 0;
    pid_t r;

    proc_field(pid, "wchan", wchan, sizeof(wchan));
    proc_sched_counters(pid, &switches, &runtime_ms);
    if (conf_pid > 0) {
        int cstatus = 0;
        pid_t cr = waitpid(conf_pid, &cstatus, WNOHANG);
        if (cr == conf_pid) {
            if (WIFEXITED(cstatus))
                snprintf(xfconfd, sizeof(xfconfd), "exit=%d",
                         WEXITSTATUS(cstatus));
            else if (WIFSIGNALED(cstatus))
                snprintf(xfconfd, sizeof(xfconfd), "signal=%d",
                         WTERMSIG(cstatus));
            else
                snprintf(xfconfd, sizeof(xfconfd), "exit=unknown");
        } else {
            snprintf(xfconfd, sizeof(xfconfd), "alive");
        }
    }
    r = waitpid(pid, &status, WNOHANG);
    marker("XFCE-WM-WAIT pid=%ld elapsed_ms=%ld check=0x%lx wm_s0=0x%lx "
           "alive=%s state=%c wchan=%s cpu_ms=%lu switches=%lu xfconfd=%s",
           (long)pid, now_ms() - start_ms,
           (unsigned long)check, (unsigned long)wm_s0,
           r == pid ? "no" : "yes", proc_state(pid),
           wchan[0] ? wchan : "-", runtime_ms, switches, xfconfd);
    if (r == pid) {
        if (WIFEXITED(status))
            marker("XFCE-WM-EXIT pid=%ld status=%d", (long)pid,
                   WEXITSTATUS(status));
        else if (WIFSIGNALED(status))
            marker("XFCE-WM-EXIT pid=%ld signal=%d", (long)pid,
                   WTERMSIG(status));
        else
            marker("XFCE-WM-EXIT pid=%ld status=unknown", (long)pid);
        return 1;
    }
    return 0;
}

static void wm_name(Display *dpy, Window check, char *name, size_t n)
{
    Atom atom = XInternAtom(dpy, "_NET_WM_NAME", False);
    Atom type = None;
    int format = 0;
    unsigned long nitems = 0, after = 0;
    unsigned char *data = NULL;

    name[0] = '\0';
    if (check == None)
        return;
    if (XGetWindowProperty(dpy, check, atom, 0, 255, False,
                           XInternAtom(dpy, "UTF8_STRING", False), &type,
                           &format, &nitems, &after, &data) == Success) {
        if (data != NULL && nitems > 0) {
            size_t copy = nitems < n - 1 ? nitems : n - 1;
            memcpy(name, data, copy);
            name[copy] = '\0';
        }
        if (data != NULL)
            XFree(data);
    }
}

/* Report the root geometry and any existing WM/selection owner at the moment
 * xfwm4 is about to start.  This makes a 0x0-screen race and a selection
 * conflict visible in the serial log instead of only in xfwm4's exit code. */
static void log_root_state(Display *dpy, const char *tag)
{
    unsigned long root = 0;
    int rw = 0, rh = 0, dw = 0, dh = 0;
    Window check = wm_check_window(dpy);
    Window wm_s0 = XGetSelectionOwner(dpy,
                                      XInternAtom(dpy, "WM_S0", False));
    char name[256];
    int ready;

    ready = x_root_size(dpy, &root, &rw, &rh, &dw, &dh);
    wm_name(dpy, check, name, sizeof(name));
    marker("XFCE-WM-ROOT tag=%s root=0x%lx w=%d h=%d display_w=%d "
           "display_h=%d ready=%d check=0x%lx wm_s0=0x%lx wm_name=\"%s\"",
           tag, root, rw, rh, dw, dh, ready, (unsigned long)check,
           (unsigned long)wm_s0, name);
}

/* start_program variant that also redirects the child's stderr to a file and
 * returns a read-only descriptor for the runner to forward verbatim.  The file
 * is created in the parent before fork so the read end always exists. */
static pid_t start_program_stderr(const char *path, char *const argv[],
                                  const char *stderr_path, int *read_fd)
{
    int capfd = -1;
    pid_t pid;

    if (read_fd != NULL)
        *read_fd = -1;
    if (stderr_path != NULL && stderr_path[0] != '\0') {
        capfd = open(stderr_path, O_WRONLY | O_CREAT | O_TRUNC, 0600);
        if (capfd < 0)
            marker("XFCE-SPAWN-STDERR-OPEN path=%s errno=%d",
                   stderr_path, errno);
    }
    pid = fork();
    if (pid < 0) {
        marker("XFCE-SPAWN-FAIL path=%s errno=%d", path, errno);
        if (capfd >= 0)
            close(capfd);
        return -1;
    }
    if (pid == 0) {
        if (capfd >= 0) {
            if (dup2(capfd, STDERR_FILENO) < 0)
                _exit(126);
            if (capfd != STDERR_FILENO)
                close(capfd);
        }
        execv(path, argv);
        fprintf(stderr, "xfce-session: execv %s: %s\n", path, strerror(errno));
        _exit(127);
    }
    if (capfd >= 0)
        close(capfd);
    if (read_fd != NULL && stderr_path != NULL && stderr_path[0] != '\0') {
        *read_fd = open(stderr_path, O_RDONLY);
        if (*read_fd < 0)
            marker("XFCE-SPAWN-STDERR-READ path=%s errno=%d",
                   stderr_path, errno);
    }
    return pid;
}

static pid_t start_program(const char *path, char *const argv[])
{
    return start_program_stderr(path, argv, NULL, NULL);
}

static unsigned long pump_stderr(int fd)
{
    char buf[4096];
    unsigned long total = 0;
    ssize_t n;

    if (fd < 0)
        return 0;
    for (;;) {
        n = read(fd, buf, sizeof(buf));
        if (n > 0) {
            fwrite(buf, 1, (size_t)n, stderr);
            total += (unsigned long)n;
        } else if (n < 0 && errno == EINTR) {
            continue;
        } else {
            break;
        }
    }
    if (total > 0)
        fflush(stderr);
    return total;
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

/* Wait for the real xfconfd to finish its startup window alive.
 * Do not open a stream of short-lived xfconf-query connections here: the
 * bounded D-Bus broker reuses client slots, and a probe storm can make the
 * daemon lose org.xfce.Xfconf before xfce4-session, the panel and xfdesktop
 * connect.  A short bounded settle plus a real process liveness check is
 * enough; the panel itself will wait for the name if it is still arriving. */
static int wait_xfconfd(pid_t pid)
{
    long start = now_ms();
    int i;

    for (i = 0; i < 100; i++) {
        int status = 0;
        pid_t r = waitpid(pid, &status, WNOHANG);
        if (r == pid) {
            if (WIFEXITED(status))
                marker("XFCE-XFCONFD-EXIT pid=%ld status=%d", (long)pid,
                       WEXITSTATUS(status));
            else if (WIFSIGNALED(status))
                marker("XFCE-XFCONFD-EXIT pid=%ld signal=%d", (long)pid,
                       WTERMSIG(status));
            else
                marker("XFCE-XFCONFD-EXIT pid=%ld status=unknown", (long)pid);
            return -1;
        }
        if (i == 50) {
            marker("XFCE-XFCONFD-READY pid=%ld wait_ms=%ld", (long)pid,
                   now_ms() - start);
            return 0;
        }
        usleep(100000);
    }
    marker("XFCE-XFCONFD-READY pid=%ld wait_ms=%ld", (long)pid,
           now_ms() - start);
    return 0;
}

/* Thunar and xfdesktop call stat-like queries on the FFS2 mount root that
 * currently return EINVAL for /disk itself.  Copy the wallpaper into the
 * writable memfs and point xfdesktop at that file; subpaths below /disk are
 * readable, so the copy uses ordinary open/read/write. */
static void stage_wallpaper(void)
{
    char buf[65536];
    ssize_t n;
    unsigned long total = 0;
    int in = open("/disk/share/backgrounds/xfce/ferrum-xfce.png", O_RDONLY);
    int out;

    if (in < 0) {
        marker("XFCE-WALLPAPER-FAIL open src errno=%d", errno);
        return;
    }
    out = open("/tmp/ferrum-xfce.png", O_WRONLY | O_CREAT | O_TRUNC, 0644);
    if (out < 0) {
        marker("XFCE-WALLPAPER-FAIL create dst errno=%d", errno);
        close(in);
        return;
    }
    while ((n = read(in, buf, sizeof(buf))) > 0) {
        ssize_t off = 0;
        while (off < n) {
            ssize_t w = write(out, buf + off, (size_t)(n - off));
            if (w <= 0) {
                marker("XFCE-WALLPAPER-FAIL write errno=%d", errno);
                close(in);
                close(out);
                return;
            }
            off += w;
        }
        total += (unsigned long)n;
    }
    close(in);
    close(out);
    marker("XFCE-WALLPAPER-READY bytes=%lu path=/tmp/ferrum-xfce.png", total);
}

/* xfce4-session runs the real iceauth to create its XSMP cookie.  The
 * packaged xfce4-session is patched to /tmp/iceauth because the initrd root
 * is read-only; stage the packaged helper before the session manager starts. */
static void stage_iceauth(void)
{
    char buf[65536];
    ssize_t n;
    unsigned long total = 0;
    int in = open("/disk/bin/iceauth", O_RDONLY);
    int out;

    if (in < 0) {
        marker("XFCE-ICEAUTH-FAIL open src errno=%d", errno);
        return;
    }
    out = open("/tmp/iceauth", O_WRONLY | O_CREAT | O_TRUNC, 0755);
    if (out < 0) {
        marker("XFCE-ICEAUTH-FAIL create dst errno=%d", errno);
        close(in);
        return;
    }
    while ((n = read(in, buf, sizeof(buf))) > 0) {
        ssize_t off = 0;
        while (off < n) {
            ssize_t w = write(out, buf + off, (size_t)(n - off));
            if (w <= 0) {
                marker("XFCE-ICEAUTH-FAIL write errno=%d", errno);
                close(in);
                close(out);
                return;
            }
            off += w;
        }
        total += (unsigned long)n;
    }
    close(in);
    close(out);
    marker("XFCE-ICEAUTH-READY path=/tmp/iceauth bytes=%lu", total);
}

int main(void)
{
    Display *dpy;
    pid_t conf_pid = -1, wm_pid = -1, session_pid = -1, term_pid = -1;
    int status = 0;
    int wm_err_fd = -1;
    unsigned long wm_err_bytes = 0;

    setvbuf(stdout, NULL, _IOLBF, 0);
    signal(SIGTERM, on_signal);
    signal(SIGINT, on_signal);
    signal(SIGCHLD, SIG_DFL);
    set_path_env();
    /* Xfce's ICE session-management handshake wants the shared socket
     * directory.  The initrd root is read-only, but /tmp is the writable
     * session memfs; create it before xfce4-session starts. */
    mkdir("/tmp/.ICE-unix", 01777);
    chmod("/tmp/.ICE-unix", 01777);

    marker("XFCE-SESSION-START display=%s wayland=%s",
           getenv("DISPLAY") ? getenv("DISPLAY") : "(default)",
           getenv("WAYLAND_DISPLAY") ? getenv("WAYLAND_DISPLAY") : "(none)");
    marker("XFCE-SESSION-X11-ENV display=%s gdk=%s session_type=%s "
           "wayland=%s",
           getenv("DISPLAY") ? getenv("DISPLAY") : "(default)",
           getenv("GDK_BACKEND") ? getenv("GDK_BACKEND") : "(unset)",
           getenv("XDG_SESSION_TYPE") ? getenv("XDG_SESSION_TYPE") : "(unset)",
           getenv("WAYLAND_DISPLAY") ? getenv("WAYLAND_DISPLAY") : "(unset)");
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
            wait_xfconfd(conf_pid);
        } else {
            marker("XFCE-XFCONFD-MISSING path=/disk/lib/xfce4/xfconf/xfconfd");
        }
    }

    stage_iceauth();
    stage_wallpaper();

    log_root_state(dpy, "before-wm");
    {
        Window check = wm_check_window(dpy);
        Window wm_s0 = XGetSelectionOwner(
            dpy, XInternAtom(dpy, "WM_S0", False));
        char name[256];

        int existing = (check != None || wm_s0 != None);
        int existing_xfwm4;

        wm_name(dpy, check, name, sizeof(name));
        existing_xfwm4 = existing && strcmp(name, "Xfwm4") == 0;
        marker("XFCE-WM-CHECK check=0x%lx wm_s0=0x%lx present=%s "
               "name=\"%s\" xfwm4=%s", (unsigned long)check,
               (unsigned long)wm_s0, existing ? "yes" : "no", name,
               existing_xfwm4 ? "yes" : "no");
        if (existing_xfwm4) {
            /* A real xfwm4 already owns the display (session re-entry).
             * Keep it rather than starting a second window manager. */
            marker("XFCE-WM mode=existing check=0x%lx wm_s0=0x%lx",
                   (unsigned long)check, (unsigned long)wm_s0);
            marker("XFCE-WM-READY mode=existing");
        } else {
            char *argv[5] = { "/disk/bin/xfwm4", "--compositor=off",
                              "--vblank=off", NULL, NULL };
            if (existing) {
                /* Never trust an arbitrary check/selection owner.  The XFCE
                 * helper is redirect-only now; a stale owner gets replaced by
                 * the real xfwm4 instead of silently skipping it. */
                marker("XFCE-WM-CONFLICT check=0x%lx wm_s0=0x%lx "
                       "name=\"%s\" action=replace", (unsigned long)check,
                       (unsigned long)wm_s0, name);
                argv[3] = "--replace";
            }
            marker("XFCE-WM-ENV display=%s gdk=%s session_type=%s "
                   "wayland=%s",
                   getenv("DISPLAY") ? getenv("DISPLAY") : "(unset)",
                   getenv("GDK_BACKEND") ? getenv("GDK_BACKEND") : "(unset)",
                   getenv("XDG_SESSION_TYPE") ? getenv("XDG_SESSION_TYPE")
                                              : "(unset)",
                   getenv("WAYLAND_DISPLAY") ? getenv("WAYLAND_DISPLAY")
                                             : "(unset)");
            wm_pid = start_program_stderr(argv[0], argv,
                                          "/tmp/xfce-xfwm4.stderr",
                                          &wm_err_fd);
            if (wm_pid > 0) {
                int i, gone = 0;
                long start_ms = now_ms();
                marker("XFCE-WM-START mode=xfwm4 pid=%ld", (long)wm_pid);
                marker("XFCE-WM-STDERR-FILE pid=%ld path=/tmp/xfce-xfwm4.stderr",
                       (long)wm_pid);
                /* A loaded TCG host can need many minutes for GTK3/xfwm4 to
                 * finish initialize() and claim WM_S0.  Poll with periodic
                 * diagnostics instead of silently declaring the WM absent: the
                 * gate requires the real selection and reports why it stopped.
                 * Forward xfwm4's stderr verbatim while waiting. */
                for (i = 0; i < 18000; i++) {
                    wm_err_bytes += pump_stderr(wm_err_fd);
                    if (wm_present(dpy)) {
                        Window ready_check = wm_check_window(dpy);
                        wm_name(dpy, ready_check, name, sizeof(name));
                        marker("XFCE-WM-READY mode=xfwm4 pid=%ld "
                               "check=0x%lx name=\"%s\" elapsed_ms=%ld "
                               "root_w=%d root_h=%d",
                               (long)wm_pid, (unsigned long)ready_check, name,
                               now_ms() - start_ms,
                               DisplayWidth(dpy, DefaultScreen(dpy)),
                               DisplayHeight(dpy, DefaultScreen(dpy)));
                        break;
                    }
                    if ((i % 300) == 0 &&
                        wm_diag(dpy, wm_pid, conf_pid, start_ms)) {
                        gone = 1;
                        wm_pid = -1;
                        break;
                    }
                    usleep(100000);
                }
                wm_err_bytes += pump_stderr(wm_err_fd);
                if (i == 18000)
                    marker("XFCE-WM-TIMEOUT mode=xfwm4 pid=%ld elapsed_ms=%ld",
                           (long)wm_pid, now_ms() - start_ms);
                else if (gone)
                    marker("XFCE-WM-UNAVAILABLE mode=xfwm4 reason=exited");
            } else {
                marker("XFCE-WM-UNAVAILABLE mode=xfwm4");
            }
        }
    }

    /* Start the real session manager only after xfwm4 owns the selection.
     * Starting it first (the previous experiment) left xfwm4 asleep before
     * its first X window with a frozen CPU time; the panel/desktop don't
     * wait for the check themselves (--disable-wm-check), but xfwm4 does
     * its own X setup best when it is the only session child running. */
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

    /* xfce4-session's Failsafe startup waits for each priority group to
     * register over ICE.  The panel/desktop deliberately skip that handshake
     * (see xfce4-session.xml), so start the real terminal client directly:
     * VTE owns the PTY and xfce-terminal-demo drives the visible keyboard
     * proof and the org.xfce.SessionManager logout.  SESSION_MANAGER is not
     * in our env, so the terminal takes its fast no-session-manager path. */
    {
        char *argv[] = {
            "/disk/bin/xfce4-terminal", "--disable-server",
            "--title=Ferrum XFCE Terminal",
            "--geometry=100x30+40+90",
            "--color-bg=#103050", "--color-text=#e8e8e8",
            "--command=/disk/bin/xfce-terminal-demo", NULL
        };
        term_pid = start_program(argv[0], argv);
        marker("XFCE-CLIENT-START name=xfce4-terminal pid=%ld",
               (long)term_pid);
    }

    while (!stopping) {
        pid_t r = waitpid(session_pid, &status, WNOHANG);
        if (r == session_pid)
            break;
        if (r < 0 && errno != EINTR)
            break;
        wm_err_bytes += pump_stderr(wm_err_fd);
        usleep(200000);
    }
    if (stopping && session_pid > 0)
        terminate(session_pid, "xfce4-session");
    if (WIFEXITED(status))
        marker("XFCE-SESSION-EXIT status=%d", WEXITSTATUS(status));
    else if (WIFSIGNALED(status))
        marker("XFCE-SESSION-EXIT signal=%d", WTERMSIG(status));
    else
        marker("XFCE-SESSION-EXIT status=unknown");

    terminate(term_pid, "terminal");
    terminate(wm_pid, "wm");
    terminate(conf_pid, "xfconfd");
    wm_err_bytes += pump_stderr(wm_err_fd);
    if (wm_err_fd >= 0) {
        close(wm_err_fd);
        wm_err_fd = -1;
        marker("XFCE-WM-STDERR-END bytes=%lu", wm_err_bytes);
    }
    XCloseDisplay(dpy);
    return WIFEXITED(status) ? WEXITSTATUS(status) : 5;
}
