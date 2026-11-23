/* Tiny static Linux-ABI launcher for the GTK probes.
 *
 * The kernel command shell has no per-command environment (`linux /path`
 * passes argv only), so a GTK binary would start without WAYLAND_DISPLAY,
 * XDG_RUNTIME_DIR or FONTCONFIG_FILE.  This launcher sets a fixed,
 * reproducible environment and execve()s the real GTK binary.  It is a
 * test fixture, not part of the OS: the environment is exactly the set the
 * harness documents in tests/gtk/gtk_test.py.
 *
 * usage: gtk-launch PROGRAM wayland|x11|broadway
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
        fprintf(stderr, "GTK-LAUNCH-ENV-FAIL %s=%s: %s\n",
                k, v, strerror(errno));
        _exit(126);
    }
}

int main(int argc, char **argv)
{
    const char *backend;

    if (argc < 3) {
        fprintf(stderr, "usage: %s PROGRAM wayland|x11|broadway|trace [plain|debug|bindings|reloc|all] [hold] [display]\n", argv[0]);
        return 2;
    }
    backend = argv[2];

    /* GTK/GLib/fontconfig want writable per-user directories.  Create
     * them here so the shell does not need mkdir before every probe. */
    mkdir("/tmp/home", 0777);
    mkdir("/tmp/cache", 0777);
    mkdir("/tmp/config", 0777);
    mkdir("/tmp/share", 0777);
    mkdir("/tmp/xdg", 0700);
    chmod("/tmp/xdg", 0700);

    put("LD_LIBRARY_PATH", "/disk/lib:/disk/lib64:/disk/usr/lib/x86_64-linux-gnu");
    put("HOME", "/tmp/home");
    put("TMPDIR", "/tmp");
    put("XDG_RUNTIME_DIR", "/tmp/xdg");
    put("XDG_CACHE_HOME", "/tmp/cache");
    put("XDG_CONFIG_HOME", "/tmp/config");
    put("XDG_DATA_HOME", "/tmp/share");
    put("XDG_DATA_DIRS", "/disk/share:/usr/share");
    put("XDG_CONFIG_DIRS", "/disk/etc/xdg");
    put("FONTCONFIG_FILE", "/disk/etc/fonts/fonts.conf");
    put("FONTCONFIG_PATH", "/disk/etc/fonts");
    put("GCONV_PATH", "/disk/lib/gconv");
    put("XKB_CONFIG_ROOT", "/disk/share/X11/xkb");
    put("XKB_CONFIG_EXTRA_PATH", "/disk/share/X11/xkb");
    put("GSETTINGS_SCHEMA_DIR", "/disk/share/glib-2.0/schemas");
    put("GSETTINGS_BACKEND", "memory");
    /* The image has no locale-archive, so use the built-in C locale.
     * GTK text layout for ASCII labels does not require a UTF-8 locale. */
    put("LANG", "C");
    put("LC_ALL", "C");
    put("GTK_A11Y", "none");
    put("NO_AT_BRIDGE", "1");
    put("GIO_USE_VFS", "local");
    /* Make GLib's D-Bus calls fail immediately instead of trying an
     * autolaunch; the GTK probes do not need a session bus. */
    put("DBUS_SESSION_BUS_ADDRESS", "disabled:");
    put("GDK_GL", "disable");
    put("GSK_RENDERER", "cairo");
    put("LIBGL_ALWAYS_SOFTWARE", "1");
    put("GTK_THEME", "Adwaita");
    /* Workaround for the current FerrumOS brk/loader collision (0x600000):
     * force glibc malloc to use mmap for every allocation instead of growing
     * brk into ld.so.  Remove once sys_brk bounds or LD_BASE placement is
     * fixed in the kernel. */
    put("MALLOC_MMAP_THRESHOLD_", "0");
    put("MALLOC_TRIM_THRESHOLD_", "0");
    {
        const char *hold = argc > 4 ? argv[4] : "30";
        put("GTK_HOLD", hold);
    }

    if (strcmp(backend, "wayland") == 0) {
        put("GDK_BACKEND", "wayland");
        put("WAYLAND_DISPLAY", "/run/wayland-0");
        put("XDG_SESSION_TYPE", "wayland");
    } else if (strcmp(backend, "x11") == 0) {
        put("GDK_BACKEND", "x11");
        put("DISPLAY", ":0");
        put("XDG_SESSION_TYPE", "x11");
    } else if (strcmp(backend, "broadway") == 0) {
        put("GDK_BACKEND", "broadway");
        put("BROADWAY_DISPLAY", ":5");
        put("XDG_SESSION_TYPE", "broadway");
    } else if (strcmp(backend, "trace") == 0) {
        /* Loader-only diagnostic: print the resolved closure and exit. */
        put("LD_TRACE_LOADED_OBJECTS", "1");
    } else {
        fprintf(stderr, "GTK-LAUNCH-BACKEND-FAIL unknown backend %s\n", backend);
        return 2;
    }

    if (argc > 3 && strcmp(argv[3], "debug") == 0)
        put("LD_DEBUG", "libs");
    if (argc > 3 && strcmp(argv[3], "bindings") == 0)
        put("LD_DEBUG", "bindings");
    if (argc > 3 && strcmp(argv[3], "reloc") == 0) {
        put("LD_DEBUG", "files,reloc");
        put("LD_DEBUG_OUTPUT", "/disk/lddebug");
    }
    if (argc > 3 && strcmp(argv[3], "wayland") == 0)
        put("WAYLAND_DEBUG", "1");
    if (argc > 3 && strcmp(argv[3], "plain") == 0) {
        /* no extra debug */
    }
    if (argc > 3 && strcmp(argv[3], "all") == 0) {
        put("LD_DEBUG", "all");
        put("GDK_DEBUG", "all");
        put("G_MESSAGES_DEBUG", "all");
        put("WAYLAND_DEBUG", "1");
    }

    if (argc > 5 && argv[5][0])
        put("WAYLAND_DISPLAY", argv[5]);

    printf("GTK-LAUNCH backend=%s program=%s\n", backend, argv[1]);
    fflush(stdout);

    execv(argv[1], &argv[1]);
    fprintf(stderr, "GTK-LAUNCH-EXEC-FAIL %s: errno=%d %s\n",
            argv[1], errno, strerror(errno));
    fflush(stderr);
    return 127;
}
