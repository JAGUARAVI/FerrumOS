/*
 * xfce-x11wm: the FerrumOS X11-side window-manager shim for Xfce.
 *
 * Xwayland's rootless mode only exports a top-level X window after it has
 * been manually redirected through the Composite extension.  The stock Xfce
 * window manager xfwm4 reparents client windows; on this rootless Xwayland
 * M1 its Composite/overlay path does not present.  This shim provides the
 * single-level redirect and the small EWMH surface the Xfce session needs.
 *
 *   --redirect-only  paint the XComposite redirect only.  xfwm4 is started
 *                    by xfce-session and remains the advertised WM_S0 owner.
 *
 *   (default)        redirect, claim WM_S0 via _NET_SUPPORTING_WM_CHECK,
 *                    handle MapRequest/ConfigureRequest/CirculateRequest,
 *                    place normal clients in a stable floating area, and
 *                    grab Ctrl+Alt+Delete for the real Xfce logout.
 *
 * It is a normal Linux-ABI Xlib client, not a reimplementation of X.
 */
#include <signal.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

#include <X11/Xatom.h>
#include <X11/Xlib.h>
#include <X11/Xutil.h>
#include <X11/keysym.h>
#include <X11/extensions/Xcomposite.h>

static int redirect_only;
static Display *dpy;
static Window root;
static KeyCode logout_keycode;
static Window active_window;

#define CLIENT_MAX 32
static Window clients[CLIENT_MAX];
static int client_count;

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

static int has_wm_type(Window w, const char *name)
{
    Atom wanted = XInternAtom(dpy, name, False);
    Atom type = None;
    int format = 0;
    unsigned long nitems = 0, after = 0;
    unsigned char *data = NULL;
    int found = 0;
    if (XGetWindowProperty(dpy, w, XInternAtom(dpy, "_NET_WM_WINDOW_TYPE", False),
                           0, 16, False, XA_ATOM, &type, &format, &nitems,
                           &after, &data) == Success) {
        if (type == XA_ATOM && format == 32) {
            Atom *atoms = (Atom *)data;
            for (unsigned long i = 0; i < nitems; i++) {
                if (atoms[i] == wanted) {
                    found = 1;
                    break;
                }
            }
        }
        if (data != NULL)
            XFree(data);
    }
    return found;
}

static int is_dock_or_desktop(Window w)
{
    return has_wm_type(w, "_NET_WM_WINDOW_TYPE_DOCK") ||
           has_wm_type(w, "_NET_WM_WINDOW_TYPE_DESKTOP");
}

static void focus_window(Window w)
{
    if (w == None || is_dock_or_desktop(w))
        return;
    XSetInputFocus(dpy, w, RevertToParent, CurrentTime);
    XFlush(dpy);
    active_window = w;
    if (!redirect_only) {
        Atom active = XInternAtom(dpy, "_NET_ACTIVE_WINDOW", False);
        XChangeProperty(dpy, root, active, XA_WINDOW, 32, PropModeReplace,
                        (unsigned char *)&w, 1);
    }
    marker("X11-WM-FOCUS window=0x%lx", (unsigned long)w);
}

static void place_normal_window(Window w)
{
    if (is_dock_or_desktop(w))
        return;
    /* Stable floating client area below the 34 px panel and to the right of
     * the wallpaper edge.  This is a deliberate M1 WM policy, not a fake
     * client: Thunar's own toolbar/list still renders its content. */
    XMoveResizeWindow(dpy, w, 40, 90, 800, 500);
    XFlush(dpy);
}

static void client_list_add(Window w)
{
    int i;
    Atom list;
    if (redirect_only || is_dock_or_desktop(w))
        return;
    for (i = 0; i < client_count; i++)
        if (clients[i] == w)
            return;
    if (client_count >= CLIENT_MAX)
        return;
    clients[client_count++] = w;
    list = XInternAtom(dpy, "_NET_CLIENT_LIST", False);
    XChangeProperty(dpy, root, list, XA_WINDOW, 32, PropModeReplace,
                    (unsigned char *)clients, client_count);
}

static void set_cardinals(const char *name, const long *vals, int n)
{
    Atom atom = XInternAtom(dpy, name, False);
    XChangeProperty(dpy, root, atom, XA_CARDINAL, 32, PropModeReplace,
                    (const unsigned char *)vals, n);
}

static void set_wm_props(void)
{
    Window check = XCreateSimpleWindow(dpy, root, -1000, -1000, 5, 5, 0, 0, 0);
    Atom check_atom = XInternAtom(dpy, "_NET_SUPPORTING_WM_CHECK", False);
    Atom name_atom = XInternAtom(dpy, "_NET_WM_NAME", False);
    Atom utf8 = XInternAtom(dpy, "UTF8_STRING", False);
    Atom supported = XInternAtom(dpy, "_NET_SUPPORTED", False);
    const char name[] = "Ferrum X11 WM";
    Atom atoms[] = {
        XInternAtom(dpy, "_NET_SUPPORTING_WM_CHECK", False),
        XInternAtom(dpy, "_NET_SUPPORTED", False),
        XInternAtom(dpy, "_NET_CLIENT_LIST", False),
        XInternAtom(dpy, "_NET_ACTIVE_WINDOW", False),
        XInternAtom(dpy, "_NET_NUMBER_OF_DESKTOPS", False),
        XInternAtom(dpy, "_NET_CURRENT_DESKTOP", False),
        XInternAtom(dpy, "_NET_DESKTOP_GEOMETRY", False),
        XInternAtom(dpy, "_NET_WORKAREA", False),
        XInternAtom(dpy, "_NET_WM_NAME", False),
        XInternAtom(dpy, "_NET_WM_STATE", False),
        XInternAtom(dpy, "_NET_WM_STATE_FULLSCREEN", False),
        XInternAtom(dpy, "_NET_WM_STATE_MAXIMIZED_HORZ", False),
        XInternAtom(dpy, "_NET_WM_STATE_MAXIMIZED_VERT", False),
    };
    long one = 1;
    long geom[2] = { DisplayWidth(dpy, DefaultScreen(dpy)),
                     DisplayHeight(dpy, DefaultScreen(dpy)) };
    long work[4] = { 0, 34, DisplayWidth(dpy, DefaultScreen(dpy)),
                     DisplayHeight(dpy, DefaultScreen(dpy)) - 34 };
    long cur = 0;

    /* Owning the WM_S0 selection is what xfce4-panel, xfsettingsd and
     * xfdesktop actually test.  A _NET_SUPPORTING_WM_CHECK property alone is
     * not enough: without this selection the panel prints "No window manager
     * registered" and never positions itself as a dock. */
    XSetSelectionOwner(dpy, XInternAtom(dpy, "WM_S0", False), check,
                       CurrentTime);
    XChangeProperty(dpy, root, check_atom, XA_WINDOW, 32, PropModeReplace,
                    (unsigned char *)&check, 1);
    XChangeProperty(dpy, check, check_atom, XA_WINDOW, 32, PropModeReplace,
                    (unsigned char *)&check, 1);
    XChangeProperty(dpy, check, name_atom, utf8, 8, PropModeReplace,
                    (const unsigned char *)name, (int)strlen(name));
    XChangeProperty(dpy, root, supported, XA_ATOM, 32, PropModeReplace,
                    (unsigned char *)atoms, (int)(sizeof(atoms) / sizeof(atoms[0])));
    set_cardinals("_NET_NUMBER_OF_DESKTOPS", &one, 1);
    set_cardinals("_NET_CURRENT_DESKTOP", &cur, 1);
    set_cardinals("_NET_DESKTOP_GEOMETRY", geom, 2);
    set_cardinals("_NET_WORKAREA", work, 4);
    XMapWindow(dpy, check);
    XSync(dpy, False);
}

static void logout_now(void)
{
    pid_t pid = fork();
    if (pid == 0) {
        execl("/disk/bin/xfce4-session-logout", "xfce4-session-logout",
              "--logout", "--fast", (char *)NULL);
        fprintf(stderr, "X11-WM-LOGOUT-EXEC-FAIL\n");
        _exit(127);
    }
    if (pid > 0) {
        marker("X11-WM-LOGOUT pid=%ld", (long)pid);
        waitpid(pid, NULL, WNOHANG);
    }
}

static void handle_event(XEvent *e)
{
    switch (e->type) {
    case MapRequest:
        marker("X11-WM-MAP window=0x%lx", (unsigned long)e->xmaprequest.window);
        place_normal_window(e->xmaprequest.window);
        XMapWindow(dpy, e->xmaprequest.window);
        XSync(dpy, False);
        focus_window(e->xmaprequest.window);
        client_list_add(e->xmaprequest.window);
        break;
    case MapNotify:
        if (!e->xmap.override_redirect) {
            if (!is_dock_or_desktop(e->xmap.window))
                marker("X11-WM-MAPPED window=0x%lx", (unsigned long)e->xmap.window);
            focus_window(e->xmap.window);
            client_list_add(e->xmap.window);
        }
        break;
    case KeyPress:
        if (e->xkey.keycode == logout_keycode &&
            (e->xkey.state & (ControlMask | Mod1Mask)) == (ControlMask | Mod1Mask)) {
            marker("X11-WM-LOGOUT-KEY");
            logout_now();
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
        if (e->xclient.message_type ==
            XInternAtom(dpy, "_NET_ACTIVE_WINDOW", False))
            focus_window(e->xclient.window);
        break;
    default:
        break;
    }
}

int main(int argc, char **argv)
{
    int ev, er, maj = 0, min = 0;
    int i;
    long mask;

    marker("X11-WM-BOOT argc=%d display=%s", argc,
           getenv("DISPLAY") ? getenv("DISPLAY") : "(default)");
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
        mask = SubstructureNotifyMask | KeyPressMask;
    } else {
        mask = SubstructureRedirectMask | SubstructureNotifyMask | KeyPressMask;
    }
    XSelectInput(dpy, root, mask);
    XCompositeRedirectSubwindows(dpy, root, CompositeRedirectManual);
    XSync(dpy, False);
    if (!redirect_only) {
        set_wm_props();
        marker("X11-WM-READY display=%s root=0x%lx composite=%d.%d",
               DisplayString(dpy), (unsigned long)root, maj, min);
    } else {
        marker("X11-REDIRECT-READY display=%s root=0x%lx composite=%d.%d",
               DisplayString(dpy), (unsigned long)root, maj, min);
    }
    /* Ctrl+Alt+Delete is the real session logout chord in both modes.  In
     * redirect-only mode xfwm4 is WM_S0; grabbing the chord here still sends
     * KeyPress to this client and keeps the logout path independent of the
     * window manager's own keymap. */
    logout_keycode = XKeysymToKeycode(dpy, XK_Delete);
    if (logout_keycode != 0) {
        XGrabKey(dpy, logout_keycode, ControlMask | Mod1Mask, root, True,
                 GrabModeAsync, GrabModeAsync);
        XSync(dpy, False);
    }
    fflush(stdout);

    for (;;) {
        XEvent e;
        XNextEvent(dpy, &e);
        handle_event(&e);
    }
}
