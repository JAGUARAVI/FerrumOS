/* Linux copy-on-write fork probe for FerrumOS.
 *
 * PMM free-page counts (sysinfo) prove that fork only COWs private pages:
 *   - child writes allocate private copies, the parent keeps its data;
 *   - MEMFD MAP_SHARED and MAP_SHARED|MAP_ANONYMOUS are never COW'd;
 *   - repeated fork/exit cycles return every page and every reference;
 *   - a parent write after the child exits reuses the sole COW page.
 *
 * Build: gcc -static -O2 -no-pie cow_fork.c -o cow-fork
 * Run:   linux /disk/bin/cow-fork
 */
#define _GNU_SOURCE
#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/sysinfo.h>
#include <sys/wait.h>
#include <unistd.h>

#define PAGE 4096UL
#define COW_LEN (8UL * 1024 * 1024)
#define CYCLE_LEN (2UL * 1024 * 1024)

static int fail(const char *what, long v)
{
    printf("COW-FAIL %s (%ld, errno=%d)\n", what, v, errno);
    fflush(stdout);
    return 1;
}

static unsigned long long free_bytes(void)
{
    struct sysinfo si;
    if (sysinfo(&si) != 0)
        return 0;
    return (unsigned long long)si.freeram * (si.mem_unit ? si.mem_unit : 1);
}

static unsigned char pattern(size_t i)
{
    return (unsigned char)(i * 13 + 7);
}

static int wait_ok(pid_t pid)
{
    int st = 0;
    if (waitpid(pid, &st, 0) != pid)
        return 0;
    return WIFEXITED(st) && WEXITSTATUS(st) == 0;
}

int main(void)
{
    int go[2], done[2], go2[2];
    if (pipe(go) || pipe(done) || pipe(go2))
        return fail("pipe", -1);

    unsigned char *p = mmap(NULL, COW_LEN, PROT_READ | PROT_WRITE,
                            MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (p == MAP_FAILED)
        return fail("cow mmap", -1);
    size_t pages = COW_LEN / PAGE;
    for (size_t i = 0; i < pages; i++)
        p[i * PAGE] = pattern(i);
    unsigned long long before = free_bytes();

    pid_t pid = fork();
    if (pid < 0)
        return fail("fork", pid);
    if (pid == 0) {
        char c;
        if (read(go[0], &c, 1) != 1)
            _exit(3);
        int bad = 0;
        for (size_t i = 0; i < pages; i++) {
            if (p[i * PAGE] != pattern(i)) {
                bad = 1;
                break;
            }
        }
        if (!bad) {
            /* Writing each page forces one private copy per page. */
            for (size_t i = 0; i < pages; i++)
                p[i * PAGE] = (unsigned char)~pattern(i);
        }
        c = bad ? 'F' : 'C';
        if (write(done[1], &c, 1) != 1)
            _exit(4);
        if (read(go2[0], &c, 1) != 1)
            _exit(5);
        _exit(bad ? 1 : 0);
    }
    if (write(go[1], "x", 1) != 1)
        return fail("child start", -1);
    /* Let the child verify and copy while the parent waits, so the free-page
     * sample below sees the child's pages but not its teardown. */
    char result = 0;
    if (read(done[0], &result, 1) != 1)
        return fail("child handshake", -1);
    unsigned long long during = free_bytes();
    if (write(go2[1], "x", 1) != 1)
        return fail("child release", -1);
    if (!wait_ok(pid))
        return fail("child status", 0);
    if (result != 'C')
        return fail("child saw wrong data", result);

    unsigned long long used = before > during ? before - during : 0;
    if (used < COW_LEN - 2UL * 1024 * 1024)
        return fail("fork did not COW child writes", (long)used);
    for (size_t i = 0; i < pages; i++) {
        if (p[i * PAGE] != pattern(i))
            return fail("parent data changed by child", (long)i);
    }
    /* The parent still owns a COW PTE with no other reference; writing it
     * must reuse the page instead of allocating a copy. */
    unsigned long long before_parent_write = free_bytes();
    p[0] = 0x11;
    if (p[0] != 0x11)
        return fail("parent write", p[0]);
    unsigned long long after_parent_write = free_bytes();
    if (before_parent_write > after_parent_write
        && before_parent_write - after_parent_write > 64 * 1024)
        return fail("last COW reference was copied", 0);
    printf("COW-WRITE-OK during=%llu used=%llu\n", during, used);
    fflush(stdout);

    unsigned long long after_exit = free_bytes();
    unsigned long long leaked = before > after_exit ? before - after_exit : 0;
    if (leaked > 1024 * 1024)
        return fail("child exit leaked pages", (long)leaked);
    printf("COW-EXIT-FREE-OK before=%llu after=%llu\n", before, after_exit);
    fflush(stdout);

    /* ---- MAP_SHARED memfd must never be COW'd ---- */
    int fd = syscall(SYS_memfd_create, "cowshare", 0);
    if (fd < 0)
        return fail("memfd_create", fd);
    if (ftruncate(fd, PAGE) != 0)
        return fail("memfd ftruncate", -1);
    char *m = mmap(NULL, PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (m == MAP_FAILED)
        return fail("memfd mmap", -1);
    strcpy(m, "SHARED-PARENT");
    pid = fork();
    if (pid < 0)
        return fail("memfd fork", pid);
    if (pid == 0) {
        char c;
        if (read(go[0], &c, 1) != 1)
            _exit(3);
        if (strcmp(m, "SHARED-PARENT") != 0)
            _exit(6);
        strcpy(m, "SHARED-CHILD");
        if (write(done[1], "C", 1) != 1)
            _exit(4);
        if (read(go2[0], &c, 1) != 1)
            _exit(5);
        _exit(0);
    }
    if (write(go[1], "x", 1) != 1)
        return fail("memfd child start", -1);
    if (read(done[0], &result, 1) != 1 || result != 'C')
        return fail("memfd child handshake", -1);
    if (strcmp(m, "SHARED-CHILD") != 0)
        return fail("MAP_SHARED page was COW'd", 0);
    if (write(go2[1], "x", 1) != 1 || !wait_ok(pid))
        return fail("memfd child status", 0);
    munmap(m, PAGE);
    close(fd);
    printf("COW-MEMFD-SHARED-OK\n");
    fflush(stdout);

    /* ---- shared anonymous pages are writable in both processes ---- */
    char *s = mmap(NULL, PAGE, PROT_READ | PROT_WRITE,
                   MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    if (s == MAP_FAILED)
        return fail("shared anon mmap", -1);
    strcpy(s, "ANON-PARENT");
    pid = fork();
    if (pid < 0)
        return fail("shared anon fork", pid);
    if (pid == 0) {
        char c;
        if (read(go[0], &c, 1) != 1)
            _exit(3);
        if (strcmp(s, "ANON-PARENT") != 0)
            _exit(6);
        strcpy(s, "ANON-CHILD");
        if (write(done[1], "C", 1) != 1)
            _exit(4);
        if (read(go2[0], &c, 1) != 1)
            _exit(5);
        _exit(0);
    }
    if (write(go[1], "x", 1) != 1)
        return fail("shared anon child start", -1);
    if (read(done[0], &result, 1) != 1 || result != 'C')
        return fail("shared anon child handshake", -1);
    if (strcmp(s, "ANON-CHILD") != 0)
        return fail("shared anon page was COW'd", 0);
    if (write(go2[1], "x", 1) != 1 || !wait_ok(pid))
        return fail("shared anon child status", 0);
    munmap(s, PAGE);
    printf("COW-ANON-SHARED-OK\n");
    fflush(stdout);

    /* ---- fork must not materialize a demand reservation ---- */
    unsigned char *lazy = mmap(NULL, 16UL * 1024 * 1024,
                               PROT_READ | PROT_WRITE,
                               MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (lazy == MAP_FAILED)
        return fail("lazy fork mmap", -1);
    lazy[0] = 0x5A;
    unsigned long long lazy_before = free_bytes();
    pid = fork();
    if (pid < 0)
        return fail("lazy fork", pid);
    if (pid == 0) {
        char c;
        if (read(go[0], &c, 1) != 1)
            _exit(3);
        if (lazy[0] != 0x5A)
            _exit(8);
        if (write(done[1], "C", 1) != 1)
            _exit(4);
        if (read(go2[0], &c, 1) != 1)
            _exit(5);
        _exit(0);
    }
    if (write(go[1], "x", 1) != 1)
        return fail("lazy child start", -1);
    if (read(done[0], &result, 1) != 1 || result != 'C')
        return fail("lazy child handshake", -1);
    unsigned long long lazy_during = free_bytes();
    unsigned long long lazy_drop = lazy_before > lazy_during
        ? lazy_before - lazy_during : 0;
    if (lazy_drop > 1024 * 1024)
        return fail("fork materialized lazy pages", (long)lazy_drop);
    if (write(go2[1], "x", 1) != 1 || !wait_ok(pid))
        return fail("lazy child status", 0);
    if (lazy[0] != 0x5A)
        return fail("lazy parent data changed", lazy[0]);
    munmap(lazy, 16UL * 1024 * 1024);
    printf("COW-LAZY-FORK-OK drop=%llu\n", lazy_drop);
    fflush(stdout);

    /* ---- many fork/exit cycles must not leak references or pages ---- */
    unsigned char *c = mmap(NULL, CYCLE_LEN, PROT_READ | PROT_WRITE,
                            MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (c == MAP_FAILED)
        return fail("cycle mmap", -1);
    size_t cpages = CYCLE_LEN / PAGE;
    for (size_t i = 0; i < cpages; i++)
        c[i * PAGE] = pattern(i);
    unsigned long long cycle_before = free_bytes();
    for (int cycle = 0; cycle < 24; cycle++) {
        pid = fork();
        if (pid < 0)
            return fail("cycle fork", pid);
        if (pid == 0) {
            if (c[(size_t)(cycle % (int)cpages) * PAGE] != pattern(cycle % (int)cpages))
                _exit(7);
            _exit(0);
        }
        if (!wait_ok(pid))
            return fail("cycle child", cycle);
    }
    unsigned long long cycle_after = free_bytes();
    unsigned long long cycle_leak = cycle_before > cycle_after
        ? cycle_before - cycle_after : 0;
    if (cycle_leak > 1024 * 1024)
        return fail("fork/exit cycles leaked", (long)cycle_leak);
    printf("COW-CYCLES-OK before=%llu after=%llu leak=%llu\n",
           cycle_before, cycle_after, cycle_leak);
    fflush(stdout);

    munmap(c, CYCLE_LEN);
    munmap(p, COW_LEN);
    printf("COW-FORK-OK\n");
    fflush(stdout);
    return 0;
}
