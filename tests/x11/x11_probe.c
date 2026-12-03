/*
 * FerrumOS X11 M1 probe: a real Xlib client, not a protocol fixture.
 *
 * Creates a 320x240 top-level window, paints four solid quadrants and a black
 * centre, prints a serial marker, and turns the top-left quadrant yellow on
 * the first key press.  The QMP pixel gate uses the quadrant colours and the
 * key-driven colour change, so both the X11 drawing path and the
 * Xwayland -> wl_seat -> X11 input path are observed.
 *
 * Built with the host gcc against libX11 and run through the FerrumOS Linux
 * ABI.  Not part of the OS image.
 */
#include <X11/Xlib.h>
#include <X11/Xutil.h>
#include <X11/keysym.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/select.h>
#include <unistd.h>

static Display *dpy;
static Window win;
static GC gc;
static int width = 320, height = 240;
static int saw_expose;
static int saw_key;

static void paint(void)
{
    XSetForeground(dpy, gc, 0x000000);
    XFillRectangle(dpy, win, gc, 0, 0, width, height);
    XSetForeground(dpy, gc, 0xff0000);
    XFillRectangle(dpy, win, gc, 2, 2, width / 2 - 2, height / 2 - 2);
    XSetForeground(dpy, gc, 0x00ff00);
    XFillRectangle(dpy, win, gc, width / 2, 2, width / 2 - 2, height / 2 - 2);
    XSetForeground(dpy, gc, 0x0000ff);
    XFillRectangle(dpy, win, gc, 2, height / 2, width / 2 - 2, height / 2 - 2);
    XSetForeground(dpy, gc, 0xffffff);
    XFillRectangle(dpy, win, gc, width / 2, height / 2,
                   width / 2 - 2, height / 2 - 2);
    XSetForeground(dpy, gc, 0x000000);
    XFillRectangle(dpy, win, gc, width / 2 - 20, height / 2 - 20, 40, 40);
    XFlush(dpy);
}

static void key_pressed(XKeyEvent *ev)
{
    char buf[32];
    KeySym ks = NoSymbol;
    int n = XLookupString(ev, buf, sizeof(buf) - 1, &ks, NULL);
    buf[n > 0 ? n : 0] = 0;
    printf("X11-PROBE-KEY keysym=0x%lx text=%s\n", (unsigned long)ks, buf);
    fflush(stdout);
    if (!saw_key) {
        saw_key = 1;
        XSetForeground(dpy, gc, 0xffff00);
        XFillRectangle(dpy, win, gc, 2, 2, width / 2 - 2, height / 2 - 2);
        XSync(dpy, False);
        printf("X11-PROBE-KEY-PAINT colour=ffff00\n");
        fflush(stdout);
    }
    if (ks == XK_q || ks == XK_Escape) {
        printf("X11-PROBE-EXIT key=0x%lx\n", (unsigned long)ks);
        fflush(stdout);
        XDestroyWindow(dpy, win);
        XCloseDisplay(dpy);
        exit(0);
    }
    if (ks == XK_b) {
        /* XTEST deliverable: a second client can inject this key with
         * XTestFakeKeyEvent and observe a deterministic repaint. */
        XSetForeground(dpy, gc, 0xff00ff);
        XFillRectangle(dpy, win, gc, 2, height / 2, width / 2 - 2,
                       height / 2 - 2);
        XSync(dpy, False);
        printf("X11-PROBE-XTEST-PAINT colour=ff00ff\n");
        fflush(stdout);
    }
}

int main(void)
{
    XEvent ev;

    dpy = XOpenDisplay(NULL);
    if (!dpy) {
        fprintf(stderr, "X11-PROBE-FAIL XOpenDisplay(NULL)\n");
        return 1;
    }
    printf("X11-PROBE-DISPLAY vendor=%s protocol=%d.%d\n",
           ServerVendor(dpy), ProtocolVersion(dpy), VendorRelease(dpy));
    fflush(stdout);

    win = XCreateSimpleWindow(dpy, DefaultRootWindow(dpy), 120, 100,
                              width, height, 0, 0x000000, 0x000000);
    XStoreName(dpy, win, "ferrum-x11-probe");
    XSelectInput(dpy, win,
                 ExposureMask | KeyPressMask | ButtonPressMask |
                 StructureNotifyMask);
    gc = XCreateGC(dpy, win, 0, NULL);
    XMapWindow(dpy, win);
    XFlush(dpy);

    printf("X11-PROBE-READY window=0x%lx geometry=%dx%d+120+100\n",
           (unsigned long)win, width, height);
    fflush(stdout);

    int fd = ConnectionNumber(dpy);
    int repaints = 0;
    for (;;) {
        while (XPending(dpy)) {
            XNextEvent(dpy, &ev);
            switch (ev.type) {
            case Expose:
                if (!saw_expose) {
                    Window focus = 0;
                    int revert = 0;
                    saw_expose = 1;
                    /* The window is viewable now, so this client-side
                     * focus request is valid even before the WM's own
                     * SetInputFocus lands.  XGetInputFocus is the proof. */
                    XSetInputFocus(dpy, win, RevertToParent, CurrentTime);
                    XSync(dpy, False);
                    XGetInputFocus(dpy, &focus, &revert);
                    printf("X11-PROBE-FOCUS window=0x%lx focus=0x%lx\n",
                           (unsigned long)win, (unsigned long)focus);
                    fflush(stdout);
                    printf("X11-PROBE-EXPOSE window=0x%lx\n",
                           (unsigned long)ev.xexpose.window);
                    fflush(stdout);
                    /* Xwayland creates its wl_surface and the first shm
                     * buffer from the MapNotify/redirect path.  Give that
                     * path time to settle before the first paint so the
                     * damage is copied into a buffer the compositor will
                     * actually see. */
                    usleep(800000);
                }
                paint();
                printf("X11-PROBE-PAINT window=0x%lx\n",
                       (unsigned long)ev.xexpose.window);
                fflush(stdout);
                break;
            case KeyPress:
                key_pressed(&ev.xkey);
                break;
            case ConfigureNotify:
                if (ev.xconfigure.width != width ||
                    ev.xconfigure.height != height) {
                    width = ev.xconfigure.width;
                    height = ev.xconfigure.height;
                    paint();
                    XSync(dpy, False);
                    printf("X11-PROBE-CONFIGURE w=%d h=%d\n", width, height);
                    fflush(stdout);
                }
                break;
            case ButtonPress:
                printf("X11-PROBE-BUTTON button=%u x=%d y=%d\n",
                       ev.xbutton.button, ev.xbutton.x, ev.xbutton.y);
                fflush(stdout);
                break;
            case DestroyNotify:
                printf("X11-PROBE-DESTROY\n");
                fflush(stdout);
                XCloseDisplay(dpy);
                return 0;
            default:
                break;
            }
        }
        if (repaints < 10) {
            fd_set rf;
            struct timeval tv;
            FD_ZERO(&rf);
            FD_SET(fd, &rf);
            tv.tv_sec = 0;
            tv.tv_usec = 500000;
            if (select(fd + 1, &rf, NULL, NULL, &tv) == 0) {
                paint();
                XSync(dpy, False);
                repaints++;
                printf("X11-PROBE-REPAINT n=%d\n", repaints);
                if (repaints == 10) {
                    printf("X11-PROBE-REPAINT-DONE\n");
                }
                fflush(stdout);
            }
        } else {
            XNextEvent(dpy, &ev);
            switch (ev.type) {
            case Expose:
                paint();
                break;
            case KeyPress:
                key_pressed(&ev.xkey);
                break;
            case ConfigureNotify:
                if (ev.xconfigure.width != width ||
                    ev.xconfigure.height != height) {
                    width = ev.xconfigure.width;
                    height = ev.xconfigure.height;
                    paint();
                    XSync(dpy, False);
                    printf("X11-PROBE-CONFIGURE w=%d h=%d\n", width, height);
                    fflush(stdout);
                }
                break;
            case ButtonPress:
                printf("X11-PROBE-BUTTON button=%u x=%d y=%d\n",
                       ev.xbutton.button, ev.xbutton.x, ev.xbutton.y);
                fflush(stdout);
                break;
            case DestroyNotify:
                printf("X11-PROBE-DESTROY\n");
                fflush(stdout);
                XCloseDisplay(dpy);
                return 0;
            default:
                break;
            }
        }
    }
}
