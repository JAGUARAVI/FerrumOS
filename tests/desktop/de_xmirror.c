/*
 * de-xmirror: present a real X server root window inside the FerrumOS
 * Wayland compositor and forward the compositor's input into X11.
 *
 * This is the display bridge for the GNOME X11 session: Xvfb owns the real
 * X11 screen, gnome-session/gnome-shell draw into it, and this client copies
 * the root window into a wl_shm buffer on the session compositor.  It is a
 * real X11 client (XGetImage/XTEST) and a real Wayland client; it does not
 * synthesize desktop pixels.
 *
 * Usage: de-xmirror DISPLAY WIDTH HEIGHT
 *   e.g. de-xmirror :99 1024 768
 *
 * Exit: Ctrl+Alt+Q sends SIGTERM to the parent session script and exits.
 */

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <time.h>
#include <unistd.h>

#include <X11/Xlib.h>
#include <X11/Xutil.h>
#include <X11/extensions/XTest.h>

#include <wayland-client.h>
#include "xdg-shell-client-protocol.h"

#define MAX_BUFFERS 2
#define REFRESH_MS 80

struct buffer {
    struct wl_buffer *wl;
    void *data;
    size_t size;
    int busy;
};

struct state {
    struct wl_display *display;
    struct wl_registry *registry;
    struct wl_compositor *compositor;
    struct wl_shm *shm;
    struct xdg_wm_base *wm_base;
    struct wl_seat *seat;
    struct wl_keyboard *keyboard;
    struct wl_pointer *pointer;
    struct wl_surface *surface;
    struct xdg_surface *xdg_surface;
    struct xdg_toplevel *toplevel;

    struct buffer buffers[MAX_BUFFERS];
    int nbuf;
    int next;

    Display *x;
    Window root;
    int width, height;
    int xfd;

    int ctrl, alt, shift, super;
    int quit;
    int configured;
    int pointer_x, pointer_y;
    int pointer_inside;
    uint32_t button_state;

    uint8_t *frame;
    size_t frame_size;
};

static void die(const char *what) {
    fprintf(stderr, "de-xmirror: %s: %s\n", what, strerror(errno));
    exit(1);
}

static int create_shm_file(size_t size) {
    int fd = -1;
#ifdef SYS_memfd_create
    fd = (int)syscall(SYS_memfd_create, "de-xmirror", 1 /* MFD_CLOEXEC */);
#endif
    if (fd < 0) {
        char name[64];
        snprintf(name, sizeof name, "/de-xmirror-%d", (int)getpid());
        fd = shm_open(name, O_RDWR | O_CREAT | O_EXCL, 0600);
        if (fd >= 0)
            shm_unlink(name);
    }
    if (fd < 0)
        return -1;
    if (ftruncate(fd, (off_t)size) != 0) {
        close(fd);
        return -1;
    }
    return fd;
}

static void buffer_release(void *data, struct wl_buffer *wl_buffer) {
    struct buffer *b = data;
    (void)wl_buffer;
    b->busy = 0;
}

static const struct wl_buffer_listener buffer_listener = {
    .release = buffer_release,
};

static int make_buffer(struct state *s, struct buffer *b) {
    size_t stride = (size_t)s->width * 4;
    size_t size = stride * (size_t)s->height;
    int fd = create_shm_file(size);
    if (fd < 0)
        return -1;
    void *data = mmap(NULL, size, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (data == MAP_FAILED) {
        close(fd);
        return -1;
    }
    struct wl_shm_pool *pool = wl_shm_create_pool(s->shm, fd, (int32_t)size);
    b->wl = wl_shm_pool_create_buffer(pool, 0, s->width, s->height,
                                      (int32_t)stride, WL_SHM_FORMAT_ARGB8888);
    wl_shm_pool_destroy(pool);
    close(fd);
    if (!b->wl) {
        munmap(data, size);
        return -1;
    }
    b->data = data;
    b->size = size;
    b->busy = 0;
    wl_buffer_add_listener(b->wl, &buffer_listener, b);
    return 0;
}

static struct buffer *free_buffer(struct state *s) {
    for (int i = 0; i < s->nbuf; i++) {
        struct buffer *b = &s->buffers[(s->next + i) % s->nbuf];
        if (!b->busy) {
            s->next = (s->next + i + 1) % s->nbuf;
            return b;
        }
    }
    return NULL;
}

static uint32_t xpixel_to_argb(uint32_t p, Visual *visual) {
    uint32_t r = (p & visual->red_mask) >> 16;
    uint32_t g = (p & visual->green_mask) >> 8;
    uint32_t b = (p & visual->blue_mask);
    return 0xff000000u | (r << 16) | (g << 8) | b;
}

static void draw_cursor(struct state *s) {
    if (!s->pointer_inside)
        return;
    int x = s->pointer_x, y = s->pointer_y;
    for (int dy = 0; dy < 16; dy++) {
        int py = y + dy;
        if (py < 0 || py >= s->height)
            continue;
        for (int dx = 0; dx < 12; dx++) {
            int px = x + dx;
            if (px < 0 || px >= s->width)
                continue;
            int inside = dx <= 1 || dy <= 1 || (dx + dy) < 14;
            if (!inside)
                continue;
            uint32_t *row = (uint32_t *)(s->frame + (size_t)py * s->width * 4);
            row[px] = (dx == 0 || dy == 0) ? 0xff000000u : 0xffffffffu;
        }
    }
}

static int capture_x(struct state *s) {
    XImage *img = XGetImage(s->x, s->root, 0, 0, s->width, s->height,
                            AllPlanes, ZPixmap);
    if (!img)
        return -1;
    Visual *visual = DefaultVisual(s->x, DefaultScreen(s->x));
    uint32_t *dst = (uint32_t *)s->frame;
    if (img->bits_per_pixel == 32 && img->red_mask == 0xff0000 &&
        img->green_mask == 0xff00 && img->blue_mask == 0xff) {
        for (int y = 0; y < s->height; y++) {
            uint32_t *src = (uint32_t *)(img->data + (size_t)y * img->bytes_per_line);
            for (int x = 0; x < s->width; x++)
                dst[(size_t)y * s->width + x] = src[x] | 0xff000000u;
        }
    } else {
        for (int y = 0; y < s->height; y++) {
            for (int x = 0; x < s->width; x++) {
                uint32_t p = (uint32_t)XGetPixel(img, x, y);
                dst[(size_t)y * s->width + x] = xpixel_to_argb(p, visual);
            }
        }
    }
    XDestroyImage(img);
    draw_cursor(s);
    return 0;
}

static void commit_frame(struct state *s) {
    if (!s->configured || !s->surface)
        return;
    if (capture_x(s) != 0)
        return;
    struct buffer *b = free_buffer(s);
    if (!b)
        return;
    memcpy(b->data, s->frame, s->frame_size);
    b->busy = 1;
    wl_surface_attach(s->surface, b->wl, 0, 0);
    wl_surface_damage_buffer(s->surface, 0, 0, s->width, s->height);
    wl_surface_commit(s->surface);
}

/* ---- xdg-shell ---------------------------------------------------------- */

static void wm_ping(void *data, struct xdg_wm_base *wm, uint32_t serial) {
    (void)data;
    xdg_wm_base_pong(wm, serial);
}

static const struct xdg_wm_base_listener wm_listener = { .ping = wm_ping };

static void xdg_surface_configure(void *data, struct xdg_surface *xs, uint32_t serial) {
    struct state *s = data;
    xdg_surface_ack_configure(xs, serial);
    s->configured = 1;
    commit_frame(s);
}

static const struct xdg_surface_listener xdg_surface_listener = {
    .configure = xdg_surface_configure,
};

static void toplevel_configure(void *data, struct xdg_toplevel *t, int32_t w,
                               int32_t h, struct wl_array *states) {
    (void)data; (void)t; (void)w; (void)h; (void)states;
}

static void toplevel_close(void *data, struct xdg_toplevel *t) {
    (void)t;
    struct state *s = data;
    s->quit = 1;
}

static void toplevel_bounds(void *data, struct xdg_toplevel *t, int32_t w, int32_t h) {
    (void)data; (void)t; (void)w; (void)h;
}

static void toplevel_capabilities(void *data, struct xdg_toplevel *t, struct wl_array *caps) {
    (void)data; (void)t; (void)caps;
}

static const struct xdg_toplevel_listener toplevel_listener = {
    .configure = toplevel_configure,
    .close = toplevel_close,
    .configure_bounds = toplevel_bounds,
    .wm_capabilities = toplevel_capabilities,
};

/* ---- input -------------------------------------------------------------- */

static int xtest_key(struct state *s, uint32_t key, int pressed) {
    /* Linux evdev keycodes are X keycodes - 8. */
    int code = (int)key + 8;
    if (code < 8 || code > 255)
        return -1;
    XTestFakeKeyEvent(s->x, (unsigned)code, pressed ? True : False, CurrentTime);
    return 0;
}

static void keyboard_keymap(void *data, struct wl_keyboard *kb, uint32_t format,
                            int32_t fd, uint32_t size) {
    (void)data; (void)kb; (void)format; (void)size;
    if (fd >= 0)
        close(fd);
}

static void keyboard_enter(void *data, struct wl_keyboard *kb, uint32_t serial,
                           struct wl_surface *surface, struct wl_array *keys) {
    (void)data; (void)kb; (void)serial; (void)surface; (void)keys;
}

static void keyboard_leave(void *data, struct wl_keyboard *kb, uint32_t serial,
                           struct wl_surface *surface) {
    (void)data; (void)kb; (void)serial; (void)surface;
}

static void keyboard_key(void *data, struct wl_keyboard *kb, uint32_t serial,
                         uint32_t time, uint32_t key, uint32_t state) {
    (void)kb; (void)serial; (void)time;
    struct state *s = data;
    int pressed = state == WL_KEYBOARD_KEY_STATE_PRESSED;
    if (key == 29) s->ctrl = pressed;
    else if (key == 56) s->alt = pressed;
    else if (key == 42 || key == 54) s->shift = pressed;
    else if (key == 125 || key == 126) s->super = pressed;
    if (pressed && key == 16 && s->ctrl && s->alt) {
        fprintf(stderr, "de-xmirror: quit chord\n");
        fflush(stderr);
        s->quit = 1;
        return;
    }
    xtest_key(s, key, pressed);
    XFlush(s->x);
}

static void keyboard_modifiers(void *data, struct wl_keyboard *kb, uint32_t serial,
                               uint32_t depressed, uint32_t latched,
                               uint32_t locked, uint32_t group) {
    (void)data; (void)kb; (void)serial; (void)depressed; (void)latched;
    (void)locked; (void)group;
}

static void keyboard_repeat(void *data, struct wl_keyboard *kb, int32_t rate, int32_t delay) {
    (void)data; (void)kb; (void)rate; (void)delay;
}

static const struct wl_keyboard_listener keyboard_listener = {
    .keymap = keyboard_keymap,
    .enter = keyboard_enter,
    .leave = keyboard_leave,
    .key = keyboard_key,
    .modifiers = keyboard_modifiers,
    .repeat_info = keyboard_repeat,
};

static int x_button(uint32_t button) {
    switch (button) {
    case 0x110: return 1; /* BTN_LEFT */
    case 0x111: return 3; /* BTN_RIGHT */
    case 0x112: return 2; /* BTN_MIDDLE */
    case 0x113: return 4;
    case 0x114: return 5;
    default: return 1;
    }
}

static void pointer_enter(void *data, struct wl_pointer *p, uint32_t serial,
                          struct wl_surface *surface, wl_fixed_t sx, wl_fixed_t sy) {
    (void)p; (void)serial; (void)surface;
    struct state *s = data;
    s->pointer_inside = 1;
    s->pointer_x = wl_fixed_to_int(sx);
    s->pointer_y = wl_fixed_to_int(sy);
}

static void pointer_leave(void *data, struct wl_pointer *p, uint32_t serial,
                          struct wl_surface *surface) {
    (void)p; (void)serial; (void)surface;
    struct state *s = data;
    s->pointer_inside = 0;
}

static void pointer_motion(void *data, struct wl_pointer *p, uint32_t time,
                           wl_fixed_t sx, wl_fixed_t sy) {
    (void)p; (void)time;
    struct state *s = data;
    s->pointer_x = wl_fixed_to_int(sx);
    s->pointer_y = wl_fixed_to_int(sy);
    XTestFakeMotionEvent(s->x, 0, s->pointer_x, s->pointer_y, CurrentTime);
    XFlush(s->x);
}

static void pointer_button(void *data, struct wl_pointer *p, uint32_t serial,
                           uint32_t time, uint32_t button, uint32_t state) {
    (void)p; (void)serial; (void)time;
    struct state *s = data;
    int pressed = state == WL_POINTER_BUTTON_STATE_PRESSED;
    XTestFakeButtonEvent(s->x, x_button(button), pressed ? True : False, CurrentTime);
    if (pressed)
        s->button_state |= 1u << (button & 31);
    else
        s->button_state &= ~(1u << (button & 31));
    XFlush(s->x);
}

static void pointer_axis(void *data, struct wl_pointer *p, uint32_t time,
                         uint32_t axis, wl_fixed_t value) {
    (void)p; (void)time; (void)axis;
    struct state *s = data;
    int steps = (int)(wl_fixed_to_double(value) / 15.0);
    if (steps == 0)
        steps = value > 0 ? 1 : -1;
    int button = steps > 0 ? 5 : 4;
    for (int i = 0; i < abs(steps); i++) {
        XTestFakeButtonEvent(s->x, button, True, CurrentTime);
        XTestFakeButtonEvent(s->x, button, False, CurrentTime);
    }
    XFlush(s->x);
}

static void pointer_frame(void *data, struct wl_pointer *p) { (void)data; (void)p; }

static void pointer_axis_source(void *data, struct wl_pointer *p, uint32_t source) {
    (void)data; (void)p; (void)source;
}

static void pointer_axis_stop(void *data, struct wl_pointer *p, uint32_t time, uint32_t axis) {
    (void)data; (void)p; (void)time; (void)axis;
}

static void pointer_axis_discrete(void *data, struct wl_pointer *p, uint32_t axis, int32_t discrete) {
    (void)data; (void)p; (void)axis; (void)discrete;
}

static const struct wl_pointer_listener pointer_listener = {
    .enter = pointer_enter,
    .leave = pointer_leave,
    .motion = pointer_motion,
    .button = pointer_button,
    .axis = pointer_axis,
    .frame = pointer_frame,
    .axis_source = pointer_axis_source,
    .axis_stop = pointer_axis_stop,
    .axis_discrete = pointer_axis_discrete,
};

static void seat_capabilities(void *data, struct wl_seat *seat, uint32_t caps) {
    struct state *s = data;
    if ((caps & WL_SEAT_CAPABILITY_KEYBOARD) && !s->keyboard) {
        s->keyboard = wl_seat_get_keyboard(seat);
        wl_keyboard_add_listener(s->keyboard, &keyboard_listener, s);
    }
    if (!(caps & WL_SEAT_CAPABILITY_KEYBOARD) && s->keyboard) {
        wl_keyboard_destroy(s->keyboard);
        s->keyboard = NULL;
    }
    if ((caps & WL_SEAT_CAPABILITY_POINTER) && !s->pointer) {
        s->pointer = wl_seat_get_pointer(seat);
        wl_pointer_add_listener(s->pointer, &pointer_listener, s);
    }
    if (!(caps & WL_SEAT_CAPABILITY_POINTER) && s->pointer) {
        wl_pointer_destroy(s->pointer);
        s->pointer = NULL;
    }
}

static void seat_name(void *data, struct wl_seat *seat, const char *name) {
    (void)data; (void)seat; (void)name;
}

static const struct wl_seat_listener seat_listener = {
    .capabilities = seat_capabilities,
    .name = seat_name,
};

static void registry_global(void *data, struct wl_registry *reg, uint32_t name,
                            const char *interface, uint32_t version) {
    struct state *s = data;
    if (strcmp(interface, wl_compositor_interface.name) == 0) {
        s->compositor = wl_registry_bind(reg, name, &wl_compositor_interface,
                                         version < 4 ? version : 4);
    } else if (strcmp(interface, wl_shm_interface.name) == 0) {
        s->shm = wl_registry_bind(reg, name, &wl_shm_interface, 1);
    } else if (strcmp(interface, xdg_wm_base_interface.name) == 0) {
        s->wm_base = wl_registry_bind(reg, name, &xdg_wm_base_interface, 1);
        xdg_wm_base_add_listener(s->wm_base, &wm_listener, s);
    } else if (strcmp(interface, wl_seat_interface.name) == 0) {
        s->seat = wl_registry_bind(reg, name, &wl_seat_interface,
                                   version < 5 ? version : 5);
        wl_seat_add_listener(s->seat, &seat_listener, s);
    }
}

static void registry_global_remove(void *data, struct wl_registry *reg, uint32_t name) {
    (void)data; (void)reg; (void)name;
}

static const struct wl_registry_listener registry_listener = {
    .global = registry_global,
    .global_remove = registry_global_remove,
};

/* ---- main --------------------------------------------------------------- */

int main(int argc, char **argv) {
    if (argc != 4) {
        fprintf(stderr, "usage: %s DISPLAY WIDTH HEIGHT\n", argv[0]);
        return 2;
    }
    struct state s;
    memset(&s, 0, sizeof s);
    s.width = atoi(argv[2]);
    s.height = atoi(argv[3]);
    if (s.width < 64 || s.height < 64 || s.width > 4096 || s.height > 4096) {
        fprintf(stderr, "de-xmirror: bad size %dx%d\n", s.width, s.height);
        return 2;
    }

    for (int attempt = 0; attempt < 300; attempt++) {
        s.x = XOpenDisplay(argv[1]);
        if (s.x)
            break;
        struct timeval a, b;
        gettimeofday(&a, NULL);
        do {
            gettimeofday(&b, NULL);
        } while ((b.tv_sec - a.tv_sec) * 1000000L +
                 (b.tv_usec - a.tv_usec) < 100000L);
    }
    if (!s.x) {
        fprintf(stderr, "de-xmirror: cannot open X display %s\n", argv[1]);
        return 1;
    }
    s.root = DefaultRootWindow(s.x);
    s.xfd = ConnectionNumber(s.x);
    {
        int ready = open("/tmp/xmirror-ready", O_WRONLY | O_CREAT | O_TRUNC, 0644);
        if (ready >= 0)
            close(ready);
    }

    s.frame_size = (size_t)s.width * (size_t)s.height * 4;
    s.frame = malloc(s.frame_size);
    if (!s.frame)
        die("malloc frame");

    s.display = wl_display_connect(NULL);
    if (!s.display) {
        fprintf(stderr, "de-xmirror: cannot connect to Wayland display %s\n",
                getenv("WAYLAND_DISPLAY") ? getenv("WAYLAND_DISPLAY") : "(unset)");
        return 1;
    }
    s.registry = wl_display_get_registry(s.display);
    wl_registry_add_listener(s.registry, &registry_listener, &s);
    wl_display_roundtrip(s.display);
    wl_display_roundtrip(s.display);
    if (!s.compositor || !s.shm || !s.wm_base) {
        fprintf(stderr, "de-xmirror: compositor is missing wl_shm/xdg_wm_base\n");
        return 1;
    }

    s.surface = wl_compositor_create_surface(s.compositor);
    s.xdg_surface = xdg_wm_base_get_xdg_surface(s.wm_base, s.surface);
    xdg_surface_add_listener(s.xdg_surface, &xdg_surface_listener, &s);
    s.toplevel = xdg_surface_get_toplevel(s.xdg_surface);
    xdg_toplevel_add_listener(s.toplevel, &toplevel_listener, &s);
    xdg_toplevel_set_title(s.toplevel, "GNOME 46 session (X11) on FerrumOS");
    xdg_toplevel_set_app_id(s.toplevel, "ferrum.xmirror");
    xdg_toplevel_set_min_size(s.toplevel, s.width, s.height);
    xdg_toplevel_set_max_size(s.toplevel, s.width, s.height);
    wl_surface_commit(s.surface);

    for (s.nbuf = 0; s.nbuf < MAX_BUFFERS; s.nbuf++) {
        if (make_buffer(&s, &s.buffers[s.nbuf]) != 0) {
            fprintf(stderr, "de-xmirror: wl_shm buffer failed\n");
            return 1;
        }
    }

    struct pollfd fds[2];
    fds[0].fd = wl_display_get_fd(s.display);
    fds[0].events = POLLIN;
    fds[1].fd = s.xfd;
    fds[1].events = POLLIN;

    fprintf(stderr, "de-xmirror: ready display=%s size=%dx%d\n", argv[1],
            s.width, s.height);
    fflush(stderr);

    uint64_t last = 0;
    while (!s.quit) {
        while (XPending(s.x)) {
            XEvent ev;
            XNextEvent(s.x, &ev);
        }
        if (wl_display_dispatch_pending(s.display) < 0)
            break;
        wl_display_flush(s.display);
        int timeout = REFRESH_MS;
        int n = poll(fds, 2, timeout);
        if (n < 0 && errno != EINTR)
            break;
        if (n > 0 && (fds[0].revents & POLLIN)) {
            if (wl_display_dispatch(s.display) < 0)
                break;
        }
        struct timespec ts;
        clock_gettime(CLOCK_MONOTONIC, &ts);
        uint64_t now = (uint64_t)ts.tv_sec * 1000 + (uint64_t)ts.tv_nsec / 1000000;
        if (now - last >= REFRESH_MS) {
            last = now;
            commit_frame(&s);
            wl_display_flush(s.display);
        }
    }

    fprintf(stderr, "de-xmirror: exiting\n");
    fflush(stderr);
    /* Ask the session script to tear down Xvfb/gnome-session. */
    kill(getppid(), SIGTERM);
    return 0;
}
