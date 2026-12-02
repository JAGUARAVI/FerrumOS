/* sway-session: FerrumOS Sway session helper (Linux ABI).
 *
 * Real Sway sessions start a wallpaper client alongside the session shell.
 * Sway's `exec` runs `/bin/sh -c`, and /bin/sh on FerrumOS is the native
 * shell, so a Linux-ABI Sway cannot use `exec` to start a Linux-ABI
 * wallpaper client.  This static helper starts swaybg directly, then
 * replaces itself with the GTK session client.  Both children keep the
 * session launcher's environment (WAYLAND_DISPLAY, XDG_RUNTIME_DIR).
 */
#include <errno.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>
#include <sys/types.h>

#define SWAYBG "/disk/bin/swaybg"
#define WALLPAPER \
    "/disk/share/backgrounds/sway/Sway_Wallpaper_Blue_1366x768.png"
#define CLIENT "/disk/bin/de-session-client"

int main(void)
{
    pid_t pid = fork();
    if (pid == 0) {
        execl(SWAYBG, "swaybg", "-i", WALLPAPER, "-m", "fill", (char *)0);
        fprintf(stderr, "sway-session: exec %s: %s\n", SWAYBG,
                strerror(errno));
        _exit(127);
    }
    if (pid < 0) {
        /* Keep the session usable without a wallpaper rather than aborting. */
        fprintf(stderr, "sway-session: fork: %s\n", strerror(errno));
    }
    /* The session client is the process the launcher reaps and the DM
     * logs out; replace this helper so its exit status is the client's. */
    dup2(STDOUT_FILENO, STDERR_FILENO);
    char *args[] = { (char *)CLIENT, NULL };
    execv(CLIENT, args);
    fprintf(stderr, "sway-session: exec %s: %s\n", CLIENT, strerror(errno));
    return 127;
}
