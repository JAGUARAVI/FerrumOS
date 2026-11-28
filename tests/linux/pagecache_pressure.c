/* Mapped-page page-cache pressure probe (FerrumOS).
 *
 * The bounded VFS page cache refuses to evict a page while a user PTE still
 * maps it (`refs > 0`).  This probe fills the cache with clean mapped file
 * pages and then (a) touches the first page past the reported capacity and
 * (b) faults a fresh MAP_SHARED page.  Before reverse-map reclaim, both
 * faults failed because `pc_insert_locked` had no victim and the Linux fault
 * path turned the failure into SIGSEGV.  After reclaim, the address-space
 * layer clears clean PTEs in a batch and the same faults succeed.
 *
 * Run as a static Linux-ABI program on a writable FFS2 mount:
 *
 *   linux /disk/bin/pagecache-pressure
 *
 * Output:
 *   PC-PRESSURE-CAPACITY capacity=... len=...
 *   PC-PRESSURE-SHARED value=...
 *   PC-PRESSURE-OK capacity=... touched=... evictions=... mapped_refs=...
 *
 * The probe is intentionally a plain executable, not a library of sleeps:
 * a SIGSEGV at the first post-capacity fault is the pre-fix failure mode and
 * exits through the normal Linux signal path.  Dirty mapped pages remain
 * pinned for their msync/writeback path and are outside this probe.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>

#define PAGE 4096UL
#define MIB (1024UL * 1024UL)
/* Touch 16 MiB past the reported capacity, so the cache must reclaim even
 * when the first `capacity` pages are all mapped. */
#define EXTRA (16UL * MIB)
/* Keep in sync with kernel/src/vfs.rs (a mismatch is a probe failure). */
#define PC_MIN_CAPACITY_PAGES 8192ULL
#define PC_MAX_CAPACITY_PAGES 49152ULL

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

static int fail(const char *what, long v)
{
    printf("PC-PRESSURE-FAIL %s (%ld, errno=%d)\n", what, v, errno);
    fflush(stdout);
    return 1;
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

static ssize_t pwrite_full(int fd, const void *buf, size_t len, off_t off)
{
    const unsigned char *p = buf;
    size_t done = 0;
    while (done < len) {
        ssize_t n = pwrite(fd, p + done, len - done, off + (off_t)done);
        if (n <= 0)
            return -1;
        done += (size_t)n;
    }
    return (ssize_t)done;
}

int main(void)
{
    struct pc_stats st;
    if (pc_read(&st) != 0)
        return fail("read /proc/pagecache", 0);
    unsigned long long cap = st.capacity_pages;
    if (cap < PC_MIN_CAPACITY_PAGES || cap > PC_MAX_CAPACITY_PAGES)
        return fail("capacity outside 32..192 MiB", (long)cap);
    unsigned long long len = cap * PAGE + EXTRA;
    printf("PC-PRESSURE-CAPACITY capacity=%llu len=%llu\n", cap, len);
    fflush(stdout);

    int fd = open("/disk/pressure", O_RDWR | O_CREAT | O_TRUNC, 0600);
    if (fd < 0)
        return fail("create pressure file", 0);
    if (ftruncate(fd, (off_t)len) != 0)
        return fail("ftruncate pressure file", 0);
    /* Markers at the first, middle and last page prove a reclaimed page is
     * re-read from the file (same content) rather than served as zero or
     * aliased to an unrelated cache page. */
    unsigned char marker[PAGE];
    memset(marker, 'A', sizeof(marker));
    if (pwrite_full(fd, marker, PAGE, 0) != (ssize_t)PAGE)
        return fail("marker page 0", 0);
    memset(marker, 'B', sizeof(marker));
    if (pwrite_full(fd, marker, PAGE, (off_t)(cap * PAGE / 2)) != (ssize_t)PAGE)
        return fail("marker middle", 0);
    memset(marker, 'C', sizeof(marker));
    if (pwrite_full(fd, marker, PAGE, (off_t)(len - PAGE)) != (ssize_t)PAGE)
        return fail("marker last", 0);

    /* MAP_PRIVATE read-only: each touched page is a clean CACHE mapping and
     * stays referenced until the kernel's reverse-map reclaim clears it. */
    unsigned char *p = mmap(NULL, len, PROT_READ, MAP_PRIVATE, fd, 0);
    if (p == MAP_FAILED)
        return fail("mmap pressure file", -1);
    if (madvise(p, len, MADV_RANDOM) != 0)
        return fail("madvise pressure file", -1);
    unsigned long long touched = 0;
    for (unsigned long long off = 0; off < len; off += PAGE) {
        volatile unsigned char v = p[off];
        if (off == 0 && v != 'A')
            return fail("first page content", v);
        if (off == cap * PAGE / 2 && v != 'B')
            return fail("middle page content", v);
        if (off == len - PAGE && v != 'C')
            return fail("last page content", v);
        touched++;
    }
    printf("PC-PRESSURE-TOUCHED touched=%llu\n", touched);
    fflush(stdout);

    /* The cache is now full of mapped clean pages.  A fresh MAP_SHARED page
     * on another file must still fault; the old code returned SIGSEGV here. */
    int sfd = open("/disk/pressure-shared", O_RDWR | O_CREAT | O_TRUNC, 0600);
    if (sfd < 0)
        return fail("create shared file", 0);
    if (ftruncate(sfd, PAGE) != 0)
        return fail("ftruncate shared file", 0);
    memset(marker, 'S', sizeof(marker));
    if (pwrite_full(sfd, marker, PAGE, 0) != (ssize_t)PAGE)
        return fail("shared marker", 0);
    unsigned char *s = mmap(NULL, PAGE, PROT_READ | PROT_WRITE, MAP_SHARED,
                            sfd, 0);
    if (s == MAP_FAILED)
        return fail("mmap shared file", -1);
    if (s[0] != 'S')
        return fail("shared page content", s[0]);
    s[0] = 'T';
    if (msync(s, PAGE, MS_SYNC) != 0)
        return fail("msync shared page", 0);
    unsigned char *s2 = mmap(NULL, PAGE, PROT_READ, MAP_SHARED, sfd, 0);
    if (s2 == MAP_FAILED)
        return fail("second shared view", -1);
    if (s2[0] != 'T')
        return fail("shared write not coherent", s2[0]);
    printf("PC-PRESSURE-SHARED value=%c\n", s2[0]);
    fflush(stdout);

    /* Re-reading reclaimed markers re-faults them through the same cache
     * identity; a stale or zero-filled page would fail here. */
    if (p[0] != 'A' || p[cap * PAGE / 2] != 'B' || p[len - PAGE] != 'C')
        return fail("reclaimed marker content", p[0]);
    if (pc_read(&st) != 0)
        return fail("read stats after pressure", 0);
    if (st.resident_pages > st.capacity_pages)
        return fail("cache exceeded capacity", (long)st.resident_pages);
    if (st.evictions == 0)
        return fail("no evictions under mapped pressure", 0);
    if (st.mapped_refs >= touched)
        return fail("reclaim did not drop mapped references",
                    (long)(touched - st.mapped_refs));
    printf("PC-PRESSURE-OK capacity=%llu touched=%llu evictions=%llu "
           "mapped_refs=%llu resident=%llu\n",
           st.capacity_pages, touched, st.evictions, st.mapped_refs,
           st.resident_pages);
    fflush(stdout);
    return 0;
}
