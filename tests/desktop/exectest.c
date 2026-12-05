/* exectest: execv from a static glibc Linux-ABI binary.
 *
 * The QuickShell panel is launched indirectly: `qs-session` is a static
 * glibc shim that builds the environment and execs the packaged binary.
 * That path fails in a way nothing else in the lane covers if execv from a
 * static image is broken (the caller's stack/argv layout, the auxv the new
 * image receives, or the low-window mapping), and the failure looks like a
 * silent shell exit rather than an error.
 *
 * This probe does exactly what the shim does: build an argv, execv the
 * packaged QuickShell, and let its `--version` output stand as the proof.
 * It never returns on success.
 */
#include <errno.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

int main(int argc, char **argv)
{
    (void)argc;
    static char *const target_argv[] = {
        (char *)"/disk/bin/quickshell", (char *)"--version", NULL,
    };
    static char *const env[] = {
        "PATH=/bin:/disk/bin",
        "HOME=/root",
        "XDG_RUNTIME_DIR=/run/user/0",
        "WAYLAND_DISPLAY=wayland-0",
        "QT_QPA_PLATFORM=wayland",
        NULL,
    };
    printf("exectest: execv %s (argv0=%s)\n", target_argv[0], argv[0]);
    fflush(stdout);
    execve(target_argv[0], target_argv, env);
    /* Only reached if execve failed; name errno so the gate can report it. */
    printf("exectest: execv failed: %s (%d)\n", strerror(errno), errno);
    fflush(stdout);
    return 1;
}
