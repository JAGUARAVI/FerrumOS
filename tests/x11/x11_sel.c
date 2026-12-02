/*
 * x11-sel: a real X11 PRIMARY/CLIPBOARD selection owner or requestor.
 *
 *   x11-sel owner    own PRIMARY + CLIPBOARD, serve UTF8_STRING/STRING and
 *                    TARGETS, answer two requests, exit 0
 *   x11-sel request  convert both selections and print the transferred text
 *
 * This exercises the X server's selection machinery (Xwayland's real
 * implementation), not Xdnd and not the Wayland wl_data_device bridge.
 */
#include <X11/Xlib.h>
#include <X11/Xatom.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/select.h>
#include <time.h>
#include <unistd.h>

static Atom PRIMARY_ATOM, CLIPBOARD_ATOM;

static const char *PRIMARY_TEXT = "ferrum-primary-v1";
static const char *CLIPBOARD_TEXT = "ferrum-clipboard-v1";

static int wait_selection_notify(Display *d, int timeout_s)
{
    int fd = ConnectionNumber(d);
    time_t end = time(NULL) + timeout_s;
    while (time(NULL) < end) {
        while (XPending(d)) {
            XEvent ev;
            XNextEvent(d, &ev);
            if (ev.type == SelectionNotify)
                return 1;
        }
        fd_set rf;
        struct timeval tv = { 0, 200000 };
        FD_ZERO(&rf);
        FD_SET(fd, &rf);
        select(fd + 1, &rf, NULL, NULL, &tv);
    }
    return 0;
}

static int owner(void)
{
    Display *d = XOpenDisplay(NULL);
    if (!d) { fprintf(stderr, "X11-SEL-FAIL XOpenDisplay owner\n"); return 1; }
    Window w = XCreateSimpleWindow(d, DefaultRootWindow(d), -10, -10, 1, 1,
                                   0, 0, 0);
    Atom PRIMARY = XInternAtom(d, "PRIMARY", False);
    Atom CLIPBOARD = XInternAtom(d, "CLIPBOARD", False);
    PRIMARY_ATOM = PRIMARY;
    CLIPBOARD_ATOM = CLIPBOARD;
    Atom TARGETS = XInternAtom(d, "TARGETS", False);
    Atom UTF8 = XInternAtom(d, "UTF8_STRING", False);
    Atom TEXT = XInternAtom(d, "TEXT", False);
    Atom PLAIN = XInternAtom(d, "text/plain;charset=utf-8", False);
    XSetSelectionOwner(d, PRIMARY, w, CurrentTime);
    XSetSelectionOwner(d, CLIPBOARD, w, CurrentTime);
    XSync(d, False);
    if (XGetSelectionOwner(d, PRIMARY) != w ||
        XGetSelectionOwner(d, CLIPBOARD) != w) {
        fprintf(stderr, "X11-SEL-FAIL owner not installed\n");
        return 2;
    }
    printf("X11-SEL-OWNER ready primary=%s clipboard=%s\n",
           PRIMARY_TEXT, CLIPBOARD_TEXT);
    fflush(stdout);
    int handled = 0;
    time_t end = time(NULL) + 120;
    while (handled < 2 && time(NULL) < end) {
        /* Drain events but also report ownership while idle, so a stolen
         * CLIPBOARD selection is visible instead of looking like a lost
         * request. */
        while (!XPending(d)) {
            fd_set rf;
            struct timeval tv = { 1, 0 };
            int fd = ConnectionNumber(d);
            FD_ZERO(&rf);
            FD_SET(fd, &rf);
            if (select(fd + 1, &rf, NULL, NULL, &tv) == 0) {
                printf("X11-SEL-OWNER-WAIT primary=0x%lx clipboard=0x%lx "
                       "handled=%d\n",
                       (unsigned long)XGetSelectionOwner(d, PRIMARY_ATOM),
                       (unsigned long)XGetSelectionOwner(d, CLIPBOARD_ATOM),
                       handled);
                fflush(stdout);
            }
            if (time(NULL) >= end)
                break;
        }
        if (time(NULL) >= end)
            break;
        XEvent ev;
        XNextEvent(d, &ev);
        printf("X11-SEL-EVENT type=%d handled=%d\n", ev.type, handled);
        fflush(stdout);
        if (ev.type == SelectionRequest) {
            XSelectionRequestEvent *r = &ev.xselectionrequest;
            XSelectionEvent reply;
            memset(&reply, 0, sizeof reply);
            reply.type = SelectionNotify;
            reply.display = d;
            reply.requestor = r->requestor;
            reply.selection = r->selection;
            reply.target = r->target;
            reply.property = r->property;
            reply.time = r->time;
            const char *text = r->selection == CLIPBOARD ?
                               CLIPBOARD_TEXT : PRIMARY_TEXT;
            int ok = 1;
            if (r->target == TARGETS) {
                Atom targets[] = { TARGETS, UTF8, XA_STRING, TEXT, PLAIN };
                XChangeProperty(d, r->requestor, r->property, XA_ATOM, 32,
                                PropModeReplace, (unsigned char *)targets,
                                (int)(sizeof targets / sizeof targets[0]));
            } else if (r->target == UTF8 || r->target == XA_STRING ||
                       r->target == TEXT || r->target == PLAIN) {
                XChangeProperty(d, r->requestor, r->property, r->target, 8,
                                PropModeReplace,
                                (const unsigned char *)text, (int)strlen(text));
            } else {
                ok = 0;
                reply.property = None;
            }
            XSendEvent(d, r->requestor, False, 0, (XEvent *)&reply);
            XFlush(d);
            printf("X11-SEL-SERVED target=0x%lx property=0x%lx ok=%d\n",
                   (unsigned long)r->target, (unsigned long)r->property, ok);
            fflush(stdout);
            handled++;
        } else if (ev.type == SelectionClear) {
            printf("X11-SEL-CLEAR selection=0x%lx\n",
                   (unsigned long)ev.xselectionclear.selection);
            fflush(stdout);
        }
    }
    XCloseDisplay(d);
    printf("X11-SEL-OWNER-DONE handled=%d\n", handled);
    fflush(stdout);
    return handled == 2 ? 0 : 3;
}

static int request_one(Display *d, Window w, const char *sel_name,
                       const char *want)
{
    Atom sel = XInternAtom(d, sel_name, False);
    Atom target = XInternAtom(d, want, False);
    Atom prop = XInternAtom(d, "FERRUM_SEL_DATA", False);
    printf("X11-SEL-CONVERT selection=%s owner=0x%lx\n", sel_name,
           (unsigned long)XGetSelectionOwner(d, sel));
    fflush(stdout);
    XConvertSelection(d, sel, target, prop, w, CurrentTime);
    XFlush(d);
    if (!wait_selection_notify(d, 20)) {
        fprintf(stderr, "X11-SEL-FAIL timeout %s\n", sel_name);
        return 1;
    }
    Atom type = None;
    int fmt = 0;
    unsigned long n = 0, after = 0;
    unsigned char *data = NULL;
    if (XGetWindowProperty(d, w, prop, 0, 1024, True, AnyPropertyType,
                           &type, &fmt, &n, &after, &data) != Success ||
        !data) {
        fprintf(stderr, "X11-SEL-FAIL no property for %s\n", sel_name);
        return 2;
    }
    printf("X11-SEL-DATA selection=%s target=%s bytes=%lu value=%.*s\n",
           sel_name, want, n, (int)n, (char *)data);
    fflush(stdout);
    XFree(data);
    return 0;
}

static int requestor(void)
{
    Display *d = XOpenDisplay(NULL);
    if (!d) { fprintf(stderr, "X11-SEL-FAIL XOpenDisplay request\n"); return 1; }
    Window w = XCreateSimpleWindow(d, DefaultRootWindow(d), -10, -10, 1, 1,
                                   0, 0, 0);
    int rc = 0;
    rc |= request_one(d, w, "PRIMARY", "UTF8_STRING");
    rc |= request_one(d, w, "CLIPBOARD", "UTF8_STRING");
    printf("X11-SEL-REQUEST-DONE rc=%d\n", rc);
    fflush(stdout);
    /* A timed-out convert can leave Xlib/Xwayland in a request/reply spin;
     * a diagnostic probe must still return its result. */
    _exit(rc);
}

static void serve_request(Display *d, XSelectionRequestEvent *r)
{
    Atom TARGETS = XInternAtom(d, "TARGETS", False);
    Atom UTF8 = XInternAtom(d, "UTF8_STRING", False);
    Atom TEXT = XInternAtom(d, "TEXT", False);
    Atom PLAIN = XInternAtom(d, "text/plain;charset=utf-8", False);
    XSelectionEvent reply;
    memset(&reply, 0, sizeof reply);
    reply.type = SelectionNotify;
    reply.display = d;
    reply.requestor = r->requestor;
    reply.selection = r->selection;
    reply.target = r->target;
    reply.property = r->property;
    reply.time = r->time;
    const char *text = r->selection == CLIPBOARD_ATOM ?
                       CLIPBOARD_TEXT : PRIMARY_TEXT;
    int ok = 1;
    if (r->target == TARGETS) {
        Atom targets[] = { TARGETS, UTF8, XA_STRING, TEXT, PLAIN };
        XChangeProperty(d, r->requestor, r->property, XA_ATOM, 32,
                        PropModeReplace, (unsigned char *)targets,
                        (int)(sizeof targets / sizeof targets[0]));
    } else if (r->target == UTF8 || r->target == XA_STRING ||
               r->target == TEXT || r->target == PLAIN) {
        XChangeProperty(d, r->requestor, r->property, r->target, 8,
                        PropModeReplace, (const unsigned char *)text,
                        (int)strlen(text));
    } else {
        ok = 0;
        reply.property = None;
    }
    XSendEvent(d, r->requestor, False, 0, (XEvent *)&reply);
    XFlush(d);
    printf("X11-SEL-SERVED target=0x%lx property=0x%lx ok=%d\n",
           (unsigned long)r->target, (unsigned long)r->property, ok);
    fflush(stdout);
}

/* Single-process owner+requestor: avoids depending on two Linux-ABI tasks
 * being scheduled in a specific order while the X server processes a
 * selection conversion.  The X server still carries the actual ownership,
 * SelectionRequest and property transfer. */
static int self_test(void)
{
    Display *d = XOpenDisplay(NULL);
    if (!d) { fprintf(stderr, "X11-SEL-FAIL XOpenDisplay self\n"); return 1; }
    PRIMARY_ATOM = XInternAtom(d, "PRIMARY", False);
    CLIPBOARD_ATOM = XInternAtom(d, "CLIPBOARD", False);
    Atom UTF8 = XInternAtom(d, "UTF8_STRING", False);
    Atom prop = XInternAtom(d, "FERRUM_SEL_DATA", False);
    Window owner = XCreateSimpleWindow(d, DefaultRootWindow(d), -10, -10,
                                       1, 1, 0, 0, 0);
    Window req = XCreateSimpleWindow(d, DefaultRootWindow(d), -10, -10,
                                     1, 1, 0, 0, 0);
    XSetSelectionOwner(d, PRIMARY_ATOM, owner, CurrentTime);
    XSetSelectionOwner(d, CLIPBOARD_ATOM, owner, CurrentTime);
    XSync(d, False);
    printf("X11-SEL-SELF-OWNER primary=0x%lx clipboard=0x%lx\n",
           (unsigned long)XGetSelectionOwner(d, PRIMARY_ATOM),
           (unsigned long)XGetSelectionOwner(d, CLIPBOARD_ATOM));
    fflush(stdout);
    const Atom sels[2] = { PRIMARY_ATOM, CLIPBOARD_ATOM };
    int got = 0;
    for (int i = 0; i < 2; i++) {
        XConvertSelection(d, sels[i], UTF8, prop, req, CurrentTime);
        XFlush(d);
        time_t end = time(NULL) + 30;
        while (time(NULL) < end) {
            while (XPending(d)) {
                XEvent ev;
                XNextEvent(d, &ev);
                if (ev.type == SelectionRequest) {
                    serve_request(d, &ev.xselectionrequest);
                } else if (ev.type == SelectionNotify &&
                           ev.xselection.selection == sels[i]) {
                    Atom type = None;
                    int fmt = 0;
                    unsigned long n = 0, after = 0;
                    unsigned char *data = NULL;
                    if (XGetWindowProperty(d, req, prop, 0, 1024, True,
                                           AnyPropertyType, &type, &fmt,
                                           &n, &after, &data) == Success &&
                        data) {
                        printf("X11-SEL-DATA selection=%s target=UTF8_STRING "
                               "bytes=%lu value=%.*s\n",
                               sels[i] == PRIMARY_ATOM ? "PRIMARY" : "CLIPBOARD",
                               n, (int)n, (char *)data);
                        fflush(stdout);
                        XFree(data);
                        got++;
                    }
                    goto next_selection;
                }
            }
            usleep(50000);
        }
        printf("X11-SEL-FAIL timeout %s\n",
               sels[i] == PRIMARY_ATOM ? "PRIMARY" : "CLIPBOARD");
        fflush(stdout);
        return 2;
next_selection:
        ;
    }
    XDestroyWindow(d, req);
    XDestroyWindow(d, owner);
    XCloseDisplay(d);
    printf("X11-SEL-SELF-DONE got=%d\n", got);
    fflush(stdout);
    return got == 2 ? 0 : 3;
}

int main(int argc, char **argv)
{
    const char *mode = argc > 1 ? argv[1] : "";
    if (!strcmp(mode, "owner"))
        return owner();
    if (!strcmp(mode, "request"))
        return requestor();
    if (!strcmp(mode, "self"))
        return self_test();
    fprintf(stderr, "usage: %s owner|request|self\n", argv[0]);
    return 2;
}
