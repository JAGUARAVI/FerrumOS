/* qs-session: static Linux-ABI launcher for a packaged QuickShell config.
 *
 * The FerrumOS kernel monitor and the session launcher can start a Linux-ABI
 * ELF but do not run a shell script or accept an environment vector from a
 * .desktop file.  QuickShell needs a Wayland platform plugin, the software
 * QtQuick backend (the native compositor has no GL/dmabuf import), and its
 * QML importer root under /disk/lib/qt6/qml.  This launcher sets exactly
 * those variables and execs the real binary, so there is no RPATH and no
 * host-absolute Qt prefix in any packaged file.
 *
 * usage: qs-session CONFIG_DIR
 */
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>

int main(int argc, char **argv)
{
    if (argc < 2) {
        fprintf(stderr, "qs-session: usage: qs-session CONFIG_DIR\n");
        return 2;
    }
    setenv("QT_QPA_PLATFORM", "wayland", 0);
    /* The native compositor's socket is an absolute path; Qt's Wayland QPA
     * accepts an absolute WAYLAND_DISPLAY.  An explicit value wins. */
    setenv("WAYLAND_DISPLAY", "/run/wayland-0", 0);
    /* The compositor has no EGL/GL and no linux-dmabuf import; QtQuick's
     * software scenegraph renders into wl_shm buffers. */
    setenv("QT_QUICK_BACKEND", "software", 0);
    setenv("QML_IMPORT_PATH", "/disk/lib/qt6/qml", 0);
    setenv("QML2_IMPORT_PATH", "/disk/lib/qt6/qml", 0);
    setenv("QT_PLUGIN_PATH", "/disk/lib/qt6/plugins", 0);
    setenv("QT_QPA_PLATFORM_PLUGIN_PATH", "/disk/lib/qt6/plugins/platforms", 0);
    setenv("XDG_RUNTIME_DIR", "/run/user/0", 0);
    setenv("XDG_CONFIG_HOME", "/tmp/config", 0);
    setenv("XDG_STATE_HOME", "/tmp/state", 0);
    setenv("XDG_CACHE_HOME", "/tmp/cache", 0);
    setenv("XDG_DATA_HOME", "/tmp/share", 0);
    setenv("HOME", "/tmp/home", 0);
    char *args[] = {"/disk/bin/quickshell", "-p", argv[1], NULL};
    execv(args[0], args);
    fprintf(stderr, "qs-session: execv %s failed\n", args[0]);
    return 127;
}
