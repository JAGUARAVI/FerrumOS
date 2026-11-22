/* Linux memory-management probe for FerrumOS.
 *
 * Exercises the calls glibc and Firefox-class workloads depend on:
 *   - real munmap (release anonymous pages, split/remove VMAs)
 *   - mremap grow/shrink in place and MREMAP_FIXED move
 *   - mincore residency bytes
 *   - mlock/munlock/mlock2 (advisory in this kernel, but the ABI must work)
 *   - madvise(MADV_DONTNEED) on anonymous and file-backed private memory
 *   - msync on a private mapping
 *
 * Build: gcc -static -O2 -no-pie mm_probe.c -o mmprobe
 * Run:   linux /disk/bin/mmprobe
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <unistd.h>

#define PAGE 4096UL

#ifndef SYS_mlock2
#define SYS_mlock2 325
#endif
#ifndef MLOCK_ONFAULT
#define MLOCK_ONFAULT 1
#endif

static int fail(const char *what) {
    printf("MM-FAIL %s errno=%d\n", what, errno);
    fflush(stdout);
    return 1;
}

int main(void) {
    size_t i;

    /* ---- mincore / mlock / madvise on anonymous memory ---- */
    unsigned char *a = mmap(NULL, 16 * PAGE, PROT_READ | PROT_WRITE,
                            MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (a == MAP_FAILED)
        return fail("anon mmap");
    for (i = 0; i < 16; i++)
        a[i * PAGE] = (unsigned char)(i + 1);

    unsigned char vec[16];
    memset(vec, 0xAA, sizeof(vec));
    if (mincore(a, 16 * PAGE, vec) != 0)
        return fail("mincore");
    for (i = 0; i < 16; i++) {
        if (!(vec[i] & 1))
            return fail("mincore page not resident");
    }
    printf("MINCORE-OK %p\n", (void *)a);
    fflush(stdout);

    if (mlock(a, 16 * PAGE) != 0)
        return fail("mlock");
    if (munlock(a, 16 * PAGE) != 0)
        return fail("munlock");
    if (syscall(SYS_mlock2, a, 16 * PAGE, MLOCK_ONFAULT) != 0)
        return fail("mlock2");
    if (munlock(a, 16 * PAGE) != 0)
        return fail("munlock after mlock2");
    printf("MLOCK-OK\n");
    fflush(stdout);

    if (madvise(a, PAGE, MADV_DONTNEED) != 0)
        return fail("madvise DONTNEED");
    if (a[0] != 0)
        return fail("madvise did not zero anonymous page");
    for (i = 1; i < 16; i++) {
        if (a[i * PAGE] != (unsigned char)(i + 1))
            return fail("madvise clobbered another page");
    }
    printf("MADV-OK\n");
    fflush(stdout);

    if (msync(a, PAGE, MS_ASYNC) != 0)
        return fail("msync anon");
    if (munmap(a, 16 * PAGE) != 0)
        return fail("munmap anon");
    /* Linux allows unmapping an already-unmapped range. */
    if (munmap(a, 16 * PAGE) != 0)
        return fail("munmap anon twice");

    /* ---- mremap grow in place, then shrink ---- */
    unsigned char *g = mmap(NULL, 8 * PAGE, PROT_READ | PROT_WRITE,
                            MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (g == MAP_FAILED)
        return fail("grow mmap");
    for (i = 0; i < 8; i++)
        g[i * PAGE] = (unsigned char)(0x10 + i);

    void *grown = mremap(g, 8 * PAGE, 16 * PAGE, MREMAP_MAYMOVE);
    if (grown == MAP_FAILED)
        return fail("mremap grow");
    unsigned char *gp = grown;
    for (i = 0; i < 8; i++) {
        if (gp[i * PAGE] != (unsigned char)(0x10 + i))
            return fail("mremap grow lost data");
    }
    for (i = 8; i < 16; i++) {
        if (gp[i * PAGE] != 0)
            return fail("mremap grow page not zero");
    }
    gp[15 * PAGE] = 0x5A;
    printf("MREMAP-GROW-OK %p %p\n", (void *)g, grown);
    fflush(stdout);

    void *shrunk = mremap(grown, 16 * PAGE, 4 * PAGE, 0);
    if (shrunk == MAP_FAILED)
        return fail("mremap shrink");
    if (shrunk != grown)
        return fail("mremap shrink moved");
    gp = shrunk;
    for (i = 0; i < 4; i++) {
        if (gp[i * PAGE] != (unsigned char)(0x10 + i))
            return fail("mremap shrink lost data");
    }
    printf("MREMAP-SHRINK-OK %p\n", shrunk);
    fflush(stdout);
    if (munmap(shrunk, 4 * PAGE) != 0)
        return fail("munmap shrunk");

    /* ---- MREMAP_FIXED move into a freed reservation ---- */
    unsigned char *m = mmap(NULL, 4 * PAGE, PROT_READ | PROT_WRITE,
                            MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (m == MAP_FAILED)
        return fail("move mmap");
    for (i = 0; i < 4; i++)
        m[i * PAGE] = (unsigned char)(0x30 + i);
    void *target = mmap(NULL, 8 * PAGE, PROT_NONE,
                        MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (target == MAP_FAILED)
        return fail("target mmap");
    if (munmap(target, 8 * PAGE) != 0)
        return fail("target munmap");
    void *moved = mremap(m, 4 * PAGE, 4 * PAGE,
                         MREMAP_MAYMOVE | MREMAP_FIXED, target);
    if (moved == MAP_FAILED)
        return fail("mremap fixed");
    if (moved != target)
        return fail("mremap fixed returned a different address");
    unsigned char *mp = moved;
    for (i = 0; i < 4; i++) {
        if (mp[i * PAGE] != (unsigned char)(0x30 + i))
            return fail("mremap fixed lost data");
    }
    printf("MREMAP-MOVE-OK %p\n", moved);
    fflush(stdout);
    if (munmap(moved, 4 * PAGE) != 0)
        return fail("munmap moved");

    /* ---- file-backed private mapping: drop and re-read, grow ---- */
    int fd = open("/disk/lib/libc.so.6", O_RDONLY);
    if (fd < 0)
        return fail("open libc");
    unsigned char *f = mmap(NULL, 2 * PAGE, PROT_READ, MAP_PRIVATE, fd, 0);
    if (f == MAP_FAILED) {
        close(fd);
        return fail("file mmap");
    }
    if (!(f[0] == 0x7f && f[1] == 'E' && f[2] == 'L' && f[3] == 'F')) {
        close(fd);
        return fail("file missing ELF magic");
    }
    if (madvise(f, 2 * PAGE, MADV_DONTNEED) != 0) {
        close(fd);
        return fail("file madvise");
    }
    if (!(f[0] == 0x7f && f[1] == 'E' && f[2] == 'L' && f[3] == 'F')) {
        close(fd);
        return fail("file madvise did not re-read");
    }
    void *fg = mremap(f, 2 * PAGE, 3 * PAGE, MREMAP_MAYMOVE);
    if (fg == MAP_FAILED) {
        close(fd);
        return fail("file mremap grow");
    }
    unsigned char *fp = fg;
    if (!(fp[0] == 0x7f && fp[1] == 'E' && fp[2] == 'L' && fp[3] == 'F')) {
        close(fd);
        return fail("file mremap lost ELF magic");
    }
    /* Extending a file mapping re-reads the file at the new offset (pages
     * beyond EOF would be zero, but libc is larger than two pages). */
    unsigned char want = 0;
    if (pread(fd, &want, 1, 2 * PAGE) != 1) {
        close(fd);
        return fail("pread grown offset");
    }
    if (fp[2 * PAGE] != want) {
        close(fd);
        return fail("file mremap grown page mismatch");
    }
    printf("FILE-MREMAP-OK %p\n", fg);
    fflush(stdout);
    if (munmap(fg, 3 * PAGE) != 0) {
        close(fd);
        return fail("file munmap");
    }
    close(fd);

    printf("MM-PROBE-OK\n");
    fflush(stdout);
    return 0;
}
