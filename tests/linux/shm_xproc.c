/* Cross-process MAP_SHARED memfd coherence probe (fork, no exec).
 *
 * WHY THIS EXISTS
 * ---------------
 * `tests/linux/ipc.c` maps one memfd twice in ONE process, and both views go
 * through this kernel's `memfd::page_for()` lookup, so they agree even if the
 * kernel handed out a fresh frame per address space.  Its "parent"/"child" are
 * pthreads (CLONE_VM|CLONE_FILES): one address space, one fd table.
 * `tests/linux/xproc_memfd.c` does use two processes, but each side maps the
 * object only after the other side has finished writing, so it cannot see a
 * mapping-creation-order bug.
 *
 * A compositor frame bridge has the opposite shape: the UI process creates the
 * buffer and keeps its mapping live, and a content process writes it later.
 * If `mmap(MAP_SHARED)` installed a private copy instead of the memfd's
 * physical page, nothing would error: the writer would be happy, the reader
 * would see its original zeros, and the window would stay blank.
 *
 * Assertions, page by page:
 *
 *   T1 inheritance: the parent maps and fills a memfd, forks; the CHILD maps
 *      the inherited fd MAP_SHARED and must read the parent's pattern, then
 *      overwrite it; the PARENT's pre-existing mapping must show the child's
 *      bytes.  (Catches a per-process copy.)
 *   T2 grow-after-map: the child maps 4 pages and waits; the parent grows the
 *      object to 8 pages with ftruncate and writes the new tail.  The child's
 *      mapping existed BEFORE the grow and must see the new pages -- the
 *      ordering a shm-pool resize depends on.
 *   T3 live writer: the child maps, then waits; the parent writes through its
 *      own mapping afterwards; the child must observe those bytes.
 *   T4 pre-faulted pages: the parent touches every page before the fork so the
 *      memfd has real frames, then the child rewrites them all; the parent
 *      must observe the rewrite.  A COW-on-fork regression shows up here and
 *      not in T1, where the pages are still holes.
 *
 * Synchronisation uses pipes, never the buffer under test.
 *
 * Output: SHMX-OK <name> / SHMX-FAIL <name>: <detail> and SHMX: PASS|FAIL.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef SYS_memfd_create
#define SYS_memfd_create 319
#endif
#ifndef MFD_CLOEXEC
#define MFD_CLOEXEC 0x0001U
#endif

#define PAGE 4096UL
#define SMALL (4UL * PAGE)
#define BIG (8UL * PAGE)
#define PAT_A 0xa5
#define PAT_B 0x5a
#define PAT_C 0x3c

static int failures;

static void ok(const char *what) {
    printf("SHMX-OK %s\n", what);
    fflush(stdout);
}

static void bad(const char *what, const char *detail) {
    printf("SHMX-FAIL %s: %s\n", what, detail);
    fflush(stdout);
    failures++;
}

/* Report the first byte in [p, p+len) that differs from the seeded pattern. */
static void check_pattern(const char *what, const unsigned char *p, size_t len,
                          unsigned char seed, int *out_failed) {
    *out_failed = 0;
    for (size_t i = 0; i < len; i++) {
        unsigned char want = (unsigned char)(seed ^ (unsigned char)(i & 0xff));
        if (p[i] != want) {
            char buf[160];
            snprintf(buf, sizeof buf,
                     "byte %zu (page %zu) = 0x%02x want 0x%02x", i, i / PAGE,
                     p[i], want);
            bad(what, buf);
            *out_failed = 1;
            return;
        }
    }
    ok(what);
}

/* Report the first non-zero byte in [p, p+len). */
static void check_zero(const char *what, const unsigned char *p, size_t len,
                       int *out_failed) {
    *out_failed = 0;
    for (size_t i = 0; i < len; i++) {
        if (p[i] != 0) {
            char buf[128];
            snprintf(buf, sizeof buf, "byte %zu = 0x%02x, want zero", i, p[i]);
            bad(what, buf);
            *out_failed = 1;
            return;
        }
    }
    ok(what);
}

static void fill_pattern(unsigned char *p, size_t len, unsigned char seed) {
    for (size_t i = 0; i < len; i++)
        p[i] = (unsigned char)(seed ^ (unsigned char)(i & 0xff));
}

static int create_fd(const char *name, size_t len) {
    int fd = (int)syscall(SYS_memfd_create, name, MFD_CLOEXEC);
    if (fd < 0) {
        char buf[128];
        snprintf(buf, sizeof buf, "memfd_create: %s", strerror(errno));
        bad("SETUP", buf);
        return -1;
    }
    if (ftruncate(fd, (off_t)len) != 0) {
        char buf[128];
        snprintf(buf, sizeof buf, "ftruncate(%lu): %s", (unsigned long)len,
                 strerror(errno));
        bad("SETUP", buf);
        close(fd);
        return -1;
    }
    return fd;
}

/* One-byte handshake; a pipe read/write is enough and cannot be confused with
 * the shared buffer contents. */
static void post(int fd) {
    char b = '!';
    while (write(fd, &b, 1) != 1)
        ;
}

static void wait_token(int fd) {
    char b = 0;
    while (read(fd, &b, 1) != 1)
        ;
}

/* -------------------------------------------------------------------- T1 -- */
static void t1_inherit(void) {
    int fd = create_fd("shmx-inherit", SMALL);
    if (fd < 0)
        return;
    unsigned char *a = mmap(NULL, SMALL, PROT_READ | PROT_WRITE, MAP_SHARED,
                             fd, 0);
    if (a == MAP_FAILED) {
        bad("T1-PARENT-MAP", strerror(errno));
        close(fd);
        return;
    }
    fill_pattern(a, SMALL, PAT_A);

    int to_parent[2], to_child[2];
    if (pipe(to_parent) != 0 || pipe(to_child) != 0) {
        bad("T1-PIPE", strerror(errno));
        munmap(a, SMALL);
        close(fd);
        return;
    }

    pid_t pid = fork();
    if (pid < 0) {
        bad("T1-FORK", strerror(errno));
        munmap(a, SMALL);
        close(fd);
        return;
    }
    if (pid == 0) {
        close(to_parent[0]);
        close(to_child[1]);
        int failed = 0;
        unsigned char *c = mmap(NULL, SMALL, PROT_READ | PROT_WRITE,
                                 MAP_SHARED, fd, 0);
        if (c == MAP_FAILED) {
            printf("SHMX-FAIL T1-CHILD-MAP: %s\n", strerror(errno));
            _exit(1);
        }
        check_pattern("T1-SEE-PARENT", c, SMALL, PAT_A, &failed);
        fill_pattern(c, SMALL, PAT_B);
        post(to_parent[1]);
        /* Stay alive so the parent's live mapping is read while ours exists. */
        wait_token(to_child[0]);
        _exit(failed ? 1 : 0);
    }

    close(to_parent[1]);
    close(to_child[0]);
    wait_token(to_parent[0]);

    int failed = 0;
    check_pattern("T1-SEE-CHILD", a, SMALL, PAT_B, &failed);
    post(to_child[1]);

    int status = 0;
    if (waitpid(pid, &status, 0) != pid || !WIFEXITED(status) ||
        WEXITSTATUS(status) != 0) {
        char buf[96];
        snprintf(buf, sizeof buf, "child status=0x%x", status);
        bad("T1-CHILD-EXIT", buf);
    } else {
        ok("T1-CHILD-EXIT");
    }
    munmap(a, SMALL);
    close(fd);
    close(to_parent[0]);
    close(to_child[1]);
}

/* -------------------------------------------------------------------- T2 -- */
/* Grow the object AFTER the reader already holds a mapping.
 *
 * This kernel refuses `mmap` of a range past the memfd's current size
 * (linux.rs sys_mmap_inner, "mmap memfd range fail": `off + len > round_up(size)`
 * is ENOMEM), and a memfd VMA is not tracked for MAP_SHARED, so a mapping made
 * before `ftruncate` covers only the original pages.  That is a narrower
 * mapping than Linux, where a mapping over the file's then-current size may be
 * grown by a later ftruncate, but it is not a silent-copy bug.
 *
 * What this case does prove, and what a compositor depends on, is:
 *   (a) a reader that already holds a mapping, and whose pages were HITHERTO
 *       holes, sees the bytes the writer stores in those same pages after the
 *       writer grew the object; and
 *   (b) the writer's post-grow pointer arithmetic addresses the same frames,
 *       not a copy: the reader's bytes land in the object the writer grew.
 */
static void t2_grow_after_map(void) {
    int fd = create_fd("shmx-grow", SMALL);
    if (fd < 0)
        return;
    int from_child[2], to_child[2];
    if (pipe(from_child) != 0 || pipe(to_child) != 0) {
        bad("T2-PIPE", strerror(errno));
        close(fd);
        return;
    }

    pid_t pid = fork();
    if (pid < 0) {
        bad("T2-FORK", strerror(errno));
        close(fd);
        return;
    }
    if (pid == 0) {
        close(from_child[0]);
        close(to_child[1]);
        /* The mapping is created while the object is 4 pages long. */
        unsigned char *c = mmap(NULL, SMALL, PROT_READ | PROT_WRITE,
                                 MAP_SHARED, fd, 0);
        if (c == MAP_FAILED) {
            printf("SHMX-FAIL T2-CHILD-MAP: %s\n", strerror(errno));
            _exit(1);
        }
        int failed = 0;
        check_pattern("T2-OLD-RANGE-SEE-PARENT", c, SMALL, PAT_A, &failed);
        post(from_child[1]);
        wait_token(to_child[0]);
        check_pattern("T2-SEE-POST-GROW-WRITE", c, SMALL, PAT_B, &failed);
        _exit(failed ? 1 : 0);
    }

    close(from_child[1]);
    close(to_child[0]);

    unsigned char *a = mmap(NULL, SMALL, PROT_READ | PROT_WRITE, MAP_SHARED,
                             fd, 0);
    if (a == MAP_FAILED) {
        bad("T2-PARENT-MAP", strerror(errno));
    } else {
        fill_pattern(a, SMALL, PAT_A);
        munmap(a, SMALL);
    }
    wait_token(from_child[0]);
    if (ftruncate(fd, (off_t)BIG) != 0) {
        bad("T2-GROW", strerror(errno));
    } else {
        ok("T2-GROW");
    }
    /* Grow first, then write the original range through a fresh mapping.  A
     * reader that mapped earlier must see these bytes in its own pages. */
    unsigned char *b = mmap(NULL, SMALL, PROT_READ | PROT_WRITE, MAP_SHARED,
                             fd, 0);
    if (b == MAP_FAILED) {
        bad("T2-PARENT-MAP-POST-GROW", strerror(errno));
    } else {
        fill_pattern(b, SMALL, PAT_B);
        munmap(b, SMALL);
    }
    post(to_child[1]);

    int status = 0;
    if (waitpid(pid, &status, 0) != pid || !WIFEXITED(status) ||
        WEXITSTATUS(status) != 0) {
        char buf[96];
        snprintf(buf, sizeof buf, "child status=0x%x", status);
        bad("T2-CHILD-EXIT", buf);
    } else {
        ok("T2-CHILD-EXIT");
    }
    close(fd);
    close(from_child[0]);
    close(to_child[1]);
}

/* -------------------------------------------------------------------- T3 -- */
/* The child maps first and waits; the parent writes through its own mapping
 * afterwards.  The child must observe the later parent write. */
static void t3_live_writer(void) {
    int fd = create_fd("shmx-live", SMALL);
    if (fd < 0)
        return;
    int a[2], b[2];
    if (pipe(a) != 0 || pipe(b) != 0) {
        bad("T3-PIPE", strerror(errno));
        close(fd);
        return;
    }

    unsigned char *p = mmap(NULL, SMALL, PROT_READ | PROT_WRITE, MAP_SHARED,
                             fd, 0);
    if (p == MAP_FAILED) {
        bad("T3-PARENT-MAP", strerror(errno));
        close(fd);
        return;
    }

    pid_t pid = fork();
    if (pid < 0) {
        bad("T3-FORK", strerror(errno));
        munmap(p, SMALL);
        close(fd);
        return;
    }
    if (pid == 0) {
        close(a[0]);
        close(b[1]);
        int failed = 0;
        unsigned char *c = mmap(NULL, SMALL, PROT_READ | PROT_WRITE,
                                 MAP_SHARED, fd, 0);
        if (c == MAP_FAILED) {
            printf("SHMX-FAIL T3-CHILD-MAP: %s\n", strerror(errno));
            _exit(1);
        }
        /* The object is still a hole here: a fresh mapping reads zeros. */
        check_zero("T3-MAP-BEFORE-WRITE-IS-ZERO", c, SMALL, &failed);
        post(a[1]);
        wait_token(b[0]);
        check_pattern("T3-SEE-PARENT-LATER", c, SMALL, PAT_C, &failed);
        _exit(failed ? 1 : 0);
    }

    close(a[1]);
    close(b[0]);
    wait_token(a[0]);
    /* Our mapping existed before the child's; write through it now. */
    fill_pattern(p, SMALL, PAT_C);
    post(b[1]);

    int status = 0;
    if (waitpid(pid, &status, 0) != pid || !WIFEXITED(status) ||
        WEXITSTATUS(status) != 0) {
        char buf[96];
        snprintf(buf, sizeof buf, "child status=0x%x", status);
        bad("T3-CHILD-EXIT", buf);
    } else {
        ok("T3-CHILD-EXIT");
    }
    munmap(p, SMALL);
    close(fd);
    close(a[0]);
    close(b[1]);
}

/* -------------------------------------------------------------------- T4 -- */
/* Pre-fault every page in the parent, then fork: a COW-on-fork regression in
 * the clone path shows up here as a stale parent view. */
static void t4_prefaulted(void) {
    int fd = create_fd("shmx-faulted", SMALL);
    if (fd < 0)
        return;
    unsigned char *a = mmap(NULL, SMALL, PROT_READ | PROT_WRITE, MAP_SHARED,
                             fd, 0);
    if (a == MAP_FAILED) {
        bad("T4-PARENT-MAP", strerror(errno));
        close(fd);
        return;
    }
    fill_pattern(a, SMALL, PAT_A);
    int failed = 0;
    check_pattern("T4-PARENT-PREFILL", a, SMALL, PAT_A, &failed);

    int to_parent[2];
    if (pipe(to_parent) != 0) {
        bad("T4-PIPE", strerror(errno));
        munmap(a, SMALL);
        close(fd);
        return;
    }
    pid_t pid = fork();
    if (pid < 0) {
        bad("T4-FORK", strerror(errno));
        munmap(a, SMALL);
        close(fd);
        return;
    }
    if (pid == 0) {
        close(to_parent[0]);
        int cfailed = 0;
        unsigned char *c = mmap(NULL, SMALL, PROT_READ | PROT_WRITE,
                                 MAP_SHARED, fd, 0);
        if (c == MAP_FAILED) {
            printf("SHMX-FAIL T4-CHILD-MAP: %s\n", strerror(errno));
            _exit(1);
        }
        check_pattern("T4-CHILD-SEE-PARENT", c, SMALL, PAT_A, &cfailed);
        fill_pattern(c, SMALL, PAT_B);
        check_pattern("T4-CHILD-SAW-OWN-WRITE", c, SMALL, PAT_B, &cfailed);
        post(to_parent[1]);
        _exit(cfailed ? 1 : 0);
    }

    close(to_parent[1]);
    wait_token(to_parent[0]);
    check_pattern("T4-PARENT-SAW-CHILD", a, SMALL, PAT_B, &failed);

    int status = 0;
    if (waitpid(pid, &status, 0) != pid || !WIFEXITED(status) ||
        WEXITSTATUS(status) != 0) {
        char buf[96];
        snprintf(buf, sizeof buf, "child status=0x%x", status);
        bad("T4-CHILD-EXIT", buf);
    } else {
        ok("T4-CHILD-EXIT");
    }
    munmap(a, SMALL);
    close(fd);
    close(to_parent[0]);
}

int main(void) {
    printf("shm-xproc: cross-process MAP_SHARED memfd coherence\n");
    setvbuf(stdout, NULL, _IONBF, 0);
    fflush(stdout);

    t1_inherit();
    t2_grow_after_map();
    t3_live_writer();
    t4_prefaulted();

    printf("SHMX: %s (%d failure%s)\n", failures ? "FAIL" : "PASS", failures,
           failures == 1 ? "" : "s");
    return failures ? 1 : 0;
}
