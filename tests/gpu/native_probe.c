/*
 * Native AMD/NVIDIA card probe: exercises the card1 KMS surface against a
 * live driver.  On a machine with a bound native GPU it opens card1, reads
 * the private HW_INFO, validates the atomic-commit property path (TEST_ONLY
 * must agree with a real commit) and prints pass markers.  With no native
 * card it prints a single ABSENT marker and exits 0; the boot log's
 * "gpu: selftest" line is the evidence for that configuration.
 *
 * Linux-ABI client, built with the host gcc like the other gpu probes.
 */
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
#define DRM_IOWR(nr, type) \
    (0xc0000000u | ((sizeof(type) & 0xff) << 16) | ((unsigned)(DRM_IOCTL_BASE) << 8) | (nr))
/* The kernel accepts the full command word; the low byte is the ioctl
 * number and bits 8..15 are the DRM type, so a client can build it the
 * same way the driver checks it. */
#define DRM_IOCTL(nr, type) DRM_IOWR((nr), type)
#define DRM_IOCTL_VERSION 0x00
#define DRM_IOCTL_MODE_GETRESOURCES 0xa0
#define DRM_IOCTL_MODE_CREATE_DUMB 0xb2
#define DRM_IOCTL_MODE_MAP_DUMB 0xb3
#define DRM_IOCTL_MODE_ADDFB2 0xb8
#define DRM_IOCTL_MODE_ATOMIC 0xbc
#define DRM_IOCTL_MODE_GETCONNECTOR 0xa7

#define FERRUM_IOCTL_HW_INFO DRM_IOWR(0xf0, struct ferrum_hw_info)
#define DRM_IOCTL_FERRUM_GEM_CREATE DRM_IOWR(0xe1, struct ferrum_gem_create)
#define DRM_IOCTL_FERRUM_GEM_INFO DRM_IOWR(0xe2, struct ferrum_gem_info)
#define DRM_IOCTL_FERRUM_GEM_MAP DRM_IOWR(0xe3, struct ferrum_gem_map)
#define DRM_IOCTL_FERRUM_GEM_DESTROY DRM_IOWR(0xe4, struct ferrum_gem_destroy)
#define DRM_IOCTL_PRIME_HANDLE_TO_FD DRM_IOWR(0x2d, struct drm_prime_handle)
#define DRM_IOCTL_PRIME_FD_TO_HANDLE DRM_IOWR(0x2e, struct drm_prime_handle)

struct ferrum_gem_create {
    uint32_t width, height, format, flags;
    uint64_t modifier;
    uint32_t handle, stride;
    uint64_t size;
    uint32_t usage, pad;
};

struct ferrum_gem_info {
    uint32_t handle, width, height, format, flags, pad0;
    uint64_t size, modifier;
    uint32_t stride, refs, pad1, pad2;
};

struct ferrum_gem_map {
    uint32_t handle, pad;
    uint64_t offset;
};

struct ferrum_gem_destroy {
    uint32_t handle, pad;
};

struct drm_prime_handle {
    uint32_t handle, flags;
    int fd;
};

struct drm_version {
    int version_major, version_minor, version_patchlevel;
    size_t name_len;
    char *name;
    size_t date_len;
    char *date;
    size_t desc_len;
    char *desc;
};

struct drm_mode_card_res {
    uint64_t fb_id_ptr, crtc_id_ptr, connector_id_ptr, encoder_id_ptr;
    uint32_t count_fbs, count_crtcs, count_connectors, count_encoders;
    uint32_t min_width, max_width, min_height, max_height;
};

struct drm_mode_modeinfo {
    uint32_t clock;
    uint16_t hdisplay, hsync_start, hsync_end, htotal, hskew;
    uint16_t vdisplay, vsync_start, vsync_end, vtotal, vscan;
    uint32_t vrefresh, flags, type;
    char name[32];
};

struct drm_mode_get_crtc {
    uint64_t set_connectors_ptr;
    uint32_t count_connectors, crtc_id, fb_id, x, y, gamma_size, mode_valid;
    struct drm_mode_modeinfo mode;
};

struct drm_mode_get_connector {
    uint64_t encoders_ptr, modes_ptr, props_ptr, prop_values_ptr;
    uint32_t count_modes, count_props, count_encoders;
    uint32_t encoder_id, connector_id, connector_type, connector_type_id;
    uint32_t connection, mm_width, mm_height, subpixel, pad;
};

struct drm_mode_create_dumb {
    uint32_t height, width, bpp, flags, handle, pitch;
    uint64_t size;
};

struct drm_mode_map_dumb {
    uint32_t handle, pad;
    uint64_t offset;
};

struct drm_mode_fb_cmd2 {
    uint32_t fb_id, width, height, pixel_format, flags;
    uint32_t handles[4], pitches[4], offsets[4];
    uint64_t modifier[4];
};

struct drm_mode_atomic {
    uint32_t flags, count_objs;
    uint64_t objs_ptr, count_props_ptr, props_ptr, prop_values_ptr;
    uint32_t reserved, pad;
    uint64_t user_data;
};

struct ferrum_hw_info {
    uint32_t abi, vendor, pci_bus, pci_dev, pci_func;
    uint64_t vram_bytes, gtt_bytes;
    uint32_t display_width, display_height, pitch, modes, heads;
    uint32_t psp_version, smu_version, link_rate, link_lanes, edid_ok;
    uint64_t wpr2_base, wpr2_size;
    uint32_t gsp_state, submissions, irq_vector, irq_count, connected;
    uint64_t last_fence;
    uint32_t reserved;
};

/* Property ids agreed with the kernel's atom_prop module. */
#define PROP_CRTC_ID 1
#define PROP_FB_ID 2
#define PROP_MODE_ID 3
#define PROP_SRC_W 4
#define PROP_SRC_H 5
#define PROP_CRTC_X 6
#define PROP_CRTC_Y 7
#define PROP_CRTC_W 8
#define PROP_CRTC_H 9
#define PROP_ACTIVE 10

static int fail(const char *what, int err)
{
    printf("HW-FAIL %s errno=%d (%s)\n", what, err, strerror(err));
    return 1;
}

int main(void)
{
    int fd = open("/dev/dri/card1", O_RDWR);
    if (fd < 0) {
        printf("HW-ABSENT card1=ENOENT\n");
        return 0;
    }
    struct stat st;
    if (fstat(fd, &st) != 0 || !S_ISCHR(st.st_mode) ||
        major(st.st_rdev) != 226 || minor(st.st_rdev) != 1) {
        return fail("card1 stat", errno ? errno : EINVAL);
    }
    printf("HW-NODE-OK card1 226:1\n");

    struct drm_version ver;
    char name[64] = {0}, desc[128] = {0};
    memset(&ver, 0, sizeof(ver));
    ver.name = name;
    ver.name_len = sizeof(name);
    ver.desc = desc;
    ver.desc_len = sizeof(desc);
    if (ioctl(fd, DRM_IOCTL_VERSION, &ver) != 0) {
        return fail("VERSION", errno);
    }
    if (strlen(name) == 0) {
        return fail("VERSION empty name", EINVAL);
    }
    printf("HW-VERSION-OK %s %s\n", name, desc);

    struct ferrum_hw_info info;
    memset(&info, 0, sizeof(info));
    if (ioctl(fd, FERRUM_IOCTL_HW_INFO, &info) != 0) {
        return fail("HW_INFO", errno);
    }
    if (info.abi != 1 || info.vendor == 0 || info.display_width == 0 ||
        info.display_height == 0) {
        return fail("HW_INFO contents", EINVAL);
    }
    printf("HW-INFO-OK vendor=%u pci=%u:%u.%u %ux%u vram=%llu edid=%u modes=%u "
           "psp=%u smu=%u gsp=%u wpr2=%llu irq=%u/%u connected=%u\n",
           info.vendor, info.pci_bus, info.pci_dev, info.pci_func,
           info.display_width, info.display_height,
           (unsigned long long)info.vram_bytes, info.edid_ok, info.modes,
           info.psp_version, info.smu_version, info.gsp_state,
           (unsigned long long)info.wpr2_size, info.irq_vector,
           info.irq_count, info.connected);

    struct drm_mode_card_res res;
    memset(&res, 0, sizeof(res));
    if (ioctl(fd, DRM_IOCTL_MODE_GETRESOURCES, &res) != 0) {
        return fail("GETRESOURCES", errno);
    }
    if (res.count_crtcs != 1 || res.count_connectors != 1) {
        return fail("GETRESOURCES counts", EINVAL);
    }
    uint32_t crtc = 0, conn_id = 0;
    res.crtc_id_ptr = (uint64_t)(uintptr_t)&crtc;
    res.connector_id_ptr = (uint64_t)(uintptr_t)&conn_id;
    res.count_crtcs = 1;
    res.count_connectors = 1;
    if (ioctl(fd, DRM_IOCTL_MODE_GETRESOURCES, &res) != 0) {
        return fail("GETRESOURCES ids", errno);
    }
    printf("HW-RESOURCES-OK crtc=%u connector=%u\n", crtc, conn_id);

    struct drm_mode_get_connector conn;
    struct drm_mode_modeinfo mode;
    memset(&conn, 0, sizeof(conn));
    memset(&mode, 0, sizeof(mode));
    conn.connector_id = conn_id;
    conn.modes_ptr = (uint64_t)(uintptr_t)&mode;
    conn.count_modes = 1;
    if (ioctl(fd, DRM_IOCTL_MODE_GETCONNECTOR, &conn) != 0) {
        return fail("GETCONNECTOR", errno);
    }
    if (conn.count_modes != 1 || mode.hdisplay == 0 || mode.vdisplay == 0) {
        return fail("GETCONNECTOR mode", EINVAL);
    }
    printf("HW-CONNECTOR-OK type=%u connection=%u mode=%ux%u\n",
           conn.connector_type, conn.connection, mode.hdisplay, mode.vdisplay);

    struct drm_mode_create_dumb dumb;
    memset(&dumb, 0, sizeof(dumb));
    dumb.width = mode.hdisplay;
    dumb.height = mode.vdisplay;
    dumb.bpp = 32;
    if (ioctl(fd, DRM_IOCTL_MODE_CREATE_DUMB, &dumb) != 0) {
        return fail("CREATE_DUMB", errno);
    }
    printf("HW-DUMB-OK handle=%u pitch=%u size=%llu\n", dumb.handle, dumb.pitch,
           (unsigned long long)dumb.size);

    struct drm_mode_map_dumb map;
    memset(&map, 0, sizeof(map));
    map.handle = dumb.handle;
    if (ioctl(fd, DRM_IOCTL_MODE_MAP_DUMB, &map) != 0) {
        return fail("MAP_DUMB", errno);
    }
    void *pix = mmap(NULL, dumb.size, PROT_READ | PROT_WRITE, MAP_SHARED, fd,
                     map.offset);
    if (pix == MAP_FAILED) {
        return fail("mmap dumb", errno);
    }
    memset(pix, 0x40, dumb.size);
    printf("HW-MAP-OK off=0x%llx\n", (unsigned long long)map.offset);

    struct drm_mode_fb_cmd2 fb;
    memset(&fb, 0, sizeof(fb));
    fb.width = dumb.width;
    fb.height = dumb.height;
    fb.pixel_format = 0x34325258; /* XRGB8888 */
    fb.handles[0] = dumb.handle;
    fb.pitches[0] = dumb.pitch;
    if (ioctl(fd, DRM_IOCTL_MODE_ADDFB2, &fb) != 0) {
        return fail("ADDFB2", errno);
    }
    printf("HW-FB-OK id=%u\n", fb.fb_id);

    /* Atomic commit: CRTC {ACTIVE, MODE_ID, FB_ID} + plane geometry. */
    uint32_t objs[2] = {crtc, 0};   /* 0 is not a plane id; patched below */
    uint32_t nprops[2] = {3, 5};
    uint32_t props[8];
    uint64_t vals[8];
    /* The plane id is the one GETRESOURCES-style discovery would name; the
     * native card uses a single fixed primary plane id.  Ask HW_INFO first
     * would be nicer, but the UAPI exposes it as a constant. */
    objs[1] = 0x00000401u;
    props[0] = PROP_ACTIVE;
    vals[0] = 1;
    props[1] = PROP_MODE_ID;
    vals[1] = 1;
    props[2] = PROP_FB_ID;
    vals[2] = fb.fb_id;
    props[3] = PROP_CRTC_ID;
    vals[3] = crtc;
    props[4] = PROP_FB_ID;
    vals[4] = fb.fb_id;
    props[5] = PROP_SRC_W;
    vals[5] = (uint64_t)dumb.width << 16;
    props[6] = PROP_SRC_H;
    vals[6] = (uint64_t)dumb.height << 16;
    props[7] = PROP_CRTC_W;
    vals[7] = dumb.width;

    struct drm_mode_atomic atom;
    memset(&atom, 0, sizeof(atom));
    atom.flags = 0x0100; /* TEST_ONLY */
    atom.count_objs = 2;
    atom.objs_ptr = (uint64_t)(uintptr_t)objs;
    atom.count_props_ptr = (uint64_t)(uintptr_t)nprops;
    atom.props_ptr = (uint64_t)(uintptr_t)props;
    atom.prop_values_ptr = (uint64_t)(uintptr_t)vals;
    if (ioctl(fd, DRM_IOCTL_MODE_ATOMIC, &atom) != 0) {
        return fail("ATOMIC test-only", errno);
    }
    /* A destination wider than the mode must be rejected by the same
     * validator, and must leave the display untouched. */
    uint64_t in_range = vals[7];
    vals[7] = 0xffff;
    if (ioctl(fd, DRM_IOCTL_MODE_ATOMIC, &atom) == 0) {
        return fail("ATOMIC accepted out-of-range width", EINVAL);
    }
    vals[7] = in_range;
    /* Real commit. */
    atom.flags = 0x0200; /* ALLOW_MODESET */
    if (ioctl(fd, DRM_IOCTL_MODE_ATOMIC, &atom) != 0) {
        return fail("ATOMIC commit", errno);
    }
    printf("HW-ATOMIC-OK test=%d commit=%d reject=ok\n", 0, 1);

    munmap(pix, dumb.size);

    /* Native GEM: create in VRAM, map, prime-export to a dma-buf, read the
     * bytes back through the exported descriptor, and import the fd. */
    struct ferrum_gem_create gem;
    memset(&gem, 0, sizeof(gem));
    gem.width = 64;
    gem.height = 32;
    gem.format = 0x34325258;
    if (ioctl(fd, DRM_IOCTL_FERRUM_GEM_CREATE, &gem) != 0) {
        return fail("GEM_CREATE", errno);
    }
    printf("HW-GEM-CREATE-OK handle=%u stride=%u size=%llu\n", gem.handle,
           gem.stride, (unsigned long long)gem.size);

    struct ferrum_gem_info gi;
    memset(&gi, 0, sizeof(gi));
    gi.handle = gem.handle;
    if (ioctl(fd, DRM_IOCTL_FERRUM_GEM_INFO, &gi) != 0 || gi.size != gem.size ||
        gi.refs == 0) {
        return fail("GEM_INFO", errno ? errno : EINVAL);
    }

    struct ferrum_gem_map gm;
    memset(&gm, 0, sizeof(gm));
    gm.handle = gem.handle;
    if (ioctl(fd, DRM_IOCTL_FERRUM_GEM_MAP, &gm) != 0) {
        return fail("GEM_MAP", errno);
    }
    void *gpix = mmap(NULL, gem.size, PROT_READ | PROT_WRITE, MAP_SHARED, fd,
                      gm.offset);
    if (gpix == MAP_FAILED) {
        return fail("mmap gem", errno);
    }
    memset(gpix, 0x5a, gem.size);

    struct drm_prime_handle ph;
    memset(&ph, 0, sizeof(ph));
    ph.handle = gem.handle;
    ph.fd = -1;
    if (ioctl(fd, DRM_IOCTL_PRIME_HANDLE_TO_FD, &ph) != 0 || ph.fd < 0) {
        return fail("PRIME export", errno);
    }
    unsigned char probe = 0;
    if (pread(ph.fd, &probe, 1, 0) != 1 || probe != 0x5a) {
        return fail("dma-buf readback", errno ? errno : EIO);
    }
    struct drm_prime_handle imp;
    memset(&imp, 0, sizeof(imp));
    imp.fd = ph.fd;
    if (ioctl(fd, DRM_IOCTL_PRIME_FD_TO_HANDLE, &imp) != 0 || imp.handle == 0) {
        return fail("PRIME import", errno);
    }
    printf("HW-PRIME-OK export_fd=%d import_handle=%u byte=0x%02x\n", ph.fd,
           imp.handle, probe);

    struct ferrum_gem_destroy gd;
    memset(&gd, 0, sizeof(gd));
    gd.handle = gem.handle;
    if (ioctl(fd, DRM_IOCTL_FERRUM_GEM_DESTROY, &gd) != 0) {
        return fail("GEM_DESTROY", errno);
    }
    munmap(gpix, gem.size);
    close(ph.fd);
    close(fd);
    printf("HW-RESULT-OK\n");
    return 0;
}
