/* >256 MiB FerrumFS2 end-to-end probe (Linux ABI, static glibc).
 *
 *   largefile write  PATH SIZE_MB   create/truncate, stream, fsync, read-back
 *   largefile verify PATH SIZE_MB   read and compare the deterministic pattern
 *   largefile modify PATH           overwrite the first 4 KiB (COW test)
 *   largefile delete PATH           unlink
 *
 * The pattern is position-dependent and reproducible on the host:
 *   byte(i) = (unsigned char)((i * 131 + 17) >> 3)
 * stdout lines are parsed by tests/fs/largefile_test.py.
 */
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <unistd.h>

#define CHUNK (8u * 1024u * 1024u)
#define BLK   4096u

static unsigned char pattern_byte(unsigned long long i)
{
    return (unsigned char)(((i * 131ull + 17ull) >> 3) & 0xffull);
}

static void fill_pattern(unsigned char *buf, unsigned long long base, size_t n)
{
    for (size_t i = 0; i < n; i++)
        buf[i] = pattern_byte(base + i);
}

static uint64_t fnv_byte(uint64_t h, unsigned char b)
{
    return (h ^ (uint64_t)b) * 1099511628211ull;
}

static int write_all(int fd, const unsigned char *buf, size_t n)
{
    size_t done = 0;
    while (done < n) {
        ssize_t w = write(fd, buf + done, n - done);
        if (w < 0) {
            if (errno == EINTR)
                continue;
            perror("write");
            return -1;
        }
        if (w == 0) {
            fprintf(stderr, "write: zero-byte write\n");
            return -1;
        }
        done += (size_t)w;
    }
    return 0;
}

static int verify_fd(int fd, unsigned long long total, uint64_t *hash_out)
{
    unsigned char *buf = malloc(CHUNK);
    unsigned char *want = malloc(CHUNK);
    if (!buf || !want) {
        fprintf(stderr, "malloc failed\n");
        return -1;
    }
    uint64_t h = 1469598103934665603ull;
    unsigned long long off = 0;
    while (off < total) {
        size_t want_n = (size_t)((total - off) < CHUNK ? (total - off) : CHUNK);
        size_t got = 0;
        while (got < want_n) {
            ssize_t r = read(fd, buf + got, want_n - got);
            if (r < 0) {
                if (errno == EINTR)
                    continue;
                perror("read");
                return -1;
            }
            if (r == 0) {
                fprintf(stderr, "read: short file at %llu of %llu\n", off, total);
                return -1;
            }
            got += (size_t)r;
        }
        fill_pattern(want, off, want_n);
        for (size_t i = 0; i < want_n; i++) {
            if (buf[i] != want[i]) {
                fprintf(stderr, "pattern mismatch at %llu: got %02x want %02x\n",
                        off + i, buf[i], want[i]);
                return -1;
            }
            h = fnv_byte(h, buf[i]);
        }
        off += want_n;
    }
    free(buf);
    free(want);
    *hash_out = h;
    return 0;
}

static int do_write(const char *path, unsigned long long total)
{
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    if (fd < 0) {
        perror("open write");
        return 1;
    }
    unsigned char *buf = malloc(CHUNK);
    if (!buf) {
        fprintf(stderr, "malloc failed\n");
        return 1;
    }
    unsigned long long off = 0;
    while (off < total) {
        size_t n = (size_t)((total - off) < CHUNK ? (total - off) : CHUNK);
        fill_pattern(buf, off, n);
        if (write_all(fd, buf, n) != 0)
            return 1;
        off += n;
    }
    free(buf);
    if (fsync(fd) != 0) {
        perror("fsync");
        return 1;
    }
    if (close(fd) != 0) {
        perror("close write");
        return 1;
    }

    fd = open(path, O_RDONLY);
    if (fd < 0) {
        perror("open read");
        return 1;
    }
    uint64_t h = 0;
    if (verify_fd(fd, total, &h) != 0)
        return 1;
    if (close(fd) != 0) {
        perror("close read");
        return 1;
    }
    printf("LARGEFILE WRITE ok size=%llu fnv=%016llx\n", total,
           (unsigned long long)h);
    return 0;
}

static int do_verify(const char *path, unsigned long long total)
{
    int fd = open(path, O_RDONLY);
    if (fd < 0) {
        perror("open verify");
        return 1;
    }
    uint64_t h = 0;
    if (verify_fd(fd, total, &h) != 0)
        return 1;
    close(fd);
    printf("LARGEFILE VERIFY ok size=%llu fnv=%016llx\n", total,
           (unsigned long long)h);
    return 0;
}

static int do_modify(const char *path)
{
    int fd = open(path, O_RDWR);
    if (fd < 0) {
        perror("open modify");
        return 1;
    }
    unsigned char buf[BLK];
    memset(buf, 0xa5, sizeof(buf));
    if (lseek(fd, 0, SEEK_SET) != 0) {
        perror("lseek");
        return 1;
    }
    if (write_all(fd, buf, sizeof(buf)) != 0)
        return 1;
    if (fsync(fd) != 0) {
        perror("fsync");
        return 1;
    }
    close(fd);
    printf("LARGEFILE MODIFY ok offset=0 len=%u\n", BLK);
    return 0;
}

static int do_delete(const char *path)
{
    if (unlink(path) != 0) {
        perror("unlink");
        return 1;
    }
    printf("LARGEFILE DELETE ok\n");
    return 0;
}

int main(int argc, char **argv)
{
    if (argc < 3) {
        fprintf(stderr,
                "usage: %s write|verify PATH [SIZE_MB] | modify|delete PATH\n",
                argv[0]);
        return 2;
    }
    const char *cmd = argv[1];
    const char *path = argv[2];
    if (strcmp(cmd, "write") == 0 || strcmp(cmd, "verify") == 0) {
        if (argc < 4) {
            fprintf(stderr, "%s: SIZE_MB required\n", cmd);
            return 2;
        }
        unsigned long long mb = strtoull(argv[3], NULL, 10);
        if (mb == 0 || mb > 4096) {
            fprintf(stderr, "%s: SIZE_MB out of range\n", cmd);
            return 2;
        }
        unsigned long long total = mb * 1024ull * 1024ull;
        return strcmp(cmd, "write") == 0 ? do_write(path, total)
                                         : do_verify(path, total);
    }
    if (strcmp(cmd, "modify") == 0)
        return do_modify(path);
    if (strcmp(cmd, "delete") == 0)
        return do_delete(path);
    fprintf(stderr, "unknown command %s\n", cmd);
    return 2;
}
