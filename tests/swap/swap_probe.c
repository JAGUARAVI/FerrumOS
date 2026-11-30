/*
 * FerrumOS swap gate.
 *
 * The probe creates a swap file on the FFS2 /disk partition, activates it with
 * swapon(2), allocates well over the guest's RAM, writes a byte-exact pattern,
 * forces reclaim (MADV_PAGEOUT and the fault-pressure path), verifies every
 * byte after swap-in, proves another process cannot observe the swapped
 * bytes through the swap file, and finally swaps off and verifies that all
 * pages return resident and the area disappears from /proc.
 *
 * Markers are one line each so the serial harness can check the exact phase
 * that failed.  The final marker is SWAP-ALL-OK.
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
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef MADV_PAGEOUT
#define MADV_PAGEOUT 21
#endif

#define MIB (1024u * 1024u)
#define PAGE 4096u
#define SWAP_PATH "/disk/swapfile"

static int failures;

static void fail(const char *what, long got) {
    printf("SWAP-FAIL %s got=%ld errno=%d\n", what, got, errno);
    failures++;
}

static void ok(const char *what) { printf("SWAP-OK %s\n", what); }

/* A marker whose failure is visible as a distinct exit status instead of a
 * silently ignored stdio error.  Used around the pressure phase. */
static void hard_marker(const char *s) {
    size_t n = strlen(s);
    ssize_t w = write(STDOUT_FILENO, s, n);
    if (w != (ssize_t)n) _exit(222);
}

static long read_key_kb(const char *path, const char *key) {
    char buf[8192];
    int fd = open(path, O_RDONLY);
    if (fd < 0) return -1;
    ssize_t n = read(fd, buf, sizeof(buf) - 1);
    close(fd);
    if (n <= 0) return -1;
    buf[n] = 0;
    char *p = strstr(buf, key);
    if (!p) return -1;
    p += strlen(key);
    while (*p == ' ' || *p == '\t' || *p == ':') p++;
    return strtol(p, NULL, 10);
}

static long meminfo_kb(const char *key) { return read_key_kb("/proc/meminfo", key); }
static long vmswap_kb(void) { return read_key_kb("/proc/self/status", "VmSwap:"); }

/* Sum the per-VMA `Swap:` lines of /proc/self/smaps (excluding SwapPss). */
static long smaps_swap_kb(void) {
    static char buf[65536];
    int fd = open("/proc/self/smaps", O_RDONLY);
    if (fd < 0) return -1;
    size_t used = 0;
    while (used < sizeof(buf) - 1) {
        ssize_t n = read(fd, buf + used, sizeof(buf) - 1 - used);
        if (n < 0) { close(fd); return -1; }
        if (n == 0) break;
        used += (size_t)n;
    }
    close(fd);
    if (used == 0) return -1;
    buf[used] = 0;
    long total = 0;
    char *p = buf;
    while ((p = strstr(p, "Swap:")) != NULL) {
        total += strtol(p + 5, NULL, 10);
        p += 5;
    }
    return total;
}

/* Returns 1 when the swap table has a live row for SWAP_PATH. */
/* Used column of the live /proc/swaps row, in 1 KiB units. */
static long swaps_used_kb(void) {
    char buf[4096];
    int fd = open("/proc/swaps", O_RDONLY);
    if (fd < 0) return -1;
    ssize_t n = read(fd, buf, sizeof(buf) - 1);
    close(fd);
    if (n <= 0) return -1;
    buf[n] = 0;
    char *p = strstr(buf, SWAP_PATH);
    if (!p) return -1;
    p += strlen(SWAP_PATH);
    for (int field = 0; field < 2; field++) {
        while (*p == ' ' || *p == '\t') p++;
        while (*p && *p != ' ' && *p != '\t' && *p != '\n') p++;
    }
    while (*p == ' ' || *p == '\t') p++;
    return strtol(p, NULL, 10);
}

static int swaps_has_area(void) {
    char buf[4096];
    int fd = open("/proc/swaps", O_RDONLY);
    if (fd < 0) return -1;
    ssize_t n = read(fd, buf, sizeof(buf) - 1);
    close(fd);
    if (n <= 0) return 0;
    buf[n] = 0;
    return strstr(buf, SWAP_PATH) != NULL;
}

static unsigned char pattern_byte(uint64_t page, uint32_t off) {
    return (unsigned char)((page * 131u + (uint64_t)off * 29u)
                           ^ (page >> 7) ^ (page >> 19));
}

static void fill_page(unsigned char *p, uint64_t page) {
    for (uint32_t i = 0; i < PAGE; i++) p[i] = pattern_byte(page, i);
}

/* Verify every byte of one page; returns 0 on success. */
static int check_page(const unsigned char *p, uint64_t page) {
    for (uint32_t i = 0; i < PAGE; i++) {
        if (p[i] != pattern_byte(page, i)) {
            printf("SWAP-CORRUPT page=%llu off=%u got=%02x want=%02x\n",
                   (unsigned long long)page, i, p[i], pattern_byte(page, i));
            return -1;
        }
    }
    return 0;
}

/* Scan a region of the swap file through the VFS.  While the area is active
 * its extents are unwritten, so every byte outside the 4 KiB header must read
 * zero; this is the cross-process disclosure check. */
static int scan_swap_file_zero(uint64_t off, uint64_t len, int *nonzero_out) {
    int fd = open(SWAP_PATH, O_RDONLY);
    if (fd < 0) return -1;
    unsigned char *buf = malloc(MIB);
    if (!buf) { close(fd); return -1; }
    int nonzero = 0;
    uint64_t done = 0;
    while (done < len) {
        size_t want = (size_t)((len - done < MIB) ? len - done : MIB);
        ssize_t n = pread(fd, buf, want, (off_t)(off + done));
        if (n <= 0) { free(buf); close(fd); return -1; }
        for (ssize_t i = 0; i < n; i++) {
            if (buf[i] != 0) { nonzero = 1; break; }
        }
        done += (uint64_t)n;
        if (nonzero) break;
    }
    free(buf);
    close(fd);
    if (nonzero_out) *nonzero_out = nonzero;
    return 0;
}

static int touch_range(unsigned char *p, uint64_t from_page, uint64_t to_page) {
    for (uint64_t pg = from_page; pg < to_page; pg++) {
        fill_page(p + pg * PAGE, pg);
    }
    return 0;
}

static int verify_range(unsigned char *p, uint64_t from_page, uint64_t to_page) {
    for (uint64_t pg = from_page; pg < to_page; pg++) {
        if (check_page(p + pg * PAGE, pg) != 0) return -1;
    }
    return 0;
}

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    printf("SWAP-PROBE start pid=%d\n", getpid());

    long mem_kb = meminfo_kb("MemTotal:");
    if (mem_kb <= 0) { fail("MemTotal", mem_kb); return 1; }
    uint64_t mem_bytes = (uint64_t)mem_kb * 1024;
    printf("SWAP-MEM total_mb=%llu\n", (unsigned long long)(mem_bytes / MIB));

    /* Well over RAM: guest RAM plus 48 MiB, leaving swap headroom for the
     * kernel image, page tables and the page cache. */
    uint64_t big_bytes = ((mem_bytes + 48 * MIB) / MIB) * MIB;
    if (big_bytes > 448 * MIB) big_bytes = 448 * MIB;
    /* Swap must hold the overflow plus kernel/page-cache pressure; the guest
     * RAM total already excludes neither, so ask for a comfortable margin. */
    uint64_t swap_bytes = 192 * MIB;
    if (big_bytes > mem_bytes + swap_bytes - 32 * MIB) {
        swap_bytes = ((big_bytes - mem_bytes) / MIB + 128) * MIB;
    }
    if (swap_bytes > 224 * MIB) swap_bytes = 224 * MIB;
    printf("SWAP-PLAN big_mb=%llu swap_mb=%llu\n",
           (unsigned long long)(big_bytes / MIB),
           (unsigned long long)(swap_bytes / MIB));

    int fd = open(SWAP_PATH, O_CREAT | O_RDWR, 0600);
    if (fd < 0) { fail("create swapfile", fd); return 1; }
    if (ftruncate(fd, (off_t)swap_bytes) != 0) {
        fail("ftruncate swapfile", -1);
        close(fd);
        return 1;
    }
    close(fd);

    if (swaps_has_area() != 0) { fail("swaps empty before swapon", 1); return 1; }
    ok("no-swap-before");

    long r = syscall(SYS_swapon, SWAP_PATH, 0);
    if (r != 0) { fail("swapon", r); return 1; }
    long total_kb = meminfo_kb("SwapTotal:");
    long free_kb = meminfo_kb("SwapFree:");
    if (swaps_has_area() != 1) fail("swaps row after swapon", swaps_has_area());
    /* The header block is not usable swap space, so SwapTotal is one 4 KiB
     * block below the raw file size. */
    if (total_kb < (long)(swap_bytes / 1024) - 16) {
        fail("SwapTotal", total_kb);
    }
    if (free_kb < total_kb - 4096) fail("SwapFree initial", free_kb);
    printf("SWAP-ON total_kb=%ld free_kb=%ld\n", total_kb, free_kb);

    errno = 0;
    long again = syscall(SYS_swapon, SWAP_PATH, 0);
    if (again != -1 || errno != EBUSY) fail("double swapon", again);
    else ok("double-swapon-refused");

    /* A hard link is a different VFS node for the same FFS2 inode.  It must
     * neither activate a second area nor allow a truncate of the live file. */
    const char *swap_link = "/disk/swaplink";
    unlink(swap_link);
    if (link(SWAP_PATH, swap_link) != 0) { fail("link swapfile", -1); return 1; }
    errno = 0;
    r = syscall(SYS_swapon, swap_link, 0);
    if (r != -1 || errno != EBUSY) fail("hardlink swapon", r);
    else ok("hardlink-double-refused");
    int lfd = open(swap_link, O_RDWR);
    if (lfd < 0) { fail("open swap link", -1); return 1; }
    errno = 0;
    r = ftruncate(lfd, PAGE);
    close(lfd);
    if (r != -1 || errno != EBUSY) fail("truncate active swap", r);
    else ok("active-truncate-refused");

    /* A kernel copy from a swapped-out user page must swap it back in, not
     * return EFAULT.  Use a one-page mapping and write(2) its bytes: the
     * write path reaches copy_from_user with a non-present swap PTE. */
    unsigned char *copybuf = mmap(NULL, PAGE, PROT_READ | PROT_WRITE,
                                  MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (copybuf == MAP_FAILED) { fail("mmap copybuf", -1); return 1; }
    for (unsigned i = 0; i < PAGE; i++) copybuf[i] = (unsigned char)(i ^ 0x5a);
    if (madvise(copybuf, PAGE, MADV_PAGEOUT) != 0) {
        fail("madvise copybuf", -1);
        return 1;
    }
    errno = 0;
    ssize_t copied = write(STDOUT_FILENO, copybuf, 16);
    char cmsg[96];
    int cn = snprintf(cmsg, sizeof(cmsg), "SWAP-COPY write=%ld errno=%d\n",
                      (long)copied, errno);
    if (cn > 0) {
        ssize_t cw = write(STDOUT_FILENO, cmsg, (size_t)cn);
        if (cw != cn) _exit(223);
    }
    if (copied != 16) {
        fail("kernel copy from swapped page", copied);
        return 1;
    }
    if (munmap(copybuf, PAGE) != 0) { fail("munmap copybuf", -1); return 1; }
    ok("kernel-copy-from-swap");

    /* Child exists before the big mapping is created, so its address space
     * contains none of the parent's pages.  It reads the swap file while the
     * parent's pages are swapped and must see only zeroes. */
    int pipefd[2];
    if (pipe(pipefd) != 0) { fail("pipe", -1); return 1; }
    pid_t child = fork();
    if (child < 0) { fail("fork", -1); return 1; }
    if (child == 0) {
        close(pipefd[1]);
        char c;
        if (read(pipefd[0], &c, 1) != 1) _exit(2);
        int nz = 0;
        uint64_t scan = 16 * MIB;
        if (scan > swap_bytes - PAGE) scan = swap_bytes - PAGE;
        if (scan_swap_file_zero(PAGE, scan, &nz) != 0) _exit(3);
        _exit(nz ? 1 : 0);
    }
    close(pipefd[0]);

    unsigned char *big = mmap(NULL, big_bytes, PROT_READ | PROT_WRITE,
                              MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (big == MAP_FAILED) { fail("mmap big", -1); return 1; }
    uint64_t total_pages = big_bytes / PAGE;
    uint64_t pageout_pages = (128 * MIB) / PAGE;
    if (pageout_pages > total_pages) pageout_pages = total_pages;

    long free_before = meminfo_kb("SwapFree:");
    if (touch_range(big, 0, pageout_pages) != 0) { fail("touch first", -1); return 1; }
    if (madvise(big, pageout_pages * PAGE, MADV_PAGEOUT) != 0) {
        fail("madvise PAGEOUT", -1);
        return 1;
    }
    long free_after = meminfo_kb("SwapFree:");
    long vms = vmswap_kb();
    printf("SWAP-PAGEOUT before_kb=%ld after_kb=%ld vmswap_kb=%ld\n",
           free_before, free_after, vms);
    if (free_before - free_after < 64L * 1024) {
        fail("MADV_PAGEOUT reclaimed too little", free_before - free_after);
    }
    if (vms < 64L * 1024) fail("VmSwap after PAGEOUT", vms);
    else ok("pageout-visible");

    if (write(pipefd[1], "X", 1) != 1) { fail("pipe signal", -1); return 1; }
    int st = 0;
    if (waitpid(child, &st, 0) != child) { fail("waitpid child", -1); return 1; }
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 0) {
        fail("second process saw swapped bytes", st);
    } else {
        ok("cross-process-invisible");
    }
    close(pipefd[1]);

    /* Bring the explicit-PAGEOUT range back resident so the pressure phase is
     * not merely re-using those 128 MiB of slots.  Verifying every byte here
     * also checks the first swap-in path before the machine is full. */
    if (verify_range(big, 0, pageout_pages) != 0) {
        fail("first range swap-in", -1);
        return 1;
    }
    long free_after_roundtrip = meminfo_kb("SwapFree:");
    printf("SWAP-FREED free_kb=%ld\n", free_after_roundtrip);
    if (free_after_roundtrip < total_kb - 8L * 1024) {
        fail("swap-in did not free slots", free_after_roundtrip);
        return 1;
    }
    ok("explicit-pageout-roundtrip");

    /* Touch the rest: the total is well over RAM, so the fault-pressure path
     * must now reclaim anonymous pages on its own.  Hard markers make a
     * failed uaccess/console write an explicit exit status rather than a
     * silently dropped line. */
    uint64_t rest = total_pages - pageout_pages;
    for (int q = 0; q < 4; q++) {
        uint64_t from = pageout_pages + rest * (uint64_t)q / 4;
        uint64_t to = pageout_pages + rest * (uint64_t)(q + 1) / 4;
        if (touch_range(big, from, to) != 0) {
            fail("touch rest", -1);
            return 1;
        }
        switch (q) {
        case 0: hard_marker("SWAP-TOUCH-1\n"); break;
        case 1: hard_marker("SWAP-TOUCH-2\n"); break;
        case 2: hard_marker("SWAP-TOUCH-3\n"); break;
        default: hard_marker("SWAP-TOUCH-4\n"); break;
        }
    }
    hard_marker("SWAP-PRESSURE-REACHED\n");
    long free_peak = meminfo_kb("SwapFree:");
    long vms_peak = vmswap_kb();
    long smaps_peak = smaps_swap_kb();
    long swaps_used = swaps_used_kb();
    printf("SWAP-PRESSURE free_kb=%ld vmswap_kb=%ld smaps_kb=%ld swaps_used_kb=%ld\n",
           free_peak, vms_peak, smaps_peak, swaps_used);
    if (free_peak >= total_kb - 32L * 1024) {
        fail("pressure path did not use swap", total_kb - free_peak);
    }
    if (vms_peak < 32L * 1024) fail("VmSwap under pressure", vms_peak);
    if (smaps_peak < 32L * 1024) fail("smaps Swap under pressure", smaps_peak);
    if (swaps_used < 32L * 1024) fail("/proc/swaps Used", swaps_used);
    else ok("pressure-reclaim");

    for (int q = 0; q < 4; q++) {
        uint64_t from = total_pages * (uint64_t)q / 4;
        uint64_t to = total_pages * (uint64_t)(q + 1) / 4;
        if (verify_range(big, from, to) != 0) {
            fail("pattern after swap-in", -1);
            return 1;
        }
        switch (q) {
        case 0: hard_marker("SWAP-VERIFY-1\n"); break;
        case 1: hard_marker("SWAP-VERIFY-2\n"); break;
        case 2: hard_marker("SWAP-VERIFY-3\n"); break;
        default: hard_marker("SWAP-VERIFY-4\n"); break;
        }
    }
    ok("all-bytes-after-swapin");

    if (munmap(big, big_bytes) != 0) { fail("munmap big", -1); return 1; }
    ok("big-munmap");

    /* fork of a parent with live swap entries: the kernel swaps the parent
     * back in before cloning, then the ordinary COW path gives both sides the
     * same bytes.  The child verifies the pattern after its own fault-in and
     * exits; the parent verifies again after COW teardown. */
    uint64_t fork_bytes = 32 * MIB;
    unsigned char *forkbuf = mmap(NULL, fork_bytes, PROT_READ | PROT_WRITE,
                                  MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (forkbuf == MAP_FAILED) { fail("mmap forkbuf", -1); return 1; }
    uint64_t fork_pages = fork_bytes / PAGE;
    if (touch_range(forkbuf, 0, fork_pages) != 0) { fail("touch forkbuf", -1); return 1; }
    if (madvise(forkbuf, 24 * MIB, MADV_PAGEOUT) != 0) {
        fail("madvise forkbuf", -1);
        return 1;
    }
    if (vmswap_kb() < 16L * 1024) { fail("VmSwap before fork", vmswap_kb()); return 1; }
    pid_t fpid = fork();
    if (fpid < 0) { fail("fork with swap", -1); return 1; }
    if (fpid == 0) {
        if (verify_range(forkbuf, 0, fork_pages) != 0) _exit(1);
        _exit(0);
    }
    int fst = 0;
    if (waitpid(fpid, &fst, 0) != fpid) { fail("wait fork child", -1); return 1; }
    if (!WIFEXITED(fst) || WEXITSTATUS(fst) != 0) {
        fail("fork child pattern", fst);
        return 1;
    }
    if (verify_range(forkbuf, 0, fork_pages) != 0) {
        fail("fork parent pattern", -1);
        return 1;
    }
    if (munmap(forkbuf, fork_bytes) != 0) { fail("munmap forkbuf", -1); return 1; }
    ok("fork-with-swap");

    /* A second, smaller area keeps the total below RAM, so swapoff itself can
     * bring every swapped page back and must succeed. */
    uint64_t small_bytes = 64 * MIB;
    unsigned char *small = mmap(NULL, small_bytes, PROT_READ | PROT_WRITE,
                                MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (small == MAP_FAILED) { fail("mmap small", -1); return 1; }
    uint64_t small_pages = small_bytes / PAGE;
    if (touch_range(small, 0, small_pages) != 0) { fail("touch small", -1); return 1; }
    if (madvise(small, 48 * MIB, MADV_PAGEOUT) != 0) {
        fail("madvise small PAGEOUT", -1);
        return 1;
    }
    long vms_pre_off = vmswap_kb();
    printf("SWAP-PREOFF vmswap_kb=%ld\n", vms_pre_off);
    if (vms_pre_off < 32L * 1024) fail("VmSwap before swapoff", vms_pre_off);

    r = syscall(SYS_swapoff, SWAP_PATH);
    if (r != 0) { fail("swapoff", r); return 1; }
    ok("swapoff");
    if (swaps_has_area() != 0) fail("swaps row after swapoff", swaps_has_area());
    total_kb = meminfo_kb("SwapTotal:");
    if (total_kb != 0) fail("SwapTotal after swapoff", total_kb);
    long vms_off = vmswap_kb();
    if (vms_off != 0) fail("VmSwap after swapoff", vms_off);
    else ok("swapoff-swapped-all-in");

    if (verify_range(small, 0, small_pages) != 0) {
        fail("small pattern after swapoff", -1);
        return 1;
    }
    ok("post-swapoff-pattern");
    if (munmap(small, small_bytes) != 0) { fail("munmap small", -1); return 1; }

    /* The VFS must not expose swapped bytes, and after swapoff every slot has
     * been written back as zero.  Scan the whole data area. */
    int nz = 0;
    if (scan_swap_file_zero(PAGE, swap_bytes - PAGE, &nz) != 0) {
        fail("scan swapfile after swapoff", -1);
        return 1;
    }
    if (nz) fail("swapfile contains stale bytes after swapoff", nz);
    else ok("swapfile-zero-after-off");

    long pswpout = read_key_kb("/proc/vmstat", "pswpout");
    long pswpin = read_key_kb("/proc/vmstat", "pswpin");
    printf("SWAP-STATS pswpin=%ld pswpout=%ld\n", pswpin, pswpout);
    if (pswpout <= 0) fail("pswpout counter", pswpout);
    if (pswpin <= 0) fail("pswpin counter", pswpin);

    /* swapon also creates and sizes a missing file on an FFS2 directory.
     * Remove the inactive area and its hard link, then let swapon allocate
     * the default size. */
    if (unlink(swap_link) != 0) { fail("unlink swap link", -1); return 1; }
    if (unlink(SWAP_PATH) != 0) { fail("unlink swapfile", -1); return 1; }
    r = syscall(SYS_swapon, SWAP_PATH, 0);
    if (r != 0) { fail("swapon create", r); return 1; }
    if (swaps_has_area() != 1) fail("created area missing", swaps_has_area());
    long created_kb = meminfo_kb("SwapTotal:");
    printf("SWAP-CREATED total_kb=%ld\n", created_kb);
    if (created_kb < 16L * 1024) fail("created area size", created_kb);
    r = syscall(SYS_swapoff, SWAP_PATH);
    if (r != 0) { fail("swapoff created", r); return 1; }
    if (swaps_has_area() != 0) fail("created area still live", swaps_has_area());
    ok("created-by-swapon");

    if (failures) {
        printf("SWAP-FAILURES %d\n", failures);
        return 1;
    }
    printf("SWAP-ALL-OK pages=%llu swap_mb=%llu\n",
           (unsigned long long)total_pages,
           (unsigned long long)(swap_bytes / MIB));
    return 0;
}
