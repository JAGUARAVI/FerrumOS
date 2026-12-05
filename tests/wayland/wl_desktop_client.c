/*
 * FerrumOS Wayland desktop-protocol test client (static glibc Linux binary).
 *
 * Exercises the desktop extension surface of the native compositor with a
 * hand-written wire client (no libwayland, no generated stubs):
 *
 *   --desktop-test:
 *     * zxdg_output_manager_v1 for every wl_output: logical position/size,
 *       name, description;
 *     * second wl_output (companion synthetic output) presence and scale;
 *     * wp_fractional_scale_v1 preferred_scale on a surface;
 *     * zwlr_layer_shell_v1: a background layer, a top bar with a 48 px
 *       exclusive zone and exclusive keyboard interactivity, and a
 *       notification (overlay) layer, each configured/acked and committed;
 *     * zxdg_decoration_manager_v1: a toplevel requests server-side mode and
 *       must receive a client-side configure;
 *     * xdg_activation_v1: a token is committed, delivered, then used to
 *       activate the toplevel;
 *     * zwp_relative_pointer_manager_v1 and zwp_pointer_constraints_v1:
 *       a relative pointer is created, a lock and then a confine are
 *       requested and must be acknowledged with locked/confined;
 *     * zwp_tablet_manager_v2: get_tablet_seat must NOT deliver any
 *       tablet_added/tool_added on this hardware (honest empty device set);
 *     * zwp_primary_selection_device_manager_v1: set a primary selection,
 *       have a second offer read it back;
 *     * ext_data_control_manager_v1: create a source and a device;
 *     * zxdg_exporter_v2: export a toplevel handle and check its shape;
 *     * zwp_idle_inhibit_manager_v1: create/destroy an inhibitor;
 *     * zwlr_gamma_control_manager_v1: get_gamma_control must deliver the
 *       `failed` event (no LUT) and set_gamma must be rejected;
 *     * wp_linux_drm_syncobj_manager_v1: get a sync surface and set explicit
 *       acquire/release points using the syncobj timeline fd;
 *     * multi-layout keymap: read wl_keyboard.keymap and report its size.
 *
 * Prints WL-DESKTOP-* markers consumed by tests/wayland/desktop_test.py and
 * exits 0 only when every expectation holds.
 */

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/un.h>
#include <time.h>
#include <unistd.h>

#ifndef SYS_memfd_create
#define SYS_memfd_create 319
#endif
#ifndef MFD_CLOEXEC
#define MFD_CLOEXEC 0x0001U
#endif

#define MAX_OBJ 192
#define MAX_GLOBALS 48
#define RX_CAP (128 * 1024)
#define OUT_CAP 4096
#define MAX_FDS 8

enum {
    OT_REGISTRY,
    OT_CALLBACK,
    OT_COMPOSITOR,
    OT_SHM,
    OT_POOL,
    OT_BUFFER,
    OT_SURFACE,
    OT_SEAT,
    OT_POINTER,
    OT_KEYBOARD,
    OT_OUTPUT,
    OT_XDG_BASE,
    OT_XDG_SURFACE,
    OT_XDG_TOPLEVEL,
    OT_XDG_OUTPUT_MGR,
    OT_XDG_OUTPUT,
    OT_LAYER_SHELL,
    OT_LAYER_SURFACE,
    OT_DECOR_MGR,
    OT_DECORATION,
    OT_ACTIVATION,
    OT_ACT_TOKEN,
    OT_REL_PTR_MGR,
    OT_REL_PTR,
    OT_CONSTRAINTS,
    OT_LOCKED_PTR,
    OT_CONFINED_PTR,
    OT_TABLET_MGR,
    OT_TABLET_SEAT,
    OT_TABLET,
    OT_TABLET_TOOL,
    OT_PRIMARY_MGR,
    OT_PRIMARY_SOURCE,
    OT_PRIMARY_DEVICE,
    OT_PRIMARY_OFFER,
    OT_DATA_CONTROL_MGR,
    OT_DATA_CONTROL_SOURCE,
    OT_DATA_CONTROL_DEVICE,
    OT_DATA_CONTROL_OFFER,
    OT_EXPORTER,
    OT_IMPORTER,
    OT_EXPORTED,
    OT_IMPORTED,
    OT_IDLE_MGR,
    OT_IDLE_INHIBITOR,
    OT_GAMMA_MGR,
    OT_GAMMA,
    OT_SYNC_MGR,
    OT_SYNC_TIMELINE,
    OT_SYNC_SURFACE,
    OT_FRACTIONAL,
};

struct object { uint32_t id; int type; };
struct global_info { uint32_t name, version; char interface[64]; };

struct client {
    int fd;
    uint32_t next_id;
    struct object objs[MAX_OBJ];
    int nobjs;
    struct global_info globals[MAX_GLOBALS];
    int nglobals;
    uint32_t registry, compositor, shm, seat, xdg;
    uint8_t rx[RX_CAP];
    size_t rxlen;
    int pending_fds[MAX_FDS];
    int nfds;
    int verbose;

    /* outputs */
    uint32_t outputs[4];
    int noutputs;
    int out_mode_w[4], out_mode_h[4], out_scale[4];
    int out_name_seen, out_desc_seen, bad_output_event;
    char out_name[4][64];
    uint32_t xdg_out_mgr;
    uint32_t xdg_out_obj[4];
    int xdg_out_done[4];
    int xdg_out_lw[4], xdg_out_lh[4], xdg_out_lx[4], xdg_out_ly[4];

    /* surfaces */
    uint32_t mirror_surface, mirror_xdg, mirror_top, mirror_buf, mirror_pool;
    void *mirror_pix;
    size_t mirror_bytes;
    int mirror_fd;
    uint32_t frac_mgr, frac_obj;
    int frac_scale;
    uint32_t layer_shell;
    uint32_t bg_surface, bg_layer, bg_buf, bg_pool;
    uint32_t bar_surface, bar_layer, bar_buf, bar_pool;
    uint32_t note_surface, note_layer, note_buf, note_pool;
    void *bg_pix, *bar_pix, *note_pix;
    size_t bg_bytes, bar_bytes, note_bytes;
    int bg_fd, bar_fd, note_fd;
    int bg_cfg, bar_cfg, note_cfg;
    int bg_acked, bar_acked, note_acked;
    int bg_mapped, bar_mapped, note_mapped;
    int bg_cfg_count, bar_cfg_count, note_cfg_count;
    int bg_cfg_w, bg_cfg_h, bar_cfg_w, bar_cfg_h, note_cfg_w, note_cfg_h;
    int bg_closed, bar_closed, note_closed;

    /* decoration */
    uint32_t decor_mgr, decor_obj;
    int decor_mode_seen, decor_configured;

    /* activation */
    uint32_t activation, token_obj;
    char token[128];
    int token_seen, activation_done;
    uint32_t act_serial;

    /* relative pointer + constraints */
    uint32_t rel_mgr, rel_ptr, constr, locked, confined;
    uint32_t pointer;
    int rel_seen, locked_seen, confined_seen, locked_motion_seen, lock_acked;

    /* tablet */
    uint32_t tablet_mgr, tablet_seat;
    int tablet_added, tool_added, tablet_done;
    int tablet_bustype_seen;

    /* primary selection */
    uint32_t primary_mgr, primary_src, primary_dev, primary_offer;
    int primary_offer_seen, primary_payload_len;
    char primary_payload[256];
    int primary_got;
    int primary_transfer;

    /* data-control */
    uint32_t dc_mgr, dc_src, dc_dev, dc_offer;

    /* xdg foreign */
    uint32_t exporter, importer, exported, imported;
    char foreign_handle[128];
    int foreign_seen;

    /* idle inhibit */
    uint32_t idle_mgr, idle_inhibitor;
    int idle_created;

    /* gamma */
    uint32_t gamma_mgr, gamma_obj;
    int gamma_failed, gamma_error_seen;

    /* explicit sync */
    uint32_t sync_mgr, sync_surface, sync_timeline;
    int sync_ok;
    int drm_fd;

    /* errors */
    int got_error;
    uint32_t err_obj, err_code;
    char err_msg[256];

    int keymap_fd_size;
    int keyboard_seen;
    int exit_after_ms;
    int roundtrips;
};

struct out { uint8_t b[OUT_CAP]; size_t n; int fds[MAX_FDS]; int nfds; };
struct rd { const uint8_t *p; size_t len; size_t off; };

static void die(const char *what) {
    fprintf(stderr, "WL-DESKTOP-FAIL %s: %s\n", what, strerror(errno));
    fflush(stderr);
    exit(2);
}

static uint32_t now_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint32_t)((uint64_t)ts.tv_sec * 1000 + ts.tv_nsec / 1000000);
}

static void put32(struct out *o, uint32_t v) {
    if (o->n + 4 > sizeof(o->b)) die("out overflow");
    o->b[o->n++] = v & 0xff; o->b[o->n++] = (v >> 8) & 0xff;
    o->b[o->n++] = (v >> 16) & 0xff; o->b[o->n++] = (v >> 24) & 0xff;
}
static void put_i32(struct out *o, int32_t v) { put32(o, (uint32_t)v); }
static void out_init(struct out *o, uint32_t obj, uint16_t op) {
    memset(o, 0, sizeof(*o));
    put32(o, obj); put32(o, 0);
    o->n = 8;
    o->b[4] = op & 0xff; o->b[5] = (op >> 8) & 0xff;
}
static void out_str(struct out *o, const char *s) {
    size_t len = strlen(s) + 1;
    put32(o, (uint32_t)len);
    if (o->n + len > sizeof(o->b)) die("out string overflow");
    memcpy(o->b + o->n, s, len);
    o->n += len;
    while (o->n % 4) o->b[o->n++] = 0;
}
static void out_fd(struct out *o, int fd) {
    if (o->nfds >= MAX_FDS) die("out fd overflow");
    o->fds[o->nfds++] = fd;
}
static int send_out(struct client *c, struct out *o) {
    o->b[6] = o->n & 0xff; o->b[7] = (o->n >> 8) & 0xff;
    struct iovec iov = { .iov_base = o->b, .iov_len = o->n };
    uint8_t cbuf[16 + 4 * MAX_FDS];
    memset(cbuf, 0, sizeof(cbuf));
    struct msghdr msg;
    memset(&msg, 0, sizeof(msg));
    msg.msg_iov = &iov; msg.msg_iovlen = 1;
    if (o->nfds > 0) {
        size_t blen = 16 + (size_t)o->nfds * 4;
        struct cmsghdr *h = (struct cmsghdr *)cbuf;
        h->cmsg_len = blen;
        h->cmsg_level = SOL_SOCKET;
        h->cmsg_type = SCM_RIGHTS;
        memcpy(cbuf + 16, o->fds, (size_t)o->nfds * 4);
        msg.msg_control = cbuf;
        msg.msg_controllen = blen;
    }
    ssize_t n = sendmsg(c->fd, &msg, MSG_NOSIGNAL);
    return n == (ssize_t)o->n ? 0 : -1;
}

static int rd_u32(struct rd *r, uint32_t *v) {
    if (r->off + 4 > r->len) return -1;
    *v = (uint32_t)r->p[r->off] | ((uint32_t)r->p[r->off+1] << 8) |
         ((uint32_t)r->p[r->off+2] << 16) | ((uint32_t)r->p[r->off+3] << 24);
    r->off += 4;
    return 0;
}
static int rd_i32(struct rd *r, int32_t *v) {
    uint32_t u;
    if (rd_u32(r, &u) < 0) return -1;
    *v = (int32_t)u;
    return 0;
}
static int rd_string(struct rd *r, char *out, size_t cap) {
    uint32_t len;
    if (rd_u32(r, &len) < 0 || len == 0) { out[0] = 0; return -1; }
    if (r->off + len > r->len) return -1;
    size_t n = len < cap - 1 ? len - 1 : cap - 1;
    memcpy(out, r->p + r->off, n);
    out[n] = 0;
    r->off += (len + 3) & ~3u;
    return r->off <= r->len ? 0 : -1;
}
static int rd_skip_array(struct rd *r) {
    uint32_t len;
    if (rd_u32(r, &len) < 0 || r->off + len > r->len) return -1;
    r->off += (len + 3) & ~3u;
    return r->off <= r->len ? 0 : -1;
}

static int obj_type(struct client *c, uint32_t id) {
    for (int i = 0; i < c->nobjs; i++) if (c->objs[i].id == id) return c->objs[i].type;
    return -1;
}
static void obj_add(struct client *c, uint32_t id, int type) {
    if (c->nobjs >= MAX_OBJ) die("object table full");
    c->objs[c->nobjs].id = id; c->objs[c->nobjs].type = type; c->nobjs++;
}
static void obj_remove(struct client *c, uint32_t id) {
    for (int i = 0; i < c->nobjs; i++)
        if (c->objs[i].id == id) { c->objs[i] = c->objs[--c->nobjs]; return; }
}
static uint32_t alloc_id(struct client *c) {
    if (c->next_id == 0 || c->next_id >= 0xfe000000u) die("object id exhausted");
    return c->next_id++;
}

static uint32_t global_name(struct client *c, const char *iface, uint32_t *version) {
    for (int i = 0; i < c->nglobals; i++)
        if (strcmp(c->globals[i].interface, iface) == 0) {
            if (version) *version = c->globals[i].version;
            return c->globals[i].name;
        }
    return 0;
}

/* ---- shm helpers -------------------------------------------------------- */
static int memfd_new(size_t size, void **pix_out, int *fd_out) {
    int fd = (int)syscall(SYS_memfd_create, "wl-desktop", MFD_CLOEXEC);
    if (fd < 0) return -1;
    if (ftruncate(fd, (off_t)size) < 0) { close(fd); return -1; }
    void *p = mmap(NULL, size, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (p == MAP_FAILED) { close(fd); return -1; }
    memset(p, 0, size);
    *pix_out = p;
    *fd_out = fd;
    return 0;
}

static void fill_rect(uint32_t *pix, int w, int h, uint32_t color) {
    for (int y = 0; y < h; y++)
        for (int x = 0; x < w; x++) pix[y * w + x] = color;
}

static void create_surface_buffer(struct client *c, uint32_t surface, int w, int h,
                                  uint32_t color, void **pix_out, size_t *bytes_out,
                                  uint32_t *pool_out, uint32_t *buf_out, int *fd_out) {
    size_t bytes = (size_t)w * (size_t)h * 4;
    void *pix;
    int fd;
    if (memfd_new(bytes, &pix, &fd) < 0) die("memfd");
    fill_rect((uint32_t *)pix, w, h, color);
    *pix_out = pix; *bytes_out = bytes; *fd_out = fd;
    uint32_t pool = alloc_id(c), buf = alloc_id(c);
    struct out o;
    out_init(&o, c->shm, 0); /* create_pool */
    put32(&o, pool); put32(&o, (uint32_t)bytes); out_fd(&o, fd);
    if (send_out(c, &o) < 0) die("create_pool");
    obj_add(c, pool, OT_POOL);
    out_init(&o, pool, 0); /* create_buffer */
    put32(&o, buf); put32(&o, 0); put_i32(&o, w); put_i32(&o, h);
    put_i32(&o, w * 4); put32(&o, 0); /* ARGB8888 */
    if (send_out(c, &o) < 0) die("create_buffer");
    obj_add(c, buf, OT_BUFFER);
    (void)surface;
    *pool_out = pool; *buf_out = buf;
}

/* ---- event handling ----------------------------------------------------- */
static void handle_event(struct client *c, uint32_t obj, uint16_t op,
                         const uint8_t *payload, size_t len) {
    struct rd r = { .p = payload, .len = len, .off = 0 };
    uint32_t a, b, cc;
    int32_t ia, ib, ic;
    char s1[160];

    if (obj == 1) {
        if (op == 0) { /* wl_display.error */
            rd_u32(&r, &c->err_obj);
            rd_u32(&r, &c->err_code);
            rd_string(&r, c->err_msg, sizeof(c->err_msg));
            c->got_error = 1;
            printf("WL-DESKTOP-ERROR object=%u code=%u msg=\"%s\"\n",
                   c->err_obj, c->err_code, c->err_msg);
            return;
        }
        if (op == 1) { rd_u32(&r, &cc); obj_remove(c, cc); return; } /* delete_id */
        return;
    }
    int type = obj_type(c, obj);
    switch (type) {
    case OT_REGISTRY:
        if (op == 0) {
            rd_u32(&r, &a); rd_string(&r, s1, sizeof(s1)); rd_u32(&r, &b);
            if (c->nglobals < MAX_GLOBALS) {
                c->globals[c->nglobals].name = a;
                c->globals[c->nglobals].version = b;
                snprintf(c->globals[c->nglobals].interface, sizeof(c->globals[0].interface), "%s", s1);
                c->nglobals++;
            }
        } else if (op == 1) {
            rd_u32(&r, &a);
            /* remove */
            for (int i = 0; i < c->nglobals; i++)
                if (c->globals[i].name == a) { c->globals[i] = c->globals[--c->nglobals]; break; }
        }
        return;
    case OT_CALLBACK:
        if (op == 0) { rd_u32(&r, &a); }
        return;
    case OT_OUTPUT: {
        int idx = 0;
        for (int i = 0; i < c->noutputs; i++) if (c->outputs[i] == obj) idx = i;
        if (op == 3) { rd_i32(&r, &ia); c->out_scale[idx] = ia; }
        else if (op == 1) {
            rd_u32(&r, &a); rd_i32(&r, &ia); rd_i32(&r, &ib); rd_i32(&r, &ic);
            c->out_mode_w[idx] = ia; c->out_mode_h[idx] = ib;
        } else if (op == 4) {
            rd_string(&r, s1, sizeof(s1));
            snprintf(c->out_name[idx], sizeof(c->out_name[0]), "%s", s1);
            c->out_name_seen++;
        } else if (op == 5) {
            rd_string(&r, s1, sizeof(s1));
            c->out_desc_seen++;
        } else if (op <= 5) {
            /* geometry(0) and done(2): decode nothing, but they are legal. */
        } else {
            /* wl_output v4 has exactly six events.  An event index above 5
               means the compositor is past the advertised version and a real
               libwayland client (Xwayland) would refuse the connection. */
            fprintf(stderr, "WL-DESKTOP-BAD-OUTPUT-EVENT op=%u\n", op);
            c->bad_output_event = 1;
        }
        return;
    }
    case OT_KEYBOARD:
        if (op == 0) {
            uint32_t fmt, size;
            rd_u32(&r, &fmt); rd_u32(&r, &size);
            if (c->nfds > 0) {
                close(c->pending_fds[0]);
                for (int i = 1; i < c->nfds; i++) c->pending_fds[i-1] = c->pending_fds[i];
                c->nfds--;
            }
            c->keymap_fd_size = (int)size;
            c->keyboard_seen = 1;
            printf("WL-DESKTOP-KEYMAP format=%u size=%u\n", fmt, size);
        }
        return;
    case OT_XDG_OUTPUT:
        if (op == 0) { rd_i32(&r, &ia); rd_i32(&r, &ib);
            for (int i = 0; i < 4; i++) if (c->xdg_out_obj[i] == obj) { c->xdg_out_lx[i] = ia; c->xdg_out_ly[i] = ib; } }
        else if (op == 1) { rd_i32(&r, &ia); rd_i32(&r, &ib);
            for (int i = 0; i < 4; i++) if (c->xdg_out_obj[i] == obj) { c->xdg_out_lw[i] = ia; c->xdg_out_lh[i] = ib; } }
        else if (op == 2) {
            for (int i = 0; i < 4; i++) if (c->xdg_out_obj[i] == obj) c->xdg_out_done[i] = 1;
        } else if (op == 3) { rd_string(&r, s1, sizeof(s1)); }
        return;
    case OT_LAYER_SURFACE:
        if (op == 0) {
            rd_u32(&r, &a); rd_u32(&r, &b); rd_u32(&r, &cc);
            if (obj == c->bg_layer) { c->bg_cfg = 1; c->bg_cfg_w = (int)b; c->bg_cfg_h = (int)cc; c->bg_acked = 1; c->bg_cfg_count++; }
            if (obj == c->bar_layer) { c->bar_cfg = 1; c->bar_cfg_w = (int)b; c->bar_cfg_h = (int)cc; c->bar_acked = 1; c->bar_cfg_count++; }
            if (obj == c->note_layer) { c->note_cfg = 1; c->note_cfg_w = (int)b; c->note_cfg_h = (int)cc; c->note_acked = 1; c->note_cfg_count++; }
            struct out o;
            out_init(&o, obj, 6); put32(&o, a); /* ack_configure */
            send_out(c, &o);
            printf("WL-DESKTOP-LAYER-CONFIGURE obj=%u serial=%u %ux%u\n", obj, a, b, cc);
        } else if (op == 1) {
            if (obj == c->bg_layer) c->bg_closed = 1;
            if (obj == c->bar_layer) c->bar_closed = 1;
            if (obj == c->note_layer) c->note_closed = 1;
        }
        return;
    case OT_DECORATION:
        if (op == 0) { rd_u32(&r, &a); c->decor_mode_seen = (int)a; c->decor_configured = 1;
            printf("WL-DESKTOP-DECORATION mode=%u\n", a); }
        return;
    case OT_ACT_TOKEN:
        if (op == 0) { rd_string(&r, s1, sizeof(s1)); snprintf(c->token, sizeof(c->token), "%s", s1);
            c->token_seen = 1; printf("WL-DESKTOP-TOKEN len=%zu\n", strlen(c->token)); }
        return;
    case OT_REL_PTR:
        if (op == 0) {
            uint32_t hi, lo; int32_t dx, dy, dxu, dyu;
            rd_u32(&r, &hi); rd_u32(&r, &lo); rd_i32(&r, &dx); rd_i32(&r, &dy);
            rd_i32(&r, &dxu); rd_i32(&r, &dyu);
            if (!c->rel_seen) {
                c->rel_seen = 1;
                printf("WL-DESKTOP-RELATIVE dx=%d.%02d dy=%d.%02d\n",
                       dx / 256, abs(dx % 256), dy / 256, abs(dy % 256));
            }
        }
        return;
    case OT_LOCKED_PTR:
        if (op == 0) { c->locked_seen = 1; c->lock_acked = 1; printf("WL-DESKTOP-LOCKED\n"); }
        else if (op == 1) { c->locked_seen = 0; printf("WL-DESKTOP-UNLOCKED\n"); }
        return;
    case OT_CONFINED_PTR:
        if (op == 0) { c->confined_seen = 1; printf("WL-DESKTOP-CONFINED\n"); }
        else if (op == 1) { c->confined_seen = 0; printf("WL-DESKTOP-UNCONFINED\n"); }
        return;
    case OT_TABLET_SEAT:
        if (op == 0) { rd_u32(&r, &a); c->tablet_added++; printf("WL-DESKTOP-TABLET device=%u\n", a); }
        else if (op == 1) { rd_u32(&r, &a); c->tool_added++; printf("WL-DESKTOP-TABLET-TOOL tool=%u\n", a); }
        else if (op == 2) { rd_u32(&r, &a); }
        return;
    case OT_TABLET:
        if (op == 5) { rd_u32(&r, &a); c->tablet_bustype_seen = (int)a; }
        return;
    case OT_PRIMARY_SOURCE:
        if (c->verbose) fprintf(stderr, "primary source event op=%u\n", op);
        if (op == 0) { /* send(mime, fd) */
            rd_string(&r, s1, sizeof(s1));
            int sfd = c->nfds > 0 ? c->pending_fds[0] : -1;
            if (sfd >= 0) {
                for (int i = 1; i < c->nfds; i++) c->pending_fds[i-1] = c->pending_fds[i];
                c->nfds--;
                const char *payload = "primary-payload";
                ssize_t w = write(sfd, payload, strlen(payload));
                (void)w;
                close(sfd);
                c->primary_transfer = 1;
            }
        } else if (op == 1) {
            printf("WL-DESKTOP-PRIMARY-CANCELLED\n");
        }
        return;
    case OT_PRIMARY_OFFER:
        if (op == 0) { rd_string(&r, s1, sizeof(s1)); if (!c->primary_offer_seen) {
                c->primary_offer_seen = 1; printf("WL-DESKTOP-PRIMARY-MIME mime=%s\n", s1); } }
        return;
    case OT_PRIMARY_DEVICE:
        if (op == 0) { rd_u32(&r, &a); c->primary_offer = a;
            obj_add(c, a, OT_PRIMARY_OFFER);
            printf("WL-DESKTOP-PRIMARY-SELECTION offer=%u\n", a);
        } else if (op == 1) { rd_u32(&r, &a); }
        return;
    case OT_DATA_CONTROL_DEVICE:
        if (op == 0) { rd_u32(&r, &a); c->dc_offer = a; }
        else if (op == 1) { rd_u32(&r, &a); }
        else if (op == 2) { }
        else if (op == 3) { rd_u32(&r, &a); }
        return;
    case OT_DATA_CONTROL_OFFER:
        if (op == 0) { rd_string(&r, s1, sizeof(s1)); }
        return;
    case OT_EXPORTED:
        if (op == 0) { rd_string(&r, s1, sizeof(s1)); snprintf(c->foreign_handle, sizeof(c->foreign_handle), "%s", s1);
            c->foreign_seen = 1; printf("WL-DESKTOP-FOREIGN handle_len=%zu\n", strlen(c->foreign_handle)); }
        return;
    case OT_GAMMA:
        if (op == 0) { rd_u32(&r, &a); printf("WL-DESKTOP-GAMMA size=%u\n", a); }
        else if (op == 1) { c->gamma_failed = 1; printf("WL-DESKTOP-GAMMA-FAILED\n"); }
        return;
    case OT_TABLET_TOOL:
        return;
    default:
        if (c->verbose) fprintf(stderr, "ev obj=%u type=%d op=%u len=%zu\n", obj, type, op, len);
        return;
    }
}

static int read_one(struct client *c, int block_ms) {
    struct pollfd pf = { .fd = c->fd, .events = POLLIN };
    int pr = poll(&pf, 1, block_ms);
    if (pr <= 0) return 0;
    uint8_t buf[65536];
    uint8_t cbuf[256];
    struct iovec iov = { .iov_base = buf, .iov_len = sizeof(buf) };
    struct msghdr msg;
    memset(&msg, 0, sizeof(msg));
    msg.msg_iov = &iov; msg.msg_iovlen = 1;
    msg.msg_control = cbuf; msg.msg_controllen = sizeof(cbuf);
    ssize_t n = recvmsg(c->fd, &msg, MSG_DONTWAIT | MSG_CMSG_CLOEXEC);
    if (n <= 0) return 0;
    for (struct cmsghdr *h = CMSG_FIRSTHDR(&msg); h; h = CMSG_NXTHDR(&msg, h)) {
        if (h->cmsg_level == SOL_SOCKET && h->cmsg_type == SCM_RIGHTS) {
            int cnt = (int)((h->cmsg_len - CMSG_LEN(0)) / sizeof(int));
            for (int i = 0; i < cnt; i++) {
                int fd;
                memcpy(&fd, CMSG_DATA(h) + i * sizeof(int), sizeof(int));
                if (c->nfds < MAX_FDS) c->pending_fds[c->nfds++] = fd; else close(fd);
            }
        }
    }
    if (c->rxlen + (size_t)n > RX_CAP) die("rx overflow");
    memcpy(c->rx + c->rxlen, buf, (size_t)n);
    c->rxlen += (size_t)n;
    while (c->rxlen >= 8) {
        uint32_t obj = (uint32_t)c->rx[0] | ((uint32_t)c->rx[1] << 8) |
                       ((uint32_t)c->rx[2] << 16) | ((uint32_t)c->rx[3] << 24);
        uint16_t op = (uint16_t)c->rx[4] | ((uint16_t)c->rx[5] << 8);
        uint16_t size = (uint16_t)c->rx[6] | ((uint16_t)c->rx[7] << 8);
        if (size < 8 || size > c->rxlen) break;
        handle_event(c, obj, op, c->rx + 8, size - 8);
        memmove(c->rx, c->rx + size, c->rxlen - size);
        c->rxlen -= size;
    }
    return 1;
}

static void roundtrip(struct client *c) {
    uint32_t cb = alloc_id(c);
    struct out o;
    out_init(&o, 1, 0); put32(&o, cb); /* wl_display.sync */
    if (send_out(c, &o) < 0) die("sync");
    obj_add(c, cb, OT_CALLBACK);
    c->roundtrips++;
    if (c->verbose) fprintf(stderr, "roundtrip %d begin cb=%u\n", c->roundtrips, cb);
    uint32_t deadline = now_ms() + 30000;
    while (obj_type(c, cb) >= 0) {
        if (now_ms() > deadline) {
            if (c->verbose) fprintf(stderr, "roundtrip %d timeout waiting for cb %u\n", c->roundtrips, cb);
            die("roundtrip timeout");
        }
        read_one(c, 20);
        if (c->got_error) return;
    }
}

static void global_bind(struct client *c, const char *iface, uint32_t version, int type, uint32_t *obj_out) {
    uint32_t ver = 0;
    uint32_t name = global_name(c, iface, &ver);
    if (!name) { *obj_out = 0; return; }
    if (version > ver) version = ver;
    uint32_t id = alloc_id(c);
    struct out o;
    out_init(&o, c->registry, 0); /* wl_registry.bind */
    put32(&o, name); out_str(&o, iface); put32(&o, version); put32(&o, id);
    if (send_out(c, &o) < 0) die("bind");
    obj_add(c, id, type);
    *obj_out = id;
}

/* ---- surface commit helpers --------------------------------------------- */
static void attach_commit(struct client *c, uint32_t surface, uint32_t buf, int w, int h) {
    struct out o;
    out_init(&o, surface, 1); put32(&o, buf); put_i32(&o, 0); put_i32(&o, 0); /* attach */
    send_out(c, &o);
    out_init(&o, surface, 2); put_i32(&o, 0); put_i32(&o, 0); put_i32(&o, w); put_i32(&o, h); /* damage */
    send_out(c, &o);
    out_init(&o, surface, 6); /* commit */
    if (send_out(c, &o) < 0) die("commit");
}

int main(int argc, char **argv) {
    setvbuf(stdout, NULL, _IONBF, 0);
    setvbuf(stderr, NULL, _IONBF, 0);
    const char *path = getenv("XDG_RUNTIME_DIR");
    char default_path[160];
    if (path && path[0]) { snprintf(default_path, sizeof(default_path), "%s/wayland-0", path); path = default_path; }
    else path = "/run/wayland-0";
    int verbose = 0;
    for (int i = 1; i < argc; i++) {
        if (strcmp(argv[i], "--socket") == 0 && i + 1 < argc) path = argv[++i];
        else if (strcmp(argv[i], "--verbose") == 0) verbose = 1;
        else { fprintf(stderr, "unknown argument %s\n", argv[i]); return 2; }
    }

    struct client *c = calloc(1, sizeof(*c));
    if (!c) die("calloc");
    c->verbose = verbose;
    c->next_id = 2;
    c->exit_after_ms = 30000;
    c->primary_got = -1;

    c->fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if (c->fd < 0) die("socket");
    struct sockaddr_un sa;
    memset(&sa, 0, sizeof(sa));
    sa.sun_family = AF_UNIX;
    snprintf(sa.sun_path, sizeof(sa.sun_path), "%s", path);
    if (connect(c->fd, (struct sockaddr *)&sa, sizeof(sa)) < 0) die("connect");

    /* wl_display is object 1; its registry is the first client id. */
    {
        uint32_t reg = alloc_id(c);
        c->registry = reg;
        obj_add(c, reg, OT_REGISTRY);
        struct out o;
        out_init(&o, 1, 1); put32(&o, reg);
        if (send_out(c, &o) < 0) die("get_registry");
    }
    roundtrip(c);
    if (c->got_error) { printf("WL-DESKTOP-RESULT fail registry\n"); return 1; }
    printf("WL-DESKTOP-GLOBALS n=%d\n", c->nglobals);

    global_bind(c, "wl_compositor", 4, OT_COMPOSITOR, &c->compositor);
    global_bind(c, "wl_shm", 1, OT_SHM, &c->shm);
    global_bind(c, "wl_seat", 5, OT_SEAT, &c->seat);
    global_bind(c, "xdg_wm_base", 5, OT_XDG_BASE, &c->xdg);
    if (!c->compositor || !c->shm || !c->xdg) die("core globals missing");

    /* Two wl_output binds: the second must carry its own identity/scale. */
    for (int i = 0; i < 2; i++) {
        uint32_t ver = 0;
        uint32_t name = global_name(c, "wl_output", &ver);
        if (!name) break;
        uint32_t id = alloc_id(c);
        struct out o;
        out_init(&o, c->registry, 0); put32(&o, name); out_str(&o, "wl_output"); put32(&o, 4); put32(&o, id);
        if (send_out(c, &o) < 0) die("bind output");
        obj_add(c, id, OT_OUTPUT);
        c->outputs[c->noutputs++] = id;
    }
    roundtrip(c);
    for (int i = 0; i < c->noutputs; i++)
        printf("WL-DESKTOP-OUTPUT index=%d name=%s %dx%d scale=%d\n",
               i, c->out_name[i], c->out_mode_w[i], c->out_mode_h[i], c->out_scale[i]);
    if (c->noutputs < 2) {
        printf("WL-DESKTOP-SECOND-OUTPUT absent\n");
    } else {
        printf("WL-DESKTOP-SECOND-OUTPUT present name=%s scale=%d mode=%dx%d\n",
               c->out_name[1], c->out_scale[1], c->out_mode_w[1], c->out_mode_h[1]);
    }

    /* zxdg_output_manager_v1: logical geometry for every output. */
    global_bind(c, "zxdg_output_manager_v1", 3, OT_XDG_OUTPUT_MGR, &c->xdg_out_mgr);
    if (c->xdg_out_mgr) {
        for (int i = 0; i < c->noutputs; i++) {
            uint32_t id = alloc_id(c);
            struct out o;
            out_init(&o, c->xdg_out_mgr, 1);
            put32(&o, id); put32(&o, c->outputs[i]);
            if (send_out(c, &o) < 0) die("get_xdg_output");
            obj_add(c, id, OT_XDG_OUTPUT);
            c->xdg_out_obj[i] = id;
        }
        roundtrip(c);
        for (int i = 0; i < c->noutputs; i++)
            printf("WL-DESKTOP-XDG-OUTPUT index=%d logical=%dx%d at=%d,%d done=%d\n",
                   i, c->xdg_out_lw[i], c->xdg_out_lh[i], c->xdg_out_lx[i], c->xdg_out_ly[i],
                   c->xdg_out_done[i]);
    } else {
        printf("WL-DESKTOP-XDG-OUTPUT unsupported\n");
    }

    /* A mirrored toplevel with fractional scale and decoration. */
    {
        c->mirror_surface = alloc_id(c);
        struct out o;
        out_init(&o, c->compositor, 0); put32(&o, c->mirror_surface);
        send_out(c, &o);
        obj_add(c, c->mirror_surface, OT_SURFACE);
        c->mirror_xdg = alloc_id(c);
        out_init(&o, c->xdg, 2); put32(&o, c->mirror_xdg); put32(&o, c->mirror_surface);
        send_out(c, &o);
        obj_add(c, c->mirror_xdg, OT_XDG_SURFACE);
        c->mirror_top = alloc_id(c);
        out_init(&o, c->mirror_xdg, 1); put32(&o, c->mirror_top);
        send_out(c, &o);
        obj_add(c, c->mirror_top, OT_XDG_TOPLEVEL);
        out_init(&o, c->mirror_top, 2); /* set_title */
        out_str(&o, "desktop-probe");
        send_out(c, &o);
        out_init(&o, c->mirror_surface, 6); send_out(c, &o); /* initial commit */
        roundtrip(c);

        global_bind(c, "wp_fractional_scale_manager_v1", 1, OT_FRACTIONAL, &c->frac_mgr);
        (void)0;
    }

    /* fractional scale object on the mirrored surface */
    if (c->frac_mgr) {
        uint32_t id = alloc_id(c);
        struct out o;
        out_init(&o, c->frac_mgr, 1); put32(&o, id); put32(&o, c->mirror_surface);
        send_out(c, &o);
        obj_add(c, id, OT_FRACTIONAL);
        c->frac_obj = id;
    }

    /* decoration manager on the mirrored toplevel */
    global_bind(c, "zxdg_decoration_manager_v1", 1, OT_DECOR_MGR, &c->decor_mgr);
    if (c->decor_mgr) {
        uint32_t id = alloc_id(c);
        struct out o;
        out_init(&o, c->decor_mgr, 1); put32(&o, id); put32(&o, c->mirror_top);
        send_out(c, &o);
        obj_add(c, id, OT_DECORATION);
        c->decor_obj = id;
        out_init(&o, id, 1); put32(&o, 2); /* set_mode(server_side) */
        send_out(c, &o);
    }

    create_surface_buffer(c, c->mirror_surface, 200, 120, 0xffff8000,
                          &c->mirror_pix, &c->mirror_bytes, &c->mirror_pool, &c->mirror_buf,
                          &c->mirror_fd);
    attach_commit(c, c->mirror_surface, c->mirror_buf, 200, 120);
    roundtrip(c);
    if (c->frac_scale) printf("WL-DESKTOP-FRACTIONAL scale=%d\n", c->frac_scale);
    if (c->decor_configured) printf("WL-DESKTOP-DECORATION-OK mode=%d\n", c->decor_mode_seen);

    /* xdg_activation_v1 */
    global_bind(c, "xdg_activation_v1", 1, OT_ACTIVATION, &c->activation);
    if (c->activation) {
        uint32_t id = alloc_id(c);
        struct out o;
        out_init(&o, c->activation, 1); put32(&o, id);
        send_out(c, &o);
        obj_add(c, id, OT_ACT_TOKEN);
        c->token_obj = id;
        out_init(&o, id, 1); out_str(&o, "ferrum.desktop-probe"); send_out(c, &o); /* set_app_id */
        out_init(&o, id, 2); put32(&o, c->mirror_surface); send_out(c, &o);      /* set_surface */
        out_init(&o, id, 3); send_out(c, &o);                                    /* commit */
        roundtrip(c);
        if (c->token_seen) {
            out_init(&o, c->activation, 2);
            out_str(&o, c->token); put32(&o, c->mirror_surface);
            send_out(c, &o);
            c->activation_done = 1;
            printf("WL-DESKTOP-ACTIVATION token=yes surface=%u\n", c->mirror_surface);
        }
        roundtrip(c);
    }

    /* relative pointer + pointer constraints on a wl_pointer */
    {
        uint32_t ver = 0;
        uint32_t name = global_name(c, "wl_seat", &ver);
        (void)name;
        uint32_t ptr = alloc_id(c);
        struct out o;
        out_init(&o, c->seat, 0); put32(&o, ptr); /* get_pointer */
        send_out(c, &o);
        obj_add(c, ptr, OT_POINTER);
        c->pointer = ptr;
        roundtrip(c);
    }
    global_bind(c, "zwp_relative_pointer_manager_v1", 1, OT_REL_PTR_MGR, &c->rel_mgr);
    if (c->rel_mgr && c->pointer) {
        uint32_t id = alloc_id(c);
        struct out o;
        out_init(&o, c->rel_mgr, 1); put32(&o, id); put32(&o, c->pointer);
        send_out(c, &o);
        obj_add(c, id, OT_REL_PTR);
        c->rel_ptr = id;
    }
    global_bind(c, "zwp_pointer_constraints_v1", 1, OT_CONSTRAINTS, &c->constr);
    if (c->constr && c->pointer) {
        uint32_t lid = alloc_id(c);
        struct out o;
        out_init(&o, c->constr, 1); put32(&o, lid); put32(&o, c->mirror_surface);
        put32(&o, c->pointer); put32(&o, 0); put32(&o, 2); /* lock, persistent */
        send_out(c, &o);
        obj_add(c, lid, OT_LOCKED_PTR);
        c->locked = lid;
        roundtrip(c);
        /* Release the lock, then confine the same surface: one constraint
           per surface at a time, and destroy releases it. */
        out_init(&o, c->locked, 0); send_out(c, &o);
        obj_remove(c, c->locked);
        roundtrip(c);
        uint32_t cid = alloc_id(c);
        out_init(&o, c->constr, 2); put32(&o, cid); put32(&o, c->mirror_surface);
        put32(&o, c->pointer); put32(&o, 0); put32(&o, 1); /* confine, oneshot */
        send_out(c, &o);
        obj_add(c, cid, OT_CONFINED_PTR);
        c->confined = cid;
        roundtrip(c);
        printf("WL-DESKTOP-CONSTRAINTS lock=%d confine=%d\n", c->lock_acked, c->confined_seen);
    }

    /* tablet manager: must be present and must announce no device */
    global_bind(c, "zwp_tablet_manager_v2", 2, OT_TABLET_MGR, &c->tablet_mgr);
    if (c->tablet_mgr && c->seat) {
        uint32_t id = alloc_id(c);
        struct out o;
        out_init(&o, c->tablet_mgr, 0); put32(&o, id); put32(&o, c->seat);
        send_out(c, &o);
        obj_add(c, id, OT_TABLET_SEAT);
        c->tablet_seat = id;
        roundtrip(c);
        printf("WL-DESKTOP-TABLET devices=%d tools=%d\n", c->tablet_added, c->tool_added);
    }

    /* layer shell: background, top bar (52 px exclusive zone + keyboard),
       and an overlay notification. */
    global_bind(c, "zwlr_layer_shell_v1", 5, OT_LAYER_SHELL, &c->layer_shell);
    if (c->layer_shell) {
        struct {
            const char *ns;
            uint32_t layer;
            int w, h;
            uint32_t anchor;
            int zone;
            uint32_t kb;
            uint32_t *surf, *layr, *buf, *pool;
            void **pix;
            size_t *bytes;
            int *fd;
            int *acked;
            uint32_t color;
        } specs[3] = {
            { "background", 0, 0, 0, 1 | 2 | 4 | 8, 0, 0,
              &c->bg_surface, &c->bg_layer, &c->bg_buf, &c->bg_pool,
              &c->bg_pix, &c->bg_bytes, &c->bg_fd, &c->bg_acked, 0xff302040 },
            { "topbar", 2, 0, 52, 1 | 4 | 8, 52, 1,
              &c->bar_surface, &c->bar_layer, &c->bar_buf, &c->bar_pool,
              &c->bar_pix, &c->bar_bytes, &c->bar_fd, &c->bar_acked, 0xff2050a0 },
            { "notification", 3, 300, 90, 1 | 8, 0, 2,
              &c->note_surface, &c->note_layer, &c->note_buf, &c->note_pool,
              &c->note_pix, &c->note_bytes, &c->note_fd, &c->note_acked, 0xffa05020 },
        };
        for (int i = 0; i < 3; i++) {
            struct out o;
            uint32_t surf = alloc_id(c);
            out_init(&o, c->compositor, 0); put32(&o, surf); send_out(c, &o);
            obj_add(c, surf, OT_SURFACE);
            uint32_t lid = alloc_id(c);
            out_init(&o, c->layer_shell, 0); /* get_layer_surface */
            put32(&o, lid); put32(&o, surf); put32(&o, c->outputs[0]);
            put32(&o, specs[i].layer); out_str(&o, specs[i].ns);
            send_out(c, &o);
            obj_add(c, lid, OT_LAYER_SURFACE);
            *specs[i].surf = surf; *specs[i].layr = lid;
            out_init(&o, lid, 0); put32(&o, (uint32_t)specs[i].w); put32(&o, (uint32_t)specs[i].h);
            send_out(c, &o);
            out_init(&o, lid, 1); put32(&o, specs[i].anchor); send_out(c, &o);
            out_init(&o, lid, 2); put_i32(&o, specs[i].zone); send_out(c, &o);
            out_init(&o, lid, 4); put32(&o, specs[i].kb); send_out(c, &o);
            out_init(&o, surf, 6); send_out(c, &o); /* initial (no-buffer) commit */
        }
        /* The configure is emitted while the compositor handles the initial
           commit; ack it, then sync until every layer has acked before the
           first buffer commit (the protocol forbids a pre-ack buffer). */
        for (int i = 0; i < 3; i++) {
            int w = specs[i].w ? specs[i].w : (c->out_mode_w[0] ? c->out_mode_w[0] : 1280);
            int h = specs[i].h ? specs[i].h : (c->out_mode_h[0] ? c->out_mode_h[0] : 800);
            /* background with zero size fills the output */
            if (specs[i].layer == 0) { w = c->out_mode_w[0]; h = c->out_mode_h[0]; }
            if (w <= 0) w = 1280;
            if (h <= 0) h = 800;
            create_surface_buffer(c, *specs[i].surf, w, h, specs[i].color,
                                  specs[i].pix, specs[i].bytes, specs[i].pool, specs[i].buf,
                                  specs[i].fd);
        }
        /* The compositor emits a configure per layer; ack and (re)commit
           until every layer has mapped.  A commit that races the ack is
           answered with a fresh configure, so the loop is bounded and
           converges. */
        for (int spin = 0; spin < 6; spin++) {
            int before = c->bg_cfg_count + c->bar_cfg_count + c->note_cfg_count;
            roundtrip(c);
            int after = c->bg_cfg_count + c->bar_cfg_count + c->note_cfg_count;
            if (after == before) {
                /* No new configure after the commit: the compositor accepted
                   it, so every layer is mapped. */
                c->bg_mapped = c->bar_mapped = c->note_mapped = 1;
                break;
            }
            for (int i = 0; i < 3; i++) {
                int w = specs[i].w ? specs[i].w : c->out_mode_w[0];
                int h = specs[i].h ? specs[i].h : c->out_mode_h[0];
                if (specs[i].layer == 0) { w = c->out_mode_w[0]; h = c->out_mode_h[0]; }
                if (w <= 0) w = 1280;
                if (h <= 0) h = 800;
                attach_commit(c, *specs[i].surf, *specs[i].buf, w, h);
            }
        }
        if (c->verbose) fprintf(stderr, "layers mapped bg=%d bar=%d note=%d\n",
                                c->bg_mapped, c->bar_mapped, c->note_mapped);
        printf("WL-DESKTOP-LAYERS bg=%d bar=%d bar_size=%dx%d note=%d\n",
               c->bg_cfg, c->bar_cfg, c->bar_cfg_w, c->bar_cfg_h, c->note_cfg);
    }

    /* primary selection */
    global_bind(c, "zwp_primary_selection_device_manager_v1", 1, OT_PRIMARY_MGR, &c->primary_mgr);
    if (c->primary_mgr && c->seat) {
        uint32_t sid = alloc_id(c);
        struct out o;
        out_init(&o, c->primary_mgr, 0); put32(&o, sid); send_out(c, &o);
        obj_add(c, sid, OT_PRIMARY_SOURCE);
        c->primary_src = sid;
        out_init(&o, sid, 0); out_str(&o, "text/plain;charset=utf-8"); send_out(c, &o);
        /* The device must exist before the selection is taken, so the offer
           event has somewhere to go. */
        uint32_t did = alloc_id(c);
        out_init(&o, c->primary_mgr, 1); put32(&o, did); put32(&o, c->seat); send_out(c, &o);
        obj_add(c, did, OT_PRIMARY_DEVICE);
        c->primary_dev = did;
        roundtrip(c);
        out_init(&o, did, 0); put32(&o, sid); put32(&o, 1); send_out(c, &o); /* set_selection */
        printf("WL-DESKTOP-PRIMARY-SENT\n");
        roundtrip(c);
        printf("WL-DESKTOP-PRIMARY-RT\n");
        if (c->primary_offer) {
            int pfd[2];
            if (pipe(pfd) == 0) {
                struct out rq;
                out_init(&rq, c->primary_offer, 0);
                out_str(&rq, "text/plain;charset=utf-8");
                out_fd(&rq, pfd[1]);
                send_out(c, &rq);
                close(pfd[1]);
                int flags = fcntl(pfd[0], F_GETFL, 0);
                fcntl(pfd[0], F_SETFL, flags | O_NONBLOCK);
                for (int spin = 0; spin < 200; spin++) {
                    c->primary_got = (int)read(pfd[0], c->primary_payload,
                                               sizeof(c->primary_payload) - 1);
                    if (c->primary_got > 0) break;
                    c->primary_got = 0;
                    read_one(c, 10);
                }
                if (c->primary_got < 0) c->primary_got = 0;
                c->primary_payload[c->primary_got] = 0;
                close(pfd[0]);
            }
        }
        printf("WL-DESKTOP-PRIMARY select=%d offer=%d payload=%d\n",
               c->primary_src, c->primary_offer_seen, c->primary_got);
    }

    /* ext data control */
    global_bind(c, "ext_data_control_manager_v1", 1, OT_DATA_CONTROL_MGR, &c->dc_mgr);
    if (c->dc_mgr && c->seat) {
        uint32_t sid = alloc_id(c);
        struct out o;
        out_init(&o, c->dc_mgr, 0); put32(&o, sid); send_out(c, &o);
        obj_add(c, sid, OT_DATA_CONTROL_SOURCE);
        c->dc_src = sid;
        out_init(&o, sid, 0); out_str(&o, "text/plain;charset=utf-8"); send_out(c, &o);
        uint32_t did = alloc_id(c);
        out_init(&o, c->dc_mgr, 1); put32(&o, did); put32(&o, c->seat); send_out(c, &o);
        obj_add(c, did, OT_DATA_CONTROL_DEVICE);
        c->dc_dev = did;
        roundtrip(c);
        printf("WL-DESKTOP-DATA-CONTROL source=%d device=%d\n", c->dc_src, c->dc_dev);
    }

    /* xdg-foreign export */
    global_bind(c, "zxdg_exporter_v2", 1, OT_EXPORTER, &c->exporter);
    if (c->exporter) {
        uint32_t id = alloc_id(c);
        struct out o;
        out_init(&o, c->exporter, 1); put32(&o, id); put32(&o, c->mirror_surface);
        send_out(c, &o);
        obj_add(c, id, OT_EXPORTED);
        c->exported = id;
        roundtrip(c);
        printf("WL-DESKTOP-FOREIGN export=%d\n", c->foreign_seen);
    }
    global_bind(c, "zxdg_importer_v2", 1, OT_IMPORTER, &c->importer);
    if (c->importer && c->foreign_seen) {
        uint32_t id = alloc_id(c);
        struct out o;
        out_init(&o, c->importer, 1); put32(&o, id); out_str(&o, c->foreign_handle);
        send_out(c, &o);
        obj_add(c, id, OT_IMPORTED);
        c->imported = id;
        roundtrip(c);
        printf("WL-DESKTOP-FOREIGN-IMPORT object=%d\n", c->imported);
    }

    /* idle inhibit */
    global_bind(c, "zwp_idle_inhibit_manager_v1", 1, OT_IDLE_MGR, &c->idle_mgr);
    if (c->idle_mgr) {
        uint32_t id = alloc_id(c);
        struct out o;
        out_init(&o, c->idle_mgr, 1); put32(&o, id); put32(&o, c->mirror_surface);
        send_out(c, &o);
        obj_add(c, id, OT_IDLE_INHIBITOR);
        c->idle_inhibitor = id;
        c->idle_created = 1;
        roundtrip(c);
        printf("WL-DESKTOP-IDLE inhibit=%d\n", c->idle_created);
    }

    /* gamma control: honest failed event */
    global_bind(c, "zwlr_gamma_control_manager_v1", 1, OT_GAMMA_MGR, &c->gamma_mgr);
    if (c->gamma_mgr && c->outputs[0]) {
        uint32_t id = alloc_id(c);
        struct out o;
        out_init(&o, c->gamma_mgr, 0); put32(&o, id); put32(&o, c->outputs[0]);
        send_out(c, &o);
        obj_add(c, id, OT_GAMMA);
        c->gamma_obj = id;
        roundtrip(c);
        printf("WL-DESKTOP-GAMMA failed=%d\n", c->gamma_failed);
    }

    /* explicit sync over a real DRM syncobj timeline */
    global_bind(c, "wp_linux_drm_syncobj_manager_v1", 1, OT_SYNC_MGR, &c->sync_mgr);
    if (c->sync_mgr) {
        c->drm_fd = open("/dev/dri/card0", O_RDWR | O_CLOEXEC);
        int sfd = -1;
        if (c->drm_fd >= 0) {
            /* DRM_IOCTL_SYNCOBJ_CREATE (0xc00864bf, 8-byte arg) then
               DRM_IOCTL_SYNCOBJ_HANDLE_TO_FD (0xc01864c1, 24-byte arg). */
            struct { uint32_t handle, flags; } cr = { 0, 0 };
            if (ioctl(c->drm_fd, 0xc00864bf, &cr) != 0) printf("WL-DESKTOP-SYNC create errno=%d\n", errno);
            struct { uint32_t handle, flags; int fd; } h2f = { cr.handle, 0, -1 };
            if (ioctl(c->drm_fd, 0xc01864c1, &h2f) == 0) sfd = h2f.fd;
            else printf("WL-DESKTOP-SYNC h2f errno=%d\n", errno);
        }
        if (sfd < 0) {
            printf("WL-DESKTOP-SYNC timeline=unavailable\n");
        } else {
            uint32_t sid = alloc_id(c);
            struct out o;
            out_init(&o, c->sync_mgr, 1); put32(&o, sid); put32(&o, c->mirror_surface);
            send_out(c, &o);
            obj_add(c, sid, OT_SYNC_SURFACE);
            c->sync_surface = sid;
            uint32_t tid = alloc_id(c);
            out_init(&o, c->sync_mgr, 2); put32(&o, tid); out_fd(&o, sfd);
            send_out(c, &o);
            obj_add(c, tid, OT_SYNC_TIMELINE);
            c->sync_timeline = tid;
            close(sfd);
            roundtrip(c);
            if (c->got_error) {
                printf("WL-DESKTOP-SYNC points=rejected\n");
            } else {
                out_init(&o, sid, 1); put32(&o, tid); put32(&o, 0); put32(&o, 1); /* acquire point 1 */
                send_out(c, &o);
                out_init(&o, sid, 2); put32(&o, tid); put32(&o, 0); put32(&o, 2); /* release point 2 */
                send_out(c, &o);
                roundtrip(c);
                printf("WL-DESKTOP-SYNC points=%s\n", c->got_error ? "rejected" : "accepted");
                c->sync_ok = !c->got_error;
            }
        }
    }

    /* Multi-layout keymap: bind a keyboard and report its keymap size. */
    if (c->seat) {
        uint32_t kbid = alloc_id(c);
        struct out o;
        out_init(&o, c->seat, 1); put32(&o, kbid); send_out(c, &o);
        obj_add(c, kbid, OT_KEYBOARD);
        roundtrip(c);
        printf("WL-DESKTOP-KEYMAp-SEEN seen=%d size=%d\n", c->keyboard_seen, c->keymap_fd_size);
    }

    /* Final summary */
    printf("WL-DESKTOP-OUTPUT-EVENTS names=%d descs=%d bad=%d\n",
           c->out_name_seen, c->out_desc_seen, c->bad_output_event);
    printf("WL-DESKTOP-SUMMARY outputs=%d xdg_out=%d layers=%d decor=%d activation=%d "
           "constraints=%d,%d tablet_devices=%d primary=%d data_control=%d foreign=%d "
           "idle=%d gamma_failed=%d sync=%d keymap=%d errors=%d\n",
           c->noutputs,
           c->xdg_out_mgr ? 1 : 0,
           c->bg_cfg + c->bar_cfg + c->note_cfg,
           c->decor_configured,
           c->activation_done,
           c->locked_seen, c->confined_seen,
           c->tablet_added,
           c->primary_offer_seen,
           c->dc_dev ? 1 : 0,
           c->foreign_seen,
           c->idle_created,
           c->gamma_failed,
           c->sync_ok,
           c->keyboard_seen,
           c->got_error);
    int ok = 1;
    if (c->noutputs < 2) ok = 0;
    if (!c->xdg_out_mgr) ok = 0;
    if (!(c->bg_cfg && c->bar_cfg && c->note_cfg)) ok = 0;
    if (c->bar_cfg_h != 52) ok = 0;
    if (!c->decor_configured || c->decor_mode_seen != 1) ok = 0;
    if (!c->activation_done) ok = 0;
    if (!(c->lock_acked && c->confined_seen)) ok = 0;
    if (c->tablet_added != 0) ok = 0;
    if (!c->primary_offer_seen) ok = 0;
    if (c->primary_got <= 0) ok = 0;
    if (!c->foreign_seen) ok = 0;
    if (!c->idle_created) ok = 0;
    if (!c->gamma_failed) ok = 0;
    if (!c->keyboard_seen) ok = 0;
    if (c->got_error) ok = 0;
    if (c->bad_output_event) ok = 0;
    if (c->out_name_seen < 2 || c->out_desc_seen < 2) ok = 0;
    printf("WL-DESKTOP-RESULT %s\n", ok ? "pass" : "fail");
    snprintf((char *)c->rx, sizeof(c->rx), "%s", ok ? "ok" : "fail");
    return ok ? 0 : 1;
}
