/* qs-session: static Linux-ABI launcher for a packaged QuickShell config.
 *
 * The FerrumOS kernel monitor and the session launcher start a Linux-ABI ELF
 * but do not run a shell script or accept an environment vector from a
 * .desktop file.  QuickShell needs a Wayland platform plugin, the software
 * QtQuick backend (the native compositor has no GL/dmabuf import), and its
 * QML importer root under /disk/lib/qt6/qml.  This launcher sets exactly
 * those variables and executes the real binary, so no packaged file needs an
 * RPATH or a host-absolute Qt prefix.
 *
 * The environment is a static array passed to execve(2) rather than
 * setenv(3): glibc's setenv moves `environ` to the heap, and this kernel's
 * execve reader faults on that heap vector (observed as EFAULT/errno 14).
 * A literal vector is deterministic and shows exactly what the shell gets.
 *
 * usage: qs-session CONFIG_DIR
 *        qs-session --run PROGRAM [ARG]   (probe mode, same environment)
 */
#include <errno.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

extern char **environ;

static char *const ENV[] = {
    "PATH=/disk/bin:/bin",
    "HOME=/tmp/home",
    "USER=root",
    "LOGNAME=root",
    "LANG=C.UTF-8",
    "LC_ALL=C.UTF-8",
    "LD_LIBRARY_PATH=/disk/lib:/disk/lib64:/lib:/lib64",
    "QT_QPA_PLATFORM=wayland",
    "WAYLAND_DISPLAY=/run/wayland-0",
    /* The compositor has no EGL/GL and no linux-dmabuf import; QtQuick's
     * software scenegraph renders into wl_shm buffers. */
    "QT_QUICK_BACKEND=software",
    "QSG_RHI_BACKEND=software",
    "QML_DISABLE_DISK_CACHE=1",
    "QS_PROBE_ENV=1",
    /* Armed diagnostics: the kernel prints the syscall number a blocked
     * Linux task is inside, which is what turns "QQmlEngine hangs" into a
     * named call.  Harmless (bounded, gated) when nothing blocks. */
    "FERRUM_LINUX_IPC_DIAG=1",
    "QML_IMPORT_PATH=/disk/lib/qt6/qml",
    "QML2_IMPORT_PATH=/disk/lib/qt6/qml",
    "QT_PLUGIN_PATH=/disk/lib/qt6/plugins",
    "QT_QPA_PLATFORM_PLUGIN_PATH=/disk/lib/qt6/plugins/platforms",
    /* The DM/root session has no writable /run/user/0 on a bare console
     * boot.  /tmp is the writable memfs, so a private 0700 runtime dir lives
     * there; QuickShell's own base directory is pre-created. */
    "XDG_RUNTIME_DIR=/tmp/qs-run",
    "XDG_CONFIG_HOME=/tmp/config",
    "XDG_STATE_HOME=/tmp/state",
    "XDG_CACHE_HOME=/tmp/cache",
    "XDG_DATA_HOME=/tmp/share",
    "XDG_DATA_DIRS=/disk/share:/usr/share",
    "XDG_CONFIG_DIRS=/disk/etc/xdg",
    "FONTCONFIG_FILE=/disk/etc/fonts/fonts.conf",
    "FONTCONFIG_PATH=/disk/etc/fonts",
    "XKB_CONFIG_ROOT=/disk/share/xkb",
    /* QuickShell parses QT_LOGGING_RULES itself (QS_LOGGING_RULES is not a
     * Qt variable).  Keep the set narrow: a serial console at 115200 baud is
     * ~11 KiB/s, and category-everything turns the 988-file end-4 scan into
     * minutes of console drain that is indistinguishable from a hang.  The
     * panel's own FERRUM-QS markers are qml console.log and always show. */
    "QT_LOGGING_RULES=qt.qpa.wayland=true;qt.scenegraph.general=true;quickshell.wayland=true",
    NULL,
};

int main(int argc, char **argv)
{
    if (argc < 2) {
        fprintf(stderr, "qs-session: usage: qs-session CONFIG_DIR\n");
        return 2;
    }
    mkdir("/tmp/qs-run", 0700);
    mkdir("/tmp/qs-run/quickshell", 0700);

    /* The first argument may name another packaged Linux-ABI program (the
     * probes run through this same environment); a single argument is the
     * QuickShell config directory. */
    char *args[4] = {NULL, NULL, NULL, NULL};
    if (argc >= 3 && strcmp(argv[1], "--run") == 0) {
        /* Probe mode: qs-session --run PROGRAM [ARG] */
        args[0] = argv[2];
        if (argc >= 4) args[1] = argv[3];
    } else {
        args[0] = "/disk/bin/quickshell";
        args[1] = "-p";
        args[2] = argv[1];
    }
    execve(args[0], args, ENV);
    fprintf(stderr, "qs-session: execve %s failed errno=%d (%s)\n",
            args[0], errno, strerror(errno));
    return 127;
}
