/*
 * plasma-launch: prepare the FerrumOS guest for a KDE Plasma Wayland
 * session and supervise it.
 *
 * This is the KDE counterpart of `gnome-launch.c`.  The guest root is the
 * read-only initrd; the staged Linux runtime lives on the FerrumFS2 data
 * partition mounted at /disk.  Everything Plasma needs that is compiled with
 * an absolute `/usr` prefix is published from /disk/usr through symlinks
 * (see publish_usr()).
 *
 * `--session` is the packaged-session entry point driven by the display
 * manager through `ferrum-session`:
 *
 *   1. wait for the dm-created session bus;
 *   2. start `kwin_wayland` as a *nested* compositor on the parent native
 *      `wayland-native` socket (its Wayland output backend, QPainter
 *      software compositing: no DRM, no GL, no libinput);
 *   3. start `plasmashell` against KWin's own Wayland socket;
 *   4. report QMP-visible progress markers on the serial console;
 *   5. on SIGTERM/logout, stop plasmashell and kwin and report the exact
 *      session status.
 *
 * The launcher does not emulate anything: KWin 5.27's Wayland backend is a
 * real nested Wayland client, plasmashell is the real Plasma 5.27 desktop
 * shell, and the Qt/KF5 closure is the unmodified Ubuntu 24.04 build.
 *
 * Build (the gates do this):
 *   gcc -O2 -static -no-pie tests/desktop/plasma_launch.c \
 *       -o build/diskbin/plasma-launch
 */
#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

/* Set by the optional SIGTERM handler: the display manager stops a session
 * by asking this supervisor to exit (there is no Plasma session manager in
 * this milestone, so there is no desktop logout UI to click). */
static volatile sig_atomic_t g_stop;

static void request_stop(int sig)
{
    (void)sig;
    g_stop = 1;
}

static void mkdir_p(const char *path, mode_t mode)
{
    char buf[512];
    size_t n = strlen(path);
    if (n == 0 || n >= sizeof(buf)) return;
    memcpy(buf, path, n + 1);
    for (size_t i = 1; i < n; i++) {
        if (buf[i] == '/') {
            buf[i] = '\0';
            if (mkdir(buf, mode) != 0 && errno != EEXIST) { /* best effort */ }
            buf[i] = '/';
        }
    }
    if (mkdir(buf, mode) != 0 && errno != EEXIST) { /* best effort */ }
}

static void set_env(const char *key, const char *value)
{
    if (setenv(key, value, 1) != 0)
        fprintf(stderr, "plasma-launch: setenv %s failed: %s\n", key,
                strerror(errno));
}

/* Keep a display-manager supplied value; only fill in a default. */
static void set_default_env(const char *key, const char *value)
{
    const char *cur = getenv(key);
    if (cur && *cur) return;
    set_env(key, value);
}

/* Replace only the generic ferrum-session fallback value. */
static void set_generic_fallback(const char *key, const char *generic,
                                 const char *value)
{
    const char *cur = getenv(key);
    if (cur && *cur && strcmp(cur, generic) != 0) return;
    set_env(key, value);
}

static void sleep_ms(int ms)
{
    struct timespec ts = { .tv_sec = ms / 1000,
                           .tv_nsec = (long)(ms % 1000) * 1000 * 1000 };
    while (nanosleep(&ts, &ts) != 0 && errno == EINTR) { }
}

static int connect_path(const char *path)
{
    int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if (fd < 0) return -1;
    struct sockaddr_un sa;
    memset(&sa, 0, sizeof(sa));
    sa.sun_family = AF_UNIX;
    if (strlen(path) >= sizeof(sa.sun_path)) { close(fd); return -1; }
    strcpy(sa.sun_path, path);
    int rc = connect(fd, (struct sockaddr *)&sa, sizeof(sa));
    close(fd);
    return rc;
}

/* Wait until a filesystem unix socket accepts connections. */
static int wait_socket(const char *path, int timeout_s, const char *label)
{
    time_t end = time(NULL) + timeout_s;
    while (time(NULL) < end) {
        if (connect_path(path) == 0) {
            printf("PLASMA-SOCKET-READY label=%s path=%s\n", label, path);
            fflush(stdout);
            return 0;
        }
        sleep_ms(200);
    }
    fprintf(stderr, "plasma-launch: %s socket %s did not appear\n", label,
            path);
    return -1;
}

/* Wait for a serial progress line in a child's log file.  Child stderr is
 * redirected to the log where the guest console is unavailable. */
static int wait_marker_in_file(const char *path, const char *marker,
                               int timeout_s)
{
    time_t end = time(NULL) + timeout_s;
    while (time(NULL) < end) {
        FILE *f = fopen(path, "r");
        if (f) {
            char buf[8192];
            size_t n = fread(buf, 1, sizeof(buf) - 1, f);
            fclose(f);
            buf[n] = 0;
            if (strstr(buf, marker) != NULL) return 0;
        }
        if (g_stop) return -1;
        sleep_ms(250);
    }
    return -1;
}

static pid_t spawn_child(char *const argv[], const char *log_path)
{
    pid_t pid = fork();
    if (pid < 0) return -1;
    if (pid == 0) {
        /* Child output must not interleave raw with the launcher's markers;
         * a log path redirects it, otherwise it shares the console. */
        if (log_path) {
            int fd = open(log_path, O_WRONLY | O_CREAT | O_TRUNC, 0644);
            if (fd >= 0) {
                dup2(fd, 1);
                dup2(fd, 2);
                close(fd);
            }
        }
        execv(argv[0], argv);
        fprintf(stderr, "plasma-launch: exec %s: %s\n", argv[0],
                strerror(errno));
        _exit(127);
    }
    return pid;
}

static void stop_child(pid_t pid, const char *label)
{
    if (pid <= 0) return;
    printf("PLASMA-STOP label=%s pid=%d\n", label, (int)pid);
    fflush(stdout);
    kill(pid, SIGTERM);
    for (int i = 0; i < 60; i++) {
        int st = 0;
        pid_t r = waitpid(pid, &st, WNOHANG);
        if (r == pid || (r < 0 && errno == ECHILD)) {
            printf("PLASMA-STOPPED label=%s status=%d\n", label, st);
            fflush(stdout);
            return;
        }
        sleep_ms(100);
    }
    kill(pid, SIGKILL);
    waitpid(pid, NULL, 0);
    printf("PLASMA-STOPPED label=%s status=killed\n", label);
    fflush(stdout);
}

/* The initrd owns /usr/share/dbus-1 and /usr/bin is read-only, so publish
 * each staged runtime directory instead of replacing /usr wholesale.  These
 * are exactly the directories the KDE closure installs under /disk/usr. */
struct usr_link { const char *link; const char *target; };

static const struct usr_link USR_LINKS[] = {
    { "/usr/lib", "/disk/usr/lib" },
    { "/usr/libexec", "/disk/usr/libexec" },
    { "/usr/share/plasma", "/disk/usr/share/plasma" },
    { "/usr/share/kf5", "/disk/usr/share/kf5" },
    { "/usr/share/kservices5", "/disk/usr/share/kservices5" },
    { "/usr/share/ksplash", "/disk/usr/share/ksplash" },
    { "/usr/share/kssl", "/disk/usr/share/kssl" },
    { "/usr/share/kxmlgui5", "/disk/usr/share/kxmlgui5" },
    { "/usr/share/solid", "/disk/usr/share/solid" },
    { "/usr/share/color-schemes", "/disk/usr/share/color-schemes" },
    { "/usr/share/desktop-directories", "/disk/usr/share/desktop-directories" },
    { "/usr/share/wallpapers", "/disk/usr/share/wallpapers" },
    { "/usr/share/icons", "/disk/usr/share/icons" },
    { "/usr/share/fonts", "/disk/usr/share/fonts" },
    { "/usr/share/fontconfig", "/disk/usr/share/fontconfig" },
    { "/usr/share/mime", "/disk/usr/share/mime" },
    { "/usr/share/locale", "/disk/usr/share/locale" },
    { "/usr/share/applications", "/disk/usr/share/applications" },
    { "/usr/share/dbus-1/services", "/disk/usr/share/dbus-1/services" },
    { "/usr/share/dbus-1/interfaces", "/disk/usr/share/dbus-1/interfaces" },
    { "/usr/share/X11", "/disk/usr/share/X11" },
    { "/usr/share/wayland-sessions", "/disk/usr/share/wayland-sessions" },
};

static void publish_usr(void)
{
    int ok = 0, present = 0, failed = 0;
    for (size_t i = 0; i < sizeof(USR_LINKS) / sizeof(USR_LINKS[0]); i++) {
        struct stat st;
        if (lstat(USR_LINKS[i].link, &st) == 0) {
            present++;
            continue;
        }
        mkdir_p(USR_LINKS[i].link, 0755);
        /* mkdir_p created a directory only for the parent walk; the final
         * component may now exist as an empty directory, in which case the
         * symlink cannot be created.  Remove an empty directory we just
         * made and retry. */
        if (rmdir(USR_LINKS[i].link) != 0 && errno != ENOENT) {
            /* A non-empty real directory is legitimate (the initrd ships
             * /usr/share/dbus-1); leave it and report it as present. */
            present++;
            continue;
        }
        if (symlink(USR_LINKS[i].target, USR_LINKS[i].link) == 0) {
            ok++;
        } else {
            failed++;
            fprintf(stderr, "plasma-launch: symlink %s -> %s: %s\n",
                    USR_LINKS[i].link, USR_LINKS[i].target, strerror(errno));
        }
    }
    printf("PLASMA-USR-LINKS created=%d present=%d failed=%d\n", ok, present,
           failed);
    fflush(stdout);
}

static void publish_qt_plugins(void)
{
    /* Qt cannot be told a plugin root through one variable for every kind of
     * plugin; the compiled default is /usr/lib/x86_64-linux-gnu/qt5/plugins.
     * /usr/lib is published above, so the staged copy is found without a
     * variable.  QT_PLUGIN_PATH is still set as an explicit, inspectable
     * location for the session (the launcher prints it). */
    set_env("QT_PLUGIN_PATH", "/disk/usr/lib/x86_64-linux-gnu/qt5/plugins");
    set_env("QT_QPA_PLATFORMTHEME", "KDEPlasmaPlatformTheme");
}

/* plasmashell needs a Plasma config that starts from a known layout.  The
 * default look-and-feel is applied when no config exists; write a minimal
 * plasma-org.kde.plasma.desktop-appletsrc with the standard panel so the
 * gate asserts the real panel geometry instead of depending on whether the
 * first-run layout was written before the pixel sample. */
static void write_plasma_config(void)
{
    const char *cfgdir = getenv("XDG_CONFIG_HOME");
    if (!cfgdir || !*cfgdir) cfgdir = "/tmp/config";
    char path[512];
    snprintf(path, sizeof(path), "%s/plasma-org.kde.plasma.desktop-appletsrc",
             cfgdir);
    mkdir_p(cfgdir, 0755);
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    if (fd < 0) {
        fprintf(stderr, "plasma-launch: %s: %s\n", path, strerror(errno));
        return;
    }
    static const char text[] =
        "[ActionPlugins][0]\n"
        "MiddleButton;NoModifier=org.kde.paste\n"
        "RightButton;NoModifier=org.kde.contextmenu\n"
        "\n"
        "[Containments][1]\n"
        "activityId=\n"
        "formfactor=0\n"
        "immutability=1\n"
        "lastScreen=0\n"
        "location=0\n"
        "plugin=org.kde.plasma.desktop\n"
        "wallpaperplugin=org.kde.image\n"
        "\n"
        "[Containments][1][General]\n"
        "ToolBoxButtonState=topcenter\n"
        "\n"
        "[Containments][1][Wallpaper][org.kde.image][General]\n"
        "Image=file:///disk/usr/share/wallpapers/ferrum/plasmashell.png\n"
        "FillMode=2\n"
        "\n"
        "[Containments][2]\n"
        "activityId=\n"
        "formfactor=2\n"
        "immutability=1\n"
        "lastScreen=0\n"
        "location=4\n"
        "plugin=org.kde.panel\n"
        "\n"
        "[Containments][2][Applets][3]\n"
        "immutability=1\n"
        "plugin=org.kde.plasma.kickoff\n"
        "\n"
        "[Containments][2][Applets][3][Configuration][General]\n"
        "favoritesPortedToKAstats=true\n"
        "\n"
        "[Containments][2][Applets][4]\n"
        "immutability=1\n"
        "plugin=org.kde.plasma.taskmanager\n"
        "\n"
        "[Containments][2][Applets][5]\n"
        "immutability=1\n"
        "plugin=org.kde.plasma.digitalclock\n"
        "\n"
        "[Containments][2][General]\n"
        "AppletOrder=3;4;5\n"
        "\n"
        "[Containments][3]\n"
        "activityId=\n"
        "formfactor=2\n"
        "immutability=1\n"
        "lastScreen=0\n"
        "location=4\n"
        "plugin=org.kde.plasma.panel\n"
        "\n"
        "[Containments][3][Applets][6]\n"
        "immutability=1\n"
        "plugin=org.kde.plasma.systemtray\n"
        "\n"
        "[Containments][3][General]\n"
        "AppletOrder=6\n"
        "\n"
        "[ScreenMapping]\n"
        "\n"
        "[ScreenMapping][0]\n"
        "IdCounter=2\n"
        "ItemIds[0][0]=1\n"
        "ItemIds[1][0]=2\n"
        "\n"
        "[Wallpaper]\n"
        "plugin=org.kde.image\n"
        "\n"
        "[Wallpaper][org.kde.image][General]\n"
        "Image=file:///disk/usr/share/wallpapers/ferrum/plasmashell.png\n"
        "FillMode=2\n";
    size_t off = 0;
    while (off < sizeof(text) - 1) {
        ssize_t n = write(fd, text + off, sizeof(text) - 1 - off);
        if (n <= 0) break;
        off += (size_t)n;
    }
    close(fd);
    printf("PLASMA-CONFIG path=%s bytes=%zu\n", path, off);
    fflush(stdout);
}

/* Plasma writes per-user state; the guest has no writable account home in
 * the shipped image.  Use the session scratch dirs the display manager
 * already exports and make them writable for the session uid. */
static void prepare_session_dirs(void)
{
    const char *runtime = getenv("XDG_RUNTIME_DIR");
    const char *cache = getenv("XDG_CACHE_HOME");
    const char *config = getenv("XDG_CONFIG_HOME");
    const char *data = getenv("XDG_DATA_HOME");
    const char *home = getenv("HOME");
    struct { const char *path; mode_t mode; } dirs[] = {
        { runtime, 0700 },
        { cache, 0755 },
        { config, 0755 },
        { data, 0755 },
        { home, 0755 },
        { "/tmp/ksocket-ferrum", 0755 },
    };
    for (size_t i = 0; i < sizeof(dirs) / sizeof(dirs[0]); i++) {
        if (!dirs[i].path || !*dirs[i].path) continue;
        mkdir_p(dirs[i].path, dirs[i].mode);
        chmod(dirs[i].path, dirs[i].mode);
    }
    const char *tmp = getenv("TMPDIR");
    mkdir_p(tmp && *tmp ? tmp : "/tmp", 0755);
}

/* plasmashell aborts its shell load when it cannot reach the activity
 * manager.  kactivitymanagerd is a KF5 daemon that only needs the session
 * bus; starting it explicitly (rather than relying on .service activation)
 * keeps the dependency visible in the serial log. */
static pid_t start_kactivitymanagerd(const char *log_path)
{
    char *argv[] = { (char *)"/disk/usr/libexec/kactivitymanagerd", NULL };
    pid_t pid = spawn_child(argv, log_path);
    if (pid > 0) {
        printf("PLASMA-ACTIVITY pid=%d\n", (int)pid);
        fflush(stdout);
    }
    return pid;
}

static int run_session(const char *parent_display)
{
    const char *addr = getenv("DBUS_SESSION_BUS_ADDRESS");
    if (!addr || !*addr) {
        fprintf(stderr, "plasma-launch: no DBUS_SESSION_BUS_ADDRESS; the "
                        "session manager must start the native broker\n");
        return 1;
    }
    const char *p = strstr(addr, "unix:path=");
    if (!p) {
        fprintf(stderr, "plasma-launch: unsupported bus address %s\n", addr);
        return 1;
    }
    p += strlen("unix:path=");
    char bus_path[256];
    size_t n = strcspn(p, ",;");
    if (n == 0 || n >= sizeof(bus_path)) return 1;
    memcpy(bus_path, p, n);
    bus_path[n] = 0;
    if (wait_socket(bus_path, 180, "SESSION-BUS") != 0) return 1;

    publish_usr();
    publish_qt_plugins();
    prepare_session_dirs();

    set_default_env("WAYLAND_DISPLAY", parent_display);
    set_generic_fallback("XDG_SESSION_TYPE", "wayland", "wayland");
    set_default_env("XDG_CURRENT_DESKTOP", "KDE");
    set_default_env("XDG_SESSION_DESKTOP", "plasma");
    set_default_env("DESKTOP_SESSION", "plasma");
    set_default_env("XDG_SEAT", "seat0");
    set_generic_fallback("LANG", "C", "C.UTF-8");
    set_generic_fallback("LC_ALL", "C", "C.UTF-8");
    set_default_env("SHELL", "/bin/sh");
    set_env("XDG_DATA_DIRS", "/disk/usr/share:/disk/share");
    set_env("XDG_CONFIG_DIRS", "/disk/etc/xdg");
    set_env("XDG_CACHE_HOME", "/tmp/cache");
    set_env("XDG_CONFIG_HOME", "/tmp/config");
    set_env("XDG_DATA_HOME", "/tmp/share");
    set_env("KDEDIRS", "/disk/usr");
    set_env("KDE_FULL_SESSION", "true");
    set_env("KDE_SESSION_VERSION", "5");
    set_env("KDE_SESSION_UID", "1000");
    /* Qt selects its platform plugins by directory; the compiled default
     * lives under /usr/lib (published from /disk) and the variable makes the
     * choice explicit in the log. */
    set_env("QT_QPA_PLATFORM", "wayland");
    set_env("QT_WAYLAND_SHELL_INTEGRATION", "kwin-shell");
    set_env("QT_WAYLAND_DISABLE_WINDOWDECORATION", "");
    /* No GPU in this lane: KWin's Wayland output backend composites with
     * QPainter (KWIN_COMPOSE=Q) and Qt raster paints its widgets.  Neither
     * Mesa GL nor EGL is opened by the desktop itself; a client that asks
     * for GL gets the documented softpipe fallback. */
    set_env("KWIN_COMPOSE", "Q");
    set_env("LIBGL_ALWAYS_SOFTWARE", "1");
    set_env("GALLIUM_DRIVER", "softpipe");
    set_env("MESA_LOADER_DRIVER_OVERRIDE", "swrast");
    set_env("LIBGL_DRIVERS_PATH", "/disk/lib/dri");
    set_env("GBM_BACKENDS_PATH", "/disk/lib/gbm");
    set_env("__EGL_VENDOR_LIBRARY_DIRS", "/disk/share/glvnd/egl_vendor.d");
    set_env("FONTCONFIG_FILE", "/disk/etc/fonts/fonts.conf");
    set_env("FONTCONFIG_PATH", "/disk/etc/fonts");
    set_env("XKB_CONFIG_ROOT", "/disk/share/X11/xkb");
    set_env("XKB_CONFIG_EXTRA_PATH", "/disk/share/X11/xkb");
    set_env("PATH", "/disk/bin:/bin:/usr/bin");
    set_env("LD_LIBRARY_PATH",
            "/disk/lib:/disk/lib64:/disk/usr/lib/x86_64-linux-gnu");
    set_env("NO_AT_BRIDGE", "1");

    write_plasma_config();

    /* The session bus is a *native* FerrumOS broker; QtDBus talks to it
     * normally.  The display manager also started a system bus; Plasma's
     * system proxies (UPower/polkit/NetworkManager) are not part of this
     * milestone, so point the system bus at the same broker so a system
     * lookup fails fast instead of blocking on an unreachable socket. */
    {
        const char *sys = getenv("DBUS_SYSTEM_BUS_ADDRESS");
        if (!sys || !*sys) set_env("DBUS_SYSTEM_BUS_ADDRESS", addr);
    }

    /* KWin's own nested Wayland socket.  It lives in XDG_RUNTIME_DIR like
     * every other compositor; the gate parses the emitted name. */
    const char *runtime = getenv("XDG_RUNTIME_DIR");
    if (!runtime || !*runtime) runtime = "/tmp/xdg";
    char kwin_socket[256];
    snprintf(kwin_socket, sizeof(kwin_socket), "%s/wayland-plasma-0", runtime);
    unlink(kwin_socket);

    char *kwin_argv[] = {
        (char *)"/disk/usr/bin/kwin_wayland",
        (char *)"--socket", kwin_socket,
        (char *)"--no-lockscreen",
        (char *)"--no-global-shortcuts",
        NULL
    };
    /* --no-global-shortcuts and --no-lockscreen exist in 5.27; the launcher
     * prints its argv so the evidence shows exactly what ran. */
    printf("PLASMA-KWIN-ARGV %s %s %s %s\n", kwin_argv[0], kwin_argv[1],
           kwin_argv[2], kwin_argv[3]);
    fflush(stdout);

    pid_t activity = start_kactivitymanagerd("/tmp/plasma-activity.log");
    pid_t kwin = spawn_child(kwin_argv, "/tmp/plasma-kwin.log");
    if (kwin < 0) {
        stop_child(activity, "activity");
        return 1;
    }
    printf("PLASMA-KWIN pid=%d log=/tmp/plasma-kwin.log\n", (int)kwin);
    fflush(stdout);
    if (wait_socket(kwin_socket, 600, "KWIN") != 0) {
        stop_child(kwin, "kwin");
        stop_child(activity, "activity");
        return 1;
    }
    /* KWin needs a moment after bind() before it accepts a Qt client: it
     * still has to finish the output/compositor setup.  The gate prints
     * KWIN-READY when its log says so; the socket is the hard requirement. */
    if (wait_marker_in_file("/tmp/plasma-kwin.log", "KWIN-READY-TO-SERVE",
                            30) != 0) {
        printf("PLASMA-KWIN-NOTE no-ready-marker socket-accepted\n");
        fflush(stdout);
    }

    set_env("WAYLAND_DISPLAY", kwin_socket);
    printf("PLASMA-DISPLAY wayland=%s\n", kwin_socket);
    fflush(stdout);

    char *ps_argv[] = {
        (char *)"/disk/usr/bin/plasmashell",
        (char *)"--no-respawn",
        NULL
    };
    pid_t ps = spawn_child(ps_argv, "/tmp/plasma-shell.log");
    if (ps < 0) {
        stop_child(kwin, "kwin");
        stop_child(activity, "activity");
        return 1;
    }
    printf("PLASMA-SHELL pid=%d log=/tmp/plasma-shell.log\n", (int)ps);
    fflush(stdout);

    /* Monitor the shell and KWin.  A clean display-manager stop arrives as
     * SIGTERM on this supervisor. */
    int shell_status = -1;
    int kwin_status = -1;
    const char *reason = "unknown";
    while (!g_stop) {
        int st = 0;
        pid_t r = waitpid(ps, &st, WNOHANG);
        if (r == ps) {
            shell_status = st;
            reason = "shell-exit";
            break;
        }
        r = waitpid(kwin, &st, WNOHANG);
        if (r == kwin) {
            kwin_status = st;
            reason = "kwin-exit";
            break;
        }
        sleep_ms(200);
    }
    if (g_stop) reason = "signal";
    printf("PLASMA-SESSION-STOP reason=%s\n", reason);
    fflush(stdout);

    if (shell_status < 0) stop_child(ps, "plasmashell");
    if (kwin_status < 0) stop_child(kwin, "kwin");
    stop_child(activity, "activity");

    int code = 0;
    if (kwin_status >= 0) {
        code = WIFEXITED(kwin_status) ? WEXITSTATUS(kwin_status) : 128;
    } else if (shell_status >= 0) {
        code = WIFEXITED(shell_status) ? WEXITSTATUS(shell_status) : 128;
    }
    if (g_stop && code == 0) code = 0;
    printf("PLASMA-SESSION-DONE reason=%s shell=%d kwin=%d code=%d\n", reason,
           shell_status, kwin_status, code);
    fflush(stdout);
    return code;
}

int main(int argc, char **argv)
{
    int session = 0;
    const char *display = NULL;
    for (int i = 1; i < argc; i++) {
        if (strcmp(argv[i], "--session") == 0) {
            session = 1;
        } else if (strcmp(argv[i], "--display") == 0 && i + 1 < argc) {
            display = argv[++i];
        } else if (strncmp(argv[i], "--wayland-display=", 18) == 0) {
            display = argv[i] + 18;
        } else if (strcmp(argv[i], "--help") == 0) {
            printf("usage: plasma-launch --session [--wayland-display=NAME]\n");
            return 0;
        } else {
            fprintf(stderr, "plasma-launch: unknown option %s\n", argv[i]);
            return 2;
        }
    }
    if (!session) {
        fprintf(stderr, "plasma-launch: --session is required\n");
        return 2;
    }
    /* The parent native compositor socket: ferrum-session exports
     * WAYLAND_DISPLAY for the parent display, and --wayland-display names it
     * explicitly when the launcher is started by hand. */
    if (!display || !*display) display = getenv("WAYLAND_DISPLAY");
    if (!display || !*display) display = "/run/wayland-0";

    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = request_stop;
    sigaction(SIGTERM, &sa, NULL);
    sigaction(SIGINT, &sa, NULL);
    signal(SIGPIPE, SIG_IGN);

    printf("PLASMA-LAUNCH session=plasma parent=%s uid=%d\n", display,
           (int)getuid());
    fflush(stdout);

    /* Publish /usr before any Qt library is mapped: Qt's plugin search and
     * KF5's QStandardPaths use compiled /usr paths. */
    publish_usr();
    publish_qt_plugins();
    prepare_session_dirs();

    int rc = run_session(display);
    printf("PLASMA-LAUNCH-EXIT code=%d\n", rc);
    fflush(stdout);
    return rc;
}
