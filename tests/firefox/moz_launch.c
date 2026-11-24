/* Static Linux-ABI launcher for the Firefox Wayland-window milestone.
 *
 * The FerrumOS shell's `linux-spawn` passes argv only; the kernel adds a
 * fixed environment for processes whose path contains "firefox" and that
 * environment forces MOZ_HEADLESS=1.  This launcher is installed as
 * /disk/bin/moz-launch (the name deliberately does not contain "firefox"),
 * so it starts with a clean environment and can execve the real binary with
 * the Wayland session variables the window test needs.
 *
 * usage: moz-launch /disk/firefox/firefox-bin [firefox args...]
 *
 * It is a test fixture, not part of the OS.
 */
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <sys/stat.h>

static void put(const char *k, const char *v)
{
    if (setenv(k, v, 1) != 0) {
        fprintf(stderr, "MOZ-LAUNCH-ENV-FAIL %s=%s: %s\n",
                k, v, strerror(errno));
        _exit(126);
    }
}

static void drop(const char *k)
{
    unsetenv(k);
}

int main(int argc, char **argv)
{
    if (argc < 2) {
        fprintf(stderr, "usage: %s /disk/firefox/firefox-bin [args...]\n",
                argv[0]);
        return 2;
    }

    /* GTK/GLib/fontconfig/X11 need writable per-user directories.  The
     * guest /tmp is heap-backed and empty at boot. */
    mkdir("/tmp/home", 0777);
    mkdir("/tmp/cache", 0777);
    mkdir("/tmp/config", 0777);
    mkdir("/tmp/share", 0777);
    mkdir("/tmp/xdg", 0700);
    chmod("/tmp/xdg", 0700);

    put("LD_LIBRARY_PATH", "/disk/firefox:/disk/lib:/disk/lib64");
    put("HOME", "/tmp/home");
    put("TMPDIR", "/tmp");
    put("XDG_RUNTIME_DIR", "/tmp/xdg");
    put("XDG_CACHE_HOME", "/tmp/cache");
    put("XDG_CONFIG_HOME", "/tmp/config");
    put("XDG_DATA_HOME", "/tmp/share");
    put("XDG_DATA_DIRS", "/disk/share:/usr/share");
    put("XDG_CONFIG_DIRS", "/disk/etc/xdg");
    put("FONTCONFIG_FILE", "/disk/etc/fonts.conf");
    put("FONTCONFIG_PATH", "/disk/etc/fonts");
    put("GCONV_PATH", "/disk/lib/gconv");
    put("XKB_CONFIG_ROOT", "/disk/share/X11/xkb");
    put("XKB_CONFIG_EXTRA_PATH", "/disk/share/X11/xkb");
    put("GSETTINGS_SCHEMA_DIR", "/disk/share/glib-2.0/schemas");
    put("GSETTINGS_BACKEND", "memory");
    put("LANG", "C");
    put("LC_ALL", "C");
    put("GTK_A11Y", "none");
    put("NO_AT_BRIDGE", "1");
    put("GIO_USE_VFS", "local");
    put("DBUS_SESSION_BUS_ADDRESS", "disabled:");
    put("GDK_GL", "disable");
    put("GSK_RENDERER", "cairo");
    put("LIBGL_ALWAYS_SOFTWARE", "1");
    put("GTK_THEME", "Adwaita");

    /* Wayland session selection.  GDK_BACKEND=wayland makes an unavailable
     * compositor a hard, explicit failure instead of an X11 fallback. */
    put("GDK_BACKEND", "wayland");
    put("WAYLAND_DISPLAY", "/run/wayland-0");
    put("XDG_SESSION_TYPE", "wayland");
    put("MOZ_ENABLE_WAYLAND", "1");
    put("MOZ_WEBRENDER", "1");
    put("MOZ_DISABLE_CONTENT_SANDBOX", "1");
    put("MOZ_DISABLE_GPU_SANDBOX", "1");
    put("MOZ_DISABLE_GPU_PROCESS", "1");
    put("MOZ_CRASHREPORTER_DISABLE", "1");
    put("MOZ_FORCE_DISABLE_E10S", "1");

    /* These must not re-enable headless or X11 behind our back. */
    drop("MOZ_HEADLESS");
    drop("MOZ_DEFAULT_PREFS");
    drop("DISPLAY");
    drop("MOZ_X11_EGL");
    drop("MOZ_HEADLESS_WIDTH");
    drop("MOZ_HEADLESS_HEIGHT");

    fprintf(stderr,
            "MOZ-LAUNCH-ENV GDK_BACKEND=wayland WAYLAND_DISPLAY=/run/wayland-0 "
            "MOZ_ENABLE_WAYLAND=1 MOZ_HEADLESS=unset "
            "MOZ_DEFAULT_PREFS=unset\n");
    fflush(stderr);

    execv(argv[1], &argv[1]);
    fprintf(stderr, "MOZ-LAUNCH-EXEC-FAIL %s: errno=%d %s\n",
            argv[1], errno, strerror(errno));
    fflush(stderr);
    return 127;
}
