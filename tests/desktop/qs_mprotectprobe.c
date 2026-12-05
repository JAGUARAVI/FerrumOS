/* qs_mprotectprobe: the mmap/mprotect cycle a JS heap uses.
 * mmap RW, write, mprotect NONE, mprotect RW, read back.  Then a separate
 * PROT_NONE reservation made writable and touched page by page.
 */
#include <errno.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>

int main(void)
{
    const size_t len = 16 * 4096;
    printf("QS-MP mmap rw\n");
    fflush(stdout);
    char *p = mmap(NULL, len, PROT_READ | PROT_WRITE,
                   MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (p == MAP_FAILED) {
        printf("QS-MP mmap failed errno=%d\n", errno);
        return 1;
    }
    memset(p, 0x5a, len);

    printf("QS-MP protect none\n");
    fflush(stdout);
    if (mprotect(p, len, PROT_NONE) != 0)
        printf("QS-MP none failed errno=%d\n", errno);

    printf("QS-MP protect rw again\n");
    fflush(stdout);
    if (mprotect(p, len, PROT_READ | PROT_WRITE) != 0)
        printf("QS-MP rw failed errno=%d\n", errno);

    int bad = 0;
    for (size_t i = 0; i < len; i += 4096)
        if (p[i] != 0x5a) bad++;
    printf("QS-MP retained pages bad=%d\n", bad);
    fflush(stdout);

    printf("QS-MP protect none 2\n");
    fflush(stdout);
    mprotect(p, len, PROT_NONE);
    printf("QS-MP touch none (expect SIGSEGV, skip)\n");
    mprotect(p, len, PROT_READ | PROT_WRITE);

    printf("QS-MP madvise dontneed\n");
    fflush(stdout);
    madvise(p, len, MADV_DONTNEED);
    int zero = 0;
    for (size_t i = 0; i < len; i += 4096)
        if (p[i] == 0) zero++;
    printf("QS-MP after DONTNEED zero-pages=%d\n", zero);
    fflush(stdout);

    munmap(p, len);
    printf("QS-MP DONE\n");
    return 0;
}
