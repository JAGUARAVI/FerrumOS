/* glxprobe: GLX capability and renderer probe for the nested Xwayland gate.
 *
 * Originally a minimal choose-visual/make-current check.  It now prints the
 * server GLX version/vendor, the X visual list, the server fbconfig list and
 * the client-side choose results before creating a context.  That separates
 * a missing glvnd vendor DSO from an X server with zero GLX configs, which
 * both surface to glxinfo as "couldn't find RGB GLX visual or fbconfig".
 */
#define _GNU_SOURCE
#include <GL/gl.h>
#include <GL/glx.h>
#include <X11/Xlib.h>
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>
#include <dlfcn.h>
#include <string.h>

#ifndef GLX_X_RENDERABLE
#define GLX_X_RENDERABLE 0x8012
#endif
#ifndef GLX_DRAWABLE_TYPE
#define GLX_DRAWABLE_TYPE 0x8010
#endif
#ifndef GLX_RENDER_TYPE
#define GLX_RENDER_TYPE 0x8011
#endif
#ifndef GLX_VISUAL_ID
#define GLX_VISUAL_ID 0x800B
#endif
#ifndef GLX_X_VISUAL_TYPE
#define GLX_X_VISUAL_TYPE 0x8013
#endif

static void print_fbconfig(Display *d, GLXFBConfig c, int i) {
  int vid = 0, rt = 0, dt = 0, xr = 0, db = 0, r = 0, g = 0, b = 0, a = 0;
  int vt = 0;
  glXGetFBConfigAttrib(d, c, GLX_VISUAL_ID, &vid);
  glXGetFBConfigAttrib(d, c, GLX_RENDER_TYPE, &rt);
  glXGetFBConfigAttrib(d, c, GLX_DRAWABLE_TYPE, &dt);
  glXGetFBConfigAttrib(d, c, GLX_X_RENDERABLE, &xr);
  glXGetFBConfigAttrib(d, c, GLX_DOUBLEBUFFER, &db);
  glXGetFBConfigAttrib(d, c, GLX_RED_SIZE, &r);
  glXGetFBConfigAttrib(d, c, GLX_GREEN_SIZE, &g);
  glXGetFBConfigAttrib(d, c, GLX_BLUE_SIZE, &b);
  glXGetFBConfigAttrib(d, c, GLX_ALPHA_SIZE, &a);
  glXGetFBConfigAttrib(d, c, GLX_X_VISUAL_TYPE, &vt);
  printf("GLXPROBE-FBCONFIG[%d] visual=0x%x rt=0x%x dt=0x%x xrender=%d "
         "double=%d rgba=%d/%d/%d/%d vtype=0x%x\n",
         i, vid, rt, dt, xr, db, r, g, b, a, vt);
}

int main(void) {
  setvbuf(stdout, NULL, _IONBF, 0);
  Display *d = XOpenDisplay(NULL);
  if (!d) {
    printf("GLXPROBE-XOPEN-FAIL\n");
    return 1;
  }
  int screen = DefaultScreen(d);
  printf("GLXPROBE-DISPLAY %s screen=%d\n", DisplayString(d), screen);

  int glx_major = 0, glx_minor = 0;
  Bool have = glXQueryVersion(d, &glx_major, &glx_minor);
  printf("GLXPROBE-VERSION %s %d.%d\n", have ? "ok" : "fail",
         glx_major, glx_minor);
  const char *vendor = glXQueryServerString(d, screen, GLX_VENDOR);
  const char *sver = glXQueryServerString(d, screen, GLX_VERSION);
  const char *exts = glXQueryServerString(d, screen, GLX_EXTENSIONS);
  printf("GLXPROBE-SERVER vendor=%s version=%s\n",
         vendor ? vendor : "(null)", sver ? sver : "(null)");
  printf("GLXPROBE-EXTENSIONS %s\n", exts ? exts : "(null)");

  /* X visuals are what a GLX visual must attach to. */
  XVisualInfo tmpl;
  tmpl.screen = screen;
  int nvis = 0;
  XVisualInfo *vis = XGetVisualInfo(d, VisualScreenMask, &tmpl, &nvis);
  printf("GLXPROBE-XVISUALS n=%d\n", nvis);
  for (int i = 0; vis && i < nvis && i < 12; i++) {
    printf("GLXPROBE-XVISUAL[%d] id=0x%lx depth=%d class=%d\n",
           i, vis[i].visualid, vis[i].depth, vis[i].class);
  }
  if (vis) XFree(vis);

  /* Server fbconfigs are what GlxChooseFBConfig/glxinfo consume. */
  int nfb = 0;
  GLXFBConfig *fb = glXGetFBConfigs(d, screen, &nfb);
  printf("GLXPROBE-FBCONFIGS n=%d\n", nfb);
  for (int i = 0; fb && i < nfb && i < 12; i++)
    print_fbconfig(d, fb[i], i);
  if (fb) XFree(fb);

  int fb_attrs[] = {
      GLX_X_RENDERABLE, True,
      GLX_DRAWABLE_TYPE, GLX_WINDOW_BIT,
      GLX_RENDER_TYPE, GLX_RGBA_BIT,
      GLX_RED_SIZE, 8, GLX_GREEN_SIZE, 8, GLX_BLUE_SIZE, 8,
      None};
  int nchosen = 0;
  GLXFBConfig *chosen = glXChooseFBConfig(d, screen, fb_attrs, &nchosen);
  printf("GLXPROBE-CHOOSE-FBCONFIGS n=%d\n", nchosen);
  if (chosen) {
    if (nchosen > 0) print_fbconfig(d, chosen[0], 0);
    XFree(chosen);
  }

  int attrs[] = {GLX_RGBA, GLX_DOUBLEBUFFER,
                 GLX_RED_SIZE, 8, GLX_GREEN_SIZE, 8, GLX_BLUE_SIZE, 8,
                 None};
  XVisualInfo *vi = glXChooseVisual(d, screen, attrs);
  printf("GLXPROBE-VISUAL %s\n", vi ? "ok" : "null");
  if (!vi) {
    XCloseDisplay(d);
    printf("GLXPROBE-FAIL no-visual\n");
    return 2;
  }
  printf("GLXPROBE-VISUAL-INFO id=0x%lx depth=%d class=%d\n",
         vi->visualid, vi->depth, vi->class);
  GLXContext ctx = glXCreateContext(d, vi, NULL, True);
  printf("GLXPROBE-CTX %s\n", ctx ? "ok" : "null");
  if (!ctx) {
    XFree(vi);
    XCloseDisplay(d);
    printf("GLXPROBE-FAIL no-context\n");
    return 3;
  }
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
  printf("GLXPROBE-CURRENT %s\n", cur ? "ok" : "fail");
  /* glvnd loads the vendor DSO (libGLX_mesa.so.0) inside this process after
   * a successful direct context.  Probe the mappings of the running process
   * itself: this proves the same client that reports renderer=virgl also
   * executed Mesa's GLX vendor, without LD_DEBUG (whose per-DSO tracing is
   * far too slow under TCG). */
  {
    FILE *m = fopen("/proc/self/maps", "r");
    char line[512];
    int mesa = 0, gallium = 0;
    while (m && fgets(line, sizeof line, m)) {
      if (strstr(line, "libGLX_mesa")) mesa++;
      if (strstr(line, "libgallium")) gallium++;
    }
    if (m) fclose(m);
    printf("GLXPROBE-VENDOR libGLX_mesa=%d libgallium=%d %s\n", mesa, gallium,
           mesa > 0 ? "loaded" : "absent");
  }
  const char *ver = (const char *)glGetString(GL_VERSION);
  const char *ren = (const char *)glGetString(GL_RENDERER);
  printf("GLXPROBE-GL version=%s renderer=%s\n",
         ver ? ver : "(null)", ren ? ren : "(null)");
  /* Paint a known frame so QMP can prove a real GLX client, not only info. */
  if (cur) {
    glViewport(0, 0, 320, 240);
    glClearColor(0.1f, 0.2f, 0.9f, 1.0f);
    glClear(GL_COLOR_BUFFER_BIT);
    glFinish();
    glXSwapBuffers(d, w);
    printf("GLXPROBE-CLEAR glerror=0x%x\n", glGetError());
    sleep(3);
  }
  glXMakeCurrent(d, None, NULL);
  glXDestroyContext(d, ctx);
  XDestroyWindow(d, w);
  XFree(vi);
  XCloseDisplay(d);
  printf("GLXPROBE-DONE\n");
  return 0;
}
