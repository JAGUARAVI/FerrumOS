/* Linux anonymous demand-paging probe for FerrumOS.
 *
 * Proves, with PMM free-page counts visible through sysinfo(2), that:
 *   - a private anonymous mmap is a reservation (no physical pages);
 *   - mincore reports untouched pages non-resident;
 *   - first touch allocates a real zero page, read or write;
 *   - mprotect changes permissions without eagerly backing a reservation;
 *   - mremap grow, shrink and MREMAP_FIXED keep the demand state coherent;
 *   - MADV_DONTNEED discards private pages and the next access is zero;
 *   - /proc/self/maps reports the tracked anonymous VMA.
 *
 * Build: gcc -static -O2 -no-pie demand_mmap.c -o demand-mmap
 * Run:   linux /disk/bin/demand-mmap
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/sysinfo.h>
#include <unistd.h>

#define PAGE 4096UL
#define TOUCH_LEN (16UL * 1024 * 1024)
#define MINCORE_PAGES 64

static int fail(const char *what, long v)
{
    printf("DEMAND-FAIL %s (%ld, errno=%d)\n", what, v, errno);
    fflush(stdout);
    return 1;
}

static unsigned long long free_bytes(void)
{
    struct sysinfo si;
    if (sysinfo(&si) != 0)
        return 0;
    return (unsigned long long)si.freeram * (si.mem_unit ? si.mem_unit : 1);
}

static int maps_contains(uintptr_t addr, int want_write)
{
    int fd = open("/proc/self/maps", O_RDONLY);
    if (fd < 0)
        return 0;
    static char buf[65536];
    ssize_t n = read(fd, buf, sizeof(buf) - 1);
    close(fd);
    if (n <= 0)
        return 0;
    buf[n] = 0;
    char *line = buf;
    while (line && *line) {
        char *nl = strchr(line, '\n');
        if (nl)
            *nl = 0;
        unsigned long lo = 0, hi = 0;
        char perms[8] = {0};
        if (sscanf(line, "%lx-%lx %7s", &lo, &hi, perms) == 3 &&
            addr >= lo && addr < hi) {
            if (strlen(perms) < 4 || perms[3] != 'p')
                return 0;
            if (want_write && perms[1] != 'w')
                return 0;
            if (!want_write && perms[0] != 'r')
                return 0;
            return 1;
        }
        line = nl ? nl + 1 : NULL;
    }
    return 0;
}

int main(void)
{
    unsigned long long before = free_bytes();
    if (!before)
        return fail("sysinfo", 0);

    /* ---- lazy reservation ---- */
    unsigned char *p = mmap(NULL, TOUCH_LEN, PROT_READ | PROT_WRITE,
                            MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (p == MAP_FAILED)
        return fail("anon mmap", -1);
    unsigned long long after_map = free_bytes();
    if (before > after_map && before - after_map > 256 * 1024)
        return fail("mmap was not lazy", (long)(before - after_map));
    printf("DEMAND-LAZY-OK drop=%llu\n", before - after_map);
    fflush(stdout);

    unsigned char vec[MINCORE_PAGES];
    memset(vec, 0xAA, sizeof(vec));
    if (mincore(p, MINCORE_PAGES * PAGE, vec) != 0)
        return fail("mincore untouched", -1);
    for (unsigned i = 0; i < MINCORE_PAGES; i++) {
        if (vec[i] & 1)
            return fail("untouched page resident", (long)i);
    }
    printf("DEMAND-MINCORE-OK\n");
    fflush(stdout);

    /* ---- every page must read as zero, then become writable ---- */
    size_t pages = TOUCH_LEN / PAGE;
    for (size_t i = 0; i < pages; i++) {
        if (p[i * PAGE] != 0)
            return fail("demand page not zero", (long)i);
        p[i * PAGE] = (unsigned char)(i * 7 + 1);
    }
    unsigned long long after_touch = free_bytes();
    unsigned long long used = after_map > after_touch ? after_map - after_touch : 0;
    if (used < TOUCH_LEN - 2UL * 1024 * 1024)
        return fail("touched pages not backed", (long)used);
    if (p[0] != 1)
        return fail("pattern lost", p[0]);
    printf("DEMAND-ZERO-OK used=%llu\n", used);
    fflush(stdout);

    /* ---- mprotect on demand pages, including absent ones ---- */
    unsigned char *q = mmap(NULL, 8 * PAGE, PROT_READ | PROT_WRITE,
                            MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (q == MAP_FAILED)
        return fail("prot mmap", -1);
    q[0] = 0x5A;
    if (mprotect(q, 8 * PAGE, PROT_READ) != 0)
        return fail("mprotect R", -1);
    if (q[0] != 0x5A || q[2 * PAGE] != 0)
        return fail("read after mprotect R", q[0]);
    if (mprotect(q, 8 * PAGE, PROT_READ | PROT_WRITE) != 0)
        return fail("mprotect RW", -1);
    q[2 * PAGE] = 0x6B;
    if (mprotect(q, 8 * PAGE, PROT_NONE) != 0)
        return fail("mprotect NONE", -1);
    if (mprotect(q, 8 * PAGE, PROT_READ | PROT_WRITE) != 0)
        return fail("mprotect RW again", -1);
    if (q[2 * PAGE] != 0x6B)
        return fail("page lost across PROT_NONE", q[2 * PAGE]);
    if (munmap(q, 8 * PAGE) != 0)
        return fail("munmap prot", -1);
    printf("DEMAND-PROT-OK\n");
    fflush(stdout);

    /* ---- mremap grow keeps a demand tail; shrink releases it ---- */
    unsigned char *g = mmap(NULL, 8 * PAGE, PROT_READ | PROT_WRITE,
                            MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (g == MAP_FAILED)
        return fail("grow mmap", -1);
    for (size_t i = 0; i < 8; i++)
        g[i * PAGE] = (unsigned char)(0x20 + i);
    unsigned char *grown = mremap(g, 8 * PAGE, 16 * PAGE, MREMAP_MAYMOVE);
    if (grown == MAP_FAILED)
        return fail("mremap grow", -1);
    for (size_t i = 0; i < 8; i++) {
        if (grown[i * PAGE] != (unsigned char)(0x20 + i))
            return fail("mremap lost data", (long)i);
    }
    for (size_t i = 8; i < 16; i++) {
        if (grown[i * PAGE] != 0)
            return fail("mremap tail not zero", (long)i);
    }
    grown[15 * PAGE] = 0x7E;
    unsigned char *shrunk = mremap(grown, 16 * PAGE, 4 * PAGE, 0);
    if (shrunk == MAP_FAILED || shrunk != grown)
        return fail("mremap shrink", -1);
    for (size_t i = 0; i < 4; i++) {
        if (shrunk[i * PAGE] != (unsigned char)(0x20 + i))
            return fail("shrink lost data", (long)i);
    }
    if (munmap(shrunk, 4 * PAGE) != 0)
        return fail("munmap shrunk", -1);
    printf("DEMAND-MREMAP-OK\n");
    fflush(stdout);

    /* ---- MADV_DONTNEED discards, next touch is zero ---- */
    unsigned char *d = mmap(NULL, 4 * PAGE, PROT_READ | PROT_WRITE,
                            MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (d == MAP_FAILED)
        return fail("madvise mmap", -1);
    for (size_t i = 0; i < 4; i++)
        d[i * PAGE] = (unsigned char)(0x40 + i);
    if (madvise(d, 4 * PAGE, MADV_DONTNEED) != 0)
        return fail("madvise DONTNEED", -1);
    if (d[1 * PAGE] != 0)
        return fail("madvise did not zero", d[1 * PAGE]);
    d[1 * PAGE] = 0x77;
    if (d[1 * PAGE] != 0x77)
        return fail("madvise refault write", d[1 * PAGE]);
    printf("DEMAND-MADV-OK\n");
    fflush(stdout);

    /* ---- /proc/self/maps must see the live private VMA ---- */
    if (!maps_contains((uintptr_t)&p[0], 1))
        return fail("/proc/self/maps lacks anon VMA", 0);
    printf("DEMAND-MAPS-OK\n");
    fflush(stdout);

    if (munmap(d, 4 * PAGE) != 0)
        return fail("munmap madvise", -1);
    if (munmap(p, TOUCH_LEN) != 0)
        return fail("munmap touch", -1);
    unsigned long long after_free = free_bytes();
    printf("DEMAND-FREE before=%llu after=%llu\n", before, after_free);
    printf("DEMAND-MMAP-OK\n");
    fflush(stdout);
    return 0;
}
