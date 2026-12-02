// FerrumOS linux-dmabuf Wayland client (Linux ABI, dynamic glibc).
//
// A real GBM/EGL producer: Mesa virgl renders two frames into a GBM surface,
// exports each front buffer with gbm_bo_get_fd(), and commits the fd through
// zwp_linux_dmabuf_v1 v3 to the native compositor.  The client never maps the
// GBM buffer and never calls glReadPixels(); the compositor imports the
// dma-buf through card0, registers it with ADDFB2 and binds it directly to
// scanout 0.  Frame release is driven by wl_buffer.release, which the
// compositor only sends after scanout moves to the next buffer.
//
// Markers:
//   DMBUF-START, DMBUF-EGL-INFO, DMBUF-FORMATS, DMBUF-FRAME-1,
//   DMBUF-RESOURCE-1, DMBUF-FRAME-2, DMBUF-RESOURCE-2, DMBUF-RELEASE,
//   DMBUF-HOLD, DMBUF-DONE, DMBUF-PASS / DMBUF-FAIL.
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
#include <time.h>
#include <unistd.h>

#include <wayland-client.h>
#include "xdg-shell-client-protocol.h"
#include "linux-dmabuf-client-protocol.h"

#include <drm/drm_fourcc.h>
#include <drm/virtgpu_drm.h>
#include <xf86drm.h>

#include <EGL/egl.h>
#include <EGL/eglext.h>
#include <GLES2/gl2.h>
#include <gbm.h>

static int failures;
static int W, H;
static int configured;
static int frame_done;
static int released;
static int have_xrgb_linear;
static int running = 1;

struct client {
    struct wl_display *display;
    struct wl_registry *registry;
    struct wl_compositor *compositor;
    struct xdg_wm_base *wm_base;
    struct zwp_linux_dmabuf_v1 *dmabuf;
    struct wl_surface *surface;
    struct xdg_surface *xdg_surface;
    struct xdg_toplevel *toplevel;
    struct wl_buffer *buffer;
    struct wl_callback *frame_callback;
};

struct exported {
    struct wl_buffer *buffer;
    struct gbm_bo *bo;
    uint32_t res;
    int slot;
};

static struct client c;
static struct gbm_device *gbm;
static struct gbm_surface *gsurf;
static struct exported exports[8];
static int nexports;

static void fail(const char *what, int err)
{
    printf("DMBUF-FAIL %s errno=%d (%s)\n", what, err,
           err ? strerror(err) : "ok");
    failures++;
}

static void die(const char *what)
{
    fail(what, errno);
    printf("DMBUF-FAILED\n");
    exit(1);
}

static int export_slot(struct wl_buffer *buffer)
{
    for (int i = 0; i < nexports; i++)
        if (exports[i].buffer == buffer)
            return i;
    return -1;
}

static void buffer_release(void *data, struct wl_buffer *buffer)
{
    (void)data;
    int slot = export_slot(buffer);
    released++;
    printf("DMBUF-RELEASE buffer=%p slot=%d total=%d\n", (void *)buffer, slot,
           released);
    if (slot >= 0) {
        struct gbm_bo *bo = exports[slot].bo;
        exports[slot].buffer = NULL;
        exports[slot].bo = NULL;
        if (bo && gsurf)
            gbm_surface_release_buffer(gsurf, bo);
    }
}

static const struct wl_buffer_listener buffer_listener = {.release = buffer_release};

static void frame_done_cb(void *data, struct wl_callback *cb, uint32_t time)
{
    (void)data;
    (void)time;
    frame_done++;
    printf("DMBUF-CALLBACK done=%d\n", frame_done);
    wl_callback_destroy(cb);
}

static const struct wl_callback_listener frame_listener = {.done = frame_done_cb};

static void wm_ping(void *data, struct xdg_wm_base *base, uint32_t serial)
{
    (void)data;
    (void)base;
    xdg_wm_base_pong(base, serial);
}
static const struct xdg_wm_base_listener wm_listener = {.ping = wm_ping};

static void xdg_configure(void *data, struct xdg_surface *surface, uint32_t serial)
{
    (void)data;
    xdg_surface_ack_configure(surface, serial);
    configured = 1;
    printf("DMBUF-CONFIGURE serial=%u\n", serial);
}
static const struct xdg_surface_listener xdg_surface_listener = {
    .configure = xdg_configure,
};

static void toplevel_configure(void *data, struct xdg_toplevel *top, int32_t w,
                               int32_t h, struct wl_array *states)
{
    (void)data;
    (void)top;
    (void)states;
    if (w > 0 && h > 0) {
        W = w;
        H = h;
    }
    printf("DMBUF-TOPLEVEL-CONFIGURE w=%d h=%d\n", w, h);
}
static void toplevel_close(void *data, struct xdg_toplevel *top)
{
    (void)data;
    (void)top;
    running = 0;
}
static const struct xdg_toplevel_listener toplevel_listener = {
    .configure = toplevel_configure,
    .close = toplevel_close,
};

static void dmabuf_format(void *data, struct zwp_linux_dmabuf_v1 *dmabuf,
                          uint32_t format)
{
    (void)data;
    (void)dmabuf;
    printf("DMBUF-FORMAT format=0x%x\n", format);
}

static void dmabuf_modifier(void *data, struct zwp_linux_dmabuf_v1 *dmabuf,
                            uint32_t format, uint32_t hi, uint32_t lo)
{
    (void)data;
    (void)dmabuf;
    uint64_t mod = ((uint64_t)hi << 32) | lo;
    printf("DMBUF-MODIFIER format=0x%x modifier=0x%llx\n", format,
           (unsigned long long)mod);
    if (format == DRM_FORMAT_XRGB8888 && mod == DRM_FORMAT_MOD_LINEAR)
        have_xrgb_linear = 1;
}

static const struct zwp_linux_dmabuf_v1_listener dmabuf_listener = {
    .format = dmabuf_format,
    .modifier = dmabuf_modifier,
};

static void registry_global(void *data, struct wl_registry *registry, uint32_t name,
                            const char *interface, uint32_t version)
{
    struct client *cl = data;
    if (strcmp(interface, wl_compositor_interface.name) == 0) {
        cl->compositor = wl_registry_bind(registry, name, &wl_compositor_interface,
                                          version < 4 ? version : 4);
    } else if (strcmp(interface, xdg_wm_base_interface.name) == 0) {
        cl->wm_base = wl_registry_bind(registry, name, &xdg_wm_base_interface,
                                       version < 1 ? version : 1);
        xdg_wm_base_add_listener(cl->wm_base, &wm_listener, cl);
    } else if (strcmp(interface, zwp_linux_dmabuf_v1_interface.name) == 0 &&
               !cl->dmabuf) {
        cl->dmabuf = wl_registry_bind(registry, name, &zwp_linux_dmabuf_v1_interface,
                                      version < 3 ? version : 3);
        zwp_linux_dmabuf_v1_add_listener(cl->dmabuf, &dmabuf_listener, cl);
    }
}
static void registry_global_remove(void *data, struct wl_registry *registry,
                                   uint32_t name)
{
    (void)data;
    (void)registry;
    (void)name;
}
static const struct wl_registry_listener registry_listener = {
    .global = registry_global,
    .global_remove = registry_global_remove,
};

static int dispatch_until(int *cond, int want, int timeout_ms)
{
    struct pollfd pfd = {.fd = wl_display_get_fd(c.display), .events = POLLIN};
    int end = 0;
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    end = (int)(ts.tv_sec * 1000 + ts.tv_nsec / 1000000) + timeout_ms;
    while (*cond < want && running) {
        while (wl_display_prepare_read(c.display) != 0) {
            if (wl_display_dispatch_pending(c.display) < 0)
                return -1;
        }
        wl_display_flush(c.display);
        int r = poll(&pfd, 1, 50);
        if (r > 0 && (pfd.revents & POLLIN)) {
            if (wl_display_read_events(c.display) < 0)
                return -1;
            if (wl_display_dispatch_pending(c.display) < 0)
                return -1;
        } else {
            wl_display_cancel_read(c.display);
        }
        clock_gettime(CLOCK_MONOTONIC, &ts);
        int now = (int)(ts.tv_sec * 1000 + ts.tv_nsec / 1000000);
        if (now > end)
            return 0;
    }
    return *cond >= want ? 1 : 0;
}

static GLuint compile(GLenum type, const char *src)
{
    GLuint s = glCreateShader(type);
    glShaderSource(s, 1, &src, NULL);
    glCompileShader(s);
    GLint ok = 0;
    glGetShaderiv(s, GL_COMPILE_STATUS, &ok);
    if (!ok) {
        char log[2048];
        glGetShaderInfoLog(s, sizeof(log), NULL, log);
        printf("DMBUF-SHADER-FAIL %s\n", log);
        failures++;
    }
    return s;
}

static void render_frame(int phase)
{
    // Two phases swap the quadrants; the client never reads the pixels back.
    const char *vs =
        "attribute vec2 pos; void main(){gl_Position=vec4(pos,0.0,1.0);}";
    const char *fs =
        "precision mediump float; uniform vec2 res; uniform float phase;"
        "void main(){vec2 p=gl_FragCoord.xy/res; vec3 c;"
        "if(p.x<0.5&&p.y<0.5)c=vec3(1,0,0);"
        "else if(p.x>=0.5&&p.y<0.5)c=vec3(0,1,0);"
        "else if(p.x<0.5&&p.y>=0.5)c=vec3(0,0,1);"
        "else c=vec3(1,1,1);"
        "if(abs(p.x-0.5)<0.08&&abs(p.y-0.5)<0.08)c=vec3(1,0,1);"
        "if(phase>0.5)c=c.bgr;"
        "gl_FragColor=vec4(c,1);}";
    GLuint v = compile(GL_VERTEX_SHADER, vs);
    GLuint f = compile(GL_FRAGMENT_SHADER, fs);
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
        printf("DMBUF-LINK-FAIL %s\n", log);
        failures++;
        return;
    }
    glUseProgram(p);
    glUniform2f(glGetUniformLocation(p, "res"), W, H);
    glUniform1f(glGetUniformLocation(p, "phase"), (float)phase);
    static const GLfloat verts[] = {-1, -1, 1, -1, -1, 1, 1, 1};
    glVertexAttribPointer(0, 2, GL_FLOAT, GL_FALSE, 0, verts);
    glEnableVertexAttribArray(0);
    glViewport(0, 0, W, H);
    glClearColor(0, 0, 0, 1);
    glClear(GL_COLOR_BUFFER_BIT);
    glDrawArrays(GL_TRIANGLE_STRIP, 0, 4);
    glFinish();
    GLenum err = glGetError();
    if (err != GL_NO_ERROR) {
        printf("DMBUF-GLERROR 0x%x\n", err);
        failures++;
    }
}

static int init_gbm_egl(EGLDisplay *out_dpy, EGLSurface *out_surf)
{
    int fd = open("/dev/dri/renderD128", O_RDWR | O_CLOEXEC);
    if (fd < 0) {
        fail("open renderD128", errno);
        return -1;
    }
    gbm = gbm_create_device(fd);
    if (!gbm) {
        fail("gbm_create_device", errno);
        close(fd);
        return -1;
    }
    printf("DMBUF-GBM backend=%s\n", gbm_device_get_backend_name(gbm));
    gsurf = gbm_surface_create(gbm, W, H, GBM_FORMAT_XRGB8888,
                               GBM_BO_USE_RENDERING | GBM_BO_USE_SCANOUT);
    if (!gsurf) {
        fail("gbm_surface_create", errno);
        return -1;
    }
    PFNEGLGETPLATFORMDISPLAYEXTPROC getpd =
        (PFNEGLGETPLATFORMDISPLAYEXTPROC)eglGetProcAddress("eglGetPlatformDisplayEXT");
    if (!getpd) {
        fail("eglGetPlatformDisplayEXT", 0);
        return -1;
    }
    EGLDisplay dpy = getpd(EGL_PLATFORM_GBM_KHR, (void *)gbm, NULL);
    EGLint maj = 0, min = 0;
    if (dpy == EGL_NO_DISPLAY || !eglInitialize(dpy, &maj, &min)) {
        fail("eglInitialize", 0);
        return -1;
    }
    printf("DMBUF-EGL version=%d.%d vendor=%s\n", maj, min,
           eglQueryString(dpy, EGL_VENDOR));
    const EGLint cfga[] = {EGL_SURFACE_TYPE, EGL_WINDOW_BIT,
                           EGL_RENDERABLE_TYPE, EGL_OPENGL_ES2_BIT,
                           EGL_RED_SIZE, 8, EGL_GREEN_SIZE, 8,
                           EGL_BLUE_SIZE, 8, EGL_ALPHA_SIZE, 8, EGL_NONE};
    EGLConfig cfg;
    EGLint n = 0;
    if (!eglChooseConfig(dpy, cfga, &cfg, 1, &n) || n < 1) {
        fail("eglChooseConfig", 0);
        return -1;
    }
    EGLSurface surf = eglCreateWindowSurface(dpy, cfg, (EGLNativeWindowType)gsurf, NULL);
    if (surf == EGL_NO_SURFACE) {
        fail("eglCreateWindowSurface", 0);
        return -1;
    }
    if (!eglBindAPI(EGL_OPENGL_ES_API)) {
        fail("eglBindAPI", 0);
        return -1;
    }
    const EGLint ca[] = {EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE};
    EGLContext ctx = eglCreateContext(dpy, cfg, EGL_NO_CONTEXT, ca);
    if (ctx == EGL_NO_CONTEXT || !eglMakeCurrent(dpy, surf, surf, ctx)) {
        fail("eglMakeCurrent", 0);
        return -1;
    }
    printf("DMBUF-EGL-INFO vendor=%s renderer=%s version=%s\n",
           glGetString(GL_VENDOR), glGetString(GL_RENDERER),
           glGetString(GL_VERSION));
    if (!glGetString(GL_RENDERER) ||
        strncmp((const char *)glGetString(GL_RENDERER), "virgl", 5) != 0) {
        printf("DMBUF-NOT-VIRGL renderer=%s\n",
               glGetString(GL_RENDERER) ? (const char *)glGetString(GL_RENDERER)
                                        : "(null)");
        failures++;
    }
    if (glGetString(GL_RENDERER) &&
        strstr((const char *)glGetString(GL_RENDERER), "softpipe")) {
        printf("DMBUF-SOFTWARE-RENDERER\n");
        failures++;
    }
    *out_dpy = dpy;
    *out_surf = surf;
    return 0;
}

// The params listener needs file-scope storage because it is asynchronous.
static struct wl_buffer *created_buffer;
static int params_failed;
static void params_created(void *data, struct zwp_linux_buffer_params_v1 *params,
                           struct wl_buffer *buffer)
{
    (void)data;
    (void)params;
    created_buffer = buffer;
}
static void params_failed_cb(void *data, struct zwp_linux_buffer_params_v1 *params)
{
    (void)data;
    (void)params;
    params_failed = 1;
}
static const struct zwp_linux_buffer_params_v1_listener params_listener = {
    .created = params_created,
    .failed = params_failed_cb,
};

static struct wl_buffer *create_dmabuf_buffer(int fd, uint32_t stride,
                                              uint32_t format, uint64_t modifier)
{
    struct zwp_linux_buffer_params_v1 *params =
        zwp_linux_dmabuf_v1_create_params(c.dmabuf);
    created_buffer = NULL;
    params_failed = 0;
    zwp_linux_buffer_params_v1_add_listener(params, &params_listener, NULL);
    zwp_linux_buffer_params_v1_add(params, fd, 0, 0, stride,
                                   (uint32_t)(modifier >> 32),
                                   (uint32_t)modifier);
    zwp_linux_buffer_params_v1_create(params, W, H, format, 0);
    int end = 0;
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    end = (int)(ts.tv_sec * 1000 + ts.tv_nsec / 1000000) + 5000;
    while (!created_buffer && !params_failed) {
        if (wl_display_dispatch(c.display) < 0)
            break;
        clock_gettime(CLOCK_MONOTONIC, &ts);
        if ((int)(ts.tv_sec * 1000 + ts.tv_nsec / 1000000) > end)
            break;
    }
    zwp_linux_buffer_params_v1_destroy(params);
    if (!created_buffer) {
        fail(params_failed ? "params failed" : "params timeout", 0);
        return NULL;
    }
    return created_buffer;
}

int main(int argc, char **argv)
{
    setvbuf(stdout, NULL, _IONBF, 0);
    for (int i = 1; i + 1 < argc; i++) {
        if (strcmp(argv[i], "--socket") == 0) {
            setenv("WAYLAND_DISPLAY", argv[i + 1], 1);
            i++;
        }
    }
    setenv("XDG_RUNTIME_DIR", "/run", 1);
    setenv("GALLIUM_DRIVER", "virgl", 1);
    setenv("MESA_LOADER_DRIVER_OVERRIDE", "virtio_gpu", 1);
    setenv("LIBGL_DRIVERS_PATH", "/disk/lib/dri", 1);
    setenv("GBM_BACKENDS_PATH", "/disk/lib/gbm", 1);
    setenv("__EGL_VENDOR_LIBRARY_FILENAMES",
           "/disk/share/glvnd/egl_vendor.d/50_mesa.json", 1);
    printf("DMBUF-START\n");

    c.display = wl_display_connect(NULL);
    if (!c.display)
        die("wl_display_connect");
    c.registry = wl_display_get_registry(c.display);
    wl_registry_add_listener(c.registry, &registry_listener, &c);
    wl_display_roundtrip(c.display);
    wl_display_roundtrip(c.display);
    if (!c.compositor || !c.wm_base || !c.dmabuf) {
        printf("DMBUF-MISSING-GLOBAL compositor=%d wm=%d dmabuf=%d\n",
               c.compositor != NULL, c.wm_base != NULL, c.dmabuf != NULL);
        printf("DMBUF-FAILED\n");
        return 1;
    }
    printf("DMBUF-FORMATS xrgb-linear=%d\n", have_xrgb_linear);
    if (!have_xrgb_linear) {
        fail("no XRGB8888/linear format", 0);
        printf("DMBUF-FAILED\n");
        return 1;
    }

    c.surface = wl_compositor_create_surface(c.compositor);
    c.xdg_surface = xdg_wm_base_get_xdg_surface(c.wm_base, c.surface);
    xdg_surface_add_listener(c.xdg_surface, &xdg_surface_listener, &c);
    c.toplevel = xdg_surface_get_toplevel(c.xdg_surface);
    xdg_toplevel_add_listener(c.toplevel, &toplevel_listener, &c);
    xdg_toplevel_set_title(c.toplevel, "ferrum-dmabuf");
    xdg_toplevel_set_app_id(c.toplevel, "ferrum.dmabuf");
    xdg_toplevel_set_fullscreen(c.toplevel, NULL);
    wl_surface_commit(c.surface);
    int r = dispatch_until(&configured, 1, 10000);
    if (r <= 0 || !configured || W <= 0 || H <= 0) {
        printf("DMBUF-CONFIGURE-FAIL r=%d configured=%d %dx%d\n", r, configured, W, H);
        printf("DMBUF-FAILED\n");
        return 1;
    }
    printf("DMBUF-SIZE %dx%d\n", W, H);

    EGLDisplay dpy = EGL_NO_DISPLAY;
    EGLSurface esurf = EGL_NO_SURFACE;
    if (init_gbm_egl(&dpy, &esurf) != 0) {
        printf("DMBUF-FAILED\n");
        return 1;
    }

    for (int frame = 0; frame < 2; frame++) {
        render_frame(frame);
        if (!eglSwapBuffers(dpy, esurf))
            die("eglSwapBuffers");
        struct gbm_bo *bo = gbm_surface_lock_front_buffer(gsurf);
        if (!bo)
            die("gbm_surface_lock_front_buffer");
        uint32_t stride = gbm_bo_get_stride(bo);
        uint32_t format = gbm_bo_get_format(bo);
        uint64_t modifier = gbm_bo_get_modifier(bo);
        uint32_t handle = gbm_bo_get_handle(bo).u32;
        int fd = gbm_bo_get_fd(bo);
        if (fd < 0)
            die("gbm_bo_get_fd");
        struct drm_virtgpu_resource_info rinfo;
        memset(&rinfo, 0, sizeof(rinfo));
        rinfo.bo_handle = handle;
        uint32_t res = 0;
        int rfd = open("/dev/dri/renderD128", O_RDWR | O_CLOEXEC);
        if (rfd >= 0) {
            if (ioctl(rfd, DRM_IOCTL_VIRTGPU_RESOURCE_INFO, &rinfo) == 0)
                res = rinfo.res_handle;
            close(rfd);
        }
        printf("DMBUF-RESOURCE-%d handle=%u res=0x%x %dx%d stride=%u format=0x%x modifier=0x%llx fd=%d\n",
               frame + 1, handle, res, W, H, stride, format,
               (unsigned long long)modifier, fd);
        if (res == 0) {
            fail("GBM buffer has no host virgl resource", 0);
            printf("DMBUF-FAILED\n");
            return 1;
        }
        struct wl_buffer *wb =
            create_dmabuf_buffer(fd, stride, format, modifier);
        close(fd);
        if (!wb) {
            printf("DMBUF-FAILED\n");
            return 1;
        }
        wl_buffer_add_listener(wb, &buffer_listener, NULL);
        int slot = nexports < 8 ? nexports++ : -1;
        if (slot < 0)
            die("export table full");
        exports[slot].buffer = wb;
        exports[slot].bo = bo;
        exports[slot].res = res;
        c.buffer = wb;
        wl_surface_attach(c.surface, wb, 0, 0);
        wl_surface_damage_buffer(c.surface, 0, 0, W, H);
        wl_surface_set_buffer_scale(c.surface, 1);
        struct wl_callback *cb = wl_surface_frame(c.surface);
        wl_callback_add_listener(cb, &frame_listener, NULL);
        wl_surface_commit(c.surface);
        int want = frame + 1;
        r = dispatch_until(&frame_done, want, 30000);
        if (r <= 0 || frame_done < want) {
            printf("DMBUF-FRAME-FAIL frame=%d r=%d done=%d\n", frame + 1, r,
                   frame_done);
            printf("DMBUF-FAILED\n");
            return 1;
        }
        printf("DMBUF-FRAME-%d done=%d released=%d\n", frame + 1, frame_done,
               released);
    }

    // Frame 2 replaced frame 1 on scanout, so frame 1's wl_buffer must have
    // been released while frame 2 is still held.
    if (released < 1) {
        fail("no wl_buffer.release after replacement", 0);
        printf("DMBUF-FAILED\n");
        return 1;
    }
    printf("DMBUF-RELEASE-OK released=%d\n", released);
    printf("DMBUF-HOLD seconds=12\n");
    sleep(12);
    if (c.buffer) {
        wl_buffer_destroy(c.buffer);
        c.buffer = NULL;
    }
    wl_display_roundtrip(c.display);
    xdg_toplevel_destroy(c.toplevel);
    xdg_surface_destroy(c.xdg_surface);
    wl_surface_destroy(c.surface);
    wl_display_roundtrip(c.display);
    wl_display_disconnect(c.display);
    printf("DMBUF-DONE failures=%d\n", failures);
    printf("DMBUF-%s\n", failures ? "FAILED" : "PASS");
    return failures ? 1 : 0;
}
