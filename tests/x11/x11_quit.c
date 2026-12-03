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

/* A window can disappear between XQueryTree and XGetWindowAttributes when a
 * previous WM_DELETE actually ends the client; that is the success case, not
 * a reason to abort the close loop. */
static int quit_xerror(Display *d, XErrorEvent *e)
{
    (void)d;
    if (e->error_code == BadWindow || e->error_code == BadDrawable ||
        e->error_code == BadMatch)
        return 0;
    return 0;
}

int main(void)
{
    Display *d = XOpenDisplay(NULL);
    if (!d) { fprintf(stderr, "X11-QUIT-FAIL XOpenDisplay\n"); return 1; }
    XSetErrorHandler(quit_xerror);
    Window root = DefaultRootWindow(d);
    Window rroot, parent, *kids = NULL;
    unsigned int n = 0;
    Atom WM_PROTOCOLS = XInternAtom(d, "WM_PROTOCOLS", False);
    Atom WM_DELETE = XInternAtom(d, "WM_DELETE_WINDOW", False);
    Atom NET = XInternAtom(d, "_NET_WM_NAME", False);
    Atom UTF8 = XInternAtom(d, "UTF8_STRING", False);
    /* Observe destroys so a re-query after each close sees a consistent
     * child list even while the WM re-parents or the client exits. */
    XSelectInput(d, root, SubstructureNotifyMask);
    if (!XQueryTree(d, root, &rroot, &parent, &kids, &n)) {
        fprintf(stderr, "X11-QUIT-FAIL XQueryTree\n");
        return 2;
    }
    int sent = 0, killed = 0;
    for (unsigned int i = 0; i < n; i++) {
        Window target = kids[i];
        /* The previous close may have destroyed or re-parented this entry.
         * Validate it against the current root children instead of trusting
         * the snapshot from before the loop. */
        Window qr, qp, *qk = NULL;
        unsigned int qn = 0;
        int still_root = 0;
        if (XQueryTree(d, root, &qr, &qp, &qk, &qn)) {
            for (unsigned int k = 0; k < qn; k++)
                if (qk[k] == target)
                    still_root = 1;
            if (qk)
                XFree(qk);
        }
        if (!still_root)
            continue;
        XWindowAttributes a;
        if (!XGetWindowAttributes(d, target, &a))
            continue;
        if (a.override_redirect || a.class == InputOnly ||
            a.map_state != IsViewable)
            continue;
        /* Skip the WM's own EWMH check window. */
        Atom type = None;
        int fmt = 0;
        unsigned long len = 0, after = 0;
        unsigned char *data = NULL;
        if (XGetWindowProperty(d, target, NET, 0, 64, False, UTF8, &type,
                               &fmt, &len, &after, &data) == Success && data) {
            int wm = strcmp((char *)data, "ferrum-x11-wm") == 0;
            XFree(data);
            if (wm)
                continue;
        }
        Atom *protos = NULL;
        int np = 0, del = 0;
        if (XGetWMProtocols(d, target, &protos, &np)) {
            for (int j = 0; j < np; j++)
                if (protos[j] == WM_DELETE)
                    del = 1;
            XFree(protos);
        }
        if (del) {
            XEvent ev;
            memset(&ev, 0, sizeof ev);
            ev.xclient.type = ClientMessage;
            ev.xclient.window = target;
            ev.xclient.message_type = WM_PROTOCOLS;
            ev.xclient.format = 32;
            ev.xclient.data.l[0] = (long)WM_DELETE;
            ev.xclient.data.l[1] = CurrentTime;
            XSendEvent(d, target, False, NoEventMask, &ev);
            printf("X11-QUIT window=0x%lx method=WM_DELETE_WINDOW\n",
                   (unsigned long)target);
            sent++;
        } else {
            XKillClient(d, target);
            printf("X11-QUIT window=0x%lx method=XKillClient\n",
                   (unsigned long)target);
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
