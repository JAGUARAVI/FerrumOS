// FerrumOS EGL/GLES/GBM/KMS probe (Linux ABI, dynamic glibc).
//
// This is the guest half of `make test-egl`.  It uses the real Mesa EGL,
// GLES2 and GBM libraries through the FerrumOS Linux ABI, on top of the
// in-tree virtio-gpu render node:
//
//   1. DRM render-node identity: VERSION, GET_CAP, VIRTGPU_GETPARAM and
//      VIRTGPU_GET_CAPS (the Mesa virgl winsys probe surface).
//   2. Ferrum GEM create/map/info/destroy plus PRIME handle->fd->handle
//      (the bounded GEM object the render node actually exposes).
//   3. EGL surfaceless + GLES2: compile a real vertex/fragment shader, draw
//      a full-screen two-triangle quad, read back a known quadrant pattern.
//   4. GBM device + linear XRGB8888 BO + CPU map + PRIME export on the
//      render node, then an EGL GBM-platform pbuffer render when the GBM
//      platform is available.
//   5. KMS presentation: copy the EGL readback into a card0 dumb buffer and
//      DIRTYFB it, so QMP can prove the pixels on the virtio-gpu scanout.
//
// It prints machine-readable `EGL-PROBE-*` lines and writes PPMs to /disk.
// It does not claim virgl 3D: Mesa here is softpipe (LLVM disabled), and the
// transcript says so.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <unistd.h>

#include <drm/drm.h>
#include <drm/drm_fourcc.h>
#include <drm/drm_mode.h>
#include <drm/virtgpu_drm.h>
#include <xf86drm.h>

#include <EGL/egl.h>
#include <EGL/eglext.h>
#include <GLES2/gl2.h>
#include <gbm.h>

#define W 320
#define H 240

// Ferrum private GEM UAPI (docs/GRAPHICS.md).  These are the bounded
// render-node allocations Mesa's GBM cannot create through the generic dumb
// ioctl alone; the probe exercises both paths.
#define FERRUM_GPU_INFO 0xe0
#define FERRUM_GEM_CREATE 0xe1
#define FERRUM_GEM_INFO 0xe2
#define FERRUM_GEM_MAP 0xe3
#define FERRUM_GEM_DESTROY 0xe4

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
struct ferrum_gpu_info {
    uint32_t abi, flags;
    uint32_t device_features_lo, device_features_hi;
    uint32_t negotiated_lo, negotiated_hi;
    uint32_t capset_count;
    uint32_t capset_id[4], capset_version[4], capset_size[4], capset_hash[4];
    uint32_t display_width, display_height;
    uint32_t max_bo_bytes, live_bos, max_bos, fences_waited, stage;
    int32_t last_error;
    uint64_t last_fence;
    uint32_t verified_handle, reserved;
};

#define FERRUM_IOWR(nr, type) _IOWR('d', nr, type)

static int g_fail;
static unsigned char g_rgba[W * H * 4];

static void fail(const char *what) {
    printf("EGL-PROBE-FAIL %s errno=%d (%s)\n", what, errno, strerror(errno));
    g_fail = 1;
}

static void ok(const char *what) {
    printf("EGL-PROBE-%s OK\n", what);
}

static GLuint compile(GLenum type, const char *src, const char *tag) {
    GLuint s = glCreateShader(type);
    glShaderSource(s, 1, &src, NULL);
    glCompileShader(s);
    GLint good = 0;
    glGetShaderiv(s, GL_COMPILE_STATUS, &good);
    if (!good) {
        char log[1024];
        glGetShaderInfoLog(s, sizeof log, NULL, log);
        printf("EGL-PROBE-SHADER-FAIL %s %s\n", tag, log);
        g_fail = 1;
    }
    return s;
}

static int check_pixel(int x, int y, int r, int g, int b, const char *tag) {
    const unsigned char *p = &g_rgba[(y * W + x) * 4];
    int good = p[0] == r && p[1] == g && p[2] == b;
    printf("EGL-PROBE-%s-PIXEL x=%d y=%d rgba=%d,%d,%d,%d want=%d,%d,%d %s\n",
           tag, x, y, p[0], p[1], p[2], p[3], r, g, b, good ? "OK" : "BAD");
    if (!good)
        g_fail = 1;
    return good;
}

static void write_ppm(const char *path) {
    FILE *f = fopen(path, "wb");
    if (!f) {
        printf("EGL-PROBE-PPM-FAIL path=%s errno=%d\n", path, errno);
        return;
    }
    fprintf(f, "P6\n%d %d\n255\n", W, H);
    for (int y = H - 1; y >= 0; y--)
        for (int x = 0; x < W; x++)
            fwrite(&g_rgba[(y * W + x) * 4], 1, 3, f);
    fclose(f);
    printf("EGL-PROBE-PPM path=%s\n", path);
}

static int render_gles(EGLDisplay dpy, EGLConfig cfg, const char *tag) {
    printf("EGL-PROBE-%s-RENDER-ENTER\n", tag);
    const EGLint pb[] = {EGL_WIDTH, W, EGL_HEIGHT, H, EGL_NONE};
    EGLSurface surf = eglCreatePbufferSurface(dpy, cfg, pb);
    printf("EGL-PROBE-%s-PBUFFER surf=%p egl=0x%x\n", tag, (void *)surf, eglGetError());
    if (surf == EGL_NO_SURFACE) {
        printf("EGL-PROBE-%s-PBUFFER-FAIL egl=0x%x\n", tag, eglGetError());
        g_fail = 1;
        return -1;
    }
    eglBindAPI(EGL_OPENGL_ES_API);
    const EGLint ca[] = {EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE};
    EGLContext ctx = eglCreateContext(dpy, cfg, EGL_NO_CONTEXT, ca);
    printf("EGL-PROBE-%s-CONTEXT ctx=%p egl=0x%x\n", tag, (void *)ctx, eglGetError());
    if (ctx == EGL_NO_CONTEXT) {
        printf("EGL-PROBE-%s-CONTEXT-FAIL egl=0x%x\n", tag, eglGetError());
        g_fail = 1;
        return -1;
    }
    EGLBoolean mc = eglMakeCurrent(dpy, surf, surf, ctx);
    printf("EGL-PROBE-%s-MAKECURRENT %d egl=0x%x\n", tag, (int)mc, eglGetError());
    if (!mc) {
        printf("EGL-PROBE-%s-MAKECURRENT-FAIL egl=0x%x\n", tag, eglGetError());
        g_fail = 1;
        return -1;
    }
    printf("EGL-PROBE-%s-GL vendor=%s renderer=%s version=%s sl=%s\n", tag,
           glGetString(GL_VENDOR), glGetString(GL_RENDERER),
           glGetString(GL_VERSION), glGetString(GL_SHADING_LANGUAGE_VERSION));

    const char *vs =
        "attribute vec2 pos; void main(){gl_Position=vec4(pos,0.0,1.0);}";
    const char *fs =
        "precision mediump float; uniform vec2 res;"
        "void main(){vec2 p=gl_FragCoord.xy/res; vec3 c;"
        "if(p.x<0.5&&p.y<0.5)c=vec3(1,0,0);"
        "else if(p.x>=0.5&&p.y<0.5)c=vec3(0,1,0);"
        "else if(p.x<0.5&&p.y>=0.5)c=vec3(0,0,1);"
        "else c=vec3(1,1,1);"
        "if(abs(p.x-0.5)<0.08&&abs(p.y-0.5)<0.08)c=vec3(1,0,1);"
        "gl_FragColor=vec4(c,1);}";
    GLuint v = compile(GL_VERTEX_SHADER, vs, "VS");
    GLuint f = compile(GL_FRAGMENT_SHADER, fs, "FS");
    GLuint p = glCreateProgram();
    glAttachShader(p, v);
    glAttachShader(p, f);
    glBindAttribLocation(p, 0, "pos");
    glLinkProgram(p);
    GLint good = 0;
    glGetProgramiv(p, GL_LINK_STATUS, &good);
    if (!good) {
        char log[1024];
        glGetProgramInfoLog(p, sizeof log, NULL, log);
        printf("EGL-PROBE-%s-LINK-FAIL %s\n", tag, log);
        g_fail = 1;
    }
    glUseProgram(p);
    glUniform2f(glGetUniformLocation(p, "res"), W, H);
    static const GLfloat verts[] = {-1, -1, 1, -1, -1, 1, 1, 1};
    glVertexAttribPointer(0, 2, GL_FLOAT, GL_FALSE, 0, verts);
    glEnableVertexAttribArray(0);
    glViewport(0, 0, W, H);
    glClearColor(0, 0, 0, 1);
    glClear(GL_COLOR_BUFFER_BIT);
    glDrawArrays(GL_TRIANGLE_STRIP, 0, 4);
    glFinish();
    glReadPixels(0, 0, W, H, GL_RGBA, GL_UNSIGNED_BYTE, g_rgba);
    GLenum err = glGetError();
    if (err != GL_NO_ERROR) {
        printf("EGL-PROBE-%s-GLERROR 0x%x\n", tag, err);
        g_fail = 1;
    }
    check_pixel(20, 20, 255, 0, 0, tag);
    check_pixel(W - 20, 20, 0, 255, 0, tag);
    check_pixel(20, H - 20, 0, 0, 255, tag);
    check_pixel(W - 20, H - 20, 255, 255, 255, tag);
    check_pixel(W / 2, H / 2, 255, 0, 255, tag);

    char path[128];
    snprintf(path, sizeof path, "/disk/egl-%s.ppm", tag);
    write_ppm(path);
    eglMakeCurrent(dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT);
    eglDestroyContext(dpy, ctx);
    eglDestroySurface(dpy, surf);
    return 0;
}

static int kms_present(uint32_t w, uint32_t h, const char *tag) {
    int fd = open("/dev/dri/card0", O_RDWR | O_CLOEXEC);
    if (fd < 0) {
        fail("open card0");
        return -1;
    }
    struct drm_mode_create_dumb dumb;
    memset(&dumb, 0, sizeof dumb);
    dumb.width = w;
    dumb.height = h;
    dumb.bpp = 32;
    if (ioctl(fd, DRM_IOCTL_MODE_CREATE_DUMB, &dumb) < 0) {
        fail("CREATE_DUMB");
        close(fd);
        return -1;
    }
    struct drm_mode_map_dumb map;
    memset(&map, 0, sizeof map);
    map.handle = dumb.handle;
    if (ioctl(fd, DRM_IOCTL_MODE_MAP_DUMB, &map) < 0) {
        fail("MAP_DUMB");
        close(fd);
        return -1;
    }
    uint32_t *px = mmap(NULL, dumb.size, PROT_READ | PROT_WRITE, MAP_SHARED, fd,
                        map.offset);
    if (px == MAP_FAILED) {
        fail("mmap dumb");
        close(fd);
        return -1;
    }
    for (uint32_t y = 0; y < h; y++)
        for (uint32_t x = 0; x < w; x++)
            px[y * (dumb.pitch / 4) + x] = 0xff202020u;
    int ox = (int)(w - W) / 2, oy = (int)(h - H) / 2;
    for (int y = 0; y < H; y++) {
        for (int x = 0; x < W; x++) {
            const unsigned char *p = &g_rgba[((H - 1 - y) * W + x) * 4];
            uint32_t v = ((uint32_t)p[0] << 16) | ((uint32_t)p[1] << 8) | p[2];
            px[(uint32_t)(oy + y) * (dumb.pitch / 4) + (uint32_t)(ox + x)] = v;
        }
    }
    for (int x = -4; x < W + 4; x++) {
        uint32_t c = 0xff00ffffu;
        if (oy - 4 >= 0 && ox + x >= 0 && ox + x < (int)w) {
            px[(uint32_t)(oy - 4) * (dumb.pitch / 4) + (uint32_t)(ox + x)] = c;
            px[(uint32_t)(oy + H + 3) * (dumb.pitch / 4) + (uint32_t)(ox + x)] = c;
        }
    }
    struct drm_mode_fb_dirty_cmd dirty;
    memset(&dirty, 0, sizeof dirty);
    dirty.fb_id = dumb.handle;
    dirty.flags = 0;
    dirty.color = 0;
    dirty.num_clips = 0;
    if (ioctl(fd, DRM_IOCTL_MODE_DIRTYFB, &dirty) < 0) {
        fail("DIRTYFB");
        munmap(px, dumb.size);
        close(fd);
        return -1;
    }
    printf("EGL-PROBE-%s-PRESENT w=%u h=%u x=%d y=%d handle=%u pitch=%u\n", tag, w, h,
           ox, oy, dumb.handle, dumb.pitch);
    munmap(px, dumb.size);
    close(fd);
    return 0;
}

static int gem_roundtrip(int fd) {
    struct ferrum_gem_create c;
    memset(&c, 0, sizeof c);
    c.width = 64;
    c.height = 64;
    c.format = DRM_FORMAT_ARGB8888;
    c.flags = 0; /* input must be zero; usage carries SCANOUT/RENDER */
    c.usage = 3; /* SCANOUT | RENDER, advisory */
    c.modifier = 0;
    if (ioctl(fd, FERRUM_IOWR(FERRUM_GEM_CREATE, struct ferrum_gem_create), &c) < 0) {
        fail("FERRUM_GEM_CREATE");
        return -1;
    }
    printf("EGL-PROBE-GEM handle=%u stride=%u size=%llu\n", c.handle, c.stride,
           (unsigned long long)c.size);
    struct ferrum_gem_info info;
    memset(&info, 0, sizeof info);
    info.handle = c.handle;
    if (ioctl(fd, FERRUM_IOWR(FERRUM_GEM_INFO, struct ferrum_gem_info), &info) < 0) {
        fail("FERRUM_GEM_INFO");
        return -1;
    }
    printf("EGL-PROBE-GEM-INFO w=%u h=%u stride=%u refs=%u size=%llu\n", info.width,
           info.height, info.stride, info.refs, (unsigned long long)info.size);
    struct ferrum_gem_map map;
    memset(&map, 0, sizeof map);
    map.handle = c.handle;
    if (ioctl(fd, FERRUM_IOWR(FERRUM_GEM_MAP, struct ferrum_gem_map), &map) < 0) {
        fail("FERRUM_GEM_MAP");
        return -1;
    }
    void *p = mmap(NULL, (size_t)c.size, PROT_READ | PROT_WRITE, MAP_SHARED, fd,
                   (off_t)map.offset);
    if (p == MAP_FAILED) {
        fail("mmap GEM");
        return -1;
    }
    memset(p, 0x5a, (size_t)c.size);
    munmap(p, (size_t)c.size);
    ok("GEM-MAP");

    struct drm_prime_handle prime;
    memset(&prime, 0, sizeof prime);
    prime.handle = c.handle;
    prime.fd = -1;
    if (ioctl(fd, DRM_IOCTL_PRIME_HANDLE_TO_FD, &prime) < 0) {
        fail("PRIME_HANDLE_TO_FD");
        return -1;
    }
    printf("EGL-PROBE-PRIME-EXPORT fd=%d\n", prime.fd);
    struct drm_prime_handle imp;
    memset(&imp, 0, sizeof imp);
    imp.fd = prime.fd;
    if (ioctl(fd, DRM_IOCTL_PRIME_FD_TO_HANDLE, &imp) < 0) {
        fail("PRIME_FD_TO_HANDLE");
        return -1;
    }
    printf("EGL-PROBE-PRIME-IMPORT handle=%u\n", imp.handle);
    close(prime.fd);
    struct drm_gem_close gc;
    memset(&gc, 0, sizeof gc);
    gc.handle = imp.handle;
    if (ioctl(fd, DRM_IOCTL_GEM_CLOSE, &gc) < 0) {
        fail("GEM_CLOSE import");
        return -1;
    }
    memset(&gc, 0, sizeof gc);
    gc.handle = c.handle;
    if (ioctl(fd, DRM_IOCTL_GEM_CLOSE, &gc) < 0) {
        fail("GEM_CLOSE");
        return -1;
    }
    ok("GEM-PRIME");
    return 0;
}

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    // Force the pure-C softpipe driver: the staged libLLVM is a symbol stub
    // (softpipe never calls it), while llvmpipe would JIT through it.
    setenv("GALLIUM_DRIVER", "softpipe", 1);
    // The guest prefix is /disk, not /.  Mesa/glvnd read these before the
    // first EGL/GBM call; the defaults are also compiled to /disk in the
    // in-tree minimal build, so this is only needed for a host-Mesa stage.
    if (access("/disk/share/glvnd/egl_vendor.d/50_mesa.json", R_OK) == 0)
        setenv("__EGL_VENDOR_LIBRARY_FILENAMES",
               "/disk/share/glvnd/egl_vendor.d/50_mesa.json", 1);
    if (access("/disk/lib/dri", R_OK) == 0)
        setenv("LIBGL_DRIVERS_PATH", "/disk/lib/dri", 1);
    if (access("/disk/lib/gbm", R_OK) == 0)
        setenv("GBM_BACKENDS_PATH", "/disk/lib/gbm", 1);
    printf("EGL-PROBE-START\n");
    int fd = open("/dev/dri/renderD128", O_RDWR | O_CLOEXEC);
    if (fd < 0) {
        fail("open renderD128");
        return 1;
    }
    struct drm_version ver;
    char vname[64] = {0}, vdate[64] = {0}, vdesc[128] = {0};
    memset(&ver, 0, sizeof ver);
    ver.name_len = sizeof vname;
    ver.name = vname;
    ver.date_len = sizeof vdate;
    ver.date = vdate;
    ver.desc_len = sizeof vdesc;
    ver.desc = vdesc;
    if (ioctl(fd, DRM_IOCTL_VERSION, &ver) < 0) {
        fail("DRM VERSION");
        return 1;
    }
    printf("EGL-PROBE-DRM name=%s date=%s desc=%s\n", vname, vdate, vdesc);
    uint64_t cap = 0;
    if (drmGetCap(fd, DRM_CAP_DUMB_BUFFER, &cap) == 0)
        printf("EGL-PROBE-DRM-CAP dumb=%llu\n", (unsigned long long)cap);
    else
        printf("EGL-PROBE-DRM-CAP-FAIL errno=%d\n", errno);

    struct drm_virtgpu_getparam gp;
    uint64_t value = 0;
    memset(&gp, 0, sizeof gp);
    gp.param = VIRTGPU_PARAM_3D_FEATURES;
    gp.value = (uint64_t)(uintptr_t)&value;
    if (ioctl(fd, DRM_IOCTL_VIRTGPU_GETPARAM, &gp) == 0)
        printf("EGL-PROBE-VIRTGPU-3D-FEATURES %llu\n", (unsigned long long)value);
    else
        printf("EGL-PROBE-VIRTGPU-3D-FEATURES-FAIL errno=%d\n", errno);
    memset(&gp, 0, sizeof gp);
    gp.param = VIRTGPU_PARAM_SUPPORTED_CAPSET_IDs;
    gp.value = (uint64_t)(uintptr_t)&value;
    if (ioctl(fd, DRM_IOCTL_VIRTGPU_GETPARAM, &gp) == 0)
        printf("EGL-PROBE-VIRTGPU-CAPSETS 0x%llx\n", (unsigned long long)value);
    else
        printf("EGL-PROBE-VIRTGPU-CAPSETS-FAIL errno=%d\n", errno);

    struct ferrum_gpu_info gi;
    memset(&gi, 0, sizeof gi);
    if (ioctl(fd, FERRUM_IOWR(FERRUM_GPU_INFO, struct ferrum_gpu_info), &gi) == 0) {
        printf("EGL-PROBE-GPU-INFO abi=%u display=%ux%u capset_count=%u virgl_stage=%u\n",
               gi.abi, gi.display_width, gi.display_height, gi.capset_count, gi.stage);
        if (gi.capset_count > 0) {
            struct drm_virtgpu_get_caps caps;
            unsigned char *buf = calloc(1, gi.capset_size[0] ? gi.capset_size[0] : 1);
            memset(&caps, 0, sizeof caps);
            caps.cap_set_id = gi.capset_id[0];
            caps.cap_set_ver = gi.capset_version[0];
            caps.addr = (uint64_t)(uintptr_t)buf;
            caps.size = gi.capset_size[0];
            if (buf && ioctl(fd, DRM_IOCTL_VIRTGPU_GET_CAPS, &caps) == 0)
                printf("EGL-PROBE-VIRTGPU-GET-CAPS id=%u ver=%u size=%u OK\n",
                       caps.cap_set_id, caps.cap_set_ver, caps.size);
            else
                printf("EGL-PROBE-VIRTGPU-GET-CAPS-FAIL errno=%d\n", errno);
            free(buf);
        }
    } else {
        printf("EGL-PROBE-GPU-INFO-FAIL errno=%d\n", errno);
    }
    gem_roundtrip(fd);

    PFNEGLGETPLATFORMDISPLAYEXTPROC getpd =
        (PFNEGLGETPLATFORMDISPLAYEXTPROC)eglGetProcAddress("eglGetPlatformDisplayEXT");
    if (!getpd) {
        fail("eglGetPlatformDisplayEXT");
        return 1;
    }
    printf("EGL-PROBE-EGL-BEFORE\n");
    EGLDisplay dpy = getpd(EGL_PLATFORM_SURFACELESS_MESA, EGL_DEFAULT_DISPLAY, NULL);
    EGLint maj = 0, min = 0;
    if (dpy == EGL_NO_DISPLAY || !eglInitialize(dpy, &maj, &min)) {
        printf("EGL-PROBE-SURFACELESS-INIT-FAIL egl=0x%x\n", eglGetError());
        return 1;
    }
    printf("EGL-PROBE-EGL version=%d.%d vendor=%s versionstr=%s apis=%s\n", maj, min,
           eglQueryString(dpy, EGL_VENDOR), eglQueryString(dpy, EGL_VERSION),
           eglQueryString(dpy, EGL_CLIENT_APIS));
    const char *ext = eglQueryString(dpy, EGL_EXTENSIONS);
    printf("EGL-PROBE-EGL-PLATFORMS %s\n", ext ? ext : "");
    const EGLint cfga[] = {EGL_SURFACE_TYPE, EGL_PBUFFER_BIT, EGL_RENDERABLE_TYPE,
                           EGL_OPENGL_ES2_BIT, EGL_RED_SIZE, 8, EGL_GREEN_SIZE, 8,
                           EGL_BLUE_SIZE, 8, EGL_ALPHA_SIZE, 8, EGL_NONE};
    EGLConfig cfg;
    EGLint n = 0;
    if (!eglChooseConfig(dpy, cfga, &cfg, 1, &n) || n < 1) {
        printf("EGL-PROBE-CONFIG-FAIL egl=0x%x n=%d\n", eglGetError(), n);
        return 1;
    }
    printf("EGL-PROBE-CONFIG n=%d\n", n);
    printf("EGL-PROBE-RENDER-CALL\n");
    render_gles(dpy, cfg, "SURFACELESS");
    if (kms_present(gi.display_width ? gi.display_width : 1280, gi.display_height ? gi.display_height : 800, "KMS") == 0)
        ok("KMS-PRESENT");

    /* GBM on the render node.  The kernel now permits dumb create/map on a
     * render node, matching Linux, so kms_swrast can allocate CPU-visible
     * linear BOs. */
    struct gbm_device *gbm = gbm_create_device(fd);
    if (gbm) {
        printf("EGL-PROBE-GBM-DEVICE backend=%s\n", gbm_device_get_backend_name(gbm));
        printf("EGL-PROBE-GBM-BO-BEFORE\n");
        struct gbm_bo *bo = gbm_bo_create(gbm, 256, 256, GBM_FORMAT_XRGB8888,
                                          GBM_BO_USE_LINEAR | GBM_BO_USE_SCANOUT | GBM_BO_USE_WRITE);
        printf("EGL-PROBE-GBM-BO-AFTER %p\n", (void *)bo);
        if (bo) {
            uint32_t stride = 0;
            void *mapdata = NULL;
            printf("EGL-PROBE-GBM-MAP-BEFORE\n");
            void *p = gbm_bo_map(bo, 0, 0, 256, 256, GBM_BO_TRANSFER_WRITE, &stride,
                                 &mapdata);
            printf("EGL-PROBE-GBM-MAP-AFTER %p stride=%u\n", p, stride);
            if (p) {
                for (unsigned y = 0; y < 256; y++)
                    for (unsigned x = 0; x < 256; x++) {
                        unsigned char *q = (unsigned char *)p + y * stride + x * 4;
                        q[0] = (unsigned char)x;
                        q[1] = (unsigned char)y;
                        q[2] = 0x40;
                        q[3] = 0;
                    }
                gbm_bo_unmap(bo, mapdata);
                printf("EGL-PROBE-GBM-BO map=OK stride=%u\n", stride);
                ok("GBM-BO");
            } else {
                printf("EGL-PROBE-GBM-BO-MAP-FAIL errno=%d\n", errno);
            }
            int dfd = gbm_bo_get_fd(bo);
            if (dfd >= 0) {
                printf("EGL-PROBE-GBM-PRIME fd=%d\n", dfd);
                close(dfd);
                ok("GBM-PRIME");
            } else {
                printf("EGL-PROBE-GBM-PRIME-FAIL errno=%d\n", errno);
            }
            gbm_bo_destroy(bo);
        } else {
            printf("EGL-PROBE-GBM-BO-FAIL errno=%d\n", errno);
        }
    } else {
        printf("EGL-PROBE-GBM-DEVICE-FAIL errno=%d\n", errno);
    }

    if (gbm) {
        EGLDisplay gd = getpd(EGL_PLATFORM_GBM_KHR, (void *)gbm, NULL);
        EGLint gmaj = 0, gmin = 0;
        if (gd != EGL_NO_DISPLAY && eglInitialize(gd, &gmaj, &gmin)) {
            printf("EGL-PROBE-GBM-EGL version=%d.%d vendor=%s\n", gmaj, gmin,
                   eglQueryString(gd, EGL_VENDOR));
            EGLConfig gc;
            EGLint gn = 0;
            if (eglChooseConfig(gd, cfga, &gc, 1, &gn) && gn > 0)
                render_gles(gd, gc, "GBM");
            else
                printf("EGL-PROBE-GBM-CONFIG-FAIL egl=0x%x\n", eglGetError());
        } else {
            printf("EGL-PROBE-GBM-EGL-INIT-FAIL egl=0x%x\n", eglGetError());
        }
    }

    close(fd);
    printf("EGL-PROBE-%s\n", g_fail ? "FAIL" : "PASS");
    return g_fail ? 1 : 0;
}
