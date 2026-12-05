/* qs_reserve: the QV4 heap pattern from V4's PageAllocator:
 *   mmap(len, PROT_NONE, MAP_PRIVATE|MAP_ANONYMOUS|MAP_NORESERVE)
 *   mprotect(chunk, RW) and touch
 *   mprotect(chunk, PROT_NONE) again and back
 * A PROT_NONE reservation that is committed piecewise is the shape that a
 * simple RW mapping probe cannot exercise.
 */
#include <errno.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>

int main(void)
{
    const size_t len = 64u * 1024 * 1024;
    const size_t chunk = 1u * 1024 * 1024;

    char *p = mmap(NULL, len, PROT_NONE,
                   MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0);
    printf("QS-RESERVE mmap-none %p errno=%d\n", p, errno);
    fflush(stdout);
    if (p == MAP_FAILED)
        return 1;

    int committed = 0;
    for (size_t off = 0; off < len; off += chunk) {
        if (mprotect(p + off, chunk, PROT_READ | PROT_WRITE) != 0) {
            printf("QS-RESERVE commit %zu failed errno=%d\n", off, errno);
            fflush(stdout);
            break;
        }
        memset(p + off, 0x33, chunk);
        committed++;
    }
    printf("QS-RESERVE committed=%d\n", committed);
    fflush(stdout);

    /* Decommit and recommit: the GC's free-page path. */
    for (size_t off = 0; off < len; off += chunk) {
        if (mprotect(p + off, chunk, PROT_NONE) != 0) {
            printf("QS-RESERVE decommit %zu failed errno=%d\n", off, errno);
            break;
        }
    }
    for (size_t off = 0; off < len; off += chunk) {
        if (mprotect(p + off, chunk, PROT_READ | PROT_WRITE) != 0) {
            printf("QS-RESERVE recommit %zu failed errno=%d\n", off, errno);
            break;
        }
        memset(p + off, 0x44, chunk);
    }
    int bad = 0;
    for (size_t off = 0; off < len; off += chunk)
        if (p[off] != 0x44) bad++;
    printf("QS-RESERVE bad=%d\n", bad);
    printf("QS-RESERVE madvise\n");
    fflush(stdout);
    madvise(p, len, MADV_DONTNEED);
    printf("QS-RESERVE DONE\n");
    return 0;
}
