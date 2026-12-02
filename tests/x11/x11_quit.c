/*
 * x11-quit: close every visible normal X11 client the way a session manager
 * would.  A client that advertises WM_DELETE_WINDOW gets the protocol
 * message; one that does not is disconnected with XKillClient so the gate
 * cannot hang.  Override-redirect popups are not managed and are skipped.
 */
#include <X11/Xlib.h>
#include <X11/Xatom.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

int main(void)
{
    Display *d = XOpenDisplay(NULL);
    if (!d) { fprintf(stderr, "X11-QUIT-FAIL XOpenDisplay\n"); return 1; }
    Window root = DefaultRootWindow(d);
    Window rroot, parent, *kids = NULL;
    unsigned int n = 0;
    Atom WM_PROTOCOLS = XInternAtom(d, "WM_PROTOCOLS", False);
    Atom WM_DELETE = XInternAtom(d, "WM_DELETE_WINDOW", False);
    Atom NET = XInternAtom(d, "_NET_WM_NAME", False);
    Atom UTF8 = XInternAtom(d, "UTF8_STRING", False);
    if (!XQueryTree(d, root, &rroot, &parent, &kids, &n)) {
        fprintf(stderr, "X11-QUIT-FAIL XQueryTree\n");
        return 2;
    }
    int sent = 0, killed = 0;
    for (unsigned int i = 0; i < n; i++) {
        XWindowAttributes a;
        if (!XGetWindowAttributes(d, kids[i], &a))
            continue;
        if (a.override_redirect || a.class == InputOnly ||
            a.map_state != IsViewable)
            continue;
        /* Skip the WM's own EWMH check window. */
        Atom type = None;
        int fmt = 0;
        unsigned long len = 0, after = 0;
        unsigned char *data = NULL;
        if (XGetWindowProperty(d, kids[i], NET, 0, 64, False, UTF8, &type,
                               &fmt, &len, &after, &data) == Success && data) {
            int wm = strcmp((char *)data, "ferrum-x11-wm") == 0;
            XFree(data);
            if (wm)
                continue;
        }
        Atom *protos = NULL;
        int np = 0, del = 0;
        if (XGetWMProtocols(d, kids[i], &protos, &np)) {
            for (int j = 0; j < np; j++)
                if (protos[j] == WM_DELETE)
                    del = 1;
            XFree(protos);
        }
        if (del) {
            XEvent ev;
            memset(&ev, 0, sizeof ev);
            ev.xclient.type = ClientMessage;
            ev.xclient.window = kids[i];
            ev.xclient.message_type = WM_PROTOCOLS;
            ev.xclient.format = 32;
            ev.xclient.data.l[0] = (long)WM_DELETE;
            ev.xclient.data.l[1] = CurrentTime;
            XSendEvent(d, kids[i], False, NoEventMask, &ev);
            printf("X11-QUIT window=0x%lx method=WM_DELETE_WINDOW\n",
                   (unsigned long)kids[i]);
            sent++;
        } else {
            XKillClient(d, kids[i]);
            printf("X11-QUIT window=0x%lx method=XKillClient\n",
                   (unsigned long)kids[i]);
            killed++;
        }
        XFlush(d);
        usleep(200000);
    }
    XFree(kids);
    XSync(d, False);
    printf("X11-QUIT-DONE delete=%d kill=%d\n", sent, killed);
    fflush(stdout);
    XCloseDisplay(d);
    return 0;
}
