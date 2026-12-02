// EGL -> wl_shm presentation client for the FerrumOS native Wayland
// compositor.  It is a real Linux-ABI dynamic client using libwayland-client
// and Mesa EGL/GLES2:
//
//   EGL surfaceless pbuffer (320x240) -> shader draw -> glReadPixels ->
//   wl_shm memfd buffer -> xdg_toplevel commit -> compositor scanout.
//
// The compositor is CPU-only and has no dmabuf import, so this is the
// explicit EGL-readback + wl_shm path; the transcript prints that boundary.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

#include <wayland-client.h>
#include "xdg-shell-client-protocol.h"

#include <EGL/egl.h>
#include <EGL/eglext.h>
#include <GLES2/gl2.h>

#ifndef SYS_memfd_create
#define SYS_memfd_create 319
#endif
#ifndef MFD_CLOEXEC
#define MFD_CLOEXEC 0x0001U
#endif

#define W 320
#define H 240
#define STRIDE (W * 4)

struct client {
    struct wl_display *display;
    struct wl_registry *registry;
    struct wl_compositor *compositor;
    struct wl_shm *shm;
    struct xdg_wm_base *wm_base;
    struct wl_surface *surface;
    struct xdg_surface *xdg_surface;
    struct xdg_toplevel *toplevel;
    struct wl_buffer *buffer;
    void *pixels;
    size_t size;
    int configured;
    int running;
};

static void die(const char *what) {
    fprintf(stderr, "EGL-WL-FAIL %s: %s\n", what, strerror(errno));
    fflush(stderr);
    exit(2);
}

static int memfd_new(void) {
    int fd = (int)syscall(SYS_memfd_create, "ferrum-egl-shm", MFD_CLOEXEC);
    if (fd < 0)
        die("memfd_create");
    return fd;
}

static void wm_base_ping(void *data, struct xdg_wm_base *wm_base, uint32_t serial) {
    (void)data;
    xdg_wm_base_pong(wm_base, serial);
}
static const struct xdg_wm_base_listener wm_base_listener = {.ping = wm_base_ping};

static void xdg_surface_configure(void *data, struct xdg_surface *surface,
                                  uint32_t serial) {
    struct client *c = data;
    xdg_surface_ack_configure(surface, serial);
    c->configured = 1;
}
static const struct xdg_surface_listener xdg_surface_listener = {
    .configure = xdg_surface_configure,
};

static void toplevel_configure(void *data, struct xdg_toplevel *toplevel,
                               int32_t width, int32_t height, struct wl_array *states) {
    (void)data;
    (void)toplevel;
    (void)width;
    (void)height;
    (void)states;
}
static void toplevel_close(void *data, struct xdg_toplevel *toplevel) {
    struct client *c = data;
    (void)toplevel;
    c->running = 0;
}
static const struct xdg_toplevel_listener toplevel_listener = {
    .configure = toplevel_configure,
    .close = toplevel_close,
};

static void registry_global(void *data, struct wl_registry *registry, uint32_t name,
                            const char *interface, uint32_t version) {
    struct client *c = data;
    if (strcmp(interface, wl_compositor_interface.name) == 0)
        c->compositor = wl_registry_bind(registry, name, &wl_compositor_interface,
                                         version < 4 ? version : 4);
    else if (strcmp(interface, wl_shm_interface.name) == 0)
        c->shm = wl_registry_bind(registry, name, &wl_shm_interface, 1);
    else if (strcmp(interface, xdg_wm_base_interface.name) == 0)
        c->wm_base = wl_registry_bind(registry, name, &xdg_wm_base_interface, 1);
}
static void registry_global_remove(void *data, struct wl_registry *registry,
                                   uint32_t name) {
    (void)data;
    (void)registry;
    (void)name;
}
static const struct wl_registry_listener registry_listener = {
    .global = registry_global,
    .global_remove = registry_global_remove,
};

static GLuint compile(GLenum type, const char *src) {
    GLuint s = glCreateShader(type);
    glShaderSource(s, 1, &src, NULL);
    glCompileShader(s);
    GLint good = 0;
    glGetShaderiv(s, GL_COMPILE_STATUS, &good);
    if (!good) {
        char log[1024];
        glGetShaderInfoLog(s, sizeof log, NULL, log);
        fprintf(stderr, "EGL-WL-SHADER-FAIL %s\n", log);
        exit(2);
    }
    return s;
}

/* Unbuffered stage marker: on a stalled guest the last marker is the exact
 * EGL call that blocked, which the serial gate reports.  The monotonic
 * millisecond stamp makes a slow screen/driver probe distinguishable from a
 * deadlock. */
static long long now_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (long long)ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
}

static void stage(const char *what) {
    printf("EGL-WL-STAGE %s at=%lldms\n", what, now_ms());
    fflush(stdout);
}

static void crash_handler(int sig) {
    char buf[64];
    int n = snprintf(buf, sizeof buf, "EGL-WL-CRASH signal=%d\n", sig);
    if (n > 0)
        (void)write(2, buf, (size_t)n);
    _exit(3);
}

static void install_crash_handlers(void) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = crash_handler;
    sigemptyset(&sa.sa_mask);
    sigaction(SIGSEGV, &sa, NULL);
    sigaction(SIGBUS, &sa, NULL);
    sigaction(SIGILL, &sa, NULL);
    sigaction(SIGABRT, &sa, NULL);
}

static void render_egl(unsigned char *rgba) {
    PFNEGLGETPLATFORMDISPLAYEXTPROC getpd =
        (PFNEGLGETPLATFORMDISPLAYEXTPROC)eglGetProcAddress("eglGetPlatformDisplayEXT");
    if (!getpd)
        die("eglGetPlatformDisplayEXT");
    EGLDisplay dpy = getpd(EGL_PLATFORM_SURFACELESS_MESA, EGL_DEFAULT_DISPLAY, NULL);
    EGLint maj = 0, min = 0;
    stage("display");
    stage("pre-initialize");
    if (dpy == EGL_NO_DISPLAY || !eglInitialize(dpy, &maj, &min))
        die("eglInitialize");
    stage("post-initialize");
    printf("EGL-WL-EGL version=%d.%d vendor=%s apis=%s\n", maj, min,
           eglQueryString(dpy, EGL_VENDOR), eglQueryString(dpy, EGL_CLIENT_APIS));
    stage("initialize");
    const EGLint cfga[] = {EGL_SURFACE_TYPE, EGL_PBUFFER_BIT, EGL_RENDERABLE_TYPE,
                           EGL_OPENGL_ES2_BIT, EGL_RED_SIZE, 8, EGL_GREEN_SIZE, 8,
                           EGL_BLUE_SIZE, 8, EGL_ALPHA_SIZE, 8, EGL_NONE};
    EGLConfig cfg;
    EGLint n = 0;
    if (!eglChooseConfig(dpy, cfga, &cfg, 1, &n) || n < 1)
        die("eglChooseConfig");
    stage("choose-config");
    const EGLint pb[] = {EGL_WIDTH, W, EGL_HEIGHT, H, EGL_NONE};
    EGLSurface surf = eglCreatePbufferSurface(dpy, cfg, pb);
    if (surf == EGL_NO_SURFACE)
        die("eglCreatePbufferSurface");
    stage("pbuffer");
    eglBindAPI(EGL_OPENGL_ES_API);
    const EGLint ca[] = {EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE};
    EGLContext ctx = eglCreateContext(dpy, cfg, EGL_NO_CONTEXT, ca);
    if (ctx == EGL_NO_CONTEXT)
        die("eglCreateContext");
    stage("context");
    if (!eglMakeCurrent(dpy, surf, surf, ctx))
        die("eglMakeCurrent");
    stage("make-current");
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
    GLuint v = compile(GL_VERTEX_SHADER, vs);
    GLuint f = compile(GL_FRAGMENT_SHADER, fs);
    GLuint p = glCreateProgram();
    glAttachShader(p, v);
    glAttachShader(p, f);
    glBindAttribLocation(p, 0, "pos");
    glLinkProgram(p);
    GLint good = 0;
    glGetProgramiv(p, GL_LINK_STATUS, &good);
    if (!good)
        die("glLinkProgram");
    stage("link");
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
    stage("draw");
    glReadPixels(0, 0, W, H, GL_RGBA, GL_UNSIGNED_BYTE, rgba);
    stage("read-pixels");
    printf("EGL-WL-GL vendor=%s renderer=%s version=%s\n", glGetString(GL_VENDOR),
           glGetString(GL_RENDERER), glGetString(GL_VERSION));
    eglMakeCurrent(dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT);
    eglDestroyContext(dpy, ctx);
    eglDestroySurface(dpy, surf);
    eglTerminate(dpy);
    stage("terminate");
}

static void draw_shm(struct client *c) {
    unsigned char rgba[W * H * 4];
    render_egl(rgba);
    uint32_t *p = c->pixels;
    for (int y = 0; y < H; y++) {
        for (int x = 0; x < W; x++) {
            const unsigned char *q = &rgba[((H - 1 - y) * W + x) * 4];
            p[y * W + x] = ((uint32_t)q[3] << 24) | ((uint32_t)q[0] << 16) |
                           ((uint32_t)q[1] << 8) | q[2];
        }
    }
    printf("EGL-WL-SHM-PIXELS TL=%02x%02x%02x TR=%02x%02x%02x BL=%02x%02x%02x "
           "BR=%02x%02x%02x C=%02x%02x%02x\n",
           p[(20) * W + 20] & 0xff, (p[(20) * W + 20] >> 8) & 0xff,
           (p[(20) * W + 20] >> 16) & 0xff,
           p[(20) * W + W - 20] & 0xff, (p[(20) * W + W - 20] >> 8) & 0xff,
           (p[(20) * W + W - 20] >> 16) & 0xff,
           p[(H - 20) * W + 20] & 0xff, (p[(H - 20) * W + 20] >> 8) & 0xff,
           (p[(H - 20) * W + 20] >> 16) & 0xff,
           p[(H - 20) * W + W - 20] & 0xff, (p[(H - 20) * W + W - 20] >> 8) & 0xff,
           (p[(H - 20) * W + W - 20] >> 16) & 0xff,
           p[(H / 2) * W + W / 2] & 0xff, (p[(H / 2) * W + W / 2] >> 8) & 0xff,
           (p[(H / 2) * W + W / 2] >> 16) & 0xff);
}

static void buffer_release(void *data, struct wl_buffer *buffer) {
    (void)data;
    (void)buffer;
}
static const struct wl_buffer_listener buffer_listener = {.release = buffer_release};

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    install_crash_handlers();
    setenv("GALLIUM_DRIVER", "softpipe", 1);
    // This gate is a software EGL/GLES stack.  The guest now exposes enough
    // PCI/sysfs information for Mesa's surfaceless probe to resolve the
    // virtio-gpu render node to the virgl driver, which cannot create a
    // screen on a 2D device (VIRTGPU_PARAM_3D_FEATURES=0); a naive client
    // therefore walks a failed virgl attempt and only then reaches the
    // software screen.  Force the software probe up front: Mesa opens the
    // primary node, maps virtio-gpu to kms_swrast and creates the softpipe
    // screen on the first try (no failed virgl screen, one driver load).
    setenv("LIBGL_ALWAYS_SOFTWARE", "1", 1);
    setenv("XDG_RUNTIME_DIR", "/run", 1);
    setenv("WAYLAND_DISPLAY", "wayland-0", 1);
    if (access("/disk/share/glvnd/egl_vendor.d/50_mesa.json", R_OK) == 0)
        setenv("__EGL_VENDOR_LIBRARY_FILENAMES",
               "/disk/share/glvnd/egl_vendor.d/50_mesa.json", 1);
    if (access("/disk/lib/dri", R_OK) == 0)
        setenv("LIBGL_DRIVERS_PATH", "/disk/lib/dri", 1);
    struct client c;
    memset(&c, 0, sizeof c);
    c.running = 1;
    c.display = wl_display_connect(NULL);
    if (!c.display)
        die("wl_display_connect");
    c.registry = wl_display_get_registry(c.display);
    wl_registry_add_listener(c.registry, &registry_listener, &c);
    if (wl_display_roundtrip(c.display) < 0)
        die("wl_display_roundtrip registry");
    if (!c.compositor || !c.shm || !c.wm_base) {
        fprintf(stderr, "EGL-WL-FAIL missing globals compositor=%p shm=%p wm=%p\n",
                (void *)c.compositor, (void *)c.shm, (void *)c.wm_base);
        return 2;
    }
    xdg_wm_base_add_listener(c.wm_base, &wm_base_listener, &c);
    c.surface = wl_compositor_create_surface(c.compositor);
    c.xdg_surface = xdg_wm_base_get_xdg_surface(c.wm_base, c.surface);
    xdg_surface_add_listener(c.xdg_surface, &xdg_surface_listener, &c);
    c.toplevel = xdg_surface_get_toplevel(c.xdg_surface);
    xdg_toplevel_add_listener(c.toplevel, &toplevel_listener, &c);
    xdg_toplevel_set_title(c.toplevel, "EGL shm client");
    wl_surface_commit(c.surface);
    printf("EGL-WL-CONNECTED\n");
    while (!c.configured && c.running) {
        if (wl_display_dispatch(c.display) < 0)
            die("wl_display_dispatch configure");
    }
    if (!c.running)
        return 0;

    int fd = memfd_new();
    c.size = (size_t)STRIDE * H;
    if (ftruncate(fd, (off_t)c.size) < 0)
        die("ftruncate");
    c.pixels = mmap(NULL, c.size, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (c.pixels == MAP_FAILED)
        die("mmap shm");
    struct wl_shm_pool *pool = wl_shm_create_pool(c.shm, fd, (int)c.size);
    c.buffer = wl_shm_pool_create_buffer(pool, 0, W, H, STRIDE, WL_SHM_FORMAT_ARGB8888);
    wl_shm_pool_destroy(pool);
    close(fd);
    wl_buffer_add_listener(c.buffer, &buffer_listener, &c);
    draw_shm(&c);
    wl_surface_attach(c.surface, c.buffer, 0, 0);
    wl_surface_damage(c.surface, 0, 0, W, H);
    wl_surface_commit(c.surface);
    if (wl_display_roundtrip(c.display) < 0)
        die("wl_display_roundtrip commit");
    printf("EGL-WL-PRESENT w=%d h=%d path=egl-readback+wl_shm\n", W, H);
    /* Stay mapped long enough for the QMP capture, then exit cleanly. */
    for (int i = 0; i < 40 && c.running; i++) {
        struct pollfd pfd = {.fd = wl_display_get_fd(c.display), .events = POLLIN};
        if (poll(&pfd, 1, 100) > 0)
            wl_display_dispatch(c.display);
        else
            wl_display_flush(c.display);
    }
    printf("EGL-WL-DONE\n");
    wl_buffer_destroy(c.buffer);
    xdg_toplevel_destroy(c.toplevel);
    xdg_surface_destroy(c.xdg_surface);
    wl_surface_destroy(c.surface);
    wl_display_disconnect(c.display);
    return 0;
}
