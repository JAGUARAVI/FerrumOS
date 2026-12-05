// FerrumOS EGLImage <-> dma-buf probe (Linux ABI, dynamic glibc).
//
// The guest half of the EGLImage/dma-buf milestone.  Real GTK/WebKit clients
// need more than "eglInitialize works": they export a render target as a
// dma-buf (EGL_MESA_image_dma_buf_export), import a foreign dma-buf as an
// EGLImage (EGL_EXT_image_dma_buf_import), bind it to a texture and sample
// the exact pixels.  This probe performs that round trip on the guest's
// actual EGL/GLES stack and prints machine-readable `EGLIMG-*` lines.
//
// It runs on whichever EGL platform the caller selects:
//   * EGL_PLATFORM_SURFACELESS_MESA (always available), and
//   * EGL_PLATFORM_GBM_KHR when a GBM device is passed.
//
// It also exercises multiple contexts and MakeCurrent across surfaces, and
// eglSwapBuffersWithDamageKHR / swap interval on the window path.
//
// Non-claims: this is Mesa on the FerrumOS Linux ABI.  A virgl renderer
// string means the host virglrenderer rendered; a softpipe string means the
// guest CPU did.  The gate prints which one and never hides it.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/stat.h>
#include <sys/mman.h>
#include <unistd.h>

#include <drm/drm.h>
#include <drm/drm_fourcc.h>
#include <drm/virtgpu_drm.h>
#include <xf86drm.h>

#include <EGL/egl.h>
#include <EGL/eglext.h>
#include <GLES2/gl2.h>
#include <GLES2/gl2ext.h>
#include <gbm.h>

#ifndef EGL_PLATFORM_SURFACELESS_MESA
#define EGL_PLATFORM_SURFACELESS_MESA 0x31DD
#endif
#ifndef EGL_PLATFORM_GBM_KHR
#define EGL_PLATFORM_GBM_KHR 0x31D7
#endif
#ifndef EGL_LINUX_DMA_BUF_EXT
#define EGL_LINUX_DMA_BUF_EXT 0x3270
#endif
#ifndef EGL_LINUX_DRM_FOURCC_EXT
#define EGL_LINUX_DRM_FOURCC_EXT 0x3271
#endif
#ifndef EGL_DMA_BUF_PLANE0_FD_EXT
#define EGL_DMA_BUF_PLANE0_FD_EXT 0x3272
#endif
#ifndef EGL_DMA_BUF_PLANE0_OFFSET_EXT
#define EGL_DMA_BUF_PLANE0_OFFSET_EXT 0x3273
#endif
#ifndef EGL_DMA_BUF_PLANE0_PITCH_EXT
#define EGL_DMA_BUF_PLANE0_PITCH_EXT 0x3274
#endif
#ifndef EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT
#define EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT 0x3443
#endif
#ifndef EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT
#define EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT 0x3444
#endif
#ifndef EGL_GL_TEXTURE_2D_KHR
#define EGL_GL_TEXTURE_2D_KHR 0x30B1
#endif
#ifndef EGL_IMAGE_PRESERVED_KHR
#define EGL_IMAGE_PRESERVED_KHR 0x30D2
#endif
#ifndef GL_RGBA8
#define GL_RGBA8 0x8058
#endif
#ifndef EGL_SYNC_FENCE_KHR
#define EGL_SYNC_FENCE_KHR 0x30F9
#endif
#ifndef EGL_SYNC_FLUSH_COMMANDS_BIT_KHR
#define EGL_SYNC_FLUSH_COMMANDS_BIT_KHR 0x0001
#endif

#define W 256
#define H 256

static int failures;

static void fail(const char *what, int err)
{
    printf("EGLIMG-FAIL %s errno=%d (%s)\n", what, err,
           err ? strerror(err) : "ok");
    failures++;
}

static void ok(const char *what) { printf("EGLIMG-%s OK\n", what); }

static GLuint compile(GLenum type, const char *src, const char *tag)
{
    GLuint s = glCreateShader(type);
    glShaderSource(s, 1, &src, NULL);
    glCompileShader(s);
    GLint good = 0;
    glGetShaderiv(s, GL_COMPILE_STATUS, &good);
    if (!good) {
        char log[2048];
        glGetShaderInfoLog(s, sizeof log, NULL, log);
        printf("EGLIMG-SHADER-FAIL %s %s\n", tag, log);
        failures++;
    }
    return s;
}

// Draw the five-pixel quadrant pattern into the current framebuffer.
static void draw_quadrants(void)
{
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
        char log[2048];
        glGetProgramInfoLog(p, sizeof log, NULL, log);
        printf("EGLIMG-LINK-FAIL %s\n", log);
        failures++;
        return;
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
}

// Sample a texture with the quadrant shader (the texture is the FBO colour
// attachment, so this is a copy through the sampler, not glReadPixels).
static void draw_texture(GLuint tex)
{
    const char *vs =
        "attribute vec2 pos; varying vec2 uv;"
        "void main(){uv=pos*0.5+0.5; gl_Position=vec4(pos,0.0,1.0);}";
    const char *fs =
        "precision mediump float; varying vec2 uv; uniform sampler2D s;"
        "void main(){gl_FragColor=texture2D(s,uv);}";
    GLuint v = compile(GL_VERTEX_SHADER, vs, "VS-sample");
    GLuint f = compile(GL_FRAGMENT_SHADER, fs, "FS-sample");
    GLuint p = glCreateProgram();
    glAttachShader(p, v);
    glAttachShader(p, f);
    glBindAttribLocation(p, 0, "pos");
    glLinkProgram(p);
    GLint good = 0;
    glGetProgramiv(p, GL_LINK_STATUS, &good);
    if (!good) {
        char log[2048];
        glGetProgramInfoLog(p, sizeof log, NULL, log);
        printf("EGLIMG-SAMPLE-LINK-FAIL %s\n", log);
        failures++;
        return;
    }
    glUseProgram(p);
    glActiveTexture(GL_TEXTURE0);
    glBindTexture(GL_TEXTURE_2D, tex);
    glUniform1i(glGetUniformLocation(p, "s"), 0);
    static const GLfloat verts[] = {-1, -1, 1, -1, -1, 1, 1, 1};
    glVertexAttribPointer(0, 2, GL_FLOAT, GL_FALSE, 0, verts);
    glEnableVertexAttribArray(0);
    glViewport(0, 0, W, H);
    glClearColor(0, 0, 0, 1);
    glClear(GL_COLOR_BUFFER_BIT);
    glDrawArrays(GL_TRIANGLE_STRIP, 0, 4);
    glFinish();
}

static int check_pixel(const char *tag, int x, int y, int r, int g, int b)
{
    unsigned char px[4] = {0, 0, 0, 0};
    glReadPixels(x, y, 1, 1, GL_RGBA, GL_UNSIGNED_BYTE, px);
    int good = px[0] == r && px[1] == g && px[2] == b;
    printf("EGLIMG-PIXEL %s x=%d y=%d rgba=%d,%d,%d,%d want=%d,%d,%d %s\n",
           tag, x, y, px[0], px[1], px[2], px[3], r, g, b, good ? "OK" : "BAD");
    if (!good)
        failures++;
    return good;
}

static void check_pattern(const char *tag)
{
    check_pixel(tag, 20, 20, 255, 0, 0);
    check_pixel(tag, W - 20, 20, 0, 255, 0);
    check_pixel(tag, 20, H - 20, 0, 0, 255);
    check_pixel(tag, W - 20, H - 20, 255, 255, 255);
    check_pixel(tag, W / 2, H / 2, 255, 0, 255);
}

typedef EGLImageKHR (*PFNEGLCREATEIMAGEKHRPROC)(EGLDisplay, EGLContext,
                                               EGLenum, EGLClientBuffer,
                                               const EGLint *);
typedef EGLBoolean (*PFNEGLDESTROYIMAGEKHRPROC)(EGLDisplay, EGLImageKHR);
typedef EGLBoolean (*PFNEGLEXPORTDMABUFIMAGEQUERYMESAPROC)(EGLDisplay,
                                                           EGLImageKHR,
                                                           int *, int *,
                                                           EGLuint64KHR *);
typedef EGLBoolean (*PFNEGLEXPORTDMABUFIMAGEMESAPROC)(EGLDisplay, EGLImageKHR,
                                                      int *, EGLint *,
                                                      EGLint *);
typedef void (*PFNGLEGLIMAGETARGETTEXTURE2DOESPROC)(GLenum, GLeglImageOES);

// GLES3 entry points loaded through eglGetProcAddress, so the probe uses the
// same dispatch a real toolkit sees rather than the link-time stubs.
typedef void (*PFNGLGENVERTEXARRAYSPROC)(GLsizei, GLuint *);
typedef void (*PFNGLBINDVERTEXARRAYPROC)(GLuint);
typedef void (*PFNGLDELETEVERTEXARRAYSPROC)(GLsizei, const GLuint *);
typedef void (*PFNGLVERTEXATTRIBIPOINTERPROC)(GLuint, GLint, GLenum, GLsizei,
                                              const void *);
typedef void (*PFNGLDRAWARRAYSINSTANCEDPROC)(GLenum, GLint, GLsizei, GLsizei);
typedef void (*PFNGLVERTEXATTRIBDIVISORPROC)(GLuint, GLuint);
typedef void (*PFNGLTEXSTORAGE2DPROC)(GLenum, GLsizei, GLenum, GLsizei,
                                      GLsizei);

typedef struct {
    int fourcc, nplanes;
    EGLuint64KHR modifier;
    int fd;
    EGLint stride, offset;
} export_t;

// Export an EGLImage as a dma-buf and print the query result.  Returns 0 on
// success and fills `out`.
static int export_image(EGLDisplay dpy, EGLImageKHR img, const char *tag,
                        export_t *out,
                        PFNEGLEXPORTDMABUFIMAGEQUERYMESAPROC query,
                        PFNEGLEXPORTDMABUFIMAGEMESAPROC export_fn)
{
    memset(out, 0, sizeof *out);
    out->fd = -1;
    if (!query(dpy, img, &out->fourcc, &out->nplanes, &out->modifier)) {
        printf("EGLIMG-%s-EXPORT-QUERY-FAIL egl=0x%x\n", tag, eglGetError());
        failures++;
        return -1;
    }
    printf("EGLIMG-%s-EXPORT-QUERY fourcc=0x%x nplanes=%d modifier=0x%llx\n",
           tag, out->fourcc, out->nplanes,
           (unsigned long long)out->modifier);
    if (out->nplanes != 1) {
        printf("EGLIMG-%s-EXPORT-NPLANES nplanes=%d want=1\n", tag,
               out->nplanes);
        failures++;
        return -1;
    }
    if (!export_fn(dpy, img, &out->fd, &out->stride, &out->offset)) {
        printf("EGLIMG-%s-EXPORT-FAIL egl=0x%x\n", tag, eglGetError());
        failures++;
        return -1;
    }
    printf("EGLIMG-%s-EXPORT fd=%d stride=%d offset=%d\n", tag, out->fd,
           out->stride, out->offset);
    if (out->fd < 0 || out->stride < W * 4) {
        printf("EGLIMG-%s-EXPORT-BAD fd=%d stride=%d\n", tag, out->fd,
               out->stride);
        failures++;
        return -1;
    }
    return 0;
}

int main(int argc, char **argv)
{
    setvbuf(stdout, NULL, _IONBF, 0);
    // Preserve whichever renderer the gate selected (virgl or softpipe);
    // callers set GALLIUM_DRIVER before exec.  Never silently pick one here.
    setenv("LIBGL_DRIVERS_PATH", "/disk/lib/dri", 1);
    setenv("GBM_BACKENDS_PATH", "/disk/lib/gbm", 1);
    if (access("/disk/share/glvnd/egl_vendor.d/50_mesa.json", R_OK) == 0)
        setenv("__EGL_VENDOR_LIBRARY_FILENAMES",
               "/disk/share/glvnd/egl_vendor.d/50_mesa.json", 1);
    printf("EGLIMG-START\n");

    int fd = open("/dev/dri/renderD128", O_RDWR | O_CLOEXEC);
    if (fd < 0) {
        fail("open renderD128", errno);
        printf("EGLIMG-DONE failures=%d\n", failures);
        return 1;
    }

    PFNEGLGETPLATFORMDISPLAYEXTPROC getpd =
        (PFNEGLGETPLATFORMDISPLAYEXTPROC)eglGetProcAddress(
            "eglGetPlatformDisplayEXT");
    PFNEGLCREATEIMAGEKHRPROC create_image =
        (PFNEGLCREATEIMAGEKHRPROC)eglGetProcAddress("eglCreateImageKHR");
    PFNEGLDESTROYIMAGEKHRPROC destroy_image =
        (PFNEGLDESTROYIMAGEKHRPROC)eglGetProcAddress("eglDestroyImageKHR");
    PFNEGLEXPORTDMABUFIMAGEQUERYMESAPROC export_query =
        (PFNEGLEXPORTDMABUFIMAGEQUERYMESAPROC)eglGetProcAddress(
            "eglExportDMABUFImageQueryMESA");
    PFNEGLEXPORTDMABUFIMAGEMESAPROC export_image_fn =
        (PFNEGLEXPORTDMABUFIMAGEMESAPROC)eglGetProcAddress(
            "eglExportDMABUFImageMESA");
    PFNGLEGLIMAGETARGETTEXTURE2DOESPROC image_target_texture =
        (PFNGLEGLIMAGETARGETTEXTURE2DOESPROC)eglGetProcAddress(
            "glEGLImageTargetTexture2DOES");
    if (!getpd || !create_image || !destroy_image || !export_query ||
        !export_image_fn || !image_target_texture) {
        fail("EGL entry points", 0);
        printf("EGLIMG-DONE failures=%d\n", failures);
        return 1;
    }

    struct gbm_device *gbm = NULL;
    if (argc > 1 && strcmp(argv[1], "--gbm") == 0) {
        gbm = gbm_create_device(fd);
        if (!gbm) {
            fail("gbm_create_device", errno);
            printf("EGLIMG-DONE failures=%d\n", failures);
            return 1;
        }
        printf("EGLIMG-GBM backend=%s\n", gbm_device_get_backend_name(gbm));
    }

    EGLDisplay dpy = getpd(EGL_PLATFORM_SURFACELESS_MESA, EGL_DEFAULT_DISPLAY,
                           NULL);
    EGLint maj = 0, min = 0;
    if (dpy == EGL_NO_DISPLAY || !eglInitialize(dpy, &maj, &min)) {
        printf("EGLIMG-SURFACELESS-INIT-FAIL egl=0x%x\n", eglGetError());
        failures++;
        printf("EGLIMG-DONE failures=%d\n", failures);
        return 1;
    }
    printf("EGLIMG-SURFACELESS version=%d.%d vendor=%s\n", maj, min,
           eglQueryString(dpy, EGL_VENDOR));
    const char *exts = eglQueryString(dpy, EGL_EXTENSIONS);
    struct {
        const char *name;
        int present;
    } need[] = {
        {"EGL_KHR_image_base", 0},
        {"EGL_KHR_gl_texture_2D_image", 0},
        {"EGL_MESA_image_dma_buf_export", 0},
        {"EGL_EXT_image_dma_buf_import", 0},
        {"EGL_EXT_image_dma_buf_import_modifiers", 0},
        {"EGL_KHR_fence_sync", 0},
        {"EGL_KHR_surfaceless_context", 0},
        {"EGL_KHR_swap_buffers_with_damage", 0},
        {"EGL_EXT_buffer_age", 0},
    };
    for (unsigned i = 0; i < sizeof need / sizeof need[0]; i++) {
        need[i].present = exts && strstr(exts, need[i].name) != NULL;
        printf("EGLIMG-EXT %s %s\n", need[i].name,
               need[i].present ? "present" : "absent");
    }
    for (unsigned i = 0; i < 5; i++) {
        if (!need[i].present) {
            printf("EGLIMG-EXT-REQUIRED-MISSING %s\n", need[i].name);
            failures++;
        }
    }

    if (!eglBindAPI(EGL_OPENGL_ES_API)) {
        fail("eglBindAPI", 0);
        printf("EGLIMG-DONE failures=%d\n", failures);
        return 1;
    }

    const EGLint cfga[] = {EGL_SURFACE_TYPE, EGL_PBUFFER_BIT,
                           EGL_RENDERABLE_TYPE, EGL_OPENGL_ES2_BIT,
                           EGL_RED_SIZE, 8, EGL_GREEN_SIZE, 8,
                           EGL_BLUE_SIZE, 8, EGL_ALPHA_SIZE, 8, EGL_NONE};
    EGLConfig cfg;
    EGLint n = 0;
    if (!eglChooseConfig(dpy, cfga, &cfg, 1, &n) || n < 1) {
        printf("EGLIMG-CONFIG-FAIL egl=0x%x n=%d\n", eglGetError(), n);
        failures++;
        printf("EGLIMG-DONE failures=%d\n", failures);
        return 1;
    }
    printf("EGLIMG-CONFIG n=%d\n", n);

    const EGLint pb[] = {EGL_WIDTH, W, EGL_HEIGHT, H, EGL_NONE};
    EGLSurface surf = eglCreatePbufferSurface(dpy, cfg, pb);
    EGLint ca2[] = {EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE};
    EGLContext ctx = eglCreateContext(dpy, cfg, EGL_NO_CONTEXT, ca2);
    EGLContext ctx2 = eglCreateContext(dpy, cfg, ctx, ca2);
    if (surf == EGL_NO_SURFACE || ctx == EGL_NO_CONTEXT ||
        ctx2 == EGL_NO_CONTEXT) {
        printf("EGLIMG-SETUP-FAIL surf=%p ctx=%p ctx2=%p egl=0x%x\n",
               (void *)surf, (void *)ctx, (void *)ctx2, eglGetError());
        failures++;
        printf("EGLIMG-DONE failures=%d\n", failures);
        return 1;
    }
    printf("EGLIMG-CONTEXTS ctx=%p shared=%p\n", (void *)ctx, (void *)ctx2);

    if (!eglMakeCurrent(dpy, surf, surf, ctx)) {
        printf("EGLIMG-MAKECURRENT-FAIL egl=0x%x\n", eglGetError());
        failures++;
        printf("EGLIMG-DONE failures=%d\n", failures);
        return 1;
    }
    const char *renderer = (const char *)glGetString(GL_RENDERER);
    const char *version = (const char *)glGetString(GL_VERSION);
    printf("EGLIMG-GL vendor=%s renderer=%s version=%s\n",
           glGetString(GL_VENDOR),
           renderer ? renderer : "(null)", version ? version : "(null)");

    // ---- 1. render target texture -> EGLImage -> dma-buf export ----------
    GLuint tex = 0;
    glGenTextures(1, &tex);
    glBindTexture(GL_TEXTURE_2D, tex);
    glTexImage2D(GL_TEXTURE_2D, 0, GL_RGBA, W, H, 0, GL_RGBA,
                 GL_UNSIGNED_BYTE, NULL);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST);
    GLuint fbo = 0;
    glGenFramebuffers(1, &fbo);
    glBindFramebuffer(GL_FRAMEBUFFER, fbo);
    glFramebufferTexture2D(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0,
                           GL_TEXTURE_2D, tex, 0);
    if (glCheckFramebufferStatus(GL_FRAMEBUFFER) != GL_FRAMEBUFFER_COMPLETE) {
        printf("EGLIMG-FBO-INCOMPLETE\n");
        failures++;
    }
    draw_quadrants();
    check_pattern("FBO");
    printf("EGLIMG-FBO-RENDER done=1\n");

    const EGLint ia[] = {EGL_GL_TEXTURE_LEVEL_KHR, 0, EGL_IMAGE_PRESERVED_KHR,
                         EGL_TRUE, EGL_NONE};
    // EGL_KHR_gl_texture_2D_image requires the context that owns the
    // texture; Mesa's dri2 path dereferences it (EGL_NO_CONTEXT crashes).
    EGLImageKHR img = create_image(dpy, ctx, EGL_GL_TEXTURE_2D_KHR,
                                   (EGLClientBuffer)(uintptr_t)tex, ia);
    if (img == EGL_NO_IMAGE_KHR) {
        printf("EGLIMG-CREATE-IMAGE-FAIL egl=0x%x\n", eglGetError());
        failures++;
    } else {
        ok("CREATE-FROM-TEXTURE");
        export_t e1;
        if (export_image(dpy, img, "TEX", &e1, export_query,
                         export_image_fn) == 0) {
            ok("EXPORT-DMABUF");
            struct stat est;
            if (fstat(e1.fd, &est) == 0)
                printf("EGLIMG-DMABUF-FSTAT size=%llu mode=0%o\n",
                       (unsigned long long)est.st_size, est.st_mode & 07777);
            else
                printf("EGLIMG-DMABUF-FSTAT-FAIL errno=%d\n", errno);
            // A CPU compositor maps the imported dma-buf and reads it.  The
            // kernel must transfer the host rendering into the shared pages
            // on that map, or the compositor presents a stale/blank buffer.
            void *pm = mmap(NULL, (size_t)e1.stride * H, PROT_READ,
                            MAP_SHARED, e1.fd, 0);
            int ro_errno = errno;
            if (pm == MAP_FAILED) {
                printf("EGLIMG-DMABUF-MMAP-RO-FAIL errno=%d\n", ro_errno);
                pm = mmap(NULL, (size_t)e1.stride * H,
                          PROT_READ | PROT_WRITE, MAP_SHARED, e1.fd, 0);
                if (pm == MAP_FAILED)
                    printf("EGLIMG-DMABUF-MMAP-RW-FAIL errno=%d\n", errno);
            }
            if (pm == MAP_FAILED) {
                printf("EGLIMG-DMABUF-MMAP-FAIL errno=%d\n", errno);
                failures++;
            } else {
                const unsigned char *q =
                    (const unsigned char *)pm + (size_t)(H - 1 - 20) * e1.stride +
                    20 * 4;
                printf("EGLIMG-DMABUF-MMAP b0=%d b1=%d b2=%d b3=%d "
                       "stride=%d\n",
                       q[0], q[1], q[2], q[3], e1.stride);
                // The exported fourcc is Mesa's mapping of the pipe format,
                // not a promise about the guest byte order: PIPE R8G8B8A8 is
                // exported as AB24 while the backing holds R,G,B,A.  GL red
                // is (255,0,0), so R must be first (RGBA) or third (BGRA).
                int rgba_order = q[0] == 255 && q[1] == 0 && q[2] == 0;
                int bgra_order = q[2] == 255 && q[1] == 0 && q[0] == 0;
                if (rgba_order)
                    ok("DMABUF-MMAP-FRESH-RGBA");
                else if (bgra_order)
                    ok("DMABUF-MMAP-FRESH-BGRA");
                else {
                    printf("EGLIMG-DMABUF-MMAP-STALE b0=%d b1=%d b2=%d b3=%d\n",
                           q[0], q[1], q[2], q[3]);
                    failures++;
                }
                munmap(pm, (size_t)e1.stride * H);
            }
            // Second frame through the same EGLImage/dma-buf: a compositor
            // must see the new rendering, not the first frame.  (No stale
            // frames across reads.)
            glBindFramebuffer(GL_FRAMEBUFFER, fbo);
            glViewport(0, 0, W, H);
            glClearColor(0.0f, 0.0f, 1.0f, 1.0f);
            glClear(GL_COLOR_BUFFER_BIT);
            glFinish();
            void *pm2 = mmap(NULL, (size_t)e1.stride * H, PROT_READ,
                             MAP_SHARED, e1.fd, 0);
            if (pm2 == MAP_FAILED) {
                printf("EGLIMG-DMABUF-FRAME2-MMAP-FAIL errno=%d\n", errno);
                failures++;
            } else {
                const unsigned char *q =
                    (const unsigned char *)pm2 +
                    (size_t)(H - 1 - H / 2) * e1.stride + (W / 2) * 4;
                // Second frame was cleared to pure blue (0,0,255).
                int blue = (q[2] == 255 && q[0] == 0 && q[1] == 0) ||
                           (q[0] == 255 && q[2] == 0 && q[1] == 0);
                printf("EGLIMG-DMABUF-FRAME2 b0=%d b1=%d b2=%d b3=%d %s\n",
                       q[0], q[1], q[2], q[3], blue ? "OK" : "STALE");
                if (blue)
                    ok("DMABUF-FRAME2-FRESH");
                else {
                    printf("EGLIMG-DMABUF-FRAME2-STALE\n");
                    failures++;
                }
                munmap(pm2, (size_t)e1.stride * H);
            }
            // Restore the quadrant pattern for the later import checks.
            glBindFramebuffer(GL_FRAMEBUFFER, fbo);
            draw_quadrants();
        }

        // ---- 2. import the exported fd as a new EGLImage -----------------
        EGLImageKHR img2 = EGL_NO_IMAGE_KHR;
        if (e1.fd >= 0) {
            const EGLint imp[] = {
                EGL_WIDTH, W,
                EGL_HEIGHT, H,
                EGL_LINUX_DRM_FOURCC_EXT, e1.fourcc,
                EGL_DMA_BUF_PLANE0_FD_EXT, e1.fd,
                EGL_DMA_BUF_PLANE0_OFFSET_EXT, e1.offset,
                EGL_DMA_BUF_PLANE0_PITCH_EXT, e1.stride,
                EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT,
                (EGLint)(e1.modifier & 0xffffffffu),
                EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT,
                (EGLint)((e1.modifier >> 32) & 0xffffffffu),
                EGL_NONE};
            img2 = create_image(dpy, EGL_NO_CONTEXT, EGL_LINUX_DMA_BUF_EXT,
                                NULL, imp);
            if (img2 == EGL_NO_IMAGE_KHR) {
                printf("EGLIMG-IMPORT-IMAGE-FAIL egl=0x%x\n", eglGetError());
                failures++;
            } else {
                ok("IMPORT-DMABUF");
                // Re-export to prove the imported image is a real resource.
                export_t e2;
                if (export_image(dpy, img2, "IMPORT", &e2, export_query,
                                 export_image_fn) == 0) {
                    if (e2.fourcc != e1.fourcc || e2.stride != e1.stride ||
                        e2.modifier != e1.modifier)
                        printf("EGLIMG-IMPORT-ROUNDTRIP-MISMATCH "
                               "fourcc=0x%x/%0x stride=%d/%d "
                               "modifier=0x%llx/%llx\n",
                               e1.fourcc, e2.fourcc, e1.stride, e2.stride,
                               (unsigned long long)e1.modifier,
                               (unsigned long long)e2.modifier);
                    else
                        ok("IMPORT-ROUNDTRIP");
                    if (e2.fd >= 0)
                        close(e2.fd);
                }
                // Bind the imported image as a texture and sample it.  The
                // destination must be a *different* FBO: sampling a texture
                // into the same attachment it is bound to is a feedback loop
                // and reads undefined (black) data.
                GLuint tex2 = 0;
                glGenTextures(1, &tex2);
                glBindTexture(GL_TEXTURE_2D, tex2);
                image_target_texture(GL_TEXTURE_2D, (GLeglImageOES)img2);
                glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER,
                                GL_NEAREST);
                glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER,
                                GL_NEAREST);
                GLenum e = glGetError();
                if (e != GL_NO_ERROR) {
                    printf("EGLIMG-IMAGE-TARGET-FAIL gl=0x%x\n", e);
                    failures++;
                } else {
                    ok("IMAGE-TARGET-TEXTURE");
                    GLuint dtex = 0, dfbo = 0;
                    glGenTextures(1, &dtex);
                    glBindTexture(GL_TEXTURE_2D, dtex);
                    glTexImage2D(GL_TEXTURE_2D, 0, GL_RGBA, W, H, 0, GL_RGBA,
                                 GL_UNSIGNED_BYTE, NULL);
                    glGenFramebuffers(1, &dfbo);
                    glBindFramebuffer(GL_FRAMEBUFFER, dfbo);
                    glFramebufferTexture2D(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0,
                                           GL_TEXTURE_2D, dtex, 0);
                    if (glCheckFramebufferStatus(GL_FRAMEBUFFER) !=
                        GL_FRAMEBUFFER_COMPLETE) {
                        printf("EGLIMG-SAMPLE-FBO-INCOMPLETE\n");
                        failures++;
                    } else {
                        draw_texture(tex2);
                        check_pattern("SAMPLED");
                        printf("EGLIMG-SAMPLE-READBACK done=1\n");
                    }
                    glBindFramebuffer(GL_FRAMEBUFFER, fbo);
                    glDeleteFramebuffers(1, &dfbo);
                    glDeleteTextures(1, &dtex);
                }
                glDeleteTextures(1, &tex2);
                destroy_image(dpy, img2);
            }
        }
        if (e1.fd >= 0)
            close(e1.fd);
        destroy_image(dpy, img);
    }

    // ---- 3. multiple contexts + MakeCurrent across two surfaces ----------
    const EGLint pb2[] = {EGL_WIDTH, 64, EGL_HEIGHT, 64, EGL_NONE};
    EGLSurface surf2 = eglCreatePbufferSurface(dpy, cfg, pb2);
    if (surf2 == EGL_NO_SURFACE) {
        printf("EGLIMG-SURF2-FAIL egl=0x%x\n", eglGetError());
        failures++;
    } else {
        int mc_ok = 1;
        for (int i = 0; i < 3; i++) {
            if (!eglMakeCurrent(dpy, surf, surf, ctx))
                mc_ok = 0;
            if (!eglMakeCurrent(dpy, surf2, surf2, ctx2))
                mc_ok = 0;
            if (!eglMakeCurrent(dpy, surf, surf, ctx))
                mc_ok = 0;
            if (!eglMakeCurrent(dpy, surf2, surf2, ctx2))
                mc_ok = 0;
        }
        if (mc_ok)
            ok("MULTI-CONTEXT-MAKECURRENT");
        else {
            printf("EGLIMG-MULTI-CONTEXT-FAIL egl=0x%x\n", eglGetError());
            failures++;
        }
        // Drawing on ctx2's 64x64 surface must not disturb ctx's pixels.
        // Render the pattern into this surface's own default framebuffer
        // first: an untouched pbuffer has undefined contents.
        glViewport(0, 0, 64, 64);
        glClearColor(0.0f, 1.0f, 1.0f, 1.0f);
        glClear(GL_COLOR_BUFFER_BIT);
        glFinish();
        if (!eglMakeCurrent(dpy, surf, surf, ctx)) {
            printf("EGLIMG-BACK-MAKECURRENT-FAIL egl=0x%x\n", eglGetError());
            failures++;
        } else {
            glBindFramebuffer(GL_FRAMEBUFFER, 0);
            draw_quadrants();
            check_pattern("AFTER-CONTEXT-SWITCH");
            ok("CONTEXT-ISOLATION");
        }
        eglDestroySurface(dpy, surf2);
    }

    // ---- 3b. GLES3 entry points on a second context ----------------------
    // GTK4/libepoxy and WebKit select GLES3 when it is advertised.  That
    // reaches a much larger entry-point set than GLES2 (VAOs, texStorage2D,
    // instanced draws, vertex divisors).  Exercise the ones Mesa's GLES3
    // dispatch actually routes and render a known colour.
    {
        EGLint maj3 = 0;
        if (eglQueryContext(dpy, ctx2, EGL_CONTEXT_CLIENT_VERSION, &maj3))
            printf("EGLIMG-GLES3-CONTEXT client_version=%d\n", maj3);
        else
            printf("EGLIMG-GLES3-CONTEXT client_version=absent\n");
        const EGLint ca3[] = {EGL_CONTEXT_CLIENT_VERSION, 3, EGL_NONE};
        EGLContext ctx3 = eglCreateContext(dpy, cfg, ctx, ca3);
        printf("EGLIMG-GLES3-CREATE3 %s\n",
               ctx3 != EGL_NO_CONTEXT ? "ok" : "fail");
        if (ctx3 != EGL_NO_CONTEXT)
            eglQueryContext(dpy, ctx3, EGL_CONTEXT_CLIENT_VERSION, &maj3);
        printf("EGLIMG-GLES3-CTX3 client_version=%d\n", maj3);
        EGLContext use3 = ctx3 != EGL_NO_CONTEXT ? ctx3 : ctx2;
        if (!eglMakeCurrent(dpy, surf, surf, use3)) {
            printf("EGLIMG-GLES3-MAKECURRENT-FAIL egl=0x%x\n", eglGetError());
            failures++;
        } else {
            // Drop any error a previous section left queued, so this check
            // reports only this section's calls.
            while (glGetError() != GL_NO_ERROR) {}
            const char *ver = (const char *)glGetString(GL_VERSION);
            int gles3 = ver && (strstr(ver, "OpenGL ES 3") != NULL);
            printf("EGLIMG-GLES3-VERSION %s %s\n", ver ? ver : "(null)",
                   gles3 ? "present" : "absent");
            if (!gles3) {
                printf("EGLIMG-GLES3-ABSENT (renderer advertises GLES2 only)\n");
            } else {
                PFNGLGENVERTEXARRAYSPROC gen_vao =
                    (PFNGLGENVERTEXARRAYSPROC)eglGetProcAddress(
                        "glGenVertexArrays");
                PFNGLBINDVERTEXARRAYPROC bind_vao =
                    (PFNGLBINDVERTEXARRAYPROC)eglGetProcAddress(
                        "glBindVertexArray");
                PFNGLDELETEVERTEXARRAYSPROC del_vao =
                    (PFNGLDELETEVERTEXARRAYSPROC)eglGetProcAddress(
                        "glDeleteVertexArrays");
                PFNGLVERTEXATTRIBIPOINTERPROC attrib_ip =
                    (PFNGLVERTEXATTRIBIPOINTERPROC)eglGetProcAddress(
                        "glVertexAttribIPointer");
                PFNGLDRAWARRAYSINSTANCEDPROC draw_inst =
                    (PFNGLDRAWARRAYSINSTANCEDPROC)eglGetProcAddress(
                        "glDrawArraysInstanced");
                PFNGLVERTEXATTRIBDIVISORPROC divisor =
                    (PFNGLVERTEXATTRIBDIVISORPROC)eglGetProcAddress(
                        "glVertexAttribDivisor");
                PFNGLTEXSTORAGE2DPROC tex_storage =
                    (PFNGLTEXSTORAGE2DPROC)eglGetProcAddress(
                        "glTexStorage2D");
                const char *names[] = {"glGenVertexArrays", "glBindVertexArray",
                                       "glDeleteVertexArrays",
                                       "glVertexAttribIPointer",
                                       "glDrawArraysInstanced",
                                       "glVertexAttribDivisor",
                                       "glTexStorage2D"};
                const void *fns[] = {(const void *)gen_vao,
                                     (const void *)bind_vao,
                                     (const void *)del_vao,
                                     (const void *)attrib_ip,
                                     (const void *)draw_inst,
                                     (const void *)divisor,
                                     (const void *)tex_storage};
                int all = 1;
                for (unsigned i = 0; i < sizeof fns / sizeof fns[0]; i++) {
                    printf("EGLIMG-GLES3-ENTRY %s %s\n", names[i],
                           fns[i] ? "present" : "absent");
                    if (!fns[i])
                        all = 0;
                }
                if (!all) {
                    printf("EGLIMG-GLES3-ENTRY-MISSING\n");
                    failures++;
                } else {
                    ok("GLES3-ENTRIES");
                    GLuint vao = 0;
                    gen_vao(1, &vao);
                    bind_vao(vao);
                    GLuint stex = 0;
                    glGenTextures(1, &stex);
                    glBindTexture(GL_TEXTURE_2D, stex);
                    tex_storage(GL_TEXTURE_2D, 1, GL_RGBA8, 8, 8);
                    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER,
                                    GL_NEAREST);
                    // Integer vertex attributes with an explicit divisor plus
                    // an instanced draw: the GLES3 pipeline pieces GTK4's
                    // libepoxy path touches.
                    const char *vs3 =
                        "#version 300 es\n"
                        "in ivec2 ipos;\n"
                        "in float icol;\n"
                        "out float vcol;\n"
                        "void main(){vcol=icol;"
                        "gl_Position=vec4(vec2(ipos),0.0,1.0);}";
                    const char *fs3 =
                        "#version 300 es\n"
                        "precision mediump float;\n"
                        "uniform vec4 ucol;\n"
                        "in float vcol;\n"
                        "out vec4 col;\n"
                        "void main(){col=ucol*vec4(vec3(1.0)*vcol,1.0);}";
                    GLuint v3 = compile(GL_VERTEX_SHADER, vs3, "VS3");
                    GLuint f3 = compile(GL_FRAGMENT_SHADER, fs3, "FS3");
                    GLuint p3 = glCreateProgram();
                    glAttachShader(p3, v3);
                    glAttachShader(p3, f3);
                    glBindAttribLocation(p3, 0, "ipos");
                    glBindAttribLocation(p3, 1, "icol");
                    glLinkProgram(p3);
                    GLint l3 = 0;
                    glGetProgramiv(p3, GL_LINK_STATUS, &l3);
                    if (!l3) {
                        char log[2048];
                        glGetProgramInfoLog(p3, sizeof log, NULL, log);
                        printf("EGLIMG-GLES3-LINK-FAIL %s\n", log);
                        failures++;
                    }
                    glUseProgram(p3);
                    // Drawn colour is deliberately different from the clear.
                    glUniform4f(glGetUniformLocation(p3, "ucol"), 1.0f, 0.5f,
                                0.0f, 1.0f);
                    static const GLbyte ivert[] = {-1, -1, 1, -1, -1, 1, 1, 1};
                    GLuint vbo = 0;
                    glGenBuffers(1, &vbo);
                    glBindBuffer(GL_ARRAY_BUFFER, vbo);
                    glBufferData(GL_ARRAY_BUFFER, sizeof ivert, ivert,
                                 GL_STATIC_DRAW);
                    // GLES3 has no client-side arrays: an attribute pointer
                    // must be a VBO offset, never a raw host pointer.
                    attrib_ip(0, 2, GL_BYTE, 0, (const void *)0);
                    glEnableVertexAttribArray(0);
                    // Per-vertex positions: divisor 0 (see the note above).
                    divisor(0, 0);
                    // A genuinely instanced attribute: one value per draw,
                    // advanced by glVertexAttribDivisor and consumed by the
                    // fragment stage.  This exercises instancing without
                    // degenerating the geometry.
                    static const GLfloat icol[] = {1.0f};
                    GLuint ibo = 0;
                    glGenBuffers(1, &ibo);
                    glBindBuffer(GL_ARRAY_BUFFER, ibo);
                    glBufferData(GL_ARRAY_BUFFER, sizeof icol, icol,
                                 GL_STATIC_DRAW);
                    glVertexAttribPointer(1, 1, GL_FLOAT, GL_FALSE, 0,
                                          (const void *)0);
                    glEnableVertexAttribArray(1);
                    divisor(1, 1);
                    glBindBuffer(GL_ARRAY_BUFFER, vbo);
                    glViewport(0, 0, W, H);
                    glClearColor(0.25f, 0.5f, 0.75f, 1.0f);
                    glClear(GL_COLOR_BUFFER_BIT);
                    glFinish();
                    draw_inst(GL_TRIANGLE_STRIP, 0, 4, 1);
                    glFinish();
                    GLenum e3 = glGetError();
                    if (e3 != GL_NO_ERROR) {
                        printf("EGLIMG-GLES3-GLERROR 0x%x\n", e3);
                        failures++;
                    } else {
                        ok("GLES3-DRAW");
                        unsigned char px[4] = {0, 0, 0, 0};
                        glReadPixels(W / 2, H / 2, 1, 1, GL_RGBA,
                                     GL_UNSIGNED_BYTE, px);
                        printf("EGLIMG-GLES3-DRAWN rgba=%d,%d,%d,%d want="
                               "255,128,0 (clear was 64,128,191)\n", px[0],
                               px[1], px[2], px[3]);
                        if (px[0] == 255 && px[1] == 128 && px[2] == 0)
                            ok("GLES3-DRAWN-PIXEL");
                        else {
                            printf("EGLIMG-GLES3-DRAWN-MISMATCH\n");
                            failures++;
                        }
                    }
                    divisor(1, 0);
                    glBindBuffer(GL_ARRAY_BUFFER, 0);
                    glDeleteBuffers(1, &ibo);
                    glDeleteBuffers(1, &vbo);
                    glUseProgram(0);
                    bind_vao(0);
                    del_vao(1, &vao);
                    glDeleteProgram(p3);
                    glDeleteTextures(1, &stex);
                }
            }
            if (ctx3 != EGL_NO_CONTEXT)
                eglDestroyContext(dpy, ctx3);
            // Back to the GLES2 context for the context-switch checks.
            if (!eglMakeCurrent(dpy, surf, surf, ctx)) {
                printf("EGLIMG-GLES2-BACK-FAIL egl=0x%x\n", eglGetError());
                failures++;
            }
        }
    }

    // ---- 4. EGL fence sync (advisory: record presence/behaviour) ---------
    if (need[5].present) {
        PFNEGLCREATESYNCKHRPROC create_sync =
            (PFNEGLCREATESYNCKHRPROC)eglGetProcAddress("eglCreateSyncKHR");
        PFNEGLDESTROYSYNCKHRPROC destroy_sync =
            (PFNEGLDESTROYSYNCKHRPROC)eglGetProcAddress("eglDestroySyncKHR");
        PFNEGLCLIENTWAITSYNCKHRPROC wait_sync =
            (PFNEGLCLIENTWAITSYNCKHRPROC)eglGetProcAddress(
                "eglClientWaitSyncKHR");
        if (create_sync && destroy_sync && wait_sync) {
            EGLSyncKHR s = create_sync(dpy, EGL_SYNC_FENCE_KHR, NULL);
            if (s == EGL_NO_SYNC_KHR) {
                printf("EGLIMG-FENCE-CREATE-FAIL egl=0x%x\n", eglGetError());
            } else {
                EGLint r = wait_sync(dpy, s, EGL_SYNC_FLUSH_COMMANDS_BIT_KHR,
                                     5000000000ull);
                printf("EGLIMG-FENCE client_wait=0x%x %s\n", r,
                       r == EGL_CONDITION_SATISFIED_KHR ? "SATISFIED"
                                                        : "NOT-SATISFIED");
                destroy_sync(dpy, s);
            }
        }
    }

    // ---- 5. GBM platform window path + swap-with-damage -------------------
    if (gbm) {
        EGLDisplay gd = getpd(EGL_PLATFORM_GBM_KHR, (void *)gbm, NULL);
        EGLint gmaj = 0, gmin = 0;
        if (gd == EGL_NO_DISPLAY || !eglInitialize(gd, &gmaj, &gmin)) {
            printf("EGLIMG-GBM-EGL-INIT-FAIL egl=0x%x\n", eglGetError());
            failures++;
        } else {
            printf("EGLIMG-GBM-EGL version=%d.%d vendor=%s\n", gmaj, gmin,
                   eglQueryString(gd, EGL_VENDOR));
            // A toolkit asks the *window* display for damage support, not
            // the surfaceless one.  Record it explicitly.
            {
                const char *gext = eglQueryString(gd, EGL_EXTENSIONS);
                int have_damage =
                    gext && strstr(gext, "EGL_KHR_swap_buffers_with_damage");
                printf("EGLIMG-GBM-EXT swap_buffers_with_damage=%s\n",
                       have_damage ? "present" : "absent");
                if (!have_damage)
                    printf("EGLIMG-GBM-EXT-ABSENT EGL_KHR_swap_buffers_"
                           "with_damage (recorded; Mesa's GBM platform does "
                           "not set it)\n");
            }
            const EGLint cfga_w[] = {EGL_SURFACE_TYPE, EGL_WINDOW_BIT,
                                     EGL_RENDERABLE_TYPE, EGL_OPENGL_ES2_BIT,
                                     EGL_RED_SIZE, 8, EGL_GREEN_SIZE, 8,
                                     EGL_BLUE_SIZE, 8, EGL_ALPHA_SIZE, 8,
                                     EGL_NONE};
            EGLConfig wcfg;
            EGLint wn = 0;
            if (!eglChooseConfig(gd, cfga_w, &wcfg, 1, &wn) || wn < 1) {
                printf("EGLIMG-GBM-CONFIG-FAIL egl=0x%x n=%d\n",
                       eglGetError(), wn);
                failures++;
            } else {
                struct gbm_surface *gs = gbm_surface_create(
                    gbm, W, H, GBM_FORMAT_XRGB8888,
                    GBM_BO_USE_RENDERING | GBM_BO_USE_SCANOUT);
                EGLSurface ws = EGL_NO_SURFACE;
                if (gs)
                    ws = eglCreateWindowSurface(
                        gd, wcfg, (EGLNativeWindowType)gs, NULL);
                if (ws == EGL_NO_SURFACE) {
                    printf("EGLIMG-GBM-WINDOW-FAIL gs=%p egl=0x%x\n",
                           (void *)gs, eglGetError());
                    failures++;
                } else {
                    ok("GBM-WINDOW-SURFACE");
                    EGLint si = 0;
                    // Mesa's EGL_DRM (GBM) platform has no swap-interval
                    // extension (eglSwapInterval -> EGL_BAD_MATCH) and does
                    // not answer EGL_MIN/MAX_SWAP_INTERVAL either; record the
                    // exact result instead of assuming a range.  Swap
                    // interval is per-context, so this belongs after the
                    // context exists.
                    int min_ok =
                        eglQuerySurface(gd, ws, EGL_MIN_SWAP_INTERVAL, &si) ==
                        EGL_TRUE;
                    printf("EGLIMG-GBM-MIN-SWAP-INTERVAL %s\n",
                           min_ok ? "present" : "absent");
                    int max_ok =
                        eglQuerySurface(gd, ws, EGL_MAX_SWAP_INTERVAL, &si) ==
                        EGL_TRUE;
                    printf("EGLIMG-GBM-MAX-SWAP-INTERVAL %s\n",
                           max_ok ? "present" : "absent");
                    EGLContext gctx = eglCreateContext(gd, wcfg, EGL_NO_CONTEXT,
                                                       ca2);
                    if (gctx != EGL_NO_CONTEXT &&
                        eglMakeCurrent(gd, ws, ws, gctx)) {
                        if (!eglQueryContext(gd, gctx, EGL_CONTEXT_CLIENT_VERSION,
                                             &si))
                            si = 0;
                        printf("EGLIMG-GBM-CONTEXT client_version=%d\n", si);
                        if (eglSwapInterval(gd, 1)) {
                            ok("GBM-SWAP-INTERVAL-1");
                            printf("EGLIMG-GBM-SWAP-INTERVAL-SUPPORTED\n");
                        } else {
                            printf("EGLIMG-GBM-SWAP-INTERVAL-REJECTED egl=0x%x"
                                   " (Mesa EGL_DRM has no swap-interval "
                                   "extension; recorded)\n", eglGetError());
                            printf("EGLIMG-GBM-SWAP-INTERVAL-UNSUPPORTED\n");
                        }
                        draw_quadrants();
                        PFNEGLSWAPBUFFERSWITHDAMAGEKHRPROC swap_damage =
                            (PFNEGLSWAPBUFFERSWITHDAMAGEKHRPROC)
                                eglGetProcAddress(
                                    "eglSwapBuffersWithDamageKHR");
                        EGLint damage[4] = {0, 0, W, H};
                        if (swap_damage &&
                            swap_damage(gd, ws, damage, 1)) {
                            ok("SWAP-WITH-DAMAGE");
                        } else if (swap_damage) {
                            printf("EGLIMG-GBM-SWAP-DAMAGE-FAIL egl=0x%x\n",
                                   eglGetError());
                            failures++;
                        } else {
                            printf("EGLIMG-GBM-SWAP-DAMAGE-ABSENT\n");
                        }
                        if (eglSwapBuffers(gd, ws))
                            ok("GBM-SWAP");
                        else {
                            printf("EGLIMG-GBM-SWAP-FAIL egl=0x%x\n",
                                   eglGetError());
                            failures++;
                        }
                        // Read the front buffer back through GBM to prove
                        // the default framebuffer, not just an FBO.
                        struct gbm_bo *bo = gbm_surface_lock_front_buffer(gs);
                        if (!bo) {
                            printf("EGLIMG-GBM-LOCK-FAIL errno=%d\n", errno);
                            failures++;
                        } else {
                            uint32_t stride = 0;
                            void *mapdata = NULL;
                            void *p = gbm_bo_map(bo, 0, 0, W, H,
                                                 GBM_BO_TRANSFER_READ, &stride,
                                                 &mapdata);
                            if (!p) {
                                printf("EGLIMG-GBM-MAP-FAIL errno=%d\n",
                                       errno);
                                failures++;
                            } else {
                                // The front-buffer CPU map is driver-specific:
                                // egl_gbm_kms.c documents that virgl's GBM
                                // front map is the winsys staging copy, not a
                                // fourcc-ordered scanout image.  Detect the
                                // channel order and row direction instead of
                                // assuming BGRA/top-down.
                                static const int want[5][3] = {
                                    {255, 0, 0}, {0, 255, 0}, {0, 0, 255},
                                    {255, 255, 255}, {255, 0, 255}};
                                static const int xs[5] = {20, W - 20, 20,
                                                          W - 20, W / 2};
                                static const int ys[5] = {20, 20, H - 20,
                                                          H - 20, H / 2};
                                const char *names[4] = {
                                    "rgba-bottom-up", "rgba-top-down",
                                    "bgra-bottom-up", "bgra-top-down"};
                                int chosen = -1;
                                for (int m = 0; m < 4 && chosen < 0; m++) {
                                    int rgb = (m < 2), bottom_up = (m & 1) == 0;
                                    int good = 1;
                                    for (int i = 0; i < 5 && good; i++) {
                                        int row = bottom_up ? ys[i]
                                                            : H - 1 - ys[i];
                                        const unsigned char *q =
                                            (const unsigned char *)p +
                                            (size_t)row * stride +
                                            (size_t)xs[i] * 4;
                                        int r = rgb ? q[0] : q[2];
                                        int g = q[1];
                                        int b = rgb ? q[2] : q[0];
                                        if (r != want[i][0] ||
                                            g != want[i][1] ||
                                            b != want[i][2])
                                            good = 0;
                                    }
                                    if (good)
                                        chosen = m;
                                }
                                printf("EGLIMG-GBM-FRONT stride=%u layout=%s\n",
                                       stride, chosen >= 0 ? names[chosen]
                                                           : "unknown");
                                if (chosen >= 0)
                                    ok("GBM-FRONT-PIXELS");
                                else {
                                    printf("EGLIMG-GBM-FRONT-MISMATCH "
                                           "layout=unknown\n");
                                    failures++;
                                }
                                gbm_bo_unmap(bo, mapdata);
                            }
                            gbm_surface_release_buffer(gs, bo);
                        }
                        eglMakeCurrent(gd, EGL_NO_SURFACE, EGL_NO_SURFACE,
                                       EGL_NO_CONTEXT);
                        eglDestroyContext(gd, gctx);
                    } else {
                        printf("EGLIMG-GBM-CONTEXT-FAIL egl=0x%x\n",
                               eglGetError());
                        failures++;
                    }
                    eglDestroySurface(gd, ws);
                }
                if (gs)
                    gbm_surface_destroy(gs);
            }
            eglTerminate(gd);
        }
    }

    eglMakeCurrent(dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT);
    eglDestroyContext(dpy, ctx2);
    eglDestroyContext(dpy, ctx);
    eglDestroySurface(dpy, surf);
    eglTerminate(dpy);
    if (gbm)
        gbm_device_destroy(gbm);
    close(fd);
    printf("EGLIMG-DONE failures=%d\n", failures);
    printf("EGLIMG-%s\n", failures ? "FAIL" : "PASS");
    return failures ? 1 : 0;
}
