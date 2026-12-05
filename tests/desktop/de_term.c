/* de-term: a real minimal Wayland terminal emulator (Linux ABI).
 *
 * This is the session gate's terminal *client class*: an xdg_toplevel on the
 * session compositor, a wl_shm XRGB8888 cell grid rendered with the Spleen
 * 8x16 console font, a Linux PTY and a keyboard translator.  It is not
 * foot/weston-terminal: those depend on the host's fontconfig/XCursor/XKB
 * theme stacks and were not reaching a mapped surface on this image.  The
 * emulator here only needs wl_shm, the packaged 8x16 font and the kernel PTY,
 * which are all part of FerrumOS.
 *
 * Markers:
 *   DE-TERM-INIT backend=wayland cols=.. rows=..
 *   DE-TERM-PTY pid=.. slave=/dev/pts/N
 *   DE-TERM-MAP w=.. h=..
 *   DE-TERM-DRAW n=.. w=.. h=..
 *   DE-TERM-OUT text=..          (one line of shell output, escaped)
 *   DE-TERM-KEY keysym=..        (a translated key reached the PTY)
 *   DE-TERM-EXIT status=..
 *
 * Non-claims: ASCII/UTF-8 passthrough with an 8x16 cell grid, no escape
 * sequences, no scrollback, no selection, no IME.  It is a real terminal
 * (PTY + input + cell rendering), not a full VT.
 */
#define _GNU_SOURCE 1
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>

#include <wayland-client.h>
#include <xdg-shell-client-protocol.h>

#include "font8x16.h"

#define CELL_W 8
#define CELL_H 16
#define COLS 80
#define ROWS 22
#define BG 0xFF10141Fu
#define FG 0xFFDDE5F7u
#define CURSOR 0xFF8AA9FFu

struct term {
    struct wl_display *display;
    struct wl_registry *registry;
    struct wl_compositor *compositor;
    struct wl_shm *shm;
    struct wl_seat *seat;
    /* Hyprland 0.42 enters a wl_surface onto a monitor only for clients that
     * have bound that monitor's wl_output; without it, enter() logs
     * "client hasn't bound the output" and the toplevel is never configured
     * (no xdg_surface.configure, so it can never map).  A plain wl_shm
     * client such as this one must bind wl_output itself; GTK does it for
     * the session shell, which is why that one always worked. */
    struct wl_output *output;
    struct wl_keyboard *keyboard;
    struct xdg_wm_base *wm_base;
    struct wl_surface *surface;
    struct xdg_surface *xdg_surface;
    struct xdg_toplevel *toplevel;
    struct wl_buffer *buffer;
    uint32_t *pixels;
    int width, height, stride;
    int configured, mapped, draws;
    int master_fd;
    pid_t child;
    char grid[ROWS][COLS + 1];
    int cur_col, cur_row;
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

/* ---- cell grid ------------------------------------------------------- */

static void grid_clear(struct term *t)
{
    memset(t->grid, ' ', sizeof t->grid);
    for (int r = 0; r < ROWS; r++)
        t->grid[r][COLS] = 0;
    t->cur_col = 0;
    t->cur_row = 0;
}

static void grid_newline(struct term *t)
{
    t->cur_col = 0;
    if (t->cur_row + 1 >= ROWS) {
        memmove(t->grid[0], t->grid[1], sizeof(t->grid[0]) * (ROWS - 1));
        memset(t->grid[ROWS - 1], ' ', COLS);
        t->grid[ROWS - 1][COLS] = 0;
        t->cur_row = ROWS - 1;
    } else {
        t->cur_row++;
    }
}

static void grid_putc(struct term *t, unsigned char c)
{
    if (c == '\r')
        return;
    if (c == '\n') {
        grid_newline(t);
        return;
    }
    if (c == '\b') {
        if (t->cur_col > 0)
            t->cur_col--;
        return;
    }
    if (c == '\t') {
        t->cur_col = (t->cur_col + 8) & ~7;
        if (t->cur_col >= COLS)
            t->cur_col = COLS - 1;
        return;
    }
    if (c < 0x20 || c > 0x7e)
        c = '?';
    if (t->cur_col >= COLS)
        grid_newline(t);
    t->grid[t->cur_row][t->cur_col++] = (char)c;
}

static void grid_write(struct term *t, const char *buf, ssize_t n)
{
    for (ssize_t i = 0; i < n; i++)
        grid_putc(t, (unsigned char)buf[i]);
}

/* ---- rendering ------------------------------------------------------- */

static void put_cell(struct term *t, int col, int row, unsigned char ch,
                     uint32_t fg, uint32_t bg)
{
    int x0 = col * CELL_W;
    int y0 = row * CELL_H;
    const unsigned char *glyph = font8x16[ch < 32 || ch > 126 ? '?' - 32 : ch - 32];
    for (int y = 0; y < CELL_H; y++) {
        unsigned bits = glyph[y];
        for (int x = 0; x < CELL_W; x++) {
            uint32_t c = (bits & (0x80u >> x)) ? fg : bg;
            int off = (y0 + y) * (t->stride / 4) + x0 + x;
            if (x0 + x < t->width && y0 + y < t->height)
                t->pixels[off] = c;
        }
    }
}

static void render(struct term *t)
{
    for (int r = 0; r < ROWS; r++)
        for (int c = 0; c < COLS; c++)
            put_cell(t, c, r, (unsigned char)t->grid[r][c], FG, BG);
    /* Cursor cell: inverse video. */
    if (t->cur_row < ROWS && t->cur_col < COLS)
        put_cell(t, t->cur_col, t->cur_row,
                 (unsigned char)t->grid[t->cur_row][t->cur_col], BG, CURSOR);
}

static int create_buffer(struct term *t)
{
    int stride = t->width * 4;
    int size = stride * t->height;
    char name[64];
    snprintf(name, sizeof name, "/de-term-%d", (int)getpid());
    int fd = memfd_create(name, MFD_CLOEXEC);
    if (fd < 0)
        return -1;
    if (ftruncate(fd, size) != 0) {
        close(fd);
        return -1;
    }
    void *p = mmap(NULL, size, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (p == MAP_FAILED) {
        close(fd);
        return -1;
    }
    struct wl_shm_pool *pool = wl_shm_create_pool(t->shm, fd, size);
    t->buffer = wl_shm_pool_create_buffer(pool, 0, t->width, t->height,
                                           stride, WL_SHM_FORMAT_XRGB8888);
    wl_shm_pool_destroy(pool);
    close(fd);
    if (!t->buffer)
        return -1;
    t->pixels = p;
    t->stride = stride;
    return 0;
}

static void commit(struct term *t)
{
    if (!t->buffer)
        return;
    render(t);
    wl_surface_attach(t->surface, t->buffer, 0, 0);
    wl_surface_damage_buffer(t->surface, 0, 0, t->width, t->height);
    wl_surface_commit(t->surface);
    t->draws++;
    if (t->draws <= 2 || t->draws % 64 == 0)
        logline("DE-TERM-DRAW n=%d w=%d h=%d", t->draws, t->width, t->height);
}

/* ---- PTY ------------------------------------------------------------- */

static int start_pty(struct term *t)
{
    int master = posix_openpt(O_RDWR | O_NOCTTY);
    if (master < 0) {
        logline("DE-TERM-FAIL reason=posix_openpt errno=%d", errno);
        return -1;
    }
    if (grantpt(master) != 0 || unlockpt(master) != 0) {
        logline("DE-TERM-FAIL reason=grantpt errno=%d", errno);
        close(master);
        return -1;
    }
    const char *slave = ptsname(master);
    struct termios tio;
    if (tcgetattr(master, &tio) == 0) {
        tio.c_lflag |= ICANON | ECHO | ISIG;
        tcsetattr(master, TCSANOW, &tio);
    }
    t->master_fd = master;

    pid_t pid = fork();
    if (pid == 0) {
        setsid();
        int sfd = open(slave, O_RDWR);
        if (sfd < 0)
            _exit(127);
        dup2(sfd, 0);
        dup2(sfd, 1);
        dup2(sfd, 2);
        if (sfd > 2)
            close(sfd);
        close(master);
        /* The session helper already set SHELL=/disk/bin/sh. */
        const char *shell = getenv("SHELL");
        if (!shell || !*shell)
            shell = "/disk/bin/sh";
        execl(shell, "sh", "-i", (char *)0);
        _exit(127);
    }
    t->child = pid;
    logline("DE-TERM-PTY pid=%d slave=%s", (int)pid, slave ? slave : "?");
    return 0;
}

static void pump_pty(struct term *t)
{
    if (t->master_fd < 0)
        return;
    char buf[512];
    int changed = 0;
    for (;;) {
        ssize_t n = read(t->master_fd, buf, sizeof buf);
        if (n <= 0)
            break;
        changed = 1;
        grid_write(t, buf, n);
        /* One marker per completed line of output keeps the gate observable
         * without flooding the serial. */
        for (ssize_t i = 0; i < n; i++) {
            if (buf[i] == '\n') {
                char line[COLS + 1];
                int r = t->cur_row > 0 ? t->cur_row - 1 : 0;
                memcpy(line, t->grid[r], COLS);
                line[COLS] = 0;
                int e = COLS - 1;
                while (e >= 0 && line[e] == ' ')
                    line[e--] = 0;
                logline("DE-TERM-OUT text=%s", line);
                break;
            }
        }
    }
    if (changed)
        commit(t);
}

/* ---- input ----------------------------------------------------------- */

/* Minimal US keymap for the shell: enough to type commands and Ctrl-D/C. */
static const char keymap[256] = {
    0, 0, '1', '2', '3', '4', '5', '6', '7', '8', '9', '0', '-', '=', 0, 0,
    'q', 'w', 'e', 'r', 't', 'y', 'u', 'i', 'o', 'p', '[', ']', 0, 0,
    'a', 's', 'd', 'f', 'g', 'h', 'j', 'k', 'l', ';', '\'', '`', 0, '\\',
    'z', 'x', 'c', 'v', 'b', 'n', 'm', ',', '.', '/', 0, 0, 0, ' ',
};

static void keyboard_keymap(void *data, struct wl_keyboard *kb, uint32_t fmt,
                            int32_t fd, uint32_t size)
{
    (void)data; (void)kb; (void)fmt; (void)size;
    if (fd >= 0)
        close(fd);
}

static void keyboard_enter(void *data, struct wl_keyboard *kb, uint32_t serial,
                           struct wl_surface *s, struct wl_array *keys)
{
    (void)data; (void)kb; (void)serial; (void)s; (void)keys;
}

static void keyboard_leave(void *data, struct wl_keyboard *kb, uint32_t serial,
                           struct wl_surface *s)
{
    (void)data; (void)kb; (void)serial; (void)s;
}

static void keyboard_key(void *data, struct wl_keyboard *kb, uint32_t serial,
                         uint32_t time, uint32_t key, uint32_t state)
{
    (void)kb; (void)serial; (void)time;
    struct term *t = data;
    if (state != WL_KEYBOARD_KEY_STATE_PRESSED || t->master_fd < 0)
        return;
    /* evdev keycode 1..255 -> ASCII (the shipped layout is `us`). */
    char ch = (key < sizeof keymap) ? keymap[key] : 0;
    if (ch) {
        if (write(t->master_fd, &ch, 1) == 1)
            logline("DE-TERM-KEY keysym=%u char=%c", key, (ch >= 32 ? ch : '?'));
        pump_pty(t);
    }
    if (key == 28) { /* Enter */
        char nl = '\r';
        if (write(t->master_fd, &nl, 1) == 1)
            logline("DE-TERM-KEY keysym=13 char=CR");
        pump_pty(t);
    }
}

static void keyboard_modifiers(void *data, struct wl_keyboard *kb,
                               uint32_t serial, uint32_t dep, uint32_t lat,
                               uint32_t lock, uint32_t group)
{
    (void)data; (void)kb; (void)serial; (void)dep; (void)lat; (void)lock;
    (void)group;
}

static void keyboard_repeat(void *data, struct wl_keyboard *kb, int32_t rate,
                            int32_t delay)
{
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

static void seat_capabilities(void *data, struct wl_seat *seat, uint32_t caps)
{
    struct term *t = data;
    if ((caps & WL_SEAT_CAPABILITY_KEYBOARD) && !t->keyboard) {
        t->keyboard = wl_seat_get_keyboard(seat);
        wl_keyboard_add_listener(t->keyboard, &keyboard_listener, t);
    }
}

static void seat_name(void *data, struct wl_seat *seat, const char *name)
{
    (void)data; (void)seat; (void)name;
}

static const struct wl_seat_listener seat_listener = {
    .capabilities = seat_capabilities,
    .name = seat_name,
};

/* ---- xdg-shell ------------------------------------------------------- */

static void wm_ping(void *data, struct xdg_wm_base *wm, uint32_t serial)
{
    (void)data;
    xdg_wm_base_pong(wm, serial);
}

static const struct xdg_wm_base_listener wm_listener = { .ping = wm_ping };

static void xdg_surface_configure(void *data, struct xdg_surface *xs,
                                  uint32_t serial)
{
    struct term *t = data;
    xdg_surface_ack_configure(xs, serial);
    if (!t->buffer) {
        t->width = COLS * CELL_W;
        t->height = ROWS * CELL_H;
        if (create_buffer(t) != 0) {
            logline("DE-TERM-FAIL reason=shm");
            return;
        }
        if (!t->mapped) {
            t->mapped = 1;
            logline("DE-TERM-MAP w=%d h=%d", t->width, t->height);
        }
    }
    commit(t);
}

static const struct xdg_surface_listener xdg_surface_listener = {
    .configure = xdg_surface_configure,
};

static void toplevel_configure(void *data, struct xdg_toplevel *tl,
                               int32_t w, int32_t h, struct wl_array *states)
{
    (void)data; (void)tl; (void)w; (void)h; (void)states;
}

static void toplevel_close(void *data, struct xdg_toplevel *tl)
{
    (void)tl;
    struct term *t = data;
    logline("DE-TERM-CLOSE");
    t->configured = 0;
}

static const struct xdg_toplevel_listener toplevel_listener = {
    .configure = toplevel_configure,
    .close = toplevel_close,
};

/* ---- registry -------------------------------------------------------- */

static void registry_global(void *data, struct wl_registry *reg, uint32_t name,
                            const char *iface, uint32_t version)
{
    struct term *t = data;
    if (strcmp(iface, wl_compositor_interface.name) == 0) {
        t->compositor = wl_registry_bind(reg, name, &wl_compositor_interface,
                                          version < 4 ? version : 4);
    } else if (strcmp(iface, wl_shm_interface.name) == 0) {
        t->shm = wl_registry_bind(reg, name, &wl_shm_interface, 1);
    } else if (strcmp(iface, wl_seat_interface.name) == 0) {
        t->seat = wl_registry_bind(reg, name, &wl_seat_interface,
                                    version < 5 ? version : 5);
        wl_seat_add_listener(t->seat, &seat_listener, t);
    } else if (strcmp(iface, xdg_wm_base_interface.name) == 0) {
        t->wm_base = wl_registry_bind(reg, name, &xdg_wm_base_interface, 1);
        xdg_wm_base_add_listener(t->wm_base, &wm_listener, t);
    } else if (strcmp(iface, wl_output_interface.name) == 0 && !t->output) {
        t->output = wl_registry_bind(reg, name, &wl_output_interface, 1);
        logline("DE-TERM-OUTPUT bound wl_output name=%u version=%u", name, version);
    }
}

static void registry_remove(void *data, struct wl_registry *reg, uint32_t name)
{
    (void)data; (void)reg; (void)name;
}

static const struct wl_registry_listener registry_listener = {
    .global = registry_global,
    .global_remove = registry_remove,
};

int main(void)
{
    struct term t;
    memset(&t, 0, sizeof t);
    t.master_fd = -1;
    grid_clear(&t);
    t.display = wl_display_connect(NULL);
    if (!t.display) {
        logline("DE-TERM-FAIL reason=connect");
        return 2;
    }
    t.registry = wl_display_get_registry(t.display);
    wl_registry_add_listener(t.registry, &registry_listener, &t);
    wl_display_roundtrip(t.display);
    if (!t.compositor || !t.shm || !t.wm_base) {
        logline("DE-TERM-FAIL reason=globals compositor=%d shm=%d wm=%d",
                t.compositor != NULL, t.shm != NULL, t.wm_base != NULL);
        return 2;
    }
    t.surface = wl_compositor_create_surface(t.compositor);
    t.xdg_surface = xdg_wm_base_get_xdg_surface(t.wm_base, t.surface);
    xdg_surface_add_listener(t.xdg_surface, &xdg_surface_listener, &t);
    t.toplevel = xdg_surface_get_toplevel(t.xdg_surface);
    xdg_toplevel_add_listener(t.toplevel, &toplevel_listener, &t);
    xdg_toplevel_set_title(t.toplevel, "Ferrum Terminal");
    xdg_toplevel_set_app_id(t.toplevel, "de-term");
    wl_surface_commit(t.surface);
    logline("DE-TERM-INIT backend=wayland cols=%d rows=%d", COLS, ROWS);

    if (start_pty(&t) != 0)
        return 2;

    /* Main loop: Wayland events plus PTY output polled together. */
    t.configured = 1;
    int rounds = 0;
    int reconfigure_at = 25;
    int reconfigure_count = 0;
    while (t.configured && rounds++ < 20000) {
        /* Hyprland can create the Window and predict its size before the
         * monitor/workspace arrangement is finished, and then not send the
         * first xdg_surface.configure.  An initial commit is normally enough
         * to be configured; re-commit while the surface is still unmapped so
         * a lost/not-yet-processed initial commit is retried instead of
         * leaving a permanent unmapped toplevel. */
        if (!t.mapped && reconfigure_count < 20 && rounds >= reconfigure_at) {
            reconfigure_count++;
            reconfigure_at = rounds + 25;
            logline("DE-TERM-RECONFIGURE attempt=%d round=%d",
                    reconfigure_count, rounds);
            wl_surface_commit(t.surface);
        }
        struct pollfd fds[2] = {
            { .fd = wl_display_get_fd(t.display), .events = POLLIN },
            { .fd = t.master_fd, .events = POLLIN },
        };
        wl_display_flush(t.display);
        if (poll(fds, 2, 200) < 0 && errno != EINTR)
            break;
        if (fds[0].revents & POLLIN)
            wl_display_dispatch(t.display);
        else
            wl_display_dispatch_pending(t.display);
        if (fds[1].revents & POLLIN)
            pump_pty(&t);
        /* A shell that exits closes the window, like a real terminal. */
        int st = 0;
        if (waitpid(t.child, &st, WNOHANG) == t.child) {
            logline("DE-TERM-EXIT status=%d", WIFEXITED(st) ? WEXITSTATUS(st) : -1);
            break;
        }
    }
    return 0;
}
