/* Linux statx / getcpu / membarrier / affinity probe. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <stdio.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>

#ifndef SYS_getcpu
#define SYS_getcpu 309
#endif
#ifndef SYS_membarrier
#define SYS_membarrier 324
#endif
#ifndef MEMBARRIER_CMD_QUERY
#define MEMBARRIER_CMD_QUERY 0
#endif

int main(void) {
    struct statx stx;
    int r = syscall(SYS_statx, AT_FDCWD, "/disk/bin/hello-glibc", 0,
                    STATX_BASIC_STATS, &stx);
    if (r != 0) {
        perror("statx");
        return 2;
    }
    printf("STATX-OK size=%llu mode=%o mask=%x\n",
           (unsigned long long)stx.stx_size, stx.stx_mode, stx.stx_mask);
    if (!(stx.stx_mask & STATX_SIZE) || stx.stx_size == 0) {
        printf("STATX-FAIL size/mask\n");
        return 3;
    }
    if (!S_ISREG(stx.stx_mode)) {
        printf("STATX-FAIL mode is not regular\n");
        return 4;
    }

    /* AT_EMPTY_PATH: stat the object behind an open fd without re-resolving a
     * path.  Modern toolkits and service managers rely on this. */
    int fd = open("/disk/bin/hello-glibc", O_RDONLY);
    if (fd < 0) {
        perror("open");
        return 8;
    }
    struct statx fstx;
    if (syscall(SYS_statx, fd, "", AT_EMPTY_PATH, STATX_BASIC_STATS, &fstx) != 0) {
        perror("statx AT_EMPTY_PATH");
        return 9;
    }
    if (fstx.stx_ino != stx.stx_ino || fstx.stx_size != stx.stx_size) {
        printf("STATX-EMPTY-FAIL ino/size differ (%llu/%llu vs %llu/%llu)\n",
               (unsigned long long)fstx.stx_ino,
               (unsigned long long)fstx.stx_size,
               (unsigned long long)stx.stx_ino,
               (unsigned long long)stx.stx_size);
        return 10;
    }
    printf("STATX-EMPTY-OK ino=%llu size=%llu\n",
           (unsigned long long)fstx.stx_ino,
           (unsigned long long)fstx.stx_size);
    /* An empty path without AT_EMPTY_PATH is ENOENT. */
    errno = 0;
    if (syscall(SYS_statx, fd, "", 0, STATX_BASIC_STATS, &fstx) != -1 ||
        errno != ENOENT) {
        printf("STATX-EMPTY-NOFLAG-FAIL errno=%d\n", errno);
        return 11;
    }
    /* A bad fd is EBADF, not ENOENT. */
    errno = 0;
    if (syscall(SYS_statx, -1, "", AT_EMPTY_PATH, STATX_BASIC_STATS, &fstx) != -1 ||
        errno != EBADF) {
        printf("STATX-EMPTY-BADFD-FAIL errno=%d\n", errno);
        return 12;
    }
    close(fd);
    printf("STATX-EMPTY-PROBE-OK\n");

    unsigned cpu = 99, node = 99;
    if (syscall(SYS_getcpu, &cpu, &node, 0) != 0) {
        perror("getcpu");
        return 5;
    }
    printf("CPU-OK cpu=%u node=%u\n", cpu, node);

    long mb = syscall(SYS_membarrier, MEMBARRIER_CMD_QUERY, 0, 0);
    printf("MEMBARRIER-QUERY=%ld\n", mb);
    if (mb < 0) {
        perror("membarrier");
        return 6;
    }

    cpu_set_t set;
    CPU_ZERO(&set);
    CPU_SET(0, &set);
    if (sched_setaffinity(0, sizeof(set), &set) != 0) {
        perror("sched_setaffinity");
        return 7;
    }
    printf("AFFINITY-OK\n");
    printf("STATX-PROBE-OK\n");
    return 0;
}
