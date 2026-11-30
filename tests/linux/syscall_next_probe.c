/*
 * FerrumOS syscall-next probe.
 *
 * Covers the calls added by the syscall-next milestone with real semantics:
 * openat2 resolve restrictions, mseal, membarrier registration, the bounded
 * fsopen/fsconfig/fsmount/move_mount subset, file_getattr/file_setattr,
 * listns, rseq_slice_yield, fchroot and open_tree_attr.
 *
 * Static glibc, raw syscall(2): the host headers may predate the 6.x/7.x
 * numbers and structures, so every ABI object is declared here.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

/* Syscall numbers (Linux x86_64). */
#ifndef SYS_membarrier
#define SYS_membarrier 324
#endif
#ifndef SYS_open_tree
#define SYS_open_tree 428
#endif
#ifndef SYS_move_mount
#define SYS_move_mount 429
#endif
#ifndef SYS_fsopen
#define SYS_fsopen 430
#endif
#ifndef SYS_fsconfig
#define SYS_fsconfig 431
#endif
#ifndef SYS_fsmount
#define SYS_fsmount 432
#endif
#ifndef SYS_openat2
#define SYS_openat2 437
#endif
#ifndef SYS_mount_setattr
#define SYS_mount_setattr 442
#endif
#ifndef SYS_mseal
#define SYS_mseal 462
#endif
#ifndef SYS_open_tree_attr
#define SYS_open_tree_attr 467
#endif
#ifndef SYS_file_getattr
#define SYS_file_getattr 468
#endif
#ifndef SYS_file_setattr
#define SYS_file_setattr 469
#endif
#ifndef SYS_listns
#define SYS_listns 470
#endif
#ifndef SYS_rseq_slice_yield
#define SYS_rseq_slice_yield 471
#endif
#ifndef SYS_fchroot
#define SYS_fchroot 472
#endif
#ifndef SYS_unshare
#define SYS_unshare 272
#endif
#ifndef SYS_umount2
#define SYS_umount2 166
#endif

/* openat2 / mount API constants. */
#define RESOLVE_NO_XDEV 0x01
#define RESOLVE_NO_MAGICLINKS 0x02
#define RESOLVE_NO_SYMLINKS 0x04
#define RESOLVE_BENEATH 0x08
#define RESOLVE_IN_ROOT 0x10
#define RESOLVE_CACHED 0x20

#ifndef AT_FDCWD
#define AT_FDCWD -100
#endif
#ifndef AT_EMPTY_PATH
#define AT_EMPTY_PATH 0x1000
#endif
#ifndef AT_SYMLINK_NOFOLLOW
#define AT_SYMLINK_NOFOLLOW 0x100
#endif
#ifndef O_PATH
#define O_PATH 010000000
#endif
#ifndef O_CLOEXEC
#define O_CLOEXEC 02000000
#endif
#ifndef O_DIRECTORY
#define O_DIRECTORY 00200000
#endif

#define OPEN_TREE_CLONE 1
#define OPEN_TREE_CLOEXEC 02000000
#define MOVE_MOUNT_F_EMPTY_PATH 0x4
#define FSOPEN_CLOEXEC 0x1
#define FSMOUNT_CLOEXEC 0x1

#define FSCONFIG_SET_FLAG 0
#define FSCONFIG_SET_STRING 1
#define FSCONFIG_SET_BINARY 2
#define FSCONFIG_CMD_CREATE 6
#define FSCONFIG_CMD_RECONFIGURE 7

#define MOUNT_ATTR_RDONLY 0x1
#define MOUNT_ATTR_NOSUID 0x2
#define MOUNT_ATTR_NODEV 0x4
#define MOUNT_ATTR_NOEXEC 0x8

#define CLONE_NEWUTS 0x04000000
#define MNT_NS (1ULL << 17)
#define UTS_NS (1ULL << 26)

#define MEMBARRIER_CMD_QUERY 0
#define MEMBARRIER_CMD_GLOBAL (1 << 0)
#define MEMBARRIER_CMD_GLOBAL_EXPEDITED (1 << 1)
#define MEMBARRIER_CMD_REGISTER_GLOBAL_EXPEDITED (1 << 2)
#define MEMBARRIER_CMD_PRIVATE_EXPEDITED (1 << 3)
#define MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED (1 << 4)
#define MEMBARRIER_CMD_PRIVATE_EXPEDITED_SYNC_CORE (1 << 5)
#define MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED_SYNC_CORE (1 << 6)
#define MEMBARRIER_CMD_PRIVATE_EXPEDITED_RSEQ (1 << 7)
#define MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED_RSEQ (1 << 8)
#define MEMBARRIER_CMD_GET_REGISTRATIONS (1 << 9)
#define MEMBARRIER_CMD_FLAG_CPU 1

struct open_how {
    uint64_t flags;
    uint64_t mode;
    uint64_t resolve;
};

struct mount_attr {
    uint64_t attr_set;
    uint64_t attr_clr;
    uint64_t propagation;
    uint64_t userns_fd;
};

struct file_attr {
    uint64_t fa_xflags;
    uint32_t fa_extsize;
    uint32_t fa_nextents;
    uint32_t fa_projid;
    uint32_t fa_cowextsize;
};

struct ns_id_req {
    uint32_t size;
    uint32_t spare;
    uint64_t ns_id;
    uint32_t ns_type;
    uint32_t spare2;
    uint64_t user_ns_id;
};

static int failures;
static char root[128];
static char base[160];
static char scratch_source[32];
static char boot_source[32];

#define CHECK(cond, what)                                                      \
    do {                                                                       \
        if (!(cond)) {                                                         \
            printf("SYSCALL-NEXT-FAIL %s (line %d errno=%d)\n", (what),        \
                   __LINE__, errno);                                           \
            failures++;                                                        \
        }                                                                      \
    } while (0)

#define EXPECT(expr, want, what)                                               \
    do {                                                                       \
        errno = 0;                                                             \
        long _r = (long)(expr);                                                \
        if (_r != (long)(want)) {                                              \
            printf("SYSCALL-NEXT-FAIL %s got=%ld errno=%d want=%ld\n", (what), \
                   _r, errno, (long)(want));                                   \
            failures++;                                                        \
        }                                                                      \
    } while (0)

#define EXPECT_ERR(expr, e, what)                                              \
    do {                                                                       \
        errno = 0;                                                             \
        long _r = (long)(expr);                                                \
        if (_r != -1 || errno != (e)) {                                        \
            printf("SYSCALL-NEXT-FAIL %s got=%ld errno=%d want_errno=%d\n",    \
                   (what), _r, errno, (e));                                    \
            failures++;                                                        \
        }                                                                      \
    } while (0)

#define EXPECT_ERRNO(expr, e, what)                                            \
    do {                                                                       \
        errno = 0;                                                             \
        long _r = (long)(expr);                                                \
        if (_r != -1 || errno != (e)) {                                        \
            printf("SYSCALL-NEXT-FAIL %s got=%ld errno=%d want_errno=%d\n",    \
                   (what), _r, errno, (e));                                    \
            failures++;                                                        \
        }                                                                      \
    } while (0)

static void make_file(const char *path, const char *text) {
    int fd = open(path, O_CREAT | O_TRUNC | O_WRONLY, 0600);
    if (fd < 0) {
        printf("SYSCALL-NEXT-FAIL create %s errno=%d\n", path, errno);
        failures++;
        return;
    }
    if (text)
        (void)write(fd, text, strlen(text));
    close(fd);
}

static void join(char *out, size_t n, const char *a, const char *b) {
    snprintf(out, n, "%s/%s", a, b);
}

/* ------------------------------------------------------------------ */
/* openat2                                                             */
/* ------------------------------------------------------------------ */

static long openat2_(int dfd, const char *path, struct open_how *how,
                     size_t size) {
    return syscall(SYS_openat2, dfd, path, how, size);
}

static void test_openat2(void) {
    char in[256], link_rel[256], link_abs[256], dirlink[256], up[256];
    char outside[256], newfile[256];
    join(in, sizeof(in), base, "in");
    join(link_rel, sizeof(link_rel), base, "link_rel");
    join(link_abs, sizeof(link_abs), base, "link_abs");
    join(dirlink, sizeof(dirlink), root, "dirlink");
    join(up, sizeof(up), base, "up");
    join(outside, sizeof(outside), root, "outside");
    join(newfile, sizeof(newfile), base, "created");

    make_file(in, "hello");
    make_file(outside, "outside");
    (void)unlink(link_rel);
    (void)unlink(link_abs);
    (void)unlink(dirlink);
    (void)unlink(up);
    (void)unlink(newfile);
    CHECK(symlink("in", link_rel) == 0, "symlink link_rel");
    CHECK(symlink(outside, link_abs) == 0, "symlink link_abs");
    CHECK(symlink("base", dirlink) == 0, "symlink dirlink");
    CHECK(symlink("../outside", up) == 0, "symlink up");

    struct open_how how;
    memset(&how, 0, sizeof(how));
    how.flags = O_RDONLY;
    long fd = openat2_(AT_FDCWD, in, &how, sizeof(how));
    CHECK(fd >= 0, "openat2 success");
    if (fd >= 0)
        close((int)fd);

    memset(&how, 0, sizeof(how));
    how.flags = O_RDONLY;
    EXPECT_ERR(openat2_(AT_FDCWD, in, &how, 16), EINVAL,
               "openat2 short size EINVAL");
    how.flags = O_RDONLY | (1ULL << 63);
    EXPECT_ERR(openat2_(AT_FDCWD, in, &how, sizeof(how)), EINVAL,
               "openat2 unknown open flag EINVAL");
    memset(&how, 0, sizeof(how));
    how.flags = O_RDONLY;
    how.resolve = 0x40;
    EXPECT_ERR(openat2_(AT_FDCWD, in, &how, sizeof(how)), EINVAL,
               "openat2 unknown resolve EINVAL");

    memset(&how, 0, sizeof(how));
    how.flags = O_RDONLY;
    how.resolve = RESOLVE_CACHED;
    fd = openat2_(AT_FDCWD, in, &how, sizeof(how));
    CHECK(fd >= 0, "openat2 RESOLVE_CACHED");
    if (fd >= 0)
        close((int)fd);

    memset(&how, 0, sizeof(how));
    how.flags = O_RDONLY;
    how.resolve = RESOLVE_NO_SYMLINKS;
    EXPECT_ERR(openat2_(AT_FDCWD, link_rel, &how, sizeof(how)), ELOOP,
               "NO_SYMLINKS final ELOOP");
    EXPECT_ERR(openat2_(AT_FDCWD, link_abs, &how, sizeof(how)), ELOOP,
               "NO_SYMLINKS absolute ELOOP");
    EXPECT_ERR(openat2_(AT_FDCWD, "/tmp/no-such-snext", &how, sizeof(how)),
               ENOENT, "NO_SYMLINKS missing ENOENT");
    char dpath[256];
    snprintf(dpath, sizeof(dpath), "%s/in", dirlink);
    EXPECT_ERR(openat2_(AT_FDCWD, dpath, &how, sizeof(how)), ELOOP,
               "NO_SYMLINKS intermediate ELOOP");

    memset(&how, 0, sizeof(how));
    how.flags = O_RDONLY;
    how.resolve = RESOLVE_BENEATH;
    EXPECT_ERR(openat2_(AT_FDCWD, in, &how, sizeof(how)), EXDEV,
               "BENEATH absolute EXDEV");
    int bfd = open(base, O_RDONLY | O_DIRECTORY);
    CHECK(bfd >= 0, "open base dir");
    if (bfd >= 0) {
        EXPECT_ERR(openat2_(bfd, up, &how, sizeof(how)), EXDEV,
                   "BENEATH .. escape EXDEV");
        EXPECT_ERR(openat2_(bfd, link_abs, &how, sizeof(how)), EXDEV,
                   "BENEATH absolute symlink EXDEV");
        fd = openat2_(bfd, "in", &how, sizeof(how));
        CHECK(fd >= 0, "BENEATH relative success");
        if (fd >= 0)
            close((int)fd);

        memset(&how, 0, sizeof(how));
        how.flags = O_RDONLY;
        how.resolve = RESOLVE_IN_ROOT;
        fd = openat2_(bfd, "/in", &how, sizeof(how));
        CHECK(fd >= 0, "IN_ROOT /in success");
        if (fd >= 0)
            close((int)fd);
        EXPECT_ERR(openat2_(bfd, "/../outside", &how, sizeof(how)), ENOENT,
                   "IN_ROOT .. clamped ENOENT");
        EXPECT_ERR(openat2_(bfd, "/link_abs", &how, sizeof(how)), ENOENT,
                   "IN_ROOT absolute symlink stays under root");
        EXPECT_ERR(openat2_(bfd, "../outside", &how, sizeof(how)), ENOENT,
                   "IN_ROOT relative .. clamped");

        memset(&how, 0, sizeof(how));
        how.flags = O_RDONLY | O_CREAT;
        how.mode = 0600;
        how.resolve = RESOLVE_BENEATH;
        fd = openat2_(bfd, "created", &how, sizeof(how));
        CHECK(fd >= 0, "BENEATH O_CREAT success");
        if (fd >= 0)
            close((int)fd);
        struct stat st;
        CHECK(stat(newfile, &st) == 0 && S_ISREG(st.st_mode),
              "BENEATH O_CREAT file exists");
        close(bfd);
    }

    memset(&how, 0, sizeof(how));
    how.flags = O_RDONLY | O_DIRECTORY;
    how.resolve = RESOLVE_NO_XDEV;
    EXPECT_ERR(openat2_(AT_FDCWD, "/disk/etc", &how, sizeof(how)), EXDEV,
               "NO_XDEV /disk cross EXDEV");
    how.resolve = 0;
    fd = openat2_(AT_FDCWD, "/disk/etc", &how, sizeof(how));
    CHECK(fd >= 0, "disk dir without NO_XDEV");
    if (fd >= 0)
        close((int)fd);
    int dfd = open("/disk", O_RDONLY | O_DIRECTORY);
    CHECK(dfd >= 0, "open /disk dir");
    if (dfd >= 0) {
        memset(&how, 0, sizeof(how));
        how.flags = O_RDONLY | O_DIRECTORY;
        how.resolve = RESOLVE_NO_XDEV;
        fd = openat2_(dfd, "etc", &how, sizeof(how));
        CHECK(fd >= 0, "NO_XDEV within /disk");
        if (fd >= 0)
            close((int)fd);
        close(dfd);
    }

    memset(&how, 0, sizeof(how));
    how.flags = O_RDONLY;
    how.resolve = RESOLVE_NO_MAGICLINKS;
    EXPECT_ERR(openat2_(AT_FDCWD, "/proc/self/fd/0", &how, sizeof(how)), ELOOP,
               "NO_MAGICLINKS /proc/self/fd ELOOP");

    memset(&how, 0, sizeof(how));
    how.flags = O_RDONLY | O_DIRECTORY;
    how.resolve = 0;
    EXPECT_ERR(openat2_(AT_FDCWD, in, &how, sizeof(how)), ENOTDIR,
               "openat2 O_DIRECTORY on file ENOTDIR");

    memset(&how, 0, sizeof(how));
    how.flags = O_RDONLY | O_NOFOLLOW;
    EXPECT_ERR(openat2_(AT_FDCWD, link_rel, &how, sizeof(how)), ELOOP,
               "openat2 O_NOFOLLOW ELOOP");
    how.flags = O_PATH | O_NOFOLLOW;
    fd = openat2_(AT_FDCWD, link_rel, &how, sizeof(how));
    CHECK(fd >= 0, "openat2 O_PATH|O_NOFOLLOW symlink");
    if (fd >= 0)
        close((int)fd);
}

/* ------------------------------------------------------------------ */
/* mseal                                                               */
/* ------------------------------------------------------------------ */

static void test_mseal(void) {
    long page = sysconf(_SC_PAGESIZE);
    if (page <= 0)
        page = 4096;
    size_t len = (size_t)page * 3;
    char *p = mmap(NULL, len, PROT_READ | PROT_WRITE,
                   MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(p != MAP_FAILED, "mseal mmap");
    if (p == MAP_FAILED)
        return;
    p[0] = 'x';

    EXPECT(syscall(SYS_mseal, p, (long)page, 0), 0, "mseal page 0");
    EXPECT_ERRNO(mprotect(p, page, PROT_READ), EPERM,
                 "mprotect sealed EPERM");
    EXPECT_ERRNO(munmap(p, page), EPERM, "munmap sealed EPERM");
    EXPECT_ERRNO(mremap(p, page, page, MREMAP_MAYMOVE), EPERM,
                 "mremap sealed EPERM");
    void *q = mmap(p, page, PROT_READ | PROT_WRITE,
                   MAP_FIXED | MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(q == MAP_FAILED && errno == EPERM, "mmap MAP_FIXED sealed EPERM");
    EXPECT_ERRNO(madvise(p, page, MADV_DONTNEED), EPERM,
                 "madvise DONTNEED sealed EPERM");
    EXPECT_ERRNO(syscall(SYS_mseal, p, (long)page, 1), EINVAL,
                 "mseal flags EINVAL");
    EXPECT_ERRNO(syscall(SYS_mseal, p + 1, (long)page, 0), EINVAL,
                 "mseal alignment EINVAL");
    EXPECT_ERRNO(syscall(SYS_mseal, p, 0, 0), EINVAL, "mseal len 0 EINVAL");
    EXPECT_ERRNO(syscall(SYS_mseal, p, (long)page * 4, 0), ENOMEM,
                 "mseal hole ENOMEM");
    EXPECT_ERRNO(syscall(SYS_mseal, p, (long)page, 0), EPERM,
                 "mseal already sealed EPERM");
    EXPECT_ERRNO(mprotect(p - page, (size_t)page * 3, PROT_READ), EPERM,
                 "mprotect range overlapping seal EPERM");
    EXPECT(mprotect(p + page, (long)page, PROT_READ), 0,
           "mprotect unsealed neighbour");

    pid_t child = fork();
    if (child == 0) {
        errno = 0;
        if (mprotect(p, page, PROT_READ) != -1 || errno != EPERM)
            _exit(1);
        _exit(0);
    }
    if (child > 0) {
        int st = 0;
        waitpid(child, &st, 0);
        CHECK(WIFEXITED(st) && WEXITSTATUS(st) == 0,
              "mseal inherited by fork");
    } else {
        CHECK(0, "fork for mseal");
    }

    child = fork();
    if (child == 0) {
        char addr[32];
        snprintf(addr, sizeof(addr), "%lx", (unsigned long)p);
        execl("/disk/bin/syscall-next-probe", "syscall-next-probe",
              "--sealed-after-exec", addr, (char *)NULL);
        _exit(2);
    }
    if (child > 0) {
        int st = 0;
        waitpid(child, &st, 0);
        CHECK(WIFEXITED(st) && WEXITSTATUS(st) == 0,
              "mseal dropped by exec");
    }
}

/* ------------------------------------------------------------------ */
/* membarrier                                                          */
/* ------------------------------------------------------------------ */

static void test_membarrier(void) {
    long q = syscall(SYS_membarrier, MEMBARRIER_CMD_QUERY, 0, 0);
    CHECK(q >= 0, "membarrier QUERY");
    long want = MEMBARRIER_CMD_GLOBAL | MEMBARRIER_CMD_GLOBAL_EXPEDITED |
                MEMBARRIER_CMD_REGISTER_GLOBAL_EXPEDITED |
                MEMBARRIER_CMD_PRIVATE_EXPEDITED |
                MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED |
                MEMBARRIER_CMD_PRIVATE_EXPEDITED_SYNC_CORE |
                MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED_SYNC_CORE |
                MEMBARRIER_CMD_PRIVATE_EXPEDITED_RSEQ |
                MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED_RSEQ |
                MEMBARRIER_CMD_GET_REGISTRATIONS;
    CHECK((q & want) == want, "membarrier QUERY mask");
    EXPECT_ERRNO(syscall(SYS_membarrier, MEMBARRIER_CMD_QUERY, 1, 0),
                 EINVAL, "membarrier QUERY flags EINVAL");
    EXPECT(syscall(SYS_membarrier, MEMBARRIER_CMD_GLOBAL, 0, 0), 0,
           "membarrier GLOBAL");
    EXPECT(syscall(SYS_membarrier, MEMBARRIER_CMD_GLOBAL_EXPEDITED, 0, 0), 0,
           "membarrier GLOBAL_EXPEDITED");
    EXPECT(syscall(SYS_membarrier, MEMBARRIER_CMD_GLOBAL_EXPEDITED,
                   MEMBARRIER_CMD_FLAG_CPU, 0),
           0, "membarrier GLOBAL_EXPEDITED cpu 0");
    EXPECT_ERRNO(syscall(SYS_membarrier, MEMBARRIER_CMD_GLOBAL_EXPEDITED,
                         MEMBARRIER_CMD_FLAG_CPU, 1),
                 EINVAL, "membarrier GLOBAL_EXPEDITED cpu 1 EINVAL");
    EXPECT_ERRNO(syscall(SYS_membarrier, MEMBARRIER_CMD_PRIVATE_EXPEDITED, 0,
                         0),
                 EPERM, "membarrier private before register EPERM");
    EXPECT(syscall(SYS_membarrier, MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED,
                   0, 0),
           0, "membarrier register private");
    EXPECT(syscall(SYS_membarrier, MEMBARRIER_CMD_PRIVATE_EXPEDITED, 0, 0), 0,
           "membarrier private after register");
    EXPECT_ERRNO(syscall(SYS_membarrier,
                         MEMBARRIER_CMD_PRIVATE_EXPEDITED_SYNC_CORE, 0, 0),
                 EPERM, "membarrier sync-core before register EPERM");
    EXPECT(syscall(SYS_membarrier,
                   MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED_SYNC_CORE, 0, 0),
           0, "membarrier register sync-core");
    EXPECT(syscall(SYS_membarrier, MEMBARRIER_CMD_PRIVATE_EXPEDITED_SYNC_CORE,
                   0, 0),
           0, "membarrier sync-core after register");
    EXPECT_ERRNO(syscall(SYS_membarrier, MEMBARRIER_CMD_PRIVATE_EXPEDITED_RSEQ,
                         0, 0),
                 EPERM, "membarrier rseq before register EPERM");
    EXPECT(syscall(SYS_membarrier,
                   MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED_RSEQ, 0, 0),
           0, "membarrier register rseq");
    EXPECT(syscall(SYS_membarrier, MEMBARRIER_CMD_PRIVATE_EXPEDITED_RSEQ, 0, 0),
           0, "membarrier rseq after register");
    long regs = syscall(SYS_membarrier, MEMBARRIER_CMD_GET_REGISTRATIONS, 0, 0);
    CHECK((regs & (MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED |
                   MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED_SYNC_CORE |
                   MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED_RSEQ)) ==
              (MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED |
               MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED_SYNC_CORE |
               MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED_RSEQ),
          "membarrier GET_REGISTRATIONS");
    EXPECT_ERRNO(syscall(SYS_membarrier, 0x400, 0, 0), EINVAL,
                 "membarrier unknown command EINVAL");

    pid_t child = fork();
    if (child == 0) {
        errno = 0;
        if (syscall(SYS_membarrier, MEMBARRIER_CMD_PRIVATE_EXPEDITED, 0, 0) !=
            0)
            _exit(1);
        _exit(0);
    }
    if (child > 0) {
        int st = 0;
        waitpid(child, &st, 0);
        CHECK(WIFEXITED(st) && WEXITSTATUS(st) == 0,
              "membarrier registration inherited by fork");
    }
    child = fork();
    if (child == 0) {
        execl("/disk/bin/syscall-next-probe", "syscall-next-probe",
              "--membarrier-after-exec", (char *)NULL);
        _exit(2);
    }
    if (child > 0) {
        int st = 0;
        waitpid(child, &st, 0);
        CHECK(WIFEXITED(st) && WEXITSTATUS(st) == 0,
              "membarrier registration dropped by exec");
    }
}

/* ------------------------------------------------------------------ */
/* fsopen / fsconfig / fsmount / move_mount                            */
/* ------------------------------------------------------------------ */

static int write_file(const char *path) {
    int fd = open(path, O_CREAT | O_TRUNC | O_WRONLY, 0600);
    if (fd < 0)
        return -1;
    ssize_t n = write(fd, "x", 1);
    close(fd);
    return n == 1 ? 0 : -1;
}

/* The scratch volume is `ata1s` on the BIOS PIIX/IDE path and `ahci1` on the
   UEFI q35/AHCI path.  Probe the candidate names with a real fsopen/fsconfig
   CREATE (validation only; no mount is published). */
static int source_creates(const char *name) {
    long fd = syscall(SYS_fsopen, "ffs2", 0);
    if (fd < 0)
        return 0;
    long r = syscall(SYS_fsconfig, (int)fd, FSCONFIG_SET_STRING, "source",
                     name, 0);
    if (r == 0)
        r = syscall(SYS_fsconfig, (int)fd, FSCONFIG_CMD_CREATE, 0, 0, 0);
    close((int)fd);
    return r == 0;
}

static int find_scratch_source(void) {
    static const char *const names[] = {"ata1s", "ahci1", "ata0s", "ata1m",
                                        "ahci0", "ahci2", "ahci3"};
    for (size_t i = 0; i < sizeof(names) / sizeof(names[0]); i++) {
        if (source_creates(names[i])) {
            snprintf(scratch_source, sizeof(scratch_source), "%s", names[i]);
            return 1;
        }
    }
    return 0;
}

/* Read the source field of the /proc/mounts row for `point`. */
static int mount_source_for(const char *point, char *out, size_t n) {
    FILE *f = fopen("/proc/mounts", "r");
    if (!f)
        return 0;
    char source[128], target[128], rest[256];
    while (fgets(rest, sizeof(rest), f)) {
        source[0] = target[0] = 0;
        if (sscanf(rest, "%127s %127s", source, target) != 2)
            continue;
        if (strcmp(target, point) == 0) {
            snprintf(out, n, "%s", source);
            fclose(f);
            return 1;
        }
    }
    fclose(f);
    return 0;
}

static void test_fsmount(void) {
    if (!find_scratch_source()) {
        printf("SYSCALL-NEXT-FAIL no scratch FFS2 volume (ata1s/ahci1)\n");
        failures++;
        return;
    }
    CHECK(mount_source_for("/disk", boot_source, sizeof(boot_source)),
          "find /disk mount source");
    const char *vol = scratch_source;
    long fd = syscall(SYS_fsopen, "ffs2", FSOPEN_CLOEXEC);
    CHECK(fd >= 0, "fsopen ffs2");
    if (fd < 0)
        return;
    EXPECT(syscall(SYS_fsconfig, (int)fd, FSCONFIG_SET_STRING, "source", vol,
                   0),
           0, "fsconfig source");
    EXPECT_ERRNO(syscall(SYS_fsconfig, (int)fd, FSCONFIG_SET_BINARY, "x", "y",
                         0),
                 EOPNOTSUPP, "fsconfig binary EOPNOTSUPP");
    EXPECT_ERRNO(syscall(SYS_fsconfig, (int)fd, FSCONFIG_CMD_RECONFIGURE, 0, 0,
                         0),
                 EOPNOTSUPP, "fsconfig reconfigure EOPNOTSUPP");
    EXPECT(syscall(SYS_fsconfig, (int)fd, FSCONFIG_CMD_CREATE, 0, 0, 0), 0,
           "fsconfig CREATE");
    EXPECT_ERRNO(syscall(SYS_fsconfig, (int)fd, FSCONFIG_SET_FLAG, "nosuid",
                         0, 0),
                 EBUSY, "fsconfig after CREATE EBUSY");
    EXPECT_ERRNO(syscall(SYS_fsconfig, (int)fd, FSCONFIG_CMD_CREATE, 0, 0, 0),
                 EBUSY, "second CREATE EBUSY");
    long mfd = syscall(SYS_fsmount, (int)fd, FSMOUNT_CLOEXEC, 0);
    CHECK(mfd >= 0, "fsmount");
    if (mfd < 0) {
        close((int)fd);
        return;
    }
    EXPECT_ERRNO(syscall(SYS_fsmount, (int)fd, 0, 0), EBUSY,
                 "second fsmount EBUSY");
    struct stat st;
    CHECK(fstat((int)mfd, &st) == 0 && S_ISDIR(st.st_mode),
          "fsmount fd is a directory");

    char target[192], mounted_file[224];
    join(target, sizeof(target), root, "mnt");
    join(mounted_file, sizeof(mounted_file), target, "probe-file");
    (void)rmdir(target);
    CHECK(mkdir(target, 0700) == 0, "mkdir fsmount target");
    EXPECT(syscall(SYS_move_mount, (int)mfd, "", AT_FDCWD, target,
                   MOVE_MOUNT_F_EMPTY_PATH),
           0, "move_mount detached");
    EXPECT(write_file(mounted_file), 0, "write through moved fsmount");
    close((int)mfd);
    CHECK(access(mounted_file, F_OK) == 0,
          "moved mount survives fsmount fd close");
    (void)unlink(mounted_file);
    /* mkfs.ffs2 seeds a small fixture tree; umount requires an empty root. */
    char seeded[224];
    join(seeded, sizeof(seeded), target, "hello.txt");
    (void)unlink(seeded);
    join(seeded, sizeof(seeded), target, "data.bin");
    (void)unlink(seeded);
    join(seeded, sizeof(seeded), target, "sub");
    (void)rmdir(seeded);
    EXPECT(syscall(SYS_umount2, target, 0), 0, "umount moved fsmount");

    /* Read-only context: ro is enforced by the VFS. */
    fd = syscall(SYS_fsopen, "ffs2", 0);
    CHECK(fd >= 0, "fsopen ffs2 ro");
    if (fd >= 0) {
        EXPECT(syscall(SYS_fsconfig, (int)fd, FSCONFIG_SET_STRING, "source",
                       vol, 0),
               0, "fsconfig ro source");
        EXPECT(syscall(SYS_fsconfig, (int)fd, FSCONFIG_SET_FLAG, "ro", 0, 0), 0,
               "fsconfig ro flag");
        EXPECT(syscall(SYS_fsconfig, (int)fd, FSCONFIG_CMD_CREATE, 0, 0, 0), 0,
               "fsconfig ro CREATE");
        mfd = syscall(SYS_fsmount, (int)fd, 0, 0);
        CHECK(mfd >= 0, "fsmount ro");
        if (mfd >= 0) {
            char target2[192], f2[224];
            join(target2, sizeof(target2), root, "mnt2");
            join(f2, sizeof(f2), target2, "probe-file");
            (void)rmdir(target2);
            CHECK(mkdir(target2, 0700) == 0, "mkdir ro target");
            EXPECT(syscall(SYS_move_mount, (int)mfd, "", AT_FDCWD, target2,
                           MOVE_MOUNT_F_EMPTY_PATH),
                   0, "move_mount ro");
            EXPECT_ERRNO(write_file(f2), EROFS, "write ro mount EROFS");
            close((int)mfd);
            EXPECT(syscall(SYS_umount2, target2, 0), 0, "umount ro");
        }
        close((int)fd);
    }

    /* Closing an unattached fsmount handle destroys the detached object and
       releases the volume for another context. */
    fd = syscall(SYS_fsopen, "ffs2", 0);
    CHECK(fd >= 0, "fsopen detached-close context");
    if (fd >= 0) {
        EXPECT(syscall(SYS_fsconfig, (int)fd, FSCONFIG_SET_STRING, "source",
                       vol, 0),
               0, "fsconfig detached-close source");
        EXPECT(syscall(SYS_fsconfig, (int)fd, FSCONFIG_CMD_CREATE, 0, 0, 0), 0,
               "fsconfig detached-close CREATE");
        mfd = syscall(SYS_fsmount, (int)fd, 0, 0);
        CHECK(mfd >= 0, "fsmount detached-close");
        if (mfd >= 0)
            close((int)mfd);
        close((int)fd);
        fd = syscall(SYS_fsopen, "ffs2", 0);
        CHECK(fd >= 0, "fsopen after detached close");
        if (fd >= 0) {
            EXPECT(syscall(SYS_fsconfig, (int)fd, FSCONFIG_SET_STRING, "source",
                           vol, 0),
                   0, "fsconfig after detached close source");
            EXPECT(syscall(SYS_fsconfig, (int)fd, FSCONFIG_CMD_CREATE, 0, 0, 0),
                   0, "detached close released the volume");
            close((int)fd);
        }
    }

    /* Error paths. */
    EXPECT_ERRNO(syscall(SYS_fsopen, "does-not-exist", 0), ENODEV,
                 "fsopen unknown ENODEV");
    EXPECT_ERRNO(syscall(SYS_fsopen, "ffs2", 2), EINVAL,
                 "fsopen flag EINVAL");
    EXPECT_ERRNO(syscall(SYS_fsconfig, -1, FSCONFIG_CMD_CREATE, 0, 0, 0),
                 EINVAL, "fsconfig bad fd EINVAL");
    EXPECT_ERRNO(syscall(SYS_fsconfig, 0, FSCONFIG_CMD_CREATE, 0, 0, 0),
                 EINVAL, "fsconfig non-context EINVAL");

    fd = syscall(SYS_fsopen, "ffs2", 0);
    CHECK(fd >= 0, "fsopen error context");
    if (fd >= 0) {
        EXPECT_ERRNO(syscall(SYS_fsconfig, (int)fd, FSCONFIG_CMD_CREATE, 0, 0,
                             0),
                     EINVAL, "CREATE without source EINVAL");
        EXPECT_ERRNO(syscall(SYS_fsmount, (int)fd, 0, 0), EBUSY,
                     "fsmount before CREATE EBUSY");
        EXPECT(syscall(SYS_fsconfig, (int)fd, FSCONFIG_SET_STRING, "source",
                       "/no/such/volume", 0),
               0, "set bogus source");
        EXPECT_ERRNO(syscall(SYS_fsconfig, (int)fd, FSCONFIG_CMD_CREATE, 0, 0,
                             0),
                     ENODEV, "CREATE bogus source ENODEV");
        EXPECT(syscall(SYS_fsconfig, (int)fd, FSCONFIG_SET_STRING, "source",
                       boot_source, 0),
               0, "set mounted-partition source");
        EXPECT_ERRNO(syscall(SYS_fsconfig, (int)fd, FSCONFIG_CMD_CREATE, 0, 0,
                             0),
                     EBUSY, "CREATE mounted source EBUSY");
        EXPECT_ERRNO(syscall(SYS_fsmount, (int)fd, 2, 0), EINVAL,
                     "fsmount fd flags EINVAL");
        EXPECT_ERRNO(syscall(SYS_fsmount, (int)fd, 0, MOUNT_ATTR_NODEV),
                     EINVAL, "fsmount NODEV EINVAL");
        close((int)fd);
    }

    /* A context names exactly one filesystem type; a mismatched volume is
       rejected at CREATE. */
    fd = syscall(SYS_fsopen, "ext4", 0);
    CHECK(fd >= 0, "fsopen ext4 mismatch context");
    if (fd >= 0) {
        EXPECT(syscall(SYS_fsconfig, (int)fd, FSCONFIG_SET_STRING, "source",
                       vol, 0),
               0, "fsconfig ext4 source");
        EXPECT_ERRNO(syscall(SYS_fsconfig, (int)fd, FSCONFIG_CMD_CREATE, 0, 0,
                             0),
                     EINVAL, "CREATE wrong filesystem EINVAL");
        close((int)fd);
    }
}

/* ------------------------------------------------------------------ */
/* file_getattr / file_setattr                                         */
/* ------------------------------------------------------------------ */

static void test_file_attrs(void) {
    char in[256], link[256];
    join(in, sizeof(in), base, "in");
    join(link, sizeof(link), base, "link_rel");
    struct file_attr fa;
    memset(&fa, 0xff, sizeof(fa));
    EXPECT(syscall(SYS_file_getattr, AT_FDCWD, in, &fa, sizeof(fa), 0), 0,
           "file_getattr");
    CHECK(fa.fa_xflags == 0 && fa.fa_extsize == 0 && fa.fa_nextents == 0 &&
              fa.fa_projid == 0 && fa.fa_cowextsize == 0,
          "file_getattr zero attributes");
    EXPECT_ERRNO(syscall(SYS_file_getattr, AT_FDCWD, in, &fa, 16, 0), EINVAL,
                 "file_getattr short size EINVAL");
    EXPECT_ERRNO(syscall(SYS_file_getattr, AT_FDCWD, in, &fa, 5000, 0), E2BIG,
                 "file_getattr big size E2BIG");
    EXPECT_ERRNO(syscall(SYS_file_getattr, AT_FDCWD, in, &fa, sizeof(fa),
                         0x8000),
                 EINVAL, "file_getattr bad flags EINVAL");
    EXPECT_ERRNO(syscall(SYS_file_getattr, AT_FDCWD, in, 0, sizeof(fa), 0),
                 EFAULT, "file_getattr null EFAULT");
    EXPECT_ERRNO(syscall(SYS_file_getattr, AT_FDCWD, "/no/such/file", &fa,
                         sizeof(fa), 0),
                 ENOENT, "file_getattr missing ENOENT");
    EXPECT(syscall(SYS_file_getattr, AT_FDCWD, link, &fa, sizeof(fa),
                   AT_SYMLINK_NOFOLLOW),
           0, "file_getattr symlink nofollow");
    int fd = open(in, O_RDONLY);
    CHECK(fd >= 0, "file_getattr open");
    if (fd >= 0) {
        EXPECT(syscall(SYS_file_getattr, fd, "", &fa, sizeof(fa),
                       AT_EMPTY_PATH),
               0, "file_getattr AT_EMPTY_PATH");
        EXPECT_ERRNO(syscall(SYS_file_getattr, fd, "", &fa, sizeof(fa), 0),
                     ENOENT, "file_getattr empty path without flag");
        close(fd);
    }

    memset(&fa, 0, sizeof(fa));
    EXPECT(syscall(SYS_file_setattr, AT_FDCWD, in, &fa, sizeof(fa), 0), 0,
           "file_setattr zero no-op");
    fa.fa_xflags = 0x8; /* FS_XFLAG_IMMUTABLE */
    EXPECT_ERRNO(syscall(SYS_file_setattr, AT_FDCWD, in, &fa, sizeof(fa), 0),
                 EOPNOTSUPP, "file_setattr immutable EOPNOTSUPP");
    memset(&fa, 0, sizeof(fa));
    fa.fa_extsize = 4096;
    EXPECT_ERRNO(syscall(SYS_file_setattr, AT_FDCWD, in, &fa, sizeof(fa), 0),
                 EOPNOTSUPP, "file_setattr extsize EOPNOTSUPP");
    memset(&fa, 0, sizeof(fa));
    EXPECT_ERRNO(syscall(SYS_file_setattr, AT_FDCWD, in, &fa, 16, 0), EINVAL,
                 "file_setattr short size EINVAL");
    EXPECT_ERRNO(syscall(SYS_file_setattr, AT_FDCWD, "/no/such", &fa,
                         sizeof(fa), 0),
                 ENOENT, "file_setattr missing ENOENT");
}

/* ------------------------------------------------------------------ */
/* listns                                                              */
/* ------------------------------------------------------------------ */

static void test_listns(void) {
    struct ns_id_req req;
    uint64_t ids[64];
    memset(&req, 0, sizeof(req));
    req.size = sizeof(req);
    long n = syscall(SYS_listns, &req, ids, 64, 0);
    CHECK(n >= 4, "listns all count");
    if (n > 0) {
        for (long i = 0; i < n; i++) {
            CHECK(ids[i] != 0, "listns id nonzero");
            for (long j = 0; j < i; j++)
                CHECK(ids[i] != ids[j], "listns ids unique");
        }
    }
    req.ns_type = (uint32_t)MNT_NS;
    n = syscall(SYS_listns, &req, ids, 64, 0);
    CHECK(n >= 1, "listns mount count");
    for (long i = 0; i < n; i++)
        CHECK((ids[i] >> 32) == 1, "listns mount id tag");
    req.ns_type = (uint32_t)UTS_NS;
    n = syscall(SYS_listns, &req, ids, 64, 0);
    CHECK(n >= 1, "listns uts count");
    for (long i = 0; i < n; i++)
        CHECK((ids[i] >> 32) == 2, "listns uts id tag");

    memset(&req, 0, sizeof(req));
    req.size = sizeof(req);
    uint64_t first = 0, second = 0;
    n = syscall(SYS_listns, &req, &first, 1, 0);
    CHECK(n == 1 && first != 0, "listns page 1");
    req.ns_id = first;
    n = syscall(SYS_listns, &req, &second, 1, 0);
    CHECK(n == 1 && second > first, "listns page 2 after cursor");
    req.ns_id = 0xfffffffffffffffeULL;
    EXPECT_ERRNO(syscall(SYS_listns, &req, ids, 1, 0), ENOENT,
                 "listns bad cursor ENOENT");

    memset(&req, 0, sizeof(req));
    req.size = 16;
    EXPECT_ERRNO(syscall(SYS_listns, &req, ids, 8, 0), EINVAL,
                 "listns short req EINVAL");
    memset(&req, 0, sizeof(req));
    req.size = sizeof(req);
    req.spare = 1;
    EXPECT_ERRNO(syscall(SYS_listns, &req, ids, 8, 0), EINVAL,
                 "listns spare EINVAL");
    memset(&req, 0, sizeof(req));
    req.size = sizeof(req);
    req.spare2 = 1;
    EXPECT_ERRNO(syscall(SYS_listns, &req, ids, 8, 0), EINVAL,
                 "listns spare2 EINVAL");
    memset(&req, 0, sizeof(req));
    req.size = sizeof(req);
    req.ns_type = 1u << 20;
    EXPECT_ERRNO(syscall(SYS_listns, &req, ids, 8, 0), EOPNOTSUPP,
                 "listns unknown type EOPNOTSUPP");
    memset(&req, 0, sizeof(req));
    req.size = sizeof(req);
    EXPECT_ERRNO(syscall(SYS_listns, &req, ids, 8, 1), EINVAL,
                 "listns flags EINVAL");
    memset(&req, 0, sizeof(req));
    req.size = sizeof(req);
    req.user_ns_id = 123;
    EXPECT_ERRNO(syscall(SYS_listns, &req, ids, 8, 0), EINVAL,
                 "listns unknown owner EINVAL");
    memset(&req, 0, sizeof(req));
    req.size = sizeof(req);
    EXPECT_ERRNO(syscall(SYS_listns, &req, 0, 8, 0), EFAULT,
                 "listns null ids EFAULT");

    /* unshare creates a new active UTS record, visible to root. */
    memset(&req, 0, sizeof(req));
    req.size = sizeof(req);
    req.ns_type = (uint32_t)UTS_NS;
    long before = syscall(SYS_listns, &req, ids, 64, 0);
    EXPECT(syscall(SYS_unshare, CLONE_NEWUTS), 0, "unshare NEWUTS");
    long after = syscall(SYS_listns, &req, ids, 64, 0);
    CHECK(after == before + 1, "listns sees unshared UTS namespace");
}

/* ------------------------------------------------------------------ */
/* rseq_slice_yield / fchroot / open_tree_attr                         */
/* ------------------------------------------------------------------ */

static void test_fchroot(void) {
    char jail[192], inner[224];
    join(jail, sizeof(jail), root, "jail");
    join(inner, sizeof(inner), jail, "inner");
    (void)unlink(inner);
    (void)rmdir(jail);
    CHECK(mkdir(jail, 0700) == 0, "mkdir jail");
    make_file(inner, "inside");

    int rootfd = open("/", O_PATH | O_DIRECTORY);
    CHECK(rootfd >= 0, "open / O_PATH");
    int jailfd = open(jail, O_PATH | O_DIRECTORY);
    CHECK(jailfd >= 0, "open jail O_PATH");
    if (jailfd >= 0) {
        EXPECT(syscall(SYS_fchroot, jailfd, 0), 0, "fchroot jail");
        int fd = open("/inner", O_RDONLY);
        CHECK(fd >= 0, "open /inner after fchroot");
        if (fd >= 0)
            close(fd);
        EXPECT_ERRNO(open("/../outside", O_RDONLY), ENOENT,
                     "fchroot .. clamped");
        EXPECT_ERRNO(syscall(SYS_fchroot, jailfd, 1), EINVAL,
                     "fchroot flags EINVAL");
        if (rootfd >= 0)
            EXPECT(syscall(SYS_fchroot, rootfd, 0), 0, "fchroot restore");
    }
    EXPECT_ERRNO(syscall(SYS_fchroot, -1, 0), EBADF, "fchroot bad fd EBADF");
    int reg = open(inner, O_RDONLY);
    if (reg >= 0) {
        EXPECT_ERRNO(syscall(SYS_fchroot, reg, 0), ENOTDIR,
                     "fchroot regular ENOTDIR");
        close(reg);
    }
    if (rootfd >= 0)
        close(rootfd);
    if (jailfd >= 0)
        close(jailfd);
}

static void test_open_tree_attr(void) {
    struct mount_attr attr;
    memset(&attr, 0, sizeof(attr));
    attr.attr_set = MOUNT_ATTR_RDONLY;
    long fd = syscall(SYS_open_tree_attr, AT_FDCWD, "/tmp", 0, &attr,
                      sizeof(attr));
    CHECK(fd >= 0, "open_tree_attr RDONLY");
    if (fd >= 0) {
        char f[192];
        join(f, sizeof(f), root, "attr-ro");
        (void)unlink(f);
        EXPECT_ERRNO(write_file(f), EROFS, "open_tree_attr RDONLY enforced");
        memset(&attr, 0, sizeof(attr));
        attr.attr_clr = MOUNT_ATTR_RDONLY;
        EXPECT(syscall(SYS_mount_setattr, (int)fd, "", AT_EMPTY_PATH, &attr,
                       sizeof(attr)),
               0, "clear open_tree_attr RDONLY");
        EXPECT(write_file(f), 0, "write after clearing open_tree_attr");
        (void)unlink(f);
        close((int)fd);
    }
    memset(&attr, 0, sizeof(attr));
    EXPECT_ERRNO(syscall(SYS_open_tree_attr, AT_FDCWD, "/tmp", 0, 0,
                         sizeof(attr)),
                 EINVAL, "open_tree_attr NULL attr size EINVAL");
    attr.attr_set = MOUNT_ATTR_NODEV;
    EXPECT_ERRNO(syscall(SYS_open_tree_attr, AT_FDCWD, "/tmp", 0, &attr,
                         sizeof(attr)),
                 EOPNOTSUPP, "open_tree_attr NODEV EOPNOTSUPP");
    memset(&attr, 0, sizeof(attr));
    attr.attr_set = MOUNT_ATTR_NOSUID;
    EXPECT_ERRNO(syscall(SYS_open_tree_attr, AT_FDCWD, "/tmp",
                         OPEN_TREE_CLONE, &attr, sizeof(attr)),
                 EOPNOTSUPP, "open_tree_attr CLONE EOPNOTSUPP");
    EXPECT_ERRNO(syscall(SYS_open_tree_attr, AT_FDCWD, "/tmp", 0x2, 0, 0),
                 EINVAL, "open_tree_attr unknown flag EINVAL");
}

/* ------------------------------------------------------------------ */
/* exec helpers                                                        */
/* ------------------------------------------------------------------ */

static int helper_sealed_after_exec(const char *addr) {
    unsigned long va = strtoul(addr, NULL, 16);
    errno = 0;
    if (mprotect((void *)va, 4096, PROT_READ) != -1 || errno != ENOMEM) {
        printf("SYSCALL-NEXT-FAIL sealed exec helper got errno=%d\n", errno);
        return 1;
    }
    return 0;
}

static int helper_membarrier_after_exec(void) {
    errno = 0;
    long r = syscall(SYS_membarrier, MEMBARRIER_CMD_PRIVATE_EXPEDITED, 0, 0);
    if (r != -1 || errno != EPERM) {
        printf("SYSCALL-NEXT-FAIL membarrier exec helper got=%ld errno=%d\n",
               r, errno);
        return 1;
    }
    return 0;
}

int main(int argc, char **argv) {
    setvbuf(stdout, NULL, _IONBF, 0);
    if (argc >= 3 && strcmp(argv[1], "--sealed-after-exec") == 0)
        return helper_sealed_after_exec(argv[2]);
    if (argc >= 2 && strcmp(argv[1], "--membarrier-after-exec") == 0)
        return helper_membarrier_after_exec();

    snprintf(root, sizeof(root), "/tmp/snext-%d", (int)getpid());
    snprintf(base, sizeof(base), "%s/base", root);
    (void)mkdir(root, 0700);
    (void)mkdir(base, 0700);

    /* rseq_slice_yield is cheap and state-free. */
    EXPECT(syscall(SYS_rseq_slice_yield), 0, "rseq_slice_yield");

    test_openat2();
    test_mseal();
    test_membarrier();
    test_fsmount();
    test_file_attrs();
    test_listns();
    test_fchroot();
    test_open_tree_attr();

    if (failures) {
        printf("SYSCALL-NEXT-FAILED failures=%d\n", failures);
        return 1;
    }
    printf("SYSCALL-NEXT-OK\n");
    return 0;
}
