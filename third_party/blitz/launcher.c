/*
 * Minimal FerrumOS Linux-ABI launcher for the Blitz prototype.
 *
 * The Blitz shared object's PT_LOAD span is ~13.4 MiB, which does not fit the
 * FerrumOS 4..16 MiB Linux low window (12 MiB image cap).  The Linux ABI's
 * ld.so/dlopen path maps shared objects in the high arena, so this tiny
 * dynamically linked glibc program loads the renderer and calls its C ABI.
 *
 * Usage:
 *   blitz-launch LIBBLITZ_FERRUM.SO HTML OUT.ppm [WIDTH] [HEIGHT]
 */
#include <dlfcn.h>
#include <stdio.h>
#include <stdlib.h>

typedef int (*blitz_render_file_fn)(const char *, const char *, unsigned, unsigned);

int main(int argc, char **argv) {
    if (argc < 4) {
        fprintf(stderr,
                "usage: %s LIBBLITZ_FERRUM.SO HTML OUT.ppm [WIDTH] [HEIGHT]\n",
                argv[0]);
        return 2;
    }

    const char *so_path = argv[1];
    const char *html_path = argv[2];
    const char *out_path = argv[3];
    unsigned width = argc > 4 ? (unsigned)strtoul(argv[4], NULL, 10) : 640;
    unsigned height = argc > 5 ? (unsigned)strtoul(argv[5], NULL, 10) : 480;

    printf("BLITZ-LAUNCHER dlopen %s\n", so_path);
    fflush(stdout);

    void *handle = dlopen(so_path, RTLD_NOW | RTLD_LOCAL);
    if (handle == NULL) {
        fprintf(stderr, "BLITZ-LAUNCHER dlopen failed: %s\n", dlerror());
        return 1;
    }

    blitz_render_file_fn render = (blitz_render_file_fn)dlsym(handle, "blitz_render_file");
    if (render == NULL) {
        fprintf(stderr, "BLITZ-LAUNCHER dlsym failed: %s\n", dlerror());
        return 1;
    }

    printf("BLITZ-LAUNCHER render %s -> %s %ux%u\n", html_path, out_path, width, height);
    fflush(stdout);

    int rc = render(html_path, out_path, width, height);
    printf("BLITZ-LAUNCHER rc=%d\n", rc);
    fflush(stdout);

    /* Deliberately no dlclose: the process exits immediately and unloading a
       Rust cdylib would run TLS/atelib destructors for no benefit. */
    return rc == 0 ? 0 : 1;
}
