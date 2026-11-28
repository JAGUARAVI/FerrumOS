/* Prepare the writable root for the GNOME compatibility prefix.  Direct
 * syscalls avoid coreutils paths that are not yet complete on the Linux ABI. */
#include <errno.h>
#include <fcntl.h>
#include <sys/stat.h>
#include <unistd.h>

static void mk(const char *path, mode_t mode) {
    if (mkdir(path, mode) != 0 && errno != EEXIST) {
        /* keep going; the caller reports readiness via the files below */
    }
}

static void link_to(const char *target, const char *path) {
    if (symlink(target, path) != 0 && errno != EEXIST) {
    }
}

int main(void) {
    mk("/var", 0755);
    mk("/var/lib", 0755);
    mk("/var/lib/xkb", 0755);
    mk("/usr", 0755);
    mk("/usr/share", 0755);
    mk("/usr/share/X11", 0755);
    mk("/usr/bin", 0755);
    mk("/tmp/.X11-unix", 01777);
    chmod("/tmp/.X11-unix", 01777);
    link_to("/disk/share/X11/xkb", "/usr/share/X11/xkb");
    link_to("/disk/bin/xkbcomp", "/usr/bin/xkbcomp");
    unlink("/tmp/.X99-lock");
    unlink("/tmp/.X11-unix/X99");
    unlink("/tmp/xmirror-ready");
    return 0;
}
