/* PIE/ld.so brk regression: the heap must not overwrite the in-tree loader. */
#define _GNU_SOURCE
#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    void *old = sbrk(0);
    if (old == (void *)-1 || old == NULL) {
        printf("BRK-FAIL initial sbrk errno=%d\n", errno);
        return 1;
    }
    printf("BRK-PROBE old=%p\n", old);

    /* This would have crossed the old 0x600000 ld.so base. */
    errno = 0;
    if (brk((void *)0x00F00000) == 0) {
        printf("BRK-FAIL crossed loader new=%p\n", sbrk(0));
        return 1;
    }
    if (sbrk(0) != old) {
        printf("BRK-FAIL moved after rejected brk old=%p now=%p errno=%d\n",
               old, sbrk(0), errno);
        return 1;
    }

    /* A normal 2 MiB heap growth must still succeed below the loader. */
    void *grown = sbrk(2 * 1024 * 1024);
    if (grown == (void *)-1) {
        printf("BRK-FAIL 2MiB growth errno=%d\n", errno);
        return 1;
    }
    memset(grown, 0xA5, 2 * 1024 * 1024);
    printf("BRK-OK old=%p grew=%p\n", old, grown);
    return 0;
}
