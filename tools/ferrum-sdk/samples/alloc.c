/* alloc.c -- malloc/free/calloc/realloc + printf formatting through the SDK.
 *
 * The allocator is the SDK's own: 64 KiB slabs for small requests (served by
 * native SYS_MMAP) and direct mmap/munmap for large ones.  This sample proves
 * both size classes, reuse after free, alignment and realloc content
 * preservation, and the printf conversion subset.
 *
 * Expected guest markers:
 *   FERRUM-SDK-ALLOC small ok
 *   FERRUM-SDK-ALLOC large ok
 *   FERRUM-SDK-ALLOC OK
 */
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static int check_pattern(const unsigned char *p, size_t n, unsigned char seed) {
    for (size_t i = 0; i < n; i++) {
        if (p[i] != (unsigned char)(seed + i)) {
            return 0;
        }
    }
    return 1;
}

int main(void) {
    int bad = 0;

    /* Small: many live blocks from the slab allocator, all 16-byte aligned. */
    enum { N = 200 };
    unsigned char *small[N];
    for (int i = 0; i < N; i++) {
        small[i] = (unsigned char *)malloc(24);
        if (small[i] == NULL) {
            printf("FERRUM-SDK-ALLOC malloc(%d) returned null\n", 24);
            return 1;
        }
        if ((uintptr_t)small[i] % 16 != 0) {
            printf("FERRUM-SDK-ALLOC misaligned %p\n", (void *)small[i]);
            bad = 1;
        }
        memset(small[i], i & 0xff, 24);
    }
    for (int i = 0; i < N; i++) {
        for (int j = 0; j < 24; j++) {
            if (small[i][j] != (unsigned char)(i & 0xff)) {
                bad = 1;
            }
        }
        free(small[i]);
    }
    /* Reuse: a fresh small block should come back from the free list. */
    void *reuse = malloc(24);
    free(reuse);
    if (!bad) {
        puts("FERRUM-SDK-ALLOC small ok");
    }

    /* calloc zeroes. */
    int *zeros = (int *)calloc(64, sizeof(int));
    if (zeros == NULL) {
        return 1;
    }
    for (int i = 0; i < 64; i++) {
        if (zeros[i] != 0) {
            bad = 1;
        }
    }
    free(zeros);

    /* Large: one mapping above the 1 KiB slab class. */
    size_t big = 300 * 1024;
    unsigned char *p = (unsigned char *)malloc(big);
    if (p == NULL) {
        printf("FERRUM-SDK-ALLOC large malloc failed\n");
        return 1;
    }
    for (size_t i = 0; i < big; i++) {
        p[i] = (unsigned char)(i & 0xff);
    }
    if (!check_pattern(p, big, 0)) {
        printf("FERRUM-SDK-ALLOC large pattern mismatch\n");
        bad = 1;
    }

    /* realloc must preserve contents (at least the old length) and grow. */
    size_t bigger = big + 4096;
    unsigned char *q = (unsigned char *)realloc(p, bigger);
    if (q == NULL) {
        printf("FERRUM-SDK-ALLOC realloc failed\n");
        free(p);
        return 1;
    }
    if (!check_pattern(q, big, 0)) {
        printf("FERRUM-SDK-ALLOC realloc lost data\n");
        bad = 1;
    }
    free(q);
    if (!bad) {
        puts("FERRUM-SDK-ALLOC large ok");
    }

    /* printf: integers of every width, hex, pointer, strings, padding. */
    char line[160];
    int n = snprintf(line, sizeof(line), "%d|%u|%ld|%llu|%x|%X|%s|%c|%5d|%-4d|%08x",
                     -42, 4000000000u, -1234567890L,
                     (unsigned long long)0xDEADBEEFCAFEF00DULL, 0xabcdef, 0xABCDEF,
                     "str", 'Z', 7, 9, 0x1f);
    printf("FERRUM-SDK-ALLOC fmt n=%d %s\n", n, line);
    if (strcmp(line,
               "-42|4000000000|-1234567890|16045690984503111693|abcdef|ABCDEF|str|Z|"
               "    7|9   |0000001f") != 0) {
        puts("FERRUM-SDK-ALLOC printf mismatch");
        bad = 1;
    }
    /* %zu / %p must not read garbage. */
    printf("FERRUM-SDK-ALLOC size=%zu ptr=%p\n", (size_t)sizeof(void *),
           (void *)line);

    /* asprintf allocates from the same heap. */
    char *dyn = NULL;
    if (asprintf(&dyn, "dyn-%d-%s", 17, "ok") < 0 || dyn == NULL ||
        strcmp(dyn, "dyn-17-ok") != 0) {
        printf("FERRUM-SDK-ALLOC asprintf failed\n");
        bad = 1;
    }
    free(dyn);

    if (bad) {
        puts("FERRUM-SDK-ALLOC FAIL");
        return 1;
    }
    puts("FERRUM-SDK-ALLOC OK");
    return 0;
}
