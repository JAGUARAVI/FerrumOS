/*
 * x11-resize: ask the window manager to resize a named normal window.
 *
 * XResizeWindow from another client becomes a ConfigureRequest to the
 * redirecting WM, which applies it and sends the synthetic ConfigureNotify.
 * A real X client must then repaint at the new size — this proves the
 * ConfigureRequest path, not just an Xlib request that the server ignores.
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
    if (argc < 4) {
        fprintf(stderr, "usage: %s WINDOW-NAME WIDTH HEIGHT\n", argv[0]);
        return 2;
    }
    int width = atoi(argv[2]);
    int height = atoi(argv[3]);
    Display *d = XOpenDisplay(NULL);
    if (!d) { fprintf(stderr, "X11-RESIZE-FAIL XOpenDisplay\n"); return 1; }
    char name[256] = "";
    Window w = find_named(d, DefaultRootWindow(d), argv[1], 0, name,
                          sizeof name);
    if (w == None) {
        fprintf(stderr, "X11-RESIZE-FAIL window %s not found\n", argv[1]);
        return 3;
    }
    XResizeWindow(d, w, (unsigned)width, (unsigned)height);
    XSync(d, False);
    printf("X11-RESIZE window=0x%lx name=%s w=%d h=%d\n",
           (unsigned long)w, name, width, height);
    fflush(stdout);
    XCloseDisplay(d);
    return 0;
}
