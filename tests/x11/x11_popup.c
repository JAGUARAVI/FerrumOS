/*
 * x11-popup: a normal parent window plus an override-redirect child.
 *
 * Override-redirect windows are how menus, tooltips and combo popups appear
 * in real X11 toolkits.  Rootless Xwayland must give them a surface without a
 * window-manager MapRequest; this client proves the compositor maps the
 * xdg_popup and that the WM does not focus/manage it.
 */
#include <X11/Xlib.h>
#include <X11/Xutil.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static Display *dpy;
static Window parent, popup;
static GC gc;
static Atom WM_DELETE, WM_PROTOCOLS;

int main(void)
{
    dpy = XOpenDisplay(NULL);
    if (!dpy) { fprintf(stderr, "X11-POPUP-FAIL XOpenDisplay\n"); return 1; }
    int scr = DefaultScreen(dpy);
    parent = XCreateSimpleWindow(dpy, RootWindow(dpy, scr), 80, 80, 240, 160,
                                 0, 0, 0x000080);
    XStoreName(dpy, parent, "ferrum-x11-popup-parent");
    XSelectInput(dpy, parent, ExposureMask | StructureNotifyMask |
                              SubstructureNotifyMask);
    WM_PROTOCOLS = XInternAtom(dpy, "WM_PROTOCOLS", False);
    WM_DELETE = XInternAtom(dpy, "WM_DELETE_WINDOW", False);
    XSetWMProtocols(dpy, parent, &WM_DELETE, 1);
    gc = XCreateGC(dpy, parent, 0, NULL);
    XMapWindow(dpy, parent);
    XSync(dpy, False);
    usleep(300000);

    XSetWindowAttributes swa;
    memset(&swa, 0, sizeof swa);
    swa.override_redirect = True;
    swa.background_pixel = 0xffff00;
    swa.border_pixel = 0;
    popup = XCreateWindow(dpy, parent, 40, 40, 140, 90, 0,
                          CopyFromParent, InputOutput, CopyFromParent,
                          CWOverrideRedirect | CWBackPixel | CWBorderPixel,
                          &swa);
    XStoreName(dpy, popup, "ferrum-x11-popup-menu");
    XSelectInput(dpy, popup, ExposureMask | StructureNotifyMask);
    XMapWindow(dpy, popup);
    XSync(dpy, False);
    printf("X11-POPUP-READY parent=0x%lx popup=0x%lx geometry=240x160+80+80 "
           "popup_geometry=140x90+40+40\n",
           (unsigned long)parent, (unsigned long)popup);
    fflush(stdout);

    for (;;) {
        XEvent ev;
        XNextEvent(dpy, &ev);
        if (ev.type == MapNotify && ev.xmap.window == popup) {
            XWindowAttributes pa;
            XGetWindowAttributes(dpy, popup, &pa);
            printf("X11-POPUP-MAPNOTIFY viewable=%d override=%d\n",
                   pa.map_state == IsViewable, pa.override_redirect);
            fflush(stdout);
        }
        if (ev.type == Expose) {
            if (ev.xexpose.window == parent) {
                XSetForeground(dpy, gc, 0x000080);
                XFillRectangle(dpy, parent, gc, 0, 0, 240, 160);
            } else if (ev.xexpose.window == popup) {
                XSetForeground(dpy, gc, 0xffff00);
                XFillRectangle(dpy, popup, gc, 0, 0, 140, 90);
            }
            XFlush(dpy);
        } else if (ev.type == ClientMessage &&
                   ev.xclient.message_type == WM_PROTOCOLS &&
                   (Atom)ev.xclient.data.l[0] == WM_DELETE) {
            printf("X11-POPUP-EXIT\n");
            fflush(stdout);
            XDestroyWindow(dpy, popup);
            XDestroyWindow(dpy, parent);
            XCloseDisplay(dpy);
            return 0;
        }
    }
}
