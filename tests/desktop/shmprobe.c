/* shmprobe: report whether MIT-SHM attach works against this X server.
 *
 * Mesa's swrast EGL path calls xcb_shm_attach(); when that fails it logs
 * "Failed to attach to x11 shm" and returns without a PutImage fallback, so
 * the window never receives pixels.  This probe prints the X error code and
 * the errno from shmget/shmat.
 */
#define _GNU_SOURCE
#include <X11/Xlib.h>
#include <X11/Xutil.h>
#include <X11/extensions/XShm.h>
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ipc.h>
#include <sys/shm.h>
#include <unistd.h>

static int last_error;
static int on_error(Display *d, XErrorEvent *e) {
  (void)d;
  last_error = e->error_code;
  return 0;
}

int main(void) {
  setvbuf(stdout, NULL, _IONBF, 0);
  Display *d = XOpenDisplay(NULL);
  if (!d) { printf("SHMPROBE-XOPEN-FAIL\n"); return 1; }
  Bool has = XShmQueryExtension(d);
  printf("SHMPROBE-EXT %d\n", has);
  if (!has) { XCloseDisplay(d); return 2; }
  XSetErrorHandler(on_error);

  size_t size = 800 * 600 * 4;
  int shmid = shmget(IPC_PRIVATE, size, IPC_CREAT | 0600);
  printf("SHMPROBE-SHMGET id=%d errno=%d\n", shmid, errno);
  if (shmid < 0) return 3;
  char *addr = shmat(shmid, NULL, 0);
  printf("SHMPROBE-SHMAT addr=%p errno=%d\n", (void *)addr, errno);
  if (addr == (void *)-1) { shmctl(shmid, IPC_RMID, NULL); return 4; }
  memset(addr, 0x5a, size);

  XShmSegmentInfo info;
  memset(&info, 0, sizeof info);
  info.shmid = shmid;
  info.shmaddr = addr;
  info.readOnly = False;
  XImage *img = XShmCreateImage(d, DefaultVisual(d, DefaultScreen(d)), 24,
                                ZPixmap, addr, &info, 800, 600);
  printf("SHMPROBE-IMAGE %s\n", img ? "ok" : "null");
  if (!img) { shmdt(addr); shmctl(shmid, IPC_RMID, NULL); return 5; }

  /* Put into a small offscreen pixmap: the attach/put path is what matters,
   * and drawing to the root or a mapped window perturbs Xwayland's rootless
   * surface state before the nested shell starts. */
  Pixmap pm = XCreatePixmap(d, DefaultRootWindow(d), 64, 64,
                            DefaultDepth(d, DefaultScreen(d)));
  for (int i = 0; i < 3; i++) {
    last_error = 0;
    Bool ok = XShmAttach(d, &info);
    XSync(d, False);
    printf("SHMPROBE-ATTACH n=%d ok=%d xerror=%d\n", i, ok, last_error);
    if (ok && last_error == 0) {
      XShmPutImage(d, pm, DefaultGC(d, DefaultScreen(d)),
                   img, 0, 0, 0, 0, 64, 64, False);
      XSync(d, False);
      printf("SHMPROBE-PUT n=%d xerror=%d\n", i, last_error);
      XShmDetach(d, &info);
      XSync(d, False);
    }
  }
  XFreePixmap(d, pm);
  XDestroyImage(img);
  shmdt(addr);
  shmctl(shmid, IPC_RMID, NULL);
  printf("SHMPROBE-DONE\n");
  XCloseDisplay(d);
  return 0;
}
