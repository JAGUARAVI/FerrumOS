// Real libwayland-client wl_shm/xdg-shell client for the FerrumOS G6 compositor.
// This deliberately uses the standard libwayland-client API and generated
// xdg-shell protocol code, unlike tests/wayland/wl_shm_client.c.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <unistd.h>

#include <wayland-client.h>
#include "xdg-shell-client-protocol.h"

#ifndef SYS_memfd_create
#define SYS_memfd_create 319
#endif
#ifndef MFD_CLOEXEC
#define MFD_CLOEXEC 0x0001U
#endif

#define WIDTH 640
#define HEIGHT 480
#define STRIDE (WIDTH * 4)

struct client {
    struct wl_display *display;
    struct wl_registry *registry;
    struct wl_compositor *compositor;
    struct wl_shm *shm;
    struct xdg_wm_base *wm_base;
    struct wl_surface *surface;
    struct xdg_surface *xdg_surface;
    struct xdg_toplevel *toplevel;
    struct wl_buffer *buffer;
    struct wl_callback *frame_cb;
    void *pixels;
    size_t size;
    int configured;
    int running;
    int released;
    int frame_done;
    int configured_w;
    int configured_h;
};

static void fail(const char *what) {
    fprintf(stderr, "LIBWAYLAND-FAIL %s: %s\n", what, strerror(errno));
    fflush(stderr);
    exit(2);
}

static int memfd_new(void) {
    int fd = (int)syscall(SYS_memfd_create, "ferrum-wl-shm", MFD_CLOEXEC);
    if (fd < 0) {
        fail("memfd_create");
    }
    return fd;
}

static void shm_format(void *data, struct wl_shm *shm, uint32_t format) {
    (void)data;
    (void)shm;
    (void)format;
}

static const struct wl_shm_listener shm_listener = {
    .format = shm_format,
};

static void wm_base_ping(void *data, struct xdg_wm_base *wm_base, uint32_t serial) {
    (void)data;
    xdg_wm_base_pong(wm_base, serial);
}

static const struct xdg_wm_base_listener wm_base_listener = {
    .ping = wm_base_ping,
};

static void xdg_surface_configure(void *data, struct xdg_surface *surface,
                                  uint32_t serial) {
    struct client *c = data;
    xdg_surface_ack_configure(surface, serial);
    c->configured = 1;
}

static const struct xdg_surface_listener xdg_surface_listener = {
    .configure = xdg_surface_configure,
};

static void toplevel_configure(void *data, struct xdg_toplevel *toplevel,
                               int32_t width, int32_t height,
                               struct wl_array *states) {
    struct client *c = data;
    (void)toplevel;
    (void)states;
    c->configured_w = width;
    c->configured_h = height;
}

static void toplevel_close(void *data, struct xdg_toplevel *toplevel) {
    struct client *c = data;
    (void)toplevel;
    c->running = 0;
}

static void toplevel_bounds(void *data, struct xdg_toplevel *toplevel,
                            int32_t width, int32_t height) {
    (void)data;
    (void)toplevel;
    (void)width;
    (void)height;
}

static void toplevel_caps(void *data, struct xdg_toplevel *toplevel,
                          struct wl_array *capabilities) {
    (void)data;
    (void)toplevel;
    (void)capabilities;
}

static const struct xdg_toplevel_listener toplevel_listener = {
    .configure = toplevel_configure,
    .close = toplevel_close,
    .configure_bounds = toplevel_bounds,
    .wm_capabilities = toplevel_caps,
};

static void registry_global(void *data, struct wl_registry *registry,
                            uint32_t name, const char *interface,
                            uint32_t version) {
    struct client *c = data;
    if (strcmp(interface, wl_compositor_interface.name) == 0) {
        c->compositor = wl_registry_bind(registry, name, &wl_compositor_interface,
                                         version < 4 ? version : 4);
    } else if (strcmp(interface, wl_shm_interface.name) == 0) {
        c->shm = wl_registry_bind(registry, name, &wl_shm_interface, 1);
    } else if (strcmp(interface, xdg_wm_base_interface.name) == 0) {
        c->wm_base = wl_registry_bind(registry, name, &xdg_wm_base_interface, 1);
    }
}

static void registry_global_remove(void *data, struct wl_registry *registry,
                                   uint32_t name) {
    (void)data;
    (void)registry;
    (void)name;
}

static const struct wl_registry_listener registry_listener = {
    .global = registry_global,
    .global_remove = registry_global_remove,
};

static void buffer_release(void *data, struct wl_buffer *buffer) {
    struct client *c = data;
    (void)buffer;
    c->released = 1;
}

static const struct wl_buffer_listener buffer_listener = {
    .release = buffer_release,
};

static void frame_done(void *data, struct wl_callback *callback, uint32_t serial) {
    struct client *c = data;
    (void)serial;
    c->frame_done = 1;
    wl_callback_destroy(callback);
    c->frame_cb = NULL;
}

static const struct wl_callback_listener frame_listener = {
    .done = frame_done,
};

static void draw(struct client *c) {
    uint32_t *p = c->pixels;
    for (int y = 0; y < HEIGHT; y++) {
        for (int x = 0; x < WIDTH; x++) {
            uint32_t v = 0xFF000000u;
            if (x < WIDTH / 2 && y < HEIGHT / 2) {
                v |= 0x00FF0000u; // red
            } else if (x >= WIDTH / 2 && y < HEIGHT / 2) {
                v |= 0x0000FF00u; // green
            } else if (x < WIDTH / 2) {
                v |= 0x000000FFu; // blue
            } else {
                v |= 0x00FFFFFFu; // white
            }
            p[y * WIDTH + x] = v;
        }
    }
    for (int y = HEIGHT / 2 - 32; y < HEIGHT / 2 + 32; y++) {
        for (int x = WIDTH / 2 - 32; x < WIDTH / 2 + 32; x++) {
            p[y * WIDTH + x] = 0xFFFF00FFu; // magenta
        }
    }
}

int main(void) {
    struct client c;
    memset(&c, 0, sizeof(c));
    c.running = 1;

    setenv("XDG_RUNTIME_DIR", "/run", 1);
    setenv("WAYLAND_DISPLAY", "wayland-0", 1);
    c.display = wl_display_connect(NULL);
    if (!c.display) {
        fail("wl_display_connect");
    }
    c.registry = wl_display_get_registry(c.display);
    if (!c.registry) {
        fail("wl_display_get_registry");
    }
    wl_registry_add_listener(c.registry, &registry_listener, &c);
    if (wl_display_roundtrip(c.display) < 0) {
        fail("wl_display_roundtrip");
    }
    if (!c.compositor || !c.shm || !c.wm_base) {
        fprintf(stderr, "LIBWAYLAND-FAIL missing globals compositor=%p shm=%p xdg=%p\n",
                (void *)c.compositor, (void *)c.shm, (void *)c.wm_base);
        return 3;
    }
    wl_shm_add_listener(c.shm, &shm_listener, &c);
    xdg_wm_base_add_listener(c.wm_base, &wm_base_listener, &c);

    c.surface = wl_compositor_create_surface(c.compositor);
    c.xdg_surface = xdg_wm_base_get_xdg_surface(c.wm_base, c.surface);
    xdg_surface_add_listener(c.xdg_surface, &xdg_surface_listener, &c);
    c.toplevel = xdg_surface_get_toplevel(c.xdg_surface);
    xdg_toplevel_add_listener(c.toplevel, &toplevel_listener, &c);
    xdg_toplevel_set_title(c.toplevel, "Ferrum libwayland shm");
    xdg_toplevel_set_app_id(c.toplevel, "ferrum.libwayland");
    wl_surface_commit(c.surface);

    while (!c.configured && c.running) {
        if (wl_display_dispatch(c.display) < 0) {
            fail("dispatch configure");
        }
    }
    if (!c.running) {
        fprintf(stderr, "LIBWAYLAND-FAIL closed before configure\n");
        return 4;
    }
    printf("LIBWAYLAND-CONFIGURE %dx%d\n", c.configured_w, c.configured_h);
    fflush(stdout);

    c.size = (size_t)STRIDE * HEIGHT;
    int fd = memfd_new();
    if (ftruncate(fd, (off_t)c.size) < 0) {
        fail("ftruncate");
    }
    c.pixels = mmap(NULL, c.size, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (c.pixels == MAP_FAILED) {
        fail("mmap");
    }
    draw(&c);

    struct wl_shm_pool *pool = wl_shm_create_pool(c.shm, fd, (int32_t)c.size);
    c.buffer = wl_shm_pool_create_buffer(pool, 0, WIDTH, HEIGHT, STRIDE,
                                         WL_SHM_FORMAT_ARGB8888);
    wl_buffer_add_listener(c.buffer, &buffer_listener, &c);
    wl_shm_pool_destroy(pool);
    close(fd);

    wl_surface_attach(c.surface, c.buffer, 0, 0);
    wl_surface_damage(c.surface, 0, 0, WIDTH, HEIGHT);
    c.frame_cb = wl_surface_frame(c.surface);
    wl_callback_add_listener(c.frame_cb, &frame_listener, &c);
    wl_surface_commit(c.surface);
    if (wl_display_flush(c.display) < 0) {
        fail("flush commit");
    }
    printf("LIBWAYLAND-CLIENT-READY\n");
    fflush(stdout);

    for (int i = 0; i < 160 && c.running; i++) {
        struct pollfd pfd = {
            .fd = wl_display_get_fd(c.display),
            .events = POLLIN,
        };
        if (wl_display_flush(c.display) < 0 && errno != EAGAIN) {
            fail("flush loop");
        }
        int pr = poll(&pfd, 1, 50);
        if (pr < 0) {
            fail("poll");
        }
        if (pr > 0 && (pfd.revents & (POLLIN | POLLERR))) {
            if (wl_display_dispatch(c.display) < 0) {
                fail("dispatch loop");
            }
        } else {
            if (wl_display_dispatch_pending(c.display) < 0) {
                fail("dispatch pending");
            }
        }
    }

    printf("LIBWAYLAND-CLIENT-DONE configured=%dx%d released=%d frame=%d\n",
           c.configured_w, c.configured_h, c.released, c.frame_done);
    fflush(stdout);
    if (c.frame_cb) {
        wl_callback_destroy(c.frame_cb);
    }
    if (c.buffer) {
        wl_buffer_destroy(c.buffer);
    }
    wl_surface_destroy(c.surface);
    xdg_toplevel_destroy(c.toplevel);
    xdg_surface_destroy(c.xdg_surface);
    xdg_wm_base_destroy(c.wm_base);
    wl_shm_destroy(c.shm);
    wl_compositor_destroy(c.compositor);
    wl_registry_destroy(c.registry);
    wl_display_disconnect(c.display);
    return 0;
}
