/*
 * xopen: a minimal real X11 client for the FerrumOS Xwayland gate.
 *
 * It opens the display named by DISPLAY (default :9), creates a 640x400
 * window with a distinctive red background at the origin, maps it, and
 * keeps it alive for ten seconds.  The QMP scanout must show the red
 * rectangle inside the native compositor, which proves Xwayland -> wl_shm
 * presentation independently of Mutter/GNOME.
 *
 * Build: gcc -O2 tests/desktop/xopen.c -o build/diskbin/xopen -lX11
 */
#include <X11/Xlib.h>
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>

int main(void) {
    Display *d = XOpenDisplay(NULL);
    if (!d) {
        printf("XOPEN-FAIL display=%s\n", getenv("DISPLAY") ? getenv("DISPLAY") : "(null)");
        return 1;
    }
    int screen = DefaultScreen(d);
    unsigned long red = 0xff2020;
    Window w = XCreateSimpleWindow(d, RootWindow(d, screen), 0, 0, 640, 400,
                                   0, BlackPixel(d, screen), red);
    XStoreName(d, w, "xopen-red");
    XMapWindow(d, w);
    XSync(d, False);
    printf("XOPEN-OK display=%s screen=%dx%d window=%lux%lu\n",
           getenv("DISPLAY") ? getenv("DISPLAY") : "(null)",
           DisplayWidth(d, screen), DisplayHeight(d, screen),
           (unsigned long)640, (unsigned long)400);
    fflush(stdout);
    sleep(10);
    XDestroyWindow(d, w);
    XCloseDisplay(d);
    return 0;
}
