/* qs_heapmap: reproduce QV4's heap/mark-bitmap layout: a large anonymous
 * mmap, a smaller mark bitmap, page-granular mprotect toggles, and a write to
 * every mark-bitmap page.  Prints the addresses so a guest crash can be
 * compared with the mmap layout.
 */
#include <errno.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>

int main(void)
{
    const size_t heap_len = 64u * 1024 * 1024;
    const size_t mark_len = 2u * 1024 * 1024;

    char *heap = mmap(NULL, heap_len, PROT_READ | PROT_WRITE,
                      MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0);
    printf("QS-HEAP heap=%p len=%zu errno=%d\n", heap, heap_len, errno);
    fflush(stdout);

    char *mark = mmap(NULL, mark_len, PROT_READ | PROT_WRITE,
                      MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    printf("QS-HEAP mark=%p len=%zu errno=%d\n", mark, mark_len, errno);
    fflush(stdout);

    /* First touch, like the collector's initial commit. */
    for (size_t i = 0; i < mark_len; i += 4096)
        mark[i] = 1;
    printf("QS-HEAP mark touched\n");
    fflush(stdout);

    /* Toggle the bitmap the way a full GC does: the marking phase protects
     * the whole heap read-only, then restores write access. */
    if (mprotect(heap, heap_len, PROT_READ) != 0)
        printf("QS-HEAP heap RO failed errno=%d\n", errno);
    printf("QS-HEAP heap RO\n");
    fflush(stdout);

    for (size_t i = 0; i < mark_len; i += 4096)
        mark[i] = 2;
    printf("QS-HEAP mark rewritten while heap RO\n");
    fflush(stdout);

    if (mprotect(heap, heap_len, PROT_READ | PROT_WRITE) != 0)
        printf("QS-HEAP heap RW failed errno=%d\n", errno);
    for (size_t i = 0; i < heap_len; i += 4096)
        heap[i] = 3;
    printf("QS-HEAP heap rewritten\n");
    fflush(stdout);

    /* A guard page adjacent to the heap, then the bitmap stays writable. */
    if (mprotect(heap + heap_len - 4096, 4096, PROT_NONE) != 0)
        printf("QS-HEAP guard failed errno=%d\n", errno);
    printf("QS-HEAP guard set\n");
    fflush(stdout);

    unsigned sum = 0;
    for (size_t i = 0; i < mark_len; i += 4096)
        sum += (unsigned char)mark[i];
    printf("QS-HEAP bitmap sum=%u\n", sum);
    printf("QS-HEAP DONE\n");
    return 0;
}
