/*
 * FerrumOS NUMA memory-policy probe.
 *
 * This kernel has one NUMA node.  The API is still real: `set_mempolicy`
 * stores a policy per address space, `get_mempolicy` reports it back, node
 * masks naming any node other than 0 are EINVAL, `move_pages` fills per-page
 * statuses, and the capability checks are the Linux ones.  The probe runs as a
 * static glibc binary under the Linux ABI.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef SYS_mbind
#define SYS_mbind 237
#endif
#ifndef SYS_set_mempolicy
#define SYS_set_mempolicy 238
#endif
#ifndef SYS_get_mempolicy
#define SYS_get_mempolicy 239
#endif
#ifndef SYS_migrate_pages
#define SYS_migrate_pages 256
#endif
#ifndef SYS_move_pages
#define SYS_move_pages 279
#endif
#ifndef SYS_set_mempolicy_home_node
#define SYS_set_mempolicy_home_node 450
#endif

#define MPOL_DEFAULT 0
#define MPOL_PREFERRED 1
#define MPOL_BIND 2
#define MPOL_INTERLEAVE 3
#define MPOL_F_NODE (1UL << 0)
#define MPOL_F_ADDR (1UL << 1)
#define MPOL_F_MEMS_ALLOWED (1UL << 2)
#define MPOL_MF_STRICT (1UL << 0)
#define MPOL_MF_MOVE (1UL << 1)
#define MPOL_MF_MOVE_ALL (1UL << 2)

static int failures;

#define CHECK(cond, what)                                                      \
    do {                                                                       \
        if (!(cond)) {                                                         \
            printf("NUMA-FAIL %s (line %d)\n", (what), __LINE__);              \
            failures++;                                                        \
        }                                                                      \
    } while (0)

#define EXPECT(expr, want, what)                                               \
    do {                                                                       \
        errno = 0;                                                             \
        long _r = (long)(expr);                                                \
        if (_r != (want)) {                                                    \
            printf("NUMA-MISMATCH %s got=%ld errno=%d want=%ld\n", (what),     \
                   _r, errno, (long)(want));                                   \
            failures++;                                                        \
        }                                                                      \
    } while (0)

static void set_mask(unsigned long *m, int node) {
    memset(m, 0, 16);
    if (node >= 0)
        m[node / (8 * sizeof(unsigned long))] |= 1UL << (node % (8 * sizeof(unsigned long)));
}

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);

    unsigned long mask[2];
    unsigned long out[2];
    unsigned long empty[2] = {0, 0};
    int mode = -1;
    char *page = mmap(NULL, 4096, PROT_READ | PROT_WRITE,
                      MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(page != MAP_FAILED, "mmap page");
    if (page == MAP_FAILED)
        return 1;
    page[0] = 1;

    /* Default state: mode DEFAULT, allowed set is node 0. */
    EXPECT(syscall(SYS_get_mempolicy, &mode, out, 128, 0, 0), 0,
           "get default policy");
    CHECK(mode == MPOL_DEFAULT, "default mode is MPOL_DEFAULT");
    memset(out, 0xff, sizeof(out));
    EXPECT(syscall(SYS_get_mempolicy, &mode, out, 128, 0,
                   MPOL_F_MEMS_ALLOWED), 0, "get MEMS_ALLOWED");
    CHECK((out[0] & 1UL) != 0, "allowed mask contains node 0");
    CHECK((out[0] & ~1UL) == 0, "allowed mask contains only node 0");

    /* Bind to node 0 and read it back. */
    set_mask(mask, 0);
    EXPECT(syscall(SYS_set_mempolicy, MPOL_BIND, mask, 128), 0,
           "set BIND node 0");
    memset(out, 0, sizeof(out));
    EXPECT(syscall(SYS_get_mempolicy, &mode, out, 128, 0, 0), 0,
           "get BIND policy");
    CHECK(mode == MPOL_BIND, "stored mode is BIND");
    CHECK((out[0] & 1UL) != 0, "stored BIND mask contains node 0");

    /* Preferred with a NULL mask means the local node. */
    EXPECT(syscall(SYS_set_mempolicy, MPOL_PREFERRED, 0, 0), 0,
           "set PREFERRED local");
    memset(out, 0, sizeof(out));
    EXPECT(syscall(SYS_get_mempolicy, &mode, out, 128, 0, 0), 0,
           "get PREFERRED policy");
    CHECK(mode == MPOL_PREFERRED, "stored mode is PREFERRED");
    CHECK((out[0] & 1UL) != 0, "preferred local node is node 0");

    /* The single node is also the answer for a mapped address. */
    EXPECT(syscall(SYS_get_mempolicy, &mode, 0, 0, page,
                   MPOL_F_NODE | MPOL_F_ADDR), 0, "get page node");
    CHECK(mode == 0, "mapped page is on node 0");

    /* Negative cases. */
    set_mask(mask, 1);
    EXPECT(syscall(SYS_set_mempolicy, MPOL_BIND, mask, 128), -1,
           "set BIND node 1");
    CHECK(errno == EINVAL, "BIND node 1 is EINVAL");
    set_mask(mask, 0);
    EXPECT(syscall(SYS_set_mempolicy, MPOL_BIND, empty, 128), -1,
           "set BIND empty mask");
    CHECK(errno == EINVAL, "BIND empty mask is EINVAL");
    EXPECT(syscall(SYS_set_mempolicy, 99, mask, 128), -1,
           "set unknown policy");
    CHECK(errno == EINVAL, "unknown policy is EINVAL");
    EXPECT(syscall(SYS_set_mempolicy, MPOL_BIND, mask, 0), -1,
           "set BIND maxnode 0");
    CHECK(errno == EINVAL, "maxnode 0 is EINVAL");
    EXPECT(syscall(SYS_get_mempolicy, &mode, out, 0, 0, 0), -1,
           "get maxnode 0");
    CHECK(errno == EINVAL, "get maxnode 0 is EINVAL");
    EXPECT(syscall(SYS_get_mempolicy, &mode, out, 128, 0, 8), -1,
           "get unknown flags");
    CHECK(errno == EINVAL, "get unknown flags is EINVAL");
    EXPECT(syscall(SYS_get_mempolicy, &mode, out, 128, (void *)8,
                   MPOL_F_NODE | MPOL_F_ADDR), -1, "get unmapped address");
    CHECK(errno == EFAULT, "unmapped address is EFAULT");

    /* mbind: policy validation and the MOVE_ALL capability gate. */
    EXPECT(syscall(SYS_mbind, page, 4096, MPOL_BIND, mask, 128, 0), 0,
           "mbind node 0");
    set_mask(mask, 1);
    EXPECT(syscall(SYS_mbind, page, 4096, MPOL_BIND, mask, 128, 0), -1,
           "mbind node 1");
    CHECK(errno == EINVAL, "mbind node 1 is EINVAL");
    set_mask(mask, 0);
    EXPECT(syscall(SYS_mbind, page, 4096, MPOL_BIND, mask, 128, 8), -1,
           "mbind unknown flags");
    CHECK(errno == EINVAL, "mbind unknown flags is EINVAL");
    EXPECT(syscall(SYS_mbind, page, 0, MPOL_BIND, mask, 128, 0), 0,
           "mbind zero length");

    /* move_pages: per-page statuses, not a call-level error. */
    void *pages[1] = {page};
    int nodes[1] = {0};
    int status[1] = {99};
    EXPECT(syscall(SYS_move_pages, 0, 1, pages, nodes, status, 0), 0,
           "move_pages node 0");
    CHECK(status[0] == 0, "move_pages status 0");
    nodes[0] = 1;
    status[0] = 99;
    EXPECT(syscall(SYS_move_pages, 0, 1, pages, nodes, status, 0), 0,
           "move_pages node 1 call");
    CHECK(status[0] == -EINVAL, "move_pages node 1 status -EINVAL");
    nodes[0] = 0;
    void *bad[1] = {(void *)0x700000000000ULL};
    status[0] = 99;
    EXPECT(syscall(SYS_move_pages, 0, 1, bad, nodes, status, 0), 0,
           "move_pages unmapped call");
    CHECK(status[0] == -ENOENT, "move_pages unmapped status -ENOENT");
    EXPECT(syscall(SYS_move_pages, 0, 1, pages, nodes, status, 1), -1,
           "move_pages flags");
    CHECK(errno == EINVAL, "move_pages flags is EINVAL");
    EXPECT(syscall(SYS_move_pages, 0, 1, pages, nodes, 0, 0), -1,
           "move_pages NULL status");
    CHECK(errno == EINVAL, "move_pages NULL status is EINVAL");
    EXPECT(syscall(SYS_move_pages, -1, 1, pages, nodes, status, 0), -1,
           "move_pages negative pid");
    CHECK(errno == EINVAL, "move_pages negative pid is EINVAL");
    EXPECT(syscall(SYS_move_pages, 999999, 1, pages, nodes, status, 0), -1,
           "move_pages unknown pid");
    CHECK(errno == ESRCH, "move_pages unknown pid is ESRCH");

    /* migrate_pages: node masks are validated, nothing needs moving. */
    unsigned long oldm[2], newm[2];
    set_mask(oldm, 0);
    set_mask(newm, 0);
    EXPECT(syscall(SYS_migrate_pages, 0, 128, oldm, newm), 0,
           "migrate_pages node 0");
    set_mask(oldm, 1);
    EXPECT(syscall(SYS_migrate_pages, 0, 128, oldm, newm), -1,
           "migrate_pages old node 1");
    CHECK(errno == EINVAL, "migrate_pages old node 1 is EINVAL");
    EXPECT(syscall(SYS_migrate_pages, 999999, 128, oldm, newm), -1,
           "migrate_pages unknown pid");
    CHECK(errno == ESRCH, "migrate_pages unknown pid is ESRCH");

    /* set_mempolicy_home_node: alignment, flags, node and CAP_SYS_NICE. */
    EXPECT(syscall(SYS_set_mempolicy_home_node, page, 4096, 0, 0), 0,
           "home node 0");
    EXPECT(syscall(SYS_set_mempolicy_home_node, page, 4096, 1, 0), -1,
           "home node 1");
    CHECK(errno == EINVAL, "home node 1 is EINVAL");
    EXPECT(syscall(SYS_set_mempolicy_home_node, page, 4096, 0, 1), -1,
           "home flags 1");
    CHECK(errno == EINVAL, "home flags 1 is EINVAL");
    EXPECT(syscall(SYS_set_mempolicy_home_node, page + 1, 4096, 0, 0), -1,
           "home unaligned");
    CHECK(errno == EINVAL, "home unaligned is EINVAL");
    EXPECT(syscall(SYS_set_mempolicy_home_node, page, 0, 0, 0), -1,
           "home zero length");
    CHECK(errno == EINVAL, "home zero length is EINVAL");

    /* fork inherits the address-space policy, like Linux's mm copy. */
    set_mask(mask, 0);
    EXPECT(syscall(SYS_set_mempolicy, MPOL_BIND, mask, 128), 0,
           "set BIND before fork");
    pid_t child = fork();
    if (child == 0) {
        int cmode = -1;
        unsigned long cmask[2] = {0, 0};
        long r = syscall(SYS_get_mempolicy, &cmode, cmask, 128, 0, 0);
        _exit(r == 0 && cmode == MPOL_BIND && (cmask[0] & 1) ? 0 : 1);
    }
    CHECK(child > 0, "fork for policy inheritance");
    if (child > 0) {
        int st = 0;
        CHECK(waitpid(child, &st, 0) == child, "wait child");
        CHECK(WIFEXITED(st) && WEXITSTATUS(st) == 0,
              "child inherits BIND policy");
    }

    /* An unprivileged task may not set a home node or move another task's
       pages: both are CAP_SYS_NICE operations on Linux. */
    child = fork();
    if (child == 0) {
        if (setresuid(1000, 1000, 1000) != 0)
            _exit(10);
        errno = 0;
        long r = syscall(SYS_set_mempolicy_home_node, page, 4096, 0, 0);
        if (r != -1 || errno != EPERM)
            _exit(11);
        int st[1] = {0};
        void *p[1] = {page};
        int n[1] = {0};
        errno = 0;
        r = syscall(SYS_move_pages, getppid(), 1, p, n, st, 0);
        if (r != -1 || errno != EPERM)
            _exit(12);
        _exit(0);
    }
    CHECK(child > 0, "fork for capability checks");
    if (child > 0) {
        int st = 0;
        CHECK(waitpid(child, &st, 0) == child, "wait capability child");
        CHECK(WIFEXITED(st) && WEXITSTATUS(st) == 0,
              "unprivileged NUMA calls are EPERM");
    }

    /* Restore the default policy for the rest of the process. */
    EXPECT(syscall(SYS_set_mempolicy, MPOL_DEFAULT, 0, 0), 0,
           "restore DEFAULT");
    munmap(page, 4096);

    if (failures) {
        printf("NUMA-FAILED failures=%d\n", failures);
        return 1;
    }
    printf("NUMA-OK\n");
    return 0;
}
