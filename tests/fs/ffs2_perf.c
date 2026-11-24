/* FFS2 write-path latency probe (static glibc, Linux ABI).
 *
 * Every write(2) on a native FerrumFS2 file becomes one COW transaction
 * (`Fs2::with_writer` commits once per mutation), so a timed write loop
 * measures commit latency directly.  The probe keeps console output outside
 * each timed region: on this kernel a serial line costs milliseconds and
 * would dominate the numbers.
 *
 * Rows:
 *   w1        - write(2) of 1 byte          (commit overhead floor)
 *   w2k       - write(2) of 2048 bytes      (the native SYS_WRITE chunk size)
 *   w64k      - write(2) of 65536 bytes     (one transaction, 16 FFS2 blocks)
 *   w4k       - 4 KiB append loop           (profile-page-like small writes)
 *   w4kov     - 4 KiB overwrite loop        (COW allocate+free per op)
 *   w4kfs     - 4 KiB append + fsync each   (per-write durability shape)
 *
 * Usage: ffs2perf <path> [row] [iterations-scale]
 *        (row omitted or "all" runs every row)
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

static inline uint64_t rdtsc(void) {
    uint32_t lo, hi;
    __asm__ volatile("rdtsc" : "=a"(lo), "=d"(hi));
    return ((uint64_t)hi << 32) | lo;
}

static unsigned char buf[65536];
#define MAX_ROWS 64

struct row {
    const char *name;
    size_t len;
    int n;
    int overwrite; /* reuse the first window instead of appending */
    int fsync_each;
};

static int cmp_u64(const void *a, const void *b) {
    uint64_t x = *(const uint64_t *)a, y = *(const uint64_t *)b;
    return (x > y) - (x < y);
}

static int run_row(const char *path, const struct row *r) {
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    if (fd < 0) {
        fprintf(stderr, "open %s: %s\n", path, strerror(errno));
        return -1;
    }
    uint64_t samples[MAX_ROWS * 8];
    int nsamples = r->n < (int)(sizeof(samples) / sizeof(samples[0])) ? r->n
                                                                   : (int)(sizeof(samples) / sizeof(samples[0]));
    uint64_t t0 = rdtsc();
    for (int i = 0; i < r->n; i++) {
        off_t off = r->overwrite ? (off_t)(i % 8) * (off_t)r->len
                                 : (off_t)i * (off_t)r->len;
        uint64_t op0 = rdtsc();
        /* The FerrumOS Linux ABI does not implement pwrite for FFS2
         * (ESPIPE), so position explicitly and use write(2). */
        if (lseek(fd, off, SEEK_SET) != off) {
            fprintf(stderr, "lseek(%lld): %s\n", (long long)off,
                    strerror(errno));
            close(fd);
            return -1;
        }
        ssize_t w = write(fd, buf, r->len);
        if (w != (ssize_t)r->len) {
            fprintf(stderr, "write(%zu, %lld) -> %zd: %s\n", r->len,
                    (long long)off, w, w < 0 ? strerror(errno) : "short");
            close(fd);
            return -1;
        }
        if (r->fsync_each && fsync(fd) != 0) {
            fprintf(stderr, "fsync: %s\n", strerror(errno));
            close(fd);
            return -1;
        }
        if (i < nsamples) samples[i] = rdtsc() - op0;
    }
    uint64_t cycles = rdtsc() - t0;
    close(fd);
    qsort(samples, (size_t)nsamples, sizeof(samples[0]), cmp_u64);
    uint64_t med = nsamples ? samples[nsamples / 2] : 0;
    uint64_t max = nsamples ? samples[nsamples - 1] : 0;
    printf("FFS2PERF %s bytes=%zu n=%d total_cyc=%llu per_cyc=%llu "
           "med_cyc=%llu max_cyc=%llu\n",
           r->name, r->len, r->n, (unsigned long long)cycles,
           (unsigned long long)(cycles / (uint64_t)r->n),
           (unsigned long long)med, (unsigned long long)max);
    fflush(stdout);
    return 0;
}

int main(int argc, char **argv) {
    const char *path = argc > 1 ? argv[1] : "/disk/ffs2perf.bin";
    const char *only = argc > 2 ? argv[2] : "all";
    int scale = argc > 3 ? atoi(argv[3]) : 1;
    if (scale < 1) scale = 1;
    for (size_t i = 0; i < sizeof(buf); i++) buf[i] = (unsigned char)(i * 31 + 7);

    struct row rows[] = {
        {"w1", 1, 50 * scale, 0, 0},
        {"w2k", 2048, 50 * scale, 0, 0},
        {"w64k", 65536, 20 * scale, 0, 0},
        {"w4k", 4096, 24 * scale, 0, 0},
        {"w4kov", 4096, 24 * scale, 1, 0},
        {"w4kfs", 4096, 12 * scale, 0, 1},
    };
    int nrows = (int)(sizeof(rows) / sizeof(rows[0]));
    int ran = 0;
    for (int i = 0; i < nrows; i++) {
        if (strcmp(only, "all") != 0 && strcmp(only, rows[i].name) != 0) continue;
        if (run_row(path, &rows[i]) != 0) return 1;
        ran++;
    }
    return ran == 0 ? 2 : 0;
}
