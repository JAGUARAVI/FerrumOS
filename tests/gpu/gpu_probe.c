/*
 * FerrumOS GPU probe (static glibc Linux binary, raw UAPI only).
 *
 * Modes:
 *   --software   require a virtio-gpu card without VIRGL, exercise the
 *                software GBM-like GEM allocator, reject 3D with EOPNOTSUPP,
 *                then present a CPU-painted GEM through KMS for QMP.
 *   --virgl      require VIRTIO_GPU_F_VIRGL plus a VIRGL capset, run one
 *                virgl clear with a virtio-gpu fence, transfer the resource
 *                back to guest memory, verify the pixels, then present them.
 *   --absent     require /dev/dri/card0 and /dev/dri/renderD128 to be absent.
 *
 * No libdrm, libgbm, EGL, GLES or Vulkan: every structure/ioctl is the raw
 * Ferrum UAPI.  A success exit must be accompanied by GPU-RESULT-OK.
 */

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

#define DRM_IOCTL_BASE 'd'
#define DRM_IOWR(nr, type) _IOWR(DRM_IOCTL_BASE, nr, type)

#define DRM_IOCTL_VERSION DRM_IOWR(0x00, struct drm_version)
#define DRM_IOCTL_MODE_GETCONNECTOR DRM_IOWR(0xA7, struct drm_mode_get_connector)
#define DRM_IOCTL_MODE_SETCRTC DRM_IOWR(0xA2, struct drm_mode_crtc)
#define DRM_IOCTL_MODE_DIRTYFB DRM_IOWR(0xB1, struct drm_mode_fb_dirty_cmd)
#define DRM_IOCTL_MODE_CREATE_DUMB DRM_IOWR(0xB2, struct drm_mode_create_dumb)
#define DRM_IOCTL_MODE_MAP_DUMB DRM_IOWR(0xB3, struct drm_mode_map_dumb)
#define DRM_IOCTL_MODE_DESTROY_DUMB DRM_IOWR(0xB4, struct drm_mode_destroy_dumb)

#define DRM_IOCTL_FERRUM_GPU_INFO DRM_IOWR(0xE0, struct ferrum_gpu_info)
#define DRM_IOCTL_FERRUM_GEM_CREATE DRM_IOWR(0xE1, struct ferrum_gem_create)
#define DRM_IOCTL_FERRUM_GEM_INFO DRM_IOWR(0xE2, struct ferrum_gem_info)
#define DRM_IOCTL_FERRUM_GEM_MAP DRM_IOWR(0xE3, struct ferrum_gem_map)
#define DRM_IOCTL_FERRUM_GEM_DESTROY DRM_IOWR(0xE4, struct ferrum_gem_destroy)
#define DRM_IOCTL_FERRUM_GPU_3D_CLEAR DRM_IOWR(0xE5, struct ferrum_gpu_clear)

#define FERRUM_GPU_CAP_KMS (1u << 0)
#define FERRUM_GPU_CAP_VIRGL_FEATURE (1u << 1)
#define FERRUM_GPU_CAP_VIRGL_NEGOTIATED (1u << 2)
#define FERRUM_GPU_CAP_CAPSET (1u << 3)
#define FERRUM_GPU_CAP_3D_CONTEXT (1u << 4)
#define FERRUM_GPU_CAP_3D_RESOURCE (1u << 5)
#define FERRUM_GPU_CAP_3D_SUBMIT (1u << 6)
#define FERRUM_GPU_CAP_3D_TRANSFER (1u << 7)
#define FERRUM_GPU_CAP_FENCE (1u << 8)
#define FERRUM_GPU_CAP_GEM (1u << 9)
#define FERRUM_GPU_CAP_RESOURCE_BLOB (1u << 10)
#define FERRUM_GPU_CAP_CONTEXT_INIT (1u << 11)
#define FERRUM_GPU_CAP_EDID (1u << 12)
#define FERRUM_GPU_CAP_RESOURCE_UUID (1u << 13)
#define FERRUM_GPU_CAP_VERIFIED_PIXELS (1u << 14)

#define FERRUM_GPU_3D_ALL \
    (FERRUM_GPU_CAP_3D_CONTEXT | FERRUM_GPU_CAP_3D_RESOURCE | \
     FERRUM_GPU_CAP_3D_SUBMIT | FERRUM_GPU_CAP_3D_TRANSFER | \
     FERRUM_GPU_CAP_FENCE | FERRUM_GPU_CAP_VERIFIED_PIXELS)

#define FERRUM_GEM_FLAG_SCANOUT (1u << 0)
#define FERRUM_GEM_FLAG_RENDER (1u << 1)
#define FERRUM_GEM_FLAG_TEXTURE (1u << 2)
#define FERRUM_GEM_FLAG_CPU (1u << 3)
#define FERRUM_GEM_USAGE_ALL \
    (FERRUM_GEM_FLAG_SCANOUT | FERRUM_GEM_FLAG_RENDER | \
     FERRUM_GEM_FLAG_TEXTURE | FERRUM_GEM_FLAG_CPU)

#define DRM_FORMAT_XRGB8888 0x34325258u
#define DRM_FORMAT_ARGB8888 0x34325241u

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

struct drm_mode_modeinfo {
    uint32_t clock;
    uint16_t hdisplay, hsync_start, hsync_end, htotal, hskew;
    uint16_t vdisplay, vsync_start, vsync_end, vtotal, vscan;
    uint32_t vrefresh;
    uint32_t flags;
    uint32_t type;
    char name[32];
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

struct drm_mode_fb_dirty_cmd {
    uint32_t fb_id;
    uint32_t flags;
    uint32_t color;
    uint32_t num_clips;
    uint64_t clips_ptr;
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

struct ferrum_gpu_info {
    uint32_t abi;
    uint32_t flags;
    uint32_t device_features_lo;
    uint32_t device_features_hi;
    uint32_t negotiated_lo;
    uint32_t negotiated_hi;
    uint32_t capset_count;
    uint32_t capset_id[4];
    uint32_t capset_version[4];
    uint32_t capset_size[4];
    uint32_t capset_hash[4];
    uint32_t display_width;
    uint32_t display_height;
    uint32_t max_bo_bytes;
    uint32_t live_bos;
    uint32_t max_bos;
    uint32_t fences_waited;
    uint32_t stage;
    int32_t last_error;
    uint64_t last_fence;
    uint32_t verified_handle;
    uint32_t reserved;
};

struct ferrum_gem_create {
    uint32_t width;
    uint32_t height;
    uint32_t format;
    uint32_t flags;
    uint64_t modifier;
    uint32_t handle;
    uint32_t stride;
    uint64_t size;
    uint32_t usage;
    uint32_t pad;
};

struct ferrum_gem_info {
    uint32_t handle;
    uint32_t width;
    uint32_t height;
    uint32_t format;
    uint32_t flags;
    uint32_t pad0;
    uint64_t size;
    uint64_t modifier;
    uint32_t stride;
    uint32_t refs;
    uint32_t pad1;
    uint32_t pad2;
};

struct ferrum_gem_map {
    uint32_t handle;
    uint32_t pad;
    uint64_t offset;
};

struct ferrum_gem_destroy {
    uint32_t handle;
    uint32_t pad;
};

struct ferrum_gpu_clear {
    uint32_t handle;
    uint32_t flags;
    uint32_t rgba;
    uint32_t pad;
    uint64_t fence;
    uint32_t pixel_ok;
    uint32_t stage;
    uint32_t sample;
    uint32_t error;
};

_Static_assert(sizeof(struct ferrum_gpu_info) == 144, "gpu_info size");
_Static_assert(sizeof(struct ferrum_gem_create) == 48, "gem_create size");
_Static_assert(sizeof(struct ferrum_gem_info) == 56, "gem_info size");
_Static_assert(sizeof(struct ferrum_gem_map) == 16, "gem_map size");
_Static_assert(sizeof(struct ferrum_gpu_clear) == 40, "gpu_clear size");

static int failures;

static void fail(const char *what, int err)
{
    fprintf(stderr, "GPU-FAIL %s errno=%d (%s)\n", what, err, strerror(err));
    failures++;
}

static void expect_errno(const char *what, long ret, int want)
{
    if (ret != -1 || errno != want) {
        fail(what, errno ? errno : -ret);
        return;
    }
    printf("GPU-REJECT-OK %s errno=%d\n", what, want);
}

static int gem_create(int fd, uint32_t w, uint32_t h, uint32_t fmt,
                      uint32_t usage, uint64_t modifier,
                      struct ferrum_gem_create *out)
{
    struct ferrum_gem_create c;
    memset(&c, 0, sizeof(c));
    c.width = w;
    c.height = h;
    c.format = fmt;
    c.usage = usage;
    c.modifier = modifier;
    if (ioctl(fd, DRM_IOCTL_FERRUM_GEM_CREATE, &c) != 0)
        return -1;
    if (out)
        *out = c;
    return 0;
}

static int gem_info(int fd, uint32_t handle, struct ferrum_gem_info *out)
{
    struct ferrum_gem_info info;
    memset(&info, 0, sizeof(info));
    info.handle = handle;
    if (ioctl(fd, DRM_IOCTL_FERRUM_GEM_INFO, &info) != 0)
        return -1;
    *out = info;
    return 0;
}

static uint32_t *gem_mmap(int fd, uint32_t handle, uint64_t size)
{
    struct ferrum_gem_map m;
    memset(&m, 0, sizeof(m));
    m.handle = handle;
    if (ioctl(fd, DRM_IOCTL_FERRUM_GEM_MAP, &m) != 0)
        return NULL;
    void *p = mmap(NULL, size, PROT_READ | PROT_WRITE, MAP_SHARED, fd,
                   (off_t)m.offset);
    if (p == MAP_FAILED)
        return NULL;
    return p;
}

static void gem_destroy(int fd, uint32_t handle)
{
    struct ferrum_gem_destroy d;
    memset(&d, 0, sizeof(d));
    d.handle = handle;
    if (ioctl(fd, DRM_IOCTL_FERRUM_GEM_DESTROY, &d) != 0)
        fail("GEM_DESTROY", errno);
}

static int gpu_info(int fd, struct ferrum_gpu_info *out)
{
    struct ferrum_gpu_info info;
    memset(&info, 0, sizeof(info));
    if (ioctl(fd, DRM_IOCTL_FERRUM_GPU_INFO, &info) != 0)
        return -1;
    *out = info;
    return 0;
}

static void print_info(const struct ferrum_gpu_info *i, const char *tag)
{
    printf("GPU-INFO %s abi=%u flags=0x%08x features=%08x:%08x "
           "negotiated=%08x:%08x capsets=%u capset0=%u/%u/%u/%08x "
           "capset1=%u/%u/%u/%08x display=%ux%u stage=%u fences=%u "
           "last_error=%d last_fence=%llu\n",
           tag, i->abi, i->flags, i->device_features_hi,
           i->device_features_lo, i->negotiated_hi, i->negotiated_lo,
           i->capset_count, i->capset_id[0], i->capset_version[0],
           i->capset_size[0], i->capset_hash[0], i->capset_id[1],
           i->capset_version[1], i->capset_size[1], i->capset_hash[1],
           i->display_width, i->display_height, i->stage, i->fences_waited,
           i->last_error, (unsigned long long)i->last_fence);
}

static int get_mode(int fd, uint32_t *w, uint32_t *h)
{
    struct drm_mode_get_connector conn;
    memset(&conn, 0, sizeof(conn));
    conn.count_modes = 1;
    conn.count_encoders = 0;
    struct drm_mode_modeinfo mode;
    memset(&mode, 0, sizeof(mode));
    conn.modes_ptr = (uint64_t)(uintptr_t)&mode;
    if (ioctl(fd, DRM_IOCTL_MODE_GETCONNECTOR, &conn) != 0)
        return -1;
    if (mode.hdisplay == 0 || mode.vdisplay == 0)
        return -1;
    *w = mode.hdisplay;
    *h = mode.vdisplay;
    return 0;
}

static int create_dumb(int fd, uint32_t w, uint32_t h, uint32_t *handle,
                       uint32_t *pitch, uint64_t *size, uint32_t **pix)
{
    struct drm_mode_create_dumb c;
    memset(&c, 0, sizeof(c));
    c.width = w;
    c.height = h;
    c.bpp = 32;
    if (ioctl(fd, DRM_IOCTL_MODE_CREATE_DUMB, &c) != 0)
        return -1;
    struct drm_mode_map_dumb m;
    memset(&m, 0, sizeof(m));
    m.handle = c.handle;
    if (ioctl(fd, DRM_IOCTL_MODE_MAP_DUMB, &m) != 0)
        return -1;
    void *p = mmap(NULL, c.size, PROT_READ | PROT_WRITE, MAP_SHARED, fd,
                   (off_t)m.offset);
    if (p == MAP_FAILED)
        return -1;
    *handle = c.handle;
    *pitch = c.pitch;
    *size = c.size;
    *pix = p;
    return 0;
}

static void present(int fd, uint32_t handle, uint32_t w, uint32_t h)
{
    struct drm_mode_crtc crtc;
    memset(&crtc, 0, sizeof(crtc));
    crtc.crtc_id = 0;
    crtc.fb_id = handle;
    crtc.mode_valid = 1;
    crtc.mode.hdisplay = (uint16_t)w;
    crtc.mode.vdisplay = (uint16_t)h;
    if (ioctl(fd, DRM_IOCTL_MODE_SETCRTC, &crtc) != 0) {
        fail("SETCRTC", errno);
        return;
    }
    struct drm_mode_fb_dirty_cmd dirty;
    memset(&dirty, 0, sizeof(dirty));
    dirty.fb_id = handle;
    if (ioctl(fd, DRM_IOCTL_MODE_DIRTYFB, &dirty) != 0) {
        fail("DIRTYFB", errno);
        return;
    }
    printf("GPU-KMS-OK handle=%u %ux%u\n", handle, w, h);
}

static void fill_quadrants(uint32_t *pix, uint32_t pitch, uint32_t w,
                           uint32_t h)
{
    for (uint32_t y = 0; y < h; y++) {
        for (uint32_t x = 0; x < w; x++) {
            uint32_t color;
            bool center = x > w / 2 - w / 16 && x < w / 2 + w / 16 &&
                          y > h / 2 - h / 16 && y < h / 2 + h / 16;
            if (center)
                color = 0x00ff00ffu; /* magenta */
            else if (x < w / 2 && y < h / 2)
                color = 0x00ff0000u; /* red */
            else if (x >= w / 2 && y < h / 2)
                color = 0x0000ff00u; /* green */
            else if (x < w / 2 && y >= h / 2)
                color = 0x000000ffu; /* blue */
            else
                color = 0x00ffffffu; /* white */
            pix[(uint64_t)y * (pitch / 4) + x] = color;
        }
    }
}

static void software_gem_tests(int fd)
{
    struct ferrum_gem_create a, b;
    if (gem_create(fd, 100, 50, DRM_FORMAT_XRGB8888,
                   FERRUM_GEM_USAGE_ALL, 0, &a) != 0) {
        fail("GEM_CREATE xrgb", errno);
        return;
    }
    if (a.handle == 0 || a.stride < 400 || a.stride % 64 != 0 ||
        a.size != (uint64_t)a.stride * 50 || a.modifier != 0) {
        fail("GEM_CREATE geometry", EINVAL);
        return;
    }
    printf("GPU-GEM-CREATE-OK handle=%u stride=%u size=%llu format=0x%08x "
           "modifier=%llu\n", a.handle, a.stride,
           (unsigned long long)a.size, a.format,
           (unsigned long long)a.modifier);

    struct ferrum_gem_info info;
    if (gem_info(fd, a.handle, &info) != 0 || info.width != 100 ||
        info.height != 50 || info.stride != a.stride ||
        info.size != a.size || info.format != DRM_FORMAT_XRGB8888 ||
        info.refs != 1) {
        fail("GEM_INFO", errno);
        return;
    }
    printf("GPU-GEM-INFO-OK refs=%u\n", info.refs);

    uint32_t *p = gem_mmap(fd, a.handle, a.size);
    if (!p) {
        fail("GEM_MMAP", errno);
        return;
    }
    for (uint32_t y = 0; y < 50; y++)
        for (uint32_t x = 0; x < 100; x++)
            p[(uint64_t)y * (a.stride / 4) + x] = 0x00112233u ^ (x * 7 + y);
    for (uint32_t y = 0; y < 50; y++)
        for (uint32_t x = 0; x < 100; x++)
            if (p[(uint64_t)y * (a.stride / 4) + x] !=
                (0x00112233u ^ (x * 7 + y))) {
                fail("GEM_MMAP pattern", EIO);
                return;
            }
    printf("GPU-GEM-MAP-OK handle=%u va=%p\n", a.handle, (void *)p);

    if (gem_create(fd, 32, 16, DRM_FORMAT_ARGB8888,
                   FERRUM_GEM_FLAG_RENDER | FERRUM_GEM_FLAG_TEXTURE, 0,
                   &b) != 0) {
        fail("GEM_CREATE argb", errno);
        return;
    }
    uint32_t *q = gem_mmap(fd, b.handle, b.size);
    if (!q) {
        fail("GEM_MMAP argb", errno);
        return;
    }
    q[0] = 0xdeadbeefu;
    if (p[0] == 0xdeadbeefu) {
        fail("GEM isolation", EIO);
        return;
    }
    printf("GPU-GEM-ISOLATION-OK a=%u b=%u\n", a.handle, b.handle);

    expect_errno("GEM zero width",
                 gem_create(fd, 0, 8, DRM_FORMAT_XRGB8888, 0, 0, NULL),
                 EINVAL);
    expect_errno("GEM bad format",
                 gem_create(fd, 8, 8, 0x12345678, 0, 0, NULL), EINVAL);
    expect_errno("GEM nonzero modifier",
                 gem_create(fd, 8, 8, DRM_FORMAT_XRGB8888, 0, 1, NULL),
                 EINVAL);
    expect_errno("GEM unknown usage",
                 gem_create(fd, 8, 8, DRM_FORMAT_XRGB8888, 0x80000000u, 0,
                            NULL),
                 EINVAL);

    /* Lifetime: destroy drops the handle ref but the mapping stays valid. */
    gem_destroy(fd, a.handle);
    if (p[0] != 0x00112233u) {
        fail("GEM lifetime mapping", EIO);
        return;
    }
    errno = 0;
    if (gem_info(fd, a.handle, &info) != -1 || errno != ENOENT) {
        fail("GEM lifetime handle", errno ? errno : EIO);
        return;
    }
    printf("GPU-GEM-LIFETIME-OK mapping survives destroy, handle gone\n");

    /* Fork duplicates the mapping record and takes one lifetime ref. */
    q[0] = 0x0badf00du;
    pid_t pid = fork();
    if (pid < 0) {
        fail("fork", errno);
        return;
    }
    if (pid == 0) {
        if (q[0] != 0x0badf00du)
            _exit(3);
        _exit(0);
    }
    int status = 0;
    if (waitpid(pid, &status, 0) != pid || !WIFEXITED(status) ||
        WEXITSTATUS(status) != 0) {
        fail("fork child", EIO);
        return;
    }
    gem_destroy(fd, b.handle);
    if (q[0] != 0x0badf00du) {
        fail("GEM fork mapping", EIO);
        return;
    }
    printf("GPU-GEM-FORK-OK child mapping released, parent still valid\n");
}

static int run_3d_clear(int fd, uint32_t handle, uint32_t rgba,
                        struct ferrum_gpu_clear *out)
{
    struct ferrum_gpu_clear c;
    memset(&c, 0, sizeof(c));
    c.handle = handle;
    c.rgba = rgba;
    if (ioctl(fd, DRM_IOCTL_FERRUM_GPU_3D_CLEAR, &c) != 0)
        return -1;
    *out = c;
    return 0;
}

static int verify_solid(const uint32_t *p, uint32_t stride, uint32_t w,
                        uint32_t h, uint32_t want)
{
    uint32_t mask = 0x00ffffffu;
    for (uint32_t y = 0; y < h; y++)
        for (uint32_t x = 0; x < w; x++)
            if ((p[(uint64_t)y * (stride / 4) + x] & mask) != (want & mask))
                return 0;
    return 1;
}

int main(int argc, char **argv)
{
    int absent = argc > 1 && !strcmp(argv[1], "--absent");
    int expect_software = argc > 1 && !strcmp(argv[1], "--software");
    int expect_virgl = argc > 1 && !strcmp(argv[1], "--virgl");
    if (!absent && !expect_software && !expect_virgl) {
        fprintf(stderr, "usage: %s --absent|--software|--virgl\n", argv[0]);
        return 2;
    }

    if (absent) {
        if (access("/dev/dri/card0", F_OK) == 0) {
            fail("absent card0", EEXIST);
            return 1;
        }
        if (access("/dev/dri/renderD128", F_OK) == 0) {
            fail("absent renderD128", EEXIST);
            return 1;
        }
        printf("GPU-ABSENT-OK renderD128=ENOENT card0=ENOENT\n");
        printf("GPU-RESULT-OK\n");
        return 0;
    }

    int fd = open("/dev/dri/card0", O_RDWR);
    if (fd < 0) {
        fail("open card0", errno);
        return 1;
    }
    if (access("/dev/dri/renderD128", F_OK) == 0) {
        fail("unexpected renderD128", EEXIST);
        return 1;
    }
    printf("GPU-NO-RENDER-NODE /dev/dri/renderD128 ENOENT\n");

    struct drm_version ver;
    char name[64], date[64], desc[128];
    memset(&ver, 0, sizeof(ver));
    memset(name, 0, sizeof(name));
    memset(date, 0, sizeof(date));
    memset(desc, 0, sizeof(desc));
    ver.name = name;
    ver.name_len = sizeof(name);
    ver.date = date;
    ver.date_len = sizeof(date);
    ver.desc = desc;
    ver.desc_len = sizeof(desc);
    if (ioctl(fd, DRM_IOCTL_VERSION, &ver) != 0 || strcmp(name, "ferrum")) {
        fail("DRM_VERSION", errno);
        return 1;
    }
    printf("GPU-DRM-VERSION-OK %d.%d.%d %s\n", ver.version_major,
           ver.version_minor, ver.version_patchlevel, name);

    struct ferrum_gpu_info info;
    if (gpu_info(fd, &info) != 0 || info.abi != 1) {
        fail("GPU_INFO", errno);
        return 1;
    }
    print_info(&info, "initial");
    if (!(info.flags & FERRUM_GPU_CAP_KMS) ||
        !(info.flags & FERRUM_GPU_CAP_GEM)) {
        fail("GPU_INFO caps", EINVAL);
        return 1;
    }

    uint32_t mode_w = 0, mode_h = 0;
    if (get_mode(fd, &mode_w, &mode_h) != 0) {
        fail("GETCONNECTOR mode", errno);
        return 1;
    }
    printf("GPU-MODE %ux%u\n", mode_w, mode_h);

    software_gem_tests(fd);

    if (expect_software && (info.flags & FERRUM_GPU_CAP_VIRGL_FEATURE)) {
        fail("software mode saw VIRGL feature", EINVAL);
        return 1;
    }
    if (expect_virgl &&
        (info.flags & (FERRUM_GPU_CAP_VIRGL_FEATURE |
                       FERRUM_GPU_CAP_VIRGL_NEGOTIATED |
                       FERRUM_GPU_CAP_CAPSET)) !=
            (FERRUM_GPU_CAP_VIRGL_FEATURE |
             FERRUM_GPU_CAP_VIRGL_NEGOTIATED | FERRUM_GPU_CAP_CAPSET)) {
        fail("virgl mode lacks feature/capset", EOPNOTSUPP);
        print_info(&info, "virgl-missing");
        return 1;
    }

    uint32_t render_handle = 0;
    uint32_t *render_pix = NULL;
    struct ferrum_gem_create r;
    if (gem_create(fd, mode_w, mode_h, DRM_FORMAT_XRGB8888,
                   FERRUM_GEM_FLAG_RENDER | FERRUM_GEM_FLAG_TEXTURE |
                       FERRUM_GEM_FLAG_CPU,
                   0, &r) != 0) {
        fail("GEM_CREATE render", errno);
        return 1;
    }
    render_handle = r.handle;
    render_pix = gem_mmap(fd, render_handle, r.size);
    if (!render_pix) {
        fail("GEM_MMAP render", errno);
        return 1;
    }
    printf("GPU-RENDER-BO-OK handle=%u %ux%u stride=%u size=%llu\n",
           render_handle, mode_w, mode_h, r.stride,
           (unsigned long long)r.size);

    if (expect_virgl) {
        struct ferrum_gpu_clear clear;
        if (run_3d_clear(fd, render_handle, 0x00ff00ffu, &clear) != 0) {
            fail("GPU_3D_CLEAR", errno);
            struct ferrum_gpu_info bad;
            if (gpu_info(fd, &bad) == 0)
                print_info(&bad, "failed");
            return 1;
        }
        printf("GPU-3D-CLEAR-OK handle=%u fence=%llu sample=0x%08x "
               "pixel_ok=%u stage=%u\n", render_handle,
               (unsigned long long)clear.fence, clear.sample,
               clear.pixel_ok, clear.stage);
        if (clear.fence == 0 || clear.pixel_ok != 1) {
            fail("3D clear result", EIO);
            return 1;
        }
        if (!verify_solid(render_pix, r.stride, mode_w, mode_h,
                          0x00ff00ffu)) {
            fail("3D readback pixels", EIO);
            return 1;
        }
        struct ferrum_gpu_info after;
        if (gpu_info(fd, &after) != 0) {
            fail("GPU_INFO after 3D", errno);
            return 1;
        }
        print_info(&after, "after-3d");
        if ((after.flags & FERRUM_GPU_3D_ALL) != FERRUM_GPU_3D_ALL ||
            after.stage != 7 || after.last_error != 0 ||
            after.fences_waited == 0 ||
            after.verified_handle != render_handle) {
            fail("3D capability flags", EINVAL);
            return 1;
        }
        printf("GPU-3D-CONTEXT-OK\n");
        printf("GPU-3D-RESOURCE-OK\n");
        printf("GPU-3D-SUBMIT-FENCE-OK fence=%llu\n",
               (unsigned long long)clear.fence);
        printf("GPU-3D-TRANSFER-OK\n");
        printf("GPU-3D-PIXELS-OK %ux%u sample=0x%08x\n", mode_w, mode_h,
               clear.sample);
    } else {
        struct ferrum_gpu_clear clear;
        if (run_3d_clear(fd, render_handle, 0x00ff00ffu, &clear) == 0) {
            fail("software mode accepted 3D clear", EIO);
            return 1;
        }
        if (errno != EOPNOTSUPP) {
            fail("software 3D errno", errno);
            return 1;
        }
        struct ferrum_gpu_info after;
        if (gpu_info(fd, &after) != 0) {
            fail("GPU_INFO after 3D reject", errno);
            return 1;
        }
        print_info(&after, "after-3d-reject");
        if (after.flags & FERRUM_GPU_CAP_VERIFIED_PIXELS) {
            fail("software mode set VERIFIED_PIXELS", EIO);
            return 1;
        }
        printf("GPU-3D-UNAVAILABLE errno=EOPNOTSUPP stage=%u last_error=%d\n",
               after.stage, after.last_error);
        fill_quadrants(render_pix, r.stride, mode_w, mode_h);
    }

    uint32_t dumb_handle = 0, dumb_pitch = 0;
    uint64_t dumb_size = 0;
    uint32_t *dumb = NULL;
    if (create_dumb(fd, mode_w, mode_h, &dumb_handle, &dumb_pitch,
                    &dumb_size, &dumb) != 0) {
        fail("CREATE_DUMB", errno);
        return 1;
    }
    for (uint32_t y = 0; y < mode_h; y++)
        memcpy((uint8_t *)dumb + (uint64_t)y * dumb_pitch,
               (uint8_t *)render_pix + (uint64_t)y * r.stride,
               (size_t)mode_w * 4);
    present(fd, dumb_handle, mode_w, mode_h);
    printf("GPU-READY-FOR-SCREENDUMP\n");
    fflush(stdout);
    sleep(3);
    printf("GPU-CLEANUP-START\n");
    fflush(stdout);

    struct drm_mode_destroy_dumb dd;
    memset(&dd, 0, sizeof(dd));
    dd.handle = dumb_handle;
    if (ioctl(fd, DRM_IOCTL_MODE_DESTROY_DUMB, &dd) != 0)
        fail("DESTROY_DUMB", errno);
    gem_destroy(fd, render_handle);
    printf("GPU-CLEANUP-DONE\n");
    fflush(stdout);

    if (failures) {
        printf("GPU-RESULT-FAIL failures=%d\n", failures);
        return 1;
    }
    printf("GPU-GEM-TESTS-OK\n");
    printf("GPU-RESULT-OK\n");
    return 0;
}
