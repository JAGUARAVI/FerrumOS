/*
 * FerrumOS Wayland wire-protocol test client (static glibc Linux binary).
 *
 * There is deliberately no libwayland, no xdg-shell generator and no helper
 * library: every object id, opcode, string, array and SCM_RIGHTS descriptor
 * below is encoded/decoded by hand.  It creates an xdg toplevel with a wl_shm
 * ARGB8888 buffer (four coloured quadrants plus a centre marker), commits it,
 * waits for configure/ack and buffer release, and exits cleanly when the
 * compositor sends xdg_toplevel.close.
 *
 * Probe modes exercise the server's protocol-error and shm-validation paths.
 * `--data-test` opens two connections in one process and exercises real
 * wl_data_device_manager selection and drag-and-drop payloads: the only
 * clipboard/DnD bytes travel through pipe descriptors forwarded by the
 * compositor.
 *
 * `--sub-test` covers wl_subcompositor sync/desync and stacking,
 * `--popup-test` drives xdg_popup/xdg_positioner placement, grab and
 * popup_done from real QMP clicks, `--region-test` proves subsurface
 * input-region inheritance and fall-through, `--viewport-test` checks
 * wp_viewporter crop/scale plus wp_fractional_scale_v1, and `--touch-test`
 * proves that no touch capability or event is invented on a non-MT machine.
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

#define MAX_OBJ 128
#define MAX_GLOBALS 16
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
    OT_REGION,
    OT_DATA_MGR,
    OT_DATA_SOURCE,
    OT_DATA_DEVICE,
    OT_DATA_OFFER,
    OT_SUBCOMPOSITOR,
    OT_SUBSURFACE,
    OT_XDG_POSITIONER,
    OT_XDG_POPUP,
    OT_VIEWPORTER,
    OT_VIEWPORT,
    OT_FRACTIONAL_MANAGER,
    OT_FRACTIONAL,
    OT_TOUCH,
};

struct object {
    uint32_t id;
    int type;
};

struct global_info {
    uint32_t name;
    uint32_t version;
    char interface[64];
};

struct client {
    int fd;
    uint32_t next_id;
    struct object objs[MAX_OBJ];
    int nobjs;
    struct global_info globals[MAX_GLOBALS];
    int nglobals;
    uint32_t compositor, shm, seat, output, xdg, pointer, keyboard;
    uint32_t wait_cb;
    int wait_done;
    uint32_t frame_cb;
    int frame_done;
    int release_count;
    int configured;
    uint32_t configure_serial;
    int configure_count;
    int32_t cfg_w, cfg_h;
    uint32_t cfg_state_bits;
    int close_requested;
    int got_error;
    uint32_t err_obj, err_code;
    char err_msg[256];
    int pointer_enter, pointer_motion, pointer_button;
    int key_seen;
    int verbose;
    char name[32];
    uint32_t surface, xdg_surface, toplevel, buffer, pool;
    uint8_t rx[RX_CAP];
    size_t rxlen;
    int pending_fds[MAX_FDS];
    int nfds;

    /* wl_data_device_manager M1 test state. */
    uint32_t data_mgr, data_device, data_source, dnd_source;
    uint32_t pending_offer, sel_offer, dnd_offer;
    int pending_nmime, sel_nmime, dnd_nmime;
    char pending_mime[8][128];
    char sel_mime[8][128];
    char dnd_mime[8][128];
    uint32_t dnd_source_actions, dnd_action, dnd_enter_serial;
    int data_selection_count, data_enter_count, data_drop_count;
    int data_send_count, dnd_started, dnd_drop_performed, dnd_finished;
    int data_target_seen, data_cancelled, dnd_transfer_started;
    uint32_t last_button_serial;
    int start_drag_pending, dnd_phase;
    char clip_payload[128];
    int transfer_fd;
    char transfer[256];
    int transfer_len;
    int transfer_done;
    char transfer_expect[128];

    /* wl_subcompositor M1 test state. */
    uint32_t subcompositor;
    uint32_t sub_parent_obj, sub_child, sub_child2;
    uint32_t sub_obj, sub_obj2;
    int sub_test;

    /* xdg_popup / xdg_positioner test state. */
    int popup_test;
    int popup_stage;
    int popup_waiting_open;
    int popup_finished;
    int popup_configured;
    int popup_xdg_seen;
    int popup_done_seen;
    int popup_inner_seen;
    uint32_t popup_parent_xdg;
    uint32_t popup_surface, popup_xdg, popup_obj, popup_buffer;
    uint32_t popup_ready_cb;
    int popup_pending_check;
    int popup_cfg_x, popup_cfg_y, popup_cfg_w, popup_cfg_h;
    uint32_t popup_serial;

    /* input-region inheritance test state. */
    int region_test;
    int region_step;
    uint32_t region_parent, region_child;

    /* wp_viewporter / wp_fractional_scale_v1 test state. */
    int viewport_test;
    uint32_t viewporter, viewport, frac_mgr, frac_scale;
    int frac_scale_seen;

    /* wl_touch honesty test state. */
    int touch_test;
    uint32_t touch;
    int seat_caps;
    int touch_seen;

    /* xdg-shell v4/v5 and wl_surface output state. */
    int surface_enter_count;
    int surface_leave_count;
    uint32_t surface_enter_output;
    int bounds_count;
    int32_t bounds_w, bounds_h;
    int caps_count;
    uint32_t caps_bits;
    int repositioned_count;
    uint32_t repositioned_token;

    /* Tiling M1 client state: service post-map configure/ack/resize cycles
       and drive maximize/fullscreen from F11/F10. */
    int tiling_test;
    int tile_served;
    int tile_served_xdg;
    int xdg_configure_count;
    int tile_maximized;
    int tile_fullscreen;
    uint32_t tile_pool, tile_buffer;
    int tile_fd;
    void *tile_pix;
    size_t tile_pool_bytes;
    int out_w, out_h;
};

struct out {
    uint8_t b[OUT_CAP];
    size_t n;
    int fds[MAX_FDS];
    int nfds;
};

struct rd {
    const uint8_t *p;
    size_t len;
    size_t off;
};

static void die(const char *what) {
    fprintf(stderr, "WL-CLIENT-FAIL %s: %s\n", what, strerror(errno));
    fflush(stderr);
    exit(2);
}

static uint32_t now_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint32_t)((uint64_t)ts.tv_sec * 1000 + ts.tv_nsec / 1000000);
}

static void put32(struct out *o, uint32_t v) {
    if (o->n + 4 > sizeof(o->b)) {
        die("out overflow");
    }
    o->b[o->n++] = v & 0xff;
    o->b[o->n++] = (v >> 8) & 0xff;
    o->b[o->n++] = (v >> 16) & 0xff;
    o->b[o->n++] = (v >> 24) & 0xff;
}

static void out_init(struct out *o, uint32_t obj, uint16_t op) {
    memset(o, 0, sizeof(*o));
    o->n = 0;
    put32(o, obj);
    put32(o, 0);
    o->n = 8;
    o->b[4] = op & 0xff;
    o->b[5] = (op >> 8) & 0xff;
}

static void out_str(struct out *o, const char *s) {
    size_t len = strlen(s) + 1;
    put32(o, (uint32_t)len);
    if (o->n + len > sizeof(o->b)) {
        die("out string overflow");
    }
    memcpy(o->b + o->n, s, len);
    o->n += len;
    while (o->n % 4) {
        o->b[o->n++] = 0;
    }
}

static int send_out(struct client *c, struct out *o) {
    o->b[6] = o->n & 0xff;
    o->b[7] = (o->n >> 8) & 0xff;
    struct iovec iov = { .iov_base = o->b, .iov_len = o->n };
    uint8_t cbuf[16 + 4 * MAX_FDS];
    memset(cbuf, 0, sizeof(cbuf));
    struct msghdr msg;
    memset(&msg, 0, sizeof(msg));
    msg.msg_iov = &iov;
    msg.msg_iovlen = 1;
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
    if (n != (ssize_t)o->n) {
        return -1;
    }
    return 0;
}

static int rd_u32(struct rd *r, uint32_t *v) {
    if (r->off + 4 > r->len) {
        return -1;
    }
    *v = (uint32_t)r->p[r->off] | ((uint32_t)r->p[r->off + 1] << 8) |
         ((uint32_t)r->p[r->off + 2] << 16) | ((uint32_t)r->p[r->off + 3] << 24);
    r->off += 4;
    return 0;
}

static int rd_i32(struct rd *r, int32_t *v) {
    uint32_t u;
    if (rd_u32(r, &u) < 0) {
        return -1;
    }
    *v = (int32_t)u;
    return 0;
}

static int rd_string(struct rd *r, char *out, size_t cap) {
    uint32_t len;
    if (rd_u32(r, &len) < 0 || len == 0) {
        return -1;
    }
    size_t n = len < cap - 1 ? len - 1 : cap - 1;
    if (r->off + len > r->len) {
        return -1;
    }
    memcpy(out, r->p + r->off, n);
    out[n] = 0;
    r->off += (len + 3) & ~3u;
    if (r->off > r->len) {
        return -1;
    }
    return 0;
}

static int rd_opt_string(struct rd *r, char *out, size_t cap) {
    uint32_t len;
    if (rd_u32(r, &len) < 0) {
        return -1;
    }
    if (len == 0) {
        out[0] = 0;
        return 1; /* null */
    }
    if (r->off + len > r->len) {
        return -1;
    }
    size_t n = len < cap - 1 ? len - 1 : cap - 1;
    memcpy(out, r->p + r->off, n);
    out[n] = 0;
    r->off += (len + 3) & ~3u;
    return r->off <= r->len ? 0 : -1;
}

static int rd_skip_array(struct rd *r, uint32_t *len_out) {
    uint32_t len;
    if (rd_u32(r, &len) < 0 || r->off + len > r->len) {
        return -1;
    }
    if (len_out) {
        *len_out = len;
    }
    r->off += (len + 3) & ~3u;
    return r->off <= r->len ? 0 : -1;
}

static int rd_array_u32(struct rd *r, uint32_t *out, int cap, uint32_t *len_out) {
    uint32_t len;
    if (rd_u32(r, &len) < 0 || r->off + len > r->len || len % 4 != 0) {
        return -1;
    }
    int n = (int)(len / 4);
    if (n > cap) {
        n = cap;
    }
    for (int i = 0; i < n; i++) {
        uint32_t v;
        if (rd_u32(r, &v) < 0) {
            return -1;
        }
        out[i] = v;
    }
    size_t skip = len - (size_t)n * 4;
    r->off += skip + ((4 - (r->off % 4)) % 4);
    if (r->off > r->len) {
        return -1;
    }
    if (len_out) {
        *len_out = len / 4;
    }
    return 0;
}

static int obj_type(struct client *c, uint32_t id) {
    for (int i = 0; i < c->nobjs; i++) {
        if (c->objs[i].id == id) {
            return c->objs[i].type;
        }
    }
    return -1;
}

static void obj_add(struct client *c, uint32_t id, int type) {
    if (c->nobjs >= MAX_OBJ) {
        die("object table full");
    }
    c->objs[c->nobjs].id = id;
    c->objs[c->nobjs].type = type;
    c->nobjs++;
}

static void obj_remove(struct client *c, uint32_t id) {
    for (int i = 0; i < c->nobjs; i++) {
        if (c->objs[i].id == id) {
            c->objs[i] = c->objs[--c->nobjs];
            return;
        }
    }
}

static uint32_t alloc_id(struct client *c) {
    if (c->next_id == 0 || c->next_id >= 0xfe000000u) {
        die("object id exhausted");
    }
    return c->next_id++;
}

static int take_fd(struct client *c) {
    if (c->nfds <= 0) {
        return -1;
    }
    int fd = c->pending_fds[0];
    for (int i = 1; i < c->nfds; i++) {
        c->pending_fds[i - 1] = c->pending_fds[i];
    }
    c->nfds--;
    return fd;
}

static void print_fixed(const char *label, int32_t v) {
    printf("%s=%d.%02d", label, v / 256, abs(v % 256));
}

static void popup_open_next(struct client *c);
static void popup_after_done(struct client *c);
static const char *popup_stage_name(int stage);
static int popup_stage_count(void);
static uint32_t popup_stage_color(int stage);
static int roundtrip(struct client *c);
static void region_on_enter(struct client *c, uint32_t surface);

static void handle_event(struct client *c, uint32_t obj, uint16_t op,
                         const uint8_t *payload, size_t len) {
    struct rd r = { .p = payload, .len = len, .off = 0 };
    uint32_t a, b;
    int32_t ia, ib, ic, id;
    char s1[128], s2[128];
    int type = obj == 1 ? -2 : obj_type(c, obj);

    if (type == -2) {
        if (op == 0) {
            if (rd_u32(&r, &a) == 0 && rd_u32(&r, &b) == 0 &&
                rd_string(&r, c->err_msg, sizeof(c->err_msg)) == 0) {
                c->got_error = 1;
                c->err_obj = a;
                c->err_code = b;
                printf("WL-PROTOCOL-ERROR object=%u code=%u msg=\"%s\"\n",
                       a, b, c->err_msg);
                fflush(stdout);
            }
        } else if (op == 1) {
            if (rd_u32(&r, &a) == 0) {
                obj_remove(c, a);
            }
        }
        return;
    }
    if (type < 0) {
        return;
    }
    switch (type) {
    case OT_REGISTRY:
        if (op == 0 && rd_u32(&r, &a) == 0 &&
            rd_string(&r, s1, sizeof(s1)) == 0 && rd_u32(&r, &b) == 0) {
            if (c->nglobals < MAX_GLOBALS) {
                c->globals[c->nglobals].name = a;
                c->globals[c->nglobals].version = b;
                snprintf(c->globals[c->nglobals].interface,
                         sizeof(c->globals[0].interface), "%.63s", s1);
                c->nglobals++;
            }
            printf("WL-GLOBAL name=%u interface=%s version=%u\n", a, s1, b);
        }
        break;
    case OT_SURFACE:
        if (op == 1 && rd_u32(&r, &a) == 0) {
            c->surface_enter_count++;
            c->surface_enter_output = a;
            printf("WL-SURFACE-ENTER output=%u\n", a);
            fflush(stdout);
        } else if (op == 2 && rd_u32(&r, &a) == 0) {
            c->surface_leave_count++;
            printf("WL-SURFACE-LEAVE output=%u\n", a);
            fflush(stdout);
        }
        break;
    case OT_CALLBACK:
        if (op == 0 && rd_u32(&r, &a) == 0) {
            printf("WL-CALLBACK id=%u serial=%u\n", obj, a);
            if (obj == c->wait_cb) {
                c->wait_done = 1;
            }
            if (obj == c->frame_cb) {
                c->frame_done = 1;
            }
            if (c->popup_pending_check && obj == c->popup_ready_cb) {
                uint32_t col = popup_stage_color(c->popup_stage);
                printf("WL-POPUP-CHECK name=%s x=%d y=%d w=%d h=%d rgb=%d,%d,%d\n",
                       popup_stage_name(c->popup_stage), c->popup_cfg_x,
                       c->popup_cfg_y, c->popup_cfg_w, c->popup_cfg_h,
                       (col >> 16) & 0xff, (col >> 8) & 0xff, col & 0xff);
                fflush(stdout);
                c->popup_pending_check = 0;
            }
        }
        break;
    case OT_SHM:
        if (op == 0 && rd_u32(&r, &a) == 0) {
            printf("WL-SHM-FORMAT format=%u\n", a);
        }
        break;
    case OT_SEAT:
        if (op == 0 && rd_u32(&r, &a) == 0) {
            c->seat_caps = (int)a;
            printf("WL-SEAT-CAPS caps=%u\n", a);
            fflush(stdout);
        } else if (op == 1 && rd_string(&r, s1, sizeof(s1)) == 0) {
            printf("WL-SEAT-NAME name=%s\n", s1);
        }
        break;
    case OT_OUTPUT:
        if (op == 0) {
            if (rd_i32(&r, &ia) == 0 && rd_i32(&r, &ib) == 0 &&
                rd_i32(&r, &ic) == 0 && rd_i32(&r, &id) == 0) {
                uint32_t sub, trans;
                if (rd_u32(&r, &sub) == 0 && rd_string(&r, s1, sizeof(s1)) == 0 &&
                    rd_string(&r, s2, sizeof(s2)) == 0 && rd_u32(&r, &trans) == 0) {
                    printf("WL-OUTPUT-GEOMETRY %s %s\n", s1, s2);
                }
            }
        } else if (op == 1) {
            uint32_t flags, refresh;
            if (rd_u32(&r, &flags) == 0 && rd_i32(&r, &ia) == 0 &&
                rd_i32(&r, &ib) == 0 && rd_u32(&r, &refresh) == 0) {
                c->out_w = ia;
                c->out_h = ib;
                printf("WL-OUTPUT-MODE %dx%d refresh=%u flags=%u\n", ia, ib, refresh, flags);
            }
        } else if (op == 2) {
            printf("WL-OUTPUT-DONE\n");
        } else if (op == 3 && rd_i32(&r, &ia) == 0) {
            printf("WL-OUTPUT-SCALE %d\n", ia);
        }
        break;
    case OT_POINTER:
        if (op == 0) {
            uint32_t serial, surface;
            if (rd_u32(&r, &serial) == 0 && rd_u32(&r, &surface) == 0 &&
                rd_i32(&r, &ia) == 0 && rd_i32(&r, &ib) == 0) {
                c->pointer_enter++;
                printf("WL-POINTER-ENTER serial=%u surface=%u ", serial, surface);
                print_fixed("x", ia);
                print_fixed(" y", ib);
                printf("\n");
                if (c->region_test) {
                    printf("WL-REGION-ENTER surface=%u step=%d\n", surface, c->region_step);
                    fflush(stdout);
                    region_on_enter(c, surface);
                } else {
                    fflush(stdout);
                }
            }
        } else if (op == 1) {
            uint32_t serial, surface;
            if (rd_u32(&r, &serial) == 0 && rd_u32(&r, &surface) == 0) {
                printf("WL-POINTER-LEAVE serial=%u surface=%u\n", serial, surface);
            }
        } else if (op == 2) {
            uint32_t time;
            if (rd_u32(&r, &time) == 0 && rd_i32(&r, &ia) == 0 && rd_i32(&r, &ib) == 0) {
                c->pointer_motion++;
                printf("WL-POINTER-MOTION time=%u ", time);
                print_fixed("x", ia);
                print_fixed(" y", ib);
                printf("\n");
            }
        } else if (op == 3) {
            uint32_t serial, time, button, state;
            if (rd_u32(&r, &serial) == 0 && rd_u32(&r, &time) == 0 &&
                rd_u32(&r, &button) == 0 && rd_u32(&r, &state) == 0) {
                c->pointer_button++;
                if (button == 0x110 && state == 1) {
                    c->last_button_serial = serial;
                    if (c->dnd_phase && !c->dnd_started) {
                        c->start_drag_pending = 1;
                    }
                }
                printf("WL-POINTER-BUTTON serial=%u button=%u state=%u\n",
                       serial, button, state);
                fflush(stdout);
                if (c->popup_test && c->popup_waiting_open && button == 0x110 &&
                    state == 1) {
                    c->popup_serial = serial;
                    c->popup_waiting_open = 0;
                    popup_open_next(c);
                } else if (c->popup_test && !c->popup_waiting_open &&
                           button == 0x110 && state == 1) {
                    printf("WL-POPUP-INNER name=%s surface=%u\n",
                           popup_stage_name(c->popup_stage), c->popup_surface);
                    fflush(stdout);
                }
            }
        } else if (op == 4) {
            uint32_t time, axis;
            if (rd_u32(&r, &time) == 0 && rd_u32(&r, &axis) == 0 && rd_i32(&r, &ia) == 0) {
                printf("WL-POINTER-AXIS time=%u axis=%u value=%d\n", time, axis, ia);
            }
        } else if (op == 5) {
            printf("WL-POINTER-FRAME\n");
        }
        break;
    case OT_KEYBOARD:
        if (op == 0) {
            int fd = take_fd(c);
            uint32_t fmt, size;
            if (rd_u32(&r, &fmt) == 0 && rd_u32(&r, &size) == 0) {
                printf("WL-KEYMAP format=%u size=%u fd=%d\n", fmt, size, fd);
                if (fd >= 0) {
                    close(fd);
                }
            }
        } else if (op == 1) {
            uint32_t serial, surface, alen;
            if (rd_u32(&r, &serial) == 0 && rd_u32(&r, &surface) == 0 &&
                rd_skip_array(&r, &alen) == 0) {
                printf("WL-KEYBOARD-ENTER serial=%u surface=%u keys=%u\n",
                       serial, surface, alen / 4);
            }
        } else if (op == 2) {
            uint32_t serial, surface;
            if (rd_u32(&r, &serial) == 0 && rd_u32(&r, &surface) == 0) {
                printf("WL-KEYBOARD-LEAVE serial=%u surface=%u\n", serial, surface);
            }
        } else if (op == 3) {
            uint32_t serial, time, key, state;
            if (rd_u32(&r, &serial) == 0 && rd_u32(&r, &time) == 0 &&
                rd_u32(&r, &key) == 0 && rd_u32(&r, &state) == 0) {
                c->key_seen++;
                printf("WL-KEY serial=%u time=%u key=%u state=%u\n",
                       serial, time, key, state);
                fflush(stdout);
                if (c->tiling_test && state == 1 && c->toplevel) {
                    struct out ko;
                    if (key == 87) { /* F11: xdg_toplevel set/unset_maximized */
                        c->tile_maximized = !c->tile_maximized;
                        out_init(&ko, c->toplevel, c->tile_maximized ? 9 : 10);
                        send_out(c, &ko);
                        printf("WL-TILE-MAXIMIZE name=%s state=%d\n",
                               c->name, c->tile_maximized);
                    } else if (key == 68) { /* F10: set/unset_fullscreen */
                        c->tile_fullscreen = !c->tile_fullscreen;
                        out_init(&ko, c->toplevel, c->tile_fullscreen ? 11 : 12);
                        if (c->tile_fullscreen) {
                            put32(&ko, 0); /* NULL output */
                        }
                        send_out(c, &ko);
                        printf("WL-TILE-FULLSCREEN name=%s state=%d\n",
                               c->name, c->tile_fullscreen);
                    }
                    fflush(stdout);
                }
            }
        } else if (op == 4) {
            uint32_t serial, dep, lat, lock, group;
            if (rd_u32(&r, &serial) == 0 && rd_u32(&r, &dep) == 0 &&
                rd_u32(&r, &lat) == 0 && rd_u32(&r, &lock) == 0 &&
                rd_u32(&r, &group) == 0) {
                printf("WL-MODIFIERS serial=%u depressed=%u latched=%u locked=%u group=%u\n",
                       serial, dep, lat, lock, group);
            }
        } else if (op == 5) {
            uint32_t rate, delay;
            if (rd_u32(&r, &rate) == 0 && rd_u32(&r, &delay) == 0) {
                printf("WL-REPEAT rate=%u delay=%u\n", rate, delay);
            }
        }
        break;
    case OT_XDG_BASE:
        if (op == 0 && rd_u32(&r, &a) == 0) {
            struct out o;
            out_init(&o, obj, 3); /* xdg_wm_base.pong */
            put32(&o, a);
            send_out(c, &o);
            printf("WL-PING serial=%u\n", a);
        }
        break;
    case OT_XDG_SURFACE:
        if (op == 0 && rd_u32(&r, &a) == 0) {
            c->configure_serial = a;
            c->configured = 1;
            c->xdg_configure_count++;
            if (obj == c->popup_xdg) {
                c->popup_xdg_seen = 1;
            }
            printf("WL-XDG-CONFIGURE serial=%u\n", a);
            fflush(stdout);
            if (c->popup_test && obj == c->popup_xdg && c->popup_configured &&
                c->popup_buffer) {
                struct out o;
                out_init(&o, obj, 4); /* xdg_surface.ack_configure */
                put32(&o, a);
                send_out(c, &o);
                out_init(&o, c->popup_surface, 1); /* wl_surface.attach */
                put32(&o, c->popup_buffer);
                put32(&o, 0);
                put32(&o, 0);
                send_out(c, &o);
                out_init(&o, c->popup_surface, 2); /* wl_surface.damage */
                put32(&o, 0);
                put32(&o, 0);
                put32(&o, (uint32_t)c->popup_cfg_w);
                put32(&o, (uint32_t)c->popup_cfg_h);
                send_out(c, &o);
                out_init(&o, c->popup_surface, 6); /* wl_surface.commit */
                send_out(c, &o);
                /* Sync before the harness screenshots: the callback done is
                   delivered after the popup commit has been presented.  The
                   CHECK line is printed from the callback handler, never from
                   inside an event parse (no re-entrant protocol parsing). */
                c->popup_ready_cb = alloc_id(c);
                out_init(&o, 1, 0); /* wl_display.sync */
                put32(&o, c->popup_ready_cb);
                send_out(c, &o);
                obj_add(c, c->popup_ready_cb, OT_CALLBACK);
                c->popup_pending_check = 1;
            }
        }
        break;
    case OT_XDG_POPUP:
        if (op == 0) {
            int32_t px, py, pwid, phei;
            if (rd_i32(&r, &px) == 0 && rd_i32(&r, &py) == 0 &&
                rd_i32(&r, &pwid) == 0 && rd_i32(&r, &phei) == 0) {
                c->popup_cfg_x = px;
                c->popup_cfg_y = py;
                c->popup_cfg_w = pwid;
                c->popup_cfg_h = phei;
                c->popup_configured = 1;
                printf("WL-POPUP-CONFIGURE name=%s x=%d y=%d w=%d h=%d\n",
                       popup_stage_name(c->popup_stage), px, py, pwid, phei);
                fflush(stdout);
            }
        } else if (op == 1) {
            printf("WL-POPUP-DONE name=%s\n", popup_stage_name(c->popup_stage));
            fflush(stdout);
            c->popup_done_seen++;
            if (c->popup_test) {
                popup_after_done(c);
            }
        } else if (op == 2 && rd_u32(&r, &a) == 0) {
            /* xdg_popup.repositioned (since v3) */
            c->repositioned_count++;
            c->repositioned_token = a;
            printf("WL-POPUP-REPOSITIONED name=%s token=%u\n",
                   popup_stage_name(c->popup_stage), a);
            fflush(stdout);
        }
        break;
    case OT_XDG_TOPLEVEL:
        if (op == 0) {
            uint32_t alen = 0, vals[8];
            if (rd_i32(&r, &ia) == 0 && rd_i32(&r, &ib) == 0 &&
                rd_array_u32(&r, vals, 8, &alen) == 0) {
                c->cfg_w = ia;
                c->cfg_h = ib;
                c->cfg_state_bits = 0;
                for (uint32_t i = 0; i < alen && i < 8; i++) {
                    c->cfg_state_bits |= vals[i];
                }
                c->configure_count++;
                printf("WL-TOPLEVEL-CONFIGURE %dx%d states=%u bits=%u\n",
                       ia, ib, alen, c->cfg_state_bits);
                fflush(stdout);
            }
        } else if (op == 1) {
            c->close_requested = 1;
            printf("WL-CLOSE\n");
            fflush(stdout);
        } else if (op == 2) {
            /* xdg_toplevel.configure_bounds (since v4) */
            if (rd_i32(&r, &ia) == 0 && rd_i32(&r, &ib) == 0) {
                c->bounds_count++;
                c->bounds_w = ia;
                c->bounds_h = ib;
                printf("WL-TOPLEVEL-BOUNDS %dx%d\n", ia, ib);
                fflush(stdout);
            }
        } else if (op == 3) {
            /* xdg_toplevel.wm_capabilities (since v5) */
            uint32_t alen = 0, vals[8];
            if (rd_array_u32(&r, vals, 8, &alen) == 0) {
                c->caps_bits = 0;
                for (uint32_t i = 0; i < alen && i < 8; i++) {
                    c->caps_bits |= vals[i];
                }
                c->caps_count++;
                printf("WL-TOPLEVEL-CAPS n=%u bits=%u\n", alen, c->caps_bits);
                fflush(stdout);
            }
        }
        break;
    case OT_DATA_MGR:
        break;
    case OT_DATA_SOURCE:
        if (op == 0) {
            int nul = rd_opt_string(&r, s1, sizeof(s1));
            if (nul >= 0) {
                c->data_target_seen++;
                printf("WL-DATA-TARGET source=%u mime=%s\n", obj, nul ? "(null)" : s1);
            }
        } else if (op == 1) {
            int fd = take_fd(c);
            if (rd_string(&r, s1, sizeof(s1)) == 0) {
                const char *payload = (obj == c->dnd_source)
                    ? "ferrum-dnd-payload"
                    : (c->clip_payload[0] ? c->clip_payload
                                          : "ferrum-clipboard-payload");
                ssize_t n = -1;
                if (fd >= 0) {
                    n = write(fd, payload, strlen(payload));
                    close(fd);
                }
                c->data_send_count++;
                printf("WL-DATA-SEND source=%u mime=%s bytes=%ld\n",
                       obj, s1, (long)n);
                fflush(stdout);
            } else if (fd >= 0) {
                close(fd);
            }
        } else if (op == 2) {
            c->data_cancelled++;
            printf("WL-DATA-CANCELLED source=%u\n", obj);
        } else if (op == 3) {
            c->dnd_drop_performed++;
            printf("WL-DATA-DND-DROP-PERFORMED\n");
        } else if (op == 4) {
            c->dnd_finished++;
            printf("WL-DATA-DND-FINISHED\n");
            fflush(stdout);
        } else if (op == 5) {
            if (rd_u32(&r, &a) == 0) {
                c->dnd_action = a;
                printf("WL-DATA-ACTION source=%u action=%u\n", obj, a);
            }
        }
        break;
    case OT_DATA_DEVICE:
        if (op == 0) {
            if (rd_u32(&r, &a) == 0) {
                c->pending_offer = a;
                c->pending_nmime = 0;
                obj_add(c, a, OT_DATA_OFFER);
                printf("WL-DATA-OFFER id=%u\n", a);
            }
        } else if (op == 1) {
            uint32_t serial, surface;
            if (rd_u32(&r, &serial) == 0 && rd_u32(&r, &surface) == 0 &&
                rd_i32(&r, &ia) == 0 && rd_i32(&r, &ib) == 0 &&
                rd_u32(&r, &a) == 0) {
                c->data_enter_count++;
                c->dnd_enter_serial = serial;
                c->dnd_offer = a;
                c->dnd_nmime = c->pending_nmime;
                for (int i = 0; i < c->dnd_nmime; i++) {
                    snprintf(c->dnd_mime[i], sizeof(c->dnd_mime[i]), "%s",
                             c->pending_mime[i]);
                }
                printf("WL-DATA-ENTER serial=%u surface=%u id=%u x=%d.%02d y=%d.%02d mimes=%d\n",
                       serial, surface, a, ia / 256, abs(ia % 256),
                       ib / 256, abs(ib % 256), c->dnd_nmime);
                fflush(stdout);
            }
        } else if (op == 2) {
            printf("WL-DATA-LEAVE\n");
        } else if (op == 3) {
            uint32_t time;
            if (rd_u32(&r, &time) == 0 && rd_i32(&r, &ia) == 0 && rd_i32(&r, &ib) == 0) {
                printf("WL-DATA-MOTION time=%u x=%d.%02d y=%d.%02d\n",
                       time, ia / 256, abs(ia % 256), ib / 256, abs(ib % 256));
            }
        } else if (op == 4) {
            c->data_drop_count++;
            printf("WL-DATA-DROP offer=%u\n", c->dnd_offer);
            fflush(stdout);
            if (c->dnd_offer) {
                struct out o;
                out_init(&o, c->dnd_offer, 3); /* wl_data_offer.finish */
                send_out(c, &o);
            }
        } else if (op == 5) {
            if (rd_u32(&r, &a) == 0) {
                c->data_selection_count++;
                c->sel_offer = a;
                c->sel_nmime = a ? c->pending_nmime : 0;
                for (int i = 0; i < c->sel_nmime; i++) {
                    snprintf(c->sel_mime[i], sizeof(c->sel_mime[i]), "%s",
                             c->pending_mime[i]);
                }
                printf("WL-DATA-SELECTION id=%u mimes=%d", a, c->sel_nmime);
                for (int i = 0; i < c->sel_nmime; i++) {
                    printf(" %s", c->sel_mime[i]);
                }
                printf("\n");
                fflush(stdout);
            }
        }
        break;
    case OT_DATA_OFFER:
        if (op == 0) {
            if (rd_string(&r, s1, sizeof(s1)) == 0) {
                if (c->pending_nmime < 8) {
                    snprintf(c->pending_mime[c->pending_nmime],
                             sizeof(c->pending_mime[0]), "%s", s1);
                    c->pending_nmime++;
                }
                printf("WL-DATA-OFFER-MIME offer=%u mime=%s\n", obj, s1);
                fflush(stdout);
            }
        } else if (op == 1) {
            if (rd_u32(&r, &a) == 0) {
                c->dnd_source_actions = a;
                printf("WL-DATA-SOURCE-ACTIONS offer=%u actions=%u\n", obj, a);
            }
        } else if (op == 2) {
            if (rd_u32(&r, &a) == 0) {
                c->dnd_action = a;
                printf("WL-DATA-SELECTED-ACTION offer=%u action=%u\n", obj, a);
            }
        }
        break;
    case OT_FRACTIONAL:
        if (op == 0 && rd_u32(&r, &a) == 0) {
            c->frac_scale_seen = 1;
            printf("WL-FRACTIONAL-SCALE scale=%u\n", a);
            fflush(stdout);
        }
        break;
    case OT_TOUCH:
        if (op == 0) {
            uint32_t serial, time, surface, tid;
            int32_t tx, ty;
            if (rd_u32(&r, &serial) == 0 && rd_u32(&r, &time) == 0 &&
                rd_u32(&r, &surface) == 0 && rd_u32(&r, &tid) == 0 &&
                rd_i32(&r, &tx) == 0 && rd_i32(&r, &ty) == 0) {
                c->touch_seen++;
                printf("WL-TOUCH-DOWN serial=%u surface=%u id=%u x=%d y=%d\n",
                       serial, surface, tid, tx, ty);
                fflush(stdout);
            }
        } else if (op == 1) {
            uint32_t serial, time, tid;
            if (rd_u32(&r, &serial) == 0 && rd_u32(&r, &time) == 0 &&
                rd_u32(&r, &tid) == 0) {
                printf("WL-TOUCH-UP serial=%u id=%u\n", serial, tid);
            }
        } else if (op == 2) {
            uint32_t time, tid;
            int32_t tx, ty;
            if (rd_u32(&r, &time) == 0 && rd_u32(&r, &tid) == 0 &&
                rd_i32(&r, &tx) == 0 && rd_i32(&r, &ty) == 0) {
                printf("WL-TOUCH-MOTION id=%u x=%d y=%d\n", tid, tx, ty);
            }
        } else if (op == 3) {
            printf("WL-TOUCH-FRAME\n");
        } else if (op == 4) {
            printf("WL-TOUCH-CANCEL\n");
            fflush(stdout);
        }
        break;
    case OT_BUFFER:
        if (op == 0) {
            c->release_count++;
            printf("WL-BUFFER-RELEASE name=%s count=%d\n", c->name, c->release_count);
            fflush(stdout);
        }
        break;
    default:
        break;
    }
}

static int parse_rx(struct client *c) {
    size_t off = 0;
    while (c->rxlen - off >= 8) {
        uint8_t *p = c->rx + off;
        uint32_t obj = (uint32_t)p[0] | ((uint32_t)p[1] << 8) |
                       ((uint32_t)p[2] << 16) | ((uint32_t)p[3] << 24);
        uint16_t op = (uint16_t)p[4] | ((uint16_t)p[5] << 8);
        uint16_t size = (uint16_t)p[6] | ((uint16_t)p[7] << 8);
        if (size < 8 || size % 4 != 0) {
            printf("WL-CLIENT-PARSE-ERROR bad size %u\n", size);
            return -1;
        }
        if (size > c->rxlen - off) {
            break;
        }
        handle_event(c, obj, op, p + 8, size - 8);
        off += size;
        if (c->got_error) {
            c->rxlen = 0;
            return 0;
        }
    }
    if (off > 0) {
        memmove(c->rx, c->rx + off, c->rxlen - off);
        c->rxlen -= off;
    }
    return 0;
}

static int pump(struct client *c, int timeout_ms) {
    struct pollfd pfd = { .fd = c->fd, .events = POLLIN, .revents = 0 };
    int pr = poll(&pfd, 1, timeout_ms);
    if (pr < 0) {
        if (errno == EINTR) {
            return 0;
        }
        return -1;
    }
    if (pr == 0) {
        return 0;
    }
    if (pfd.revents & (POLLHUP | POLLERR)) {
        /* Drain any final error event before reporting EOF. */
    }
    uint8_t buf[8192];
    uint8_t cbuf[256];
    struct iovec iov = { .iov_base = buf, .iov_len = sizeof(buf) };
    struct msghdr msg;
    memset(&msg, 0, sizeof(msg));
    msg.msg_iov = &iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cbuf;
    msg.msg_controllen = sizeof(cbuf);
    ssize_t n = recvmsg(c->fd, &msg, 0);
    if (n <= 0) {
        return -1;
    }
    for (struct cmsghdr *h = CMSG_FIRSTHDR(&msg); h; h = CMSG_NXTHDR(&msg, h)) {
        if (h->cmsg_level == SOL_SOCKET && h->cmsg_type == SCM_RIGHTS) {
            int nf = (int)((h->cmsg_len - CMSG_LEN(0)) / sizeof(int));
            int *fds = (int *)CMSG_DATA(h);
            for (int i = 0; i < nf && c->nfds < MAX_FDS; i++) {
                c->pending_fds[c->nfds++] = fds[i];
            }
        }
    }
    if (c->rxlen + (size_t)n > sizeof(c->rx)) {
        printf("WL-CLIENT-PARSE-ERROR rx overflow\n");
        return -1;
    }
    memcpy(c->rx + c->rxlen, buf, (size_t)n);
    c->rxlen += (size_t)n;
    return parse_rx(c);
}

typedef int (*pred_fn)(struct client *);

static int wait_until(struct client *c, pred_fn pred, int timeout_ms) {
    uint32_t deadline = now_ms() + (uint32_t)timeout_ms;
    while (!pred(c)) {
        int left = (int)(deadline - now_ms());
        if ((int32_t)left <= 0) {
            return 0;
        }
        int r = pump(c, left < 50 ? left : 50);
        if (r < 0) {
            return c->got_error ? 0 : -1;
        }
    }
    return 1;
}

static int pred_sync(struct client *c) { return c->wait_done; }
static int pred_configured(struct client *c) { return c->configured; }
static int pred_ready(struct client *c) { return c->release_count > 0 && c->frame_done; }
static int pred_error(struct client *c) { return c->got_error; }

static uint32_t find_global(struct client *c, const char *name) {
    for (int i = 0; i < c->nglobals; i++) {
        if (strcmp(c->globals[i].interface, name) == 0) {
            return (uint32_t)i;
        }
    }
    return UINT32_MAX;
}

static void bind_global(struct client *c, const char *iface, uint32_t want_version,
                        int type, uint32_t *out_id) {
    uint32_t idx = find_global(c, iface);
    if (idx == UINT32_MAX) {
        printf("WL-CLIENT-FAIL missing global %s\n", iface);
        exit(2);
    }
    uint32_t ver = c->globals[idx].version;
    if (ver > want_version) {
        ver = want_version;
    }
    uint32_t id = alloc_id(c);
    struct out o;
    out_init(&o, 2, 0); /* wl_registry.bind */
    put32(&o, c->globals[idx].name);
    out_str(&o, iface);
    put32(&o, ver);
    put32(&o, id);
    if (send_out(c, &o) < 0) {
        die("bind send");
    }
    obj_add(c, id, type);
    *out_id = id;
}

static int make_socket(const char *path) {
    int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if (fd < 0) {
        die("socket");
    }
    struct sockaddr_un sa;
    memset(&sa, 0, sizeof(sa));
    sa.sun_family = AF_UNIX;
    if (strlen(path) >= sizeof(sa.sun_path)) {
        die("socket path too long");
    }
    strcpy(sa.sun_path, path);
    if (connect(fd, (struct sockaddr *)&sa, sizeof(sa)) < 0) {
        die("connect");
    }
    return fd;
}

static void initial_registry(struct client *c) {
    uint32_t reg = alloc_id(c);
    struct out o;
    out_init(&o, 1, 1); /* wl_display.get_registry */
    put32(&o, reg);
    send_out(c, &o);
    obj_add(c, reg, OT_REGISTRY);
    uint32_t cb = alloc_id(c);
    out_init(&o, 1, 0); /* wl_display.sync */
    put32(&o, cb);
    send_out(c, &o);
    obj_add(c, cb, OT_CALLBACK);
    c->wait_cb = cb;
    c->wait_done = 0;
    if (wait_until(c, pred_sync, 10000) != 1) {
        die("initial sync");
    }
}

static void bind_core_version(struct client *c, int with_input, uint32_t xdg_version);

static void bind_core(struct client *c, int with_input) {
    bind_core_version(c, with_input, 5);
}

static void bind_core_version(struct client *c, int with_input, uint32_t xdg_version) {
    bind_global(c, "wl_compositor", 4, OT_COMPOSITOR, &c->compositor);
    bind_global(c, "wl_shm", 1, OT_SHM, &c->shm);
    bind_global(c, "wl_seat", 5, OT_SEAT, &c->seat);
    bind_global(c, "wl_output", 3, OT_OUTPUT, &c->output);
    bind_global(c, "xdg_wm_base", xdg_version, OT_XDG_BASE, &c->xdg);
    if (with_input) {
        uint32_t id = alloc_id(c);
        struct out o;
        out_init(&o, c->seat, 0); /* wl_seat.get_pointer */
        put32(&o, id);
        send_out(c, &o);
        obj_add(c, id, OT_POINTER);
        c->pointer = id;
        id = alloc_id(c);
        out_init(&o, c->seat, 1); /* wl_seat.get_keyboard */
        put32(&o, id);
        send_out(c, &o);
        obj_add(c, id, OT_KEYBOARD);
        c->keyboard = id;
    }
    uint32_t cb = alloc_id(c);
    struct out o;
    out_init(&o, 1, 0);
    put32(&o, cb);
    send_out(c, &o);
    obj_add(c, cb, OT_CALLBACK);
    c->wait_cb = cb;
    c->wait_done = 0;
    if (wait_until(c, pred_sync, 10000) != 1) {
        die("bind sync");
    }
}

static void create_toplevel(struct client *c, int width, int height) {
    struct out o;
    c->surface = alloc_id(c);
    out_init(&o, c->compositor, 0); /* wl_compositor.create_surface */
    put32(&o, c->surface);
    send_out(c, &o);
    obj_add(c, c->surface, OT_SURFACE);

    c->xdg_surface = alloc_id(c);
    out_init(&o, c->xdg, 2); /* xdg_wm_base.get_xdg_surface */
    put32(&o, c->xdg_surface);
    put32(&o, c->surface);
    send_out(c, &o);
    obj_add(c, c->xdg_surface, OT_XDG_SURFACE);

    c->toplevel = alloc_id(c);
    out_init(&o, c->xdg_surface, 1); /* xdg_surface.get_toplevel */
    put32(&o, c->toplevel);
    send_out(c, &o);
    obj_add(c, c->toplevel, OT_XDG_TOPLEVEL);

    out_init(&o, c->toplevel, 2); /* xdg_toplevel.set_title */
    out_str(&o, c->tiling_test ? c->name : "wl-shm-client");
    send_out(c, &o);
    out_init(&o, c->toplevel, 3); /* xdg_toplevel.set_app_id */
    out_str(&o, "ferrum.test.wlshm");
    send_out(c, &o);

    out_init(&o, c->surface, 6); /* wl_surface.commit (no buffer) */
    send_out(c, &o);
    if (wait_until(c, pred_configured, 10000) != 1) {
        die("xdg configure");
    }
    out_init(&o, c->xdg_surface, 4); /* ack_configure */
    put32(&o, c->configure_serial);
    send_out(c, &o);
    (void)width;
    (void)height;
}

static uint32_t grid_color(int x, int y, int w, int h, int variant) {
    int cx = w / 2, cy = h / 2;
    int mw = variant == 2 ? 40 : 64;
    if (abs(x - cx) < mw && abs(y - cy) < mw) {
        return variant == 2 ? 0xFFFFFFFFu : 0xFFFF00FFu;
    }
    if (variant == 1 && x >= 300 && x < 316 && y >= 10 && y < 26) {
        return 0x800000FFu; /* half-alpha blue: exercises the ARGB blend path */
    }
    if (variant == 2) {
        if (x < cx && y < cy) return 0xFF00FFFFu; /* cyan */
        if (x >= cx && y < cy) return 0xFFFFFF00u; /* yellow */
        if (x < cx) return 0xFFFF8000u; /* orange */
        return 0xFF8000FFu; /* purple */
    }
    if (x < cx && y < cy) return 0xFFFF0000u; /* red */
    if (x >= cx && y < cy) return 0xFF00FF00u; /* green */
    if (x < cx) return 0xFF0000FFu; /* blue */
    return 0xFFFFFFFFu; /* white */
}

static void commit_buffer(struct client *c, int width, int height, int variant,
                          int scale, int atx, int aty, int xrgb) {
    uint32_t format = xrgb ? 1u : 0u; /* XRGB8888 : ARGB8888 */
    size_t stride = (size_t)width * 4;
    int reuse = c->tiling_test && c->tile_pool != 0;
    uint32_t *pix = NULL;
    if (reuse) {
        /* Tiling changes size repeatedly.  Reuse one full-output pool instead
           of importing a fresh 2-4 MiB pool per configure; the native
           compositor's shared-mapping window is 32 MiB. */
        if (width > c->out_w || height > c->out_h) {
            reuse = 0;
        } else {
            c->pool = c->tile_pool;
            pix = (uint32_t *)c->tile_pix;
        }
    }
    if (!reuse) {
        size_t pool_w = (size_t)width;
        size_t pool_h = (size_t)height;
        if (c->tiling_test) {
            if (c->out_w > 0 && (size_t)c->out_w > pool_w) {
                pool_w = (size_t)c->out_w;
            }
            if (c->out_h > 0 && (size_t)c->out_h > pool_h) {
                pool_h = (size_t)c->out_h;
            }
        }
        size_t pool_bytes = pool_w * 4 * pool_h;
        int mfd = (int)syscall(SYS_memfd_create, "wl-shm", MFD_CLOEXEC);
        if (mfd < 0) {
            die("memfd_create");
        }
        if (ftruncate(mfd, (off_t)pool_bytes) != 0) {
            die("ftruncate");
        }
        pix = mmap(NULL, pool_bytes, PROT_READ | PROT_WRITE, MAP_SHARED, mfd, 0);
        if (pix == MAP_FAILED) {
            die("mmap shm");
        }
        if (c->tiling_test) {
            c->tile_fd = mfd;
            c->tile_pix = pix;
            c->tile_pool_bytes = pool_bytes;
        }
        c->pool = alloc_id(c);
        struct out o;
        out_init(&o, c->shm, 0); /* wl_shm.create_pool */
        put32(&o, c->pool);
        put32(&o, (uint32_t)pool_bytes);
        o.fds[o.nfds++] = mfd;
        if (send_out(c, &o) < 0) {
            die("create_pool send");
        }
        obj_add(c, c->pool, OT_POOL);
    }
    for (int y = 0; y < height; y++) {
        for (int x = 0; x < width; x++) {
            pix[(size_t)y * (size_t)(width) + (size_t)x] = grid_color(x, y, width, height, variant);
        }
    }

    struct out o;
    c->buffer = alloc_id(c);
    out_init(&o, c->pool, 0); /* wl_shm_pool.create_buffer */
    put32(&o, c->buffer);
    put32(&o, 0);
    put32(&o, (uint32_t)width);
    put32(&o, (uint32_t)height);
    put32(&o, (uint32_t)stride);
    put32(&o, format);
    if (send_out(c, &o) < 0) {
        die("create_buffer send");
    }
    obj_add(c, c->buffer, OT_BUFFER);

    if (scale != 1) {
        out_init(&o, c->surface, 8); /* wl_surface.set_buffer_scale */
        put32(&o, (uint32_t)scale);
        send_out(c, &o);
    }
    out_init(&o, c->surface, 1); /* wl_surface.attach */
    put32(&o, c->buffer);
    put32(&o, (uint32_t)atx);
    put32(&o, (uint32_t)aty);
    send_out(c, &o);

    out_init(&o, c->surface, 2); /* wl_surface.damage */
    put32(&o, 0);
    put32(&o, 0);
    put32(&o, (uint32_t)width);
    put32(&o, (uint32_t)height);
    send_out(c, &o);

    c->frame_cb = alloc_id(c);
    out_init(&o, c->surface, 3); /* wl_surface.frame */
    put32(&o, c->frame_cb);
    send_out(c, &o);
    obj_add(c, c->frame_cb, OT_CALLBACK);

    out_init(&o, c->surface, 6); /* wl_surface.commit */
    send_out(c, &o);
    c->release_count = 0;
    c->frame_done = 0;
    if (wait_until(c, pred_ready, 20000) != 1) {
        printf("WL-CLIENT-FAIL no buffer release/frame callback\n");
        exit(3);
    }
}

static void bind_data_device(struct client *c) {
    bind_global(c, "wl_data_device_manager", 3, OT_DATA_MGR, &c->data_mgr);
    uint32_t id = alloc_id(c);
    struct out o;
    out_init(&o, c->data_mgr, 1); /* wl_data_device_manager.get_data_device */
    put32(&o, id);
    put32(&o, c->seat);
    if (send_out(c, &o) < 0) {
        die("get_data_device send");
    }
    obj_add(c, id, OT_DATA_DEVICE);
    c->data_device = id;
}

static uint32_t make_data_source(struct client *c) {
    uint32_t id = alloc_id(c);
    struct out o;
    out_init(&o, c->data_mgr, 0); /* wl_data_device_manager.create_data_source */
    put32(&o, id);
    if (send_out(c, &o) < 0) {
        die("create_data_source send");
    }
    obj_add(c, id, OT_DATA_SOURCE);
    return id;
}

static void source_offer(struct client *c, uint32_t source, const char *mime) {
    struct out o;
    out_init(&o, source, 0); /* wl_data_source.offer */
    out_str(&o, mime);
    send_out(c, &o);
}

static void source_set_actions(struct client *c, uint32_t source, uint32_t actions) {
    struct out o;
    out_init(&o, source, 2); /* wl_data_source.set_actions */
    put32(&o, actions);
    send_out(c, &o);
}

static void set_selection(struct client *c, uint32_t source, uint32_t serial) {
    struct out o;
    out_init(&o, c->data_device, 1); /* wl_data_device.set_selection */
    put32(&o, source);
    put32(&o, serial);
    send_out(c, &o);
}

static int start_transfer(struct client *c, uint32_t offer, const char *mime,
                          const char *expect) {
    int p[2];
    if (pipe(p) != 0) {
        return -1;
    }
    struct out o;
    out_init(&o, offer, 1); /* wl_data_offer.receive */
    out_str(&o, mime);
    o.fds[o.nfds++] = p[1];
    if (send_out(c, &o) < 0) {
        close(p[0]);
        close(p[1]);
        return -1;
    }
    close(p[1]);
    int flags = fcntl(p[0], F_GETFL, 0);
    fcntl(p[0], F_SETFL, flags | O_NONBLOCK);
    c->transfer_fd = p[0];
    c->transfer_len = 0;
    c->transfer_done = 0;
    snprintf(c->transfer_expect, sizeof(c->transfer_expect), "%s", expect);
    return 0;
}

static void pump_transfer(struct client *c) {
    if (c->transfer_fd < 0) {
        return;
    }
    for (;;) {
        if (c->transfer_len >= (int)sizeof(c->transfer) - 1) {
            close(c->transfer_fd);
            c->transfer_fd = -1;
            return;
        }
        ssize_t n = read(c->transfer_fd, c->transfer + c->transfer_len,
                         sizeof(c->transfer) - 1 - (size_t)c->transfer_len);
        if (n > 0) {
            c->transfer_len += (int)n;
            continue;
        }
        if (n == 0) {
            close(c->transfer_fd);
            c->transfer_fd = -1;
            c->transfer[c->transfer_len] = 0;
            c->transfer_done = 1;
            printf("WL-DATA-PAYLOAD client=%s len=%d value=\"%s\" expect=\"%s\"\n",
                   c->name, c->transfer_len, c->transfer, c->transfer_expect);
            if (c->transfer_expect[0] &&
                strcmp(c->transfer, c->transfer_expect) != 0) {
                printf("WL-DATA-PAYLOAD-MISMATCH client=%s\n", c->name);
            }
            fflush(stdout);
            return;
        }
        if (errno == EAGAIN || errno == EINTR) {
            return;
        }
        close(c->transfer_fd);
        c->transfer_fd = -1;
        return;
    }
}

static int pump_pair(struct client *a, struct client *b, int timeout_ms) {
    if (pump(a, timeout_ms) < 0) {
        return -1;
    }
    if (pump(b, 0) < 0) {
        return -1;
    }
    pump_transfer(a);
    pump_transfer(b);
    return 0;
}

static int has_sel_mime(struct client *c, const char *mime) {
    for (int i = 0; i < c->sel_nmime; i++) {
        if (strcmp(c->sel_mime[i], mime) == 0) {
            return 1;
        }
    }
    return 0;
}

static int has_dnd_mime(struct client *c, const char *mime) {
    for (int i = 0; i < c->dnd_nmime; i++) {
        if (strcmp(c->dnd_mime[i], mime) == 0) {
            return 1;
        }
    }
    return 0;
}

/*
 * Two independent AF_UNIX connections inside one Linux-ABI process make the
 * clipboard and DnD transfer deterministic: the source and target are real
 * protocol peers, but the test can pump both event queues without sleeps or
 * guessing which client receives focus first.  QMP injects the pointer press
 * and drop for DnD; payload bytes travel only through the pipe descriptor
 * forwarded by the compositor.
 */
static int data_selftest(struct client *a, struct client *b) {
    const char *clip_mime = "text/plain;charset=utf-8";
    const char *clip_payload = "ferrum-clipboard-payload";
    const char *dnd_mime = "text/plain;charset=utf-8";
    const char *dnd_payload = "ferrum-dnd-payload";
    struct out o;

    initial_registry(a);
    bind_core(a, 1);
    create_toplevel(a, 320, 240);
    commit_buffer(a, 320, 240, 1, 1, 0, 0, 0);
    initial_registry(b);
    bind_core(b, 1);
    create_toplevel(b, 320, 240);
    commit_buffer(b, 320, 240, 1, 1, 0, 0, 0);
    bind_data_device(a);
    bind_data_device(b);
    pump_pair(a, b, 20);

    printf("WL-DATA-SURFACES source=%u target=%u\n",
           (unsigned)a->surface, (unsigned)b->surface);

    a->data_source = make_data_source(a);
    source_offer(a, a->data_source, clip_mime);
    source_offer(a, a->data_source, "text/html");
    set_selection(a, a->data_source, 1);
    printf("WL-DATA-CLIPBOARD-SET source=%u\n", (unsigned)a->data_source);
    fflush(stdout);

    uint32_t deadline = now_ms() + 30000;
    while (!(b->data_selection_count > 0 && b->sel_offer != 0)) {
        if ((int32_t)(deadline - now_ms()) <= 0) {
            printf("WL-DATA-FAIL no selection offer\n");
            return 5;
        }
        if (pump_pair(a, b, 50) < 0) {
            printf("WL-DATA-FAIL pump selection\n");
            return 5;
        }
    }
    if (!has_sel_mime(b, clip_mime) || !has_sel_mime(b, "text/html")) {
        printf("WL-DATA-FAIL selection mime list\n");
        return 5;
    }
    printf("WL-DATA-CLIPBOARD-OFFER offer=%u\n", (unsigned)b->sel_offer);

    out_init(&o, b->sel_offer, 0); /* wl_data_offer.accept */
    put32(&o, 1);
    out_str(&o, clip_mime);
    send_out(b, &o);
    if (start_transfer(b, b->sel_offer, clip_mime, clip_payload) != 0) {
        printf("WL-DATA-FAIL clipboard receive\n");
        return 5;
    }

    deadline = now_ms() + 30000;
    while (!b->transfer_done) {
        if ((int32_t)(deadline - now_ms()) <= 0) {
            printf("WL-DATA-FAIL clipboard timeout sends=%d\n", a->data_send_count);
            return 5;
        }
        if (pump_pair(a, b, 50) < 0) {
            printf("WL-DATA-FAIL pump clipboard\n");
            return 5;
        }
    }
    if (strcmp(b->transfer, clip_payload) != 0) {
        printf("WL-DATA-FAIL clipboard payload \"%s\"\n", b->transfer);
        return 5;
    }
    printf("WL-DATA-CLIPBOARD-OK payload=\"%s\" source_sends=%d\n",
           b->transfer, a->data_send_count);
    fflush(stdout);

    out_init(&o, b->sel_offer, 2); /* wl_data_offer.destroy */
    send_out(b, &o);
    b->sel_offer = 0;
    b->sel_nmime = 0;

    a->dnd_source = make_data_source(a);
    source_offer(a, a->dnd_source, dnd_mime);
    source_set_actions(a, a->dnd_source, 3); /* copy|move */
    a->dnd_phase = 1;
    b->dnd_phase = 1;
    printf("WL-DATA-DND-READY source=%u origin=%u\n",
           (unsigned)a->dnd_source, (unsigned)a->surface);
    fflush(stdout);

    deadline = now_ms() + 60000;
    while (a->dnd_finished == 0 || b->transfer_done == 0 || b->data_drop_count == 0) {
        if ((int32_t)(deadline - now_ms()) <= 0) {
            printf("WL-DATA-FAIL dnd timeout started=%d enter=%d drop=%d fin=%d xfer=%d\n",
                   a->dnd_started, b->data_enter_count, b->data_drop_count,
                   a->dnd_finished, b->transfer_done);
            return 5;
        }
        if (pump_pair(a, b, 30) < 0) {
            printf("WL-DATA-FAIL pump dnd\n");
            return 5;
        }
        if (a->start_drag_pending && !a->dnd_started) {
            a->start_drag_pending = 0;
            out_init(&o, a->data_device, 0); /* wl_data_device.start_drag */
            put32(&o, a->dnd_source);
            put32(&o, a->surface);
            put32(&o, 0);
            put32(&o, a->last_button_serial);
            send_out(a, &o);
            a->dnd_started = 1;
            printf("WL-DATA-DND-STARTED serial=%u\n", a->last_button_serial);
            fflush(stdout);
        }
        if (b->dnd_offer && !b->dnd_transfer_started && b->dnd_nmime > 0) {
            if (!has_dnd_mime(b, dnd_mime)) {
                printf("WL-DATA-FAIL dnd mime list\n");
                return 5;
            }
            out_init(&o, b->dnd_offer, 0); /* wl_data_offer.accept */
            put32(&o, b->dnd_enter_serial);
            out_str(&o, dnd_mime);
            send_out(b, &o);
            out_init(&o, b->dnd_offer, 4); /* wl_data_offer.set_actions */
            put32(&o, 3); /* copy|move supported */
            put32(&o, 1); /* prefer copy */
            send_out(b, &o);
            if (start_transfer(b, b->dnd_offer, dnd_mime, dnd_payload) != 0) {
                printf("WL-DATA-FAIL dnd receive\n");
                return 5;
            }
            b->dnd_transfer_started = 1;
            printf("WL-DATA-DND-ACCEPT offer=%u actions=%u\n",
                   (unsigned)b->dnd_offer, b->dnd_source_actions);
            fflush(stdout);
        }
    }
    if (strcmp(b->transfer, dnd_payload) != 0) {
        printf("WL-DATA-FAIL dnd payload \"%s\"\n", b->transfer);
        return 5;
    }
    if (!a->dnd_drop_performed) {
        printf("WL-DATA-FAIL dnd_drop_performed missing\n");
        return 5;
    }
    printf("WL-DATA-DND-OK payload=\"%s\" action=%u target_actions=%u\n",
           b->transfer, b->dnd_action, b->dnd_source_actions);
    printf("WL-DATA-ALL-OK clipboard=\"%s\" dnd=\"%s\"\n", clip_payload, dnd_payload);
    fflush(stdout);
    return 0;
}

static void sync_now(struct client *c) {
    uint32_t cb = alloc_id(c);
    struct out o;
    out_init(&o, 1, 0); /* wl_display.sync */
    put32(&o, cb);
    if (send_out(c, &o) < 0) {
        die("sync send");
    }
    obj_add(c, cb, OT_CALLBACK);
    c->wait_cb = cb;
    c->wait_done = 0;
    if (wait_until(c, pred_sync, 10000) != 1) {
        die("sync wait");
    }
}

/* Unmap and remap a toplevel so the compositor's normal new-map policy moves
 * keyboard focus to it.  Only xdg-shell/wl_surface requests are used. */
static void focus_client(struct client *c, int width, int height) {
    struct out o;
    out_init(&o, c->surface, 1); /* wl_surface.attach(NULL) */
    put32(&o, 0);
    put32(&o, 0);
    put32(&o, 0);
    send_out(c, &o);
    out_init(&o, c->surface, 6); /* commit (unmap) */
    send_out(c, &o);
    sync_now(c);

    out_init(&o, c->surface, 1); /* wl_surface.attach(buffer) */
    put32(&o, c->buffer);
    put32(&o, 0);
    put32(&o, 0);
    send_out(c, &o);
    out_init(&o, c->surface, 2); /* damage */
    put32(&o, 0);
    put32(&o, 0);
    put32(&o, (uint32_t)width);
    put32(&o, (uint32_t)height);
    send_out(c, &o);
    out_init(&o, c->surface, 6); /* commit (map + focus) */
    send_out(c, &o);
    sync_now(c);
}

/*
 * Selection ownership handoff and cancellation, entirely through the wire
 * protocol.  Client A sets a selection and client B reads the exact bytes;
 * A is then refocused, B takes ownership, A reads B's bytes and observes
 * `wl_data_source.cancelled`; B clears the selection and A observes
 * `wl_data_device.selection(NULL)` while B's own source is cancelled.
 */
static int clipboard_handoff_test(struct client *a, struct client *b) {
    const char *mime = "text/plain;charset=utf-8";
    const char *payload_a = "ferrum-selection-a";
    const char *payload_b = "ferrum-selection-b";
    struct out o;

    snprintf(a->clip_payload, sizeof(a->clip_payload), "%s", payload_a);
    snprintf(b->clip_payload, sizeof(b->clip_payload), "%s", payload_b);
    initial_registry(a);
    bind_core(a, 1);
    create_toplevel(a, 320, 240);
    commit_buffer(a, 320, 240, 1, 1, 0, 0, 0);
    initial_registry(b);
    bind_core(b, 1);
    create_toplevel(b, 320, 240);
    commit_buffer(b, 320, 240, 1, 1, 0, 0, 0);
    bind_data_device(a);
    bind_data_device(b);
    pump_pair(a, b, 20);
    printf("WL-CLIPBOARD-SURFACES a=%u b=%u\n",
           (unsigned)a->surface, (unsigned)b->surface);

    a->data_source = make_data_source(a);
    source_offer(a, a->data_source, mime);
    set_selection(a, a->data_source, 1);
    printf("WL-CLIPBOARD-A-SET source=%u\n", (unsigned)a->data_source);
    fflush(stdout);

    uint32_t deadline = now_ms() + 30000;
    while (b->sel_offer == 0) {
        if ((int32_t)(deadline - now_ms()) <= 0) {
            printf("WL-CLIPBOARD-FAIL b no selection offer (count=%d)\n",
                   b->data_selection_count);
            return 5;
        }
        if (pump_pair(a, b, 50) < 0) {
            printf("WL-CLIPBOARD-FAIL pump b offer\n");
            return 5;
        }
    }
    if (!has_sel_mime(b, mime)) {
        printf("WL-CLIPBOARD-FAIL b mime list\n");
        return 5;
    }
    out_init(&o, b->sel_offer, 0); /* accept */
    put32(&o, 1);
    out_str(&o, mime);
    send_out(b, &o);
    if (start_transfer(b, b->sel_offer, mime, payload_a) != 0) {
        printf("WL-CLIPBOARD-FAIL b receive\n");
        return 5;
    }
    deadline = now_ms() + 30000;
    while (!b->transfer_done) {
        if ((int32_t)(deadline - now_ms()) <= 0) {
            printf("WL-CLIPBOARD-FAIL b transfer timeout sends=%d\n",
                   a->data_send_count);
            return 5;
        }
        if (pump_pair(a, b, 50) < 0) {
            printf("WL-CLIPBOARD-FAIL pump b transfer\n");
            return 5;
        }
    }
    if (strcmp(b->transfer, payload_a) != 0) {
        printf("WL-CLIPBOARD-FAIL b payload=\"%s\" want=\"%s\"\n",
               b->transfer, payload_a);
        return 5;
    }
    printf("WL-CLIPBOARD-A-TO-B-OK payload=\"%s\" sends=%d\n",
           b->transfer, a->data_send_count);
    fflush(stdout);

    /* Refocus A, then have B take selection ownership. */
    focus_client(a, 320, 240);
    deadline = now_ms() + 30000;
    while (a->sel_offer == 0) {
        if ((int32_t)(deadline - now_ms()) <= 0) {
            printf("WL-CLIPBOARD-FAIL a not focused/offered count=%d offer=%u\n",
                   a->data_selection_count, (unsigned)a->sel_offer);
            return 5;
        }
        if (pump_pair(a, b, 50) < 0) {
            printf("WL-CLIPBOARD-FAIL pump a focus\n");
            return 5;
        }
    }
    printf("WL-CLIPBOARD-A-FOCUSED offer=%u\n", (unsigned)a->sel_offer);

    uint32_t old_offer = a->sel_offer;
    b->data_source = make_data_source(b);
    source_offer(b, b->data_source, mime);
    set_selection(b, b->data_source, 2);
    printf("WL-CLIPBOARD-B-SET source=%u\n", (unsigned)b->data_source);
    fflush(stdout);

    deadline = now_ms() + 30000;
    while (a->data_cancelled == 0 || a->sel_offer == 0 ||
           a->sel_offer == old_offer) {
        if ((int32_t)(deadline - now_ms()) <= 0) {
            printf("WL-CLIPBOARD-FAIL handoff timeout cancel=%d offer=%u "
                   "old=%u\n",
                   a->data_cancelled, (unsigned)a->sel_offer,
                   (unsigned)old_offer);
            return 5;
        }
        if (pump_pair(a, b, 50) < 0) {
            printf("WL-CLIPBOARD-FAIL pump handoff\n");
            return 5;
        }
    }
    printf("WL-CLIPBOARD-CANCEL-OK source=%u\n", (unsigned)a->data_source);
    if (!has_sel_mime(a, mime)) {
        printf("WL-CLIPBOARD-FAIL a mime list\n");
        return 5;
    }
    out_init(&o, a->sel_offer, 0); /* accept */
    put32(&o, 2);
    out_str(&o, mime);
    send_out(a, &o);
    if (start_transfer(a, a->sel_offer, mime, payload_b) != 0) {
        printf("WL-CLIPBOARD-FAIL a receive\n");
        return 5;
    }
    deadline = now_ms() + 30000;
    while (!a->transfer_done) {
        if ((int32_t)(deadline - now_ms()) <= 0) {
            printf("WL-CLIPBOARD-FAIL a transfer timeout sends=%d\n",
                   b->data_send_count);
            return 5;
        }
        if (pump_pair(a, b, 50) < 0) {
            printf("WL-CLIPBOARD-FAIL pump a transfer\n");
            return 5;
        }
    }
    if (strcmp(a->transfer, payload_b) != 0) {
        printf("WL-CLIPBOARD-FAIL a payload=\"%s\" want=\"%s\"\n",
               a->transfer, payload_b);
        return 5;
    }
    printf("WL-CLIPBOARD-B-TO-A-OK payload=\"%s\" sends=%d cancelled=%d\n",
           a->transfer, b->data_send_count, a->data_cancelled);
    fflush(stdout);

    /* Clear selection from the unfocused owner B; focused A sees NULL and B's
     * source receives cancelled. */
    uint32_t a_null_before = (uint32_t)a->data_selection_count;
    uint32_t b_cancel_before = (uint32_t)b->data_cancelled;
    set_selection(b, 0, 3);
    deadline = now_ms() + 30000;
    while (a->sel_offer != 0 || a->data_selection_count == a_null_before ||
           b->data_cancelled <= (int)b_cancel_before) {
        if ((int32_t)(deadline - now_ms()) <= 0) {
            printf("WL-CLIPBOARD-FAIL clear timeout a_offer=%u a_count=%d "
                   "b_cancel=%d\n",
                   (unsigned)a->sel_offer, a->data_selection_count,
                   b->data_cancelled);
            return 5;
        }
        if (pump_pair(a, b, 50) < 0) {
            printf("WL-CLIPBOARD-FAIL pump clear\n");
            return 5;
        }
    }
    if (a->sel_offer != 0) {
        printf("WL-CLIPBOARD-FAIL a still has offer=%u\n", (unsigned)a->sel_offer);
        return 5;
    }
    printf("WL-CLIPBOARD-CLEAR-OK a_selection_null=1 b_cancelled=%d\n",
           b->data_cancelled);
    printf("WL-CLIPBOARD-HANDOFF-OK a=\"%s\" b=\"%s\" a_to_b=1 b_to_a=1\n",
           payload_a, payload_b);
    fflush(stdout);
    return 0;
}

/* The focused client sets its own selection and must still receive the
 * data_offer/selection for it.  This catches a server that hides the
 * in-flight wl_data_device while dispatching set_selection. */
static int clipboard_self_run(struct client *c) {
    const char *mime = "text/plain;charset=utf-8";
    const char *payload = "ferrum-clipboard-payload";

    initial_registry(c);
    bind_core(c, 1);
    create_toplevel(c, 320, 240);
    commit_buffer(c, 320, 240, 1, 1, 0, 0, 0);
    bind_data_device(c);
    uint32_t source = make_data_source(c);
    source_offer(c, source, mime);
    set_selection(c, source, 1);
    printf("WL-CLIPBOARD-SELF-SET source=%u\n", (unsigned)source);
    fflush(stdout);

    uint32_t deadline = now_ms() + 30000;
    while (c->sel_offer == 0) {
        if ((int32_t)(deadline - now_ms()) <= 0) {
            printf("WL-CLIPBOARD-SELF-FAIL no own offer\n");
            return 5;
        }
        if (pump(c, 50) < 0) {
            printf("WL-CLIPBOARD-SELF-FAIL pump offer\n");
            return 5;
        }
    }
    if (!has_sel_mime(c, mime)) {
        printf("WL-CLIPBOARD-SELF-FAIL own mime list\n");
        return 5;
    }
    struct out o;
    out_init(&o, c->sel_offer, 0); /* accept */
    put32(&o, 1);
    out_str(&o, mime);
    send_out(c, &o);
    if (start_transfer(c, c->sel_offer, mime, payload) != 0) {
        printf("WL-CLIPBOARD-SELF-FAIL receive\n");
        return 5;
    }
    deadline = now_ms() + 30000;
    while (!c->transfer_done) {
        if ((int32_t)(deadline - now_ms()) <= 0) {
            printf("WL-CLIPBOARD-SELF-FAIL transfer timeout\n");
            return 5;
        }
        if (pump(c, 50) < 0) {
            printf("WL-CLIPBOARD-SELF-FAIL pump transfer\n");
            return 5;
        }
        pump_transfer(c);
    }
    if (strcmp(c->transfer, payload) != 0) {
        printf("WL-CLIPBOARD-SELF-FAIL payload=\"%s\"\n", c->transfer);
        return 5;
    }
    printf("WL-CLIPBOARD-SELF-OK payload=\"%s\" len=%d\n",
           c->transfer, c->transfer_len);
    fflush(stdout);
    return 0;
}

static int clipboard_read_run(struct client *c) {
    const char *mime = "text/plain;charset=utf-8";
    struct out o;

    initial_registry(c);
    bind_core(c, 1);
    create_toplevel(c, 320, 240);
    commit_buffer(c, 320, 240, 1, 1, 0, 0, 0);
    bind_data_device(c);
    printf("WL-CLIPBOARD-READ-READY\n");
    fflush(stdout);

    uint32_t deadline = now_ms() + 60000;
    while (c->sel_offer == 0) {
        if ((int32_t)(deadline - now_ms()) <= 0) {
            printf("WL-CLIPBOARD-READ-FAIL no selection offer\n");
            return 5;
        }
        if (pump(c, 50) < 0) {
            printf("WL-CLIPBOARD-READ-FAIL pump offer\n");
            return 5;
        }
    }
    if (!has_sel_mime(c, mime)) {
        printf("WL-CLIPBOARD-READ-FAIL missing mime\n");
        return 5;
    }
    printf("WL-CLIPBOARD-READ-OFFER id=%u mimes=%d\n",
           (unsigned)c->sel_offer, c->sel_nmime);
    out_init(&o, c->sel_offer, 0); /* accept */
    put32(&o, 1);
    out_str(&o, mime);
    send_out(c, &o);
    if (start_transfer(c, c->sel_offer, mime, "") != 0) {
        printf("WL-CLIPBOARD-READ-FAIL receive\n");
        return 5;
    }
    deadline = now_ms() + 30000;
    while (!c->transfer_done) {
        if ((int32_t)(deadline - now_ms()) <= 0) {
            printf("WL-CLIPBOARD-READ-FAIL timeout\n");
            return 5;
        }
        if (pump(c, 50) < 0) {
            printf("WL-CLIPBOARD-READ-FAIL pump transfer\n");
            return 5;
        }
        pump_transfer(c);
    }
    printf("WL-CLIPBOARD-READ-OK payload=\"%s\" len=%d\n",
           c->transfer, c->transfer_len);
    fflush(stdout);
    return 0;
}

static int clipboard_owner_run(struct client *c) {
    const char *mime = "text/plain;charset=utf-8";
    const char *payload = "ferrum-external-payload";

    snprintf(c->clip_payload, sizeof(c->clip_payload), "%s", payload);
    initial_registry(c);
    bind_core(c, 1);
    create_toplevel(c, 320, 240);
    commit_buffer(c, 320, 240, 1, 1, 0, 0, 0);
    bind_data_device(c);
    uint32_t source = make_data_source(c);
    source_offer(c, source, mime);
    set_selection(c, source, 1);
    printf("WL-CLIPBOARD-OWNER-SET source=%u payload=\"%s\"\n",
           (unsigned)source, payload);
    fflush(stdout);

    uint32_t deadline = now_ms() + 60000;
    while (c->data_send_count == 0) {
        if ((int32_t)(deadline - now_ms()) <= 0) {
            printf("WL-CLIPBOARD-OWNER-FAIL no send request\n");
            return 5;
        }
        if (pump(c, 50) < 0) {
            printf("WL-CLIPBOARD-OWNER-FAIL pump\n");
            return 5;
        }
    }
    printf("WL-CLIPBOARD-OWNER-SERVED sends=%d payload=\"%s\"\n",
           c->data_send_count, payload);
    fflush(stdout);
    return 0;
}

static uint32_t create_plain_surface(struct client *c) {
    uint32_t id = alloc_id(c);
    struct out o;
    out_init(&o, c->compositor, 0); /* wl_compositor.create_surface */
    put32(&o, id);
    send_out(c, &o);
    obj_add(c, id, OT_SURFACE);
    return id;
}

static void bind_subcompositor(struct client *c) {
    bind_global(c, "wl_subcompositor", 1, OT_SUBCOMPOSITOR, &c->subcompositor);
}

static uint32_t get_subsurface(struct client *c, uint32_t child, uint32_t parent) {
    uint32_t id = alloc_id(c);
    struct out o;
    out_init(&o, c->subcompositor, 1); /* wl_subcompositor.get_subsurface */
    put32(&o, id);
    put32(&o, child);
    put32(&o, parent);
    send_out(c, &o);
    obj_add(c, id, OT_SUBSURFACE);
    return id;
}

static void sub_set_position(struct client *c, uint32_t sub, int32_t x, int32_t y) {
    struct out o;
    out_init(&o, sub, 1); /* wl_subsurface.set_position */
    put32(&o, (uint32_t)x);
    put32(&o, (uint32_t)y);
    send_out(c, &o);
}

static void sub_place(struct client *c, uint32_t sub, uint32_t sibling, int above) {
    struct out o;
    out_init(&o, sub, above ? 2 : 3); /* place_above / place_below */
    put32(&o, sibling);
    send_out(c, &o);
}

static void sub_set_desync(struct client *c, uint32_t sub) {
    struct out o;
    out_init(&o, sub, 5); /* wl_subsurface.set_desync */
    send_out(c, &o);
}

static int roundtrip(struct client *c) {
    uint32_t cb = alloc_id(c);
    struct out o;
    out_init(&o, 1, 0); /* wl_display.sync */
    put32(&o, cb);
    if (send_out(c, &o) < 0) {
        return -1;
    }
    obj_add(c, cb, OT_CALLBACK);
    c->wait_cb = cb;
    c->wait_done = 0;
    if (wait_until(c, pred_sync, 10000) != 1) {
        return -1;
    }
    return 0;
}

static int solid_commit(struct client *c, uint32_t surface, int width, int height,
                        uint32_t argb) {
    size_t stride = (size_t)width * 4;
    size_t size = stride * (size_t)height;
    int mfd = (int)syscall(SYS_memfd_create, "wl-sub-shm", MFD_CLOEXEC);
    if (mfd < 0) {
        return -1;
    }
    if (ftruncate(mfd, (off_t)size) != 0) {
        close(mfd);
        return -1;
    }
    uint32_t *pix = mmap(NULL, size, PROT_READ | PROT_WRITE, MAP_SHARED, mfd, 0);
    if (pix == MAP_FAILED) {
        close(mfd);
        return -1;
    }
    for (size_t i = 0; i < size / 4; i++) {
        pix[i] = argb;
    }
    munmap(pix, size);

    struct out o;
    uint32_t pool = alloc_id(c);
    out_init(&o, c->shm, 0); /* wl_shm.create_pool */
    put32(&o, pool);
    put32(&o, (uint32_t)size);
    o.fds[o.nfds++] = mfd;
    if (send_out(c, &o) < 0) {
        close(mfd);
        return -1;
    }
    close(mfd);
    obj_add(c, pool, OT_POOL);

    uint32_t buffer = alloc_id(c);
    out_init(&o, pool, 0); /* wl_shm_pool.create_buffer */
    put32(&o, buffer);
    put32(&o, 0);
    put32(&o, (uint32_t)width);
    put32(&o, (uint32_t)height);
    put32(&o, (uint32_t)stride);
    put32(&o, 0); /* ARGB8888 */
    send_out(c, &o);
    obj_add(c, buffer, OT_BUFFER);

    out_init(&o, surface, 1); /* wl_surface.attach */
    put32(&o, buffer);
    put32(&o, 0);
    put32(&o, 0);
    send_out(c, &o);
    out_init(&o, surface, 2); /* wl_surface.damage */
    put32(&o, 0);
    put32(&o, 0);
    put32(&o, (uint32_t)width);
    put32(&o, (uint32_t)height);
    send_out(c, &o);
    out_init(&o, surface, 6); /* wl_surface.commit */
    send_out(c, &o);
    return 0;
}

static int sub_hold(struct client *c, int ms) {
    uint32_t end = now_ms() + (uint32_t)ms;
    while ((int32_t)(end - now_ms()) > 0) {
        if (pump(c, 50) < 0) {
            return -1;
        }
    }
    return 0;
}

static int sub_check(struct client *c, const char *name, int x, int y,
                     int r, int g, int b) {
    printf("WL-SUB-CHECK name=%s x=%d y=%d rgb=%d,%d,%d\n", name, x, y, r, g, b);
    fflush(stdout);
    if (sub_hold(c, 3000) < 0) {
        printf("WL-SUB-FAIL hold %s\n", name);
        return -1;
    }
    return 0;
}

/*
 * One real parent xdg toplevel plus two child wl_surfaces.  Each step is
 * committed and round-tripped before the QMP check, so the screenshot asserts
 * the state the compositor actually applied rather than a log claim.
 */
static int sub_test_run(struct client *c) {
    initial_registry(c);
    bind_core(c, 0);
    bind_subcompositor(c);
    create_toplevel(c, 640, 480);
    commit_buffer(c, 640, 480, 1, 1, 0, 0, 0);
    printf("WL-SUB-PARENT surface=%u\n", (unsigned)c->surface);
    fflush(stdout);

    c->sub_child = create_plain_surface(c);
    c->sub_obj = get_subsurface(c, c->sub_child, c->surface);
    sub_set_position(c, c->sub_obj, 100, 50);
    if (solid_commit(c, c->sub_child, 64, 64, 0xff00ff00u) != 0) {
        printf("WL-SUB-FAIL child buffer\n");
        return 5;
    }
    struct out o;
    out_init(&o, c->surface, 6); /* parent commit applies the sync child */
    send_out(c, &o);
    if (roundtrip(c) != 0) {
        printf("WL-SUB-FAIL initial roundtrip\n");
        return 5;
    }
    if (sub_check(c, "child-above", 120, 70, 0, 255, 0) != 0) {
        return 5;
    }

    sub_set_position(c, c->sub_obj, 200, 60);
    out_init(&o, c->surface, 6);
    send_out(c, &o);
    roundtrip(c);
    if (sub_check(c, "child-moved", 220, 80, 0, 255, 0) != 0) return 5;
    if (sub_check(c, "moved-old", 120, 70, 255, 0, 0) != 0) return 5;

    sub_place(c, c->sub_obj, c->surface, 0); /* below parent */
    out_init(&o, c->surface, 6);
    send_out(c, &o);
    roundtrip(c);
    if (sub_check(c, "below-parent", 220, 80, 255, 0, 0) != 0) return 5;

    sub_place(c, c->sub_obj, c->surface, 1); /* above parent */
    out_init(&o, c->surface, 6);
    send_out(c, &o);
    roundtrip(c);
    if (sub_check(c, "above-parent", 220, 80, 0, 255, 0) != 0) return 5;

    c->sub_child2 = create_plain_surface(c);
    c->sub_obj2 = get_subsurface(c, c->sub_child2, c->surface);
    sub_set_position(c, c->sub_obj2, 200, 60);
    if (solid_commit(c, c->sub_child2, 64, 64, 0xffff0000u) != 0) {
        printf("WL-SUB-FAIL second child buffer\n");
        return 5;
    }
    out_init(&o, c->surface, 6);
    send_out(c, &o);
    roundtrip(c);
    if (sub_check(c, "second-top", 220, 80, 255, 0, 0) != 0) return 5;

    sub_place(c, c->sub_obj, c->sub_child2, 1); /* green above red */
    out_init(&o, c->surface, 6);
    send_out(c, &o);
    roundtrip(c);
    if (sub_check(c, "green-above-red", 220, 80, 0, 255, 0) != 0) return 5;

    sub_set_desync(c, c->sub_obj);
    if (solid_commit(c, c->sub_child, 64, 64, 0xff0000ffu) != 0) {
        printf("WL-SUB-FAIL desync buffer\n");
        return 5;
    }
    roundtrip(c);
    if (sub_check(c, "desync-blue", 220, 80, 0, 0, 255) != 0) return 5;

    sub_place(c, c->sub_obj, c->sub_child2, 0); /* green below red */
    out_init(&o, c->surface, 6);
    send_out(c, &o);
    roundtrip(c);
    if (sub_check(c, "green-below-red", 220, 80, 255, 0, 0) != 0) return 5;

    sub_place(c, c->sub_obj, c->sub_child2, 1); /* green above red again */
    out_init(&o, c->surface, 6);
    send_out(c, &o);
    roundtrip(c);
    if (sub_check(c, "blue-again", 220, 80, 0, 0, 255) != 0) return 5;

    out_init(&o, c->sub_obj, 0); /* wl_subsurface.destroy */
    send_out(c, &o);
    obj_remove(c, c->sub_obj);
    roundtrip(c);
    if (sub_check(c, "destroyed", 220, 80, 255, 0, 0) != 0) return 5;

    printf("WL-SUB-ALL-OK checks=11\n");
    fflush(stdout);
    return 0;
}

/* ------------------------------------------------------------------ */
/* xdg_popup / xdg_positioner M1 test                                   */

struct popup_rule {
    const char *name;
    int w, h;
    int rx, ry, rw, rh;
    int anchor, gravity;
    int ox, oy;
    int constraint;
    uint32_t color;
};

static const struct popup_rule popup_rules[] = {
    /* basic: anchor bottom-right of (20,30,100,40), gravity bottom-right,
       offset 10,10 -> parent-relative (130,80). */
    { "basic", 200, 100, 20, 30, 100, 40, 8, 8, 10, 10, 0, 0xFFFF00FFu },
    /* flip_y: bottom-right would extend below the output bottom; flip the
       y anchor/gravity to top-right -> (620,150) for every cascade origin. */
    { "flip", 300, 300, 600, 450, 20, 20, 8, 8, 0, 0, 8, 0xFFFFFF00u },
    /* slide_x: the 400-wide popup anchored at x=1000 would leave the output;
       slide it back so its right edge touches the output edge. */
    { "slide", 400, 200, 900, 100, 100, 20, 4, 8, 0, 0, 1, 0xFF00FFFFu },
};

static int popup_stage_count(void) {
    return (int)(sizeof(popup_rules) / sizeof(popup_rules[0]));
}

static const char *popup_stage_name(int stage) {
    if (stage >= 0 && stage < popup_stage_count()) {
        return popup_rules[stage].name;
    }
    return "?";
}

static uint32_t popup_stage_color(int stage) {
    if (stage >= 0 && stage < popup_stage_count()) {
        return popup_rules[stage].color;
    }
    return 0;
}

/* Create a solid shm buffer without attaching it. */
static uint32_t solid_buffer(struct client *c, int width, int height, uint32_t argb) {
    size_t stride = (size_t)width * 4;
    size_t size = stride * (size_t)height;
    int mfd = (int)syscall(SYS_memfd_create, "wl-solid", MFD_CLOEXEC);
    if (mfd < 0) {
        return 0;
    }
    if (ftruncate(mfd, (off_t)size) != 0) {
        close(mfd);
        return 0;
    }
    uint32_t *pix = mmap(NULL, size, PROT_READ | PROT_WRITE, MAP_SHARED, mfd, 0);
    if (pix == MAP_FAILED) {
        close(mfd);
        return 0;
    }
    for (size_t i = 0; i < size / 4; i++) {
        pix[i] = argb;
    }
    munmap(pix, size);
    struct out o;
    uint32_t pool = alloc_id(c);
    out_init(&o, c->shm, 0);
    put32(&o, pool);
    put32(&o, (uint32_t)size);
    o.fds[o.nfds++] = mfd;
    send_out(c, &o);
    close(mfd);
    obj_add(c, pool, OT_POOL);
    uint32_t buffer = alloc_id(c);
    out_init(&o, pool, 0);
    put32(&o, buffer);
    put32(&o, 0);
    put32(&o, (uint32_t)width);
    put32(&o, (uint32_t)height);
    put32(&o, (uint32_t)stride);
    put32(&o, 0);
    send_out(c, &o);
    obj_add(c, buffer, OT_BUFFER);
    return buffer;
}

static uint32_t make_positioner(struct client *c, const struct popup_rule *r) {
    uint32_t pid = alloc_id(c);
    struct out o;
    out_init(&o, c->xdg, 1); /* xdg_wm_base.create_positioner */
    put32(&o, pid);
    send_out(c, &o);
    obj_add(c, pid, OT_XDG_POSITIONER);
    out_init(&o, pid, 1); /* set_size */
    put32(&o, (uint32_t)r->w);
    put32(&o, (uint32_t)r->h);
    send_out(c, &o);
    out_init(&o, pid, 2); /* set_anchor_rect */
    put32(&o, (uint32_t)r->rx);
    put32(&o, (uint32_t)r->ry);
    put32(&o, (uint32_t)r->rw);
    put32(&o, (uint32_t)r->rh);
    send_out(c, &o);
    out_init(&o, pid, 3);
    put32(&o, (uint32_t)r->anchor);
    send_out(c, &o);
    out_init(&o, pid, 4);
    put32(&o, (uint32_t)r->gravity);
    send_out(c, &o);
    out_init(&o, pid, 5);
    put32(&o, (uint32_t)r->constraint);
    send_out(c, &o);
    out_init(&o, pid, 6);
    put32(&o, (uint32_t)r->ox);
    put32(&o, (uint32_t)r->oy);
    send_out(c, &o);
    return pid;
}

static void popup_open_next(struct client *c) {
    int stage = c->popup_stage;
    if (stage < 0 || stage >= popup_stage_count()) {
        return;
    }
    const struct popup_rule *r = &popup_rules[stage];
    c->popup_surface = create_plain_surface(c);
    c->popup_xdg = alloc_id(c);
    struct out o;
    out_init(&o, c->xdg, 2); /* xdg_wm_base.get_xdg_surface */
    put32(&o, c->popup_xdg);
    put32(&o, c->popup_surface);
    send_out(c, &o);
    obj_add(c, c->popup_xdg, OT_XDG_SURFACE);
    uint32_t pid = make_positioner(c, r);
    c->popup_obj = alloc_id(c);
    out_init(&o, c->popup_xdg, 2); /* xdg_surface.get_popup */
    put32(&o, c->popup_obj);
    put32(&o, c->popup_parent_xdg);
    put32(&o, pid);
    send_out(c, &o);
    obj_add(c, c->popup_obj, OT_XDG_POPUP);
    out_init(&o, c->popup_obj, 1); /* xdg_popup.grab */
    put32(&o, c->seat);
    put32(&o, c->popup_serial);
    send_out(c, &o);
    c->popup_buffer = solid_buffer(c, r->w, r->h, r->color);
    if (c->popup_buffer == 0) {
        printf("WL-POPUP-FAIL name=%s no buffer\n", r->name);
        return;
    }
    c->popup_configured = 0;
    c->popup_xdg_seen = 0;
    out_init(&o, c->popup_surface, 6); /* initial commit: no buffer */
    send_out(c, &o);
    printf("WL-POPUP-OPEN name=%s serial=%u surface=%u xdg=%u popup=%u\n",
           r->name, c->popup_serial, c->popup_surface, c->popup_xdg, c->popup_obj);
    fflush(stdout);
}

static void popup_after_done(struct client *c) {
    struct out o;
    out_init(&o, c->popup_obj, 0); /* xdg_popup.destroy */
    send_out(c, &o);
    obj_remove(c, c->popup_obj);
    out_init(&o, c->popup_surface, 0); /* wl_surface.destroy */
    send_out(c, &o);
    obj_remove(c, c->popup_surface);
    out_init(&o, c->popup_xdg, 0); /* xdg_surface.destroy */
    send_out(c, &o);
    obj_remove(c, c->popup_xdg);
    printf("WL-POPUP-DISMISSED name=%s\n", popup_stage_name(c->popup_stage));
    c->popup_stage++;
    if (c->popup_stage < popup_stage_count()) {
        c->popup_waiting_open = 1;
        printf("WL-POPUP-NEXT name=%s\n", popup_stage_name(c->popup_stage));
    } else {
        printf("WL-POPUP-ALL-OK stages=%d\n", popup_stage_count());
        c->popup_finished = 1;
    }
    fflush(stdout);
}

static int popup_setup(struct client *c) {
    initial_registry(c);
    bind_core(c, 1);
    create_toplevel(c, 640, 480);
    commit_buffer(c, 640, 480, 1, 1, 0, 0, 0);
    c->popup_test = 1;
    c->popup_stage = 0;
    c->popup_waiting_open = 1;
    c->popup_parent_xdg = c->xdg_surface;
    printf("WL-POPUP-PARENT surface=%u xdg=%u\n", c->surface, c->xdg_surface);
    printf("WL-POPUP-WAIT name=basic\n");
    fflush(stdout);
    return 0;
}

/* ------------------------------------------------------------------ */
/* Input-region inheritance test                                        */

static uint32_t make_region(struct client *c, int x, int y, int w, int h) {
    uint32_t rid = alloc_id(c);
    struct out o;
    out_init(&o, c->compositor, 1); /* wl_compositor.create_region */
    put32(&o, rid);
    send_out(c, &o);
    obj_add(c, rid, OT_REGION);
    if (w > 0 && h > 0) {
        out_init(&o, rid, 1); /* wl_region.add */
        put32(&o, (uint32_t)x);
        put32(&o, (uint32_t)y);
        put32(&o, (uint32_t)w);
        put32(&o, (uint32_t)h);
        send_out(c, &o);
    }
    return rid;
}

static void set_input_region(struct client *c, uint32_t surface, uint32_t region) {
    struct out o;
    out_init(&o, surface, 5); /* wl_surface.set_input_region */
    put32(&o, region);
    send_out(c, &o);
    if (region) {
        /* The compositor must copy the rectangle list: this object is
           destroyed before the next commit is even sent. */
        out_init(&o, region, 0); /* wl_region.destroy */
        send_out(c, &o);
        obj_remove(c, region);
    }
}

static void region_on_enter(struct client *c, uint32_t surface) {
    if (!c->region_test) {
        return;
    }
    if (c->region_step == 1 && surface == c->region_parent) {
        uint32_t r = make_region(c, 0, 0, 400, 300);
        set_input_region(c, c->region_parent, r);
        struct out o;
        out_init(&o, c->region_parent, 6);
        send_out(c, &o);
        c->region_step = 2;
        printf("WL-REGION-STEP step=2 parent-full\n");
    } else if (c->region_step == 2 && surface == c->region_child) {
        uint32_t r = make_region(c, 0, 0, 0, 0); /* empty: no input */
        set_input_region(c, c->region_child, r);
        struct out o;
        out_init(&o, c->region_child, 6);
        send_out(c, &o);
        c->region_step = 3;
        printf("WL-REGION-STEP step=3 child-empty\n");
    } else if (c->region_step == 3 && surface == c->region_parent) {
        printf("WL-REGION-ALL-OK steps=3\n");
        c->close_requested = 1;
    }
    fflush(stdout);
}

static int region_setup(struct client *c) {
    initial_registry(c);
    bind_core(c, 1);
    bind_subcompositor(c);
    create_toplevel(c, 400, 300);
    commit_buffer(c, 400, 300, 1, 1, 0, 0, 0);
    c->region_parent = c->surface;
    c->region_child = create_plain_surface(c);
    uint32_t sub = get_subsurface(c, c->region_child, c->region_parent);
    sub_set_desync(c, sub);
    sub_set_position(c, sub, 250, 50);
    struct out pc;
    out_init(&pc, c->region_parent, 6); /* parent commit adopts the position */
    send_out(c, &pc);
    if (solid_commit(c, c->region_child, 200, 200, 0xFFFF0000u) != 0) {
        printf("WL-REGION-FAIL child buffer\n");
        return 5;
    }
    uint32_t r = make_region(c, 0, 0, 200, 300); /* left half only */
    set_input_region(c, c->region_parent, r);
    struct out o;
    out_init(&o, c->region_parent, 6);
    send_out(c, &o);
    /* Round-trip so the compositor log (WAYLAND-MAP for the child) precedes
       the marker the harness waits for. */
    roundtrip(c);
    c->region_test = 1;
    c->region_step = 1;
    printf("WL-REGION-PARENT surface=%u child=%u step=1 parent-left-only\n",
           c->region_parent, c->region_child);
    fflush(stdout);
    return 0;
}

/* ------------------------------------------------------------------ */
/* wp_viewporter / wp_fractional_scale_v1 test                          */

static uint32_t half_buffer(struct client *c, int width, int height) {
    size_t stride = (size_t)width * 4;
    size_t size = stride * (size_t)height;
    int mfd = (int)syscall(SYS_memfd_create, "wl-half", MFD_CLOEXEC);
    if (mfd < 0 || ftruncate(mfd, (off_t)size) != 0) {
        return 0;
    }
    uint32_t *pix = mmap(NULL, size, PROT_READ | PROT_WRITE, MAP_SHARED, mfd, 0);
    if (pix == MAP_FAILED) {
        close(mfd);
        return 0;
    }
    for (int y = 0; y < height; y++) {
        for (int x = 0; x < width; x++) {
            pix[(size_t)y * (size_t)width + (size_t)x] =
                (x < width / 2) ? 0xFFFF0000u : 0xFF00FF00u;
        }
    }
    munmap(pix, size);
    struct out o;
    uint32_t pool = alloc_id(c);
    out_init(&o, c->shm, 0);
    put32(&o, pool);
    put32(&o, (uint32_t)size);
    o.fds[o.nfds++] = mfd;
    send_out(c, &o);
    close(mfd);
    obj_add(c, pool, OT_POOL);
    uint32_t buffer = alloc_id(c);
    out_init(&o, pool, 0);
    put32(&o, buffer);
    put32(&o, 0);
    put32(&o, (uint32_t)width);
    put32(&o, (uint32_t)height);
    put32(&o, (uint32_t)stride);
    put32(&o, 0);
    send_out(c, &o);
    obj_add(c, buffer, OT_BUFFER);
    return buffer;
}

static void viewport_attach_commit(struct client *c, uint32_t buffer) {
    struct out o;
    out_init(&o, c->surface, 1);
    put32(&o, buffer);
    put32(&o, 0);
    put32(&o, 0);
    send_out(c, &o);
    out_init(&o, c->surface, 6);
    send_out(c, &o);
}

static void viewport_check(struct client *c, const char *name, int x, int y,
                           int r, int g, int b) {
    (void)c;
    printf("WL-VIEWPORT-CHECK name=%s x=%d y=%d rgb=%d,%d,%d\n",
           name, x, y, r, g, b);
}

static void viewport_outside(struct client *c, const char *name, int x, int y,
                             int r, int g, int b) {
    (void)c;
    printf("WL-VIEWPORT-OUTSIDE name=%s x=%d y=%d rgb=%d,%d,%d\n",
           name, x, y, r, g, b);
}

static int viewport_run(struct client *c) {
    initial_registry(c);
    bind_core(c, 0);
    bind_global(c, "wp_viewporter", 1, OT_VIEWPORTER, &c->viewporter);
    bind_global(c, "wp_fractional_scale_manager_v1", 1, OT_FRACTIONAL_MANAGER,
                &c->frac_mgr);
    create_toplevel(c, 640, 480);
    printf("WL-VIEWPORT-SURFACE surface=%u\n", c->surface);
    fflush(stdout);
    uint32_t buffer = half_buffer(c, 200, 200);
    if (buffer == 0) {
        printf("WL-VIEWPORT-FAIL no buffer\n");
        return 5;
    }
    viewport_attach_commit(c, buffer);
    c->viewport = alloc_id(c);
    struct out o;
    out_init(&o, c->viewporter, 1); /* get_viewport */
    put32(&o, c->viewport);
    put32(&o, c->surface);
    send_out(c, &o);
    obj_add(c, c->viewport, OT_VIEWPORT);
    out_init(&o, c->viewport, 1); /* set_source 0,0,100,100 */
    put32(&o, 0);
    put32(&o, 0);
    put32(&o, 100 * 256);
    put32(&o, 100 * 256);
    send_out(c, &o);
    out_init(&o, c->viewport, 2); /* set_destination 300x200 */
    put32(&o, 300);
    put32(&o, 200);
    send_out(c, &o);
    out_init(&o, c->surface, 6);
    send_out(c, &o);
    if (roundtrip(c) != 0) {
        printf("WL-VIEWPORT-FAIL roundtrip crop\n");
        return 5;
    }
    viewport_check(c, "crop", 10, 10, 255, 0, 0);
    viewport_check(c, "crop-scale", 290, 190, 255, 0, 0);
    viewport_outside(c, "crop-outside", 310, 100, 0, 255, 0);
    fflush(stdout);
    if (sub_hold(c, 3000) < 0) return 5;

    out_init(&o, c->viewport, 2); /* destination 200x100 only */
    put32(&o, 200);
    put32(&o, 100);
    send_out(c, &o);
    out_init(&o, c->surface, 6);
    send_out(c, &o);
    roundtrip(c);
    viewport_check(c, "dest", 190, 90, 255, 0, 0);
    viewport_outside(c, "dest-outside", 210, 90, 0, 255, 0);
    fflush(stdout);
    if (sub_hold(c, 3000) < 0) return 5;

    out_init(&o, c->viewport, 1); /* source unset */
    put32(&o, (uint32_t)-256);
    put32(&o, (uint32_t)-256);
    put32(&o, (uint32_t)-256);
    put32(&o, (uint32_t)-256);
    send_out(c, &o);
    out_init(&o, c->viewport, 2); /* destination unset */
    put32(&o, (uint32_t)-1);
    put32(&o, (uint32_t)-1);
    send_out(c, &o);
    out_init(&o, c->surface, 6);
    send_out(c, &o);
    roundtrip(c);
    viewport_check(c, "full-left", 50, 10, 255, 0, 0);
    viewport_check(c, "full-right", 150, 10, 0, 255, 0);
    viewport_outside(c, "full-outside", 210, 10, 0, 255, 0);
    fflush(stdout);
    if (sub_hold(c, 3000) < 0) return 5;

    c->frac_scale = alloc_id(c);
    out_init(&o, c->frac_mgr, 1); /* get_fractional_scale */
    put32(&o, c->frac_scale);
    put32(&o, c->surface);
    send_out(c, &o);
    obj_add(c, c->frac_scale, OT_FRACTIONAL);
    if (roundtrip(c) != 0 || !c->frac_scale_seen) {
        printf("WL-VIEWPORT-FAIL fractional preferred_scale\n");
        return 5;
    }
    printf("WL-VIEWPORT-ALL-OK stages=3\n");
    fflush(stdout);
    return 0;
}

static int touch_run(struct client *c) {
    initial_registry(c);
    bind_global(c, "wl_seat", 5, OT_SEAT, &c->seat);
    if (roundtrip(c) != 0) {
        printf("WL-TOUCH-FAIL seat bind\n");
        return 5;
    }
    c->touch = alloc_id(c);
    struct out o;
    out_init(&o, c->seat, 2); /* wl_seat.get_touch */
    put32(&o, c->touch);
    send_out(c, &o);
    obj_add(c, c->touch, OT_TOUCH);
    int has_touch = (c->seat_caps & 4) != 0;
    printf("WL-TOUCH-CAPS caps=%d has_touch=%d\n", c->seat_caps, has_touch);
    /* Wait 1 s of compositor frames: a compositor without a touch device
       must not invent one, so no wl_touch event may arrive. */
    uint32_t end = now_ms() + 1000;
    while ((int32_t)(end - now_ms()) > 0) {
        if (pump(c, 50) < 0) {
            break;
        }
    }
    if (c->touch_seen) {
        printf("WL-TOUCH-FAIL unsolicited events=%d\n", c->touch_seen);
        return 5;
    }
    out_init(&o, c->touch, 0); /* wl_touch.release */
    send_out(c, &o);
    obj_remove(c, c->touch);
    if (has_touch) {
        printf("WL-TOUCH-HW-PRESENT caps=%d\n", c->seat_caps);
    } else {
        printf("WL-TOUCH-NONE caps=%d object_accepted=1 events=0\n", c->seat_caps);
    }
    printf("WL-TOUCH-OK\n");
    fflush(stdout);
    return 0;
}

static int probe_mode(struct client *c, const char *mode) {
    struct out o;
    if (strcmp(mode, "disconnect") == 0) {
        uint32_t reg = alloc_id(c);
        out_init(&o, 1, 1);
        put32(&o, reg);
        send_out(c, &o);
        printf("WL-PROBE-DISCONNECT\n");
        fflush(stdout);
        return 0;
    }
    if (strcmp(mode, "bad-opcode") == 0) {
        out_init(&o, 1, 99);
        send_out(c, &o);
    } else if (strcmp(mode, "bad-object") == 0) {
        out_init(&o, 9999, 0);
        put32(&o, alloc_id(c));
        send_out(c, &o);
    } else if (strcmp(mode, "bad-size") == 0) {
        uint8_t hdr[8] = { 1, 0, 0, 0, 0, 0, 7, 0 };
        if (send(c->fd, hdr, sizeof(hdr), MSG_NOSIGNAL) != (ssize_t)sizeof(hdr)) {
            die("bad-size send");
        }
    } else if (strcmp(mode, "xdg-states") == 0) {
        initial_registry(c);
        bind_core(c, 0);
        create_toplevel(c, 640, 480);
        int base = c->configure_count;
        int ok = 1;
        /* create_toplevel already pumps and acks the first configure.  The
           v4 bounds and v5 capability list are emitted immediately before
           that configure, so they have been dispatched by now. */
        if (!(c->bounds_count > 0 && c->bounds_w > 0 && c->bounds_h > 0)) ok = 0;
        if (!(c->caps_count > 0 && (c->caps_bits & 2))) ok = 0;
        printf("WL-STATE bounds=%dx%d caps=%u bits=%u\n",
               c->bounds_w, c->bounds_h, c->caps_count, c->caps_bits);
        base = c->configure_count;
        out_init(&o, c->toplevel, 9); /* set_maximized */
        send_out(c, &o);
        while (c->configure_count <= base) {
            if (pump(c, 100) < 0) { ok = 0; break; }
        }
        if (!(c->cfg_w > 0 && (c->cfg_state_bits & 1))) ok = 0;
        printf("WL-STATE maximized w=%d bits=%u\n", c->cfg_w, c->cfg_state_bits);
        base = c->configure_count;
        out_init(&o, c->toplevel, 10); /* unset_maximized */
        send_out(c, &o);
        while (c->configure_count <= base) {
            if (pump(c, 100) < 0) { ok = 0; break; }
        }
        if (c->cfg_w != 0 || c->cfg_h != 0 || c->cfg_state_bits != 0) ok = 0;
        base = c->configure_count;
        out_init(&o, c->toplevel, 11); /* set_fullscreen */
        put32(&o, 0);
        send_out(c, &o);
        while (c->configure_count <= base) {
            if (pump(c, 100) < 0) { ok = 0; break; }
        }
        if (!(c->cfg_w > 0 && (c->cfg_state_bits & 2))) ok = 0;
        printf("WL-STATE fullscreen w=%d bits=%u\n", c->cfg_w, c->cfg_state_bits);
        base = c->configure_count;
        out_init(&o, c->toplevel, 12); /* unset_fullscreen */
        send_out(c, &o);
        while (c->configure_count <= base) {
            if (pump(c, 100) < 0) { ok = 0; break; }
        }
        if (c->cfg_w != 0 || c->cfg_h != 0 || c->cfg_state_bits != 0) ok = 0;
        if (!ok) {
            printf("WL-STATE-FAIL\n");
            return 5;
        }
        printf("WL-STATE-OK maximize+fullscreen configure state\n");
        fflush(stdout);
        return 0;
    } else if (strcmp(mode, "data-actions") == 0) {
        initial_registry(c);
        bind_global(c, "wl_seat", 5, OT_SEAT, &c->seat);
        bind_global(c, "wl_data_device_manager", 3, OT_DATA_MGR, &c->data_mgr);
        uint32_t src = make_data_source(c);
        struct out so;
        out_init(&so, src, 2); /* wl_data_source.set_actions */
        put32(&so, 8); /* invalid: not one of copy|move|ask */
        send_out(c, &so);
    } else if (strncmp(mode, "popup-", 6) == 0 ||
               strcmp(mode, "positioner-v3") == 0 ||
               strcmp(mode, "positioner-v3-ok") == 0 ||
               strncmp(mode, "viewport-", 9) == 0 ||
               strcmp(mode, "fractional-exists") == 0 ||
               strcmp(mode, "touch-request") == 0 ||
               strcmp(mode, "xdg-ack") == 0) {
        /* xdg_popup/xdg_positioner, wp_viewporter, fractional-scale and
           wl_touch error paths.  Each mode sends exactly one request that the
           compositor must reject with the protocol error asserted by
           probe_mode(). */
        struct popup_rule rule = { "probe", 80, 60, 10, 10, 20, 20, 8, 8, 0, 0, 0,
                                   0xFFFF00FFu };
        if (strcmp(mode, "popup-size") == 0) {
            initial_registry(c);
            bind_core(c, 0);
            uint32_t pid = make_positioner(c, &rule);
            /* make_positioner already sent a valid size; overwrite with 0. */
            out_init(&o, pid, 1);
            put32(&o, 0);
            put32(&o, 10);
            send_out(c, &o);
        } else if (strcmp(mode, "popup-anchor") == 0) {
            initial_registry(c);
            bind_core(c, 0);
            uint32_t pid = make_positioner(c, &rule);
            out_init(&o, pid, 3);
            put32(&o, 9);
            send_out(c, &o);
        } else if (strcmp(mode, "positioner-v3") == 0) {
            initial_registry(c);
            /* The default core bind is xdg_wm_base v5, which accepts the
               v3 positioner requests.  This probe asserts the *lower*
               bound: a client that deliberately binds v1 must still be
               refused a v3-only request, so it rebinds the base at 1. */
            bind_core_version(c, 0, 1);
            uint32_t pid = make_positioner(c, &rule);
            out_init(&o, pid, 7); /* set_reactive is version 3 */
            send_out(c, &o);
        } else if (strcmp(mode, "positioner-v3-ok") == 0) {
            /* Positive counterpart: a v5 client may send the v3 positioner
               requests and create/map a popup from the updated rules. */
            initial_registry(c);
            bind_core(c, 0);
            uint32_t pid = make_positioner(c, &rule);
            out_init(&o, pid, 7); /* set_reactive */
            put32(&o, 1);
            send_out(c, &o);
            out_init(&o, pid, 8); /* set_parent_size */
            put32(&o, 640);
            put32(&o, 480);
            send_out(c, &o);
            out_init(&o, pid, 9); /* set_parent_configure */
            put32(&o, 7); /* any serial; the compositor records it */
            send_out(c, &o);
            /* Printing OK immediately would only prove the bytes left this
               process.  A sync roundtrip proves the compositor read all three
               requests and processed them without raising a protocol error
               (a rejection closes the connection, so the roundtrip fails). */
            if (roundtrip(c) != 0) {
                printf("WL-POSITIONER-V3-FAIL no sync after v3 requests\n");
                fflush(stdout);
                return 4;
            }
            printf("WL-POSITIONER-V3-OK\n");
            fflush(stdout);
            return 0;
        } else if (strcmp(mode, "popup-incomplete") == 0) {
            initial_registry(c);
            bind_core(c, 0);
            create_toplevel(c, 320, 240);
            commit_buffer(c, 320, 240, 1, 1, 0, 0, 0);
            uint32_t psurf = create_plain_surface(c);
            uint32_t pxs = alloc_id(c);
            out_init(&o, c->xdg, 2);
            put32(&o, pxs);
            put32(&o, psurf);
            send_out(c, &o);
            obj_add(c, pxs, OT_XDG_SURFACE);
            uint32_t pid = alloc_id(c);
            out_init(&o, c->xdg, 1);
            put32(&o, pid);
            send_out(c, &o);
            obj_add(c, pid, OT_XDG_POSITIONER);
            out_init(&o, pid, 2); /* anchor rect only, no set_size */
            put32(&o, 0);
            put32(&o, 0);
            put32(&o, 10);
            put32(&o, 10);
            send_out(c, &o);
            uint32_t pop = alloc_id(c);
            out_init(&o, pxs, 2);
            put32(&o, pop);
            put32(&o, c->xdg_surface);
            put32(&o, pid);
            send_out(c, &o);
            obj_add(c, pop, OT_XDG_POPUP);
        } else if (strcmp(mode, "popup-parent") == 0) {
            initial_registry(c);
            bind_core(c, 0);
            uint32_t psurf = create_plain_surface(c);
            uint32_t pxs = alloc_id(c);
            out_init(&o, c->xdg, 2);
            put32(&o, pxs);
            put32(&o, psurf);
            send_out(c, &o);
            obj_add(c, pxs, OT_XDG_SURFACE);
            uint32_t ps = create_plain_surface(c);
            uint32_t pxs2 = alloc_id(c);
            out_init(&o, c->xdg, 2);
            put32(&o, pxs2);
            put32(&o, ps);
            send_out(c, &o);
            obj_add(c, pxs2, OT_XDG_SURFACE);
            uint32_t pid = make_positioner(c, &rule);
            uint32_t pop = alloc_id(c);
            out_init(&o, pxs2, 2);
            put32(&o, pop);
            put32(&o, pxs);
            put32(&o, pid);
            send_out(c, &o);
            obj_add(c, pop, OT_XDG_POPUP);
        } else if (strcmp(mode, "popup-role") == 0) {
            initial_registry(c);
            bind_core(c, 0);
            create_toplevel(c, 320, 240);
            commit_buffer(c, 320, 240, 1, 1, 0, 0, 0);
            uint32_t pid = make_positioner(c, &rule);
            uint32_t pop = alloc_id(c);
            out_init(&o, c->xdg_surface, 2);
            put32(&o, pop);
            put32(&o, c->xdg_surface);
            put32(&o, pid);
            send_out(c, &o);
            obj_add(c, pop, OT_XDG_POPUP);
        } else if (strcmp(mode, "popup-topmost") == 0) {
            initial_registry(c);
            bind_core(c, 0);
            create_toplevel(c, 320, 240);
            commit_buffer(c, 320, 240, 1, 1, 0, 0, 0);
            /* popup A */
            uint32_t as = create_plain_surface(c);
            uint32_t axs = alloc_id(c);
            c->popup_xdg = axs;
            out_init(&o, c->xdg, 2);
            put32(&o, axs);
            put32(&o, as);
            send_out(c, &o);
            obj_add(c, axs, OT_XDG_SURFACE);
            uint32_t apid = make_positioner(c, &rule);
            uint32_t apop = alloc_id(c);
            out_init(&o, axs, 2);
            put32(&o, apop);
            put32(&o, c->xdg_surface);
            put32(&o, apid);
            send_out(c, &o);
            obj_add(c, apop, OT_XDG_POPUP);
            out_init(&o, as, 6);
            send_out(c, &o);
            for (int spin = 0; spin < 100 && !c->popup_xdg_seen; spin++) {
                if (pump(c, 50) < 0) break;
            }
            out_init(&o, axs, 4); /* ack */
            put32(&o, c->configure_serial);
            send_out(c, &o);
            uint32_t abuf = solid_buffer(c, 80, 60, 0xFFFF00FFu);
            out_init(&o, as, 1);
            put32(&o, abuf);
            put32(&o, 0);
            put32(&o, 0);
            send_out(c, &o);
            out_init(&o, as, 6);
            send_out(c, &o);
            pump(c, 100);
            /* popup B parented to popup A; A is not the topmost popup while
               B exists, so destroying A is an error. */
            uint32_t bs = create_plain_surface(c);
            uint32_t bxs = alloc_id(c);
            out_init(&o, c->xdg, 2);
            put32(&o, bxs);
            put32(&o, bs);
            send_out(c, &o);
            obj_add(c, bxs, OT_XDG_SURFACE);
            uint32_t bpid = make_positioner(c, &rule);
            uint32_t bpop = alloc_id(c);
            out_init(&o, bxs, 2);
            put32(&o, bpop);
            put32(&o, axs);
            put32(&o, bpid);
            send_out(c, &o);
            obj_add(c, bpop, OT_XDG_POPUP);
            out_init(&o, apop, 0); /* xdg_popup.destroy A */
            send_out(c, &o);
        } else if (strcmp(mode, "popup-cycle") == 0) {
            /* Two popups whose parent surfaces form a cycle:
                 P1 lives on surface A, parent is xdg_surface B
                 P2 lives on surface B, parent is xdg_surface A
               Both A and B are mapped role-less wl_surfaces, which is what
               makes the cycle reachable: a popup parent only has to be a
               mapped xdg role.  Before the fix the second edge sent
               dismiss_popup_tree() into unbounded recursion and aborted the
               compositor with a stack overflow on the next surface destroy. */
            initial_registry(c);
            bind_core(c, 0);
            uint32_t buf = solid_buffer(c, 64, 64, 0xFF00FF00u);
            uint32_t sa = create_plain_surface(c);
            out_init(&o, sa, 1); /* A: map it so it can be a popup parent */
            put32(&o, buf);
            put32(&o, 0);
            put32(&o, 0);
            send_out(c, &o);
            out_init(&o, sa, 6);
            send_out(c, &o);
            uint32_t sb = create_plain_surface(c);
            out_init(&o, sb, 1); /* B: mapped too */
            put32(&o, buf);
            put32(&o, 0);
            put32(&o, 0);
            send_out(c, &o);
            out_init(&o, sb, 6);
            send_out(c, &o);
            for (int spin = 0; spin < 100; spin++) {
                if (pump(c, 20) < 0) break;
            }

            uint32_t xa = alloc_id(c);
            out_init(&o, c->xdg, 2);
            put32(&o, xa);
            put32(&o, sa);
            send_out(c, &o);
            obj_add(c, xa, OT_XDG_SURFACE);
            uint32_t xb = alloc_id(c);
            out_init(&o, c->xdg, 2);
            put32(&o, xb);
            put32(&o, sb);
            send_out(c, &o);
            obj_add(c, xb, OT_XDG_SURFACE);

            /* Temporary toplevel on B makes it a legal parent for P1. */
            uint32_t tb = alloc_id(c);
            out_init(&o, xb, 1);
            put32(&o, tb);
            send_out(c, &o);
            obj_add(c, tb, OT_XDG_TOPLEVEL);

            uint32_t pid = make_positioner(c, &rule);
            uint32_t p1 = alloc_id(c);
            out_init(&o, xa, 2); /* A: popup P1, parent B */
            put32(&o, p1);
            put32(&o, xb);
            put32(&o, pid);
            send_out(c, &o);
            obj_add(c, p1, OT_XDG_POPUP);

            /* Drop B's toplevel role: A is now the only role left, and P2
               tries to make B's surface a popup parented to it. */
            out_init(&o, tb, 0);
            send_out(c, &o);

            uint32_t p2 = alloc_id(c);
            out_init(&o, xb, 2); /* B: popup P2, parent A -> cycle */
            put32(&o, p2);
            put32(&o, xa);
            put32(&o, pid);
            send_out(c, &o);
            obj_add(c, p2, OT_XDG_POPUP);

            /* Destroying A dismisses every popup parented to its surface.
               With the cycle in place that walk recurses P2 -> P1 -> P2 ... */
            out_init(&o, sa, 0);
            send_out(c, &o);
        } else if (strcmp(mode, "popup-grab-late") == 0) {
            initial_registry(c);
            bind_core(c, 0);
            create_toplevel(c, 320, 240);
            commit_buffer(c, 320, 240, 1, 1, 0, 0, 0);
            uint32_t ps = create_plain_surface(c);
            uint32_t pxs = alloc_id(c);
            c->popup_xdg = pxs;
            out_init(&o, c->xdg, 2);
            put32(&o, pxs);
            put32(&o, ps);
            send_out(c, &o);
            obj_add(c, pxs, OT_XDG_SURFACE);
            uint32_t pid = make_positioner(c, &rule);
            uint32_t pop = alloc_id(c);
            out_init(&o, pxs, 2);
            put32(&o, pop);
            put32(&o, c->xdg_surface);
            put32(&o, pid);
            send_out(c, &o);
            obj_add(c, pop, OT_XDG_POPUP);
            out_init(&o, ps, 6);
            send_out(c, &o);
            for (int spin = 0; spin < 100 && !c->popup_xdg_seen; spin++) {
                if (pump(c, 50) < 0) break;
            }
            out_init(&o, pxs, 4);
            put32(&o, c->configure_serial);
            send_out(c, &o);
            uint32_t buf = solid_buffer(c, 80, 60, 0xFFFF00FFu);
            out_init(&o, ps, 1);
            put32(&o, buf);
            put32(&o, 0);
            put32(&o, 0);
            send_out(c, &o);
            out_init(&o, ps, 6);
            send_out(c, &o);
            pump(c, 200);
            out_init(&o, pop, 1); /* grab after map */
            put32(&o, c->seat);
            put32(&o, 0);
            send_out(c, &o);
        } else if (strcmp(mode, "viewport-exists") == 0) {
            initial_registry(c);
            bind_core(c, 0);
            bind_global(c, "wp_viewporter", 1, OT_VIEWPORTER, &c->viewporter);
            c->surface = create_plain_surface(c);
            uint32_t v1 = alloc_id(c);
            out_init(&o, c->viewporter, 1);
            put32(&o, v1);
            put32(&o, c->surface);
            send_out(c, &o);
            obj_add(c, v1, OT_VIEWPORT);
            uint32_t v2 = alloc_id(c);
            out_init(&o, c->viewporter, 1);
            put32(&o, v2);
            put32(&o, c->surface);
            send_out(c, &o);
            obj_add(c, v2, OT_VIEWPORT);
        } else if (strcmp(mode, "viewport-bad") == 0) {
            initial_registry(c);
            bind_core(c, 0);
            bind_global(c, "wp_viewporter", 1, OT_VIEWPORTER, &c->viewporter);
            c->surface = create_plain_surface(c);
            uint32_t v = alloc_id(c);
            out_init(&o, c->viewporter, 1);
            put32(&o, v);
            put32(&o, c->surface);
            send_out(c, &o);
            obj_add(c, v, OT_VIEWPORT);
            out_init(&o, v, 2);
            put32(&o, 0);
            put32(&o, 10);
            send_out(c, &o);
        } else if (strcmp(mode, "fractional-exists") == 0) {
            initial_registry(c);
            bind_core(c, 0);
            bind_global(c, "wp_fractional_scale_manager_v1", 1,
                        OT_FRACTIONAL_MANAGER, &c->frac_mgr);
            c->surface = create_plain_surface(c);
            uint32_t f1 = alloc_id(c);
            out_init(&o, c->frac_mgr, 1);
            put32(&o, f1);
            put32(&o, c->surface);
            send_out(c, &o);
            obj_add(c, f1, OT_FRACTIONAL);
            uint32_t f2 = alloc_id(c);
            out_init(&o, c->frac_mgr, 1);
            put32(&o, f2);
            put32(&o, c->surface);
            send_out(c, &o);
            obj_add(c, f2, OT_FRACTIONAL);
        } else if (strcmp(mode, "touch-request") == 0) {
            initial_registry(c);
            bind_global(c, "wl_seat", 5, OT_SEAT, &c->seat);
            uint32_t t = alloc_id(c);
            out_init(&o, c->seat, 2);
            put32(&o, t);
            send_out(c, &o);
            obj_add(c, t, OT_TOUCH);
            out_init(&o, t, 9); /* no such wl_touch request */
            send_out(c, &o);
        } else if (strcmp(mode, "xdg-ack") == 0) {
            initial_registry(c);
            bind_core(c, 0);
            create_toplevel(c, 320, 240);
            commit_buffer(c, 320, 240, 1, 1, 0, 0, 0);
            out_init(&o, c->xdg_surface, 4); /* ack_configure */
            put32(&o, 0xDEADBEEFu);
            send_out(c, &o);
        }
    } else if (strncmp(mode, "sub-", 4) == 0) {
        initial_registry(c);
        bind_core(c, 0);
        bind_subcompositor(c);
        uint32_t parent = create_plain_surface(c);
        uint32_t child = create_plain_surface(c);
        if (strcmp(mode, "sub-self") == 0) {
            get_subsurface(c, parent, parent);
        } else if (strcmp(mode, "sub-role") == 0) {
            uint32_t xid = alloc_id(c);
            out_init(&o, c->xdg, 2); /* xdg_wm_base.get_xdg_surface */
            put32(&o, xid);
            put32(&o, child);
            send_out(c, &o);
            obj_add(c, xid, OT_XDG_SURFACE);
            get_subsurface(c, child, parent);
        } else if (strcmp(mode, "sub-sibling") == 0) {
            uint32_t child2 = create_plain_surface(c);
            uint32_t rogue = create_plain_surface(c);
            uint32_t sub1 = get_subsurface(c, child, parent);
            get_subsurface(c, child2, parent);
            sub_place(c, sub1, rogue, 1);
        } else {
            fprintf(stderr, "unknown probe %s\n", mode);
            return 2;
        }
    } else if (strncmp(mode, "shm-", 4) == 0) {
        initial_registry(c);
        bind_global(c, "wl_shm", 1, OT_SHM, &c->shm);
        uint32_t cb = alloc_id(c);
        out_init(&o, 1, 0);
        put32(&o, cb);
        send_out(c, &o);
        obj_add(c, cb, OT_CALLBACK);
        c->wait_cb = cb;
        c->wait_done = 0;
        if (wait_until(c, pred_sync, 10000) != 1) {
            die("shm bind sync");
        }
        size_t size = 65536;
        int mfd = (int)syscall(SYS_memfd_create, "wl-probe", MFD_CLOEXEC);
        if (mfd < 0 || ftruncate(mfd, (off_t)size) != 0) {
            die("probe memfd");
        }
        uint32_t pool = alloc_id(c);
        out_init(&o, c->shm, 0);
        put32(&o, pool);
        put32(&o, (uint32_t)size);
        o.fds[o.nfds++] = mfd;
        send_out(c, &o);
        obj_add(c, pool, OT_POOL);

        uint32_t buf = alloc_id(c);
        out_init(&o, pool, 0);
        put32(&o, buf);
        if (strcmp(mode, "shm-stride") == 0) {
            put32(&o, 0);
            put32(&o, 100);
            put32(&o, 100);
            put32(&o, 300);
            put32(&o, 0);
        } else if (strcmp(mode, "shm-bounds") == 0) {
            put32(&o, 65000);
            put32(&o, 100);
            put32(&o, 100);
            put32(&o, 400);
            put32(&o, 0);
        } else {
            put32(&o, 0);
            put32(&o, 100);
            put32(&o, 100);
            put32(&o, 400);
            put32(&o, 0xdeadbeefu);
        }
        send_out(c, &o);
    } else {
        fprintf(stderr, "unknown probe %s\n", mode);
        return 2;
    }
    printf("WL-PROBE-SENT mode=%s\n", mode);
    fflush(stdout);
    if (wait_until(c, pred_error, 5000) != 1) {
        printf("WL-PROBE-FAIL mode=%s no error event\n", mode);
        return 3;
    }
    uint32_t want = 0;
    if (strcmp(mode, "bad-opcode") == 0) want = 1;
    else if (strcmp(mode, "bad-object") == 0) want = 0;
    else if (strcmp(mode, "bad-size") == 0) want = 3;
    else if (strcmp(mode, "shm-stride") == 0) want = 1;
    else if (strcmp(mode, "shm-bounds") == 0) want = 2;
    else if (strcmp(mode, "shm-format") == 0) want = 0;
    else if (strcmp(mode, "data-actions") == 0) want = 0;
    else if (strcmp(mode, "sub-role") == 0) want = 0;
    else if (strcmp(mode, "sub-self") == 0) want = 1;
    else if (strcmp(mode, "sub-sibling") == 0) want = 0;
    else if (strcmp(mode, "popup-size") == 0) want = 0;
    else if (strcmp(mode, "popup-anchor") == 0) want = 0;
    else if (strcmp(mode, "positioner-v3") == 0) want = 1;
    else if (strcmp(mode, "popup-incomplete") == 0) want = 5;
    else if (strcmp(mode, "popup-parent") == 0) want = 3;
    else if (strcmp(mode, "popup-role") == 0) want = 2;
    else if (strcmp(mode, "popup-topmost") == 0) want = 2;
    else if (strcmp(mode, "popup-grab-late") == 0) want = 0;
    else if (strcmp(mode, "viewport-exists") == 0) want = 0;
    else if (strcmp(mode, "viewport-bad") == 0) want = 0;
    else if (strcmp(mode, "fractional-exists") == 0) want = 0;
    else if (strcmp(mode, "touch-request") == 0) want = 1;
    else if (strcmp(mode, "xdg-ack") == 0) want = 4;
    else if (strcmp(mode, "popup-cycle") == 0) want = 3;
    if (c->err_code != want) {
        printf("WL-PROBE-FAIL mode=%s code=%u want=%u\n", mode, c->err_code, want);
        return 4;
    }
    printf("WL-ERROR-OK mode=%s object=%u code=%u msg=\"%s\"\n",
           mode, c->err_obj, c->err_code, c->err_msg);
    fflush(stdout);
    return 0;
}

int main(int argc, char **argv) {
    setvbuf(stdout, NULL, _IONBF, 0);
    setvbuf(stderr, NULL, _IONBF, 0);

    const char *path = getenv("XDG_RUNTIME_DIR");
    char default_path[160];
    if (path && path[0]) {
        snprintf(default_path, sizeof(default_path), "%s/wayland-0", path);
        path = default_path;
    } else {
        path = "/run/wayland-0";
    }
    const char *name = "client";
    const char *probe = NULL;
    int width = 640, height = 480;
    int variant = 1;
    int scale = 1;
    int atx = 0, aty = 0;
    int xrgb = 0;
    int brief = 0;
    int data_test = 0;
    int clipboard_test = 0;
    int clipboard_read = 0;
    int clipboard_owner = 0;
    int clipboard_self = 0;
    int sub_test = 0;
    int popup_test = 0;
    int region_test = 0;
    int viewport_test = 0;
    int touch_test = 0;
    int tiling_test = 0;
    int exit_after_ms = 300000;

    for (int i = 1; i < argc; i++) {
        if (strcmp(argv[i], "--socket") == 0 && i + 1 < argc) {
            path = argv[++i];
        } else if (strcmp(argv[i], "--name") == 0 && i + 1 < argc) {
            name = argv[++i];
        } else if (strcmp(argv[i], "--probe") == 0 && i + 1 < argc) {
            probe = argv[++i];
        } else if (strcmp(argv[i], "--grid2") == 0) {
            variant = 2;
        } else if (strcmp(argv[i], "--scale") == 0 && i + 1 < argc) {
            scale = atoi(argv[++i]);
        } else if (strcmp(argv[i], "--attach") == 0 && i + 2 < argc) {
            atx = atoi(argv[++i]);
            aty = atoi(argv[++i]);
        } else if (strcmp(argv[i], "--size") == 0 && i + 1 < argc) {
            if (sscanf(argv[++i], "%dx%d", &width, &height) != 2) {
                die("--size");
            }
        } else if (strcmp(argv[i], "--xrgb") == 0) {
            xrgb = 1;
        } else if (strcmp(argv[i], "--brief") == 0) {
            brief = 1;
        } else if (strcmp(argv[i], "--data-test") == 0) {
            data_test = 1;
        } else if (strcmp(argv[i], "--clipboard-test") == 0) {
            clipboard_test = 1;
        } else if (strcmp(argv[i], "--clipboard-read") == 0) {
            clipboard_read = 1;
        } else if (strcmp(argv[i], "--clipboard-self") == 0) {
            clipboard_self = 1;
        } else if (strcmp(argv[i], "--clipboard-owner") == 0) {
            clipboard_owner = 1;
        } else if (strcmp(argv[i], "--sub-test") == 0) {
            sub_test = 1;
        } else if (strcmp(argv[i], "--popup-test") == 0) {
            popup_test = 1;
        } else if (strcmp(argv[i], "--region-test") == 0) {
            region_test = 1;
        } else if (strcmp(argv[i], "--viewport-test") == 0) {
            viewport_test = 1;
        } else if (strcmp(argv[i], "--touch-test") == 0) {
            touch_test = 1;
        } else if (strcmp(argv[i], "--tiling-test") == 0) {
            tiling_test = 1;
        } else if (strcmp(argv[i], "--exit-after-ms") == 0 && i + 1 < argc) {
            exit_after_ms = atoi(argv[++i]);
        } else {
            fprintf(stderr, "unknown argument %s\n", argv[i]);
            return 2;
        }
    }
    if (width <= 0 || height <= 0 || width > 4096 || height > 4096 ||
        (size_t)width * (size_t)height * 4 > 16u * 1024 * 1024) {
        fprintf(stderr, "invalid size %dx%d\n", width, height);
        return 2;
    }
    if (scale < 1 || scale > 8) {
        fprintf(stderr, "invalid scale %d\n", scale);
        return 2;
    }

    struct client c;
    memset(&c, 0, sizeof(c));
    c.transfer_fd = -1;
    c.tiling_test = tiling_test;
    snprintf(c.name, sizeof(c.name), "%s", name);
    c.next_id = 2;
    c.fd = make_socket(path);
    printf("WL-CLIENT-CONNECTED name=%s socket=%s\n", c.name, path);

    if (probe) {
        int rc = probe_mode(&c, probe);
        close(c.fd);
        for (int i = 0; i < c.nfds; i++) close(c.pending_fds[i]);
        return rc;
    }

    if (sub_test) {
        int rc = sub_test_run(&c);
        close(c.fd);
        for (int i = 0; i < c.nfds; i++) close(c.pending_fds[i]);
        return rc;
    }

    if (data_test) {
        struct client b;
        memset(&b, 0, sizeof(b));
        b.transfer_fd = -1;
        snprintf(b.name, sizeof(b.name), "%s-target", name);
        b.next_id = 2;
        b.fd = make_socket(path);
        printf("WL-DATA-CONNECTED source=%s target=%s\n", c.name, b.name);
        fflush(stdout);
        int rc = data_selftest(&c, &b);
        close(c.fd);
        close(b.fd);
        for (int i = 0; i < c.nfds; i++) close(c.pending_fds[i]);
        for (int i = 0; i < b.nfds; i++) close(b.pending_fds[i]);
        return rc;
    }

    if (clipboard_test) {
        struct client b;
        memset(&b, 0, sizeof(b));
        b.transfer_fd = -1;
        snprintf(b.name, sizeof(b.name), "%s-peer", name);
        b.next_id = 2;
        b.fd = make_socket(path);
        printf("WL-CLIPBOARD-CONNECTED a=%s b=%s\n", c.name, b.name);
        fflush(stdout);
        int rc = clipboard_handoff_test(&c, &b);
        close(c.fd);
        close(b.fd);
        for (int i = 0; i < c.nfds; i++) close(c.pending_fds[i]);
        for (int i = 0; i < b.nfds; i++) close(b.pending_fds[i]);
        return rc;
    }

    if (clipboard_self) {
        int rc = clipboard_self_run(&c);
        close(c.fd);
        for (int i = 0; i < c.nfds; i++) close(c.pending_fds[i]);
        return rc;
    }

    if (clipboard_read || clipboard_owner) {
        int rc = clipboard_read ? clipboard_read_run(&c) : clipboard_owner_run(&c);
        close(c.fd);
        for (int i = 0; i < c.nfds; i++) close(c.pending_fds[i]);
        return rc;
    }

    if (touch_test) {
        int rc = touch_run(&c);
        close(c.fd);
        for (int i = 0; i < c.nfds; i++) close(c.pending_fds[i]);
        return rc;
    }
    if (viewport_test) {
        int rc = viewport_run(&c);
        close(c.fd);
        for (int i = 0; i < c.nfds; i++) close(c.pending_fds[i]);
        return rc;
    }
    if (popup_test) {
        int rc = popup_setup(&c);
        if (rc != 0) {
            close(c.fd);
            return rc;
        }
    } else if (region_test) {
        int rc = region_setup(&c);
        if (rc != 0) {
            close(c.fd);
            return rc;
        }
    } else {
        initial_registry(&c);
        bind_core(&c, 1);
        create_toplevel(&c, width, height);
        printf("WL-CLIENT-CONFIGURED name=%s serial=%u\n", c.name, c.configure_serial);
        commit_buffer(&c, width, height, variant, scale, atx, aty, xrgb);
        c.tile_pool = c.pool;
        c.tile_buffer = c.buffer;
        c.tile_served = c.configure_count;
        c.tile_served_xdg = c.xdg_configure_count;
        printf("WL-CLIENT-READY name=%s w=%d h=%d scale=%d attach=%d,%d variant=%d format=%s\n",
               c.name, width, height, scale, atx, aty, variant, xrgb ? "xrgb8888" : "argb8888");
        fflush(stdout);
    }

    if (brief) {
        printf("WL-CLIENT-DONE name=%s\n", c.name);
        fflush(stdout);
        close(c.fd);
        return 0;
    }

    uint32_t deadline = now_ms() + (uint32_t)exit_after_ms;
    while (!c.close_requested && !c.popup_finished) {
        int left = (int)(deadline - now_ms());
        if ((int32_t)left <= 0) {
            printf("WL-CLIENT-TIMEOUT name=%s\n", c.name);
            fflush(stdout);
            close(c.fd);
            return 4;
        }
        int r = pump(&c, left < 100 ? left : 100);
        if (r < 0) {
            if (c.got_error) {
                printf("WL-CLIENT-ERROR name=%s code=%u\n", c.name, c.err_code);
            } else {
                printf("WL-CLIENT-EOF name=%s\n", c.name);
            }
            fflush(stdout);
            close(c.fd);
            return 5;
        }
        if (c.tiling_test && c.configure_count > c.tile_served &&
            c.xdg_configure_count > c.tile_served_xdg) {
            c.tile_served = c.configure_count;
            c.tile_served_xdg = c.xdg_configure_count;
            int tw = c.cfg_w > 0 ? c.cfg_w : width;
            int th = c.cfg_h > 0 ? c.cfg_h : height;
            struct out ack;
            out_init(&ack, c.xdg_surface, 4); /* xdg_surface.ack_configure */
            put32(&ack, c.configure_serial);
            send_out(&c, &ack);
            printf("WL-TILE-CONFIGURE name=%s w=%d h=%d states=%u\n",
                   c.name, tw, th, c.cfg_state_bits);
            fflush(stdout);
            uint32_t old_pool = c.tile_pool;
            uint32_t old_buffer = c.tile_buffer;
            commit_buffer(&c, tw, th, variant, scale, atx, aty, xrgb);
            if (old_pool && old_buffer && old_buffer != c.buffer) {
                /* Retire only the buffer: the pool is a persistent
                   full-output mapping reused across tile resizes. */
                struct out d;
                out_init(&d, old_buffer, 0); /* wl_buffer.destroy */
                send_out(&c, &d);
            }
            c.tile_pool = c.pool;
            c.tile_buffer = c.buffer;
            printf("WL-TILE-COMMIT name=%s w=%d h=%d serial=%u\n",
                   c.name, tw, th, c.configure_serial);
            fflush(stdout);
        }
    }
    if (c.popup_finished) {
        printf("WL-POPUP-CLIENT-DONE name=%s\n", c.name);
    } else {
        printf("WL-CLIENT-CLOSE name=%s\n", c.name);
    }
    fflush(stdout);
    close(c.fd);
    for (int i = 0; i < c.nfds; i++) close(c.pending_fds[i]);
    return 0;
}
