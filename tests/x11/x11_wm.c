/*
 * FerrumOS X11 M1 window manager: the minimal X11-side manager rootless
 * Xwayland expects.
 *
 * Xwayland's rootless mode does not create xdg_toplevels itself.  Its
 * xwl_realize_window path only gives a top-level window a Wayland surface
 * after the window is manually redirected through the Composite extension,
 * which a window manager normally does with XCompositeRedirectSubwindows().
 * This process performs exactly that redirect and handles the three core
 * window-manager requests (MapRequest, ConfigureRequest, CirculateRequest).
 * Placement, focus and stacking of the resulting Wayland surfaces are the
 * compositor's job.
 *
 * It is a real X11 client built against libX11/libXcomposite, run through the
 * FerrumOS Linux ABI.  Not part of the OS image.
 */
#include <X11/Xlib.h>
#include <X11/Xutil.h>
#include <X11/extensions/Xcomposite.h>
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static int ignore_bad_window(Display *d, XErrorEvent *e)
{
    (void)d;
    /* A client can disappear between a MapRequest and our XMapWindow. */
    if (e->error_code == BadWindow)
        return 0;
    fprintf(stderr, "X11-WM-XERROR code=%d request=%d resource=0x%lx\n",
            e->error_code, e->request_code, (unsigned long)e->resourceid);
    return 0;
}

int main(int argc, char **argv)
{
    Display *dpy = NULL;
    int attempt;
    int ev, er, maj, min;

    /* Xwayland's GLX provider + XKB initialisation is CPU-bound under TCG
     * and can exceed ten minutes on a loaded host.  Keep retrying for an
     * hour rather than exiting before the X server listens. */
    for (attempt = 0; attempt < 18000; attempt++) {
        dpy = XOpenDisplay(argc > 1 ? argv[1] : NULL);
        if (dpy)
            break;
        if (attempt == 0 || attempt % 25 == 0) {
            printf("X11-WM-WAIT display=%s attempt=%d\n",
                   argc > 1 ? argv[1] : "(default)", attempt);
            fflush(stdout);
        }
        usleep(200000);
    }
    if (!dpy) {
        fprintf(stderr, "X11-WM-FAIL XOpenDisplay\n");
        return 1;
    }
    XSetErrorHandler(ignore_bad_window);

    if (!XCompositeQueryExtension(dpy, &ev, &er)) {
        fprintf(stderr, "X11-WM-FAIL no Composite extension\n");
        return 2;
    }
    if (!XCompositeQueryVersion(dpy, &maj, &min)) {
        fprintf(stderr, "X11-WM-FAIL CompositeQueryVersion\n");
        return 3;
    }
    Window root = DefaultRootWindow(dpy);
    XSelectInput(dpy, root, SubstructureRedirectMask | SubstructureNotifyMask);
    XCompositeRedirectSubwindows(dpy, root, CompositeRedirectManual);
    XSync(dpy, False);
    printf("X11-WM-READY display=%s root=0x%lx composite=%d.%d\n",
           DisplayString(dpy), (unsigned long)root, maj, min);
    fflush(stdout);

    for (;;) {
        XEvent e;
        XNextEvent(dpy, &e);
        switch (e.type) {
        case MapRequest:
            printf("X11-WM-MAP window=0x%lx\n",
                   (unsigned long)e.xmaprequest.window);
            fflush(stdout);
            XMapWindow(dpy, e.xmaprequest.window);
            /* MapWindow is a request; wait for the server to make the
             * window viewable before SetInputFocus, otherwise the focus
             * request is a BadMatch and is discarded. */
            XSync(dpy, False);
            XSetInputFocus(dpy, e.xmaprequest.window, RevertToParent,
                           CurrentTime);
            XFlush(dpy);
            printf("X11-WM-FOCUS window=0x%lx\n",
                   (unsigned long)e.xmaprequest.window);
            fflush(stdout);
            break;
        case MapNotify:
            /* A real WM owns the X input focus.  Xwayland's wl_keyboard
             * enter only tracks the surface; it does not call
             * SetInputFocus, so without this the key events go to the
             * root window and no X client sees them. */
            XSetInputFocus(dpy, e.xmap.window, RevertToParent,
                           CurrentTime);
            XFlush(dpy);
            printf("X11-WM-FOCUS window=0x%lx\n",
                   (unsigned long)e.xmap.window);
            fflush(stdout);
            break;
        case ConfigureRequest: {
            XWindowChanges wc;
            wc.x = e.xconfigurerequest.x;
            wc.y = e.xconfigurerequest.y;
            wc.width = e.xconfigurerequest.width;
            wc.height = e.xconfigurerequest.height;
            wc.border_width = e.xconfigurerequest.border_width;
            wc.sibling = e.xconfigurerequest.above;
            wc.stack_mode = e.xconfigurerequest.detail;
            XConfigureWindow(dpy, e.xconfigurerequest.window,
                             e.xconfigurerequest.value_mask, &wc);
            break;
        }
        case CirculateRequest:
            if (e.xcirculaterequest.place == PlaceOnTop)
                XRaiseWindow(dpy, e.xcirculaterequest.window);
            else
                XLowerWindow(dpy, e.xcirculaterequest.window);
            break;
        case ClientMessage:
            break;
        default:
            break;
        }
    }
}
