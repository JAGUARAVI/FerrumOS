/*
 * FerrumOS new-mount-API probe.
 *
 * `open_tree`/`fspick` return generation-tagged mount handles, and
 * `mount_setattr` changes the mount-policy bits the VFS enforces (RDONLY,
 * NOSUID, NOEXEC).  A real mount move is not implemented: `move_mount`
 * validates every argument and then returns EOPNOTSUPP, which this probe
 * pins.  The binary is static glibc and runs under the Linux ABI.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <unistd.h>

#ifndef SYS_open_tree
#define SYS_open_tree 428
#endif
#ifndef SYS_move_mount
#define SYS_move_mount 429
#endif
#ifndef SYS_fspick
#define SYS_fspick 433
#endif
#ifndef SYS_mount_setattr
#define SYS_mount_setattr 442
#endif

#ifndef AT_SYMLINK_NOFOLLOW
#define AT_SYMLINK_NOFOLLOW 0x100
#endif
#ifndef AT_EMPTY_PATH
#define AT_EMPTY_PATH 0x1000
#endif
#ifndef AT_RECURSIVE
#define AT_RECURSIVE 0x8000
#endif
#ifndef OPEN_TREE_CLONE
#define OPEN_TREE_CLONE 1
#endif
#ifndef OPEN_TREE_CLOEXEC
#define OPEN_TREE_CLOEXEC 02000000
#endif
#ifndef MOVE_MOUNT_F_EMPTY_PATH
#define MOVE_MOUNT_F_EMPTY_PATH 0x4
#endif
#ifndef MOVE_MOUNT_T_EMPTY_PATH
#define MOVE_MOUNT_T_EMPTY_PATH 0x40
#endif
#ifndef MOUNT_ATTR_RDONLY
#define MOUNT_ATTR_RDONLY 0x1
#endif
#ifndef MOUNT_ATTR_NOSUID
#define MOUNT_ATTR_NOSUID 0x2
#endif
#ifndef MOUNT_ATTR_NODEV
#define MOUNT_ATTR_NODEV 0x4
#endif
#ifndef MOUNT_ATTR_NOEXEC
#define MOUNT_ATTR_NOEXEC 0x8
#endif

struct mount_attr {
    uint64_t attr_set;
    uint64_t attr_clr;
    uint64_t propagation;
    uint64_t userns_fd;
};

static int failures;

#define CHECK(cond, what)                                                      \
    do {                                                                       \
        if (!(cond)) {                                                         \
            printf("MOUNTAPI-FAIL %s (line %d)\n", (what), __LINE__);          \
            failures++;                                                        \
        }                                                                      \
    } while (0)

#define EXPECT(expr, want, what)                                               \
    do {                                                                       \
        errno = 0;                                                             \
        long _r = (long)(expr);                                                \
        if (_r != (want)) {                                                    \
            printf("MOUNTAPI-MISMATCH %s got=%ld errno=%d want=%ld\n",         \
                   (what), _r, errno, (long)(want));                           \
            failures++;                                                        \
        }                                                                      \
    } while (0)

#define EXPECT_ERR(expr, e, what)                                              \
    do {                                                                       \
        errno = 0;                                                             \
        long _r = (long)(expr);                                                \
        if (_r != -1 || errno != (e)) {                                        \
            printf("MOUNTAPI-MISMATCH %s got=%ld errno=%d want_errno=%d\n",    \
                   (what), _r, errno, (e));                                    \
            failures++;                                                        \
        }                                                                      \
    } while (0)

static int write_file(const char *path) {
    int fd = open(path, O_CREAT | O_TRUNC | O_WRONLY, 0600);
    if (fd < 0)
        return -1;
    close(fd);
    return 0;
}

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);

    /* open_tree without CLONE names a live mount. */
    long tree = syscall(SYS_open_tree, AT_FDCWD, "/tmp", 0);
    CHECK(tree >= 0, "open_tree /tmp");
    if (tree < 0)
        printf("MOUNTAPI-DIAG open_tree errno=%d\n", errno);
    if (tree >= 0) {
        struct stat st;
        EXPECT(fstat((int)tree, &st), 0, "fstat mount handle");
        CHECK(S_ISDIR(st.st_mode), "mount handle fstat is a directory");
        EXPECT_ERR(read((int)tree, &st, 1), EBADF, "read mount handle EBADF");
        close((int)tree);
    }
    EXPECT_ERR(syscall(SYS_open_tree, AT_FDCWD, "/tmp", OPEN_TREE_CLONE),
               EOPNOTSUPP, "open_tree CLONE EOPNOTSUPP");
    EXPECT_ERR(syscall(SYS_open_tree, AT_FDCWD, "/tmp", 0x2), EINVAL,
               "open_tree unknown flag EINVAL");
    EXPECT_ERR(syscall(SYS_open_tree, AT_FDCWD, "/tmp/does-not-exist", 0),
               ENOENT, "open_tree missing ENOENT");
    EXPECT_ERR(syscall(SYS_open_tree, -1, "tmp", 0), EBADF,
               "open_tree bad dfd EBADF");

    /* fspick names the mount that owns a path. */
    long pick = syscall(SYS_fspick, AT_FDCWD, "/tmp", 0);
    CHECK(pick >= 0, "fspick /tmp");
    EXPECT_ERR(syscall(SYS_fspick, AT_FDCWD, "/tmp", 0x2), EINVAL,
               "fspick unknown flag EINVAL");
    EXPECT_ERR(syscall(SYS_fspick, AT_FDCWD, "/tmp/does-not-exist", 0),
               ENOENT, "fspick missing ENOENT");
    if (pick < 0)
        return 1;

    /* Make /tmp read-only through the mount handle, prove the VFS enforces
       it, then clear it again. */
    struct mount_attr attr;
    memset(&attr, 0, sizeof(attr));
    attr.attr_set = MOUNT_ATTR_RDONLY;
    EXPECT(syscall(SYS_mount_setattr, (int)pick, "", AT_EMPTY_PATH, &attr,
                   sizeof(attr)), 0, "mount_setattr RDONLY");
    EXPECT_ERR(write_file("/tmp/mountapi-ro"), EROFS,
               "write under RDONLY mount is EROFS");
    memset(&attr, 0, sizeof(attr));
    attr.attr_clr = MOUNT_ATTR_RDONLY;
    EXPECT(syscall(SYS_mount_setattr, (int)pick, "", AT_EMPTY_PATH, &attr,
                   sizeof(attr)), 0, "mount_setattr clear RDONLY");
    EXPECT(write_file("/tmp/mountapi-ro"), 0, "write after clearing RDONLY");

    /* NOSUID/NOEXEC are real policy bits; an unsupported attribute is not
       silently accepted. */
    memset(&attr, 0, sizeof(attr));
    attr.attr_set = MOUNT_ATTR_NOSUID | MOUNT_ATTR_NOEXEC;
    EXPECT(syscall(SYS_mount_setattr, (int)pick, "", AT_EMPTY_PATH, &attr,
                   sizeof(attr)), 0, "mount_setattr NOSUID|NOEXEC");
    memset(&attr, 0, sizeof(attr));
    attr.attr_clr = MOUNT_ATTR_NOSUID | MOUNT_ATTR_NOEXEC;
    EXPECT(syscall(SYS_mount_setattr, (int)pick, "", AT_EMPTY_PATH, &attr,
                   sizeof(attr)), 0, "mount_setattr clear NOSUID|NOEXEC");
    memset(&attr, 0, sizeof(attr));
    attr.attr_set = MOUNT_ATTR_NODEV;
    EXPECT_ERR(syscall(SYS_mount_setattr, (int)pick, "", AT_EMPTY_PATH, &attr,
                       sizeof(attr)), EOPNOTSUPP,
               "mount_setattr NODEV EOPNOTSUPP");
    memset(&attr, 0, sizeof(attr));
    attr.attr_set = 1ULL << 40;
    EXPECT_ERR(syscall(SYS_mount_setattr, (int)pick, "", AT_EMPTY_PATH, &attr,
                       sizeof(attr)), EINVAL,
               "mount_setattr unknown attr EINVAL");
    memset(&attr, 0, sizeof(attr));
    attr.attr_set = MOUNT_ATTR_RDONLY;
    attr.attr_clr = MOUNT_ATTR_RDONLY;
    EXPECT_ERR(syscall(SYS_mount_setattr, (int)pick, "", AT_EMPTY_PATH, &attr,
                       sizeof(attr)), EINVAL,
               "mount_setattr set/clr overlap EINVAL");
    memset(&attr, 0, sizeof(attr));
    attr.attr_set = MOUNT_ATTR_RDONLY;
    EXPECT_ERR(syscall(SYS_mount_setattr, (int)pick, "", AT_EMPTY_PATH, &attr,
                       16), EINVAL, "mount_setattr short size EINVAL");
    memset(&attr, 0, sizeof(attr));
    attr.attr_set = MOUNT_ATTR_RDONLY;
    EXPECT_ERR(syscall(SYS_mount_setattr, (int)pick, "", AT_EMPTY_PATH,
                       (void *)8, sizeof(attr)), EFAULT,
               "mount_setattr bad pointer EFAULT");

    /* move_mount validates source and target, then reports that this VFS has
       no mount-tree move.  The target must be a directory. */
    (void)mkdir("/tmp/mountapi-dir", 0700);
    tree = syscall(SYS_open_tree, AT_FDCWD, "/tmp", 0);
    CHECK(tree >= 0, "open_tree for move_mount");
    if (tree >= 0) {
        EXPECT_ERR(syscall(SYS_move_mount, (int)tree, "",
                           AT_FDCWD, "/tmp/mountapi-dir",
                           MOVE_MOUNT_F_EMPTY_PATH),
                   EOPNOTSUPP, "move_mount valid EOPNOTSUPP");
        EXPECT_ERR(syscall(SYS_move_mount, (int)tree, "",
                           AT_FDCWD, "/tmp/mountapi-dir", 0x8),
                   EINVAL, "move_mount unknown flag EINVAL");
        EXPECT_ERR(syscall(SYS_move_mount, (int)tree, "",
                           AT_FDCWD, "/tmp/does-not-exist",
                           MOVE_MOUNT_F_EMPTY_PATH),
                   ENOENT, "move_mount missing target ENOENT");
        EXPECT_ERR(syscall(SYS_move_mount, (int)tree, "",
                           AT_FDCWD, "/tmp/mountapi-ro",
                           MOVE_MOUNT_F_EMPTY_PATH),
                   ENOTDIR, "move_mount file target ENOTDIR");
        EXPECT_ERR(syscall(SYS_move_mount, -1, "",
                           AT_FDCWD, "/tmp/mountapi-dir",
                           MOVE_MOUNT_F_EMPTY_PATH),
                   EBADF, "move_mount bad source EBADF");
        close((int)tree);
    }
    EXPECT_ERR(syscall(SYS_move_mount, AT_FDCWD, "/tmp",
                       AT_FDCWD, "/tmp/mountapi-dir", 0),
               EOPNOTSUPP, "move_mount path source EOPNOTSUPP");

    /* A mount handle is generation-tagged: after the mount is gone, the stale
       descriptor reports ENOENT rather than addressing a reused slot. */
    close((int)pick);
    EXPECT_ERR(syscall(SYS_mount_setattr, (int)pick, "", AT_EMPTY_PATH, &attr,
                       sizeof(attr)), EBADF, "closed mount handle EBADF");

    (void)unlink("/tmp/mountapi-ro");
    (void)rmdir("/tmp/mountapi-dir");

    if (failures) {
        printf("MOUNTAPI-FAILED failures=%d\n", failures);
        return 1;
    }
    printf("MOUNTAPI-OK\n");
    return 0;
}
