// FerrumOS virgl EGL/GLES2 probe (Linux ABI, dynamic glibc).
//
// This is the guest half of `make test-virgl`.  It does not force softpipe:
// it opens the virtio-gpu render node, validates the Linux virtgpu UAPI and
// libdrm device topology, then loads the real Mesa `virtio_gpu_dri.so` (the
// virgl gallium driver) through EGL/GBM, compiles a GLES2 shader, draws a
// known quad and reads the host-rendered pixels back from the virgl resource.
//
// The probe prints machine-readable `VIRGL-*` lines.  The gate rejects a
// softpipe renderer and requires the GPU-info submit counter to advance, so a
// stray guest software fallback cannot pass as virgl.
#define _GNU_SOURCE
#include <dirent.h>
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

#include <drm/drm.h>
#include <drm/drm_fourcc.h>
#include <drm/virtgpu_drm.h>
#include <xf86drm.h>

#include <EGL/egl.h>
#include <EGL/eglext.h>
#include <GLES2/gl2.h>
#include <gbm.h>

#define W 320
#define H 240

// Ferrum private GPU info ioctl (docs/GRAPHICS.md).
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
static unsigned char rgba[W * H * 4];

static void fail(const char *what, int err)
{
    fprintf(stderr, "VIRGL-FAIL %s errno=%d (%s)\n", what, err,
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

static int compile(GLenum type, const char *src, const char *tag)
{
    GLuint s = glCreateShader(type);
    glShaderSource(s, 1, &src, NULL);
    glCompileShader(s);
    GLint ok = 0;
    glGetShaderiv(s, GL_COMPILE_STATUS, &ok);
    if (!ok) {
        char log[2048];
        glGetShaderInfoLog(s, sizeof(log), NULL, log);
        printf("VIRGL-SHADER-FAIL %s %s\n", tag, log);
        failures++;
    }
    return (int)s;
}

static void check_pixel(int x, int y, int r, int g, int b)
{
    const unsigned char *p = &rgba[(y * W + x) * 4];
    int good = p[0] == r && p[1] == g && p[2] == b && p[3] == 255;
    printf("VIRGL-PIXEL x=%d y=%d rgba=%d,%d,%d,%d want=%d,%d,%d %s\n",
           x, y, p[0], p[1], p[2], p[3], r, g, b, good ? "OK" : "BAD");
    if (!good)
        failures++;
}

static int render_gles(EGLDisplay dpy, EGLConfig cfg, struct gbm_device *gbm,
                       const char *tag)
{
    const EGLint pb[] = {EGL_WIDTH, W, EGL_HEIGHT, H, EGL_NONE};
    EGLSurface surf = eglCreatePbufferSurface(dpy, cfg, pb);
    struct gbm_surface *gsurf = NULL;
    if (surf == EGL_NO_SURFACE && gbm) {
        printf("VIRGL-%s-PBUFFER-FAIL egl=0x%x, trying GBM window\n",
               tag, eglGetError());
        gsurf = gbm_surface_create(gbm, W, H, GBM_FORMAT_XRGB8888,
                                   GBM_BO_USE_RENDERING);
        if (gsurf)
            surf = eglCreateWindowSurface(dpy, cfg,
                                          (EGLNativeWindowType)gsurf, NULL);
        if (surf == EGL_NO_SURFACE)
            printf("VIRGL-%s-WINDOW-FAIL egl=0x%x gbm=%p\n", tag,
                   eglGetError(), (void *)gsurf);
    }
    if (surf == EGL_NO_SURFACE) {
        printf("VIRGL-%s-SURFACE-FAIL egl=0x%x\n", tag, eglGetError());
        failures++;
        if (gsurf)
            gbm_surface_destroy(gsurf);
        return -1;
    }
    printf("VIRGL-%s-SURFACE %s\n", tag, gsurf ? "gbm-window" : "pbuffer");

    if (!eglBindAPI(EGL_OPENGL_ES_API)) {
        printf("VIRGL-%s-BINDAPI-FAIL egl=0x%x\n", tag, eglGetError());
        failures++;
        return -1;
    }
    const EGLint ca[] = {EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE};
    EGLContext ctx = eglCreateContext(dpy, cfg, EGL_NO_CONTEXT, ca);
    if (ctx == EGL_NO_CONTEXT) {
        printf("VIRGL-%s-CONTEXT-FAIL egl=0x%x\n", tag, eglGetError());
        failures++;
        return -1;
    }
    if (!eglMakeCurrent(dpy, surf, surf, ctx)) {
        printf("VIRGL-%s-MAKECURRENT-FAIL egl=0x%x\n", tag, eglGetError());
        failures++;
        return -1;
    }
    const char *vendor = (const char *)glGetString(GL_VENDOR);
    const char *renderer = (const char *)glGetString(GL_RENDERER);
    const char *version = (const char *)glGetString(GL_VERSION);
    const char *sl = (const char *)glGetString(GL_SHADING_LANGUAGE_VERSION);
    printf("VIRGL-%s-GL vendor=%s renderer=%s version=%s sl=%s\n", tag,
           vendor ? vendor : "(null)", renderer ? renderer : "(null)",
           version ? version : "(null)", sl ? sl : "(null)");
    if (!renderer || strncmp(renderer, "virgl", 5) != 0) {
        printf("VIRGL-%s-NOT-VIRGL renderer=%s\n", tag,
               renderer ? renderer : "(null)");
        failures++;
    }
    // The *host* virglrenderer on this test machine is Mesa llvmpipe, so the
    // guest string is normally "virgl (llvmpipe (...))".  A local softpipe
    // fallback would be "softpipe" and must never pass.
    if (renderer && strstr(renderer, "softpipe")) {
        printf("VIRGL-%s-SOFTWARE-RENDERER renderer=%s\n", tag, renderer);
        failures++;
    }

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
    GLuint v = (GLuint)compile(GL_VERTEX_SHADER, vs, "VS");
    GLuint f = (GLuint)compile(GL_FRAGMENT_SHADER, fs, "FS");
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
        printf("VIRGL-LINK-FAIL %s\n", log);
        failures++;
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
    // Repeat a bounded number of draws so Mesa emits several resource and
    // command batches rather than a single tiny first-use submit.
    for (int i = 0; i < 32; i++) {
        glClearColor((float)(i & 1), 0.0f, 0.0f, 1.0f);
        glClear(GL_COLOR_BUFFER_BIT);
        glDrawArrays(GL_TRIANGLE_STRIP, 0, 4);
    }
    glFinish();
    glReadPixels(0, 0, W, H, GL_RGBA, GL_UNSIGNED_BYTE, rgba);
    GLenum err = glGetError();
    if (err != GL_NO_ERROR) {
        printf("VIRGL-%s-GLERROR 0x%x\n", tag, err);
        failures++;
    }
    check_pixel(20, 20, 255, 0, 0);
    check_pixel(W - 20, 20, 0, 255, 0);
    check_pixel(20, H - 20, 0, 0, 255);
    check_pixel(W - 20, H - 20, 255, 255, 255);
    check_pixel(W / 2, H / 2, 255, 0, 255);
    eglMakeCurrent(dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT);
    eglDestroyContext(dpy, ctx);
    eglDestroySurface(dpy, surf);
    if (gsurf)
        gbm_surface_destroy(gsurf);
    return 0;
}

static int raw_resource_wait(int fd)
{
    struct drm_virtgpu_resource_create c;
    memset(&c, 0, sizeof(c));
    c.target = 0;          // PIPE_BUFFER
    c.format = 0;
    c.bind = 0;
    c.width = 64;
    c.height = 1;
    c.depth = 1;
    c.array_size = 0;
    c.last_level = 0;
    c.nr_samples = 0;
    c.size = 64;
    c.stride = 64;
    if (ioctl(fd, DRM_IOCTL_VIRTGPU_RESOURCE_CREATE, &c) != 0) {
        printf("VIRGL-RAW-RESOURCE-FAIL errno=%d\n", errno);
        return -1;
    }
    printf("VIRGL-RAW-RESOURCE handle=%u res=%u size=%u stride=%u\n",
           c.bo_handle, c.res_handle, c.size, c.stride);
    struct drm_virtgpu_3d_wait w;
    memset(&w, 0, sizeof(w));
    w.handle = c.bo_handle;
    if (ioctl(fd, DRM_IOCTL_VIRTGPU_WAIT, &w) != 0) {
        printf("VIRGL-RAW-WAIT-FAIL errno=%d\n", errno);
        return -1;
    }
    printf("VIRGL-RAW-WAIT OK\n");
    struct drm_gem_close gc;
    memset(&gc, 0, sizeof(gc));
    gc.handle = c.bo_handle;
    if (ioctl(fd, DRM_IOCTL_GEM_CLOSE, &gc) != 0) {
        printf("VIRGL-RAW-CLOSE-FAIL errno=%d\n", errno);
        return -1;
    }
    return 0;
}

static void libdrm_diag(int fd)
{
    drmDevicePtr dev = NULL;
    errno = 0;
    int r = drmGetDevice2(fd, 0, &dev);
    printf("VIRGL-SYSFS drmGetDevice2=%d errno=%d\n", r, errno);
    if (r == 0 && dev) {
        printf("VIRGL-SYSFS bustype=%d nodes=0x%x card=%s render=%s\n",
               dev->bustype, dev->available_nodes,
               dev->nodes[DRM_NODE_PRIMARY] ? dev->nodes[DRM_NODE_PRIMARY] : "-",
               dev->nodes[DRM_NODE_RENDER] ? dev->nodes[DRM_NODE_RENDER] : "-");
        drmFreeDevice(&dev);
    }
    drmDevicePtr devs[8] = {0};
    int n = drmGetDevices2(0, devs, 8);
    printf("VIRGL-SYSFS drmGetDevices2=%d errno=%d\n", n, errno);
    for (int i = 0; i < n && i < 8; i++) {
        printf("VIRGL-SYSFS dev[%d] bustype=%d nodes=0x%x card=%s render=%s\n",
               i, devs[i]->bustype, devs[i]->available_nodes,
               devs[i]->nodes[DRM_NODE_PRIMARY] ? devs[i]->nodes[DRM_NODE_PRIMARY] : "-",
               devs[i]->nodes[DRM_NODE_RENDER] ? devs[i]->nodes[DRM_NODE_RENDER] : "-");
        drmFreeDevice(&devs[i]);
    }
}

int main(void)
{
    setvbuf(stdout, NULL, _IONBF, 0);
    // Never allow the guest softpipe fallback to masquerade as virgl.
    setenv("GALLIUM_DRIVER", "virgl", 1);
    setenv("MESA_LOADER_DRIVER_OVERRIDE", "virtio_gpu", 1);
    setenv("LIBGL_DRIVERS_PATH", "/disk/lib/dri", 1);
    setenv("GBM_BACKENDS_PATH", "/disk/lib/gbm", 1);
    setenv("__EGL_VENDOR_LIBRARY_FILENAMES",
           "/disk/share/glvnd/egl_vendor.d/50_mesa.json", 1);
    printf("VIRGL-PROBE-START\n");

    int fd = open("/dev/dri/renderD128", O_RDWR | O_CLOEXEC);
    if (fd < 0) {
        fail("open renderD128", errno);
        printf("VIRGL-PROBE-FAIL\n");
        return 1;
    }
    struct drm_version ver;
    char vname[64] = {0}, vdate[64] = {0}, vdesc[128] = {0};
    memset(&ver, 0, sizeof(ver));
    ver.name_len = sizeof(vname);
    ver.name = vname;
    ver.date_len = sizeof(vdate);
    ver.date = vdate;
    ver.desc_len = sizeof(vdesc);
    ver.desc = vdesc;
    if (ioctl(fd, DRM_IOCTL_VERSION, &ver) != 0) {
        fail("DRM VERSION", errno);
        printf("VIRGL-PROBE-FAIL\n");
        return 1;
    }
    printf("VIRGL-DRM name=%s major=%d minor=%d desc=%s\n", vname,
           ver.version_major, ver.version_minor, vdesc);
    if (strcmp(vname, "virtio_gpu") != 0 || ver.version_major != 0) {
        printf("VIRGL-DRM-MISMATCH name=%s major=%d\n", vname, ver.version_major);
        failures++;
    }

    uint64_t value = 0;
    struct drm_virtgpu_getparam gp;
    memset(&gp, 0, sizeof(gp));
    gp.param = VIRTGPU_PARAM_3D_FEATURES;
    gp.value = (uint64_t)(uintptr_t)&value;
    if (ioctl(fd, DRM_IOCTL_VIRTGPU_GETPARAM, &gp) != 0) {
        fail("GETPARAM 3D_FEATURES", errno);
    } else {
        printf("VIRGL-GETPARAM 3D_FEATURES=%llu\n", (unsigned long long)value);
        if (value != 1)
            failures++;
    }
    memset(&gp, 0, sizeof(gp));
    gp.param = VIRTGPU_PARAM_SUPPORTED_CAPSET_IDs;
    gp.value = (uint64_t)(uintptr_t)&value;
    if (ioctl(fd, DRM_IOCTL_VIRTGPU_GETPARAM, &gp) != 0) {
        fail("GETPARAM CAPSET_IDS", errno);
    } else {
        printf("VIRGL-GETPARAM CAPSET_IDS=0x%llx\n", (unsigned long long)value);
        if (!(value & 2))
            failures++;
    }
    memset(&gp, 0, sizeof(gp));
    gp.param = VIRTGPU_PARAM_CONTEXT_INIT;
    gp.value = (uint64_t)(uintptr_t)&value;
    if (ioctl(fd, DRM_IOCTL_VIRTGPU_GETPARAM, &gp) != 0) {
        fail("GETPARAM CONTEXT_INIT", errno);
    } else {
        printf("VIRGL-GETPARAM CONTEXT_INIT=%llu\n", (unsigned long long)value);
        if (value != 1)
            failures++;
    }

    struct ferrum_gpu_info before, after;
    if (gpu_info(fd, &before) != 0) {
        fail("FERRUM_GPU_INFO before", errno);
        memset(&before, 0, sizeof(before));
    } else {
        printf("VIRGL-GPU-INFO before flags=0x%08x capsets=%u stage=%u fences=%u\n",
               before.flags, before.capset_count, before.stage,
               before.fences_waited);
    }
    libdrm_diag(fd);
    if (raw_resource_wait(fd) != 0)
        failures++;

    // The real Mesa virgl driver: GBM on the render node, then EGL.
    struct gbm_device *gbm = gbm_create_device(fd);
    if (!gbm) {
        fail("gbm_create_device", errno);
        printf("VIRGL-PROBE-FAIL\n");
        return 1;
    }
    printf("VIRGL-GBM backend=%s\n", gbm_device_get_backend_name(gbm));
    PFNEGLGETPLATFORMDISPLAYEXTPROC getpd =
        (PFNEGLGETPLATFORMDISPLAYEXTPROC)eglGetProcAddress("eglGetPlatformDisplayEXT");
    if (!getpd) {
        fail("eglGetPlatformDisplayEXT", 0);
        printf("VIRGL-PROBE-FAIL\n");
        return 1;
    }
    EGLDisplay dpy = getpd(EGL_PLATFORM_GBM_KHR, (void *)gbm, NULL);
    EGLint maj = 0, min = 0;
    if (dpy == EGL_NO_DISPLAY || !eglInitialize(dpy, &maj, &min)) {
        printf("VIRGL-GBM-EGL-INIT-FAIL egl=0x%x\n", eglGetError());
        failures++;
        printf("VIRGL-PROBE-FAIL\n");
        return 1;
    }
    printf("VIRGL-EGL platform=gbm version=%d.%d vendor=%s\n", maj, min,
           eglQueryString(dpy, EGL_VENDOR));

    EGLint cfga[] = {EGL_SURFACE_TYPE, EGL_PBUFFER_BIT,
                     EGL_RENDERABLE_TYPE, EGL_OPENGL_ES2_BIT,
                     EGL_RED_SIZE, 8, EGL_GREEN_SIZE, 8,
                     EGL_BLUE_SIZE, 8, EGL_ALPHA_SIZE, 8, EGL_NONE};
    EGLConfig cfg;
    EGLint n = 0;
    if (!eglChooseConfig(dpy, cfga, &cfg, 1, &n) || n < 1) {
        printf("VIRGL-PBUFFER-CONFIG egl=0x%x n=%d; trying window\n",
               eglGetError(), n);
        cfga[1] = EGL_WINDOW_BIT;
        if (!eglChooseConfig(dpy, cfga, &cfg, 1, &n) || n < 1) {
            printf("VIRGL-CONFIG-FAIL egl=0x%x n=%d\n", eglGetError(), n);
            fail("EGL config", 0);
            printf("VIRGL-PROBE-FAIL\n");
            return 1;
        }
    }
    printf("VIRGL-CONFIG surface=%s n=%d\n",
           cfga[1] == EGL_PBUFFER_BIT ? "pbuffer" : "window", n);
    render_gles(dpy, cfg, gbm, "EGL");

    if (gpu_info(fd, &after) != 0) {
        fail("FERRUM_GPU_INFO after", errno);
    } else {
        printf("VIRGL-GPU-INFO after flags=0x%08x capsets=%u stage=%u fences=%u\n",
               after.flags, after.capset_count, after.stage,
               after.fences_waited);
        if (after.fences_waited <= before.fences_waited) {
            printf("VIRGL-NO-EXECBUFFER before=%u after=%u\n",
                   before.fences_waited, after.fences_waited);
            failures++;
        }
    }
    eglMakeCurrent(EGL_NO_DISPLAY, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT);
    eglTerminate(dpy);
    gbm_device_destroy(gbm);
    close(fd);
    printf("VIRGL-PROBE-%s\n", failures ? "FAIL" : "PASS");
    return failures ? 1 : 0;
}
