/* xpaint: minimal X11 GPU/prime-buffer client for the nested Xwayland gate.
 *
 * It maps a 400x300 window with four quadrants and holds it, so the native
 * compositor must import Xwayland's wl_drm prime buffer and the gate can
 * capture the window with QMP.  No GL, no GTK.
 */
#define _GNU_SOURCE
#include <X11/Xlib.h>
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>

int main(int argc, char **argv) {
  int hold = argc > 1 ? atoi(argv[1]) : 120;
  Display *d = XOpenDisplay(NULL);
  if (!d) { printf("XPAINT-XOPEN-FAIL\n"); return 1; }
  int s = DefaultScreen(d);
  Window root = RootWindow(d, s);
  Window w = XCreateSimpleWindow(d, root, 0, 0, 400, 300, 0,
                                 BlackPixel(d, s), WhitePixel(d, s));
  XSelectInput(d, w, ExposureMask);
  XMapWindow(d, w);
  XFlush(d);
  GC gc = XCreateGC(d, w, 0, NULL);
  XSetForeground(d, gc, 0x00ff0000);
  XFillRectangle(d, w, gc, 0, 0, 200, 150);
  XSetForeground(d, gc, 0x0000ff00);
  XFillRectangle(d, w, gc, 200, 0, 200, 150);
  XSetForeground(d, gc, 0x000000ff);
  XFillRectangle(d, w, gc, 0, 150, 200, 150);
  XSetForeground(d, gc, 0x00ffffff);
  XFillRectangle(d, w, gc, 200, 150, 200, 150);
  XFlush(d);
  printf("XPAINT-MAPPED window=0x%lx hold=%d\n", (unsigned long)w, hold);
  fflush(stdout);
  /* Force a second buffer allocation/export after the paint.  Xwayland
   * exports the GBM prime buffer when it creates the Wayland buffer; a
   * resize after the draw makes that export happen with current pixels. */
  sleep(2);
  XResizeWindow(d, w, 401, 300);
  XSync(d, False);
  for (int i = 0; i < hold; i++) sleep(1);
  XFreeGC(d, gc);
  XDestroyWindow(d, w);
  XCloseDisplay(d);
  printf("XPAINT-DONE\n");
  return 0;
}
