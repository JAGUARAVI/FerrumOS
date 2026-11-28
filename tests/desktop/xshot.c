/* xshot: inspect Xwayland's windows from inside the guest.
 *
 * Prints each top-level window's geometry/map state/override-redirect/class,
 * then samples the image of any large viewable window.  This distinguishes
 * "mutter never drew into its X window" from "Xwayland never forwarded the
 * window contents to the Wayland compositor".
 */
#define _GNU_SOURCE
#include <X11/Xlib.h>
#include <X11/Xutil.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static int xerror;
static int on_error(Display *d, XErrorEvent *e) {
  (void)d; (void)e; xerror = 1; return 0;
}

struct color { unsigned r, g, b, n; };
static struct color colors[64];
static int ncolors;
static void add_color(unsigned r, unsigned g, unsigned b) {
  for (int i = 0; i < ncolors; i++) {
    if (colors[i].r == r && colors[i].g == g && colors[i].b == b) {
      colors[i].n++; return;
    }
  }
  if (ncolors < 64) {
    colors[ncolors].r = r; colors[ncolors].g = g; colors[ncolors].b = b;
    colors[ncolors].n = 1; ncolors++;
  }
}

static void inspect(Display *d, Window w, int depth) {
  XWindowAttributes a;
  xerror = 0;
  if (!XGetWindowAttributes(d, w, &a) || xerror) return;
  char *name = NULL;
  XFetchName(d, w, &name);
  XClassHint ch = {0};
  XGetClassHint(d, w, &ch);
  printf("XWIN 0x%lx %dx%d+%d+%d map=%d ovr=%d depth=%d border=%d class=%s name=%s\n",
         (unsigned long)w, a.width, a.height, a.x, a.y,
         a.map_state, a.override_redirect, a.depth, a.border_width,
         ch.res_name ? ch.res_name : "-", name ? name : "-");
  if (name) XFree(name);
  if (ch.res_name) XFree(ch.res_name);
  if (ch.res_class) XFree(ch.res_class);
  if (depth > 0) {
    Window root, parent, *kids = NULL; unsigned n = 0;
    if (XQueryTree(d, w, &root, &parent, &kids, &n) && kids) {
      for (unsigned i = 0; i < n && i < 32; i++)
        inspect(d, kids[i], depth - 1);
      XFree(kids);
    }
  }
  if (a.map_state != IsViewable || a.width < 200 || a.height < 200)
    return;
  ncolors = 0;
  xerror = 0;
  XImage *im = XGetImage(d, w, 0, 0, a.width, a.height, AllPlanes, ZPixmap);
  if (!im || xerror) {
    printf("XSHOT-IMAGE-FAIL 0x%lx err=%d\n", (unsigned long)w, xerror);
    if (im) XDestroyImage(im);
    return;
  }
  for (int gy = 0; gy < 20; gy++) {
    for (int gx = 0; gx < 32; gx++) {
      int x = gx * (a.width - 1) / 31;
      int y = gy * (a.height - 1) / 19;
      unsigned long p = XGetPixel(im, x, y);
      add_color((p >> 16) & 0xff, (p >> 8) & 0xff, p & 0xff);
    }
  }
  printf("XSHOT 0x%lx %dx%d colors=", (unsigned long)w, a.width, a.height);
  for (int i = 0; i < ncolors; i++)
    printf("(%u,%u,%u):%u ", colors[i].r, colors[i].g, colors[i].b, colors[i].n);
  printf("\n");
  XDestroyImage(im);
}

int main(void) {
  setvbuf(stdout, NULL, _IONBF, 0);
  Display *d = XOpenDisplay(NULL);
  if (!d) { printf("XSHOT-XOPEN-FAIL\n"); return 1; }
  XSetErrorHandler(on_error);
  printf("XSHOT-DISPLAY %s\n", DisplayString(d));
  Window root = DefaultRootWindow(d), parent, *kids = NULL; unsigned n = 0;
  if (!XQueryTree(d, root, &root, &parent, &kids, &n)) {
    printf("XSHOT-QUERY-FAIL\n"); return 2;
  }
  printf("XSHOT-ROOT children=%u\n", n);
  for (unsigned i = 0; i < n && i < 32; i++)
    inspect(d, kids[i], 2);
  if (kids) XFree(kids);
  printf("XSHOT-DONE\n");
  XCloseDisplay(d);
  return 0;
}
