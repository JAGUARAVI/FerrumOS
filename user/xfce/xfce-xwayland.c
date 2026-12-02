/*
 * xfce-xwayland: start the real Xwayland 24.1.6 rootless X server for the
 * FerrumOS Xfce session.
 *
 * The pinned Xwayland is patched once by compat/x11/stage.py to run its
 * compile-time helper paths from the writable /tmp.  This launcher creates
 * those paths, copies the packaged xkbcomp/dash helpers, exports the
 * Xkb/Xwayland environment, and execs the real binary.  It is a Linux-ABI
 * program so the display manager's de-launch shim can start it.
 */
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

static void put(const char *k, const char *v)
{
    if (setenv(k, v, 1) != 0) {
        fprintf(stderr, "XFCE-XWAYLAND-ENV-FAIL %s=%s: %s\n", k, v,
                strerror(errno));
        _exit(126);
    }
}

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
    int out;
    if (in < 0) {
        fprintf(stderr, "XFCE-XWAYLAND-COPY open %s: %s\n", src, strerror(errno));
        return -1;
    }
    out = open(dst, O_WRONLY | O_CREAT | O_TRUNC, 0755);
    if (out < 0) {
        fprintf(stderr, "XFCE-XWAYLAND-COPY create %s: %s\n", dst, strerror(errno));
        close(in);
        return -1;
    }
    while ((n = read(in, buf, sizeof(buf))) > 0) {
        off = 0;
        while (off < n) {
            ssize_t w = write(out, buf + off, (size_t)(n - off));
            if (w <= 0) {
                fprintf(stderr, "XFCE-XWAYLAND-COPY write %s: %s\n", dst,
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
    mkdir("/tmp/bin", 0755);
    mkdir("/tmp/xkbc", 0777);

    /* Xwayland 24.1.6 runs xkbcomp through /tmp/sh; the pinned stage patch
     * maps its compile-time /usr/bin/xkbcomp and /bin/sh there. */
    unlink("/tmp/bin/xkbcomp");
    unlink("/tmp/sh");
    if (copy_file("/disk/bin/xkbcomp", "/tmp/bin/xkbcomp") != 0 ||
        copy_file("/disk/bin/dash", "/tmp/sh") != 0)
        fprintf(stderr, "XFCE-XWAYLAND-COPY helper failed\n");

    mkdir("/lib64", 0755);
    unlink("/lib64/ld-linux-x86-64.so.2");
    if (symlink("/disk/lib64/ld-linux-x86-64.so.2",
                "/lib64/ld-linux-x86-64.so.2") != 0)
        fprintf(stderr, "XFCE-XWAYLAND-SYMLINK lib64: %s\n", strerror(errno));
    printf("XFCE-XWAYLAND-XKB bin=/tmp/bin/xkbcomp data=/disk/share/xkb "
           "out=/tmp/xkbc sh=/tmp/sh\n");
    fflush(stdout);
}

int main(void)
{
    char *argv[] = {
        "/disk/bin/Xwayland", ":0", "-rootless", "-shm",
        "-nolisten", "tcp", "-nolock", "-noreset",
        "-verbose", "3", "-fp", "built-ins", NULL
    };

    setup_dirs();
    put("LD_LIBRARY_PATH", "/disk/lib:/disk/lib64");
    put_if_unset("HOME", "/tmp/home");
    put_if_unset("TMPDIR", "/tmp");
    put_if_unset("XDG_RUNTIME_DIR", "/run");
    put_if_unset("WAYLAND_DISPLAY", "/run/wayland-0");
    put("DISPLAY", ":0");
    put_if_unset("PATH", "/disk/bin:/bin");
    put("XKB_CONFIG_ROOT", "/disk/share/xkb");
    put("XKB_CONFIG_EXTRA_PATH", "/disk/share/xkb");
    put("LANG", "C");
    put("LC_ALL", "C");
    put("XWAYLAND_NO_GLAMOR", "1");
    printf("XFCE-XWAYLAND-EXEC display=:0 wayland=%s\n",
           getenv("WAYLAND_DISPLAY") ? getenv("WAYLAND_DISPLAY") : "?");
    fflush(stdout);
    execv(argv[0], argv);
    fprintf(stderr, "XFCE-XWAYLAND-FAIL exec %s: %s\n", argv[0], strerror(errno));
    return 127;
}
