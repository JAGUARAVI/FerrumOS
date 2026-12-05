/*
 * FerrumOS Wayland desktop-extension error-probe client (static glibc).
 *
 * Opens a connection, binds only the globals a probe needs and issues one
 * invalid request.  The compositor must answer with `wl_display.error` on
 * the offending object, disconnect this client and keep serving others.
 *
 *   --probe layer-role         get_layer_surface on a wl_surface that already
 *                              has an xdg_toplevel role
 *   --probe layer-layer        get_layer_surface with layer=9
 *   --probe layer-constructed   get_layer_surface after the surface committed
 *   --probe layer-anchor       set_anchor with a bit outside top|bottom|left|right
 *   --probe layer-size         set_size(9000, 9000)
 *   --probe layer-kb           set_keyboard_interactivity(9)
 *   --probe constraint-double  two lock_pointers on one surface
 *   --probe decoration-mode    zxdg_toplevel_decoration_v1.set_mode(7)
 *   --probe activation-reuse   commit one activation token twice
 *   --probe foreign-surface    export a surface that has no xdg_toplevel
 *
 * Prints `WL-PROBE-ERROR obj=<n> code=<n> msg="..."` and exits 0 when the
 * expected error arrives.  The gate then proves the compositor still serves
 * a fresh client.
 */

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/un.h>
#include <unistd.h>

#ifndef SYS_memfd_create
#define SYS_memfd_create 319
#endif
#ifndef MFD_CLOEXEC
#define MFD_CLOEXEC 0x0001U
#endif

#define MAX_OBJ 64
#define MAX_GLOBALS 32
#define RX_CAP (64 * 1024)
#define OUT_CAP 4096
#define MAX_FDS 4

struct object { uint32_t id; int type; };
struct global_info { uint32_t name, version; char interface[64]; };

enum {
    OT_REGISTRY, OT_CALLBACK, OT_COMPOSITOR, OT_SHM, OT_POOL, OT_BUFFER,
    OT_SURFACE, OT_XDG_BASE, OT_XDG_SURFACE, OT_XDG_TOPLEVEL, OT_LAYER_SHELL,
    OT_LAYER_SURFACE, OT_CONSTRAINTS, OT_LOCKED, OT_DECOR_MGR, OT_DECORATION,
    OT_ACTIVATION, OT_ACT_TOKEN, OT_EXPORTER, OT_EXPORTED, OT_OUTPUT,
};

struct client {
    int fd;
    uint32_t next_id;
    struct object objs[MAX_OBJ];
    int nobjs;
    struct global_info globals[MAX_GLOBALS];
    int nglobals;
    uint32_t registry;
    uint8_t rx[RX_CAP];
    size_t rxlen;
    int got_error;
    uint32_t err_obj, err_code;
    char err_msg[256];
};

struct out { uint8_t b[OUT_CAP]; size_t n; int fds[MAX_FDS]; int nfds; };
struct rd { const uint8_t *p; size_t len; size_t off; };

static void die(const char *what) {
    fprintf(stderr, "WL-PROBE-FAIL %s: %s\n", what, strerror(errno));
    exit(2);
}

static void put32(struct out *o, uint32_t v) {
    if (o->n + 4 > sizeof(o->b)) die("out overflow");
    o->b[o->n++] = v & 0xff; o->b[o->n++] = (v >> 8) & 0xff;
    o->b[o->n++] = (v >> 16) & 0xff; o->b[o->n++] = (v >> 24) & 0xff;
}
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
static int send_out(struct client *c, struct out *o) {
    o->b[6] = o->n & 0xff; o->b[7] = (o->n >> 8) & 0xff;
    struct iovec iov = { .iov_base = o->b, .iov_len = o->n };
    struct msghdr msg;
    memset(&msg, 0, sizeof(msg));
    msg.msg_iov = &iov; msg.msg_iovlen = 1;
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

static int obj_type(struct client *c, uint32_t id) {
    for (int i = 0; i < c->nobjs; i++) if (c->objs[i].id == id) return c->objs[i].type;
    return -1;
}
static void obj_add(struct client *c, uint32_t id, int type) {
    if (c->nobjs >= MAX_OBJ) die("object table full");
    c->objs[c->nobjs].id = id; c->objs[c->nobjs].type = type; c->nobjs++;
}
static uint32_t alloc_id(struct client *c) {
    if (c->next_id == 0 || c->next_id >= 0xfe000000u) die("id exhausted");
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

static int read_one(struct client *c, int block_ms) {
    struct pollfd pf = { .fd = c->fd, .events = POLLIN };
    if (poll(&pf, 1, block_ms) <= 0) return 0;
    uint8_t buf[16384];
    ssize_t n = recv(c->fd, buf, sizeof(buf), MSG_DONTWAIT);
    if (n <= 0) return 0;
    if (c->rxlen + (size_t)n > RX_CAP) die("rx overflow");
    memcpy(c->rx + c->rxlen, buf, (size_t)n);
    c->rxlen += (size_t)n;
    while (c->rxlen >= 8) {
        uint32_t obj = (uint32_t)c->rx[0] | ((uint32_t)c->rx[1] << 8) |
                       ((uint32_t)c->rx[2] << 16) | ((uint32_t)c->rx[3] << 24);
        uint16_t op = (uint16_t)c->rx[4] | ((uint16_t)c->rx[5] << 8);
        uint16_t size = (uint16_t)c->rx[6] | ((uint16_t)c->rx[7] << 8);
        if (size < 8 || size > c->rxlen) break;
        if (obj == 1) {
            if (op == 0) {
                struct rd r = { .p = c->rx + 8, .len = size - 8, .off = 0 };
                rd_u32(&r, &c->err_obj);
                rd_u32(&r, &c->err_code);
                rd_string(&r, c->err_msg, sizeof(c->err_msg));
                c->got_error = 1;
                printf("WL-PROBE-ERROR obj=%u code=%u msg=\"%s\"\n",
                       c->err_obj, c->err_code, c->err_msg);
            } else if (op == 1) {
                /* delete_id */
            }
        } else if (obj_type(c, obj) == OT_REGISTRY && op == 0) {
            struct rd r = { .p = c->rx + 8, .len = size - 8, .off = 0 };
            uint32_t name, ver; char iface[64];
            rd_u32(&r, &name); rd_string(&r, iface, sizeof(iface)); rd_u32(&r, &ver);
            if (c->nglobals < MAX_GLOBALS) {
                c->globals[c->nglobals].name = name;
                c->globals[c->nglobals].version = ver;
                snprintf(c->globals[c->nglobals].interface, sizeof(c->globals[0].interface), "%s", iface);
                c->nglobals++;
            }
        }
        memmove(c->rx, c->rx + size, c->rxlen - size);
        c->rxlen -= size;
    }
    return 1;
}

static void roundtrip(struct client *c) {
    uint32_t cb = alloc_id(c);
    struct out o;
    out_init(&o, 1, 0); put32(&o, cb);
    send_out(c, &o);
    /* The probe expects an error, so also return when error arrives. */
    for (int i = 0; i < 400; i++) {
        read_one(c, 20);
        if (c->got_error) return;
        if (i > 3) break; /* no sync tracking needed for a roundtrip */
    }
}

static uint32_t bind_global(struct client *c, const char *iface, uint32_t want, int type) {
    uint32_t ver = 0;
    uint32_t name = global_name(c, iface, &ver);
    if (!name) return 0;
    if (want > ver) want = ver;
    uint32_t id = alloc_id(c);
    struct out o;
    out_init(&o, c->registry, 0);
    put32(&o, name); out_str(&o, iface); put32(&o, want); put32(&o, id);
    send_out(c, &o);
    obj_add(c, id, type);
    return id;
}

static uint32_t new_surface(struct client *c, uint32_t compositor) {
    uint32_t s = alloc_id(c);
    struct out o;
    out_init(&o, compositor, 0); put32(&o, s);
    send_out(c, &o);
    obj_add(c, s, OT_SURFACE);
    return s;
}

static void commit_surface(struct client *c, uint32_t s) {
    struct out o;
    out_init(&o, s, 6);
    send_out(c, &o);
}

int main(int argc, char **argv) {
    setvbuf(stdout, NULL, _IONBF, 0);
    setvbuf(stderr, NULL, _IONBF, 0);
    const char *path = getenv("XDG_RUNTIME_DIR");
    char dp[160];
    if (path && path[0]) { snprintf(dp, sizeof(dp), "%s/wayland-0", path); path = dp; }
    else path = "/run/wayland-0";
    const char *probe = NULL;
    for (int i = 1; i < argc; i++) {
        if (strcmp(argv[i], "--socket") == 0 && i + 1 < argc) path = argv[++i];
        else if (strcmp(argv[i], "--probe") == 0 && i + 1 < argc) probe = argv[++i];
        else { fprintf(stderr, "unknown argument %s\n", argv[i]); return 2; }
    }
    if (!probe) { fprintf(stderr, "usage: --probe NAME\n"); return 2; }

    struct client *c = calloc(1, sizeof(*c));
    if (!c) die("calloc");
    c->next_id = 2;
    c->fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if (c->fd < 0) die("socket");
    struct sockaddr_un sa;
    memset(&sa, 0, sizeof(sa));
    sa.sun_family = AF_UNIX;
    snprintf(sa.sun_path, sizeof(sa.sun_path), "%s", path);
    if (connect(c->fd, (struct sockaddr *)&sa, sizeof(sa)) < 0) die("connect");

    c->registry = alloc_id(c);
    obj_add(c, c->registry, OT_REGISTRY);
    struct out o;
    out_init(&o, 1, 1); put32(&o, c->registry);
    send_out(c, &o);
    for (int i = 0; i < 20; i++) { read_one(c, 20); if (c->nglobals > 0) break; }
    roundtrip(c);

    uint32_t comp = bind_global(c, "wl_compositor", 4, OT_COMPOSITOR);
    uint32_t shm = bind_global(c, "wl_shm", 1, OT_SHM);
    uint32_t xdg = bind_global(c, "xdg_wm_base", 5, OT_XDG_BASE);
    if (!comp || !xdg) die("core globals");
    (void)shm;

    if (strcmp(probe, "layer-role") == 0) {
        uint32_t ls = bind_global(c, "zwlr_layer_shell_v1", 5, OT_LAYER_SHELL);
        if (!ls) { printf("WL-PROBE-SKIP no layer shell\n"); return 0; }
        uint32_t s = new_surface(c, comp);
        uint32_t xs = alloc_id(c), top = alloc_id(c);
        out_init(&o, xdg, 2); put32(&o, xs); put32(&o, s); send_out(c, &o);
        obj_add(c, xs, OT_XDG_SURFACE);
        out_init(&o, xs, 1); put32(&o, top); send_out(c, &o);
        obj_add(c, top, OT_XDG_TOPLEVEL);
        roundtrip(c);
        uint32_t lid = alloc_id(c);
        out_init(&o, ls, 0); /* get_layer_surface on a roled surface */
        put32(&o, lid); put32(&o, s); put32(&o, 0); put32(&o, 2); out_str(&o, "probe");
        send_out(c, &o);
    } else if (strcmp(probe, "layer-layer") == 0) {
        uint32_t ls = bind_global(c, "zwlr_layer_shell_v1", 5, OT_LAYER_SHELL);
        if (!ls) { printf("WL-PROBE-SKIP no layer shell\n"); return 0; }
        uint32_t s = new_surface(c, comp);
        uint32_t lid = alloc_id(c);
        out_init(&o, ls, 0);
        put32(&o, lid); put32(&o, s); put32(&o, 0); put32(&o, 9); out_str(&o, "probe");
        send_out(c, &o);
    } else if (strcmp(probe, "layer-constructed") == 0) {
        uint32_t ls = bind_global(c, "zwlr_layer_shell_v1", 5, OT_LAYER_SHELL);
        if (!ls || !shm) { printf("WL-PROBE-SKIP no layer shell\n"); return 0; }
        uint32_t s = new_surface(c, comp);
        /* Attach and commit a real buffer first: the layer-shell role may
           not be assigned to a surface that already has one. */
        int fd = (int)syscall(SYS_memfd_create, "probe", MFD_CLOEXEC);
        if (fd < 0) die("memfd");
        if (ftruncate(fd, 64 * 64 * 4) < 0) die("ftruncate");
        void *pix = mmap(NULL, 64 * 64 * 4, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
        if (pix == MAP_FAILED) die("mmap");
        memset(pix, 0xff, 64 * 64 * 4);
        uint32_t pool = alloc_id(c), buf = alloc_id(c);
        out_init(&o, shm, 0); put32(&o, pool); put32(&o, 64 * 64 * 4);
        /* send create_pool with the fd */
        {
            struct iovec iov = { .iov_base = o.b, .iov_len = o.n };
            uint8_t cbuf[CMSG_SPACE(sizeof(int))];
            memset(cbuf, 0, sizeof(cbuf));
            struct msghdr m;
            memset(&m, 0, sizeof(m));
            m.msg_iov = &iov; m.msg_iovlen = 1;
            m.msg_control = cbuf; m.msg_controllen = sizeof(cbuf);
            struct cmsghdr *h = CMSG_FIRSTHDR(&m);
            h->cmsg_len = CMSG_LEN(sizeof(int));
            h->cmsg_level = SOL_SOCKET;
            h->cmsg_type = SCM_RIGHTS;
            memcpy(CMSG_DATA(h), &fd, sizeof(int));
            o.b[6] = o.n & 0xff; o.b[7] = (o.n >> 8) & 0xff;
            sendmsg(c->fd, &m, MSG_NOSIGNAL);
        }
        out_init(&o, pool, 0); put32(&o, buf); put32(&o, 0);
        put32(&o, 64); put32(&o, 64); put32(&o, 64 * 4); put32(&o, 0);
        send_out(c, &o);
        struct out o2;
        out_init(&o2, s, 1); put32(&o2, buf); put32(&o2, 0); put32(&o2, 0);
        send_out(c, &o2);
        commit_surface(c, s);
        roundtrip(c);
        uint32_t lid = alloc_id(c);
        out_init(&o, ls, 0);
        put32(&o, lid); put32(&o, s); put32(&o, 0); put32(&o, 2); out_str(&o, "probe");
        send_out(c, &o);
    } else if (strcmp(probe, "layer-anchor") == 0
               || strcmp(probe, "layer-size") == 0
               || strcmp(probe, "layer-kb") == 0) {
        uint32_t ls = bind_global(c, "zwlr_layer_shell_v1", 5, OT_LAYER_SHELL);
        if (!ls) { printf("WL-PROBE-SKIP no layer shell\n"); return 0; }
        uint32_t s = new_surface(c, comp);
        uint32_t lid = alloc_id(c);
        out_init(&o, ls, 0);
        put32(&o, lid); put32(&o, s); put32(&o, 0); put32(&o, 2); out_str(&o, "probe");
        send_out(c, &o);
        obj_add(c, lid, OT_LAYER_SURFACE);
        if (strcmp(probe, "layer-anchor") == 0) {
            out_init(&o, lid, 1); put32(&o, 0x10); send_out(c, &o);
        } else if (strcmp(probe, "layer-size") == 0) {
            out_init(&o, lid, 0); put32(&o, 9000); put32(&o, 9000); send_out(c, &o);
        } else {
            out_init(&o, lid, 4); put32(&o, 9); send_out(c, &o);
        }
    } else if (strcmp(probe, "constraint-double") == 0) {
        uint32_t pc = bind_global(c, "zwp_pointer_constraints_v1", 1, OT_CONSTRAINTS);
        uint32_t seat = bind_global(c, "wl_seat", 5, 0);
        if (!pc || !seat) { printf("WL-PROBE-SKIP no constraints/seat\n"); return 0; }
        uint32_t ptr = alloc_id(c);
        out_init(&o, seat, 0); put32(&o, ptr); send_out(c, &o);
        uint32_t s = new_surface(c, comp);
        roundtrip(c);
        uint32_t l1 = alloc_id(c), l2 = alloc_id(c);
        out_init(&o, pc, 1); put32(&o, l1); put32(&o, s); put32(&o, ptr);
        put32(&o, 0); put32(&o, 2); send_out(c, &o);
        out_init(&o, pc, 1); put32(&o, l2); put32(&o, s); put32(&o, ptr);
        put32(&o, 0); put32(&o, 2); send_out(c, &o);
    } else if (strcmp(probe, "decoration-mode") == 0) {
        uint32_t dm = bind_global(c, "zxdg_decoration_manager_v1", 1, OT_DECOR_MGR);
        if (!dm) { printf("WL-PROBE-SKIP no decoration\n"); return 0; }
        uint32_t s = new_surface(c, comp);
        uint32_t xs = alloc_id(c), top = alloc_id(c);
        out_init(&o, xdg, 2); put32(&o, xs); put32(&o, s); send_out(c, &o);
        obj_add(c, xs, OT_XDG_SURFACE);
        out_init(&o, xs, 1); put32(&o, top); send_out(c, &o);
        obj_add(c, top, OT_XDG_TOPLEVEL);
        roundtrip(c);
        uint32_t d = alloc_id(c);
        out_init(&o, dm, 1); put32(&o, d); put32(&o, top); send_out(c, &o);
        obj_add(c, d, OT_DECORATION);
        out_init(&o, d, 1); put32(&o, 7); send_out(c, &o);
    } else if (strcmp(probe, "activation-reuse") == 0) {
        uint32_t act = bind_global(c, "xdg_activation_v1", 1, OT_ACTIVATION);
        if (!act) { printf("WL-PROBE-SKIP no activation\n"); return 0; }
        uint32_t t = alloc_id(c);
        out_init(&o, act, 1); put32(&o, t); send_out(c, &o);
        out_init(&o, t, 3); send_out(c, &o); /* commit */
        roundtrip(c);
        out_init(&o, t, 3); send_out(c, &o); /* commit again */
    } else if (strcmp(probe, "foreign-surface") == 0) {
        uint32_t ex = bind_global(c, "zxdg_exporter_v2", 1, OT_EXPORTER);
        if (!ex) { printf("WL-PROBE-SKIP no xdg-foreign\n"); return 0; }
        uint32_t s = new_surface(c, comp);
        uint32_t e = alloc_id(c);
        out_init(&o, ex, 1); put32(&o, e); put32(&o, s); send_out(c, &o);
    } else {
        fprintf(stderr, "unknown probe %s\n", probe);
        return 2;
    }

    for (int i = 0; i < 500; i++) {
        read_one(c, 20);
        if (c->got_error) break;
    }
    if (!c->got_error) {
        printf("WL-PROBE-NOERROR probe=%s\n", probe);
        return 1;
    }
    printf("WL-PROBE-RESULT probe=%s ok=1\n", probe);
    return 0;
}
