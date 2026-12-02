/* eglprobe: exercise Mesa's EGL Xlib path, which is what mutter's nested
 * renderer uses whenever it runs as a Wayland compositor
 * (meta-renderer-x11.c:get_x11_cogl_winsys_vtable).  GLX success does not
 * prove this path works: EGL initialises through DRI3/DRI2 or swrast.
 * Each step prints before the call so a hang names the exact EGL call.
 */
#define _GNU_SOURCE
#include <EGL/egl.h>
#include <GL/gl.h>
#include <X11/Xlib.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

int main(void) {
  setvbuf(stdout, NULL, _IONBF, 0);
  Display *d = XOpenDisplay(NULL);
  if (!d) { printf("EGLPROBE-XOPEN-FAIL\n"); return 1; }
  printf("EGLPROBE-DISPLAY %s\n", DisplayString(d));
  Window root = DefaultRootWindow(d);
  XSetWindowAttributes swa;
  swa.event_mask = ExposureMask;
  Window w = XCreateWindow(d, root, 0, 0, 320, 240, 0, CopyFromParent,
                           InputOutput, CopyFromParent, CWEventMask, &swa);
  XMapWindow(d, w);
  XSync(d, False);
  printf("EGLPROBE-WINDOW 0x%lx\n", (unsigned long)w);

  EGLDisplay ed = eglGetDisplay((EGLNativeDisplayType)d);
  if (ed == EGL_NO_DISPLAY) {
    printf("EGLPROBE-DISPLAY-FAIL native err=0x%x\n", eglGetError());
    ed = eglGetDisplay(EGL_DEFAULT_DISPLAY);
  }
  printf("EGLPROBE-EGLDISPLAY %p\n", (void *)ed);
  if (ed == EGL_NO_DISPLAY) { printf("EGLPROBE-NO-DISPLAY\n"); return 2; }

  EGLint major = 0, minor = 0;
  printf("EGLPROBE-INIT\n");
  if (!eglInitialize(ed, &major, &minor)) {
    printf("EGLPROBE-INIT-FAIL err=0x%x\n", eglGetError());
    return 3;
  }
  printf("EGLPROBE-VERSION %d.%d vendor=%s\n", major, minor,
         eglQueryString(ed, EGL_VENDOR));

  const EGLint cfg_attrs[] = {
    EGL_SURFACE_TYPE, EGL_WINDOW_BIT,
    EGL_RENDERABLE_TYPE, EGL_OPENGL_BIT,
    EGL_RED_SIZE, 8, EGL_GREEN_SIZE, 8, EGL_BLUE_SIZE, 8,
    EGL_ALPHA_SIZE, 8, EGL_DEPTH_SIZE, 24,
    EGL_NONE
  };
  EGLConfig cfg = NULL;
  EGLint n = 0;
  if (!eglChooseConfig(ed, cfg_attrs, &cfg, 1, &n) || n < 1) {
    printf("EGLPROBE-CONFIG-FAIL n=%d err=0x%x\n", n, eglGetError());
    return 4;
  }
  printf("EGLPROBE-CONFIG ok\n");

  EGLSurface surf = eglCreateWindowSurface(ed, cfg, (EGLNativeWindowType)w, NULL);
  printf("EGLPROBE-SURFACE %s\n", surf != EGL_NO_SURFACE ? "ok" : "fail");
  if (surf == EGL_NO_SURFACE) {
    printf("EGLPROBE-SURFACE-FAIL err=0x%x\n", eglGetError());
    return 5;
  }

  eglBindAPI(EGL_OPENGL_API);
  EGLContext ctx = eglCreateContext(ed, cfg, EGL_NO_CONTEXT, NULL);
  printf("EGLPROBE-CONTEXT %s\n", ctx != EGL_NO_CONTEXT ? "ok" : "fail");
  if (ctx == EGL_NO_CONTEXT) {
    printf("EGLPROBE-CONTEXT-FAIL err=0x%x\n", eglGetError());
    return 6;
  }
  printf("EGLPROBE-MAKE-CURRENT\n");
  if (!eglMakeCurrent(ed, surf, surf, ctx)) {
    printf("EGLPROBE-CURRENT-FAIL err=0x%x\n", eglGetError());
    return 7;
  }
  printf("EGLPROBE-GL vendor=%s renderer=%s version=%s\n",
         (const char *)glGetString(GL_VENDOR),
         (const char *)glGetString(GL_RENDERER),
         (const char *)glGetString(GL_VERSION));
  /* Prove this is a rendering context when the caller asks for the GPU
   * pixel probe.  The softpipe/2D lane must not clear through the staged
   * LLVM stub (Xwayland may select llvmpipe and crash), so the draw/read is
   * opt-in and only set for the virgl probe path. */
  if (getenv("FERRUM_EGLPROBE_RENDER") != NULL) {
    glViewport(0, 0, 320, 240);
    glClearColor(1.0f, 0.0f, 0.0f, 1.0f);
    glClear(GL_COLOR_BUFFER_BIT);
    glFinish();
    GLenum glerr = glGetError();
    unsigned char px[4] = {0, 0, 0, 0};
    glReadPixels(160, 120, 1, 1, GL_RGBA, GL_UNSIGNED_BYTE, px);
    printf("EGLPROBE-PIXEL rgba=%u,%u,%u,%u glerr=0x%x %s\n",
           px[0], px[1], px[2], px[3], glerr,
           (px[0] > 200 && px[1] < 40 && px[2] < 40) ? "OK" : "BAD");
    glReadBuffer(GL_FRONT);
    unsigned char fp[4] = {0, 0, 0, 0};
    glReadPixels(160, 120, 1, 1, GL_RGBA, GL_UNSIGNED_BYTE, fp);
    printf("EGLPROBE-FRONT rgba=%u,%u,%u,%u glerr=0x%x\n",
           fp[0], fp[1], fp[2], fp[3], glGetError());
  }
  eglMakeCurrent(ed, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT);
  eglDestroyContext(ed, ctx);
  eglDestroySurface(ed, surf);
  eglTerminate(ed);
  XDestroyWindow(d, w);
  XCloseDisplay(d);
  printf("EGLPROBE-DONE\n");
  return 0;
}
