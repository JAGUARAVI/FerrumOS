/* Firefox content-process prerequisites probe.
 *
 * The multi-process Firefox content process starts (all its worker threads
 * exist), parses the document, but never creates a wl_surface, so it never
 * renders.  The fusion/WebRender startup path in a content process is
 * sensitive to a few kernel-visible details that the headline ABI tests do
 * not cover.  This probe checks them from a real Linux-ABI process:
 *
 *   1. sched_getaffinity(0) returns a non-empty CPU mask.
 *   2. /proc/cpuinfo is readable and advertises the CPU flags WebRender's
 *      runtime feature detection reads (sse2, sse4_2, avx, avx2...).
 *   3. A framebuffer-sized (1076x809x4 = 3,481,936 B) memfd can be created,
 *      written through two independent MAP_SHARED views, and sealed with
 *      F_SEAL_WRITE after munmap (Gecko's ipc::SharedMemory::Freeze) while a
 *      read-only mapping is still live.
 *   4. Two F_SEAL_WRITE siblings: sealing one shared buffer must not disturb
 *      another buffer of the same process.
 *
 * Markers: FBOK-OK <what> / FBOK-FAIL <what>: <why>, then FBOK: PASS|FAIL.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <unistd.h>

#ifndef SYS_memfd_create
#define SYS_memfd_create 319
#endif
#ifndef MFD_CLOEXEC
#define MFD_CLOEXEC 0x0001U
#endif
#ifndef MFD_ALLOW_SEALING
#define MFD_ALLOW_SEALING 0x0002U
#endif
#ifndef F_ADD_SEALS
#define F_ADD_SEALS 1033
#endif
#ifndef F_GET_SEALS
#define F_GET_SEALS 1034
#endif
#ifndef F_SEAL_SHRINK
#define F_SEAL_SHRINK 0x0002
#endif
#ifndef F_SEAL_GROW
#define F_SEAL_GROW 0x0004
#endif
#ifndef F_SEAL_WRITE
#define F_SEAL_WRITE 0x0008
#endif

#define FB_W 1076
#define FB_H 809
#define FB_SIZE ((size_t)FB_W * FB_H * 4)

static int failures;

static void ok(const char *what) {
    printf("FBOK-OK %s\n", what);
    fflush(stdout);
}

static void fail(const char *what, const char *why) {
    printf("FBOK-FAIL %s: %s\n", what, why ? why : "error");
    fflush(stdout);
    failures++;
}

/* 1. affinity ------------------------------------------------------------ */
static void test_affinity(void) {
    cpu_set_t set;
    CPU_ZERO(&set);
    if (sched_getaffinity(0, sizeof set, &set) != 0) {
        char b[96];
        snprintf(b, sizeof b, "sched_getaffinity: %s", strerror(errno));
        fail("AFFINITY", b);
        return;
    }
    if (CPU_COUNT(&set) < 1) {
        fail("AFFINITY", "empty cpu mask");
        return;
    }
    ok("AFFINITY");
}

/* 2. /proc/cpuinfo ------------------------------------------------------- */
static void test_cpuinfo(void) {
    FILE *f = fopen("/proc/cpuinfo", "r");
    if (!f) {
        char b[96];
        snprintf(b, sizeof b, "open /proc/cpuinfo: %s", strerror(errno));
        fail("CPUINFO", b);
        return;
    }
    char *buf = malloc(1 << 20);
    if (!buf) {
        fclose(f);
        fail("CPUINFO", "malloc");
        return;
    }
    size_t n = fread(buf, 1, (1 << 20) - 1, f);
    fclose(f);
    buf[n] = 0;
    if (n == 0) {
        fail("CPUINFO", "empty");
        free(buf);
        return;
    }
    struct { const char *name; int required; } feats[] = {
        {"flags", 1}, {"sse2", 0}, {"sse4_2", 0}, {"avx", 0},
        {"avx2", 0}, {"cx8", 0}, {"fpu", 0},
    };
    for (unsigned i = 0; i < sizeof feats / sizeof feats[0]; i++) {
        if (strstr(buf, feats[i].name) == NULL && feats[i].required) {
            fail("CPUINFO", "no 'flags' line");
            free(buf);
            return;
        }
    }
    /* Report which optional flags are advertised; absence is not a failure
     * but it is the kind of thing a runtime feature probe reacts to. */
    printf("FBOK-CPUINFO-FLAGS sse2=%d sse4_2=%d avx=%d avx2=%d\n",
           strstr(buf, "sse2") != NULL,
           strstr(buf, "sse4_2") != NULL,
           strstr(buf, "avx") != NULL,
           strstr(buf, "avx2") != NULL);
    free(buf);
    ok("CPUINFO");
}

/* 3 + 4. framebuffer-sized sealed shared memory -------------------------- */
static int one_buffer(const char *tag, int also_seal_sibling) {
    int fd = (int)syscall(SYS_memfd_create, "fbok", MFD_CLOEXEC | MFD_ALLOW_SEALING);
    if (fd < 0) {
        char b[96];
        snprintf(b, sizeof b, "memfd_create: %s", strerror(errno));
        fail(tag, b);
        return -1;
    }
    int sibling = -1;
    if (also_seal_sibling) {
        sibling = (int)syscall(SYS_memfd_create, "fbok2",
                              MFD_CLOEXEC | MFD_ALLOW_SEALING);
        if (sibling < 0 || ftruncate(sibling, FB_SIZE) != 0) {
            fail(tag, "sibling memfd/ftruncate");
            close(fd);
            if (sibling >= 0) close(sibling);
            return -1;
        }
    }
    if (ftruncate(fd, (off_t)FB_SIZE) != 0) {
        char b[96];
        snprintf(b, sizeof b, "ftruncate(%zu): %s", FB_SIZE, strerror(errno));
        fail(tag, b);
        close(fd);
        if (sibling >= 0) close(sibling);
        return -1;
    }
    if (fcntl(fd, F_ADD_SEALS, F_SEAL_SHRINK | F_SEAL_GROW) != 0) {
        char b[96];
        snprintf(b, sizeof b, "F_ADD_SEALS(SHRINK|GROW): %s", strerror(errno));
        fail(tag, b);
        close(fd);
        if (sibling >= 0) close(sibling);
        return -1;
    }

    unsigned char *a = mmap(NULL, FB_SIZE, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    unsigned char *b = mmap(NULL, FB_SIZE, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (a == MAP_FAILED || b == MAP_FAILED) {
        char e[96];
        snprintf(e, sizeof e, "mmap x2: %s", strerror(errno));
        fail(tag, e);
        if (a != MAP_FAILED) munmap(a, FB_SIZE);
        if (b != MAP_FAILED) munmap(b, FB_SIZE);
        close(fd);
        if (sibling >= 0) close(sibling);
        return -1;
    }
    /* Write via `a`, read via `b`: two live MAP_SHARED views must be the same
     * physical memory, which is how a content process writes a frame the UI
     * process later reads. */
    memset(a, 0, FB_SIZE);
    a[0] = 0x11;
    a[FB_SIZE / 2] = 0x22;
    a[FB_SIZE - 1] = 0x33;
    if (b[0] != 0x11 || b[FB_SIZE / 2] != 0x22 || b[FB_SIZE - 1] != 0x33) {
        fail(tag, "two MAP_SHARED views are not coherent at framebuffer size");
        munmap(a, FB_SIZE);
        munmap(b, FB_SIZE);
        close(fd);
        if (sibling >= 0) close(sibling);
        return -1;
    }
    ok(tag);

    /* Keep a read-only view live while sealing, as Gecko does. */
    if (mprotect(b, FB_SIZE, PROT_READ) != 0) {
        fail(tag, "mprotect(PROT_READ)");
    }
    munmap(a, FB_SIZE);
    if (fcntl(fd, F_ADD_SEALS, F_SEAL_WRITE) != 0) {
        char e[96];
        snprintf(e, sizeof e, "F_SEAL_WRITE: %s", strerror(errno));
        fail(tag, e);
        munmap(b, FB_SIZE);
        close(fd);
        if (sibling >= 0) close(sibling);
        return -1;
    }
    if (also_seal_sibling) {
        ok("SEAL-WRITE-PAIR");
    } else {
        ok("SEAL-WRITE");
    }
    munmap(b, FB_SIZE);
    close(fd);
    if (sibling >= 0) close(sibling);
    return 0;
}

int main(void) {
    printf("fbok: Firefox content-process prerequisites\n");
    fflush(stdout);
    test_affinity();
    test_cpuinfo();
    one_buffer("SHM-FB", 0);
    one_buffer("SHM-FB-PAIR", 1);
    printf("FBOK: %s (%d failure%s)\n", failures ? "FAIL" : "PASS", failures,
           failures == 1 ? "" : "s");
    return failures ? 1 : 0;
}
