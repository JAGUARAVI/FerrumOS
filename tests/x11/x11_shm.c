/*
 * x11-shm: MIT-SHM attach/put/detach with a marker after each cleanup step.
 *
 * The GNOME gate's shmprobe ends silently if a cleanup request hangs; this
 * X11-apps variant reports every step so a stall can be attributed to the
 * server, the kernel SysV SHM path or display close.  One segment is used,
 * and the final _exit avoids re-running client atexit paths after the
 * capability is already proven.
 */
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

static int on_error(Display *d, XErrorEvent *e)
{
    (void)d;
    last_error = e->error_code;
    return 0;
}

int main(void)
{
    setvbuf(stdout, NULL, _IONBF, 0);
    Display *d = XOpenDisplay(NULL);
    if (!d) {
        printf("X11-SHM-FAIL XOpenDisplay\n");
        return 1;
    }
    if (!XShmQueryExtension(d)) {
        printf("X11-SHM-FAIL no MIT-SHM\n");
        return 2;
    }
    XSetErrorHandler(on_error);
    size_t bytes = 256 * 256 * 4;
    int shmid = shmget(IPC_PRIVATE, bytes, IPC_CREAT | 0600);
    if (shmid < 0) {
        printf("X11-SHM-FAIL shmget errno=%d\n", errno);
        return 3;
    }
    char *addr = shmat(shmid, NULL, 0);
    if (addr == (void *)-1) {
        printf("X11-SHM-FAIL shmat errno=%d\n", errno);
        return 4;
    }
    memset(addr, 0x5a, bytes);
    XShmSegmentInfo info;
    memset(&info, 0, sizeof info);
    info.shmid = shmid;
    info.shmaddr = addr;
    info.readOnly = False;
    XImage *img = XShmCreateImage(d, DefaultVisual(d, DefaultScreen(d)), 24,
                                  ZPixmap, addr, &info, 128, 128);
    if (!img) {
        printf("X11-SHM-FAIL image\n");
        return 5;
    }
    XSync(d, False);
    Bool ok = XShmAttach(d, &info);
    XSync(d, False);
    printf("X11-SHM-ATTACH ok=%d xerror=%d\n", ok ? 1 : 0, last_error);
    if (!ok || last_error)
        return 6;
    Pixmap pm = XCreatePixmap(d, DefaultRootWindow(d), 128, 128,
                              DefaultDepth(d, DefaultScreen(d)));
    XShmPutImage(d, pm, DefaultGC(d, DefaultScreen(d)), img,
                 0, 0, 0, 0, 128, 128, False);
    XSync(d, False);
    printf("X11-SHM-PUT xerror=%d\n", last_error);
    XShmDetach(d, &info);
    XSync(d, False);
    printf("X11-SHM-DETACH xerror=%d\n", last_error);
    XFreePixmap(d, pm);
    XDestroyImage(img);
    printf("X11-SHM-IMAGE-FREED\n");
    shmdt(addr);
    printf("X11-SHM-SHMDT\n");
    shmctl(shmid, IPC_RMID, NULL);
    printf("X11-SHM-RMID\n");
    XCloseDisplay(d);
    printf("X11-SHM-DONE\n");
    _exit(0);
}
