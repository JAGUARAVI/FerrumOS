/* readbench: measure sequential read and mmap page-fault throughput on the
 * FerrumOS Linux ABI.  Test helper, not shipped. */
#define _GNU_SOURCE
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

static double ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return ts.tv_sec * 1000.0 + ts.tv_nsec / 1e6;
}

int main(int argc, char **argv) {
    const char *path = argc > 1 ? argv[1] : "/disk/cli/node/lib/libnode.so.127";
    int fd = open(path, O_RDONLY);
    if (fd < 0) { perror(path); return 1; }
    struct stat st;
    fstat(fd, &st);
    size_t size = st.st_size;
    size_t buf = 65536;
    char *b = malloc(buf);
    double t0 = ms();
    size_t got = 0;
    while (got < size) {
        ssize_t n = read(fd, b, buf);
        if (n <= 0) break;
        got += n;
    }
    double t1 = ms();
    printf("READBENCH read bytes=%zu ms=%.1f MBps=%.2f\n", got, t1 - t0,
           t1 > t0 ? (got / 1048576.0) / ((t1 - t0) / 1000.0) : 0);
    if (got != size) printf("READBENCH short got=%zu size=%zu\n", got, size);
    close(fd);
    free(b);

    fd = open(path, O_RDONLY);
    char *m = mmap(NULL, size, PROT_READ, MAP_PRIVATE, fd, 0);
    if (m == MAP_FAILED) { perror("mmap"); return 1; }
    t0 = ms();
    volatile unsigned long sum = 0;
    for (size_t off = 0; off < size; off += 4096) sum += (unsigned char)m[off];
    t1 = ms();
    printf("READBENCH mmap bytes=%zu ms=%.1f MBps=%.2f sum=%lu\n", size, t1 - t0,
           t1 > t0 ? (size / 1048576.0) / ((t1 - t0) / 1000.0) : 0, sum);
    munmap(m, size);
    close(fd);
    return 0;
}
