/*
 * x11-xtest: deliver a real XTEST key event to a named X11 window.
 *
 * Xwayland implements the XTEST extension.  This helper focuses a target
 * window (found by WM_NAME/_NET_WM_NAME), calls XTestFakeKeyEvent and leaves
 * the actual observation to the target client, which repaints.  It is a
 * test client, not part of the OS image.
 */
#include <X11/Xlib.h>
#include <X11/Xatom.h>
#include <X11/keysym.h>
#include <X11/extensions/XTest.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static Window find_named(Display *d, Window w, const char *name, int depth)
{
    char *wm_name = NULL;
    if (XFetchName(d, w, &wm_name) && wm_name) {
        int hit = strcmp(wm_name, name) == 0;
        XFree(wm_name);
        if (hit)
            return w;
    }
    Atom net = XInternAtom(d, "_NET_WM_NAME", False);
    Atom utf8 = XInternAtom(d, "UTF8_STRING", False);
    Atom type = None;
    int fmt = 0;
    unsigned long n = 0, after = 0;
    unsigned char *data = NULL;
    if (XGetWindowProperty(d, w, net, 0, 256, False, utf8, &type, &fmt,
                           &n, &after, &data) == Success && data) {
        int hit = n > 0 && strcmp((char *)data, name) == 0;
        XFree(data);
        if (hit)
            return w;
    }
    if (depth > 6)
        return None;
    Window root, parent, *kids = NULL;
    unsigned int nk = 0;
    Window found = None;
    if (XQueryTree(d, w, &root, &parent, &kids, &nk)) {
        for (unsigned int i = 0; i < nk && found == None; i++)
            found = find_named(d, kids[i], name, depth + 1);
        if (kids)
            XFree(kids);
    }
    return found;
}

int main(int argc, char **argv)
{
    if (argc < 2) {
        fprintf(stderr, "usage: %s WINDOW-NAME [keysym-char]\n", argv[0]);
        return 2;
    }
    const char *name = argv[1];
    char ch = (argc > 2 && argv[2][0]) ? argv[2][0] : 'b';
    Display *d = XOpenDisplay(NULL);
    if (!d) {
        fprintf(stderr, "X11-XTEST-FAIL XOpenDisplay\n");
        return 1;
    }
    int ev, er, maj, min;
    if (!XTestQueryExtension(d, &ev, &er, &maj, &min)) {
        fprintf(stderr, "X11-XTEST-FAIL no XTEST extension\n");
        return 3;
    }
    Window w = find_named(d, DefaultRootWindow(d), name, 0);
    if (w == None) {
        fprintf(stderr, "X11-XTEST-FAIL window %s not found\n", name);
        return 4;
    }
    XSetInputFocus(d, w, RevertToParent, CurrentTime);
    XSync(d, False);
    KeyCode kc = XKeysymToKeycode(d, (KeySym)ch);
    printf("X11-XTEST-READY version=%d.%d window=0x%lx key=%c keycode=%u\n",
           maj, min, (unsigned long)w, ch, (unsigned)kc);
    fflush(stdout);
    Bool press = XTestFakeKeyEvent(d, kc, True, CurrentTime);
    Bool release = XTestFakeKeyEvent(d, kc, False, CurrentTime);
    XSync(d, False);
    printf("X11-XTEST-SENT press=%d release=%d\n", press ? 1 : 0,
           release ? 1 : 0);
    fflush(stdout);
    XCloseDisplay(d);
    return (press && release) ? 0 : 5;
}
