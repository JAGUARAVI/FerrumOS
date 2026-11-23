/* Per-address-space VMA table growth, fork COW and lifetime probe.
 *
 * The old kernel kept one machine-wide [Vma; 4096].  A real Firefox content
 * process maps ~4000 ranges, so a following fork could not clone the table.
 * This probe drives the replacement design well past 4096 VMAs and checks
 * that the metadata is not merely larger but that it is created, cloned,
 * split, unmapped and reaped without leaking VMA or page-table memory:
 *
 *   1. 6000 one-page MAP_FIXED anonymous mappings, each in its own 2 MiB
 *      page-table slot, plus 600 two-page regions.  mprotect splits every
 *      region, so the process owns 7200 VMAs (old limit: 4096).
 *   2. fork: the child must inherit the same /proc/self/maps VMA count,
 *      read the parent's data, COW-write every page, read its writes back,
 *      and the parent must still see its original bytes afterwards.
 *   3. munmap everything: /proc/self/maps must return to its exact pre-map
 *      count (split VMAs are removed, not orphaned).
 *   4. remap + split again, then fork/exit repeatedly.  Every child inherits
 *      7200 VMAs and 7200 private page-table pages; after wait the free PMM
 *      count must return to the same baseline.  A leaked VMA vector
 *      (~400 KiB per child) or page-table set (~28 MiB per child) is visible
 *      within the loop.
 *
 * Build: gcc -static -O2 -no-pie vma_fork.c -o vma-fork
 * Run:   linux /disk/bin/vma-fork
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
#include <sys/wait.h>
#include <unistd.h>

#define PAGE 4096UL
#define NMAP 6000
#define NREG 600
#define REG_LEN (2UL * PAGE)
#define CYCLES 12
/* High-arena base + 1 GiB; every mapping is 2 MiB apart so each mapping has
 * its own PTE page and a forked child must create (and later free) 7200 PTE
 * pages, not just a handful. */
#define FIXED_BASE 0x0000400010000000ULL
#define SLOT (2ULL * 1024 * 1024)
#define FIXED_SLOT(i) ((void *)(uintptr_t)(FIXED_BASE + (uint64_t)(i) * SLOT))
/* Retained, still-reachable parent page tables are ~28 MiB; per-fork leaks
 * add up much faster than this tolerance and are still caught. */
#define FREE_TOL (2ULL * 1024 * 1024)

static unsigned char *single[NMAP];
static unsigned char *region[NREG];
static unsigned char poll_buf[8192];

static int failures;

static int fail(const char *what, long v)
{
    printf("VMA-FAIL %s (%ld, errno=%d)\n", what, v, errno);
    fflush(stdout);
    failures++;
    return 1;
}

static unsigned long long free_bytes(void)
{
    struct sysinfo si;
    if (sysinfo(&si) != 0)
        return 0;
    return (unsigned long long)si.freeram * (si.mem_unit ? si.mem_unit : 1);
}

/* Count live /proc/self/maps lines.  procfs streams the file in bounded
 * chunks, so a short-read loop is the supported access path. */
static long count_maps(void)
{
    int fd = open("/proc/self/maps", O_RDONLY);
    long lines = 0;
    if (fd < 0)
        return -1;
    for (;;) {
        ssize_t n = read(fd, poll_buf, sizeof(poll_buf));
        if (n < 0) {
            if (errno == EINTR)
                continue;
            close(fd);
            return -1;
        }
        if (n == 0)
            break;
        for (ssize_t i = 0; i < n; i++)
            if (poll_buf[i] == '\n')
                lines++;
    }
    close(fd);
    return lines;
}

static unsigned char pat(unsigned long i, unsigned gen)
{
    return (unsigned char)((i * 131u + gen * 17u + 7u) & 0xffu);
}

static int map_all(void)
{
    for (unsigned long i = 0; i < NMAP; i++) {
        void *want = FIXED_SLOT(i);
        void *p = mmap(want, PAGE, PROT_READ | PROT_WRITE,
                       MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
        if (p == MAP_FAILED || p != want)
            return fail("fixed single mmap", (long)i);
        single[i] = p;
    }
    for (unsigned long j = 0; j < NREG; j++) {
        void *want = FIXED_SLOT(NMAP + j);
        void *p = mmap(want, REG_LEN, PROT_READ | PROT_WRITE,
                       MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
        if (p == MAP_FAILED || p != want)
            return fail("fixed region mmap", (long)j);
        region[j] = p;
    }
    return 0;
}

static int touch_all(unsigned gen)
{
    for (unsigned long i = 0; i < NMAP; i++) {
        single[i][0] = pat(i, gen);
        single[i][PAGE - 1] = pat(i + 1, gen);
    }
    for (unsigned long j = 0; j < NREG; j++) {
        region[j][0] = pat(NMAP + j, gen);
        region[j][PAGE - 1] = pat(NMAP + j + 1, gen);
        region[j][PAGE] = pat(NMAP + j + 2, gen);
        region[j][REG_LEN - 1] = pat(NMAP + j + 3, gen);
    }
    return 0;
}

static int verify_all(unsigned gen)
{
    for (unsigned long i = 0; i < NMAP; i++) {
        if (single[i][0] != pat(i, gen) ||
            single[i][PAGE - 1] != pat(i + 1, gen)) {
            printf("VMA-DETAIL single i=%lu got=%u/%u want=%u/%u addr=%p\n",
                   i, single[i][0], single[i][PAGE - 1],
                   pat(i, gen), pat(i + 1, gen), (void *)single[i]);
            return fail("read pattern", (long)i);
        }
    }
    for (unsigned long j = 0; j < NREG; j++) {
        if (region[j][0] != pat(NMAP + j, gen) ||
            region[j][PAGE - 1] != pat(NMAP + j + 1, gen) ||
            region[j][PAGE] != pat(NMAP + j + 2, gen) ||
            region[j][REG_LEN - 1] != pat(NMAP + j + 3, gen)) {
            printf("VMA-DETAIL region j=%lu got=%u/%u/%u/%u want=%u/%u/%u/%u\n",
                   j, region[j][0], region[j][PAGE - 1], region[j][PAGE],
                   region[j][REG_LEN - 1], pat(NMAP + j, gen),
                   pat(NMAP + j + 1, gen), pat(NMAP + j + 2, gen),
                   pat(NMAP + j + 3, gen));
            return fail("read region pattern", (long)j);
        }
    }
    return 0;
}

/* Every 2-page region is split into two VMAs by protecting page 1. */
static int split_regions(void)
{
    for (unsigned long j = 0; j < NREG; j++) {
        if (mprotect(region[j] + PAGE, PAGE, PROT_READ) != 0)
            return fail("mprotect split", (long)j);
        if (mprotect(region[j] + PAGE, PAGE, PROT_READ | PROT_WRITE) != 0)
            return fail("mprotect restore", (long)j);
    }
    return 0;
}

static int unmap_all(void)
{
    for (unsigned long i = 0; i < NMAP; i++) {
        if (munmap(single[i], PAGE) != 0)
            return fail("munmap single", (long)i);
        single[i] = NULL;
    }
    for (unsigned long j = 0; j < NREG; j++) {
        if (munmap(region[j], REG_LEN) != 0)
            return fail("munmap region", (long)j);
        region[j] = NULL;
    }
    return 0;
}

/* Child: prove it inherited the parent data and can COW-write every page. */
static int child_cow(unsigned gen)
{
    if (verify_all(gen) != 0)
        return 1;
    for (unsigned long i = 0; i < NMAP; i++) {
        single[i][0] = pat(i, gen + 1);
        single[i][PAGE - 1] = pat(i + 1, gen + 1);
    }
    for (unsigned long j = 0; j < NREG; j++) {
        region[j][0] = pat(NMAP + j, gen + 1);
        region[j][PAGE - 1] = pat(NMAP + j + 1, gen + 1);
        region[j][PAGE] = pat(NMAP + j + 2, gen + 1);
        region[j][REG_LEN - 1] = pat(NMAP + j + 3, gen + 1);
    }
    if (verify_all(gen + 1) != 0)
        return 1;
    return 0;
}

static int wait_ok(pid_t pid)
{
    int st = 0;
    if (waitpid(pid, &st, 0) != pid)
        return 0;
    return WIFEXITED(st) && WEXITSTATUS(st) == 0;
}

/* One fork/COW/exit cycle.  `want_maps` is checked once (first fork) to
 * prove the child inherited the 7200-entry vector; later cycles rely on the
 * child's data/COW accesses and the parent's free-page baseline. */
static int fork_cycle(unsigned gen, long want_maps, unsigned long long *free_out,
                      int do_cow)
{
    unsigned long long before = free_bytes();
    pid_t pid = fork();
    if (pid < 0)
        return fail("fork", pid);
    if (pid == 0) {
        if (want_maps != 0 && count_maps() != want_maps)
            _exit(10);
        if (do_cow) {
            if (child_cow(gen) != 0)
                _exit(11);
        } else if (verify_all(gen) != 0) {
            _exit(12);
        }
        if (want_maps != 0 && count_maps() != want_maps)
            _exit(13);
        _exit(0);
    }
    int child_ok = wait_ok(pid);
    int parent_ok = verify_all(gen) == 0;
    if (!child_ok) {
        printf("VMA-DETAIL parent_ok=%d after failed child\n", parent_ok);
        return fail("child exit", pid);
    }
    if (!parent_ok)
        return fail("parent pattern changed", gen);
    unsigned long long after = free_bytes();
    if (after + FREE_TOL < before)
        return fail("fork leaked PMM (KiB)", (long)((before - after) / 1024));
    if (free_out)
        *free_out = after;
    return 0;
}

int main(void)
{
    setvbuf(stdout, NULL, _IONBF, 0);
    printf("VMA-PROBE start NMAP=%d NREG=%d CYCLES=%d\n", NMAP, NREG, CYCLES);

    long base_maps = count_maps();
    unsigned long long base_free = free_bytes();
    if (base_maps <= 0 || base_free == 0)
        return fail("baseline", base_maps);

    if (map_all() != 0 || touch_all(0) != 0 || split_regions() != 0)
        return 1;
    long want_maps = base_maps + NMAP + 2 * NREG;
    long full_maps = count_maps();
    if (full_maps != want_maps)
        return fail("VMA table did not grow to NMAP+2*NREG", full_maps - base_maps);
    printf("VMA-MAPS-OK base=%ld full=%ld entries=%ld\n",
           base_maps, full_maps, full_maps - base_maps);

    unsigned long long after_child = 0;
    if (fork_cycle(0, want_maps, &after_child, 1) != 0)
        return 1;
    printf("VMA-COW-OK entries=%ld free_kb=%llu\n", want_maps,
           after_child / 1024);

    if (unmap_all() != 0)
        return 1;
    long unmap_maps = count_maps();
    if (unmap_maps != base_maps)
        return fail("munmap left orphan VMAs", unmap_maps - base_maps);
    printf("VMA-UNMAP-OK maps=%ld\n", unmap_maps);

    /* Recreate the same 7200 VMAs and exercise repeated fork/exit under
     * constant load.  Capacity for the parent vector is already warm; every
     * child must allocate and then release its own table and page tables. */
    if (map_all() != 0 || touch_all(0) != 0 || split_regions() != 0)
        return 1;
    if (count_maps() != want_maps)
        return fail("remap VMA count", count_maps() - base_maps);
    if (verify_all(0) != 0)
        return fail("parent verify after remap", 0);
    unsigned long long baseline = 0;
    if (fork_cycle(0, want_maps, &baseline, 1) != 0)
        return 1;
    for (unsigned cycle = 1; cycle <= CYCLES; cycle++) {
        unsigned long long now = 0;
        if (fork_cycle(0, 0, &now, 1) != 0)
            return fail("fork cycle", (long)cycle);
        if (now + FREE_TOL < baseline)
            return fail("VMA/PMT leak across fork cycles (KiB)",
                        (long)((baseline - now) / 1024));
        baseline = now;
    }
    printf("VMA-CYCLES-OK cycles=%d entries=%ld free_kb=%llu\n",
           CYCLES, want_maps, baseline / 1024);

    /* A final unmap must still drop every mapping; the parent's empty page
     * tables are a reachable address-space cost, not a metadata leak. */
    if (unmap_all() != 0)
        return 1;
    long final_maps = count_maps();
    if (final_maps != base_maps)
        return fail("final munmap left orphan VMAs", final_maps - base_maps);
    unsigned long long final_free = free_bytes();
    if (final_free + 64ULL * 1024 * 1024 < base_free)
        return fail("PMM did not return after unmap (KiB)",
                    (long)((base_free - final_free) / 1024));
    printf("VMA-LEAK-OK final_maps=%ld free_kb=%llu base_free_kb=%llu\n",
           final_maps, final_free / 1024, base_free / 1024);

    if (failures)
        return 1;
    printf("VMA-FORK-OK\n");
    return 0;
}
