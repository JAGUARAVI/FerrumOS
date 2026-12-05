/* qs_mremapprobe: QV4's PageAllocator grows its heap with mremap.
 * mmap, write, mremap(MAYMOVE, bigger), write the new tail, repeat.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>

int main(void)
{
    size_t len = 1u * 1024 * 1024;
    char *p = mmap(NULL, len, PROT_READ | PROT_WRITE,
                   MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    printf("QS-MREMAPPROBE mmap %p errno=%d\n", p, errno);
    fflush(stdout);
    if (p == MAP_FAILED)
        return 1;
    memset(p, 0x11, len);

    for (int step = 0; step < 4; step++) {
        size_t new_len = len * 2;
        char *q = mremap(p, len, new_len, MREMAP_MAYMOVE);
        printf("QS-MREMAPPROBE mremap %zu->%zu q=%p errno=%d\n",
               len, new_len, q, errno);
        fflush(stdout);
        if (q == MAP_FAILED) {
            printf("QS-MREMAPPROBE FAIL\n");
            return 1;
        }
        /* The old bytes must survive, and the tail must be writable. */
        int old_ok = 1;
        for (size_t i = 0; i < len; i += 4096)
            if (q[i] != 0x11) old_ok = 0;
        memset(q + len, 0x22, new_len - len);
        printf("QS-MREMAPPROBE old_ok=%d\n", old_ok);
        fflush(stdout);
        p = q;
        len = new_len;
    }

    /* Shrink in place: V4 also releases pages this way. */
    char *r = mremap(p, len, len / 2, 0);
    printf("QS-MREMAPPROBE shrink=%p errno=%d\n", r, errno);
    fflush(stdout);
    printf("QS-MREMAPPROBE DONE\n");
    return 0;
}
