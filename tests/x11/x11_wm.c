/*
 * FerrumOS X11 window manager: the minimal but EWMH-aware X11-side manager
 * rootless Xwayland expects.
 *
 * Xwayland's rootless mode does not create xdg_toplevels itself.  Its
 * xwl_realize_window path only gives a top-level window a Wayland surface
 * after the window is manually redirected through the Composite extension,
 * which a window manager normally does with XCompositeRedirectSubwindows().
 * This process performs that redirect, handles the core window-manager
 * requests (MapRequest, ConfigureRequest, CirculateRequest), tracks normal
 * clients for EWMH, ignores override-redirect popups for focus/management,
 * owns WM_S0 and publishes _NET_SUPPORTING_WM_CHECK/_NET_CLIENT_LIST/
 * _NET_ACTIVE_WINDOW/_NET_SUPPORTED.
 *
 * It is a real X11 client built against libX11/libXcomposite, run through the
 * FerrumOS Linux ABI.  It is a redirect manager: placement, focus and
 * stacking of the resulting Wayland surfaces are the compositor's job, and
 * there is no title/property bridge into xdg_toplevel decorations.
 */
#include <X11/Xlib.h>
#include <X11/Xatom.h>
#include <X11/Xutil.h>
#include <X11/extensions/Xcomposite.h>
#include <errno.h>
#include <signal.h>
#include <stdio.h>
#include <sys/select.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#define MAX_CLIENTS 128

static Display *dpy;
static Window root;
static Window wmcheck;
static Window clients[MAX_CLIENTS];
static int nclients;

static Atom A_WM_PROTOCOLS, A_WM_DELETE_WINDOW, A_WM_STATE;
static Atom A_NET_SUPPORTED, A_NET_SUPPORTING_WM_CHECK, A_NET_WM_NAME;
static Atom A_NET_CLIENT_LIST, A_NET_CLIENT_LIST_STACKING;
static Atom A_NET_ACTIVE_WINDOW, A_NET_CLOSE_WINDOW, A_NET_WM_STATE;
static Atom A_NET_WM_STATE_ABOVE, A_NET_WM_STATE_FULLSCREEN;
static Atom A_NET_WM_STATE_HIDDEN, A_NET_WM_WINDOW_TYPE;
static Atom A_NET_WM_WINDOW_TYPE_NORMAL, A_NET_WM_WINDOW_TYPE_DIALOG;
static Atom A_NET_WM_WINDOW_TYPE_UTILITY, A_NET_WM_PID;
static Atom A_NET_WORKAREA, A_NET_DESKTOP_GEOMETRY;
static Atom A_NET_NUMBER_OF_DESKTOPS, A_NET_CURRENT_DESKTOP;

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

static int client_index(Window w)
{
    for (int i = 0; i < nclients; i++)
        if (clients[i] == w)
            return i;
    return -1;
}

static void update_client_list(void)
{
    XChangeProperty(dpy, root, A_NET_CLIENT_LIST, XA_WINDOW, 32,
                    PropModeReplace, (unsigned char *)clients, nclients);
    XChangeProperty(dpy, root, A_NET_CLIENT_LIST_STACKING, XA_WINDOW, 32,
                    PropModeReplace, (unsigned char *)clients, nclients);
    printf("X11-WM-CLIENTS count=%d\n", nclients);
    fflush(stdout);
}

static void handle_override_redirect(Window w)
{
    XWindowAttributes a;
    Window rr, parent, *kids = NULL;
    unsigned int nk = 0;
    int ax = 0, ay = 0;
    Window child;

    if (!XGetWindowAttributes(dpy, w, &a) || !a.override_redirect)
        return;
    if (!XQueryTree(dpy, w, &rr, &parent, &kids, &nk))
        return;
    if (kids)
        XFree(kids);
    if (parent == root)
        return;                       /* already a root-level O-R surface */

    /* Rootless Xwayland only creates a surface for a manually redirected
     * window that is a child of the root (its "toplevel" model).  Toolkits
     * create menus/tooltips as override-redirect children of the client
     * toplevel, which Composite redirects only automatically and Xwayland
     * therefore ignores.  Re-parent the O-R window to the root at its
     * current absolute position; the root's manual RedirectSubwindows
     * policy then gives it a surface.  It is compositor-placed rather than
     * parent-anchored, which is the documented M1 popup boundary. */
    XTranslateCoordinates(dpy, w, root, 0, 0, &ax, &ay, &child);
    XSelectInput(dpy, w, SubstructureNotifyMask);
    XReparentWindow(dpy, w, root, ax, ay);
    XSync(dpy, False);
    XMapWindow(dpy, w);
    XSync(dpy, False);
    printf("X11-WM-OR-REPARENT window=0x%lx x=%d y=%d w=%d h=%d\n",
           (unsigned long)w, ax, ay, a.width, a.height);
    fflush(stdout);
}

static void scan_override_redirect(void)
{
    /* The X server does not deliver SubstructureNotify for an override-
     * redirect child of another client's window to this WM connection in
     * the Xwayland rootless path (the child's owner does receive it).  Poll
     * the managed clients' child trees and re-parent O-R children to the
     * root, where the root's manual Composite redirect policy applies. */
    for (int i = 0; i < nclients; i++) {
        Window rr, parent, *kids = NULL;
        unsigned int nk = 0;
        if (!XQueryTree(dpy, clients[i], &rr, &parent, &kids, &nk))
            continue;
        for (unsigned int j = 0; j < nk; j++) {
            XWindowAttributes a;
            if (XGetWindowAttributes(dpy, kids[j], &a) &&
                a.override_redirect && a.map_state == IsViewable)
                handle_override_redirect(kids[j]);
        }
        if (kids)
            XFree(kids);
    }
}

static void add_client(Window w)
{
    if (client_index(w) >= 0 || nclients >= MAX_CLIENTS)
        return;
    clients[nclients++] = w;
    /* A normal client should never keep a stale border under the
     * compositor's undecorated Wayland surface. */
    XSetWindowBorderWidth(dpy, w, 0);
    /* Observe the client's own children so an override-redirect menu or
     * tooltip can be re-parented to the root before it needs a surface. */
    XSelectInput(dpy, w, SubstructureNotifyMask | StructureNotifyMask);
    printf("X11-WM-SELECT window=0x%lx mask=SubstructureNotify\n",
           (unsigned long)w);
    fflush(stdout);
    update_client_list();
}

static void remove_client(Window w)
{
    int i = client_index(w);
    if (i < 0)
        return;
    for (; i + 1 < nclients; i++)
        clients[i] = clients[i + 1];
    nclients--;
    update_client_list();
    if (nclients > 0)
        XSetInputFocus(dpy, clients[nclients - 1], RevertToParent, CurrentTime);
}

static int has_delete_protocol(Window w)
{
    Atom *protocols = NULL;
    int n = 0, found = 0;
    if (XGetWMProtocols(dpy, w, &protocols, &n)) {
        for (int i = 0; i < n; i++)
            if (protocols[i] == A_WM_DELETE_WINDOW)
                found = 1;
        XFree(protocols);
    }
    return found;
}

static void send_delete(Window w)
{
    XEvent ev;
    memset(&ev, 0, sizeof ev);
    ev.xclient.type = ClientMessage;
    ev.xclient.window = w;
    ev.xclient.message_type = A_WM_PROTOCOLS;
    ev.xclient.format = 32;
    ev.xclient.data.l[0] = (long)A_WM_DELETE_WINDOW;
    ev.xclient.data.l[1] = CurrentTime;
    XSendEvent(dpy, w, False, NoEventMask, &ev);
    printf("X11-WM-CLOSE window=0x%lx protocol=%s\n", (unsigned long)w,
           has_delete_protocol(w) ? "WM_DELETE_WINDOW" : "kill");
    fflush(stdout);
}

static void focus_client(Window w)
{
    XSetInputFocus(dpy, w, RevertToParent, CurrentTime);
    XChangeProperty(dpy, root, A_NET_ACTIVE_WINDOW, XA_WINDOW, 32,
                    PropModeReplace, (unsigned char *)&w, 1);
    XRaiseWindow(dpy, w);
    printf("X11-WM-FOCUS window=0x%lx\n", (unsigned long)w);
    fflush(stdout);
}

static void set_cardinal(Window w, Atom a, long value)
{
    XChangeProperty(dpy, w, a, XA_CARDINAL, 32, PropModeReplace,
                    (unsigned char *)&value, 1);
}

static void set_root_properties(void)
{
    Atom supported[] = {
        A_NET_SUPPORTED, A_NET_SUPPORTING_WM_CHECK, A_NET_WM_NAME,
        A_NET_CLIENT_LIST, A_NET_CLIENT_LIST_STACKING,
        A_NET_ACTIVE_WINDOW, A_NET_CLOSE_WINDOW, A_NET_WM_STATE,
        A_NET_WM_STATE_ABOVE, A_NET_WM_STATE_FULLSCREEN,
        A_NET_WM_STATE_HIDDEN, A_NET_WM_WINDOW_TYPE,
        A_NET_WM_WINDOW_TYPE_NORMAL, A_NET_WM_WINDOW_TYPE_DIALOG,
        A_NET_WM_WINDOW_TYPE_UTILITY, A_NET_WM_PID,
        A_NET_WORKAREA, A_NET_DESKTOP_GEOMETRY,
        A_NET_NUMBER_OF_DESKTOPS, A_NET_CURRENT_DESKTOP,
        A_WM_PROTOCOLS, A_WM_DELETE_WINDOW,
    };
    int n = (int)(sizeof supported / sizeof supported[0]);
    Screen *scr = DefaultScreenOfDisplay(dpy);
    long workarea[4] = { 0, 0, WidthOfScreen(scr), HeightOfScreen(scr) };
    long geometry[2] = { WidthOfScreen(scr), HeightOfScreen(scr) };

    XChangeProperty(dpy, root, A_NET_SUPPORTED, XA_ATOM, 32,
                    PropModeReplace, (unsigned char *)supported, n);
    XChangeProperty(dpy, root, A_NET_SUPPORTING_WM_CHECK, XA_WINDOW, 32,
                    PropModeReplace, (unsigned char *)&wmcheck, 1);
    XChangeProperty(dpy, root, A_NET_WORKAREA, XA_CARDINAL, 32,
                    PropModeReplace, (unsigned char *)workarea, 4);
    XChangeProperty(dpy, root, A_NET_DESKTOP_GEOMETRY, XA_CARDINAL, 32,
                    PropModeReplace, (unsigned char *)geometry, 2);
    set_cardinal(root, A_NET_NUMBER_OF_DESKTOPS, 1);
    set_cardinal(root, A_NET_CURRENT_DESKTOP, 0);
    update_client_list();
}

static void set_wm_check(void)
{
    wmcheck = XCreateSimpleWindow(dpy, root, -10, -10, 1, 1, 0, 0, 0);
    XChangeProperty(dpy, wmcheck, A_NET_SUPPORTING_WM_CHECK, XA_WINDOW, 32,
                    PropModeReplace, (unsigned char *)&wmcheck, 1);
    XChangeProperty(dpy, wmcheck, A_NET_WM_NAME, XA_STRING, 8,
                    PropModeReplace, (unsigned char *)"ferrum-x11-wm", 14);
    XStoreName(dpy, wmcheck, "ferrum-x11-wm");
    /* WM_S0 is the selection Xwayland/X11 apps use to discover a running
     * window manager. */
    XSetSelectionOwner(dpy, XInternAtom(dpy, "WM_S0", False), wmcheck,
                       CurrentTime);
}

static void configure_request(XConfigureRequestEvent *e)
{
    XWindowAttributes a;
    printf("X11-WM-CONFIGURE-REQ window=0x%lx mask=0x%lx\n",
           (unsigned long)e->window, (unsigned long)e->value_mask);
    fflush(stdout);
    XWindowChanges wc;
    if (!XGetWindowAttributes(dpy, e->window, &a))
        return;
    memset(&wc, 0, sizeof wc);
    wc.x = (e->value_mask & CWX) ? e->x : a.x;
    wc.y = (e->value_mask & CWY) ? e->y : a.y;
    wc.width = (e->value_mask & CWWidth) ? e->width : a.width;
    wc.height = (e->value_mask & CWHeight) ? e->height : a.height;
    wc.border_width = 0;
    wc.sibling = e->above;
    wc.stack_mode = e->detail;
    unsigned int mask = CWX | CWY | CWWidth | CWHeight | CWBorderWidth;
    if (e->value_mask & CWSibling)
        mask |= CWSibling;
    if (e->value_mask & CWStackMode)
        mask |= CWStackMode;
    XConfigureWindow(dpy, e->window, mask, &wc);
    XSync(dpy, False);
    if (!a.override_redirect) {
        /* Real WMs acknowledge the configure; X clients such as xterm and
         * xcalc wait for this synthetic ConfigureNotify to update their
         * window geometry. */
        XEvent ce;
        memset(&ce, 0, sizeof ce);
        ce.xconfigure.type = ConfigureNotify;
        ce.xconfigure.display = dpy;
        ce.xconfigure.event = e->window;
        ce.xconfigure.window = e->window;
        ce.xconfigure.x = wc.x;
        ce.xconfigure.y = wc.y;
        ce.xconfigure.width = wc.width;
        ce.xconfigure.height = wc.height;
        ce.xconfigure.border_width = 0;
        ce.xconfigure.above = None;
        ce.xconfigure.override_redirect = False;
        XSendEvent(dpy, e->window, False, StructureNotifyMask, &ce);
    }
    printf("X11-WM-CONFIGURE window=0x%lx x=%d y=%d w=%d h=%d%s\n",
           (unsigned long)e->window, wc.x, wc.y, wc.width, wc.height,
           a.override_redirect ? " override=1" : "");
    fflush(stdout);
}

static void client_message(XClientMessageEvent *e)
{
    if (e->message_type == A_NET_ACTIVE_WINDOW) {
        Window w = (Window)e->data.l[0];
        if (w == None)
            w = e->window;
        focus_client(w);
    } else if (e->message_type == A_NET_CLOSE_WINDOW) {
        send_delete(e->window);
    } else if (e->message_type == A_WM_PROTOCOLS &&
               (Atom)e->data.l[0] == A_WM_DELETE_WINDOW) {
        send_delete(e->window);
    }
}

int main(int argc, char **argv)
{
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

    A_WM_PROTOCOLS = XInternAtom(dpy, "WM_PROTOCOLS", False);
    A_WM_DELETE_WINDOW = XInternAtom(dpy, "WM_DELETE_WINDOW", False);
    A_WM_STATE = XInternAtom(dpy, "WM_STATE", False);
    A_NET_SUPPORTED = XInternAtom(dpy, "_NET_SUPPORTED", False);
    A_NET_SUPPORTING_WM_CHECK =
        XInternAtom(dpy, "_NET_SUPPORTING_WM_CHECK", False);
    A_NET_WM_NAME = XInternAtom(dpy, "_NET_WM_NAME", False);
    A_NET_CLIENT_LIST = XInternAtom(dpy, "_NET_CLIENT_LIST", False);
    A_NET_CLIENT_LIST_STACKING =
        XInternAtom(dpy, "_NET_CLIENT_LIST_STACKING", False);
    A_NET_ACTIVE_WINDOW = XInternAtom(dpy, "_NET_ACTIVE_WINDOW", False);
    A_NET_CLOSE_WINDOW = XInternAtom(dpy, "_NET_CLOSE_WINDOW", False);
    A_NET_WM_STATE = XInternAtom(dpy, "_NET_WM_STATE", False);
    A_NET_WM_STATE_ABOVE = XInternAtom(dpy, "_NET_WM_STATE_ABOVE", False);
    A_NET_WM_STATE_FULLSCREEN =
        XInternAtom(dpy, "_NET_WM_STATE_FULLSCREEN", False);
    A_NET_WM_STATE_HIDDEN = XInternAtom(dpy, "_NET_WM_STATE_HIDDEN", False);
    A_NET_WM_WINDOW_TYPE = XInternAtom(dpy, "_NET_WM_WINDOW_TYPE", False);
    A_NET_WM_WINDOW_TYPE_NORMAL =
        XInternAtom(dpy, "_NET_WM_WINDOW_TYPE_NORMAL", False);
    A_NET_WM_WINDOW_TYPE_DIALOG =
        XInternAtom(dpy, "_NET_WM_WINDOW_TYPE_DIALOG", False);
    A_NET_WM_WINDOW_TYPE_UTILITY =
        XInternAtom(dpy, "_NET_WM_WINDOW_TYPE_UTILITY", False);
    A_NET_WM_PID = XInternAtom(dpy, "_NET_WM_PID", False);
    A_NET_WORKAREA = XInternAtom(dpy, "_NET_WORKAREA", False);
    A_NET_DESKTOP_GEOMETRY =
        XInternAtom(dpy, "_NET_DESKTOP_GEOMETRY", False);
    A_NET_NUMBER_OF_DESKTOPS =
        XInternAtom(dpy, "_NET_NUMBER_OF_DESKTOPS", False);
    A_NET_CURRENT_DESKTOP = XInternAtom(dpy, "_NET_CURRENT_DESKTOP", False);

    if (!XCompositeQueryExtension(dpy, &ev, &er)) {
        fprintf(stderr, "X11-WM-FAIL no Composite extension\n");
        return 2;
    }
    if (!XCompositeQueryVersion(dpy, &maj, &min)) {
        fprintf(stderr, "X11-WM-FAIL CompositeQueryVersion\n");
        return 3;
    }
    root = DefaultRootWindow(dpy);
    XSelectInput(dpy, root, SubstructureRedirectMask | SubstructureNotifyMask |
                              StructureNotifyMask | PropertyChangeMask);
    XCompositeRedirectSubwindows(dpy, root, CompositeRedirectManual);
    set_wm_check();
    set_root_properties();
    XSync(dpy, False);
    printf("X11-WM-READY display=%s root=0x%lx composite=%d.%d "
           "ewmh=1 clients=%d\n",
           DisplayString(dpy), (unsigned long)root, maj, min, nclients);
    fflush(stdout);

    for (;;) {
        /* Drain queued events before any Xlib round trip.  scan_override_
         * redirect() calls XQueryTree/XGetWindowAttributes; running it ahead
         * of an event burst can block _XReply while the server is waiting for
         * the client to consume events.  Scan only on an idle select timeout. */
        if (XEventsQueued(dpy, QueuedAlready) == 0) {
            fd_set rf;
            struct timeval tv = { 0, 100000 };
            int fd = ConnectionNumber(dpy);
            FD_ZERO(&rf);
            FD_SET(fd, &rf);
            int sr = select(fd + 1, &rf, NULL, NULL, &tv);
            if (sr == 0) {
                scan_override_redirect();
                continue;
            }
            if (sr < 0) {
                if (errno == EINTR)
                    continue;
                printf("X11-WM-SELECT-FAIL errno=%d\n", errno);
                fflush(stdout);
                continue;
            }
        }
        XEvent e;
        XNextEvent(dpy, &e);
        switch (e.type) {
        case MapRequest: {
            XWindowAttributes a;
            XGetWindowAttributes(dpy, e.xmaprequest.window, &a);
            printf("X11-WM-MAP window=0x%lx override=%d w=%d h=%d\n",
                   (unsigned long)e.xmaprequest.window,
                   a.override_redirect ? 1 : 0, a.width, a.height);
            fflush(stdout);
            if (a.override_redirect || a.class == InputOnly) {
                /* Override-redirect popups are the client's own business:
                 * no client list, no focus, no synthetic configure. */
                XMapWindow(dpy, e.xmaprequest.window);
                break;
            }
            /* Strip the border before the map that makes Xwayland create the
             * wl_surface; setting it afterwards leaves the surface one or
             * two pixels larger than the -geometry the client asked for. */
            XSetWindowBorderWidth(dpy, e.xmaprequest.window, 0);
            XSync(dpy, False);
            XMapWindow(dpy, e.xmaprequest.window);
            /* MapWindow is a request; wait for the server to make the
             * window viewable before SetInputFocus, otherwise the focus
             * request is a BadMatch and is discarded. */
            XSync(dpy, False);
            add_client(e.xmaprequest.window);
            focus_client(e.xmaprequest.window);
            break;
        }
        case MapNotify:
            printf("X11-WM-MAPNOTIFY window=0x%lx override=%d\n",
                   (unsigned long)e.xmap.window,
                   e.xmap.override_redirect ? 1 : 0);
            fflush(stdout);
            /* A real WM owns the X input focus.  Xwayland's wl_keyboard
             * enter only tracks the surface; it does not call
             * SetInputFocus, so without this the key events go to the
             * root window and no X client sees them. */
            if (e.xmap.override_redirect) {
                handle_override_redirect(e.xmap.window);
            } else {
                add_client(e.xmap.window);
                focus_client(e.xmap.window);
            }
            break;
        case CreateNotify:
            printf("X11-WM-CREATENOTIFY window=0x%lx override=%d\n",
                   (unsigned long)e.xcreatewindow.window,
                   e.xcreatewindow.override_redirect ? 1 : 0);
            fflush(stdout);
            break;
        case UnmapNotify:
            break;
        case DestroyNotify:
            printf("X11-WM-DESTROY window=0x%lx\n",
                   (unsigned long)e.xdestroywindow.window);
            fflush(stdout);
            remove_client(e.xdestroywindow.window);
            break;
        case ConfigureRequest:
            configure_request(&e.xconfigurerequest);
            break;
        case CirculateRequest:
            if (e.xcirculaterequest.place == PlaceOnTop)
                XRaiseWindow(dpy, e.xcirculaterequest.window);
            else
                XLowerWindow(dpy, e.xcirculaterequest.window);
            break;
        case ClientMessage:
            client_message(&e.xclient);
            break;
        default:
            break;
        }
    }
}
