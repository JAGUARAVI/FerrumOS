/* ATA PIO-vs-DMA workload probe (Linux ABI, static glibc).
 *
 *   atadma read  PATH SEED [PASSES]
 *   atadma write PATH SIZE_BYTES SEED
 *
 * The data pattern is the same one `ffs2-write PATTERN` uses:
 *     byte[i] = (i * 31 + seed) & 0xff
 * so a host-generated file can be verified byte-for-byte in the guest.
 *
 * `read` streams the file in 1 MiB chunks and checks every byte against the
 * pattern, computing FNV-1a 64 over the data.  Each pass prints one line:
 *     ATADMA READ pass=N bytes=... ns=... mib_s=... fnv=...
 * Pass 1 is the cold-cache measurement used by tests/fs/ata_dma_test.py; later
 * passes are informative only.  `write` overwrites the whole file with the
 * requested seed, fsyncs and prints:
 *     ATADMA WRITE bytes=... ns=... mib_s=... fnv=...
 * A verification failure prints ATADMA MISMATCH ... and exits 3 so a corrupt
 * DMA transfer can never be reported as a successful run.
 */
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#define CHUNK (1024u * 1024u)

static unsigned char pattern_byte(unsigned long long i, unsigned seed)
{
    return (unsigned char)((i * 31ull + (unsigned long long)seed) & 0xffull);
}

static uint64_t fnv1a(uint64_t h, const unsigned char *p, size_t n)
{
    for (size_t i = 0; i < n; i++) {
        h ^= (uint64_t)p[i];
        h *= 1099511628211ull;
    }
    return h;
}

static uint64_t now_ns(void)
{
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) {
        perror("clock_gettime");
        exit(2);
    }
    return (uint64_t)ts.tv_sec * 1000000000ull + (uint64_t)ts.tv_nsec;
}

static double mib_per_s(unsigned long long bytes, uint64_t ns)
{
    if (ns == 0)
        return 0.0;
    return (double)bytes * 1.0e9 / (double)ns / (1024.0 * 1024.0);
}

static int fill_pattern(unsigned char *buf, unsigned long long base, size_t n,
                        unsigned seed)
{
    for (size_t i = 0; i < n; i++)
        buf[i] = pattern_byte(base + i, seed);
    return 0;
}

static int do_read(const char *path, unsigned seed, int passes)
{
    int fd = open(path, O_RDONLY);
    if (fd < 0) {
        perror("open");
        return 2;
    }
    off_t size = lseek(fd, 0, SEEK_END);
    if (size < 0) {
        perror("lseek");
        close(fd);
        return 2;
    }
    if (lseek(fd, 0, SEEK_SET) != 0) {
        perror("lseek");
        close(fd);
        return 2;
    }
    unsigned char *buf = malloc(CHUNK);
    if (!buf) {
        fprintf(stderr, "malloc failed\n");
        close(fd);
        return 2;
    }
    for (int pass = 1; pass <= passes; pass++) {
        uint64_t t0 = now_ns();
        uint64_t fnv = 1469598103934665603ull;
        unsigned long long off = 0;
        while (off < (unsigned long long)size) {
            size_t want = (size_t)(((unsigned long long)size - off) < CHUNK
                                       ? ((unsigned long long)size - off)
                                       : CHUNK);
            size_t got = 0;
            while (got < want) {
                ssize_t r = read(fd, buf + got, want - got);
                if (r < 0) {
                    if (errno == EINTR)
                        continue;
                    perror("read");
                    free(buf);
                    close(fd);
                    return 2;
                }
                if (r == 0) {
                    fprintf(stderr, "short read at %llu\n", off + got);
                    free(buf);
                    close(fd);
                    return 2;
                }
                got += (size_t)r;
            }
            for (size_t i = 0; i < got; i++) {
                unsigned char want_b = pattern_byte(off + i, seed);
                if (buf[i] != want_b) {
                    printf("ATADMA MISMATCH pass=%d off=%llu got=%02x want=%02x\n",
                           pass, off + i, buf[i], want_b);
                    fflush(stdout);
                    free(buf);
                    close(fd);
                    return 3;
                }
            }
            fnv = fnv1a(fnv, buf, got);
            off += got;
        }
        uint64_t ns = now_ns() - t0;
        printf("ATADMA READ pass=%d bytes=%llu ns=%llu mib_s=%.3f fnv=%016llx\n",
               pass, (unsigned long long)size, (unsigned long long)ns,
               mib_per_s((unsigned long long)size, ns),
               (unsigned long long)fnv);
        fflush(stdout);
        if (lseek(fd, 0, SEEK_SET) != 0) {
            perror("lseek");
            free(buf);
            close(fd);
            return 2;
        }
    }
    free(buf);
    close(fd);
    return 0;
}

static int do_write(const char *path, unsigned long long size, unsigned seed)
{
    int fd = open(path, O_WRONLY);
    if (fd < 0) {
        perror("open");
        return 2;
    }
    /* The FerrumOS Linux ABI implements pwrite64 for memfd/dmabuf only;
     * regular files are written sequentially at the current offset. */
    if (lseek(fd, 0, SEEK_SET) != 0) {
        perror("lseek");
        close(fd);
        return 2;
    }
    unsigned char *buf = malloc(CHUNK);
    if (!buf) {
        fprintf(stderr, "malloc failed\n");
        close(fd);
        return 2;
    }
    uint64_t t0 = now_ns();
    uint64_t fnv = 1469598103934665603ull;
    unsigned long long off = 0;
    while (off < size) {
        size_t n = (size_t)((size - off) < CHUNK ? (size - off) : CHUNK);
        fill_pattern(buf, off, n, seed);
        fnv = fnv1a(fnv, buf, n);
        size_t done = 0;
        while (done < n) {
            ssize_t w = write(fd, buf + done, n - done);
            if (w < 0) {
                if (errno == EINTR)
                    continue;
                perror("write");
                free(buf);
                close(fd);
                return 2;
            }
            if (w == 0) {
                fprintf(stderr, "zero-byte write at %llu\n", off + done);
                free(buf);
                close(fd);
                return 2;
            }
            done += (size_t)w;
        }
        off += n;
    }
    if (fsync(fd) != 0) {
        perror("fsync");
        free(buf);
        close(fd);
        return 2;
    }
    uint64_t ns = now_ns() - t0;
    printf("ATADMA WRITE bytes=%llu ns=%llu mib_s=%.3f fnv=%016llx\n",
           size, (unsigned long long)ns, mib_per_s(size, ns),
           (unsigned long long)fnv);
    fflush(stdout);
    free(buf);
    close(fd);
    return 0;
}

int main(int argc, char **argv)
{
    if (argc < 4) {
        fprintf(stderr,
                "usage: atadma read PATH SEED [PASSES]\n"
                "       atadma write PATH SIZE_BYTES SEED\n");
        return 2;
    }
    if (strcmp(argv[1], "read") == 0) {
        unsigned seed = (unsigned)strtoul(argv[3], NULL, 0);
        int passes = argc > 4 ? atoi(argv[4]) : 1;
        if (passes < 1)
            passes = 1;
        return do_read(argv[2], seed, passes);
    }
    if (strcmp(argv[1], "write") == 0) {
        if (argc < 5) {
            fprintf(stderr, "write needs PATH SIZE_BYTES SEED\n");
            return 2;
        }
        unsigned long long size = strtoull(argv[3], NULL, 0);
        unsigned seed = (unsigned)strtoul(argv[4], NULL, 0);
        if (size == 0) {
            fprintf(stderr, "write size must be non-zero\n");
            return 2;
        }
        return do_write(argv[2], size, seed);
    }
    fprintf(stderr, "unknown command '%s'\n", argv[1]);
    return 2;
}
