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

    unsigned long mask = 1UL;
    if (sched_setaffinity(0, sizeof(mask), &mask) != 0) {
        perror("sched_setaffinity");
        return 7;
    }
    printf("AFFINITY-OK\n");
    printf("STATX-PROBE-OK\n");
    return 0;
}
