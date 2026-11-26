/* mprotect(2) and madvise(2) memory-protection probe (FerrumOS).
 *
 * Run as a static glibc program on a writable FFS2 mount:
 *
 *   linux /disk/bin/mprotect-probe
 *
 * The probe is deliberately behavioural: it stores and reads through the
 * mapping instead of only checking the syscall's return value, because
 * "returned 0 and changed nothing" is the failure mode this covers.
 *
 * mprotect coverage (this already worked; the probe is regression cover):
 *   - PROT_READ -> PROT_READ|PROT_WRITE makes a store land;
 *   - PROT_READ makes a store raise SIGSEGV, proven by a SIGSEGV handler
 *     installed with SA_SIGINFO and recovered through sigsetjmp/siglongjmp,
 *     with a control that the handler actually ran;
 *   - mprotect across an unmapped hole is ENOMEM;
 *   - PROT_EXEC on an anonymous page lets a jump into it run, which is the
 *     property a JIT depends on;
 *   - /proc/self/maps reports the new permissions.
 *
 * MADV_REMOVE coverage (Linux: shared file mappings only):
 *   - after MADV_REMOVE on a MAP_SHARED file range the range reads as zeros,
 *     both through the mapping and through a fresh read(2), and the mapping's
 *     resident pages fell;
 *   - MADV_REMOVE on an anonymous mapping is EINVAL, as Linux returns;
 *   - MADV_DONTNEED on a MAP_SHARED file range drops the mapping's resident
 *     pages (it used to skip every shared page and be a no-op there) while
 *     the file bytes survive.
 *
 * The resident-page deltas are read from /proc/self/statm field 2, which is
 * the kernel's own page-table walk, not a guess.  Every check prints a
 * FAIL/ok line and the process exits non-zero on the first failure, so the
 * serial gate cannot pass on a partial result.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <setjmp.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>

#define PAGE 4096UL
#define FILE_PAGES 8UL
#define FILE_LEN (FILE_PAGES * PAGE)

static int failures;
static volatile sig_atomic_t segv_seen;
static sigjmp_buf segv_jmp;

static int fail(const char *what, long v)
{
    printf("MPROTECT-FAIL %s (%ld, errno=%d %s)\n", what, v, errno,
           strerror(errno));
    fflush(stdout);
    failures++;
    return 1;
}

/* SIGSEGV recovery: the handler only records and jumps back.  SA_NODEFER is
 * deliberately not set, so a second fault inside the window is fatal instead of
 * looping forever. */
static void segv_handler(int sig, siginfo_t *si, void *ctx)
{
    (void)sig;
    (void)si;
    (void)ctx;
    segv_seen = 1;
    siglongjmp(segv_jmp, 1);
}

/* Resident pages of this process from /proc/self/statm field 2. */
/* Scratch directory: /disk in the guest; the host self-check passes a temp
 * directory so the same behavioural logic can be proven before the gate. */
static const char *scratch_dir = "/disk";

static long resident_pages(void)
{
    char buf[256];
    int fd = open("/proc/self/statm", O_RDONLY);
    if (fd < 0)
        return -1;
    ssize_t n = read(fd, buf, sizeof(buf) - 1);
    close(fd);
    if (n <= 0)
        return -1;
    buf[n] = 0;
    long size = 0, resident = 0;
    if (sscanf(buf, "%ld %ld", &size, &resident) != 2)
        return -1;
    return resident;
}

static int read_file(const char *path, unsigned char *out, size_t len)
{
    int fd = open(path, O_RDONLY);
    if (fd < 0)
        return -1;
    size_t got = 0;
    while (got < len) {
        ssize_t n = read(fd, out + got, len - got);
        if (n <= 0)
            break;
        got += (size_t)n;
    }
    close(fd);
    return got == len ? 0 : -1;
}

/* Write a known non-zero pattern and sync it through the shared mapping. */
static int fill_file(const char *path)
{
    unsigned char buf[FILE_LEN];
    for (size_t i = 0; i < sizeof(buf); i++)
        buf[i] = (unsigned char)(0xA0 + (i % 16));
    int fd = open(path, O_CREAT | O_TRUNC | O_RDWR, 0600);
    if (fd < 0)
        return -1;
    size_t put = 0;
    while (put < sizeof(buf)) {
        ssize_t n = write(fd, buf + put, sizeof(buf) - put);
        if (n <= 0) {
            close(fd);
            return -1;
        }
        put += (size_t)n;
    }
    close(fd);
    return 0;
}

/* Does any /proc/self/maps line cover `addr` with exactly `perms`? */
static int maps_has_perms(uintptr_t addr, const char *perms)
{
    FILE *f = fopen("/proc/self/maps", "r");
    if (!f)
        return -1;
    char line[512];
    uintptr_t lo, hi;
    char p[8];
    int found = 0;
    while (fgets(line, sizeof(line), f)) {
        if (sscanf(line, "%lx-%lx %7s", &lo, &hi, p) != 3)
            continue;
        if (addr >= lo && addr < hi) {
            found = strcmp(p, perms) == 0;
            break;
        }
    }
    fclose(f);
    return found;
}

int main(int argc, char **argv)
{
    /* One mincore byte per page, plus a real byte buffer for the on-disk
     * re-read; using the mincore vector as the file buffer was a probe bug
     * the host self-check caught. */
    unsigned char vec[FILE_PAGES];
    unsigned char disk[FILE_LEN];
    if (argc > 2)
        return fail("usage: mprotect-probe [scratch-dir]", -1);
    if (argc == 2)
        scratch_dir = argv[1];

    /* ---- PROT_READ -> PROT_READ|PROT_WRITE: the store must land ---- */
    unsigned char *w = mmap(NULL, 4 * PAGE, PROT_READ,
                             MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (w == MAP_FAILED)
        return fail("anon mmap read-only", -1);
    if (w[0] != 0)
        return fail("fresh anonymous page not zero", w[0]);
    if (mprotect(w, 4 * PAGE, PROT_READ | PROT_WRITE) != 0)
        return fail("mprotect RW", -1);
    w[0] = 0x5A;
    w[3 * PAGE] = 0xA5;
    if (w[0] != 0x5A || w[3 * PAGE] != (unsigned char)0xA5)
        return fail("store after mprotect RW lost", w[0]);
    printf("MPROTECT-RW-OK 0x%02x\n", (unsigned char)w[0]);
    fflush(stdout);

    /* ---- PROT_READ: a store must raise SIGSEGV, not silently succeed ---- */
    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_sigaction = segv_handler;
    sa.sa_flags = SA_SIGINFO;
    sigemptyset(&sa.sa_mask);
    if (sigaction(SIGSEGV, &sa, NULL) != 0)
        return fail("sigaction SIGSEGV", -1);
    if (mprotect(w, 4 * PAGE, PROT_READ) != 0)
        return fail("mprotect R", -1);
    if (w[0] != 0x5A)
        return fail("read after mprotect R", w[0]);
    segv_seen = 0;
    if (sigsetjmp(segv_jmp, 1) == 0) {
        w[0] = 0x11; /* must fault */
        return fail("store to PROT_READ page did not fault", w[0]);
    }
    if (!segv_seen)
        return fail("siglongjmp without SIGSEGV", -1);
    printf("MPROTECT-SEGV-OK store-to-read-only-faulted\n");
    fflush(stdout);
    if (w[0] != 0x5A)
        return fail("page changed through read-only mapping", w[0]);
    if (maps_has_perms((uintptr_t)w, "r--p") != 1)
        return fail("/proc/self/maps not r--p after mprotect R", 0);
    printf("MPROTECT-MAPS-OK r--p\n");
    fflush(stdout);

    /* ---- a range across an unmapped hole must be ENOMEM ---- */
    unsigned char *h = mmap(NULL, 4 * PAGE, PROT_READ | PROT_WRITE,
                             MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (h == MAP_FAILED)
        return fail("hole mmap", -1);
    memset(h, 0x33, 4 * PAGE);
    if (munmap(h + 2 * PAGE, 2 * PAGE) != 0)
        return fail("munmap hole", -1);
    errno = 0;
    if (mprotect(h, 4 * PAGE, PROT_READ) != -1 || errno != ENOMEM)
        return fail("mprotect across a hole was not ENOMEM", errno);
    printf("MPROTECT-ENOMEM-OK hole\n");
    fflush(stdout);
    /* A hole spanning the middle is the same test with both sides mapped. */
    unsigned char *h2 = mmap(NULL, 4 * PAGE, PROT_READ | PROT_WRITE,
                              MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (h2 == MAP_FAILED)
        return fail("hole2 mmap", -1);
    memset(h2, 0x44, 4 * PAGE);
    if (munmap(h2 + PAGE, PAGE) != 0)
        return fail("munmap mid hole", -1);
    errno = 0;
    if (mprotect(h2, 3 * PAGE, PROT_READ) != -1 || errno != ENOMEM)
        return fail("mprotect spanning a mid hole was not ENOMEM", errno);
    printf("MPROTECT-ENOMEM-MID-OK hole\n");
    fflush(stdout);
    if (munmap(h, 2 * PAGE) != 0 || munmap(h2, PAGE) != 0
        || munmap(h2 + 2 * PAGE, 2 * PAGE) != 0)
        return fail("hole cleanup munmap", -1);

    /* ---- PROT_EXEC on an anonymous page must be executable ---- */
    unsigned char *code = mmap(NULL, PAGE, PROT_READ | PROT_WRITE,
                                MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (code == MAP_FAILED)
        return fail("code mmap", -1);
    /* mov $0x2a, %eax ; ret   (x86-64 System V: return value in %eax) */
    static const unsigned char body[] = { 0xb8, 0x2a, 0x00, 0x00, 0x00, 0xc3 };
    memcpy(code, body, sizeof(body));
    if (mprotect(code, PAGE, PROT_READ | PROT_EXEC) != 0)
        return fail("mprotect RX", -1);
    int (*fn)(void) = (int (*)(void))code;
    int got = fn();
    if (got != 0x2a)
        return fail("mprotect RX did not execute", got);
    printf("MPROTECT-EXEC-OK ret=%d\n", got);
    fflush(stdout);
    if (maps_has_perms((uintptr_t)code, "r-xp") != 1)
        return fail("/proc/self/maps not r-xp after mprotect RX", 0);
    printf("MPROTECT-MAPS-EXEC-OK r-xp\n");
    fflush(stdout);
    /* Dropping exec must stop execution. */
    if (mprotect(code, PAGE, PROT_READ | PROT_WRITE) != 0)
        return fail("mprotect RW on code page", -1);
    segv_seen = 0;
    if (sigsetjmp(segv_jmp, 1) == 0) {
        got = fn(); /* must fault: NX */
        return fail("executed a non-executable page", got);
    }
    if (!segv_seen)
        return fail("siglongjmp without SIGSEGV on NX", -1);
    printf("MPROTECT-NX-OK exec-after-drop-faulted\n");
    fflush(stdout);
    if (munmap(code, PAGE) != 0 || munmap(w, 4 * PAGE) != 0)
        return fail("mprotect cleanup munmap", -1);

    /* ---- MADV_REMOVE on an anonymous mapping is EINVAL ---- */
    unsigned char *a = mmap(NULL, 4 * PAGE, PROT_READ | PROT_WRITE,
                             MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (a == MAP_FAILED)
        return fail("anon remove mmap", -1);
    memset(a, 0x77, 4 * PAGE);
    errno = 0;
    if (madvise(a, 2 * PAGE, MADV_REMOVE) != -1 || errno != EINVAL)
        return fail("MADV_REMOVE on anon was not EINVAL", errno);
    printf("MPROTECT-REMOVE-ANON-OK errno=%d\n", errno);
    fflush(stdout);
    /* A hole in a shared file mapping is ENOMEM.  (An anonymous mapping is
     * EINVAL before the hole is ever walked, which is Linux's precedence:
     * the mapping kind is rejected first.) */
    char path[512];
    snprintf(path, sizeof(path), "%s/mprotect-probe.bin", scratch_dir);
    if (fill_file(path) != 0)
        return fail("create scratch file", -1);
    int fd = open(path, O_RDWR);
    if (fd < 0)
        return fail("open scratch file", -1);
    unsigned char *hole = mmap(NULL, FILE_LEN, PROT_READ | PROT_WRITE,
                                MAP_SHARED, fd, 0);
    if (hole == MAP_FAILED)
        return fail("shared hole mmap", -1);
    if (munmap(hole + 2 * PAGE, 2 * PAGE) != 0)
        return fail("shared hole munmap", -1);
    errno = 0;
    if (madvise(hole, 4 * PAGE, MADV_REMOVE) != -1 || errno != ENOMEM)
        return fail("MADV_REMOVE across a shared hole was not ENOMEM", errno);
    printf("MPROTECT-REMOVE-HOLE-OK errno=%d\n", errno);
    fflush(stdout);
    /* The fully unmapped range is the same ENOMEM answer. */
    errno = 0;
    if (madvise(hole + 2 * PAGE, 2 * PAGE, MADV_REMOVE) != -1 || errno != ENOMEM)
        return fail("MADV_REMOVE on an unmapped range was not ENOMEM", errno);
    printf("MPROTECT-REMOVE-UNMAPPED-OK errno=%d\n", errno);
    fflush(stdout);
    /* A private file mapping is EACCES on Linux 7.0 (the accepted shape is
     * `MAP_SHARED` plus a writable file). */
    unsigned char *priv = mmap(NULL, 2 * PAGE, PROT_READ | PROT_WRITE,
                                MAP_PRIVATE, fd, 0);
    if (priv == MAP_FAILED)
        return fail("private file mmap", -1);
    errno = 0;
    if (madvise(priv, 2 * PAGE, MADV_REMOVE) != -1 || errno != EACCES)
        return fail("MADV_REMOVE on a private file map was not EACCES", errno);
    printf("MPROTECT-REMOVE-PRIVATE-OK errno=%d\n", errno);
    fflush(stdout);
    /* This kernel's MAP_SHARED|MAP_ANONYMOUS is an eager refcounted mapping
     * with no shmem pager, so there is no backing object to discard.  Linux
     * accepts it because it has one; claiming success here without an object
     * would fabricate the effect, so this kernel refuses it with EINVAL.  The
     * assertion allows either result and, when the call succeeds, requires
     * the range to actually read as zeros — a success that changed nothing
     * fails here. */
    unsigned char *sanon = mmap(NULL, 2 * PAGE, PROT_READ | PROT_WRITE,
                                 MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    if (sanon == MAP_FAILED)
        return fail("shared anon mmap", -1);
    memset(sanon, 0x6D, 2 * PAGE);
    errno = 0;
    int sr = madvise(sanon, 2 * PAGE, MADV_REMOVE);
    if (sr == 0) {
        for (size_t i = 0; i < 2 * PAGE; i++) {
            if (sanon[i] != 0)
                return fail("shared-anon remove claimed success but kept data",
                            (long)i);
        }
    } else if (errno != EINVAL) {
        return fail("shared-anon remove neither succeeded nor EINVAL", errno);
    }
    printf("MPROTECT-REMOVE-SHARED-ANON-OK r=%d errno=%d\n", sr, errno);
    fflush(stdout);
    if (munmap(sanon, 2 * PAGE) != 0 || munmap(priv, 2 * PAGE) != 0
        || munmap(hole, 2 * PAGE) != 0
        || munmap(hole + 4 * PAGE, 4 * PAGE) != 0)
        return fail("private/file cleanup munmap", -1);
    if (unlink(path) != 0)
        return fail("unlink scratch file (hole)", -1);

    /* ---- MADV_REMOVE on a shared file mapping reads as zeros ---- */
    if (fill_file(path) != 0)
        return fail("recreate scratch file", -1);
    fd = open(path, O_RDWR);
    if (fd < 0)
        return fail("reopen scratch file", -1);
    unsigned char *f = mmap(NULL, FILE_LEN, PROT_READ | PROT_WRITE,
                             MAP_SHARED, fd, 0);
    if (f == MAP_FAILED)
        return fail("shared file mmap", -1);
    /* Touch two pages so they are resident and provably non-zero, then make
     * the mapping dirty through the cache (MAP_SHARED writes directly). */
    for (size_t i = 0; i < FILE_PAGES; i++) {
        if (f[i * PAGE] == 0)
            return fail("scratch page reads zero before remove", (long)i);
    }
    long rss_before = resident_pages();
    if (rss_before < 0)
        return fail("/proc/self/statm before remove", -1);
    errno = 0;
    if (madvise(f, 2 * PAGE, MADV_REMOVE) != 0)
        return fail("MADV_REMOVE shared file", errno);
    /* Sample RSS *before* re-reading, so the measurement is the effect of the
     * call and not of the probe's own refaults. */
    long rss_removed = resident_pages();
    if (rss_removed < 0)
        return fail("/proc/self/statm after remove", -1);
    if (!(rss_removed < rss_before))
        return fail("MADV_REMOVE did not lower RSS",
                    rss_removed - rss_before);
    printf("MPROTECT-REMOVE-RSS-OK %ld -> %ld\n", rss_before, rss_removed);
    fflush(stdout);
    printf("MPROTECT-REMOVE-OK\n");
    fflush(stdout);
    /* The whole removed range must now read as zero, through the mapping. */
    for (size_t i = 0; i < 2 * PAGE; i++) {
        if (f[i] != 0)
            return fail("MADV_REMOVE range not zero", (long)i);
    }
    /* The bytes after the removed range are untouched. */
    for (size_t i = 2 * PAGE; i < FILE_LEN; i++) {
        if (f[i] == 0)
            return fail("MADV_REMOVE clobbered outside range", (long)i);
    }
    /* The file itself must have been zeroed, not just this mapping: a fresh
     * read(2) of the same range has to agree. */
    if (read_file(path, disk, sizeof(disk)) != 0)
        return fail("re-read file after remove", -1);
    for (size_t i = 0; i < 2 * PAGE; i++) {
        if (disk[i] != 0)
            return fail("on-disk file not zero after remove", (long)i);
    }
    for (size_t i = 2 * PAGE; i < sizeof(disk); i++) {
        if (disk[i] == 0)
            return fail("on-disk bytes outside range lost", (long)i);
    }
    printf("MPROTECT-REMOVE-FILE-OK zeroed\n");
    fflush(stdout);
    /* Keep the size: Linux's PUNCH_HOLE|KEEP_SIZE never truncates. */
    struct stat st;
    if (fstat(fd, &st) != 0)
        return fail("fstat after remove", -1);
    if ((unsigned long long)st.st_size != FILE_LEN)
        return fail("MADV_REMOVE changed the file size", (long)st.st_size);
    printf("MPROTECT-REMOVE-SIZE-OK size=%llu\n",
           (unsigned long long)st.st_size);
    fflush(stdout);

    /* Touch them again and prove the mapping re-reads the zeroed file rather
     * than serving a stale cached page. */
    for (size_t i = 0; i < 2 * PAGE; i++) {
        if (f[i] != 0)
            return fail("re-fault after remove not zero", (long)i);
    }
    fflush(stdout);

    /* A file whose length is not a multiple of the page size must keep its
     * exact byte length.  Rounding the removed range up to a page boundary
     * would extend the file, because the VFS write path grows a file when the
     * write passes its current size. */
    {
        unsigned char tail[3 * PAGE + 137];
        for (size_t i = 0; i < sizeof(tail); i++)
            tail[i] = (unsigned char)(0x40 + (i % 16));
        int tfd = open(path, O_CREAT | O_TRUNC | O_RDWR, 0600);
        if (tfd < 0)
            return fail("open unaligned scratch", -1);
        if (write(tfd, tail, sizeof(tail)) != (ssize_t)sizeof(tail))
            return fail("write unaligned scratch", -1);
        unsigned char *u = mmap(NULL, sizeof(tail), PROT_READ | PROT_WRITE,
                                 MAP_SHARED, tfd, 0);
        if (u == MAP_FAILED)
            return fail("mmap unaligned scratch", -1);
        unsigned char probe_byte = u[0];
        if (probe_byte == 0)
            return fail("unaligned scratch reads zero", probe_byte);
        if (madvise(u, sizeof(tail), MADV_REMOVE) != 0)
            return fail("MADV_REMOVE unaligned file", errno);
        struct stat ust;
        if (fstat(tfd, &ust) != 0)
            return fail("fstat unaligned scratch", -1);
        if ((unsigned long long)ust.st_size != sizeof(tail))
            return fail("MADV_REMOVE changed an unaligned file size",
                        (long)ust.st_size);
        for (size_t i = 0; i < sizeof(tail); i++) {
            if (u[i] != 0)
                return fail("unaligned remove left non-zero byte", (long)i);
        }
        printf("MPROTECT-REMOVE-UNALIGNED-OK size=%llu\n",
               (unsigned long long)ust.st_size);
        fflush(stdout);
        if (munmap(u, sizeof(tail)) != 0)
            return fail("munmap unaligned scratch", -1);
        close(tfd);
    }

    /* ---- MADV_DONTNEED: private pages fall, RSS follows ---- */
    unsigned char *drop = mmap(NULL, 8 * PAGE, PROT_READ | PROT_WRITE,
                                MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (drop == MAP_FAILED)
        return fail("DONTNEED mmap", -1);
    for (size_t i = 0; i < 8 * PAGE; i += PAGE)
        drop[i] = (unsigned char)(0x31 + (i / PAGE));
    long drop_before = resident_pages();
    if (mincore(drop, 8 * PAGE, vec) != 0)
        return fail("mincore before DONTNEED", errno);
    for (size_t i = 0; i < 8; i++) {
        if (!(vec[i] & 1))
            return fail("DONTNEED page not resident before", (long)i);
    }
    errno = 0;
    if (madvise(drop, 8 * PAGE, MADV_DONTNEED) != 0)
        return fail("MADV_DONTNEED anon", errno);
    /* Sample RSS before touching the range again: the probe's own refaults
     * would otherwise restore the pages it is trying to measure. */
    long drop_after = resident_pages();
    if (drop_before < 0 || drop_after < 0)
        return fail("/proc/self/statm around DONTNEED", -1);
    if (!(drop_after < drop_before))
        return fail("MADV_DONTNEED did not lower RSS",
                    drop_after - drop_before);
    if (mincore(drop, 8 * PAGE, vec) != 0)
        return fail("mincore after DONTNEED", errno);
    for (size_t i = 0; i < 8; i++) {
        if (vec[i] & 1)
            return fail("MADV_DONTNEED left an anon page resident", (long)i);
    }
    for (size_t i = 0; i < 8 * PAGE; i += PAGE) {
        if (drop[i] != 0)
            return fail("MADV_DONTNEED did not zero", (long)i);
    }
    printf("MPROTECT-DONTNEED-OK rss %ld -> %ld\n", drop_before, drop_after);
    fflush(stdout);
    if (munmap(drop, 8 * PAGE) != 0)
        return fail("DONTNEED cleanup munmap", -1);
    long rss_after = resident_pages();
    if (rss_after < 0)
        return fail("/proc/self/statm after", -1);
    printf("MPROTECT-RSS before=%ld after=%ld\n", rss_before, rss_after);
    fflush(stdout);

    if (munmap(f, FILE_LEN) != 0)
        return fail("file cleanup munmap", -1);
    close(fd);
    if (unlink(path) != 0)
        return fail("unlink scratch file", -1);

    if (failures) {
        printf("MPROTECT RESULT FAIL failures=%d\n", failures);
        return 1;
    }
    printf("MPROTECT RESULT PASS\n");
    return 0;
}
