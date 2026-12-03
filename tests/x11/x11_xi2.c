/*
 * x11-xi2: subscribe to XInput2 raw events on the root window.
 *
 * The server-side interpreter is Xwayland's real XInput2 implementation.
 * This client proves that pointer motion, button presses and key presses
 * arriving through wl_seat produce XI_RawMotion/XI_RawButtonPress/
 * XI_RawKeyPress events, including the deviceid/detail fields.
 */
#include <X11/Xlib.h>
#include <X11/extensions/XInput2.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/select.h>
#include <time.h>
#include <unistd.h>

int main(int argc, char **argv)
{
    int limit_s = argc > 1 ? atoi(argv[1]) : 900;
    const char *stop = argc > 2 ? argv[2] : "/tmp/xi2-stop";
    Display *d = XOpenDisplay(NULL);
    if (!d) {
        fprintf(stderr, "X11-XI2-FAIL XOpenDisplay\n");
        return 1;
    }
    int opcode, event, error;
    if (!XQueryExtension(d, "XInputExtension", &opcode, &event, &error)) {
        fprintf(stderr, "X11-XI2-FAIL no XInputExtension\n");
        return 2;
    }
    int maj = 2, min = 2;
    int rc = XIQueryVersion(d, &maj, &min);
    if (rc != Success) {
        fprintf(stderr, "X11-XI2-FAIL XIQueryVersion rc=%d\n", rc);
        return 3;
    }
    int ndev = 0;
    XIDeviceInfo *info = XIQueryDevice(d, XIAllDevices, &ndev);
    if (info)
        XIFreeDeviceInfo(info);

    unsigned char bits[XIMaskLen(XI_LASTEVENT)];
    memset(bits, 0, sizeof bits);
    XISetMask(bits, XI_RawKeyPress);
    XISetMask(bits, XI_RawKeyRelease);
    XISetMask(bits, XI_RawButtonPress);
    XISetMask(bits, XI_RawButtonRelease);
    XISetMask(bits, XI_RawMotion);
    XIEventMask mask;
    mask.deviceid = XIAllMasterDevices;
    mask.mask_len = (int)sizeof bits;
    mask.mask = bits;
    if (XISelectEvents(d, DefaultRootWindow(d), &mask, 1) != Success) {
        fprintf(stderr, "X11-XI2-FAIL XISelectEvents\n");
        return 4;
    }
    XSync(d, False);
    printf("X11-XI2-READY opcode=%d version=%d.%d devices=%d stop=%s\n",
           opcode, maj, min, ndev, stop);
    fflush(stdout);
    time_t end = time(NULL) + limit_s;
    for (;;) {
        if (access(stop, F_OK) == 0) {
            printf("X11-XI2-STOP pid=%d\n", (int)getpid());
            fflush(stdout);
            XCloseDisplay(d);
            return 0;
        }
        if (time(NULL) >= end) {
            printf("X11-XI2-TIMEOUT\n");
            fflush(stdout);
            return 6;
        }
        while (!XPending(d)) {
            int fd = ConnectionNumber(d);
            fd_set rf;
            struct timeval tv = { 0, 250000 };
            FD_ZERO(&rf);
            FD_SET(fd, &rf);
            select(fd + 1, &rf, NULL, NULL, &tv);
            if (access(stop, F_OK) == 0)
                break;
            if (time(NULL) >= end) {
                printf("X11-XI2-TIMEOUT\n");
                fflush(stdout);
                return 6;
            }
        }
        /* The stop file can end the select loop while no XI2 event is
         * pending.  XNextEvent would then block forever and the supervisor
         * would never report the client exit; re-check before reading. */
        if (access(stop, F_OK) == 0) {
            printf("X11-XI2-STOP pid=%d\n", (int)getpid());
            fflush(stdout);
            XCloseDisplay(d);
            return 0;
        }
        XEvent ev;
        XNextEvent(d, &ev);
        if (ev.type != GenericEvent || ev.xcookie.extension != opcode)
            continue;
        if (!XGetEventData(d, &ev.xcookie)) {
            printf("X11-XI2-BAD-EVENT\n");
            fflush(stdout);
            continue;
        }
        int type = ev.xcookie.evtype;
        const char *kind = type == XI_RawMotion ? "motion" :
                           type == XI_RawButtonPress ? "button-press" :
                           type == XI_RawButtonRelease ? "button-release" :
                           type == XI_RawKeyPress ? "key-press" :
                           type == XI_RawKeyRelease ? "key-release" : "other";
        int detail = 0;
        if (type == XI_RawButtonPress || type == XI_RawButtonRelease ||
            type == XI_RawKeyPress || type == XI_RawKeyRelease)
            detail = ((XIRawEvent *)ev.xcookie.data)->detail;
        printf("X11-XI2-RAW kind=%s type=%d detail=%d source=%d\n",
               kind, type, detail,
               ((XIRawEvent *)ev.xcookie.data)->sourceid);
        fflush(stdout);
        XFreeEventData(d, &ev.xcookie);
    }
}
