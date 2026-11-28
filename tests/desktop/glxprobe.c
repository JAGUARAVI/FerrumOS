/* glxprobe: minimal GLX client for the nested Xwayland gate.
 * Prints display, chosen visual, context, make-current and GL strings so a
 * hang/failure in mutter's X11 renderer can be attributed to GLX itself. */
#define _GNU_SOURCE
#include <GL/gl.h>
#include <GL/glx.h>
#include <X11/Xlib.h>
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>

int main(void) {
  Display *d = XOpenDisplay(NULL);
  if (!d) { printf("GLXPROBE-XOPEN-FAIL\n"); return 1; }
  printf("GLXPROBE-DISPLAY %s\n", DisplayString(d)); fflush(stdout);
  int attrs[] = {GLX_RGBA, GLX_DOUBLEBUFFER,
                 GLX_RED_SIZE, 8, GLX_GREEN_SIZE, 8, GLX_BLUE_SIZE, 8,
                 None};
  XVisualInfo *vi = glXChooseVisual(d, DefaultScreen(d), attrs);
  printf("GLXPROBE-VISUAL %s\n", vi ? "ok" : "null"); fflush(stdout);
  if (!vi) { XCloseDisplay(d); return 2; }
  GLXContext ctx = glXCreateContext(d, vi, NULL, True);
  printf("GLXPROBE-CTX %s\n", ctx ? "ok" : "null"); fflush(stdout);
  if (!ctx) { XFree(vi); XCloseDisplay(d); return 3; }
  Window root = RootWindow(d, vi->screen);
  XSetWindowAttributes swa;
  swa.colormap = XCreateColormap(d, root, vi->visual, AllocNone);
  swa.border_pixel = 0;
  Window w = XCreateWindow(d, root, 0, 0, 320, 240, 0, vi->depth,
                           InputOutput, vi->visual,
                           CWColormap | CWBorderPixel, &swa);
  XMapWindow(d, w);
  XSync(d, False);
  Bool cur = glXMakeCurrent(d, w, ctx);
  printf("GLXPROBE-CURRENT %s\n", cur ? "ok" : "fail"); fflush(stdout);
  const char *ver = (const char *)glGetString(GL_VERSION);
  const char *ren = (const char *)glGetString(GL_RENDERER);
  printf("GLXPROBE-GL version=%s renderer=%s\n",
         ver ? ver : "(null)", ren ? ren : "(null)"); fflush(stdout);
  glXMakeCurrent(d, None, NULL);
  glXDestroyContext(d, ctx);
  XDestroyWindow(d, w);
  XFree(vi);
  XCloseDisplay(d);
  printf("GLXPROBE-DONE\n");
  return 0;
}
