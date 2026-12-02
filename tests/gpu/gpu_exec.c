/* gpu-exec: run a real GL/GLES/GLX client with the FerrumOS guest Mesa paths.
 *
 * The staging layout differs from a normal Linux host: Mesa's DSOs live in
 * /disk/lib, the gallium drivers in /disk/lib/dri and the GBM backend in
 * /disk/lib/gbm.  The in-tree probes set those variables themselves; this
 * tiny launcher does it for unmodified host clients such as eglinfo,
 * es2_info, glxinfo and glxgears.
 *
 * Usage:
 *   gpu-exec [KEY=VALUE ...] -- PROGRAM [ARG ...]
 *
 * The caller selects the platform, e.g.
 *   gpu-exec EGL_PLATFORM=surfaceless -- /disk/bin/eglinfo -B
 *   gpu-exec -- /disk/bin/glxinfo -B
 *
 * It forces the virgl driver.  A GPU gate must never silently accept a
 * guest softpipe/llvmpipe fallback; the harness separately rejects a
 * non-virgl renderer string.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

int main(int argc, char **argv) {
    int i = 1;
    for (; i < argc; i++) {
        if (strcmp(argv[i], "--") == 0) {
            i++;
            break;
        }
        if (strchr(argv[i], '=') == NULL) {
            break;
        }
        char *eq = strchr(argv[i], '=');
        char key[128];
        size_t n = (size_t)(eq - argv[i]);
        if (n == 0 || n >= sizeof(key)) {
            fprintf(stderr, "gpu-exec: bad assignment %s\n", argv[i]);
            return 2;
        }
        memcpy(key, argv[i], n);
        key[n] = 0;
        if (setenv(key, eq + 1, 1) != 0) {
            fprintf(stderr, "gpu-exec: setenv %s: %s\n", key, strerror(errno));
            return 2;
        }
    }
    if (i >= argc) {
        fprintf(stderr, "usage: gpu-exec [KEY=VALUE ...] -- PROGRAM [ARG ...]\n");
        return 2;
    }

    setenv("LIBGL_DRIVERS_PATH", "/disk/lib/dri", 1);
    setenv("GBM_BACKENDS_PATH", "/disk/lib/gbm", 1);
    setenv("__EGL_VENDOR_LIBRARY_FILENAMES",
           "/disk/share/glvnd/egl_vendor.d/50_mesa.json", 1);
    setenv("MESA_LOADER_DRIVER_OVERRIDE", "virtio_gpu", 1);
    setenv("GALLIUM_DRIVER", "virgl", 1);
    /* glvnd loads libGLX_<vendor>.so.0; the staged Mesa vendor is
     * /disk/lib/libGLX_mesa.so.0.  Be explicit instead of relying on the
     * library's compiled default. */
    setenv("__GLX_VENDOR_LIBRARY_NAME", "mesa", 1);
    unsetenv("LIBGL_ALWAYS_SOFTWARE");

    printf("GPU-EXEC program=%s uid=%d\n", argv[i], (int)getuid());
    fflush(stdout);
    execv(argv[i], &argv[i]);
    fprintf(stderr, "gpu-exec: exec %s failed: %s\n", argv[i], strerror(errno));
    return 127;
}
