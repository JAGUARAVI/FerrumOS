/* Linux statfs/fstatfs/fsync/sync/syncfs probe. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/statfs.h>
#include <sys/syscall.h>
#include <unistd.h>

static int fail(const char *what) {
    printf("STATFS-FAIL %s errno=%d\n", what, errno);
    return 1;
}

static int check_fs(const char *path, unsigned long want_magic) {
    struct statfs s;
    if (statfs(path, &s) != 0) return fail(path);
    if (s.f_bsize == 0) return fail("bsize-zero");
    if (s.f_blocks == 0 && want_magic != 0) return fail("blocks-zero");
    if (s.f_bfree > s.f_blocks) return fail("bfree>blocks");
    if (s.f_bavail > s.f_bfree) return fail("bavail>bfree");
    if (s.f_namelen == 0) return fail("namelen-zero");
    if (want_magic != 0 && (unsigned long)s.f_type != want_magic)
        return fail("magic-mismatch");
    printf("STATFS %s type=0x%lx bsize=%ld blocks=%lu free=%lu files=%lu\n",
           path, (unsigned long)s.f_type, (long)s.f_bsize,
           (unsigned long)s.f_blocks, (unsigned long)s.f_bfree,
           (unsigned long)s.f_files);
    return 0;
}

int main(void) {
    if (check_fs("/", 0x01021994)) return 1;          /* tmpfs root */
    if (check_fs("/disk", 0x4645524d)) return 1;      /* FerrumFS1 */
    if (check_fs("/tmp", 0x01021994)) return 1;

    struct statfs s;
    if (statfs("/no-such-path-statfs", &s) != -1) return fail("missing-path");
    if (errno != ENOENT) return fail("missing-errno");

    /* fstatfs on a real file matches the mount. */
    int fd = open("/disk/bin/hello-glibc", O_RDONLY);
    if (fd < 0) fd = open("/disk", O_RDONLY | O_DIRECTORY);
    if (fd < 0) return fail("open-disk");
    if (fstatfs(fd, &s) != 0) return fail("fstatfs");
    if ((unsigned long)s.f_type != 0x4645524d) return fail("fstatfs-magic");
    if (s.f_bsize == 0) return fail("fstatfs-bsize");
    close(fd);

    /* fsync/syncfs on a writable memfs file. */
    fd = open("/tmp/statfs-probe", O_RDWR | O_CREAT | O_TRUNC, 0644);
    if (fd < 0) return fail("create-tmp");
    if (write(fd, "x", 1) != 1) return fail("write-tmp");
    if (fsync(fd) != 0) return fail("fsync-file");
    if (syncfs(fd) != 0) return fail("syncfs-file");
    close(fd);

    /* Anonymous memfd reports tmpfs. */
    int mfd = syscall(SYS_memfd_create, "statfs", 0);
    if (mfd >= 0) {
        if (fstatfs(mfd, &s) != 0) return fail("fstatfs-memfd");
        if ((unsigned long)s.f_type != 0x01021994)
            return fail("memfd-magic");
        close(mfd);
    }

    /* fsync on a pipe must fail with EINVAL. */
    int p[2];
    if (pipe(p) != 0) return fail("pipe");
    errno = 0;
    if (fsync(p[0]) != -1 || errno != EINVAL) return fail("fsync-pipe");
    close(p[0]);
    close(p[1]);

    sync();
    printf("STATFS-OK\n");
    return 0;
}
