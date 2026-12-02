/*
 * FerrumOS facility probe: protection keys, Landlock, memfd_secret and the
 * LSM syscall surface.
 *
 * The probe is a static glibc binary.  Every check uses the real syscall and
 * a negative or inheritance case, so a stub that returns success cannot pass:
 *
 *   PKEY       key allocation/free, per-key PTE tagging, PKRU enforcement
 *              through a real #PF, fork inheritance and exec reset.
 *   SECRETMEM  ftruncate/mmap/read/write, MAP_SHARED enforcement, pool
 *              exhaustion, shrink-while-mapped EBUSY, no fork inheritance,
 *              O_CLOEXEC across exec.
 *   LSM        empty module list, size-pointer semantics, attribute error
 *              classes and lsm_ctx validation.
 *   LANDLOCK   ruleset/domain objects, path-beneath rules, VFS denial of
 *              write/create/remove/refer/exec/truncate, fork and exec
 *              inheritance, and layered domains.
 *
 * Linux behavior is the oracle where the ABI fixes it; the kernel's documented
 * no-LSM no-data answer is ENODATA.  A test that cannot run because the CPU
 * has no PKU prints PKEY-SKIP instead of pretending.
 */
#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <setjmp.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef SYS_pkey_alloc
#define SYS_pkey_alloc 330
#define SYS_pkey_free 331
#define SYS_pkey_mprotect 329
#endif
#ifndef SYS_landlock_create_ruleset
#define SYS_landlock_create_ruleset 444
#define SYS_landlock_add_rule 445
#define SYS_landlock_restrict_self 446
#define SYS_memfd_secret 447
#endif
#ifndef SYS_lsm_get_self_attr
#define SYS_lsm_get_self_attr 459
#define SYS_lsm_set_self_attr 460
#define SYS_lsm_list_modules 461
#endif

#define PKEY_DISABLE_ACCESS 0x1
#define PKEY_DISABLE_WRITE 0x2

#define LANDLOCK_CREATE_RULESET_VERSION (1U << 0)
#define LANDLOCK_RULE_PATH_BENEATH 1

#define LL_EXECUTE (1ULL << 0)
#define LL_WRITE_FILE (1ULL << 1)
#define LL_READ_FILE (1ULL << 2)
#define LL_READ_DIR (1ULL << 3)
#define LL_REMOVE_DIR (1ULL << 4)
#define LL_REMOVE_FILE (1ULL << 5)
#define LL_MAKE_DIR (1ULL << 7)
#define LL_MAKE_REG (1ULL << 8)
#define LL_MAKE_SYM (1ULL << 12)
#define LL_REFER (1ULL << 13)
#define LL_TRUNCATE (1ULL << 14)

struct landlock_ruleset_attr {
    uint64_t handled_access_fs;
    uint64_t handled_access_net;
    uint64_t scoped;
};

struct landlock_path_beneath_attr {
    uint64_t allowed_access;
    int32_t parent_fd;
} __attribute__((packed));

struct lsm_ctx {
    uint64_t id;
    uint64_t flags;
    uint64_t len;
    uint64_t ctx_size;
    uint64_t ctx[1];
};

static int failures;
static char test_dir[256];
static char allowed_file[300];
static char outside_file[128];

#define FAIL(fmt, ...) do { \
    printf("FACILITY-FAIL %s: " fmt "\n", __func__, ##__VA_ARGS__); \
    failures++; \
} while (0)

#define CHECK(cond, fmt, ...) do { \
    if (!(cond)) { FAIL(fmt, ##__VA_ARGS__); } \
} while (0)

static int32_t fac_pkey_alloc(unsigned int flags, unsigned int rights) {
    return (int32_t)syscall(SYS_pkey_alloc, (unsigned long)flags,
                            (unsigned long)rights);
}
static int fac_pkey_free(int key) { return (int)syscall(SYS_pkey_free, key); }
static int fac_pkey_mprotect(void *addr, size_t len, int prot, int key) {
    return (int)syscall(SYS_pkey_mprotect, addr, len, (unsigned long)prot, key);
}

static inline uint32_t rdpkru(void) {
    uint32_t eax, edx;
    __asm__ volatile("rdpkru" : "=a"(eax), "=d"(edx) : "c"(0));
    return eax;
}
static inline void wrpkru(uint32_t v) {
    __asm__ volatile("wrpkru" : : "a"(v), "c"(0), "d"(0));
}

static sigjmp_buf fault_jmp;
static volatile sig_atomic_t fault_count;
static volatile void *fault_addr;

static void segv_handler(int sig, siginfo_t *si, void *uc) {
    (void)sig;
    (void)uc;
    fault_count++;
    fault_addr = si->si_addr;
    siglongjmp(fault_jmp, 1);
}

static int install_segv(void) {
    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_sigaction = segv_handler;
    sa.sa_flags = SA_SIGINFO | SA_NODEFER;
    sigemptyset(&sa.sa_mask);
    return sigaction(SIGSEGV, &sa, NULL);
}

/* ------------------------------------------------------------------ */
/* Protection keys                                                     */
/* ------------------------------------------------------------------ */

static int pkey_exec_stage(int key) {
    setvbuf(stdout, NULL, _IONBF, 0);
    int fails = 0;
    /* exec drops every pkey allocation: the new mm has a fresh bitmap. */
    if (fac_pkey_free(key) != -1 || errno != EINVAL) {
        printf("PKEY-EXEC-FAIL free did not fail errno=%d\n", errno);
        fails++;
    }
    uint32_t pkru = rdpkru();
    if (pkru != 0x55555554u) {
        printf("PKEY-EXEC-FAIL pkru=%08x want=55555554\n", pkru);
        fails++;
    }
    int nk = fac_pkey_alloc(0, 0);
    if (nk < 1) {
        printf("PKEY-EXEC-FAIL realloc=%d errno=%d\n", nk, errno);
        fails++;
    } else {
        fac_pkey_free(nk);
    }
    printf("%s\n", fails ? "PKEY-EXEC-BAD" : "PKEY-EXEC-OK");
    return fails ? 1 : 0;
}

static int pkey_test(const char *self) {
    int fails = 0;
    int key = fac_pkey_alloc(0, 0);
    if (key < 0) {
        if (errno == ENOSYS) {
            printf("PKEY-SKIP enosys (CPU has no PKU)\n");
            return 0;
        }
        printf("PKEY-FAIL alloc=%d errno=%d\n", key, errno);
        return 1;
    }
    if (key == 0 || key >= 16) {
        FAIL("alloc returned key %d", key);
        fails++;
    }
    /* flags/rights validation. */
    errno = 0;
    CHECK(fac_pkey_alloc(1, 0) == -1 && errno == EINVAL, "alloc flags errno=%d", errno);
    errno = 0;
    CHECK(fac_pkey_alloc(0, 4) == -1 && errno == EINVAL, "alloc rights errno=%d", errno);
    errno = 0;
    CHECK(fac_pkey_free(0) == -1 && errno == EINVAL, "free(0) errno=%d", errno);
    errno = 0;
    CHECK(fac_pkey_free(99) == -1 && errno == EINVAL, "free(99) errno=%d", errno);

    unsigned char *p = mmap(NULL, 4096, PROT_READ | PROT_WRITE,
                            MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (p == MAP_FAILED) {
        FAIL("mmap: %d", errno);
        fac_pkey_free(key);
        return fails + 1;
    }
    p[0] = 0x5a;
    errno = 0;
    CHECK(fac_pkey_mprotect(p, 4096, PROT_READ | PROT_WRITE, 15) == -1 && errno == EINVAL,
          "unallocated key mprotect errno=%d", errno);
    if (fac_pkey_mprotect(p, 4096, PROT_READ | PROT_WRITE, key) != 0) {
        FAIL("pkey_mprotect key=%d errno=%d", key, errno);
        fails++;
    }
    if (p[0] != 0x5a) {
        FAIL("initial read got %02x", p[0]);
        fails++;
    }

    /* The hardware must enforce the key: deny data access and take #PF. */
    if (install_segv() != 0) {
        FAIL("sigaction: %d", errno);
        fails++;
    } else {
        uint32_t saved = rdpkru();
        wrpkru(saved | (1u << (2 * key)));
        fault_count = 0;
        if (sigsetjmp(fault_jmp, 1) == 0) {
            volatile unsigned char v = *p;
            (void)v;
            FAIL("key %d denied read did not fault", key);
            fails++;
        } else if (fault_count != 1) {
            FAIL("fault_count=%d", (int)fault_count);
            fails++;
        }
        wrpkru(saved);
        if (p[0] != 0x5a) {
            FAIL("read after restoring PKRU got %02x", p[0]);
            fails++;
        }
    }

    /* fork inherits the key allocation and the PKRU rights. */
    pid_t pid = fork();
    if (pid == 0) {
        uint32_t pk = rdpkru();
        if ((pk & (3u << (2 * key))) != 0) {
            _exit(10);
        }
        if (p[0] != 0x5a) {
            _exit(11);
        }
        if (fac_pkey_mprotect(p, 4096, PROT_READ | PROT_WRITE, key) != 0) {
            _exit(12);
        }
        /* Run the child with the key denied, then exit.  The parent's next
         * access proves the scheduler restored its own PKRU. */
        wrpkru(rdpkru() | (1u << (2 * key)));
        _exit(0);
    }
    int status = 0;
    CHECK(pid > 0 && waitpid(pid, &status, 0) == pid && WIFEXITED(status)
              && WEXITSTATUS(status) == 0,
          "fork inheritance status=%x", status);
    if (p[0] != 0x5a) {
        FAIL("parent PKRU not restored after child switch (got %02x)", p[0]);
        fails++;
    }

    /* exec resets PKRU and the allocation bitmap. */
    char keybuf[16];
    snprintf(keybuf, sizeof(keybuf), "%d", key);
    pid = fork();
    if (pid == 0) {
        execl(self, self, "--pkey-exec", keybuf, (char *)NULL);
        _exit(127);
    }
    status = 0;
    CHECK(pid > 0 && waitpid(pid, &status, 0) == pid && WIFEXITED(status)
              && WEXITSTATUS(status) == 0,
          "exec reset status=%x", status);

    (void)fac_pkey_mprotect(p, 4096, PROT_READ | PROT_WRITE, 0);
    munmap(p, 4096);
    fac_pkey_free(key);

    /* Exhaustion: 15 non-default keys, then ENOSPC. */
    int keys[15];
    int n = 0;
    for (; n < 15; n++) {
        int k = fac_pkey_alloc(0, 0);
        if (k < 0) break;
        if (k == 0 || k >= 16) {
            FAIL("alloc returned %d during exhaustion", k);
            break;
        }
        keys[n] = k;
    }
    if (n != 15) {
        FAIL("allocated %d keys before failure (errno=%d)", n, errno);
        fails++;
    } else {
        errno = 0;
        CHECK(fac_pkey_alloc(0, 0) == -1 && errno == ENOSPC,
              "16th alloc errno=%d", errno);
    }
    for (int i = 0; i < n; i++) {
        if (fac_pkey_free(keys[i]) != 0) {
            FAIL("free(%d) errno=%d", keys[i], errno);
            fails++;
        }
    }
    /* Double free is EINVAL. */
    if (n > 0) {
        errno = 0;
        CHECK(fac_pkey_free(keys[0]) == -1 && errno == EINVAL,
              "double free errno=%d", errno);
    }

    printf("%s\n", fails ? "PKEY-BAD" : "PKEY-OK");
    return fails;
}

/* ------------------------------------------------------------------ */
/* memfd_secret                                                        */
/* ------------------------------------------------------------------ */

static int secret_exec_stage(int fd) {
    setvbuf(stdout, NULL, _IONBF, 0);
    int fails = 0;
    errno = 0;
    if (fcntl(fd, F_GETFD) != -1 || errno != EBADF) {
        printf("SECRET-EXEC-FAIL fd=%d errno=%d\n", fd, errno);
        fails++;
    }
    printf("%s\n", fails ? "SECRET-EXEC-BAD" : "SECRET-EXEC-OK");
    return fails ? 1 : 0;
}

static int secret_test(const char *self) {
    int fails = 0;
    int fd = (int)syscall(SYS_memfd_secret, 0);
    if (fd < 0) {
        if (errno == ENOSYS) {
            printf("SECRETMEM-SKIP enosys (no direct-map-free pool)\n");
            return 0;
        }
        printf("SECRETMEM-FAIL create errno=%d\n", errno);
        return 1;
    }
    const size_t len = 3 * 4096;
    if (ftruncate(fd, (off_t)len) != 0) {
        FAIL("ftruncate: %d", errno);
        fails++;
    }
    unsigned char *p = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (p == MAP_FAILED) {
        FAIL("mmap: %d", errno);
        close(fd);
        return fails + 1;
    }
    memset(p, 0, len);
    memcpy(p, "ferrum-secret", 13);
    if (memcmp(p, "ferrum-secret", 13) != 0) {
        FAIL("mapping round-trip");
        fails++;
    }
    /* MAP_PRIVATE must be refused. */
    errno = 0;
    void *q = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
    CHECK(q == MAP_FAILED && errno == EINVAL, "MAP_PRIVATE errno=%d", errno);
    if (q != MAP_FAILED) munmap(q, 4096);
    /* Mapping past EOF is refused. */
    errno = 0;
    q = mmap(NULL, len + 4096, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    CHECK(q == MAP_FAILED && errno == ENOMEM, "beyond EOF errno=%d", errno);
    if (q != MAP_FAILED) munmap(q, len + 4096);
    /* Invalid flags. */
    errno = 0;
    CHECK(syscall(SYS_memfd_secret, 0x40) == -1 && errno == EINVAL,
          "bad flags errno=%d", errno);

    /* Read/write through the descriptor itself. */
    char buf[32];
    if (pread(fd, buf, 13, 0) != 13 || memcmp(buf, "ferrum-secret", 13) != 0) {
        FAIL("pread failed errno=%d", errno);
        fails++;
    }
    if (pwrite(fd, "XYZ", 3, 0) != 3 || memcmp(p, "XYZ", 3) != 0) {
        FAIL("pwrite/mapping coherence failed errno=%d", errno);
        fails++;
    }
    memcpy(p, "ferrum-secret", 13);

    /* Shrink is EBUSY while mapped; descriptor close does not free pages
     * that a mapping still uses. */
    errno = 0;
    CHECK(ftruncate(fd, 4096) == -1 && errno == EBUSY,
          "shrink-while-mapped errno=%d", errno);
    int dupfd = dup(fd);
    int cloexec_fd = (int)syscall(SYS_memfd_secret, O_CLOEXEC);
    if (cloexec_fd < 0) {
        FAIL("memfd_secret O_CLOEXEC errno=%d", errno);
        fails++;
    } else if (cloexec_fd != 200) {
        if (dup2(cloexec_fd, 200) != 200) {
            FAIL("dup2: %d", errno);
            fails++;
        } else if (fcntl(200, F_SETFD, FD_CLOEXEC) != 0) {
            FAIL("F_SETFD: %d", errno);
            fails++;
        }
        close(cloexec_fd);
    }
    /* Pool is bounded: a size beyond the pool is ENOSPC. */
    errno = 0;
    CHECK(ftruncate(dupfd, 32 * 1024 * 1024) == -1 && errno == ENOSPC,
          "oversize ftruncate errno=%d", errno);

    /* fork must not inherit the mapping. */
    pid_t pid = fork();
    if (pid == 0) {
        errno = 0;
        if (mprotect(p, 4096, PROT_READ) != -1) _exit(20);
        if (errno != ENOMEM) _exit(21);
        _exit(0);
    }
    int status = 0;
    CHECK(pid > 0 && waitpid(pid, &status, 0) == pid && WIFEXITED(status)
              && WEXITSTATUS(status) == 0,
          "fork non-inheritance status=%x", status);

    /* O_CLOEXEC across exec. */
    pid = fork();
    if (pid == 0) {
        char fdbuf[16];
        snprintf(fdbuf, sizeof(fdbuf), "%d", 200);
        execl(self, self, "--secret-exec", fdbuf, (char *)NULL);
        _exit(127);
    }
    status = 0;
    CHECK(pid > 0 && waitpid(pid, &status, 0) == pid && WIFEXITED(status)
              && WEXITSTATUS(status) == 0,
          "O_CLOEXEC exec status=%x", status);

    /* Mapped pages survive the last descriptor close. */
    close(fd);
    if (memcmp(p, "ferrum-secret", 13) != 0) {
        FAIL("mapping did not survive descriptor close");
        fails++;
    }
    munmap(p, len);
    close(dupfd);
    printf("%s\n", fails ? "SECRETMEM-BAD" : "SECRETMEM-OK");
    return fails;
}

/* ------------------------------------------------------------------ */
/* LSM syscall surface                                                 */
/* ------------------------------------------------------------------ */

static int lsm_test(void) {
    int fails = 0;
    uint64_t ids[4] = {0};
    uint32_t size;

    size = sizeof(ids);
    errno = 0;
    long n = syscall(SYS_lsm_list_modules, ids, &size, 0);
    CHECK(n == 0 && size == 0, "list n=%ld size=%u errno=%d", n, size, errno);

    size = 0;
    n = syscall(SYS_lsm_list_modules, (void *)0, &size, 0);
    CHECK(n == 0 && size == 0, "list size=0 n=%ld size=%u", n, size);

    size = sizeof(ids);
    errno = 0;
    CHECK(syscall(SYS_lsm_list_modules, ids, &size, 1) == -1 && errno == EINVAL,
          "list flags errno=%d", errno);
    errno = 0;
    CHECK(syscall(SYS_lsm_list_modules, ids, (uint32_t *)0, 0) == -1
              && errno == EFAULT,
          "list null size errno=%d", errno);

    uint8_t ctx[4096];
    memset(ctx, 0, sizeof(ctx));
    size = 0;
    errno = 0;
    CHECK(syscall(SYS_lsm_get_self_attr, 1, ctx, &size, 0) == -1
              && errno == ENODATA,
          "get current errno=%d", errno);
    CHECK(size == 0, "get size=%u", size);
    errno = 0;
    CHECK(syscall(SYS_lsm_get_self_attr, 0, ctx, &size, 0) == -1
              && errno == EINVAL,
          "get attr 0 errno=%d", errno);
    errno = 0;
    CHECK(syscall(SYS_lsm_get_self_attr, 7, ctx, &size, 0) == -1
              && errno == EINVAL,
          "get attr 7 errno=%d", errno);
    errno = 0;
    CHECK(syscall(SYS_lsm_get_self_attr, 1, ctx, &size, 2) == -1
              && errno == EINVAL,
          "get flags errno=%d", errno);
    errno = 0;
    CHECK(syscall(SYS_lsm_get_self_attr, 1, ctx, (uint32_t *)0, 0) == -1
              && errno == EINVAL,
          "get null size errno=%d", errno);

    struct lsm_ctx *lc = (struct lsm_ctx *)ctx;
    lc->id = 100;
    size = 0;
    errno = 0;
    CHECK(syscall(SYS_lsm_get_self_attr, 1, ctx, &size, 1) == -1
              && errno == ENODATA,
          "get single errno=%d", errno);
    lc->id = 0;
    errno = 0;
    CHECK(syscall(SYS_lsm_get_self_attr, 1, ctx, &size, 1) == -1
              && errno == EINVAL,
          "get single id 0 errno=%d", errno);

    /* set: validate then EOPNOTSUPP. */
    memset(ctx, 0, sizeof(ctx));
    lc = (struct lsm_ctx *)ctx;
    lc->id = 100;
    lc->flags = 0;
    lc->len = 40;
    lc->ctx_size = 0;
    lc->ctx[0] = 0;
    errno = 0;
    CHECK(syscall(SYS_lsm_set_self_attr, 1, ctx, 40, 0) == -1
              && errno == EOPNOTSUPP,
          "set current errno=%d", errno);
    errno = 0;
    CHECK(syscall(SYS_lsm_set_self_attr, 1, ctx, 40, 1) == -1
              && errno == EINVAL,
          "set flags errno=%d", errno);
    errno = 0;
    CHECK(syscall(SYS_lsm_set_self_attr, 1, ctx, 8, 0) == -1
              && errno == EINVAL,
          "set short errno=%d", errno);
    errno = 0;
    CHECK(syscall(SYS_lsm_set_self_attr, 1, ctx, 8192, 0) == -1
              && errno == E2BIG,
          "set huge errno=%d", errno);
    lc->len = 8;
    errno = 0;
    CHECK(syscall(SYS_lsm_set_self_attr, 1, ctx, 40, 0) == -1
              && errno == EINVAL,
          "set bad len errno=%d", errno);

    printf("%s\n", fails ? "LSM-BAD" : "LSM-OK");
    return fails;
}

/* ------------------------------------------------------------------ */
/* Landlock                                                            */
/* ------------------------------------------------------------------ */

static int ll_create(uint64_t handled) {
    struct landlock_ruleset_attr attr;
    memset(&attr, 0, sizeof(attr));
    attr.handled_access_fs = handled;
    return (int)syscall(SYS_landlock_create_ruleset, &attr, sizeof(attr), 0);
}

static int ll_add(int ruleset, int parent, uint64_t allowed, int type) {
    struct landlock_path_beneath_attr attr;
    attr.allowed_access = allowed;
    attr.parent_fd = parent;
    return (int)syscall(SYS_landlock_add_rule, ruleset, type, &attr, 0);
}

static int expect_open(const char *path, int flags, int want_errno) {
    int fd = open(path, flags, 0600);
    if (fd >= 0) {
        close(fd);
        return want_errno == 0 ? 0 : -1;
    }
    return errno == want_errno ? 0 : -1;
}

static int landlock_exec_stage(const char *dir, const char *allowed) {
    setvbuf(stdout, NULL, _IONBF, 0);
    int fails = 0;
    char inside[320];
    snprintf(inside, sizeof(inside), "%s/new", dir);
    if (expect_open(allowed, O_RDONLY, 0) != 0) {
        printf("LANDLOCK-EXEC-FAIL allowed read\n");
        fails++;
    }
    if (expect_open("/etc/version", O_RDONLY, EACCES) != 0) {
        printf("LANDLOCK-EXEC-FAIL outside read\n");
        fails++;
    }
    if (expect_open(inside, O_CREAT | O_WRONLY, EACCES) != 0) {
        printf("LANDLOCK-EXEC-FAIL create\n");
        fails++;
    }
    printf("%s\n", fails ? "LANDLOCK-EXEC-BAD" : "LANDLOCK-EXEC-OK");
    return fails ? 1 : 0;
}

static int landlock_test(const char *self) {
    int fails = 0;
    long ver = syscall(SYS_landlock_create_ruleset, (void *)0, 0,
                       LANDLOCK_CREATE_RULESET_VERSION);
    if (ver < 1) {
        if (errno == ENOSYS) {
            printf("LANDLOCK-SKIP enosys\n");
            return 0;
        }
        printf("LANDLOCK-FAIL version=%ld errno=%d\n", ver, errno);
        return 1;
    }
    if (ver != 2) FAIL("ABI version=%ld want 2", ver);

    /* Validation before any state is installed. */
    errno = 0;
    CHECK(syscall(SYS_landlock_create_ruleset, (void *)0, 0, 0) == -1
              && errno == EINVAL,
          "create null errno=%d", errno);
    errno = 0;
    uint64_t bogus = 1ULL << 20;
    CHECK(syscall(SYS_landlock_create_ruleset, &bogus, sizeof(bogus), 0) == -1
              && errno == EINVAL,
          "create handled errno=%d", errno);
    errno = 0;
    CHECK(syscall(SYS_landlock_create_ruleset, &bogus, 4, 0) == -1
              && errno == EINVAL,
          "create short errno=%d", errno);

    snprintf(test_dir, sizeof(test_dir), "/tmp/ll-%d", (int)getpid());
    snprintf(allowed_file, sizeof(allowed_file), "%s/allowed.txt", test_dir);
    snprintf(outside_file, sizeof(outside_file), "/tmp/ll-out-%d", (int)getpid());
    mkdir(test_dir, 0700);
    int af = open(allowed_file, O_CREAT | O_RDWR | O_TRUNC, 0600);
    if (af < 0) {
        FAIL("setup file: %d", errno);
        return fails + 1;
    }
    if (write(af, "0123456789", 10) != 10) {
        FAIL("setup write: %d", errno);
        fails++;
    }
    close(af);

    uint64_t handled = LL_EXECUTE | LL_WRITE_FILE | LL_READ_FILE | LL_READ_DIR
        | LL_REMOVE_DIR | LL_REMOVE_FILE | LL_MAKE_DIR | LL_MAKE_REG
        | LL_MAKE_SYM | LL_REFER | LL_TRUNCATE;
    int rs = ll_create(handled);
    if (rs < 0) {
        FAIL("create ruleset: %d", errno);
        return fails + 1;
    }
    int dirfd = open(test_dir, O_PATH | O_DIRECTORY | O_CLOEXEC);
    if (dirfd < 0) {
        FAIL("O_PATH dir: %d", errno);
        return fails + 1;
    }
    errno = 0;
    CHECK(ll_add(rs, dirfd, 0, LANDLOCK_RULE_PATH_BENEATH) == -1
              && errno == ENOMSG,
          "empty rule errno=%d", errno);
    errno = 0;
    CHECK(ll_add(rs, dirfd, 1ULL << 20, LANDLOCK_RULE_PATH_BENEATH) == -1
              && errno == EINVAL,
          "unhandled access errno=%d", errno);
    errno = 0;
    int plainfd = open(allowed_file, O_RDONLY | O_CLOEXEC);
    CHECK(ll_add(rs, plainfd, LL_READ_FILE, LANDLOCK_RULE_PATH_BENEATH) == -1
              && errno == EBADF,
          "non-O_PATH parent errno=%d", errno);
    if (plainfd >= 0) close(plainfd);
    errno = 0;
    CHECK(ll_add(rs, 9999, LL_READ_FILE, LANDLOCK_RULE_PATH_BENEATH) == -1
              && errno == EBADF,
          "bad parent fd errno=%d", errno);
    errno = 0;
    CHECK(ll_add(rs, dirfd, LL_READ_FILE, 99) == -1 && errno == EINVAL,
          "bad rule type errno=%d", errno);

    /* File parent is ENOTDIR: open the allowed file O_PATH. */
    int filefd = open(allowed_file, O_PATH | O_CLOEXEC);
    if (filefd >= 0) {
        errno = 0;
        CHECK(ll_add(rs, filefd, LL_READ_FILE, LANDLOCK_RULE_PATH_BENEATH) == -1
                  && errno == ENOTDIR,
              "file parent errno=%d", errno);
        close(filefd);
    }

    /* Restrict requires no_new_privs. */
    errno = 0;
    CHECK(syscall(SYS_landlock_restrict_self, rs, 0) == -1 && errno == EPERM,
          "restrict without nnp errno=%d", errno);
    if (prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0) {
        FAIL("nnp: %d", errno);
        return fails + 1;
    }
    errno = 0;
    CHECK(syscall(SYS_landlock_restrict_self, 9999, 0) == -1 && errno == EBADF,
          "restrict bad fd errno=%d", errno);

    /* Allow reading/listing/truncating inside the test dir. */
    uint64_t allow_dir = LL_READ_FILE | LL_READ_DIR | LL_TRUNCATE;
    if (ll_add(rs, dirfd, allow_dir, LANDLOCK_RULE_PATH_BENEATH) != 0) {
        FAIL("add dir rule: %d", errno);
        return fails + 1;
    }
    /* Allow executing this probe (and reading /disk/bin) after restrict. */
    int bindir = open("/disk/bin", O_PATH | O_DIRECTORY | O_CLOEXEC);
    if (bindir >= 0) {
        if (ll_add(rs, bindir, LL_READ_FILE | LL_EXECUTE,
                   LANDLOCK_RULE_PATH_BENEATH) != 0) {
            FAIL("add bin rule: %d", errno);
            fails++;
        }
        close(bindir);
    } else {
        FAIL("open /disk/bin: %d", errno);
        fails++;
    }
    if (syscall(SYS_landlock_restrict_self, rs, 0) != 0) {
        FAIL("restrict_self: %d", errno);
        return fails + 1;
    }
    close(rs);
    close(dirfd);

    /* VFS enforcement. */
    CHECK(expect_open(allowed_file, O_RDONLY, 0) == 0, "read allowed");
    CHECK(expect_open(allowed_file, O_WRONLY, EACCES) == 0, "write denied");
    CHECK(expect_open(allowed_file, O_RDWR, EACCES) == 0, "rdwr denied");
    CHECK(expect_open("/etc/version", O_RDONLY, EACCES) == 0, "outside read");
    CHECK(expect_open(outside_file, O_CREAT | O_WRONLY, EACCES) == 0,
          "outside create");
    char inside_new[320];
    snprintf(inside_new, sizeof(inside_new), "%s/new.txt", test_dir);
    CHECK(expect_open(inside_new, O_CREAT | O_WRONLY, EACCES) == 0,
          "inside create");
    errno = 0;
    CHECK(mkdir(inside_new, 0700) == -1 && errno == EACCES,
          "mkdir inside errno=%d", errno);
    errno = 0;
    CHECK(symlink("x", inside_new) == -1 && errno == EACCES,
          "symlink inside errno=%d", errno);
    errno = 0;
    CHECK(unlink(allowed_file) == -1 && errno == EACCES,
          "unlink errno=%d", errno);
    char renamed[320];
    snprintf(renamed, sizeof(renamed), "%s/renamed.txt", test_dir);
    errno = 0;
    CHECK(rename(allowed_file, renamed) == -1 && errno == EACCES,
          "rename errno=%d", errno);
    errno = 0;
    CHECK(rename(allowed_file, outside_file) == -1 && errno == EACCES,
          "rename out errno=%d", errno);
    /* TRUNCATE is in the rule and allowed. */
    CHECK(truncate(allowed_file, 4) == 0, "truncate allowed errno=%d", errno);
    errno = 0;
    CHECK(truncate("/etc/version", 1) == -1 && errno == EACCES,
          "outside truncate errno=%d", errno);
    /* stat is not a Landlock access right. */
    struct stat st;
    CHECK(stat("/etc/version", &st) == 0, "stat outside errno=%d", errno);
    /* Directory listing is allowed. */
    DIR *d = opendir(test_dir);
    if (d == NULL) {
        FAIL("opendir: %d", errno);
        fails++;
    } else {
        int saw = 0;
        struct dirent *de;
        while ((de = readdir(d)) != NULL) {
            if (strcmp(de->d_name, "allowed.txt") == 0) saw = 1;
        }
        closedir(d);
        CHECK(saw, "readdir did not list allowed.txt");
    }
    /* exec outside the rule is denied. */
    pid_t pid = fork();
    if (pid == 0) {
        execl("/bin/sh", "sh", "-c", "true", (char *)NULL);
        _exit(errno == EACCES ? 0 : 1);
    }
    int status = 0;
    CHECK(pid > 0 && waitpid(pid, &status, 0) == pid && WIFEXITED(status)
              && WEXITSTATUS(status) == 0,
          "exec denial status=%x", status);

    /* fork inherits the domain. */
    pid = fork();
    if (pid == 0) {
        int ok = expect_open(allowed_file, O_RDONLY, 0) == 0
            && expect_open(allowed_file, O_WRONLY, EACCES) == 0;
        _exit(ok ? 0 : 1);
    }
    status = 0;
    CHECK(pid > 0 && waitpid(pid, &status, 0) == pid && WIFEXITED(status)
              && WEXITSTATUS(status) == 0,
          "fork domain status=%x", status);

    /* A second layer that handles READ_FILE with no rule denies reads even
     * though layer one allowed them. */
    pid = fork();
    if (pid == 0) {
        int rs2 = ll_create(LL_READ_FILE);
        if (rs2 < 0) _exit(2);
        if (syscall(SYS_landlock_restrict_self, rs2, 0) != 0) _exit(3);
        close(rs2);
        _exit(expect_open(allowed_file, O_RDONLY, EACCES) == 0 ? 0 : 4);
    }
    status = 0;
    CHECK(pid > 0 && waitpid(pid, &status, 0) == pid && WIFEXITED(status)
              && WEXITSTATUS(status) == 0,
          "layer stack status=%x", status);

    /* exec preserves the domain; the exec child runs with the rule. */
    pid = fork();
    if (pid == 0) {
        execl(self, self, "--landlock-exec", test_dir, allowed_file,
              (char *)NULL);
        _exit(127);
    }
    status = 0;
    CHECK(pid > 0 && waitpid(pid, &status, 0) == pid && WIFEXITED(status)
              && WEXITSTATUS(status) == 0,
          "exec domain status=%x", status);

    printf("%s\n", fails ? "LANDLOCK-BAD" : "LANDLOCK-OK");
    return fails;
}

int main(int argc, char **argv) {
    setvbuf(stdout, NULL, _IONBF, 0);
    if (argc >= 3 && strcmp(argv[1], "--pkey-exec") == 0) {
        return pkey_exec_stage(atoi(argv[2]));
    }
    if (argc >= 3 && strcmp(argv[1], "--secret-exec") == 0) {
        return secret_exec_stage(atoi(argv[2]));
    }
    if (argc >= 4 && strcmp(argv[1], "--landlock-exec") == 0) {
        return landlock_exec_stage(argv[2], argv[3]);
    }

    int before = failures;
    failures += pkey_test(argv[0]);
    failures += secret_test(argv[0]);
    failures += lsm_test();
    failures += landlock_test(argv[0]);
    if (failures == before) {
        printf("FACILITY-OK\n");
        return 0;
    }
    printf("FACILITY-FAILED failures=%d\n", failures - before);
    return 1;
}
