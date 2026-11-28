/* File-backed page cache and demand-paged file mapping probe (FerrumOS).
 *
 * Run as a static glibc program on a writable FFS2 mount:
 *
 *   linux /disk/bin/pagecache-probe /mnt/pc phase1
 *   (harness: umount /mnt/pc; mount ffs2 ata0s /mnt/pc)
 *   linux /disk/bin/pagecache-probe /mnt/pc phase2
 *   linux /disk/bin/pagecache-probe bench /mnt/pc 96 3
 *
 * Phase 1 proves with PMM free-byte counts from sysinfo(2) and the kernel's
 * /proc/pagecache counters that:
 *   - the runtime capacity is RAM-derived, between the 32 MiB floor and the
 *     192 MiB ceiling (never the old hard-coded 8192 pages);
 *   - a 64 MiB file mapping is a reservation, not a 64 MiB eager copy;
 *   - two private read-only mappings share one cache page per file page;
 *   - a private write COWs and never mutates the cache page;
 *   - mincore, MADV_DONTNEED and MAP_SHARED write/msync behave;
 *   - pages beyond EOF read as zero;
 *   - fork + COW over cache pages leaks neither pages nor cache references;
 *   - truncate invalidates pages at/after the new EOF;
 *   - a sequential read of (runtime capacity + 16 MiB) unique file pages
 *     evicts clean pages, the cache never exceeds the reported capacity, and
 *     a later read of an evicted page misses and re-fills the on-disk bytes;
 *   - repeated reads of a working set that fits the runtime capacity but not
 *     the old fixed 32 MiB cache are measured in `bench` mode.
 * Phase 2 runs after unmount + remount and proves the new mount generation
 * does not serve phase 1's cached file/inode pages.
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
#include <time.h>
#include <unistd.h>

#define PAGE 4096UL
#define MIB (1024UL * 1024UL)
#define FILE_LEN (64UL * MIB)
/* The kernel clamps its RAM-derived capacity to these page counts.  Keep the
 * constants in sync with kernel/src/vfs.rs: a mismatch is a probe failure,
 * not a silent assumption. */
#define PC_MIN_CAPACITY_PAGES 8192ULL
#define PC_MAX_CAPACITY_PAGES 49152ULL
/* Read past the reported capacity, so eviction is forced even at 192 MiB
 * without making the sparse TCG scan longer than necessary. */
#define EVICT_EXTRA (16UL * MIB)
#define BENCH_DEFAULT_MIB 96
#define BENCH_PASSES 3
/* Random-phase size: 16384 4 KiB reads over the 96 MiB file touch ~64 MiB of
 * unique pages.  With readahead disabled this is a direct page-cache
 * hit/miss measurement: a 32 MiB baseline cache holds about half of that
 * working set, while the runtime 128 MiB bound holds all of it. */
#define BENCH_RAND_READS 16384
#define BENCH_RAND_PASSES 3

struct pc_stats {
    unsigned long long capacity_pages;
    unsigned long long resident_pages;
    unsigned long long dirty_pages;
    unsigned long long mapped_refs;
    unsigned long long removed_pages;
    unsigned long long hits;
    unsigned long long misses;
    unsigned long long readahead;
    unsigned long long evictions;
    unsigned long long invalidations;
    unsigned long long writebacks;
    unsigned long long write_errors;
};

/* Bounded scan/bench buffer: 64 KiB keeps the 136 MiB pressure scan to a few
 * thousand pread calls instead of 35 thousand 4 KiB round trips. */
static unsigned char scan_buf[64 * 1024];

static int fail(const char *what, long v)
{
    printf("PC-FAIL %s (%ld, errno=%d)\n", what, v, errno);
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

static unsigned long long total_ram_bytes(void)
{
    struct sysinfo si;
    if (sysinfo(&si) != 0)
        return 0;
    return (unsigned long long)si.totalram * (si.mem_unit ? si.mem_unit : 1);
}

static int pc_read(struct pc_stats *s)
{
    char buf[512];
    int fd = open("/proc/pagecache", O_RDONLY);
    if (fd < 0)
        return -1;
    ssize_t n = read(fd, buf, sizeof(buf) - 1);
    close(fd);
    if (n <= 0)
        return -1;
    buf[n] = 0;
    int got = sscanf(
        buf,
        "capacity_pages=%llu resident_pages=%llu dirty_pages=%llu "
        "mapped_refs=%llu removed_pages=%llu hits=%llu misses=%llu "
        "readahead=%llu evictions=%llu invalidations=%llu writebacks=%llu "
        "write_errors=%llu",
        &s->capacity_pages, &s->resident_pages, &s->dirty_pages,
        &s->mapped_refs, &s->removed_pages, &s->hits, &s->misses,
        &s->readahead, &s->evictions, &s->invalidations, &s->writebacks,
        &s->write_errors);
    return got == 12 ? 0 : -1;
}

static ssize_t write_at(int fd, const void *buf, size_t len, off_t off)
{
    if (lseek(fd, off, SEEK_SET) != off)
        return -1;
    return write(fd, buf, len);
}

/* Validate the RAM-derived bound without assuming the exact usable-RAM
 * figure firmware leaves behind.  The kernel computes
 *
 *   clamp(usable_ram_pages / 8, 8192, 49152)
 *
 * and usable RAM is at most sysinfo.totalram and, for these guests, within a
 * few MiB of it.  A 2 GiB guest therefore reports the 49152-page ceiling and
 * a 1 GiB guest reports 32768 pages (1/8 of RAM), never the old literal 8192. */
static int check_capacity(const struct pc_stats *s)
{
    unsigned long long total_pages = total_ram_bytes() / PAGE;
    unsigned long long cap = s->capacity_pages;
    if (cap < PC_MIN_CAPACITY_PAGES || cap > PC_MAX_CAPACITY_PAGES)
        return fail("capacity outside 32..128 MiB", (long)cap);
    if (total_pages == 0)
        return fail("sysinfo totalram", 0);
    if (cap == PC_MAX_CAPACITY_PAGES) {
        /* The ceiling is selected when RAM/8 reaches it (a 1 GiB guest has
         * ~262111 usable pages, just under 32768*8, so allow 8 MiB). */
        if (total_pages + 2048 < cap * 8)
            return fail("128 MiB cap on too little RAM",
                        (long)(total_pages / 1024));
    } else if (cap > PC_MIN_CAPACITY_PAGES) {
        /* RAM/8 selected the bound: allow 8 MiB for firmware/reserved holes. */
        if (cap * 8 > total_pages + 2048)
            return fail("capacity exceeds installed RAM/8",
                        (long)(cap * 8 - total_pages));
        if (cap * 8 + 2048 < total_pages)
            return fail("capacity ignored installed RAM",
                        (long)(total_pages - cap * 8));
    } else {
        /* Floor selected: this must be a small guest, not a hard-coded 8192
         * on a machine that could afford more. */
        if (total_pages > (PC_MIN_CAPACITY_PAGES + 2048) * 8)
            return fail("32 MiB floor on a large-RAM guest",
                        (long)(total_pages / 1024));
    }
    printf("PC-CAPACITY-OK capacity=%llu totalram_pages=%llu min=%llu max=%llu\n",
           cap, total_pages, PC_MIN_CAPACITY_PAGES, PC_MAX_CAPACITY_PAGES);
    fflush(stdout);
    return 0;
}

static int make_file(const char *path, unsigned long long size)
{
    int fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0600);
    if (fd < 0)
        return -1;
    if (ftruncate(fd, (off_t)size) != 0) {
        close(fd);
        return -1;
    }
    return fd;
}

/* mkfs.ffs2 seeds hello.txt, data.bin and sub/.  The probe's unmount phase
 * needs an empty root, so remove those fixtures first. */
static void clean_fixtures(const char *dir)
{
    char path[512];
    snprintf(path, sizeof(path), "%s/hello.txt", dir);
    unlink(path);
    snprintf(path, sizeof(path), "%s/data.bin", dir);
    unlink(path);
    snprintf(path, sizeof(path), "%s/sub", dir);
    rmdir(path);
}

static int mincore_resident(const void *addr, size_t len)
{
    unsigned char vec[64];
    size_t pages = (len + PAGE - 1) / PAGE;
    if (pages > sizeof(vec))
        return -1;
    memset(vec, 0, sizeof(vec));
    if (mincore((void *)addr, len, vec) != 0)
        return -1;
    int n = 0;
    for (size_t i = 0; i < pages; i++)
        n += vec[i] & 1;
    return n;
}

static int phase1(const char *dir)
{
    char main_path[512];
    char small_path[512];
    snprintf(main_path, sizeof(main_path), "%s/pcfile", dir);
    snprintf(small_path, sizeof(small_path), "%s/pcsmall", dir);

    struct pc_stats base, st, after;
    clean_fixtures(dir);
    if (pc_read(&base) != 0)
        return fail("proc pagecache", 0);
    if (check_capacity(&base) != 0)
        return 1;

    int fd = make_file(main_path, FILE_LEN);
    if (fd < 0)
        return fail("create 64 MiB file", 0);
    char buf[PAGE];
    memset(buf, 'A', sizeof(buf));
    if (write_at(fd, buf, sizeof(buf), 0) != (ssize_t)sizeof(buf))
        return fail("pwrite page0", 0);
    memset(buf, 'B', sizeof(buf));
    if (write_at(fd, buf, sizeof(buf), 32 * MIB) != (ssize_t)sizeof(buf))
        return fail("pwrite 32 MiB", 0);
    memset(buf, 'C', sizeof(buf));
    if (write_at(fd, buf, sizeof(buf), FILE_LEN - PAGE) != (ssize_t)sizeof(buf))
        return fail("pwrite last page", 0);
    memset(buf, 'D', sizeof(buf));
    if (write_at(fd, buf, sizeof(buf), 2 * MIB) != (ssize_t)sizeof(buf))
        return fail("pwrite 2 MiB", 0);

    /* ---- 64 MiB mapping is a reservation, not an eager copy ---- */
    unsigned long long before_map = free_bytes();
    unsigned char *p = mmap(NULL, FILE_LEN, PROT_READ, MAP_PRIVATE, fd, 0);
    if (p == MAP_FAILED)
        return fail("mmap 64 MiB", -1);
    /* Fault-around deliberately maps a 16-page cluster.  This probe checks
       exact demand-paging/mincore residency, so isolate it with MADV_RANDOM;
       the readahead behavior has its own probe. */
    if (madvise(p, FILE_LEN, MADV_RANDOM) != 0)
        return fail("madvise MADV_RANDOM", -1);
    unsigned long long after_map = free_bytes();
    unsigned long long map_drop = before_map > after_map ? before_map - after_map : 0;
    if (map_drop > 256 * 1024)
        return fail("64 MiB mmap was eager", (long)map_drop);

    unsigned long long before_touch = free_bytes();
    if (p[0] != 'A')
        return fail("page0 content", p[0]);
    if (p[PAGE] != 0)
        return fail("hole page not zero", p[PAGE]);
    if (p[32 * MIB] != 'B')
        return fail("32 MiB content", p[32 * MIB]);
    if (p[FILE_LEN - 1] != 'C')
        return fail("last page content", p[FILE_LEN - 1]);
    unsigned long long after_touch = free_bytes();
    unsigned long long touch_drop = before_touch > after_touch ? before_touch - after_touch : 0;
    if (touch_drop > 512 * 1024)
        return fail("touched pages cost too much", (long)touch_drop);
    if (pc_read(&st) != 0)
        return fail("stats after touch", 0);
    if (st.resident_pages < 4)
        return fail("unexpected cache shape", (long)st.resident_pages);
    printf("PC-LAZY-OK map_drop=%llu touch_drop=%llu cache_pages=%llu capacity=%llu\n",
           map_drop, touch_drop, st.resident_pages, st.capacity_pages);
    fflush(stdout);

    if (mincore_resident(p, 8 * PAGE) != 2)
        return fail("mincore touched set", mincore_resident(p, 8 * PAGE));
    printf("PC-MINCORE-OK\n");
    fflush(stdout);

    /* ---- two private read-only mappings share the cache pages ---- */
    unsigned char *q = mmap(NULL, 8 * PAGE, PROT_READ, MAP_PRIVATE, fd, 0);
    if (q == MAP_FAILED)
        return fail("second mmap", -1);
    unsigned long long before_q = free_bytes();
    unsigned long long hits_before = st.hits;
    volatile unsigned char sink = q[0];
    sink = (unsigned char)(sink + q[PAGE]);
    unsigned long long after_q = free_bytes();
    unsigned long long q_drop = before_q > after_q ? before_q - after_q : 0;
    if (pc_read(&st) != 0)
        return fail("stats second map", 0);
    if (q_drop > 256 * 1024)
        return fail("second mapping copied pages", (long)q_drop);
    if (st.hits < hits_before + 2)
        return fail("second mapping did not hit cache", (long)(st.hits - hits_before));
    printf("PC-SHARE-OK drop=%llu hits_delta=%llu\n",
           q_drop, st.hits - hits_before);
    fflush(stdout);

    /* ---- private COW isolation from the shared cache page ---- */
    unsigned char *r = mmap(NULL, 2 * PAGE, PROT_READ | PROT_WRITE,
                            MAP_PRIVATE, fd, 0);
    if (r == MAP_FAILED)
        return fail("private COW mmap", -1);
    if (r[0] != 'A' || r[PAGE] != 0)
        return fail("private COW initial read", r[0]);
    unsigned long long before_cow = free_bytes();
    r[0] = 'Z';
    r[PAGE] = 'Y';
    unsigned long long after_cow = free_bytes();
    unsigned long long cow_drop = before_cow > after_cow ? before_cow - after_cow : 0;
    if (cow_drop < 2 * PAGE)
        return fail("COW did not allocate private pages", (long)cow_drop);
    if (r[0] != 'Z' || r[PAGE] != 'Y')
        return fail("COW write lost", r[0]);
    if (p[0] != 'A' || q[0] != 'A' || p[PAGE] != 0 || q[PAGE] != 0)
        return fail("private write leaked into cache", p[0]);
    printf("PC-COW-OK drop=%llu\n", cow_drop);
    fflush(stdout);
    if (munmap(r, 2 * PAGE) != 0)
        return fail("munmap private COW", -1);

    /* ---- MADV_DONTNEED drops PTEs but keeps the cache page ---- */
    if (madvise(p, 2 * PAGE, MADV_DONTNEED) != 0)
        return fail("madvise DONTNEED", -1);
    if (mincore_resident(p, 2 * PAGE) != 0)
        return fail("DONTNEED left resident pages", mincore_resident(p, 2 * PAGE));
    if (p[0] != 'A' || p[PAGE] != 0)
        return fail("DONTNEED re-read", p[0]);
    printf("PC-DONTNEED-OK\n");
    fflush(stdout);

    /* ---- mapping beyond EOF reads as zero ---- */
    unsigned char *e = mmap(NULL, FILE_LEN + 8 * MIB, PROT_READ,
                            MAP_PRIVATE, fd, 0);
    if (e == MAP_FAILED)
        return fail("mmap beyond EOF", -1);
    if (e[FILE_LEN + 4 * MIB] != 0 || e[FILE_LEN + 8 * MIB - 1] != 0)
        return fail("EOF tail not zero", e[FILE_LEN + 4 * MIB]);
    if (e[FILE_LEN - 1] != 'C')
        return fail("last in-file page lost", e[FILE_LEN - 1]);
    printf("PC-EOF-OK\n");
    fflush(stdout);
    if (munmap(e, FILE_LEN + 8 * MIB) != 0)
        return fail("munmap EOF map", -1);

    /* ---- fork + COW over cache pages must not leak ---- */
    unsigned char *fmap = mmap(NULL, 4 * MIB, PROT_READ | PROT_WRITE,
                               MAP_PRIVATE, fd, 0);
    if (fmap == MAP_FAILED)
        return fail("fork map", -1);
    for (size_t i = 0; i < 64; i++) {
        if (fmap[i * (64 * 1024)] == 0xEE)
            return fail("unexpected fork byte", 0);
    }
    unsigned long long before_fork = free_bytes();
    for (int cycle = 0; cycle < 8; cycle++) {
        pid_t pid = fork();
        if (pid < 0)
            return fail("fork", -1);
        if (pid == 0) {
            if (fmap[0] != 'A')
                _exit(2);
            fmap[0] = 'K';
            _exit(fmap[0] == 'K' ? 0 : 3);
        }
        int status = 0;
        if (waitpid(pid, &status, 0) != pid || !WIFEXITED(status)
            || WEXITSTATUS(status) != 0)
            return fail("fork child", status);
        if (fmap[0] != 'A')
            return fail("parent cache page changed", fmap[0]);
    }
    unsigned long long after_fork = free_bytes();
    long long fork_delta = (long long)after_fork - (long long)before_fork;
    if (fork_delta < -(1LL * 1024 * 1024))
        return fail("fork cycle leaked PMM pages", (long)fork_delta);
    printf("PC-FORK-OK before=%llu after=%llu delta=%lld\n",
           before_fork, after_fork, fork_delta);
    fflush(stdout);
    if (munmap(fmap, 4 * MIB) != 0)
        return fail("munmap fork map", -1);

    /* ---- truncate invalidates pages at/after the new EOF ---- */
    int sfd = make_file(small_path, 8 * MIB);
    if (sfd < 0)
        return fail("create small file", 0);
    memset(buf, 'T', sizeof(buf));
    if (write_at(sfd, buf, sizeof(buf), 0) != (ssize_t)sizeof(buf))
        return fail("pwrite small file", 0);
    unsigned char *m = mmap(NULL, 8 * MIB, PROT_READ, MAP_PRIVATE, sfd, 0);
    if (m == MAP_FAILED)
        return fail("small mmap", -1);
    volatile unsigned char *mv = m;
    if (mv[0] != 'T' || mv[4 * MIB] != 0 || mv[8 * MIB - PAGE] != 0)
        return fail("small mmap content", mv[0]);
    if (munmap(m, 8 * MIB) != 0)
        return fail("munmap small", -1);
    if (pc_read(&st) != 0)
        return fail("stats before truncate", 0);
    unsigned long long resident_before = st.resident_pages;
    if (ftruncate(sfd, 4 * MIB) != 0)
        return fail("ftruncate", -1);
    if (pc_read(&after) != 0)
        return fail("stats after truncate", 0);
    if (after.resident_pages + 2 > resident_before)
        return fail("truncate did not invalidate pages",
                    (long)(resident_before - after.resident_pages));
    unsigned char *m2 = mmap(NULL, 8 * MIB, PROT_READ, MAP_PRIVATE, sfd, 0);
    if (m2 == MAP_FAILED)
        return fail("post-truncate mmap", -1);
    if (m2[0] != 'T')
        return fail("truncate kept prefix", m2[0]);
    if (m2[8 * MIB - PAGE] != 0)
        return fail("truncate tail not zero", m2[8 * MIB - PAGE]);
    printf("PC-TRUNC-OK resident_before=%llu resident_after=%llu\n",
           resident_before, after.resident_pages);
    fflush(stdout);
    if (munmap(m2, 8 * MIB) != 0)
        return fail("munmap post-truncate", -1);
    close(sfd);
    unlink(small_path);

    /* ---- MAP_SHARED writes are coherent and msync writes back ---- */
    unsigned char *s = mmap(NULL, 2 * PAGE, PROT_READ | PROT_WRITE,
                            MAP_SHARED, fd, 0);
    unsigned char *t = mmap(NULL, 2 * PAGE, PROT_READ | PROT_WRITE,
                            MAP_SHARED, fd, 0);
    if (s == MAP_FAILED || t == MAP_FAILED)
        return fail("MAP_SHARED mmap", -1);
    if (s[0] != 'A')
        return fail("MAP_SHARED initial", s[0]);
    memcpy(s, "shared-page", 12);
    if (memcmp(t, "shared-page", 12) != 0)
        return fail("MAP_SHARED views disagree", t[0]);
    if (pc_read(&st) != 0)
        return fail("stats before msync", 0);
    unsigned long long wb_before = st.writebacks;
    if (msync(s, PAGE, MS_SYNC) != 0)
        return fail("msync", -1);
    if (pc_read(&after) != 0)
        return fail("stats after msync", 0);
    if (after.dirty_pages != 0)
        return fail("msync left dirty pages", (long)after.dirty_pages);
    if (after.writebacks <= wb_before)
        return fail("msync did not write back", (long)after.writebacks);
    printf("PC-SHARED-WRITE-OK writebacks=%llu dirty=%llu\n",
           after.writebacks, after.dirty_pages);
    fflush(stdout);
    if (munmap(s, 2 * PAGE) != 0 || munmap(t, 2 * PAGE) != 0)
        return fail("munmap MAP_SHARED", -1);

    /* ---- eviction under pressure, then reload from disk ---- */
    /* Drop the earlier mappings first: their PTE references would otherwise
     * protect pages (including page 0) from the clean-LRU reclaim this phase
     * is meant to exercise. */
    if (munmap(p, FILE_LEN) != 0 || munmap(q, 8 * PAGE) != 0)
        return fail("munmap before eviction", -1);
    if (pc_read(&st) != 0)
        return fail("stats before eviction", 0);
    unsigned long long ev_before = st.evictions;
    unsigned long long free_before = free_bytes();
    /* Read runtime-capacity + 16 MiB unique sparse pages.  FFS2 hole reads
     * still allocate and fill a cache page, so this forces the cache to its
     * exact bound independent of how much data is physically on disk. */
    unsigned long long evict_len = st.capacity_pages * PAGE + EVICT_EXTRA;
    char big_path[512];
    snprintf(big_path, sizeof(big_path), "%s/pcbig", dir);
    int bfd = make_file(big_path, evict_len);
    if (bfd < 0)
        return fail("create capacity+16 MiB file", 0);
    memset(buf, 'E', sizeof(buf));
    if (write_at(bfd, buf, sizeof(buf), 0) != (ssize_t)sizeof(buf))
        return fail("write evict page0", 0);
    memset(buf, 'F', sizeof(buf));
    if (write_at(bfd, buf, sizeof(buf), (off_t)(evict_len - PAGE)) !=
        (ssize_t)sizeof(buf))
        return fail("write evict last page", 0);
    unsigned long long off = 0;
    while (off < evict_len) {
        ssize_t n = pread(bfd, scan_buf, sizeof(scan_buf), (off_t)off);
        if (n <= 0)
            return fail("sequential pread", (long)n);
        off += (unsigned long long)n;
    }
    if (pc_read(&after) != 0)
        return fail("stats after eviction", 0);
    if (after.evictions <= ev_before)
        return fail("no cache eviction under pressure", (long)after.evictions);
    if (after.resident_pages > after.capacity_pages)
        return fail("cache exceeded capacity", (long)after.resident_pages);
    if (after.resident_pages + 64 < after.capacity_pages)
        return fail("cache did not fill to capacity", (long)after.resident_pages);
    unsigned long long free_after = free_bytes();
    printf("PC-EVICT-OK resident=%llu capacity=%llu evictions=%llu "
           "evict_len=%llu free_before=%llu free_after=%llu\n",
           after.resident_pages, after.capacity_pages, after.evictions,
           evict_len, free_before, free_after);
    fflush(stdout);

    unsigned long long misses_before = after.misses;
    memset(buf, 0, sizeof(buf));
    if (pread(fd, buf, sizeof(buf), 0) != (ssize_t)sizeof(buf))
        return fail("reload page0", -1);
    if (memcmp(buf, "shared-page", 12) != 0)
        return fail("reload lost msync data", buf[0]);
    if (pread(fd, buf, sizeof(buf), 32 * MIB) != (ssize_t)sizeof(buf))
        return fail("reload 32 MiB", -1);
    if (buf[0] != 'B')
        return fail("reload 32 MiB content", buf[0]);
    if (pread(fd, buf, sizeof(buf), 2 * MIB) != (ssize_t)sizeof(buf))
        return fail("reload 2 MiB", -1);
    if (buf[0] != 'D')
        return fail("reload 2 MiB from disk", buf[0]);
    memset(buf, 0, sizeof(buf));
    if (pread(bfd, buf, sizeof(buf), 0) != (ssize_t)sizeof(buf))
        return fail("reload evict page0", -1);
    if (buf[0] != 'E')
        return fail("reload evict page0 content", buf[0]);
    struct pc_stats reload;
    if (pc_read(&reload) != 0)
        return fail("stats after reload", 0);
    if (reload.misses <= misses_before)
        return fail("evicted page was served from cache",
                    (long)(reload.misses - misses_before));
    printf("PC-RELOAD-OK misses_delta=%llu\n", reload.misses - misses_before);
    fflush(stdout);
    close(bfd);
    if (unlink(big_path) != 0)
        return fail("unlink evict file", -1);

    close(fd);
    if (unlink(main_path) != 0)
        return fail("unlink main", -1);
    unsigned long long final_free = free_bytes();
    printf("PC-PMM start=%llu final=%llu\n", before_map, final_free);
    printf("PC-PHASE1-OK\n");
    fflush(stdout);
    return 0;
}

static int phase2(const char *dir)
{
    char main_path[512];
    char small_path[512];
    snprintf(main_path, sizeof(main_path), "%s/pcfile", dir);
    snprintf(small_path, sizeof(small_path), "%s/pcsmall", dir);

    int fd = open(main_path, O_RDWR | O_CREAT | O_TRUNC, 0600);
    if (fd < 0)
        return fail("phase2 create", 0);
    clean_fixtures(dir);
    char buf[PAGE];
    memset(buf, 'P', sizeof(buf));
    if (write(fd, buf, sizeof(buf)) != (ssize_t)sizeof(buf))
        return fail("phase2 write", 0);
    unsigned char *m = mmap(NULL, PAGE, PROT_READ, MAP_PRIVATE, fd, 0);
    if (m == MAP_FAILED)
        return fail("phase2 mmap", -1);
    if (m[0] != 'P')
        return fail("phase2 stale page served", m[0]);
    if (memcmp(m, "shared-page", 11) == 0)
        return fail("phase2 served old mount content", 0);
    unsigned char first = m[0];
    if (munmap(m, PAGE) != 0)
        return fail("phase2 munmap", -1);

    int sfd = open(small_path, O_RDWR | O_CREAT | O_TRUNC, 0600);
    if (sfd < 0)
        return fail("phase2 create small", 0);
    memset(buf, 'Q', sizeof(buf));
    if (write(sfd, buf, sizeof(buf)) != (ssize_t)sizeof(buf))
        return fail("phase2 write small", 0);
    unsigned char *q = mmap(NULL, PAGE, PROT_READ, MAP_PRIVATE, sfd, 0);
    if (q == MAP_FAILED)
        return fail("phase2 mmap small", -1);
    if (q[0] != 'Q')
        return fail("phase2 stale small page", q[0]);
    if (munmap(q, PAGE) != 0)
        return fail("phase2 munmap small", -1);
    close(sfd);
    close(fd);
    unlink(small_path);
    unlink(main_path);

    struct pc_stats st;
    if (pc_read(&st) != 0)
        return fail("phase2 stats", 0);
    printf("PC-STALE-OK first=%c resident=%llu\n", first, st.resident_pages);
    printf("PC-PHASE2-OK\n");
    fflush(stdout);
    return 0;
}

static unsigned long long now_ms(void)
{
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0)
        return 0;
    return (unsigned long long)ts.tv_sec * 1000ULL +
           (unsigned long long)ts.tv_nsec / 1000000ULL;
}

static int pread_full(int fd, void *buf, size_t len, off_t off)
{
    size_t done = 0;
    while (done < len) {
        ssize_t n = pread(fd, (char *)buf + done, len - done, off + (off_t)done);
        if (n <= 0)
            return -1;
        done += (size_t)n;
    }
    return 0;
}

/* Repeated sequential reads of a working set that fits the RAM-derived cache
 * but not the old fixed 32 MiB cache.  The same binary is run against the
 * baseline kernel (8192 pages) and this branch; pass 1 is cold in both, and
 * pass 2/3 report the misses and wall time the larger bound actually bought.
 *
 * The file is written once with 8 MiB chunks whose first byte identifies the
 * chunk, so every read is checked without an O(size) checksum that would hide
 * the disk saving on this TCG guest. */
static unsigned long long xorshift64(unsigned long long *state)
{
    unsigned long long x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    return x;
}

static int bench(const char *dir, unsigned long long size_mib, int passes)
{
    if (size_mib < 8 || size_mib > 256)
        return fail("bench size outside 8..256 MiB", (long)size_mib);
    if (passes < 2 || passes > 8)
        return fail("bench passes outside 2..8", passes);

    char path[512];
    snprintf(path, sizeof(path), "%s/pcbench", dir);
    struct pc_stats st;
    if (pc_read(&st) != 0)
        return fail("proc pagecache", 0);

    int fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0600);
    if (fd < 0)
        return fail("bench create", 0);
    unsigned long long size = size_mib * MIB;
    if (ftruncate(fd, (off_t)size) != 0)
        return fail("bench ftruncate", -1);

    unsigned char *fill = malloc(8 * MIB);
    if (!fill)
        return fail("bench malloc", 0);
    unsigned long long fill_ms = now_ms();
    for (unsigned long long off = 0; off < size; off += 8 * MIB) {
        unsigned long long chunk = off / (8 * MIB);
        memset(fill, (unsigned char)(chunk * 37 + 11), 8 * MIB);
        if (write_at(fd, fill, 8 * MIB, (off_t)off) != (ssize_t)(8 * MIB))
            return fail("bench fill write", (long)chunk);
    }
    free(fill);
    if (fsync(fd) != 0)
        return fail("bench fsync", -1);
    fill_ms = now_ms() - fill_ms;
    printf("PC-BENCH-CAPACITY capacity=%llu size_mib=%llu passes=%d fill_ms=%llu\n",
           st.capacity_pages, size_mib, passes, fill_ms);
    fflush(stdout);

    unsigned long long first_misses = 0, last_misses = 0, first_ms = 0, last_ms = 0;
    unsigned long long first_ra = 0, last_ra = 0;
    for (int pass = 1; pass <= passes; pass++) {
        struct pc_stats before, after;
        if (pc_read(&before) != 0)
            return fail("bench stats before", pass);
        unsigned long long t0 = now_ms();
        for (unsigned long long off = 0; off < size; off += sizeof(scan_buf)) {
            if (pread_full(fd, scan_buf, sizeof(scan_buf), (off_t)off) != 0)
                return fail("bench pread", (long)(off / MIB));
            unsigned char want =
                (unsigned char)((off / (8 * MIB)) * 37 + 11);
            if (scan_buf[0] != want ||
                scan_buf[sizeof(scan_buf) - 1] != want)
                return fail("bench data mismatch", (long)(off / MIB));
        }
        unsigned long long ms = now_ms() - t0;
        if (pc_read(&after) != 0)
            return fail("bench stats after", pass);
        unsigned long long hits = after.hits - before.hits;
        unsigned long long misses = after.misses - before.misses;
        unsigned long long ra = after.readahead - before.readahead;
        unsigned long long ev = after.evictions - before.evictions;
        unsigned long long rate_x10 = ms ? (size_mib * 10000ULL) / ms : 0;
        printf("PC-BENCH-PASS pass=%d ms=%llu mib_s=%llu.%llu hits=%llu "
               "misses=%llu readahead=%llu evictions=%llu resident=%llu\n",
               pass, ms, rate_x10 / 10, rate_x10 % 10, hits, misses, ra,
               ev, after.resident_pages);
        fflush(stdout);
        if (pass == 1) {
            first_misses = misses;
            first_ms = ms;
            first_ra = ra;
        }
        last_misses = misses;
        last_ms = ms;
        last_ra = ra;
    }

    /* ---- random 4 KiB reads with readahead disabled ---- */
    /* Drop the sequential working set first: fadvise DONTNEED is bounded to
     * 8192 pages per call, so walk the file in 32 MiB windows. */
    for (unsigned long long off = 0; off < size; off += 32 * MIB) {
        unsigned long long len = size - off;
        if (len > 32 * MIB)
            len = 32 * MIB;
        if (posix_fadvise(fd, (off_t)off, (off_t)len,
                          POSIX_FADV_DONTNEED) != 0)
            return fail("bench fadvise dontneed", (long)(off / MIB));
    }
    if (posix_fadvise(fd, 0, 0, POSIX_FADV_RANDOM) != 0)
        return fail("bench fadvise random", -1);
    unsigned long long file_pages = size / PAGE;
    unsigned long long rfirst_misses = 0, rlast_misses = 0;
    unsigned long long rfirst_ra = 0, rlast_ra = 0;
    unsigned long long rfirst_ms = 0, rlast_ms = 0;
    for (int pass = 1; pass <= BENCH_RAND_PASSES; pass++) {
        struct pc_stats before, after;
        if (pc_read(&before) != 0)
            return fail("bench random stats before", pass);
        unsigned long long rng = 0x9E3779B97F4A7C15ULL;
        unsigned long long t0 = now_ms();
        for (int i = 0; i < BENCH_RAND_READS; i++) {
            off_t off = (off_t)((xorshift64(&rng) % file_pages) * PAGE);
            if (pread_full(fd, scan_buf, PAGE, off) != 0)
                return fail("bench random pread", (long)i);
            unsigned char want =
                (unsigned char)((off / (off_t)(8 * MIB)) * 37 + 11);
            if (scan_buf[0] != want || scan_buf[PAGE - 1] != want)
                return fail("random data mismatch", (long)i);
        }
        unsigned long long ms = now_ms() - t0;
        if (pc_read(&after) != 0)
            return fail("bench random stats after", pass);
        unsigned long long hits = after.hits - before.hits;
        unsigned long long misses = after.misses - before.misses;
        unsigned long long ra = after.readahead - before.readahead;
        printf("PC-BENCH-RAND-PASS pass=%d ms=%llu reads=%d hits=%llu "
               "misses=%llu readahead=%llu\n",
               pass, ms, BENCH_RAND_READS, hits, misses, ra);
        fflush(stdout);
        if (pass == 1) {
            rfirst_misses = misses;
            rfirst_ra = ra;
            rfirst_ms = ms;
        }
        rlast_misses = misses;
        rlast_ra = ra;
        rlast_ms = ms;
    }
    close(fd);
    unlink(path);
    printf("PC-BENCH-SUMMARY capacity=%llu size_mib=%llu first_misses=%llu "
           "last_misses=%llu first_readahead=%llu last_readahead=%llu "
           "first_ms=%llu last_ms=%llu\n",
           st.capacity_pages, size_mib, first_misses, last_misses,
           first_ra, last_ra, first_ms, last_ms);
    printf("PC-BENCH-RAND-SUMMARY reads=%d first_misses=%llu last_misses=%llu "
           "first_readahead=%llu last_readahead=%llu first_ms=%llu "
           "last_ms=%llu\n",
           BENCH_RAND_READS, rfirst_misses, rlast_misses, rfirst_ra,
           rlast_ra, rfirst_ms, rlast_ms);
    printf("PC-BENCH-OK\n");
    fflush(stdout);
    return 0;
}

int main(int argc, char **argv)
{
    if (argc < 3) {
        fprintf(stderr,
                "usage: %s <dir> phase1|phase2\n"
                "       %s bench <dir> [size_mib] [passes]\n",
                argv[0], argv[0]);
        return 2;
    }
    if (strcmp(argv[1], "bench") == 0) {
        if (argc < 3) {
            fprintf(stderr, "usage: %s bench <dir> [size_mib] [passes]\n",
                    argv[0]);
            return 2;
        }
        unsigned long long size_mib =
            argc > 3 ? strtoull(argv[3], NULL, 0) : BENCH_DEFAULT_MIB;
        int passes = argc > 4 ? atoi(argv[4]) : BENCH_PASSES;
        return bench(argv[2], size_mib, passes);
    }
    if (strcmp(argv[2], "phase1") == 0)
        return phase1(argv[1]);
    if (strcmp(argv[2], "phase2") == 0)
        return phase2(argv[1]);
    fprintf(stderr, "unknown phase %s\n", argv[2]);
    return 2;
}
