/*
 * FerrumOS DRM primary-node master/auth, capability and plane/property probe.
 *
 * Static glibc Linux binary; no libdrm.  Every struct and ioctl number is the
 * Linux UAPI encoding, so this exercises the kernel ABI rather than a helper
 * library.  The probe deliberately checks the honesty boundary: master is
 * exclusive and released on close/process death, render nodes reject
 * master/auth/planes/properties/SETCRTC/DIRTYFB with EACCES while allowing
 * dumb-buffer create/map/destroy (Linux's render-node rule, needed by GBM),
 * vblank/atomic/modifier capabilities are 0, and the one primary plane plus
 * its immutable "type" property are enumerable.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/wait.h>
#include <unistd.h>

#define DRM_IOCTL_BASE 'd'
#define DRM_IO(nr) _IO(DRM_IOCTL_BASE, nr)
#define DRM_IOR(nr, type) _IOR(DRM_IOCTL_BASE, nr, type)
#define DRM_IOW(nr, type) _IOW(DRM_IOCTL_BASE, nr, type)
#define DRM_IOWR(nr, type) _IOWR(DRM_IOCTL_BASE, nr, type)

struct drm_unique {
    uint64_t unique_len;
    uint64_t unique;
};

struct drm_auth {
    uint32_t magic;
};

struct drm_get_cap {
    uint64_t capability;
    uint64_t value;
};

struct drm_set_client_cap {
    uint64_t capability;
    uint64_t value;
};

struct drm_mode_modeinfo {
    uint32_t clock;
    uint16_t hdisplay, hsync_start, hsync_end, htotal, hskew;
    uint16_t vdisplay, vsync_start, vsync_end, vtotal, vscan;
    uint32_t vrefresh;
    uint32_t flags;
    uint32_t type;
    char name[32];
};

struct drm_mode_card_res {
    uint64_t fb_id_ptr;
    uint64_t crtc_id_ptr;
    uint64_t connector_id_ptr;
    uint64_t encoder_id_ptr;
    uint32_t count_fbs;
    uint32_t count_crtcs;
    uint32_t count_connectors;
    uint32_t count_encoders;
    uint32_t min_width;
    uint32_t max_width;
    uint32_t min_height;
    uint32_t max_height;
};

struct drm_mode_get_connector {
    uint64_t encoders_ptr;
    uint64_t modes_ptr;
    uint64_t props_ptr;
    uint64_t prop_values_ptr;
    uint32_t count_modes;
    uint32_t count_props;
    uint32_t count_encoders;
    uint32_t encoder_id;
    uint32_t connector_id;
    uint32_t connector_type;
    uint32_t connector_type_id;
    uint32_t connection;
    uint32_t mm_width;
    uint32_t mm_height;
    uint32_t subpixel;
    uint32_t pad;
};

struct drm_mode_crtc {
    uint64_t set_connectors_ptr;
    uint32_t count_connectors;
    uint32_t crtc_id;
    uint32_t fb_id;
    uint32_t x;
    uint32_t y;
    uint32_t gamma_size;
    uint32_t mode_valid;
    struct drm_mode_modeinfo mode;
};

struct drm_mode_get_plane_res {
    uint64_t plane_id_ptr;
    uint32_t count_planes;
};

struct drm_mode_get_plane {
    uint32_t plane_id;
    uint32_t crtc_id;
    uint32_t fb_id;
    uint32_t possible_crtcs;
    uint32_t gamma_size;
    uint32_t count_format_types;
    uint64_t format_type_ptr;
};

struct drm_mode_get_property {
    uint64_t values_ptr;
    uint64_t enum_blob_ptr;
    uint32_t prop_id;
    uint32_t flags;
    char name[32];
    uint32_t count_values;
    uint32_t count_enum_blobs;
};

struct drm_mode_property_enum {
    uint64_t value;
    char name[32];
};

struct drm_mode_obj_get_properties {
    uint64_t props_ptr;
    uint64_t prop_values_ptr;
    uint32_t count_props;
    uint32_t obj_id;
    uint32_t obj_type;
};

struct drm_mode_get_blob {
    uint32_t blob_id;
    uint32_t length;
    uint64_t data;
};

struct drm_mode_create_dumb {
    uint32_t height;
    uint32_t width;
    uint32_t bpp;
    uint32_t flags;
    uint32_t handle;
    uint32_t pitch;
    uint64_t size;
};

struct drm_mode_destroy_dumb {
    uint32_t handle;
};

struct drm_mode_fb_dirty_cmd {
    uint32_t fb_id;
    uint32_t flags;
    uint32_t color;
    uint32_t num_clips;
    uint64_t clips_ptr;
};

struct drm_mode_crtc_page_flip {
    uint32_t crtc_id;
    uint32_t fb_id;
    uint32_t flags;
    uint32_t reserved;
    uint64_t user_data;
};

#define DRM_IOCTL_GET_UNIQUE DRM_IOWR(0x01, struct drm_unique)
#define DRM_IOCTL_GET_MAGIC DRM_IOR(0x02, struct drm_auth)
#define DRM_IOCTL_GET_CAP DRM_IOWR(0x0c, struct drm_get_cap)
#define DRM_IOCTL_SET_CLIENT_CAP DRM_IOW(0x0d, struct drm_set_client_cap)
#define DRM_IOCTL_AUTH_MAGIC DRM_IOW(0x11, struct drm_auth)
#define DRM_IOCTL_SET_MASTER DRM_IO(0x1e)
#define DRM_IOCTL_DROP_MASTER DRM_IO(0x1f)
#define DRM_IOCTL_MODE_GETRESOURCES DRM_IOWR(0xa0, struct drm_mode_card_res)
#define DRM_IOCTL_MODE_SETCRTC DRM_IOWR(0xa2, struct drm_mode_crtc)
#define DRM_IOCTL_MODE_GETCONNECTOR DRM_IOWR(0xa7, struct drm_mode_get_connector)
#define DRM_IOCTL_MODE_GETPROPERTY DRM_IOWR(0xaa, struct drm_mode_get_property)
#define DRM_IOCTL_MODE_GETPROPBLOB DRM_IOWR(0xac, struct drm_mode_get_blob)
#define DRM_IOCTL_MODE_PAGE_FLIP DRM_IOWR(0xb0, struct drm_mode_crtc_page_flip)
#define DRM_IOCTL_MODE_DIRTYFB DRM_IOWR(0xb1, struct drm_mode_fb_dirty_cmd)
#define DRM_IOCTL_MODE_CREATE_DUMB DRM_IOWR(0xb2, struct drm_mode_create_dumb)
#define DRM_IOCTL_MODE_DESTROY_DUMB DRM_IOWR(0xb4, struct drm_mode_destroy_dumb)
#define DRM_IOCTL_MODE_GETPLANERESOURCES \
    DRM_IOWR(0xb5, struct drm_mode_get_plane_res)
#define DRM_IOCTL_MODE_GETPLANE DRM_IOWR(0xb6, struct drm_mode_get_plane)
#define DRM_IOCTL_MODE_OBJ_GETPROPERTIES \
    DRM_IOWR(0xb9, struct drm_mode_obj_get_properties)

#define DRM_CAP_DUMB_BUFFER 0x1
#define DRM_CAP_VBLANK_HIGH_CRTC 0x2
#define DRM_CAP_DUMB_PREFERRED_DEPTH 0x3
#define DRM_CAP_DUMB_PREFER_SHADOW 0x4
#define DRM_CAP_PRIME 0x5
#define DRM_CAP_TIMESTAMP_MONOTONIC 0x6
#define DRM_CAP_ASYNC_PAGE_FLIP 0x7
#define DRM_CAP_CURSOR_WIDTH 0x8
#define DRM_CAP_CURSOR_HEIGHT 0x9
#define DRM_CAP_ADDFB2_MODIFIERS 0x10
#define DRM_CAP_PAGE_FLIP_TARGET 0x11
#define DRM_CAP_CRTC_IN_VBLANK_EVENT 0x12
#define DRM_CAP_SYNCOBJ 0x13
#define DRM_CAP_SYNCOBJ_TIMELINE 0x14
#define DRM_CAP_ATOMIC_ASYNC_PAGE_FLIP 0x15

#define DRM_CLIENT_CAP_STEREO_3D 1
#define DRM_CLIENT_CAP_UNIVERSAL_PLANES 2
#define DRM_CLIENT_CAP_ATOMIC 3
#define DRM_CLIENT_CAP_ASPECT_RATIO 4
#define DRM_CLIENT_CAP_WRITEBACK_CONNECTORS 5
#define DRM_CLIENT_CAP_CURSOR_PLANE_HOTSPOT 6

#define DRM_MODE_PROP_IMMUTABLE (1 << 2)
#define DRM_MODE_PROP_ENUM (1 << 3)
#define DRM_MODE_OBJECT_PLANE 0xeeeeeeeeu
#define DRM_FORMAT_XRGB8888 0x34325258u
#define DRM_PLANE_TYPE_PRIMARY 1

#define CRTC_ID 0x10u
#define PLANE_ID 0x30000001u
#define PROP_PLANE_TYPE_ID 0x30000002u

static int failures;

static void fail(const char *what, long got, long want) {
    fprintf(stderr, "DRM-MASTER-FAIL %s: got %ld (%s), want %ld (%s)\n", what,
            got, got < 0 ? strerror((int)-got) : "ok", want,
            want < 0 ? strerror((int)-want) : "ok");
    failures++;
}

static int expect_errno(const char *what, int rc, int want) {
    if (rc != -1 || errno != want) {
        fail(what, rc == -1 ? -errno : 0, -want);
        return 0;
    }
    return 1;
}

static int expect_ok(const char *what, int rc) {
    if (rc != 0) {
        fail(what, -errno, 0);
        return 0;
    }
    return 1;
}

static int get_cap(int fd, uint64_t cap, uint64_t want, const char *name) {
    struct drm_get_cap c;
    memset(&c, 0, sizeof(c));
    c.capability = cap;
    if (ioctl(fd, DRM_IOCTL_GET_CAP, &c) != 0) {
        fail(name, -errno, 0);
        return 0;
    }
    if (c.value != want) {
        fail(name, (long)c.value, (long)want);
        return 0;
    }
    return 1;
}

static int get_magic(int fd, uint32_t *magic) {
    struct drm_auth a;
    memset(&a, 0, sizeof(a));
    if (ioctl(fd, DRM_IOCTL_GET_MAGIC, &a) != 0)
        return -errno;
    *magic = a.magic;
    return 0;
}

static void render_node_tests(int fd) {
    uint32_t magic = 0;
    struct drm_auth a;
    struct drm_mode_get_plane_res pr;
    struct drm_mode_get_plane p;
    struct drm_mode_get_property prop;
    struct drm_mode_obj_get_properties op;
    struct drm_mode_get_blob blob;
    struct drm_mode_get_connector conn;
    struct drm_mode_create_dumb dumb;
    struct drm_mode_crtc crtc;
    struct drm_mode_fb_dirty_cmd dirty;
    struct drm_set_client_cap sc;

    printf("DRM-MASTER-RENDER node 226:128\n");
    errno = 0;
    expect_errno("render GET_MAGIC",
                 ioctl(fd, DRM_IOCTL_GET_MAGIC, &a), EACCES);
    memset(&a, 0, sizeof(a));
    expect_errno("render AUTH_MAGIC",
                 ioctl(fd, DRM_IOCTL_AUTH_MAGIC, &a), EACCES);
    expect_errno("render SET_MASTER", ioctl(fd, DRM_IOCTL_SET_MASTER, 0),
                 EACCES);
    expect_errno("render DROP_MASTER", ioctl(fd, DRM_IOCTL_DROP_MASTER, 0),
                 EACCES);
    struct drm_unique u;
    memset(&u, 0, sizeof(u));
    expect_errno("render GET_UNIQUE", ioctl(fd, DRM_IOCTL_GET_UNIQUE, &u),
                 EACCES);

    get_cap(fd, DRM_CAP_PRIME, 3, "render PRIME");
    get_cap(fd, DRM_CAP_SYNCOBJ, 1, "render SYNCOBJ");
    get_cap(fd, DRM_CAP_TIMESTAMP_MONOTONIC, 0, "render TIMESTAMP_MONOTONIC");
    get_cap(fd, DRM_CAP_CRTC_IN_VBLANK_EVENT, 0,
            "render CRTC_IN_VBLANK_EVENT");

    memset(&sc, 0, sizeof(sc));
    sc.capability = DRM_CLIENT_CAP_UNIVERSAL_PLANES;
    sc.value = 1;
    expect_errno("render SET_CLIENT_CAP",
                 ioctl(fd, DRM_IOCTL_SET_CLIENT_CAP, &sc), EACCES);

    memset(&pr, 0, sizeof(pr));
    expect_errno("render GETPLANERESOURCES",
                 ioctl(fd, DRM_IOCTL_MODE_GETPLANERESOURCES, &pr), EACCES);
    memset(&p, 0, sizeof(p));
    p.plane_id = PLANE_ID;
    expect_errno("render GETPLANE", ioctl(fd, DRM_IOCTL_MODE_GETPLANE, &p),
                 EACCES);
    memset(&prop, 0, sizeof(prop));
    prop.prop_id = PROP_PLANE_TYPE_ID;
    expect_errno("render GETPROPERTY",
                 ioctl(fd, DRM_IOCTL_MODE_GETPROPERTY, &prop), EACCES);
    memset(&op, 0, sizeof(op));
    op.obj_id = PLANE_ID;
    op.obj_type = DRM_MODE_OBJECT_PLANE;
    expect_errno("render OBJ_GETPROPERTIES",
                 ioctl(fd, DRM_IOCTL_MODE_OBJ_GETPROPERTIES, &op), EACCES);
    memset(&blob, 0, sizeof(blob));
    expect_errno("render GETPROPBLOB",
                 ioctl(fd, DRM_IOCTL_MODE_GETPROPBLOB, &blob), EACCES);
    memset(&conn, 0, sizeof(conn));
    expect_errno("render GETCONNECTOR",
                 ioctl(fd, DRM_IOCTL_MODE_GETCONNECTOR, &conn), EACCES);
    memset(&dumb, 0, sizeof(dumb));
    dumb.width = 16;
    dumb.height = 16;
    dumb.bpp = 32;
    /* Linux allows dumb create/map/destroy on a render node (they are GEM
     * allocations with a CPU mapping); GBM's kms_swrast backend relies on it.
     * Every master/auth/plane/modeset request above is still EACCES. */
    if (!expect_ok("render CREATE_DUMB",
                   ioctl(fd, DRM_IOCTL_MODE_CREATE_DUMB, &dumb))) {
        return;
    }
    struct drm_mode_destroy_dumb destroy;
    memset(&destroy, 0, sizeof(destroy));
    destroy.handle = dumb.handle;
    expect_ok("render DESTROY_DUMB",
              ioctl(fd, DRM_IOCTL_MODE_DESTROY_DUMB, &destroy));
    memset(&crtc, 0, sizeof(crtc));
    expect_errno("render SETCRTC", ioctl(fd, DRM_IOCTL_MODE_SETCRTC, &crtc),
                 EACCES);
    memset(&dirty, 0, sizeof(dirty));
    expect_errno("render DIRTYFB", ioctl(fd, DRM_IOCTL_MODE_DIRTYFB, &dirty),
                 EACCES);
    (void)magic;
    printf("DRM-MASTER-RENDER-OK master/auth/planes/props/KMS=EACCES\n");
}

static void cap_and_capability_tests(int fd) {
    get_cap(fd, DRM_CAP_DUMB_BUFFER, 1, "CAP_DUMB_BUFFER");
    get_cap(fd, DRM_CAP_VBLANK_HIGH_CRTC, 0, "CAP_VBLANK_HIGH_CRTC");
    get_cap(fd, DRM_CAP_DUMB_PREFERRED_DEPTH, 24, "CAP_DUMB_PREFERRED_DEPTH");
    get_cap(fd, DRM_CAP_DUMB_PREFER_SHADOW, 1, "CAP_DUMB_PREFER_SHADOW");
    get_cap(fd, DRM_CAP_PRIME, 3, "CAP_PRIME");
    get_cap(fd, DRM_CAP_TIMESTAMP_MONOTONIC, 0, "CAP_TIMESTAMP_MONOTONIC");
    get_cap(fd, DRM_CAP_ASYNC_PAGE_FLIP, 0, "CAP_ASYNC_PAGE_FLIP");
    get_cap(fd, DRM_CAP_CURSOR_WIDTH, 0, "CAP_CURSOR_WIDTH");
    get_cap(fd, DRM_CAP_CURSOR_HEIGHT, 0, "CAP_CURSOR_HEIGHT");
    get_cap(fd, DRM_CAP_ADDFB2_MODIFIERS, 0, "CAP_ADDFB2_MODIFIERS");
    get_cap(fd, DRM_CAP_PAGE_FLIP_TARGET, 0, "CAP_PAGE_FLIP_TARGET");
    get_cap(fd, DRM_CAP_CRTC_IN_VBLANK_EVENT, 0, "CAP_CRTC_IN_VBLANK_EVENT");
    get_cap(fd, DRM_CAP_SYNCOBJ, 1, "CAP_SYNCOBJ");
    get_cap(fd, DRM_CAP_SYNCOBJ_TIMELINE, 0, "CAP_SYNCOBJ_TIMELINE");
    get_cap(fd, DRM_CAP_ATOMIC_ASYNC_PAGE_FLIP, 0,
            "CAP_ATOMIC_ASYNC_PAGE_FLIP");
    struct drm_get_cap c;
    memset(&c, 0, sizeof(c));
    c.capability = 0xdeadbeefu;
    expect_errno("GET_CAP unknown", ioctl(fd, DRM_IOCTL_GET_CAP, &c), EINVAL);

    struct drm_set_client_cap sc;
    memset(&sc, 0, sizeof(sc));
    sc.capability = DRM_CLIENT_CAP_UNIVERSAL_PLANES;
    sc.value = 1;
    expect_ok("SET_CLIENT_CAP UNIVERSAL_PLANES",
              ioctl(fd, DRM_IOCTL_SET_CLIENT_CAP, &sc));
    expect_ok("SET_CLIENT_CAP UNIVERSAL_PLANES repeat",
              ioctl(fd, DRM_IOCTL_SET_CLIENT_CAP, &sc));
    sc.value = 0;
    expect_errno("SET_CLIENT_CAP UNIVERSAL_PLANES value 0",
                 ioctl(fd, DRM_IOCTL_SET_CLIENT_CAP, &sc), EINVAL);

    struct {
        uint64_t cap;
        long want;
        const char *name;
    } rejected[] = {
        {DRM_CLIENT_CAP_ATOMIC, EOPNOTSUPP, "ATOMIC"},
        {DRM_CLIENT_CAP_STEREO_3D, EOPNOTSUPP, "STEREO_3D"},
        {DRM_CLIENT_CAP_ASPECT_RATIO, EOPNOTSUPP, "ASPECT_RATIO"},
        {DRM_CLIENT_CAP_WRITEBACK_CONNECTORS, EOPNOTSUPP, "WRITEBACK"},
        {DRM_CLIENT_CAP_CURSOR_PLANE_HOTSPOT, EOPNOTSUPP, "CURSOR_HOTSPOT"},
    };
    for (unsigned i = 0; i < sizeof(rejected) / sizeof(rejected[0]); i++) {
        memset(&sc, 0, sizeof(sc));
        sc.capability = rejected[i].cap;
        sc.value = 1;
        expect_errno(rejected[i].name,
                     ioctl(fd, DRM_IOCTL_SET_CLIENT_CAP, &sc),
                     (int)rejected[i].want);
    }
    memset(&sc, 0, sizeof(sc));
    sc.capability = 0xdeadbeefu;
    sc.value = 1;
    expect_errno("SET_CLIENT_CAP unknown",
                 ioctl(fd, DRM_IOCTL_SET_CLIENT_CAP, &sc), EINVAL);
    expect_errno("SET_CLIENT_CAP null",
                 ioctl(fd, DRM_IOCTL_SET_CLIENT_CAP, NULL), EFAULT);
    printf("DRM-MASTER-CAPS-OK honest zero/one values; atomic=EOPNOTSUPP\n");
}

static void unique_tests(int fd) {
    struct drm_unique u;
    char buf[64];
    memset(&u, 0, sizeof(u));
    if (ioctl(fd, DRM_IOCTL_GET_UNIQUE, &u) != 0 || u.unique_len < 8) {
        fail("GET_UNIQUE length query", -errno, 0);
        return;
    }
    uint64_t need = u.unique_len;
    printf("DRM-MASTER-UNIQUE len=%llu\n", (unsigned long long)need);
    memset(buf, 0xaa, sizeof(buf));
    u.unique_len = 4;
    u.unique = (uint64_t)(uintptr_t)buf;
    if (ioctl(fd, DRM_IOCTL_GET_UNIQUE, &u) != 0 || u.unique_len != need) {
        fail("GET_UNIQUE short buffer length", -errno, 0);
        return;
    }
    if ((unsigned char)buf[0] != 0xaa) {
        fail("GET_UNIQUE wrote a short buffer", 0, 0);
    }
    memset(buf, 0, sizeof(buf));
    u.unique_len = sizeof(buf);
    u.unique = (uint64_t)(uintptr_t)buf;
    if (ioctl(fd, DRM_IOCTL_GET_UNIQUE, &u) != 0 ||
        strncmp(buf, "pci:0000:", 9) != 0 || buf[need - 1] != 0) {
        fail("GET_UNIQUE copy", -errno, 0);
        return;
    }
    printf("DRM-MASTER-UNIQUE-OK %s\n", buf);
    u.unique_len = sizeof(buf);
    u.unique = 0;
    expect_errno("GET_UNIQUE null full buffer",
                 ioctl(fd, DRM_IOCTL_GET_UNIQUE, &u), EFAULT);
}

static void magic_and_auth_tests(int fd_a, int fd_b, int fd_c,
                                 uint32_t *magic_a, uint32_t *magic_b,
                                 uint32_t *magic_c) {
    if (get_magic(fd_a, magic_a) != 0 || *magic_a == 0) {
        fail("GET_MAGIC a", -errno, 0);
        return;
    }
    uint32_t again = 0;
    if (get_magic(fd_a, &again) != 0 || again != *magic_a) {
        fail("GET_MAGIC a stable", -errno, 0);
        return;
    }
    if (get_magic(fd_b, magic_b) != 0 || *magic_b == 0 ||
        *magic_b == *magic_a) {
        fail("GET_MAGIC b distinct", -errno, 0);
        return;
    }
    int dup_c = dup(fd_c);
    if (dup_c < 0 || get_magic(dup_c, magic_c) != 0 || *magic_c == 0 ||
        *magic_c == *magic_a || *magic_c == *magic_b) {
        fail("GET_MAGIC dup distinct", -errno, 0);
        return;
    }
    expect_errno("GET_MAGIC null", ioctl(fd_a, DRM_IOCTL_GET_MAGIC, NULL),
                 EFAULT);
    printf("DRM-MASTER-MAGIC-OK a=%08x b=%08x c=%08x\n", *magic_a, *magic_b,
           *magic_c);

    struct drm_auth a;
    memset(&a, 0, sizeof(a));
    a.magic = *magic_b;
    expect_errno("AUTH_MAGIC before master",
                 ioctl(fd_a, DRM_IOCTL_AUTH_MAGIC, &a), EACCES);
    a.magic = 0;
    expect_errno("AUTH_MAGIC zero magic",
                 ioctl(fd_a, DRM_IOCTL_AUTH_MAGIC, &a), EINVAL);
    expect_errno("AUTH_MAGIC null",
                 ioctl(fd_a, DRM_IOCTL_AUTH_MAGIC, NULL), EFAULT);

    expect_ok("SET_MASTER a", ioctl(fd_a, DRM_IOCTL_SET_MASTER, 0));
    expect_ok("SET_MASTER a repeat", ioctl(fd_a, DRM_IOCTL_SET_MASTER, 0));
    expect_ok("SET_MASTER a garbage arg accepted",
              ioctl(fd_a, DRM_IOCTL_SET_MASTER, (void *)0xdeadbeef));
    expect_errno("SET_MASTER b conflict", ioctl(fd_b, DRM_IOCTL_SET_MASTER, 0),
                 EACCES);

    a.magic = 0;
    expect_errno("AUTH_MAGIC zero magic as master",
                 ioctl(fd_a, DRM_IOCTL_AUTH_MAGIC, &a), EINVAL);
    a.magic = 0xdeadbeefu;
    expect_errno("AUTH_MAGIC unknown",
                 ioctl(fd_a, DRM_IOCTL_AUTH_MAGIC, &a), EINVAL);
    a.magic = *magic_b;
    expect_ok("AUTH_MAGIC b", ioctl(fd_a, DRM_IOCTL_AUTH_MAGIC, &a));
    expect_ok("AUTH_MAGIC b repeat", ioctl(fd_a, DRM_IOCTL_AUTH_MAGIC, &a));
    a.magic = *magic_a;
    expect_ok("AUTH_MAGIC self", ioctl(fd_a, DRM_IOCTL_AUTH_MAGIC, &a));
    a.magic = *magic_a;
    expect_errno("AUTH_MAGIC b non-master",
                 ioctl(fd_b, DRM_IOCTL_AUTH_MAGIC, &a), EACCES);

    expect_errno("DROP_MASTER non-master",
                 ioctl(fd_b, DRM_IOCTL_DROP_MASTER, 0), EINVAL);
    expect_ok("DROP_MASTER a", ioctl(fd_a, DRM_IOCTL_DROP_MASTER, 0));
    // A duplicate of fd_c shares fd_c's client, so dropping through either
    // descriptor releases the one master state.
    expect_ok("SET_MASTER c", ioctl(fd_c, DRM_IOCTL_SET_MASTER, 0));
    expect_ok("DROP_MASTER through dup",
              ioctl(dup_c, DRM_IOCTL_DROP_MASTER, 0));
    expect_errno("DROP_MASTER twice", ioctl(dup_c, DRM_IOCTL_DROP_MASTER, 0),
                 EINVAL);
    expect_ok("SET_MASTER b after drop", ioctl(fd_b, DRM_IOCTL_SET_MASTER, 0));
    close(dup_c);
    printf("DRM-MASTER-AUTH-OK exclusive, auth success, drop releases\n");
}

static void kms_gate_tests(int fd_a, int fd_b, int fd_c, int fd_r) {
    struct drm_mode_get_connector conn;
    struct drm_mode_modeinfo mode;
    struct drm_mode_create_dumb dumb;
    struct drm_mode_fb_dirty_cmd dirty;
    struct drm_mode_crtc crtc;
    struct drm_mode_crtc_page_flip flip;
    struct drm_mode_destroy_dumb destroy;

    memset(&conn, 0, sizeof(conn));
    memset(&mode, 0, sizeof(mode));
    conn.modes_ptr = (uint64_t)(uintptr_t)&mode;
    conn.count_modes = 1;
    if (ioctl(fd_b, DRM_IOCTL_MODE_GETCONNECTOR, &conn) != 0 ||
        mode.hdisplay == 0 || mode.vdisplay == 0) {
        fail("connector mode for KMS gate", -errno, 0);
        return;
    }
    memset(&dumb, 0, sizeof(dumb));
    dumb.width = mode.hdisplay;
    dumb.height = mode.vdisplay;
    dumb.bpp = 32;
    if (ioctl(fd_b, DRM_IOCTL_MODE_CREATE_DUMB, &dumb) != 0) {
        fail("CREATE_DUMB for KMS gate", -errno, 0);
        return;
    }

    // fd_b owns master at this point (set by magic_and_auth_tests) and owns
    // the dumb buffer.  Its own commit passes the gate; other clients are
    // denied before argument validation.
    memset(&dirty, 0, sizeof(dirty));
    dirty.fb_id = dumb.handle;
    expect_ok("DIRTYFB master own buffer",
              ioctl(fd_b, DRM_IOCTL_MODE_DIRTYFB, &dirty));
    expect_errno("DIRTYFB non-master while master held",
                 ioctl(fd_a, DRM_IOCTL_MODE_DIRTYFB, &dirty), EACCES);
    memset(&flip, 0, sizeof(flip));
    flip.crtc_id = CRTC_ID;
    flip.fb_id = dumb.handle;
    expect_errno("PAGE_FLIP non-master while master held",
                 ioctl(fd_a, DRM_IOCTL_MODE_PAGE_FLIP, &flip), EACCES);
    memset(&crtc, 0, sizeof(crtc));
    crtc.crtc_id = CRTC_ID;
    crtc.fb_id = dumb.handle;
    crtc.mode = mode;
    crtc.mode_valid = 1;
    expect_errno("SETCRTC non-master while master held",
                 ioctl(fd_a, DRM_IOCTL_MODE_SETCRTC, &crtc), EACCES);

    expect_ok("DROP_MASTER b", ioctl(fd_b, DRM_IOCTL_DROP_MASTER, 0));
    expect_ok("DIRTYFB owner after drop (no master)",
              ioctl(fd_b, DRM_IOCTL_MODE_DIRTYFB, &dirty));
    expect_ok("DIRTYFB other fd after drop (same process)",
              ioctl(fd_a, DRM_IOCTL_MODE_DIRTYFB, &dirty));
    printf("DRM-MASTER-GATE-OK EACCES for non-master, allowed after drop\n");

    memset(&destroy, 0, sizeof(destroy));
    destroy.handle = dumb.handle;
    expect_ok("DESTROY_DUMB", ioctl(fd_b, DRM_IOCTL_MODE_DESTROY_DUMB, &destroy));
    (void)fd_c;
    (void)fd_r;
}

static void plane_property_tests(int fd) {
    uint32_t planes[2] = {0xaaaaaaaa, 0xbbbbbbbb};
    uint32_t formats[4] = {0xaaaaaaaa, 0xbbbbbbbb, 0xcccccccc, 0xdddddddd};
    struct drm_mode_get_plane_res pr;
    struct drm_mode_get_plane p;
    struct drm_mode_get_property prop;
    struct drm_mode_property_enum entries[2];
    uint64_t values[2] = {0x1111111111111111ull, 0x2222222222222222ull};
    struct drm_mode_obj_get_properties op;

    memset(&pr, 0, sizeof(pr));
    if (ioctl(fd, DRM_IOCTL_MODE_GETPLANERESOURCES, &pr) != 0 ||
        pr.count_planes != 1) {
        fail("GETPLANERESOURCES count", -errno, 0);
        return;
    }
    pr.plane_id_ptr = (uint64_t)(uintptr_t)planes;
    pr.count_planes = 2;
    if (ioctl(fd, DRM_IOCTL_MODE_GETPLANERESOURCES, &pr) != 0 ||
        pr.count_planes != 1 || planes[0] != PLANE_ID ||
        planes[1] != 0xbbbbbbbb) {
        fail("GETPLANERESOURCES ids", -errno, 0);
        return;
    }
    pr.plane_id_ptr = 0;
    pr.count_planes = 1;
    expect_errno("GETPLANERESOURCES null",
                 ioctl(fd, DRM_IOCTL_MODE_GETPLANERESOURCES, &pr), EFAULT);

    memset(&p, 0, sizeof(p));
    p.plane_id = 0;
    expect_errno("GETPLANE id 0", ioctl(fd, DRM_IOCTL_MODE_GETPLANE, &p),
                 ENOENT);
    p.plane_id = PLANE_ID + 1;
    expect_errno("GETPLANE bad id", ioctl(fd, DRM_IOCTL_MODE_GETPLANE, &p),
                 ENOENT);
    memset(&p, 0, sizeof(p));
    p.plane_id = PLANE_ID;
    if (ioctl(fd, DRM_IOCTL_MODE_GETPLANE, &p) != 0 ||
        p.count_format_types != 1 || p.possible_crtcs != 1 || p.gamma_size != 0) {
        fail("GETPLANE counts", -errno, 0);
        return;
    }
    if (p.crtc_id != 0 || p.fb_id != 0) {
        fail("GETPLANE idle crtc/fb", (long)p.crtc_id, 0);
        return;
    }
    memset(&p, 0, sizeof(p));
    p.plane_id = PLANE_ID;
    p.format_type_ptr = (uint64_t)(uintptr_t)formats;
    p.count_format_types = 4;
    if (ioctl(fd, DRM_IOCTL_MODE_GETPLANE, &p) != 0 ||
        p.count_format_types != 1 || formats[0] != DRM_FORMAT_XRGB8888 ||
        formats[1] != 0xbbbbbbbb) {
        fail("GETPLANE formats", -errno, 0);
        return;
    }
    memset(&p, 0, sizeof(p));
    p.plane_id = PLANE_ID;
    p.count_format_types = 1;
    expect_errno("GETPLANE null formats",
                 ioctl(fd, DRM_IOCTL_MODE_GETPLANE, &p), EFAULT);
    printf("DRM-MASTER-PLANE-OK id=0x%x formats=XRGB8888\n", PLANE_ID);

    memset(&prop, 0, sizeof(prop));
    prop.prop_id = 0xdeadbeefu;
    expect_errno("GETPROPERTY bad id",
                 ioctl(fd, DRM_IOCTL_MODE_GETPROPERTY, &prop), ENOENT);
    memset(&prop, 0, sizeof(prop));
    prop.prop_id = PROP_PLANE_TYPE_ID;
    if (ioctl(fd, DRM_IOCTL_MODE_GETPROPERTY, &prop) != 0 ||
        prop.count_values != 1 || prop.count_enum_blobs != 1 ||
        strcmp(prop.name, "type") != 0 ||
        prop.flags != (DRM_MODE_PROP_ENUM | DRM_MODE_PROP_IMMUTABLE)) {
        fail("GETPROPERTY metadata", -errno, 0);
        return;
    }
    memset(&prop, 0, sizeof(prop));
    memset(entries, 0, sizeof(entries));
    prop.prop_id = PROP_PLANE_TYPE_ID;
    prop.values_ptr = (uint64_t)(uintptr_t)values;
    prop.count_values = 2;
    prop.enum_blob_ptr = (uint64_t)(uintptr_t)entries;
    prop.count_enum_blobs = 2;
    if (ioctl(fd, DRM_IOCTL_MODE_GETPROPERTY, &prop) != 0 ||
        prop.count_values != 1 || prop.count_enum_blobs != 1 ||
        values[0] != DRM_PLANE_TYPE_PRIMARY ||
        values[1] != 0x2222222222222222ull ||
        entries[0].value != DRM_PLANE_TYPE_PRIMARY ||
        strcmp(entries[0].name, "Primary") != 0 || entries[1].value != 0) {
        fail("GETPROPERTY values", -errno, 0);
        return;
    }
    memset(&prop, 0, sizeof(prop));
    prop.prop_id = PROP_PLANE_TYPE_ID;
    prop.count_values = 1;
    expect_errno("GETPROPERTY null values",
                 ioctl(fd, DRM_IOCTL_MODE_GETPROPERTY, &prop), EFAULT);
    prop.values_ptr = 0;
    prop.count_values = 0;
    prop.count_enum_blobs = 1;
    expect_errno("GETPROPERTY null enums",
                 ioctl(fd, DRM_IOCTL_MODE_GETPROPERTY, &prop), EFAULT);
    printf("DRM-MASTER-PROPERTY-OK type=Primary immutable enum\n");

    uint32_t prop_ids[2] = {0xaaaaaaaa, 0xbbbbbbbb};
    uint64_t prop_values[2] = {0x1111111111111111ull, 0x2222222222222222ull};
    memset(&op, 0, sizeof(op));
    op.obj_id = PLANE_ID;
    op.obj_type = DRM_MODE_OBJECT_PLANE;
    op.props_ptr = (uint64_t)(uintptr_t)prop_ids;
    op.prop_values_ptr = (uint64_t)(uintptr_t)prop_values;
    op.count_props = 2;
    if (ioctl(fd, DRM_IOCTL_MODE_OBJ_GETPROPERTIES, &op) != 0 ||
        op.count_props != 1 || prop_ids[0] != PROP_PLANE_TYPE_ID ||
        prop_ids[1] != 0xbbbbbbbb ||
        prop_values[0] != DRM_PLANE_TYPE_PRIMARY ||
        prop_values[1] != 0x2222222222222222ull) {
        fail("OBJ_GETPROPERTIES plane", -errno, 0);
        return;
    }
    memset(&op, 0, sizeof(op));
    op.obj_id = PLANE_ID;
    op.count_props = 1;
    expect_errno("OBJ_GETPROPERTIES null",
                 ioctl(fd, DRM_IOCTL_MODE_OBJ_GETPROPERTIES, &op), EFAULT);
    memset(&op, 0, sizeof(op));
    op.obj_id = PLANE_ID + 1;
    op.obj_type = DRM_MODE_OBJECT_PLANE;
    expect_errno("OBJ_GETPROPERTIES bad object",
                 ioctl(fd, DRM_IOCTL_MODE_OBJ_GETPROPERTIES, &op), ENOENT);
    memset(&op, 0, sizeof(op));
    op.obj_id = PLANE_ID;
    op.obj_type = 0xc0c0c0c0u;
    expect_errno("OBJ_GETPROPERTIES bad type",
                 ioctl(fd, DRM_IOCTL_MODE_OBJ_GETPROPERTIES, &op), ENOENT);

    struct drm_mode_get_blob blob;
    memset(&blob, 0, sizeof(blob));
    blob.blob_id = 0;
    expect_errno("GETPROPBLOB zero",
                 ioctl(fd, DRM_IOCTL_MODE_GETPROPBLOB, &blob), ENOENT);
    blob.blob_id = 0xdeadbeefu;
    expect_errno("GETPROPBLOB unknown",
                 ioctl(fd, DRM_IOCTL_MODE_GETPROPBLOB, &blob), ENOENT);
    expect_errno("GETPROPBLOB null",
                 ioctl(fd, DRM_IOCTL_MODE_GETPROPBLOB, NULL), EFAULT);
    printf("DRM-MASTER-OBJPROPS-OK plane type property; no blobs\n");
}

static int child_try_master(int expect_success) {
    pid_t pid = fork();
    if (pid < 0) {
        fail("fork", -errno, 0);
        return -1;
    }
    if (pid == 0) {
        int fd = open("/dev/dri/card0", O_RDWR | O_CLOEXEC);
        if (fd < 0) {
            printf("DRM-MASTER-CHILD open failed\n");
            _exit(2);
        }
        errno = 0;
        int rc = ioctl(fd, DRM_IOCTL_SET_MASTER, 0);
        if (expect_success) {
            if (rc != 0) {
                printf("DRM-MASTER-CHILD set failed errno=%d\n", errno);
                _exit(3);
            }
            printf("DRM-MASTER-CHILD-OK acquired\n");
        } else {
            if (rc != -1 || errno != EACCES) {
                printf("DRM-MASTER-CHILD expected EACCES got rc=%d errno=%d\n",
                       rc, errno);
                _exit(4);
            }
            printf("DRM-MASTER-CHILD-OK conflict EACCES\n");
        }
        fflush(stdout);
        _exit(0);
    }
    int status = 0;
    pid_t waited;
    do {
        waited = waitpid(pid, &status, 0);
    } while (waited < 0 && errno == EINTR);
    if (waited != pid)
        return -1;
    if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        fprintf(stderr, "DRM-MASTER-FAIL child status %d\n", status);
        failures++;
        return -1;
    }
    return 0;
}

static void close_and_death_tests(int fd_c) {
    // Closing the master description releases the slot without waiting for
    // process death.
    expect_ok("SET_MASTER c before close", ioctl(fd_c, DRM_IOCTL_SET_MASTER, 0));
    close(fd_c);
    int fd_d = open("/dev/dri/card0", O_RDWR | O_CLOEXEC);
    if (fd_d < 0) {
        fail("reopen card0", -errno, 0);
        return;
    }
    expect_ok("SET_MASTER after close", ioctl(fd_d, DRM_IOCTL_SET_MASTER, 0));
    expect_ok("DROP_MASTER after close", ioctl(fd_d, DRM_IOCTL_DROP_MASTER, 0));

    // A second process cannot replace a live master...
    expect_ok("parent SET_MASTER for conflict",
              ioctl(fd_d, DRM_IOCTL_SET_MASTER, 0));
    if (child_try_master(0) == 0)
        printf("DRM-MASTER-CHILD-CONFLICT-OK\n");
    expect_ok("parent DROP_MASTER after conflict",
              ioctl(fd_d, DRM_IOCTL_DROP_MASTER, 0));

    // ...and a child that dies while master must not leak the slot.
    if (child_try_master(1) == 0)
        printf("DRM-MASTER-CHILD-DEATH-OK\n");
    expect_ok("SET_MASTER after child death",
              ioctl(fd_d, DRM_IOCTL_SET_MASTER, 0));
    expect_ok("final DROP_MASTER", ioctl(fd_d, DRM_IOCTL_DROP_MASTER, 0));
    close(fd_d);
    printf("DRM-MASTER-LIFETIME-OK close and process death release master\n");
}

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    uint32_t magic_a = 0, magic_b = 0, magic_c = 0;
    int fd_a = open("/dev/dri/card0", O_RDWR | O_CLOEXEC);
    int fd_b = open("/dev/dri/card0", O_RDWR | O_CLOEXEC);
    int fd_c = open("/dev/dri/card0", O_RDWR | O_CLOEXEC);
    int fd_r = open("/dev/dri/renderD128", O_RDWR | O_CLOEXEC);
    if (fd_a < 0 || fd_b < 0 || fd_c < 0 || fd_r < 0) {
        fprintf(stderr, "DRM-MASTER-FAIL open nodes: %s\n", strerror(errno));
        return 1;
    }
    printf("DRM-MASTER-NODES-OK card0 x3 renderD128\n");

    render_node_tests(fd_r);
    cap_and_capability_tests(fd_a);
    unique_tests(fd_a);
    magic_and_auth_tests(fd_a, fd_b, fd_c, &magic_a, &magic_b, &magic_c);
    kms_gate_tests(fd_a, fd_b, fd_c, fd_r);
    plane_property_tests(fd_a);
    close(fd_b);
    close_and_death_tests(fd_c);
    close(fd_a);
    close(fd_r);

    if (failures) {
        printf("DRM-MASTER-RESULT failures=%d\n", failures);
        return 1;
    }
    printf("DRM-MASTER-OK master/auth/caps/planes/properties/lifetime\n");
    fflush(stdout);
    return 0;
}
