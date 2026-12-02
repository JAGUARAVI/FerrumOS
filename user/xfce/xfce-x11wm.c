/*
 * xfce-x11wm: the FerrumOS X11-side window-manager shim for Xfce.
 *
 * Xwayland's rootless mode only exports a top-level X window after it has
 * been manually redirected through the Composite extension.  The stock Xfce
 * window manager xfwm4 reparents client windows and, with its compositor
 * disabled, never redirects them itself; with its compositor enabled the
 * XComposite overlay path is not usable by this rootless Xwayland M1.
 *
 * Two modes keep the real Xfce clients working:
 *
 *   --redirect-only  paint the XComposite redirect only, then focus mapped
 *                    non-override-redirect windows.  xfwm4 is started by
 *                    xfce-session and remains the real window manager.
 *
 *   (default)        redirect, claim WM_S0 via _NET_SUPPORTING_WM_CHECK and
 *                    handle MapRequest/ConfigureRequest/CirculateRequest,
 *                    exactly the minimal XWM the X11 M1 gate proves.  This is
 *                    the fallback for a rootless Xwayland generation that
 *                    cannot export a reparenting WM's client windows, and is
 *                    reported honestly as the Ferrum X11 WM rather than Xfwm.
 *
 * It is a normal Linux-ABI Xlib client, not a reimplementation of X.
 */
#include <signal.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#include <X11/Xatom.h>
#include <X11/Xlib.h>
#include <X11/Xutil.h>
#include <X11/extensions/Xcomposite.h>

static int redirect_only;
static Display *dpy;

static void marker(const char *fmt, ...)
{
    va_list ap;
    va_start(ap, fmt);
    vfprintf(stdout, fmt, ap);
    va_end(ap);
    fputc('\n', stdout);
    fflush(stdout);
}

static int ignore_bad_window(Display *d, XErrorEvent *e)
{
    (void)d;
    if (e->error_code == BadWindow)
        return 0;
    fprintf(stderr, "X11-WM-XERROR code=%d request=%d resource=0x%lx\n",
            e->error_code, e->request_code, (unsigned long)e->resourceid);
    return 0;
}

static void focus_window(Window w)
{
    if (w == None)
        return;
    XSetInputFocus(dpy, w, RevertToParent, CurrentTime);
    XFlush(dpy);
    marker("X11-WM-FOCUS window=0x%lx", (unsigned long)w);
}

static void set_wm_check(void)
{
    Window root = DefaultRootWindow(dpy);
    Window check = XCreateSimpleWindow(dpy, root, -1000, -1000, 5, 5, 0, 0, 0);
    Atom check_atom = XInternAtom(dpy, "_NET_SUPPORTING_WM_CHECK", False);
    Atom name_atom = XInternAtom(dpy, "_NET_WM_NAME", False);
    Atom utf8 = XInternAtom(dpy, "UTF8_STRING", False);
    const char name[] = "Ferrum X11 WM";
    XChangeProperty(dpy, root, check_atom, XA_WINDOW, 32, PropModeReplace,
                    (unsigned char *)&check, 1);
    XChangeProperty(dpy, check, check_atom, XA_WINDOW, 32, PropModeReplace,
                    (unsigned char *)&check, 1);
    XChangeProperty(dpy, check, name_atom, utf8, 8, PropModeReplace,
                    (const unsigned char *)name, (int)strlen(name));
    XMapWindow(dpy, check);
    XSync(dpy, False);
}

static void handle_event(XEvent *e)
{
    switch (e->type) {
    case MapRequest:
        marker("X11-WM-MAP window=0x%lx", (unsigned long)e->xmaprequest.window);
        XMapWindow(dpy, e->xmaprequest.window);
        XSync(dpy, False);
        focus_window(e->xmaprequest.window);
        break;
    case MapNotify:
        if (!e->xmap.override_redirect) {
            marker("X11-WM-MAPPED window=0x%lx", (unsigned long)e->xmap.window);
            focus_window(e->xmap.window);
        }
        break;
    case ConfigureRequest: {
        XWindowChanges wc;
        wc.x = e->xconfigurerequest.x;
        wc.y = e->xconfigurerequest.y;
        wc.width = e->xconfigurerequest.width;
        wc.height = e->xconfigurerequest.height;
        wc.border_width = e->xconfigurerequest.border_width;
        wc.sibling = e->xconfigurerequest.above;
        wc.stack_mode = e->xconfigurerequest.detail;
        XConfigureWindow(dpy, e->xconfigurerequest.window,
                         e->xconfigurerequest.value_mask, &wc);
        break;
    }
    case CirculateRequest:
        if (e->xcirculaterequest.place == PlaceOnTop)
            XRaiseWindow(dpy, e->xcirculaterequest.window);
        else
            XLowerWindow(dpy, e->xcirculaterequest.window);
        break;
    case ClientMessage:
        break;
    default:
        break;
    }
}

int main(int argc, char **argv)
{
    int ev, er, maj = 0, min = 0;
    int i;
    Window root;
    long mask;

    for (i = 1; i < argc; i++) {
        if (strcmp(argv[i], "--redirect-only") == 0)
            redirect_only = 1;
        else {
            fprintf(stderr, "xfce-x11wm: unknown option %s\n", argv[i]);
            return 2;
        }
    }
    for (i = 0; i < 18000; i++) {
        dpy = XOpenDisplay(NULL);
        if (dpy != NULL)
            break;
        if (i == 0 || (i % 25) == 0) {
            marker("X11-WM-WAIT display=%s attempt=%d",
                   getenv("DISPLAY") ? getenv("DISPLAY") : "(default)", i);
        }
        usleep(200000);
    }
    if (dpy == NULL) {
        fprintf(stderr, "X11-WM-FAIL XOpenDisplay\n");
        return 1;
    }
    XSetErrorHandler(ignore_bad_window);

    if (!XCompositeQueryExtension(dpy, &ev, &er)) {
        fprintf(stderr, "X11-WM-FAIL no Composite extension\n");
        return 2;
    }
    XCompositeQueryVersion(dpy, &maj, &min);
    root = DefaultRootWindow(dpy);

    if (redirect_only) {
        mask = SubstructureNotifyMask;
    } else {
        mask = SubstructureRedirectMask | SubstructureNotifyMask;
    }
    XSelectInput(dpy, root, mask);
    XCompositeRedirectSubwindows(dpy, root, CompositeRedirectManual);
    XSync(dpy, False);
    if (redirect_only) {
        marker("X11-REDIRECT-READY display=%s root=0x%lx composite=%d.%d",
               DisplayString(dpy), (unsigned long)root, maj, min);
    } else {
        set_wm_check();
        marker("X11-WM-READY display=%s root=0x%lx composite=%d.%d",
               DisplayString(dpy), (unsigned long)root, maj, min);
    }
    fflush(stdout);

    for (;;) {
        XEvent e;
        XNextEvent(dpy, &e);
        handle_event(&e);
    }
}
