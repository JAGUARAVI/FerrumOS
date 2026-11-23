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
    case OT_CALLBACK:
        if (op == 0 && rd_u32(&r, &a) == 0) {
            printf("WL-CALLBACK id=%u serial=%u\n", obj, a);
            if (obj == c->wait_cb) {
                c->wait_done = 1;
            }
            if (obj == c->frame_cb) {
                c->frame_done = 1;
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
            printf("WL-SEAT-CAPS caps=%u\n", a);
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
                fflush(stdout);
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
            printf("WL-XDG-CONFIGURE serial=%u\n", a);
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
                    ? "ferrum-dnd-payload" : "ferrum-clipboard-payload";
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

static void bind_core(struct client *c, int with_input) {
    bind_global(c, "wl_compositor", 4, OT_COMPOSITOR, &c->compositor);
    bind_global(c, "wl_shm", 1, OT_SHM, &c->shm);
    bind_global(c, "wl_seat", 5, OT_SEAT, &c->seat);
    bind_global(c, "wl_output", 3, OT_OUTPUT, &c->output);
    bind_global(c, "xdg_wm_base", 1, OT_XDG_BASE, &c->xdg);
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
    out_str(&o, "wl-shm-client");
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
    size_t size = stride * (size_t)height;
    int mfd = (int)syscall(SYS_memfd_create, "wl-shm", MFD_CLOEXEC);
    if (mfd < 0) {
        die("memfd_create");
    }
    if (ftruncate(mfd, (off_t)size) != 0) {
        die("ftruncate");
    }
    uint32_t *pix = mmap(NULL, size, PROT_READ | PROT_WRITE, MAP_SHARED, mfd, 0);
    if (pix == MAP_FAILED) {
        die("mmap shm");
    }
    for (int y = 0; y < height; y++) {
        for (int x = 0; x < width; x++) {
            pix[(size_t)y * (size_t)(width) + (size_t)x] = grid_color(x, y, width, height, variant);
        }
    }

    struct out o;
    c->pool = alloc_id(c);
    out_init(&o, c->shm, 0); /* wl_shm.create_pool */
    put32(&o, c->pool);
    put32(&o, (uint32_t)size);
    o.fds[o.nfds++] = mfd;
    if (send_out(c, &o) < 0) {
        die("create_pool send");
    }
    obj_add(c, c->pool, OT_POOL);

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
            if (strcmp(c->transfer, c->transfer_expect) != 0) {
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
    int sub_test = 0;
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
        } else if (strcmp(argv[i], "--sub-test") == 0) {
            sub_test = 1;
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

    initial_registry(&c);
    bind_core(&c, 1);
    create_toplevel(&c, width, height);
    printf("WL-CLIENT-CONFIGURED name=%s serial=%u\n", c.name, c.configure_serial);
    commit_buffer(&c, width, height, variant, scale, atx, aty, xrgb);
    printf("WL-CLIENT-READY name=%s w=%d h=%d scale=%d attach=%d,%d variant=%d format=%s\n",
           c.name, width, height, scale, atx, aty, variant, xrgb ? "xrgb8888" : "argb8888");
    fflush(stdout);

    if (brief) {
        printf("WL-CLIENT-DONE name=%s\n", c.name);
        fflush(stdout);
        close(c.fd);
        return 0;
    }

    uint32_t deadline = now_ms() + (uint32_t)exit_after_ms;
    while (!c.close_requested) {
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
    }
    printf("WL-CLIENT-CLOSE name=%s\n", c.name);
    fflush(stdout);
    close(c.fd);
    for (int i = 0; i < c.nfds; i++) close(c.pending_fds[i]);
    return 0;
}
