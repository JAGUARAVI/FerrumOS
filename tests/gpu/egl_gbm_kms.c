// FerrumOS EGL/GBM -> KMS probe (Linux ABI, dynamic glibc).
//
// The guest half of `make test-egl-gbm`.  This is the full Linux window-system
// path rather than an offscreen readback:
//
//   1. open the virtio-gpu render node and query Ferrum's GPU info;
//   2. gbm_create_device(renderD128), a full-display GBM surface and a real
//      EGL window surface on the Mesa `virtio_gpu_dri.so` (virgl) driver;
//   3. compile a GLES2 shader, draw an asymmetric four-quadrant pattern plus
//      a magenta centre, swap buffers and read the rendered pixels back;
//   4. lock the GBM front buffer, verify its CPU mapping, then register it as
//      a KMS framebuffer with drmModeAddFB2;
//   5. drmModeSetCrtc + drmModePageFlip on card0.  The kernel's ADDFB2 path
//      turns the virgl host texture into scanout 0 directly (no dumb-buffer
//      copy) and RESOURCE_FLUSH asks QEMU to update the GL scanout.  QEMU
//      8.2's egl-headless cannot QMP-capture a GL-texture scanout, so the
//      harness proves the binding with GETFB/GETCRTC/GETPLANE plus the QEMU
//      `virtio_gpu_cmd_set_scanout`/`res_flush` trace and records the exact
//      `no surface` QMP error.
//
// It prints machine-readable `EGL-GBM-*` lines.  The gate rejects a softpipe
// renderer and checks the submit counter, KMS object ids and trace.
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
#include <xf86drmMode.h>

#include <EGL/egl.h>
#include <EGL/eglext.h>
#include <GLES2/gl2.h>
#include <gbm.h>

#define FERRUM_GPU_INFO 0xe0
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

static int failures;
static int W, H;
static unsigned char *rgba;

static void fail(const char *what, int err)
{
    printf("EGL-GBM-FAIL %s errno=%d (%s)\n", what, err,
           err ? strerror(err) : "ok");
    failures++;
}

static int gpu_info(int fd, struct ferrum_gpu_info *out)
{
    struct ferrum_gpu_info info;
    memset(&info, 0, sizeof(info));
    if (ioctl(fd, FERRUM_IOWR(FERRUM_GPU_INFO, struct ferrum_gpu_info), &info) != 0)
        return -1;
    *out = info;
    return 0;
}

static GLuint compile(GLenum type, const char *src, const char *tag)
{
    GLuint s = glCreateShader(type);
    glShaderSource(s, 1, &src, NULL);
    glCompileShader(s);
    GLint ok = 0;
    glGetShaderiv(s, GL_COMPILE_STATUS, &ok);
    if (!ok) {
        char log[2048];
        glGetShaderInfoLog(s, sizeof(log), NULL, log);
        printf("EGL-GBM-SHADER-FAIL %s %s\n", tag, log);
        failures++;
    }
    return s;
}

static int expect_rgba(const unsigned char *p, int r, int g, int b, int a,
                       const char *tag)
{
    int good = p[0] == r && p[1] == g && p[2] == b && (a < 0 || p[3] == (unsigned)a);
    printf("EGL-GBM-%s rgba=%d,%d,%d,%d want=%d,%d,%d,%d %s\n", tag, p[0], p[1],
           p[2], p[3], r, g, b, a < 0 ? 255 : a, good ? "OK" : "BAD");
    if (!good)
        failures++;
    return good;
}

// The GBM front-buffer CPU map is the virgl winsys staging copy, not
// necessarily a DRM-fourcc-ordered scanout image.  Compare it against the
// GL_RGBA glReadPixels buffer instead of assuming BGRX, and classify the
// actual layout when it is not byte-identical.  KMS scans out the host
// texture itself, so the QMP capture below is the scanout pixel proof.
static void check_front_map(const unsigned char *map, uint32_t stride)
{
    if (stride < (uint32_t)W * 4) {
        printf("EGL-GBM-FRONT-STRIDE too-small=%u want>=%u\n", stride, W * 4);
        failures++;
        return;
    }
    int exact = 1;
    for (int y = 0; y < H && exact; y++) {
        if (memcmp(map + (size_t)y * stride, rgba + (size_t)y * W * 4,
                   (size_t)W * 4) != 0) {
            exact = 0;
        }
    }
    if (exact) {
        printf("EGL-GBM-FRONT-MATCH layout=rgba-bottom-up bytes=%u\n",
               (unsigned)(stride * H));
        return;
    }

    static const struct { int rgb, bottom_up; const char *name; } modes[] = {
        {1, 1, "rgba-bottom-up"}, {1, 0, "rgba-top-down"},
        {0, 1, "bgra-bottom-up"}, {0, 0, "bgra-top-down"},
    };
    static const int want[5][3] = {{255, 0, 0}, {0, 255, 0}, {0, 0, 255},
                                   {255, 255, 255}, {255, 0, 255}};
    int chosen = -1;
    for (unsigned m = 0; m < sizeof(modes) / sizeof(modes[0]); m++) {
        int ok = 1;
        for (int i = 0; i < 5 && ok; i++) {
            int x = i < 4 ? (i & 1 ? W - 20 : 20) : W / 2;
            int y = i < 4 ? (i & 2 ? H - 20 : 20) : H / 2;
            int row = modes[m].bottom_up ? y : H - 1 - y;
            const unsigned char *p = map + (size_t)row * stride + (size_t)x * 4;
            int r = modes[m].rgb ? p[0] : p[2];
            int g = p[1];
            int b = modes[m].rgb ? p[2] : p[0];
            if (r != want[i][0] || g != want[i][1] || b != want[i][2])
                ok = 0;
        }
        if (ok)
            chosen = (int)m;
    }
    if (chosen < 0) {
        printf("EGL-GBM-FRONT-LAYOUT unknown\n");
        failures++;
        return;
    }
    printf("EGL-GBM-FRONT-MATCH layout=%s bytes=%u\n", modes[chosen].name,
           (unsigned)(stride * H));
}

static void check_readback(void)
{
    expect_rgba(&rgba[(20 * W + 20) * 4], 255, 0, 0, 255, "PIXEL-BL-RED");
    expect_rgba(&rgba[(20 * W + (W - 20)) * 4], 0, 255, 0, 255, "PIXEL-BR-GREEN");
    expect_rgba(&rgba[((H - 20) * W + 20) * 4], 0, 0, 255, 255, "PIXEL-TL-BLUE");
    expect_rgba(&rgba[((H - 20) * W + (W - 20)) * 4], 255, 255, 255, 255,
                "PIXEL-TR-WHITE");
    expect_rgba(&rgba[((H / 2) * W + W / 2) * 4], 255, 0, 255, 255, "PIXEL-CENTRE");
}

static int render_window(EGLDisplay dpy, EGLConfig cfg, struct gbm_surface *gsurf,
                         EGLSurface *out_surf, int *out_major, int *out_minor)
{
    EGLSurface surf = eglCreateWindowSurface(dpy, cfg, (EGLNativeWindowType)gsurf, NULL);
    if (surf == EGL_NO_SURFACE) {
        printf("EGL-GBM-WINDOW-FAIL egl=0x%x\n", eglGetError());
        return -1;
    }
    if (!eglBindAPI(EGL_OPENGL_ES_API)) {
        printf("EGL-GBM-BINDAPI-FAIL egl=0x%x\n", eglGetError());
        return -1;
    }
    const EGLint ca[] = {EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE};
    EGLContext ctx = eglCreateContext(dpy, cfg, EGL_NO_CONTEXT, ca);
    if (ctx == EGL_NO_CONTEXT) {
        printf("EGL-GBM-CONTEXT-FAIL egl=0x%x\n", eglGetError());
        return -1;
    }
    if (!eglMakeCurrent(dpy, surf, surf, ctx)) {
        printf("EGL-GBM-MAKECURRENT-FAIL egl=0x%x\n", eglGetError());
        return -1;
    }
    *out_major = 0;
    eglQuerySurface(dpy, surf, EGL_WIDTH, out_major);
    eglQuerySurface(dpy, surf, EGL_HEIGHT, out_minor);
    printf("EGL-GBM-SURFACE window %dx%d\n", *out_major, *out_minor);
    printf("EGL-GBM-GL vendor=%s renderer=%s version=%s sl=%s\n",
           glGetString(GL_VENDOR), glGetString(GL_RENDERER),
           glGetString(GL_VERSION), glGetString(GL_SHADING_LANGUAGE_VERSION));
    if (!glGetString(GL_RENDERER) ||
        strncmp((const char *)glGetString(GL_RENDERER), "virgl", 5) != 0) {
        printf("EGL-GBM-NOT-VIRGL renderer=%s\n",
               glGetString(GL_RENDERER) ? (const char *)glGetString(GL_RENDERER)
                                        : "(null)");
        failures++;
    }
    if (glGetString(GL_RENDERER) &&
        strstr((const char *)glGetString(GL_RENDERER), "softpipe")) {
        printf("EGL-GBM-SOFTWARE-RENDERER renderer=%s\n",
               (const char *)glGetString(GL_RENDERER));
        failures++;
    }

    const char *vs =
        "attribute vec2 pos; void main(){gl_Position=vec4(pos,0.0,1.0);}";
    const char *fs =
        "precision mediump float; uniform vec2 res;"
        "void main(){vec2 p=gl_FragCoord.xy/res; vec3 c;"
        "if(p.x<0.5&&p.y<0.5)c=vec3(1,0,0);"       // GL bottom-left
        "else if(p.x>=0.5&&p.y<0.5)c=vec3(0,1,0);"  // GL bottom-right
        "else if(p.x<0.5&&p.y>=0.5)c=vec3(0,0,1);"  // GL top-left
        "else c=vec3(1,1,1);"                        // GL top-right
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
        char log[2048];
        glGetProgramInfoLog(p, sizeof(log), NULL, log);
        printf("EGL-GBM-LINK-FAIL %s\n", log);
        failures++;
        return -1;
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
    // A few extra draws make Mesa submit more than one resource batch.
    for (int i = 0; i < 4; i++) {
        glClearColor(0.0f, 0.0f, (float)(i & 1), 1.0f);
        glClear(GL_COLOR_BUFFER_BIT);
        glDrawArrays(GL_TRIANGLE_STRIP, 0, 4);
    }
    glFinish();
    glReadPixels(0, 0, W, H, GL_RGBA, GL_UNSIGNED_BYTE, rgba);
    GLenum err = glGetError();
    if (err != GL_NO_ERROR) {
        printf("EGL-GBM-GLERROR 0x%x\n", err);
        failures++;
    }
    check_readback();
    if (!eglSwapBuffers(dpy, surf)) {
        printf("EGL-GBM-SWAP-FAIL egl=0x%x\n", eglGetError());
        failures++;
        return -1;
    }
    *out_surf = surf;
    return ctx == EGL_NO_CONTEXT ? -1 : 0;
}

int main(void)
{
    setvbuf(stdout, NULL, _IONBF, 0);
    setenv("GALLIUM_DRIVER", "virgl", 1);
    setenv("MESA_LOADER_DRIVER_OVERRIDE", "virtio_gpu", 1);
    setenv("LIBGL_DRIVERS_PATH", "/disk/lib/dri", 1);
    setenv("GBM_BACKENDS_PATH", "/disk/lib/gbm", 1);
    setenv("__EGL_VENDOR_LIBRARY_FILENAMES",
           "/disk/share/glvnd/egl_vendor.d/50_mesa.json", 1);
    printf("EGL-GBM-START\n");

    int fd = open("/dev/dri/renderD128", O_RDWR | O_CLOEXEC);
    if (fd < 0) {
        fail("open renderD128", errno);
        printf("EGL-GBM-FAILED\n");
        return 1;
    }
    struct ferrum_gpu_info before, after;
    if (gpu_info(fd, &before) != 0) {
        fail("FERRUM_GPU_INFO before", errno);
        printf("EGL-GBM-FAILED\n");
        return 1;
    }
    W = (int)before.display_width;
    H = (int)before.display_height;
    if (W < 16 || H < 16) {
        fail("display geometry", EINVAL);
        printf("EGL-GBM-FAILED\n");
        return 1;
    }
    printf("EGL-GBM-GPU-INFO display=%dx%d capsets=%u fences=%u\n", W, H,
           before.capset_count, before.fences_waited);
    rgba = malloc((size_t)W * H * 4);
    if (!rgba) {
        fail("rgba malloc", ENOMEM);
        printf("EGL-GBM-FAILED\n");
        return 1;
    }

    struct gbm_device *gbm = gbm_create_device(fd);
    if (!gbm) {
        fail("gbm_create_device", errno);
        printf("EGL-GBM-FAILED\n");
        return 1;
    }
    printf("EGL-GBM-DEVICE backend=%s\n", gbm_device_get_backend_name(gbm));
    struct gbm_surface *gsurf =
        gbm_surface_create(gbm, W, H, GBM_FORMAT_XRGB8888, GBM_BO_USE_RENDERING);
    if (!gsurf) {
        fail("gbm_surface_create", errno);
        printf("EGL-GBM-FAILED\n");
        return 1;
    }
    PFNEGLGETPLATFORMDISPLAYEXTPROC getpd =
        (PFNEGLGETPLATFORMDISPLAYEXTPROC)eglGetProcAddress("eglGetPlatformDisplayEXT");
    if (!getpd) {
        fail("eglGetPlatformDisplayEXT", 0);
        printf("EGL-GBM-FAILED\n");
        return 1;
    }
    EGLDisplay dpy = getpd(EGL_PLATFORM_GBM_KHR, (void *)gbm, NULL);
    EGLint maj = 0, min = 0;
    if (dpy == EGL_NO_DISPLAY || !eglInitialize(dpy, &maj, &min)) {
        printf("EGL-GBM-EGL-INIT-FAIL egl=0x%x\n", eglGetError());
        failures++;
        printf("EGL-GBM-FAILED\n");
        return 1;
    }
    printf("EGL-GBM-EGL version=%d.%d vendor=%s\n", maj, min,
           eglQueryString(dpy, EGL_VENDOR));
    const EGLint cfga[] = {EGL_SURFACE_TYPE, EGL_WINDOW_BIT,
                           EGL_RENDERABLE_TYPE, EGL_OPENGL_ES2_BIT,
                           EGL_RED_SIZE, 8, EGL_GREEN_SIZE, 8,
                           EGL_BLUE_SIZE, 8, EGL_ALPHA_SIZE, 8,
                           EGL_NONE};
    EGLConfig cfg;
    EGLint n = 0;
    if (!eglChooseConfig(dpy, cfga, &cfg, 1, &n) || n < 1) {
        printf("EGL-GBM-CONFIG-FAIL egl=0x%x n=%d\n", eglGetError(), n);
        failures++;
        printf("EGL-GBM-FAILED\n");
        return 1;
    }
    printf("EGL-GBM-CONFIG window n=%d\n", n);
    EGLSurface surf = EGL_NO_SURFACE;
    int sw = 0, sh = 0;
    if (render_window(dpy, cfg, gsurf, &surf, &sw, &sh) != 0 || failures) {
        printf("EGL-GBM-FAILED\n");
        return 1;
    }
    if (sw != W || sh != H) {
        printf("EGL-GBM-SIZE-MISMATCH surface=%dx%d display=%dx%d\n", sw, sh, W, H);
        failures++;
    }

    // Lock the real EGL front buffer (not a synthetic CPU buffer) and check
    // its mapped contents through the GBM/virgl transfer path.
    struct gbm_bo *bo = gbm_surface_lock_front_buffer(gsurf);
    if (!bo) {
        fail("gbm_surface_lock_front_buffer", errno);
        printf("EGL-GBM-FAILED\n");
        return 1;
    }
    uint32_t stride = 0;
    void *map_data = NULL;
    void *map = gbm_bo_map(bo, 0, 0, W, H, GBM_BO_TRANSFER_READ, &stride, &map_data);
    if (!map) {
        fail("gbm_bo_map(front)", errno);
        printf("EGL-GBM-FAILED\n");
        return 1;
    }
    printf("EGL-GBM-FRONT handle=%u stride=%u format=0x%x fd=%d\n",
           gbm_bo_get_handle(bo).u32, stride, gbm_bo_get_format(bo),
           gbm_bo_get_fd(bo));
    check_front_map(map, stride);
    gbm_bo_unmap(bo, map_data);
    // Independent PRIME export/mmap check: the compositor imports Xwayland
    // buffers this way.  The mapping must contain the rendered pixels, not
    // stale zero pages.  (Kernel export issues TRANSFER_FROM_HOST_3D first.)
    int pfd = gbm_bo_get_fd(bo);
    if (pfd >= 0) {
        size_t plen = (size_t)stride * H;
        uint8_t *pm = mmap(NULL, plen, PROT_READ, MAP_SHARED, pfd, 0);
        if (pm == MAP_FAILED) {
            printf("EGL-GBM-PRIME-MMAP-FAIL errno=%d\n", errno);
            failures++;
        } else {
            uint32_t tl = *(uint32_t *)(pm + 0);
            uint32_t tr = *(uint32_t *)(pm + (size_t)(W - 1) * 4);
            uint32_t bl = *(uint32_t *)(pm + (size_t)(H - 1) * stride);
            printf("EGL-GBM-PRIME tl=0x%08x tr=0x%08x bl=0x%08x\n",
                   tl, tr, bl);
            // The front map is BGRA in memory; on little-endian the u32 is
            // 0xAARRGGBB.  Blue top-left, white top-right, red bottom-left.
            if (tl != 0xff0000ff || tr != 0xffffffff || bl != 0xffff0000) {
                printf("EGL-GBM-PRIME-BAD pixels\n");
                failures++;
            }
            munmap(pm, plen);
        }
        close(pfd);
    } else {
        printf("EGL-GBM-PRIME-FD-FAIL errno=%d\n", errno);
        failures++;
    }
    if (failures) {
        printf("EGL-GBM-FAILED\n");
        return 1;
    }

    // Standard KMS registration and modeset on card0.  The GEM handle is
    // owned by the same process (Ferrum tags objects by tgid), so ADDFB2 can
    // reference the render-node resource without an extra PRIME import.
    int card = open("/dev/dri/card0", O_RDWR | O_CLOEXEC);
    if (card < 0) {
        fail("open card0", errno);
        printf("EGL-GBM-FAILED\n");
        return 1;
    }
    drmModeRes *res = drmModeGetResources(card);
    if (!res || res->count_connectors < 1 || res->count_crtcs < 1) {
        fail("drmModeGetResources", errno);
        printf("EGL-GBM-FAILED\n");
        return 1;
    }
    drmModeConnector *conn = drmModeGetConnector(card, res->connectors[0]);
    if (!conn || conn->count_modes < 1 || conn->connection != DRM_MODE_CONNECTED) {
        fail("drmModeGetConnector", errno);
        printf("EGL-GBM-FAILED\n");
        return 1;
    }
    drmModeModeInfo mode = conn->modes[0];
    uint32_t crtc = res->crtcs[0];
    if (conn->encoder_id) {
        drmModeEncoder *enc = drmModeGetEncoder(card, conn->encoder_id);
        if (enc) {
            if (enc->crtc_id)
                crtc = enc->crtc_id;
            drmModeFreeEncoder(enc);
        }
    }
    printf("EGL-GBM-KMS connector=%u crtc=%u mode=%dx%d \"%s\"\n",
           conn->connector_id, crtc, mode.hdisplay, mode.vdisplay, mode.name);
    if ((int)mode.hdisplay != W || (int)mode.vdisplay != H) {
        printf("EGL-GBM-MODE-MISMATCH mode=%dx%d display=%dx%d\n",
               mode.hdisplay, mode.vdisplay, W, H);
        failures++;
    }
    uint32_t handle = gbm_bo_get_handle(bo).u32;
    uint32_t pitch = gbm_bo_get_stride(bo);
    struct drm_virtgpu_resource_info rinfo;
    memset(&rinfo, 0, sizeof(rinfo));
    rinfo.bo_handle = handle;
    uint32_t res_id = 0;
    if (ioctl(fd, DRM_IOCTL_VIRTGPU_RESOURCE_INFO, &rinfo) == 0) {
        res_id = rinfo.res_handle;
        printf("EGL-GBM-RESOURCE handle=%u res=%u size=%u\n", handle, res_id,
               rinfo.size);
    } else {
        printf("EGL-GBM-RESOURCE-FAIL errno=%d\n", errno);
        failures++;
    }
    uint32_t handles[4] = {handle, 0, 0, 0};
    uint32_t pitches[4] = {pitch, 0, 0, 0};
    uint32_t offsets[4] = {0, 0, 0, 0};
    uint32_t fb_id = 0;
    if (drmModeAddFB2(card, W, H, DRM_FORMAT_XRGB8888, handles, pitches, offsets,
                      &fb_id, 0) != 0) {
        fail("drmModeAddFB2", errno);
        printf("EGL-GBM-FAILED\n");
        return 1;
    }
    printf("EGL-GBM-ADDFB2 fb=%u handle=%u pitch=%u\n", fb_id, handle, pitch);
    drmModeFB *fbinfo = drmModeGetFB(card, fb_id);
    if (!fbinfo) {
        fail("drmModeGetFB", errno);
        printf("EGL-GBM-FAILED\n");
        return 1;
    }
    printf("EGL-GBM-GETFB fb=%u handle=%u %ux%u pitch=%u bpp=%u depth=%u\n",
           fbinfo->fb_id, fbinfo->handle, fbinfo->width, fbinfo->height,
           fbinfo->pitch, fbinfo->bpp, fbinfo->depth);
    if (fbinfo->fb_id != fb_id || fbinfo->handle != handle ||
        fbinfo->width != (uint32_t)W || fbinfo->height != (uint32_t)H ||
        fbinfo->pitch != pitch || fbinfo->bpp != 32 || fbinfo->depth != 24)
        failures++;
    drmModeFreeFB(fbinfo);
    if (drmModeSetCrtc(card, crtc, fb_id, 0, 0, &conn->connector_id, 1, &mode) != 0) {
        fail("drmModeSetCrtc", errno);
        printf("EGL-GBM-FAILED\n");
        return 1;
    }
    if (drmModePageFlip(card, crtc, fb_id, 0, NULL) != 0) {
        fail("drmModePageFlip", errno);
        printf("EGL-GBM-FAILED\n");
        return 1;
    }
    // The live CRTC/plane binding must report the ADDFB2 object id, not the
    // GEM handle that backs it.  Print it unconditionally so a mismatch is
    // visible in the transcript even while the old handle-as-fb contract is
    // still accepted on input.
    drmModeCrtc *live = drmModeGetCrtc(card, crtc);
    if (live) {
        printf("EGL-GBM-GETCRTC fb=%u want=%u mode=%dx%d enabled=%d\n",
               live->buffer_id, fb_id, live->mode.hdisplay, live->mode.vdisplay,
               live->mode_valid);
        drmModeFreeCrtc(live);
    } else {
        fail("drmModeGetCrtc", errno);
    }
    drmModePlaneRes *pres = drmModeGetPlaneResources(card);
    if (pres && pres->count_planes > 0) {
        drmModePlane *plane = drmModeGetPlane(card, pres->planes[0]);
        if (plane) {
            printf("EGL-GBM-GETPLANE plane=%u crtc=%u fb=%u want=%u formats=%u\n",
                   plane->plane_id, plane->crtc_id, plane->fb_id, fb_id,
                   plane->count_formats);
            drmModeFreePlane(plane);
        }
        drmModeFreePlaneResources(pres);
    } else if (pres) {
        drmModeFreePlaneResources(pres);
    }
    printf("EGL-GBM-KMS-PRESENT w=%d h=%d fb=%u handle=%u crtc=%u\n", W, H, fb_id,
           handle, crtc);
    printf("EGL-GBM-DIRECT-SCANOUT fb=%u res=%u\n", fb_id, res_id);
    // QEMU 8.2's egl-headless keeps any virtio-gpu-gl scanout in
    // SCANOUT_TEXTURE (the virgl SET_SCANOUT path always calls
    // dpy_gl_scanout_texture), so QMP screendump reports "no surface".
    // Keep the direct binding live for the harness trace/capture window
    // instead of pretending a guest-memory copy is the direct path.
    printf("EGL-GBM-PRESENT-HOLD seconds=15\n");
    sleep(15);

    if (gpu_info(fd, &after) != 0) {
        fail("FERRUM_GPU_INFO after", errno);
    } else {
        printf("EGL-GBM-GPU-INFO after fences=%u stage=%u\n", after.fences_waited,
               after.stage);
        if (after.fences_waited <= before.fences_waited) {
            printf("EGL-GBM-NO-EXECBUFFER before=%u after=%u\n",
                   before.fences_waited, after.fences_waited);
            failures++;
        }
    }
    printf("EGL-GBM-HOLD-DONE\n");
    if (drmModeRmFB(card, fb_id) != 0)
        fail("drmModeRmFB", errno);
    gbm_surface_release_buffer(gsurf, bo);
    drmModeFreeConnector(conn);
    drmModeFreeResources(res);
    close(card);
    eglMakeCurrent(dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT);
    eglDestroySurface(dpy, surf);
    eglTerminate(dpy);
    gbm_surface_destroy(gsurf);
    gbm_device_destroy(gbm);
    close(fd);
    printf("EGL-GBM-%s\n", failures ? "FAILED" : "PASS");
    return failures ? 1 : 0;
}
