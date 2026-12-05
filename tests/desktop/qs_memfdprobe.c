/* qs_memfdprobe: the memfd lifetime the QV4 heap actually uses.
 *
 * QV4 reserves its heap with mmap(PROT_NONE) on a memfd, closes the
 * descriptor, then mprotect()s a chunk writable and touches it.  On Linux the
 * mapping itself keeps the object alive.  Here the reservation is lazy (no
 * leaf is installed for PROT_NONE), so the first touch after close() depends
 * on the memfd object still existing.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <unistd.h>

static int memfd_create_compat(const char *name, unsigned flags)
{
    return (int)syscall(319, name, flags); /* SYS_memfd_create */
}

int main(void)
{
    printf("QS-MEMFD create\n");
    fflush(stdout);
    int fd = memfd_create_compat("qs-heap", 0);
    printf("QS-MEMFD fd=%d errno=%d\n", fd, errno);
    fflush(stdout);
    if (fd < 0)
        return 1;

    ftruncate(fd, 64 * 1024);

    /* 1: a private mapping made writable immediately is filled eagerly. */
    char *eager = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
    printf("QS-MEMFD eager=%p errno=%d\n", eager, errno);
    fflush(stdout);

    /* 2: the QV4 shape: a PROT_NONE reservation is tracked but lazy. */
    char *p = mmap(NULL, 64 * 1024, PROT_NONE, MAP_PRIVATE | MAP_NORESERVE,
                   fd, 0);
    printf("QS-MEMFD reserve=%p errno=%d\n", p, errno);
    fflush(stdout);
    if (p == MAP_FAILED)
        return 1;

    close(fd);
    printf("QS-MEMFD closed fd\n");
    fflush(stdout);

    if (mprotect(p, 4096, PROT_READ | PROT_WRITE) != 0) {
        printf("QS-MEMFD mprotect failed errno=%d\n", errno);
        fflush(stdout);
    }
    printf("QS-MEMFD touching committed page\n");
    fflush(stdout);
    p[0] = 0x5a;
    printf("QS-MEMFD wrote p[0]=%d\n", p[0]);
    fflush(stdout);

    if (eager != MAP_FAILED) {
        eager[0] = 0x11;
        printf("QS-MEMFD eager content ok=%d\n", eager[0]);
        fflush(stdout);
    }
    printf("QS-MEMFD DONE\n");
    return 0;
}
