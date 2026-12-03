/*
 * x11-act: EWMH activation request for a named window.
 *
 * Sends _NET_ACTIVE_WINDOW to the root so the WM raises/focuses the target.
 * This is the same message a taskbar or launcher sends to a real EWMH WM.
 */
#include <X11/Xlib.h>
#include <X11/Xatom.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static Window find_named(Display *d, Window w, const char *name, int depth,
                         char *found_name, size_t cap)
{
    char *wm_name = NULL;
    if (XFetchName(d, w, &wm_name) && wm_name) {
        if (strcmp(wm_name, name) == 0) {
            snprintf(found_name, cap, "%s", wm_name);
            XFree(wm_name);
            return w;
        }
        XFree(wm_name);
    }
    Atom net = XInternAtom(d, "_NET_WM_NAME", False);
    Atom utf8 = XInternAtom(d, "UTF8_STRING", False);
    Atom type = None;
    int fmt = 0;
    unsigned long n = 0, after = 0;
    unsigned char *data = NULL;
    if (XGetWindowProperty(d, w, net, 0, 256, False, utf8, &type, &fmt,
                           &n, &after, &data) == Success && data) {
        if (strcmp((char *)data, name) == 0) {
            snprintf(found_name, cap, "%s", (char *)data);
            XFree(data);
            return w;
        }
        XFree(data);
    }
    if (depth > 6)
        return None;
    Window root, parent, *kids = NULL;
    unsigned int nk = 0;
    Window found = None;
    if (XQueryTree(d, w, &root, &parent, &kids, &nk)) {
        for (unsigned int i = 0; i < nk && found == None; i++)
            found = find_named(d, kids[i], name, depth + 1, found_name, cap);
        if (kids)
            XFree(kids);
    }
    return found;
}

int main(int argc, char **argv)
{
    if (argc < 2) {
        fprintf(stderr, "usage: %s WINDOW-NAME\n", argv[0]);
        return 2;
    }
    Display *d = XOpenDisplay(NULL);
    if (!d) { fprintf(stderr, "X11-ACT-FAIL XOpenDisplay\n"); return 1; }
    char name[256] = "";
    Window w = find_named(d, DefaultRootWindow(d), argv[1], 0, name,
                          sizeof name);
    if (w == None) {
        fprintf(stderr, "X11-ACT-FAIL window %s not found\n", argv[1]);
        return 3;
    }
    XEvent ev;
    memset(&ev, 0, sizeof ev);
    ev.xclient.type = ClientMessage;
    /* EWMH: the event window is the root; the target is data.l[0].  Sending
     * the target in xclient.window and 2 in data.l[0] (as this probe did)
     * made the WM focus the bogus window 0x2 instead of the requested one. */
    ev.xclient.window = DefaultRootWindow(d);
    ev.xclient.message_type = XInternAtom(d, "_NET_ACTIVE_WINDOW", False);
    ev.xclient.format = 32;
    ev.xclient.data.l[0] = w;              /* target window */
    ev.xclient.data.l[1] = CurrentTime;
    ev.xclient.data.l[2] = 0;
    XSendEvent(d, DefaultRootWindow(d), False,
               SubstructureRedirectMask | SubstructureNotifyMask, &ev);
    XSync(d, False);
    printf("X11-ACT window=0x%lx name=%s\n", (unsigned long)w, name);
    fflush(stdout);
    XCloseDisplay(d);
    return 0;
}
