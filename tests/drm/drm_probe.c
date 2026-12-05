/*
 * FerrumOS DRM/KMS M1 raw-ioctl probe (static glibc Linux binary).
 *
 * It uses no libdrm: every struct and ioctl number below is the Linux UAPI
 * encoding, so the test proves the kernel ABI rather than a helper library.
 *
 * Modes:
 *   (default)  require /dev/dri/card0, query KMS objects, create/map/paint a
 *              dumb buffer, dirty it/flip it, leave the pattern on screen for
 *              five seconds, destroy the buffer and exit 0.
 *   --absent   require /dev/dri/card0 to be absent (no virtio-gpu); print
 *              DRM-ABSENT-OK and exit 0.  The VBE console must still work.
 */

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <unistd.h>

#define DRM_IOCTL_BASE 'd'
#define DRM_IOWR(nr, type) _IOWR(DRM_IOCTL_BASE, nr, type)

struct drm_version {
    int version_major;
    int version_minor;
    int version_patchlevel;
    size_t name_len;
    char *name;
    size_t date_len;
    char *date;
    size_t desc_len;
    char *desc;
};

struct drm_get_cap {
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

struct drm_mode_get_encoder {
    uint32_t encoder_id;
    uint32_t encoder_type;
    uint32_t crtc_id;
    uint32_t possible_crtcs;
    uint32_t possible_clones;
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

struct drm_mode_create_dumb {
    uint32_t height;
    uint32_t width;
    uint32_t bpp;
    uint32_t flags;
    uint32_t handle;
    uint32_t pitch;
    uint64_t size;
};

struct drm_mode_map_dumb {
    uint32_t handle;
    uint32_t pad;
    uint64_t offset;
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

#define DRM_IOCTL_VERSION DRM_IOWR(0x00, struct drm_version)
#define DRM_IOCTL_GET_CAP DRM_IOWR(0x0c, struct drm_get_cap)
#define DRM_IOCTL_MODE_GETRESOURCES DRM_IOWR(0xA0, struct drm_mode_card_res)
#define DRM_IOCTL_MODE_GETCRTC DRM_IOWR(0xA1, struct drm_mode_crtc)
#define DRM_IOCTL_MODE_SETCRTC DRM_IOWR(0xA2, struct drm_mode_crtc)
#define DRM_IOCTL_MODE_GETENCODER DRM_IOWR(0xA6, struct drm_mode_get_encoder)
#define DRM_IOCTL_MODE_GETCONNECTOR DRM_IOWR(0xA7, struct drm_mode_get_connector)
#define DRM_IOCTL_MODE_PAGE_FLIP DRM_IOWR(0xB0, struct drm_mode_crtc_page_flip)
#define DRM_IOCTL_MODE_DIRTYFB DRM_IOWR(0xB1, struct drm_mode_fb_dirty_cmd)
#define DRM_IOCTL_MODE_CREATE_DUMB DRM_IOWR(0xB2, struct drm_mode_create_dumb)
#define DRM_IOCTL_MODE_MAP_DUMB DRM_IOWR(0xB3, struct drm_mode_map_dumb)
#define DRM_IOCTL_MODE_DESTROY_DUMB DRM_IOWR(0xB4, struct drm_mode_destroy_dumb)

#define DRM_CAP_DUMB_BUFFER 0x1
#define DRM_MODE_DRIVER_NAME_MAX 64

static int failures;

static void fail(const char *what, int got, int want) {
    fprintf(stderr, "DRM-FAIL %s: got %d (%s), want %d (%s)\n",
            what, got, got < 0 ? strerror(-got) : "ok", want,
            want < 0 ? strerror(-want) : "ok");
    failures++;
}

static int expect_errno(const char *what, int rc, int want) {
    if (rc != -1 || errno != want) {
        fail(what, rc == -1 ? -errno : 0, -want);
        return 0;
    }
    return 1;
}

static uint32_t paint_color(int x, int y, uint32_t w, uint32_t h) {
    int cx = (int)(w / 2);
    int cy = (int)(h / 2);
    if (x >= cx - 32 && x < cx + 32 && y >= cy - 32 && y < cy + 32)
        return 0x00ff00ffu; /* magenta centre marker */
    if (x < cx && y < cy)
        return 0x00ff0000u; /* red */
    if (x >= cx && y < cy)
        return 0x0000ff00u; /* green */
    if (x < cx)
        return 0x000000ffu; /* blue */
    return 0x00ffffffu;     /* white */
}

static int read_text(const char *path, char *buf, size_t cap) {
    int fd = open(path, O_RDONLY);
    if (fd < 0)
        return -1;
    ssize_t n = read(fd, buf, cap - 1);
    close(fd);
    if (n < 0)
        return -1;
    buf[n] = 0;
    return (int)n;
}

/* The DRM node's sysfs device topology is what libdrm/Xwayland walk to bind
   the render node to its PCI function.  Every path here is derived from the
   live PCI configuration, not a synthetic class alias. */
static int check_sysfs_drm(uint32_t w, uint32_t h) {
    struct stat st;
    char buf[512], path[256];
    if (stat("/sys/class/drm/card0/device", &st) != 0 || !S_ISDIR(st.st_mode)) {
        fprintf(stderr, "DRM-FAIL sysfs card0/device not a dir errno=%d\n", errno);
        return 1;
    }
    if (read_text("/sys/class/drm/card0/device/uevent", buf, sizeof(buf)) <= 0 ||
        strstr(buf, "PCI_ID=1AF4:") == NULL ||
        strstr(buf, "PCI_SLOT_NAME=") == NULL) {
        fprintf(stderr, "DRM-FAIL sysfs device uevent '%s'\n", buf);
        return 1;
    }
    ssize_t n = readlink("/sys/dev/char/226:0/device/subsystem", buf, sizeof(buf) - 1);
    if (n <= 0) {
        fprintf(stderr, "DRM-FAIL sysfs subsystem readlink errno=%d\n", errno);
        return 1;
    }
    buf[n] = 0;
    if (strcmp(buf, "/sys/bus/pci") != 0) {
        fprintf(stderr, "DRM-FAIL sysfs subsystem '%s'\n", buf);
        return 1;
    }
    if (stat("/sys/dev/char/226:0/device/drm/card0", &st) != 0 ||
        !S_ISDIR(st.st_mode)) {
        fprintf(stderr, "DRM-FAIL sysfs device/drm/card0 errno=%d\n", errno);
        return 1;
    }
    if (read_text("/sys/dev/char/226:0/device/drm/card0/dev", buf, sizeof(buf)) <= 0 ||
        strcmp(buf, "226:0\n") != 0) {
        fprintf(stderr, "DRM-FAIL sysfs card dev '%s'\n", buf);
        return 1;
    }
    if (read_text("/sys/dev/char/226:128/device/drm/renderD128/dev", buf,
                  sizeof(buf)) <= 0 ||
        strcmp(buf, "226:128\n") != 0) {
        fprintf(stderr, "DRM-FAIL sysfs render dev '%s'\n", buf);
        return 1;
    }
    snprintf(path, sizeof(path), "/sys/class/drm/card0/card0-Virtual-1/modes");
    snprintf(buf, sizeof(buf), "%ux%u\n", w, h);
    {
        char got[128];
        if (read_text(path, got, sizeof(got)) <= 0 || strcmp(got, buf) != 0) {
            fprintf(stderr, "DRM-FAIL sysfs modes '%s' want '%s'\n", got, buf);
            return 1;
        }
    }
    if (read_text("/sys/class/drm/card0/card0-Virtual-1/enabled", buf,
                  sizeof(buf)) <= 0 ||
        strcmp(buf, "enabled\n") != 0) {
        fprintf(stderr, "DRM-FAIL sysfs connector enabled '%s'\n", buf);
        return 1;
    }
    if (stat("/sys/class/drm/renderD128", &st) != 0 || !S_ISDIR(st.st_mode)) {
        fprintf(stderr, "DRM-FAIL sysfs renderD128 class entry errno=%d\n", errno);
        return 1;
    }
    return 0;
}

int main(int argc, char **argv) {
    int absent = argc > 1 && strcmp(argv[1], "--absent") == 0;
    int fd = open("/dev/dri/card0", O_RDWR | O_CLOEXEC);
    if (fd < 0) {
        if (absent && errno == ENOENT) {
            printf("DRM-ABSENT-OK /dev/dri/card0 missing without virtio-gpu\n");
            fflush(stdout);
            return 0;
        }
        fprintf(stderr, "DRM-FAIL open /dev/dri/card0: %s\n", strerror(errno));
        return 1;
    }
    if (absent) {
        fprintf(stderr, "DRM-FAIL /dev/dri/card0 exists without virtio-gpu\n");
        close(fd);
        return 1;
    }

    struct drm_version ver;
    struct stat st;
    memset(&st, 0, sizeof(st));
    if (stat("/dev/dri/card0", &st) != 0 || !S_ISCHR(st.st_mode) ||
        major(st.st_rdev) != 226 || minor(st.st_rdev) != 0) {
        fprintf(stderr, "DRM-FAIL card0 stat mode=%o rdev=%llu\n",
                st.st_mode, (unsigned long long)st.st_rdev);
        return 1;
    }
    printf("DRM-NODE char 226:0 mode=%o\n", st.st_mode & 07777);

    memset(&ver, 0, sizeof(ver));
    char name[DRM_MODE_DRIVER_NAME_MAX] = {0};
    char date[32] = {0};
    char desc[64] = {0};
    ver.name = name;
    ver.name_len = sizeof(name);
    ver.date = date;
    ver.date_len = sizeof(date);
    ver.desc = desc;
    ver.desc_len = sizeof(desc);
    if (ioctl(fd, DRM_IOCTL_VERSION, &ver) != 0) {
        fail("DRM_IOCTL_VERSION", -errno, 0);
        return 1;
    }
    printf("DRM-VERSION %d.%d.%d name=%s date=%s\n",
           ver.version_major, ver.version_minor, ver.version_patchlevel,
           name, date);
    if (strcmp(name, "virtio_gpu") != 0)
        fail("driver name", 0, 0);

    struct drm_get_cap cap;
    memset(&cap, 0, sizeof(cap));
    cap.capability = DRM_CAP_DUMB_BUFFER;
    if (ioctl(fd, DRM_IOCTL_GET_CAP, &cap) != 0 || cap.value != 1) {
        fail("DRM_CAP_DUMB_BUFFER", -errno, 0);
        return 1;
    }
    cap.capability = 0xdeadbeefu;
    cap.value = 0;
    expect_errno("GET_CAP unknown", ioctl(fd, DRM_IOCTL_GET_CAP, &cap), EINVAL);

    struct drm_mode_card_res res;
    memset(&res, 0, sizeof(res));
    if (ioctl(fd, DRM_IOCTL_MODE_GETRESOURCES, &res) != 0) {
        fail("MODE_GETRESOURCES counts", -errno, 0);
        return 1;
    }
    printf("DRM-RESOURCES fbs=%u crtcs=%u connectors=%u encoders=%u max=%ux%u\n",
           res.count_fbs, res.count_crtcs, res.count_connectors,
           res.count_encoders, res.max_width, res.max_height);
    if (res.count_crtcs != 1 || res.count_connectors != 1 ||
        res.count_encoders != 1) {
        fprintf(stderr, "DRM-FAIL KMS object counts\n");
        failures++;
    }

    uint32_t crtcs[8] = {0}, conns[8] = {0}, encs[8] = {0}, fbs[8] = {0};
    res.fb_id_ptr = (uintptr_t)fbs;
    res.count_fbs = 8;
    res.crtc_id_ptr = (uintptr_t)crtcs;
    res.count_crtcs = 8;
    res.connector_id_ptr = (uintptr_t)conns;
    res.count_connectors = 8;
    res.encoder_id_ptr = (uintptr_t)encs;
    res.count_encoders = 8;
    if (ioctl(fd, DRM_IOCTL_MODE_GETRESOURCES, &res) != 0) {
        fail("MODE_GETRESOURCES ids", -errno, 0);
        return 1;
    }
    if (res.count_crtcs != 1 || crtcs[0] != 0x10 ||
        res.count_connectors != 1 || conns[0] != 0x30 ||
        res.count_encoders != 1 || encs[0] != 0x20) {
        fprintf(stderr, "DRM-FAIL KMS object ids %x %x %x\n",
                crtcs[0], conns[0], encs[0]);
        failures++;
    }

    struct drm_mode_get_connector conn;
    memset(&conn, 0, sizeof(conn));
    conn.connector_id = 0x30;
    if (ioctl(fd, DRM_IOCTL_MODE_GETCONNECTOR, &conn) != 0) {
        fail("MODE_GETCONNECTOR counts", -errno, 0);
        return 1;
    }
    if (conn.count_modes < 1 || conn.count_encoders < 1 ||
        conn.connection != 1 || conn.connector_type != 15) {
        fprintf(stderr, "DRM-FAIL connector metadata modes=%u enc=%u conn=%u type=%u\n",
                conn.count_modes, conn.count_encoders, conn.connection,
                conn.connector_type);
        failures++;
    }
    struct drm_mode_modeinfo mode;
    uint32_t conn_enc = 0;
    memset(&mode, 0, sizeof(mode));
    conn.modes_ptr = (uintptr_t)&mode;
    conn.count_modes = 1;
    conn.encoders_ptr = (uintptr_t)&conn_enc;
    conn.count_encoders = 1;
    if (ioctl(fd, DRM_IOCTL_MODE_GETCONNECTOR, &conn) != 0) {
        fail("MODE_GETCONNECTOR mode", -errno, 0);
        return 1;
    }
    if (mode.hdisplay == 0 || mode.vdisplay == 0 || conn_enc != 0x20) {
        fprintf(stderr, "DRM-FAIL connector mode %ux%u enc=%x\n",
                mode.hdisplay, mode.vdisplay, conn_enc);
        return 1;
    }
    printf("DRM-MODE %ux%u\n", mode.hdisplay, mode.vdisplay);
    if (check_sysfs_drm(mode.hdisplay, mode.vdisplay) == 0)
        printf("DRM-SYSFS-OK card0=226:0 renderD128=226:128 modes=%ux%u\n",
               mode.hdisplay, mode.vdisplay);
    else
        failures++;
    fflush(stdout);

    struct drm_mode_get_encoder enc;
    memset(&enc, 0, sizeof(enc));
    enc.encoder_id = 0x20;
    if (ioctl(fd, DRM_IOCTL_MODE_GETENCODER, &enc) != 0 ||
        enc.crtc_id != 0x10 || enc.encoder_type != 5) {
        fail("MODE_GETENCODER", -errno, 0);
        failures++;
    }

    struct drm_mode_crtc crtc;
    memset(&crtc, 0, sizeof(crtc));
    crtc.crtc_id = 0x10;
    if (ioctl(fd, DRM_IOCTL_MODE_GETCRTC, &crtc) != 0) {
        fail("MODE_GETCRTC", -errno, 0);
        return 1;
    }
    if (!crtc.mode_valid || crtc.mode.hdisplay != mode.hdisplay ||
        crtc.mode.vdisplay != mode.vdisplay) {
        fprintf(stderr, "DRM-FAIL GETCRTC mode valid=%u %ux%u\n",
                crtc.mode_valid, crtc.mode.hdisplay, crtc.mode.vdisplay);
        failures++;
    }
    memset(&crtc, 0, sizeof(crtc));
    crtc.crtc_id = 0x99;
    expect_errno("GETCRTC bad id", ioctl(fd, DRM_IOCTL_MODE_GETCRTC, &crtc),
                 ENOENT);
    memset(&conn, 0, sizeof(conn));
    conn.connector_id = 0x99;
    expect_errno("GETCONNECTOR bad id",
                 ioctl(fd, DRM_IOCTL_MODE_GETCONNECTOR, &conn), ENOENT);

    struct drm_mode_create_dumb dumb;
    memset(&dumb, 0, sizeof(dumb));
    dumb.width = mode.hdisplay;
    dumb.height = mode.vdisplay;
    dumb.bpp = 32;
    dumb.flags = 1;
    expect_errno("CREATE_DUMB bad flags",
                 ioctl(fd, DRM_IOCTL_MODE_CREATE_DUMB, &dumb), EINVAL);
    dumb.flags = 0;
    dumb.bpp = 24;
    expect_errno("CREATE_DUMB bad bpp",
                 ioctl(fd, DRM_IOCTL_MODE_CREATE_DUMB, &dumb), EINVAL);
    dumb.bpp = 32;
    dumb.width = 0;
    expect_errno("CREATE_DUMB zero width",
                 ioctl(fd, DRM_IOCTL_MODE_CREATE_DUMB, &dumb), EINVAL);
    dumb.width = 5000;
    expect_errno("CREATE_DUMB oversized",
                 ioctl(fd, DRM_IOCTL_MODE_CREATE_DUMB, &dumb), EINVAL);

    memset(&dumb, 0, sizeof(dumb));
    dumb.width = mode.hdisplay;
    dumb.height = mode.vdisplay;
    dumb.bpp = 32;
    if (ioctl(fd, DRM_IOCTL_MODE_CREATE_DUMB, &dumb) != 0) {
        fail("MODE_CREATE_DUMB", -errno, 0);
        return 1;
    }
    if (dumb.handle == 0 || dumb.pitch < dumb.width * 4 ||
        dumb.size < (uint64_t)dumb.pitch * dumb.height) {
        fprintf(stderr, "DRM-FAIL dumb geometry handle=%u pitch=%u size=%llu\n",
                dumb.handle, dumb.pitch, (unsigned long long)dumb.size);
        return 1;
    }
    printf("DRM-DUMB handle=%u pitch=%u size=%llu\n", dumb.handle, dumb.pitch,
           (unsigned long long)dumb.size);

    memset(&res, 0, sizeof(res));
    if (ioctl(fd, DRM_IOCTL_MODE_GETRESOURCES, &res) != 0 ||
        res.count_fbs != 1) {
        fprintf(stderr, "DRM-FAIL GETRESOURCES fbs=%u after create\n",
                res.count_fbs);
        failures++;
    }

    struct drm_mode_map_dumb map;
    memset(&map, 0, sizeof(map));
    map.handle = dumb.handle + 0x100;
    expect_errno("MAP_DUMB bad handle",
                 ioctl(fd, DRM_IOCTL_MODE_MAP_DUMB, &map), ENOENT);
    map.handle = dumb.handle;
    map.pad = 1;
    expect_errno("MAP_DUMB bad pad",
                 ioctl(fd, DRM_IOCTL_MODE_MAP_DUMB, &map), EINVAL);
    map.pad = 0;
    if (ioctl(fd, DRM_IOCTL_MODE_MAP_DUMB, &map) != 0 || map.offset == 0) {
        fail("MODE_MAP_DUMB", -errno, 0);
        return 1;
    }
    printf("DRM-MMAP-OFFSET 0x%llx\n", (unsigned long long)map.offset);

    void *bad = mmap(NULL, dumb.size, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd,
                     map.offset);
    if (bad != MAP_FAILED) {
        fprintf(stderr, "DRM-FAIL MAP_PRIVATE succeeded\n");
        failures++;
        munmap(bad, dumb.size);
    } else if (errno != EINVAL) {
        fail("mmap MAP_PRIVATE errno", -errno, -EINVAL);
    }

    uint32_t *pix = mmap(NULL, dumb.size, PROT_READ | PROT_WRITE, MAP_SHARED,
                         fd, map.offset);
    if (pix == MAP_FAILED) {
        fprintf(stderr, "DRM-FAIL mmap dumb: %s\n", strerror(errno));
        return 1;
    }
    printf("DRM-MMAP-OK %p\n", pix);
    for (uint32_t y = 0; y < dumb.height; y++) {
        uint32_t *row = (uint32_t *)((uint8_t *)pix + (size_t)y * dumb.pitch);
        for (uint32_t x = 0; x < dumb.width; x++)
            row[x] = paint_color(x, y, dumb.width, dumb.height);
    }

    memset(&crtc, 0, sizeof(crtc));
    crtc.crtc_id = 0x99;
    crtc.fb_id = dumb.handle;
    expect_errno("SETCRTC bad id",
                 ioctl(fd, DRM_IOCTL_MODE_SETCRTC, &crtc), ENOENT);
    memset(&crtc, 0, sizeof(crtc));
    crtc.crtc_id = 0x10;
    crtc.fb_id = dumb.handle;
    crtc.mode = mode;
    crtc.mode_valid = 1;
    if (ioctl(fd, DRM_IOCTL_MODE_SETCRTC, &crtc) != 0) {
        fail("SETCRTC", -errno, 0);
        return 1;
    }
    printf("DRM-SETCRTC-OK crtc=0x10 fb=%u mode=%ux%u\n", dumb.handle,
           crtc.mode.hdisplay, crtc.mode.vdisplay);

    struct drm_mode_fb_dirty_cmd dirty;
    memset(&dirty, 0, sizeof(dirty));
    dirty.fb_id = dumb.handle + 0x100;
    expect_errno("DIRTYFB bad handle",
                 ioctl(fd, DRM_IOCTL_MODE_DIRTYFB, &dirty), ENOENT);
    dirty.fb_id = dumb.handle;
    dirty.flags = 1;
    expect_errno("DIRTYFB bad flags",
                 ioctl(fd, DRM_IOCTL_MODE_DIRTYFB, &dirty), EINVAL);
    dirty.flags = 0;
    if (ioctl(fd, DRM_IOCTL_MODE_DIRTYFB, &dirty) != 0) {
        fail("DIRTYFB", -errno, 0);
        return 1;
    }
    memset(&crtc, 0, sizeof(crtc));
    crtc.crtc_id = 0x10;
    if (ioctl(fd, DRM_IOCTL_MODE_GETCRTC, &crtc) != 0 ||
        crtc.fb_id != dumb.handle || !crtc.mode_valid) {
        fprintf(stderr, "DRM-FAIL GETCRTC after commit fb=%u valid=%u\n",
                crtc.fb_id, crtc.mode_valid);
        failures++;
    }
    printf("DRM-FLIP-OK dirtyfb scanout 0 handle=%u\n", dumb.handle);
    fflush(stdout);

    /* Leave the committed pattern on scanout while the harness screenshots. */
    sleep(5);

    struct drm_mode_crtc_page_flip flip;
    memset(&flip, 0, sizeof(flip));
    flip.crtc_id = 0x10;
    flip.fb_id = dumb.handle;
    /* DRM_MODE_PAGE_FLIP_EVENT commits and queues one struct
       drm_event_vblank that read(2) drains -- the frame-clock contract a
       compositor relies on.  This probe used to assert that the flag was
       rejected; the kernel has queued the event since page-flip completion
       was wired to the scanout transfer. */
    flip.flags = 1;
    if (ioctl(fd, DRM_IOCTL_MODE_PAGE_FLIP, &flip) != 0) {
        fail("PAGE_FLIP event commit", -errno, 0);
        failures++;
    } else {
        /* struct drm_event_vblank: type u32, length u32, user_data u64,
           sequence u32, tv_sec u32, tv_usec u32, crtc_id u32. */
        unsigned char ev[32];
        ssize_t n = read(fd, ev, sizeof(ev));
        uint32_t type = 0, length = 0, crtc = 0;
        if (n == (ssize_t)sizeof(ev)) {
            memcpy(&type, ev + 0, 4);
            memcpy(&length, ev + 4, 4);
            memcpy(&crtc, ev + 28, 4);
        }
        if (n != (ssize_t)sizeof(ev)) {
            fail("PAGE_FLIP event read", n < 0 ? -(int)n : (int)n,
                 -(int)sizeof(ev));
            failures++;
        } else if (type != 2 /* DRM_EVENT_FLIP_COMPLETE */) {
            fail("PAGE_FLIP event type", (int)type, 2);
            failures++;
        } else if (length != sizeof(ev) || crtc != 0x10) {
            fail("PAGE_FLIP event shape", (int)(length + crtc), 0);
            failures++;
        } else {
            printf("DRM-FLIP-EVENT-OK type=%u length=%u\n", type, length);
            fflush(stdout);
        }
    }
    flip.flags = 0;
    if (ioctl(fd, DRM_IOCTL_MODE_PAGE_FLIP, &flip) != 0) {
        fail("PAGE_FLIP synchronous commit",
             -errno, 0);
        failures++;
    }

    struct drm_mode_destroy_dumb destroy;
    memset(&destroy, 0, sizeof(destroy));
    destroy.handle = dumb.handle;
    if (ioctl(fd, DRM_IOCTL_MODE_DESTROY_DUMB, &destroy) != 0) {
        fail("DESTROY_DUMB", -errno, 0);
        return 1;
    }
    expect_errno("DESTROY_DUMB twice",
                 ioctl(fd, DRM_IOCTL_MODE_DESTROY_DUMB, &destroy), ENOENT);
    close(fd);

    if (failures) {
        printf("DRM-RESULT failures=%d\n", failures);
        return 1;
    }
    printf("DRM-OK resources+dumb+mmap+dirtyfb+flip+destroy\n");
    fflush(stdout);
    return 0;
}
