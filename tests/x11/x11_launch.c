/*
 * FerrumOS X11 M1 launcher.
 *
 * `linux-spawn` passes argv only; this static Linux-ABI launcher installs the
 * X11/Wayland session environment and execs the real program:
 *
 *   x11-launch xwayland   /disk/bin/Xwayland :0 -rootless -shm ...
 *   x11-launch wm         /disk/bin/x11-wm
 *   x11-launch probe      /disk/bin/x11-probe
 *   x11-launch xeyes      /disk/bin/xeyes -geometry +250+180
 *
 * It also creates /tmp/.X11-unix with the permissions the X server and libX11
 * expect.  It is a test fixture, not part of the OS image.
 */
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <sys/stat.h>
#include <sys/wait.h>

static void put(const char *k, const char *v)
{
    if (setenv(k, v, 1) != 0) {
        fprintf(stderr, "X11-LAUNCH-ENV-FAIL %s=%s: %s\n", k, v,
                strerror(errno));
        _exit(126);
    }
}

/* A display manager already chose the parent Wayland socket and X display.
 * Only fill defaults the caller did not provide. */
static void put_if_unset(const char *k, const char *v)
{
    const char *old = getenv(k);
    if (old == NULL || old[0] == '\0')
        put(k, v);
}

static int copy_file(const char *src, const char *dst)
{
    char buf[65536];
    ssize_t n, off;
    int in = open(src, O_RDONLY);
    if (in < 0) {
        fprintf(stderr, "X11-LAUNCH-COPY open %s: %s\n", src, strerror(errno));
        return -1;
    }
    int out = open(dst, O_WRONLY | O_CREAT | O_TRUNC, 0755);
    if (out < 0) {
        fprintf(stderr, "X11-LAUNCH-COPY create %s: %s\n", dst, strerror(errno));
        close(in);
        return -1;
    }
    while ((n = read(in, buf, sizeof(buf))) > 0) {
        off = 0;
        while (off < n) {
            ssize_t w = write(out, buf + off, (size_t)(n - off));
            if (w <= 0) {
                fprintf(stderr, "X11-LAUNCH-COPY write %s: %s\n", dst,
                        strerror(errno));
                close(in);
                close(out);
                return -1;
            }
            off += w;
        }
    }
    close(in);
    close(out);
    chmod(dst, 0755);
    return 0;
}

static void setup_dirs(void)
{
    mkdir("/tmp", 01777);
    mkdir("/tmp/home", 0777);
    mkdir("/tmp/.X11-unix", 01777);
    chmod("/tmp/.X11-unix", 01777);

    /* Xwayland's os/utils.c Popen() runs "/bin/sh -c <xkbcomp ...>" and
     * writes the Wayland keymap to the helper's stdin.  stage.py patches
     * that literal (and glibc's popen/system shell) to /tmp/sh.  The staged
     * Linux dash runs /tmp/bin/xkbcomp, which compiles the real Wayland
     * keymap into /tmp/xkbc/server-0.xkm; Xwayland's LoadXKM then parses
     * and validates that file before keyboard init. */
    mkdir("/tmp/bin", 0755);
    mkdir("/tmp/xkbc", 0777);
    unlink("/tmp/bin/xkbcomp");
    unlink("/tmp/sh");
    if (copy_file("/disk/bin/xkbcomp", "/tmp/bin/xkbcomp") != 0 ||
        copy_file("/disk/bin/dash", "/tmp/sh") != 0)
        fprintf(stderr, "X11-LAUNCH-COPY failed\n");

    /* Real X clients (setxkbmap, xterm/XIM) look for the compile-time
     * /usr/share/X11 tree.  The guest root is writable but the FFS2 data
     * tree lives at /disk/share; publish the standard absolute paths. */
    mkdir("/usr", 0755);
    mkdir("/usr/share", 0755);
    mkdir("/usr/share/X11", 0755);
    unlink("/usr/share/X11/xkb");
    mkdir("/usr/share/glvnd", 0755);
    unlink("/usr/share/glvnd/egl_vendor.d");
    if (symlink("/disk/share/xkb", "/usr/share/X11/xkb") != 0 &&
        errno != EEXIST)
        fprintf(stderr, "X11-LAUNCH-SYMLINK xkb: %s\n", strerror(errno));
    if (symlink("/disk/share/glvnd/egl_vendor.d",
                "/usr/share/glvnd/egl_vendor.d") != 0 && errno != EEXIST)
        fprintf(stderr, "X11-LAUNCH-SYMLINK glvnd: %s\n", strerror(errno));

    /* Dynamic Linux children (dash, xkbcomp) carry the usual
     * PT_INTERP=/lib64/ld-linux-x86-64.so.2.  The kernel rewrites that to
     * /disk/lib64; keep a root symlink as a belt-and-braces path for any
     * helper that opens it directly. */
    /* X resources for the C-locale M1 session.  Xterm otherwise opens an
     * input method it cannot find on this rootless server and exits before
     * its first MapWindow.  openIm:false is xterm's documented switch; the
     * gate loads this file with xrdb. */
    int xr = open("/tmp/Xresources", O_WRONLY | O_CREAT | O_TRUNC, 0644);
    if (xr >= 0) {
        /* Keep the launch line short.  Long resource options on the kernel
         * serial console can lose their tail to the 16-byte UART RX FIFO
         * while the compositor is logging; these settings are loaded once
         * with xrdb instead.  An empty faceName disables the Xft path, which
         * otherwise stalls on this rootless C-locale session before the
         * first map. */
        static const char res[] =
            "XTerm.openIm: false\n"
            "XTerm*openIm: false\n"
            "XTerm*font: fixed\n"
            "XTerm*faceName:\n"
            "XTerm*faceNameDoublesize:\n"
            "XTerm*geometry: 64x20\n"
            "XTerm*background: white\n"
            "XTerm*foreground: black\n";
        ssize_t wr = write(xr, res, sizeof(res) - 1);
        (void)wr;
        close(xr);
    }
    mkdir("/lib64", 0755);
    unlink("/lib64/ld-linux-x86-64.so.2");
    if (symlink("/disk/lib64/ld-linux-x86-64.so.2",
                "/lib64/ld-linux-x86-64.so.2") != 0)
        fprintf(stderr, "X11-LAUNCH-SYMLINK lib64: %s\n", strerror(errno));
    printf("X11-LAUNCH-XKB bin=/tmp/bin/xkbcomp data=/disk/share/xkb "
           "out=/tmp/xkbc sh=/tmp/sh\n");
    fflush(stdout);
}

int main(int argc, char **argv)
{
    const char *mode;

    if (argc < 2) {
        fprintf(stderr, "usage: %s setup|run|client|xwayland|xwayland-gpu|wm|probe|xeyes\n", argv[0]);
        return 2;
    }
    mode = argv[1];
    setup_dirs();

    put("LD_LIBRARY_PATH", "/disk/lib:/disk/lib64");
    put_if_unset("HOME", "/tmp/home");
    put_if_unset("TMPDIR", "/tmp");
    put_if_unset("XDG_RUNTIME_DIR", "/run");
    put_if_unset("WAYLAND_DISPLAY", "/run/wayland-0");
    put_if_unset("DISPLAY", ":0");
    put_if_unset("PATH", "/disk/bin:/bin");
    put("XKB_CONFIG_ROOT", "/disk/share/xkb");
    put("XKB_CONFIG_EXTRA_PATH", "/disk/share/xkb");
    /* Deliberately do not publish /usr/share/X11/locale or set XLOCALEDIR.
     * The staged locale tree makes Xlib's XOpenIM path block in this
     * rootless session before an Xt client's first MapWindow; the M1
     * boundary is C-locale real clients, not XIM/IME/compose. */
    put("FONTCONFIG_FILE", "/disk/etc/fonts/fonts.conf");
    put("SHELL", "/disk/bin/dash");
    put("TERM", "xterm");
    put("LANG", "C");
    put("LC_ALL", "C");

    /* GPU clients select the staged virtio_gpu Mesa driver explicitly; the
     * Xwayland glamor server path uses the same driver and glvnd vendor
     * file.  The softpipe lanes never read these because x11-launch clears
     * them below. */
    put("LIBGL_DRIVERS_PATH", "/disk/lib/dri");
    put("GBM_BACKENDS_PATH", "/disk/lib/gbm");
    put("__EGL_VENDOR_LIBRARY_FILENAMES",
        "/disk/share/glvnd/egl_vendor.d/50_mesa.json");
    put("__EGL_VENDOR_LIBRARY_DIRS", "/disk/share/glvnd/egl_vendor.d");

    int gpu = strcmp(mode, "xwayland-gpu") == 0 ||
              strcmp(mode, "client-gpu") == 0;
    if (gpu) {
        unsetenv("XWAYLAND_NO_GLAMOR");
        unsetenv("LIBGL_ALWAYS_SOFTWARE");
        unsetenv("GALLIUM_DRIVER");
        put("MESA_LOADER_DRIVER_OVERRIDE", "virtio_gpu");
    } else {
        put("XWAYLAND_NO_GLAMOR", "1");
        put("LIBGL_ALWAYS_SOFTWARE", "1");
        put("GALLIUM_DRIVER", "softpipe");
        put("MESA_LOADER_DRIVER_OVERRIDE", "swrast");
    }

    printf("X11-LAUNCH mode=%s\n", mode);
    fflush(stdout);

    if (strcmp(mode, "setup") == 0) {
        printf("X11-LAUNCH-SETUP ok\n");
        return 0;
    } else if (strcmp(mode, "run") == 0 && argc >= 3) {
        execv(argv[2], &argv[2]);
    } else if ((strcmp(mode, "client") == 0 ||
                strcmp(mode, "client-gpu") == 0 ||
                strcmp(mode, "client-quiet") == 0) && argc >= 4) {
        /* Supervisor for a real client: exec it, wait, and print a stable
         * exit marker.  linux-spawn itself does not report a background
         * child's status.  client-quiet sends the child's stdout/stderr to
         * /dev/null: a chatty X client must not fill the guest serial and
         * stall the X server while the WM has a ConfigureRequest pending. */
        int quiet = strcmp(mode, "client-quiet") == 0;
        const char *name = argv[2];
        pid_t pid = fork();
        if (pid < 0) {
            fprintf(stderr, "X11-LAUNCH-FORK %s: %s\n", name, strerror(errno));
            return 126;
        }
        if (pid == 0) {
            if (quiet) {
                int null = open("/dev/null", O_WRONLY);
                if (null >= 0) {
                    dup2(null, STDOUT_FILENO);
                    dup2(null, STDERR_FILENO);
                    if (null > STDERR_FILENO)
                        close(null);
                }
            }
            execv(argv[3], &argv[3]);
            fprintf(stderr, "X11-LAUNCH-EXEC %s: %s\n", argv[3],
                    strerror(errno));
            _exit(127);
        }
        int status = 0;
        while (waitpid(pid, &status, 0) < 0 && errno == EINTR)
            ;
        int sig = WIFSIGNALED(status) ? WTERMSIG(status) : 0;
        int code = WIFEXITED(status) ? WEXITSTATUS(status) : -1;
        printf("X11-CLIENT-EXIT name=%s pid=%d status=%d signaled=%d sig=%d\n",
               name, (int)pid, code, sig ? 1 : 0, sig);
        fflush(stdout);
        return sig ? 128 + sig : code;
    } else if (strcmp(mode, "xwayland") == 0) {
        char *args[] = {
            "/disk/bin/Xwayland", ":0", "-rootless", "-shm",
            "-xkbdir", "/disk/share/xkb",
            "-nolisten", "tcp", "-nolock", "-noreset",
            "-verbose", "3", "-fp",
            "built-ins,/disk/share/fonts/X11/misc", NULL
        };
        execv(args[0], args);
    } else if (strcmp(mode, "xwayland-gpu") == 0) {
        /* No -shm: Xwayland brings up glamor on the virtio render node and
         * exports GLX/DRI3 to X clients.  The native compositor imports its
         * wl_drm prime buffers. */
        char *args[] = {
            "/disk/bin/Xwayland", ":0", "-rootless",
            "-xkbdir", "/disk/share/xkb",
            "-nolisten", "tcp", "-nolock", "-noreset",
            "-verbose", "3", "-fp",
            "built-ins,/disk/share/fonts/X11/misc", NULL
        };
        execv(args[0], args);
    } else if (strcmp(mode, "wm") == 0) {
        char *args[] = { "/disk/bin/x11-wm", NULL };
        execv(args[0], args);
    } else if (strcmp(mode, "probe") == 0) {
        char *args[] = { "/disk/bin/x11-probe", NULL };
        execv(args[0], args);
    } else if (strcmp(mode, "xeyes") == 0) {
        char *args[] = { "/disk/bin/xeyes", "-geometry", "+250+180", NULL };
        execv(args[0], args);
    } else {
        fprintf(stderr, "X11-LAUNCH-FAIL unknown mode %s\n", mode);
        return 2;
    }
    fprintf(stderr, "X11-LAUNCH-FAIL exec %s: %s\n", mode, strerror(errno));
    return 127;
}
