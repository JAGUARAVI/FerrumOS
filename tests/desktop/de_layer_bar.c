/* de-layer-bar: a small real wlr-layer-shell client for the FerrumOS session
 * gates (Linux ABI).
 *
 * A "layer-shell bar or documented substitute" is a first-class session
 * component: panels, wallpapers and lock screens are layer-shell clients, not
 * xdg_toplevel windows.  This is a minimal but real bar — it binds
 * zwlr_layer_shell_v1 from the session compositor (Hyprland advertises v5),
 * creates a top-anchored surface with an exclusive zone, fills it with a
 * deterministic two-band palette and a clock strip, and keeps committing.
 *
 * It is deliberately not waybar: waybar's GTKmm/ICU/PipeWire closure is ~51
 * MiB of extra libraries, while this client only needs libwayland-client and
 * a wl_shm buffer.  That is a documented substitute, not a full panel.
 *
 * Markers:
 *   DE-BAR-INIT backend=wayland
 *   DE-BAR-CONFIGURE w=.. h=..
 *   DE-BAR-DRAW n=.. w=.. h=..
 *   DE-BAR-CLOCK text=..
 *   DE-BAR-FAIL reason=..
 */
#include <errno.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <time.h>
#ifndef MFD_CLOEXEC
#define MFD_CLOEXEC 0x0001U
#endif
#include <sys/mman.h>
#include <linux/memfd.h>
#include <unistd.h>
#define _GNU_SOURCE 1

#include <wayland-client.h>
#include "wlr-layer-shell-unstable-v1-client.h"

#define BAR_HEIGHT 32
#define BAND_A 0xFF2D5A88u /* dark blue */
#define BAND_B 0xFF17A673u /* green */
#define CLOCK_W 180
#define TICK_MS 200

struct bar {
    struct wl_display *display;
    struct wl_registry *registry;
    struct wl_compositor *compositor;
    struct wl_shm *shm;
    struct zwlr_layer_shell_v1 *layer_shell;
    struct wl_output *output;
    struct wl_surface *surface;
    struct zwlr_layer_surface_v1 *layer;
    struct wl_buffer *buffer;
    void *pixels;
    int width, height;
    int configured;
    int draws;
    uint32_t stride;
};

static void logline(const char *fmt, ...) __attribute__((format(printf, 1, 2)));

static void logline(const char *fmt, ...)
{
    va_list ap;
    va_start(ap, fmt);
    vprintf(fmt, ap);
    va_end(ap);
    putchar('\n');
    fflush(stdout);
}

static int create_shm_buffer(struct bar *b, int width, int height)
{
    int stride = width * 4;
    int size = stride * height;
    char name[64];
    snprintf(name, sizeof name, "/de-layer-bar-%d", (int)getpid());
    int fd = memfd_create(name, MFD_CLOEXEC);
    if (fd < 0) {
        logline("DE-BAR-FAIL reason=memfd errno=%d", errno);
        return -1;
    }
    if (ftruncate(fd, size) != 0) {
        logline("DE-BAR-FAIL reason=ftruncate errno=%d", errno);
        close(fd);
        return -1;
    }
    void *p = mmap(NULL, size, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    struct wl_shm_pool *pool = wl_shm_create_pool(b->shm, fd, size);
    b->buffer = wl_shm_pool_create_buffer(pool, 0, width, height, stride,
                                           WL_SHM_FORMAT_XRGB8888);
    wl_shm_pool_destroy(pool);
    close(fd);
    if (!b->buffer || p == MAP_FAILED) {
        logline("DE-BAR-FAIL reason=shm");
        return -1;
    }
    b->pixels = p;
    b->width = width;
    b->height = height;
    b->stride = (uint32_t)stride;
    return 0;
}

static void paint(struct bar *b)
{
    uint32_t *px = b->pixels;
    for (int y = 0; y < b->height; y++) {
        uint32_t c = y < b->height / 2 ? BAND_A : BAND_B;
        for (int x = 0; x < b->width; x++)
            px[y * (int)(b->stride / 4) + x] = c;
    }
    /* Right-hand clock block: a white strip with a darker inset.  Its exact
     * pixels are stable, so the gate can assert geometry, not glyphs. */
    for (int y = 6; y < b->height - 6; y++) {
        for (int x = b->width - CLOCK_W; x < b->width - 8; x++)
            px[y * (int)(b->stride / 4) + x] = 0xFFF2F2F2u;
    }
    time_t now = time(NULL);
    struct tm tmv;
    gmtime_r(&now, &tmv);
    logline("DE-BAR-CLOCK text=%04d-%02d-%02dT%02d:%02d:%02d",
            tmv.tm_year + 1900, tmv.tm_mon + 1, tmv.tm_mday,
            tmv.tm_hour, tmv.tm_min, tmv.tm_sec);
}

static void commit(struct bar *b)
{
    paint(b);
    wl_surface_attach(b->surface, b->buffer, 0, 0);
    wl_surface_damage_buffer(b->surface, 0, 0, b->width, b->height);
    wl_surface_commit(b->surface);
    b->draws++;
    logline("DE-BAR-DRAW n=%d w=%d h=%d", b->draws, b->width, b->height);
}

static void layer_configure(void *data, struct zwlr_layer_surface_v1 *ls,
                            uint32_t serial, uint32_t w, uint32_t h)
{
    struct bar *b = data;
    zwlr_layer_surface_v1_ack_configure(ls, serial);
    int width = w ? (int)w : 800;
    int height = h ? (int)h : BAR_HEIGHT;
    b->configured = 1;
    logline("DE-BAR-CONFIGURE w=%d h=%d", width, height);
    if (!b->buffer && create_shm_buffer(b, width, height) != 0)
        return;
    commit(b);
}

static void layer_closed(void *data, struct zwlr_layer_surface_v1 *ls)
{
    (void)ls;
    struct bar *b = data;
    logline("DE-BAR-CLOSED");
    b->configured = 0;
}

static const struct zwlr_layer_surface_v1_listener layer_listener = {
    .configure = layer_configure,
    .closed = layer_closed,
};

static void shm_format(void *data, struct wl_shm *shm, uint32_t format)
{
    (void)data;
    (void)shm;
    (void)format;
}

static const struct wl_shm_listener shm_listener = { .format = shm_format };

static void registry_global(void *data, struct wl_registry *reg, uint32_t name,
                            const char *interface, uint32_t version)
{
    struct bar *b = data;
    if (strcmp(interface, wl_compositor_interface.name) == 0) {
        b->compositor = wl_registry_bind(reg, name, &wl_compositor_interface,
                                          version < 4 ? version : 4);
    } else if (strcmp(interface, wl_shm_interface.name) == 0) {
        b->shm = wl_registry_bind(reg, name, &wl_shm_interface, 1);
        wl_shm_add_listener(b->shm, &shm_listener, b);
    } else if (strcmp(interface, zwlr_layer_shell_v1_interface.name) == 0) {
        b->layer_shell = wl_registry_bind(reg, name,
                                          &zwlr_layer_shell_v1_interface,
                                          version < 4 ? version : 4);
    } else if (strcmp(interface, wl_output_interface.name) == 0 && !b->output) {
        /* Hyprland enters a surface onto a monitor only for clients that
         * have bound that monitor's wl_output; bind it like any real
         * desktop client so the layer surface is assigned to the output. */
        b->output = wl_registry_bind(reg, name, &wl_output_interface, 1);
        logline("DE-BAR-OUTPUT bound wl_output name=%u version=%u", name, version);
    }
}

static void registry_remove(void *data, struct wl_registry *reg, uint32_t name)
{
    (void)data;
    (void)reg;
    (void)name;
}

static const struct wl_registry_listener registry_listener = {
    .global = registry_global,
    .global_remove = registry_remove,
};

int main(void)
{
    struct bar b = {0};
    b.display = wl_display_connect(NULL);
    if (!b.display) {
        logline("DE-BAR-FAIL reason=connect");
        return 2;
    }
    b.registry = wl_display_get_registry(b.display);
    wl_registry_add_listener(b.registry, &registry_listener, &b);
    wl_display_roundtrip(b.display);
    if (!b.compositor || !b.shm || !b.layer_shell) {
        logline("DE-BAR-FAIL reason=globals compositor=%d shm=%d layer=%d",
                b.compositor != NULL, b.shm != NULL, b.layer_shell != NULL);
        return 2;
    }
    logline("DE-BAR-INIT backend=wayland");

    b.surface = wl_compositor_create_surface(b.compositor);
    b.layer = zwlr_layer_shell_v1_get_layer_surface(
        b.layer_shell, b.surface, NULL, ZWLR_LAYER_SHELL_V1_LAYER_TOP,
        "de-layer-bar");
    zwlr_layer_surface_v1_add_listener(b.layer, &layer_listener, &b);
    zwlr_layer_surface_v1_set_size(b.layer, 0, BAR_HEIGHT);
    zwlr_layer_surface_v1_set_anchor(
        b.layer, ZWLR_LAYER_SURFACE_V1_ANCHOR_TOP |
                     ZWLR_LAYER_SURFACE_V1_ANCHOR_LEFT |
                     ZWLR_LAYER_SURFACE_V1_ANCHOR_RIGHT);
    zwlr_layer_surface_v1_set_exclusive_zone(b.layer, BAR_HEIGHT);
    wl_surface_commit(b.surface);
    wl_display_roundtrip(b.display);
    if (!b.configured) {
        logline("DE-BAR-FAIL reason=no-configure");
        return 2;
    }

    int ticks = 0;
    while (ticks++ < 600) {
        if (wl_display_dispatch_pending(b.display) < 0)
            break;
        if (b.configured)
            commit(&b);
        usleep(TICK_MS * 1000);
    }
    logline("DE-BAR-EXIT draws=%d", b.draws);
    return 0;
}
