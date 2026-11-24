// Readahead/fadvise/madvise probe for the Linux ABI.
//
// It uses a distinct pre-injected file per case so each first pass is cold
// (the page cache persists across a boot).  Every line starts with `RA `;
// the harness waits for `RA-PROBE-OK`.  Timings are CLOCK_MONOTONIC and are
// only meaningful when the same binary/image runs on both kernels.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

#ifndef POSIX_FADV_NORMAL
#define POSIX_FADV_NORMAL 0
#define POSIX_FADV_RANDOM 1
#define POSIX_FADV_SEQUENTIAL 2
#define POSIX_FADV_WILLNEED 3
#define POSIX_FADV_DONTNEED 4
#endif

static uint64_t now_ns(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) return 0;
    return (uint64_t)ts.tv_sec * 1000000000ull + (uint64_t)ts.tv_nsec;
}

static int open_ro(const char *path) {
    int fd = open(path, O_RDONLY);
    if (fd < 0) printf("RA open-fail path=%s errno=%d\n", path, errno);
    return fd;
}

static int read_seq(const char *tag, const char *path, size_t chunk, int advice) {
    int fd = open_ro(path);
    if (fd < 0) return -1;
    struct stat st;
    if (fstat(fd, &st) != 0) { close(fd); return -1; }
    if (advice >= 0 && posix_fadvise(fd, 0, 0, advice) != 0) {
        printf("RA fadvise-fail %s advice=%d errno=%d\n", tag, advice, errno);
    }
    char *buf = malloc(chunk);
    if (!buf) { close(fd); return -1; }
    uint64_t t0 = now_ns();
    size_t total = 0;
    while (total < (size_t)st.st_size) {
        ssize_t n = read(fd, buf, chunk);
        if (n <= 0) break;
        total += (size_t)n;
    }
    uint64_t dt = now_ns() - t0;
    printf("RA read %s chunk=%zu advice=%d bytes=%zu ns=%llu\n",
           tag, chunk, advice, total, (unsigned long long)dt);
    free(buf);
    close(fd);
    return total == (size_t)st.st_size ? 0 : -1;
}

static int map_seq(const char *tag, const char *path, int advice) {
    int fd = open_ro(path);
    if (fd < 0) return -1;
    struct stat st;
    if (fstat(fd, &st) != 0) { close(fd); return -1; }
    void *p = mmap(NULL, (size_t)st.st_size, PROT_READ, MAP_PRIVATE, fd, 0);
    if (p == MAP_FAILED) {
        printf("RA mmap-fail %s errno=%d\n", tag, errno);
        close(fd);
        return -1;
    }
    int rc = advice >= 0 ? madvise(p, (size_t)st.st_size, advice) : 0;
    struct rusage before, after;
    getrusage(RUSAGE_SELF, &before);
    uint64_t t0 = now_ns();
    volatile uint64_t sum = 0;
    for (size_t off = 0; off < (size_t)st.st_size; off += 4096) {
        sum += ((volatile unsigned char *)p)[off];
    }
    uint64_t dt = now_ns() - t0;
    getrusage(RUSAGE_SELF, &after);
    printf("RA mmap %s advice=%d rc=%d bytes=%zu ns=%llu minflt=%ld sum=%llu\n",
           tag, advice, rc, (size_t)st.st_size, (unsigned long long)dt,
           after.ru_minflt - before.ru_minflt, (unsigned long long)sum);
    munmap(p, (size_t)st.st_size);
    close(fd);
    return rc == 0 ? 0 : -1;
}

static int hints(const char *tag, const char *path) {
    int fd = open_ro(path);
    if (fd < 0) return -1;
    struct stat st;
    if (fstat(fd, &st) != 0) { close(fd); return -1; }
    errno = 0;
    int r = readahead(fd, 0, (size_t)st.st_size);
    int ra_errno = r == 0 ? 0 : errno;
    int f_seq = posix_fadvise(fd, 0, 0, POSIX_FADV_SEQUENTIAL);
    int f_rnd = posix_fadvise(fd, 0, 0, POSIX_FADV_RANDOM);
    int f_will = posix_fadvise(fd, 0, 0, POSIX_FADV_WILLNEED);
    int f_dont = posix_fadvise(fd, 0, 0, POSIX_FADV_DONTNEED);
    printf("RA hint %s readahead=%d errno=%d seq=%d rnd=%d will=%d dont=%d\n",
           tag, r, ra_errno, f_seq, f_rnd, f_will, f_dont);
    char b[4096];
    ssize_t n = pread(fd, b, sizeof b, 0);
    printf("RA hint-pread %s n=%zd errno=%d\n", tag, n, n < 0 ? errno : 0);
    close(fd);
    return 0;
}

static int hint_benefit(const char *tag, const char *path) {
    int fd = open_ro(path);
    if (fd < 0) return -1;
    struct stat st;
    if (fstat(fd, &st) != 0) { close(fd); return -1; }
    errno = 0;
    uint64_t t0 = now_ns();
    int r = readahead(fd, 0, (size_t)st.st_size);
    int ra_errno = r == 0 ? 0 : errno;
    uint64_t t1 = now_ns();
    char b[4096];
    ssize_t n = pread(fd, b, sizeof b, 0);
    uint64_t t2 = now_ns();
    printf("RA hintbenefit %s ra=%d errno=%d ra_ns=%llu pread_n=%zd pread_ns=%llu\n",
           tag, r, ra_errno, (unsigned long long)(t1 - t0), n,
           (unsigned long long)(t2 - t1));
    close(fd);
    return 0;
}

int main(void) {
    const char *f4k = "/disk/ra-4k";
    const char *f64k = "/disk/ra-64k";
    const char *f1m = "/disk/ra-1m";
    const char *fmap_plain = "/disk/ra-map-plain";
    const char *fmap_will = "/disk/ra-map-will";
    const char *fmap_rand = "/disk/ra-map-rand";
    const char *fmap_seq = "/disk/ra-map-seq";
    const char *fhint = "/disk/ra-hint";
    const char *fbenefit = "/disk/ra-benefit";
    int fails = 0;

    // Cold sequential read() shapes: one file each, no warm pass.
    fails += read_seq("4k", f4k, 4096, -1) != 0;
    fails += read_seq("64k", f64k, 65536, -1) != 0;
    fails += read_seq("1m", f1m, 1 << 20, -1) != 0;
    fails += read_seq("4k-seq", f4k, 4096, POSIX_FADV_SEQUENTIAL) != 0;

    // Cold mmap shapes: fault-around should collapse 256 minor faults into
    // ~16 when the cluster is already cached.  Distinct files keep every
    // first touch cold.
    fails += map_seq("plain", fmap_plain, -1) != 0;
    fails += map_seq("willneed", fmap_will, MADV_WILLNEED) != 0;
    fails += map_seq("random", fmap_rand, MADV_RANDOM) != 0;
    fails += map_seq("seq", fmap_seq, MADV_SEQUENTIAL) != 0;

    // Hint syscalls must be dispatched, not ENOSYS.
    fails += hints("hint", fhint) != 0;
    fails += hint_benefit("benefit", fbenefit) != 0;

    printf("RA-PROBE-OK fails=%d\n", fails);
    return fails == 0 ? 0 : 1;
}
