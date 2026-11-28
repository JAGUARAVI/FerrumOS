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

    /* Dynamic Linux children (dash, xkbcomp) carry the usual
     * PT_INTERP=/lib64/ld-linux-x86-64.so.2.  The kernel rewrites that to
     * /disk/lib64; keep a root symlink as a belt-and-braces path for any
     * helper that opens it directly. */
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
        fprintf(stderr, "usage: %s setup|xwayland|wm|probe|xeyes\n", argv[0]);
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
    put("LANG", "C");
    put("LC_ALL", "C");
    /* Xwayland's software shm path must not try EGL/GBM; -shm already
     * disables glamor, and this belt-and-braces variable is the documented
     * Xwayland switch for the same decision. */
    put("XWAYLAND_NO_GLAMOR", "1");

    printf("X11-LAUNCH mode=%s\n", mode);
    fflush(stdout);

    if (strcmp(mode, "setup") == 0) {
        printf("X11-LAUNCH-SETUP ok\n");
        return 0;
    } else if (strcmp(mode, "xwayland") == 0) {
        char *args[] = {
            "/disk/bin/Xwayland", ":0", "-rootless", "-shm",
            "-nolisten", "tcp", "-nolock", "-noreset",
            "-verbose", "3", "-fp", "built-ins", NULL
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
