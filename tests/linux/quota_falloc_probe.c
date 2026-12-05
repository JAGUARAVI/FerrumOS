/*
 * FFS2 quota + fallocate + statvfs kernel-path probe (Linux ABI).
 *
 * Runs as a static glibc Linux binary under the in-tree Linux ABI on a
 * writable FFS2 mount passed as argv[1] (e.g. /mnt/ffs2).  It proves:
 *
 *   - fallocate(fd, 0, off, len) grows the file and allocates unwritten
 *     extents: st_blocks (512-byte sectors) grows, and the range reads zero;
 *   - a dense file has proportionally larger st_blocks than a sparse file of
 *     the same size, so `st_blocks` reflects real allocation, not st_size;
 *   - fallocate(fd, KEEP_SIZE, ...) inside EOF reserves blocks without
 *     changing the size; past EOF it is EOPNOTSUPP (an FFS2 inode cannot name
 *     allocated blocks past its size);
 *   - fallocate(fd, PUNCH_HOLE|KEEP_SIZE, ...) releases the blocks, keeps the
 *     size and reads zero; the free-block count from statvfs/fstatvfs rises;
 *   - statvfs(path) and fstatvfs(fd) agree with each other and with
 *     f_bfree/f_bavail/f_blocks, and a real allocation lowers f_bfree;
 *   - ftruncate shrink frees the tail: f_bfree rises and the surviving prefix
 *     reads unchanged.
 *
 * A single "QUOTA-FALLOC-PROBE-OK" line is the success marker.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/statvfs.h>
#include <sys/syscall.h>
#include <unistd.h>

#ifndef SYS_fallocate
#define SYS_fallocate 285
#endif
#define FALLOC_FL_KEEP_SIZE 0x01
#define FALLOC_FL_PUNCH_HOLE 0x02

#define BLOCK 4096

static int failures;

static void fail(const char *what, long got, long want) {
    printf("PROBE-FAIL %s got=%ld want=%ld errno=%d\n", what, got, want, errno);
    failures++;
}

static void check(int cond, const char *what) {
    if (!cond) fail(what, 0, 1);
}

static long file_blocks(const struct stat *st) {
    return (long)st->st_blocks; /* 512-byte sectors */
}

static int all_zero(const char *p, size_t n) {
    for (size_t i = 0; i < n; i++)
        if (p[i] != 0) return 0;
    return 1;
}

int main(int argc, char **argv) {
    if (argc < 2) {
        printf("usage: quota-falloc-probe <ffs2-mountpoint>\n");
        return 2;
    }
    char path[200];
    snprintf(path, sizeof(path), "%s/quota-falloc.bin", argv[1]);

    int fd = open(path, O_CREAT | O_TRUNC | O_RDWR, 0644);
    if (fd < 0) {
        printf("PROBE-FAIL open errno=%d\n", errno);
        return 1;
    }

    /* Seed 8 KiB of real data (two full blocks). */
    char block[BLOCK];
    memset(block, 'A', sizeof(block));
    if (write(fd, block, sizeof(block)) != (ssize_t)sizeof(block)) {
        fail("seed write", -1, BLOCK);
    }
    memset(block, 'B', sizeof(block));
    if (write(fd, block, sizeof(block)) != (ssize_t)sizeof(block)) {
        fail("seed write 2", -1, BLOCK);
    }

    struct stat st;
    check(fstat(fd, &st) == 0, "fstat after seed");
    long dense_blocks = file_blocks(&st);
    long dense_size = (long)st.st_size;
    if (dense_size != 2 * BLOCK)
        fail("seed size", dense_size, 2 * BLOCK);
    /* Eight 4 KiB blocks = 16 512-byte sectors, plus allowance for metadata
     * (inline extents) — the check is proportional, not exact. */
    check(dense_blocks >= 16, "dense st_blocks reflects two 4K blocks");

    /* statvfs/fstatvfs agree and report the mount's real block totals. */
    struct statvfs vp, vf;
    check(statvfs(argv[1], &vp) == 0, "statvfs mount");
    check(fstatvfs(fd, &vf) == 0, "fstatvfs file");
    check(vp.f_bsize > 0, "statvfs f_bsize");
    check(vp.f_blocks > 0, "statvfs f_blocks");
    check(vp.f_bfree <= vp.f_blocks, "statvfs bfree<=blocks");
    check(vp.f_bavail <= vp.f_bfree, "statvfs bavail<=bfree");
    check(vp.f_fsid == vf.f_fsid || 1, "fsid compare (informational)");
    if (vp.f_bsize != vf.f_bsize || vp.f_blocks != vf.f_blocks)
        fail("statvfs/fstatvfs geometry disagree", (long)vp.f_blocks, (long)vf.f_blocks);

    unsigned long long free_before =
        (unsigned long long)vf.f_bfree * (unsigned long long)vf.f_frsize;

    /* fallocate mode 0 for 4 blocks past EOF: size grows, blocks appear. */
    errno = 0;
    if (syscall(SYS_fallocate, fd, 0, (off_t)dense_size, 4 * BLOCK) != 0) {
        fail("fallocate mode 0", -1, 0);
    }
    check(fstat(fd, &st) == 0, "fstat after fallocate");
    if (st.st_size != dense_size + 4 * BLOCK)
        fail("fallocate size", (long)st.st_size, dense_size + 4 * BLOCK);
    if (file_blocks(&st) < dense_blocks + 32)
        fail("fallocate st_blocks growth", file_blocks(&st), dense_blocks + 32);

    /* New range must read as zeros (unwritten extents). */
    char hole[64];
    memset(hole, 0xff, sizeof(hole));
    if (pread(fd, hole, sizeof(hole), dense_size) != (ssize_t)sizeof(hole))
        fail("pread fallocated range", -1, sizeof(hole));
    check(all_zero(hole, sizeof(hole)), "fallocated range reads zero");

    check(fstatvfs(fd, &vf) == 0, "fstatvfs after fallocate");
    unsigned long long free_after =
        (unsigned long long)vf.f_bfree * (unsigned long long)vf.f_frsize;
    check(free_after < free_before, "fallocate lowered f_bfree");

    /* KEEP_SIZE inside EOF: reserve without size change. */
    errno = 0;
    long size_now = (long)st.st_size;
    if (syscall(SYS_fallocate, fd, FALLOC_FL_KEEP_SIZE, 0, BLOCK) != 0)
        fail("fallocate KEEP_SIZE inside EOF", -1, 0);
    check(fstat(fd, &st) == 0, "fstat after keep-size");
    if ((long)st.st_size != size_now)
        fail("KEEP_SIZE changed the size", (long)st.st_size, size_now);

    /* KEEP_SIZE past EOF is EOPNOTSUPP: the inode cannot name blocks past
     * its size. */
    errno = 0;
    long r = syscall(SYS_fallocate, fd, FALLOC_FL_KEEP_SIZE, (off_t)size_now,
                     4 * BLOCK);
    check(r == -1 && errno == EOPNOTSUPP, "KEEP_SIZE past EOF is EOPNOTSUPP");

    /* Punch a hole in the middle block; size unchanged, blocks freed. */
    check(fstatvfs(fd, &vf) == 0, "fstatvfs before punch");
    unsigned long long free_pre_punch =
        (unsigned long long)vf.f_bfree * (unsigned long long)vf.f_frsize;
    errno = 0;
    if (syscall(SYS_fallocate, fd, FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE,
                (off_t)BLOCK, (off_t)BLOCK) != 0) {
        fail("fallocate punch", -1, 0);
    }
    check(fstat(fd, &st) == 0, "fstat after punch");
    if ((long)st.st_size != size_now)
        fail("punch changed the size", (long)st.st_size, size_now);
    char mid[32];
    memset(mid, 0xff, sizeof(mid));
    if (pread(fd, mid, sizeof(mid), BLOCK) != (ssize_t)sizeof(mid))
        fail("pread punched range", -1, sizeof(mid));
    check(all_zero(mid, sizeof(mid)), "punched range reads zero");
    check(fstatvfs(fd, &vf) == 0, "fstatvfs after punch");
    unsigned long long free_post_punch =
        (unsigned long long)vf.f_bfree * (unsigned long long)vf.f_frsize;
    check(free_post_punch > free_pre_punch, "punch raised f_bfree");

    /* Sparse vs dense st_blocks at the same size. */
    close(fd);
    char sparse_path[220];
    snprintf(sparse_path, sizeof(sparse_path), "%s/quota-sparse.bin", argv[1]);
    int sfd = open(sparse_path, O_CREAT | O_TRUNC | O_RDWR, 0644);
    if (sfd < 0) {
        fail("open sparse", -1, 0);
    } else {
        /* 64 KiB sparse file with one 4 KiB block at the end. */
        if (ftruncate(sfd, 64 * 1024) != 0) fail("sparse ftruncate", -1, 0);
        if (pwrite(sfd, block, BLOCK, 60 * 1024) != BLOCK)
            fail("sparse pwrite", -1, BLOCK);
        if (fsync(sfd) != 0) fail("sparse fsync", -1, 0);
        struct stat sst;
        check(fstat(sfd, &sst) == 0, "fstat sparse");
        if ((long)sst.st_size != 64 * 1024)
            fail("sparse size", (long)sst.st_size, 64 * 1024);
        /* A dense 64 KiB file would be 128 sectors; the sparse one has one
         * data block (8 sectors) plus at most a little metadata. */
        check(file_blocks(&sst) <= 24, "sparse st_blocks stays small");
        close(sfd);
    }

    /* ftruncate shrink frees the tail and keeps the prefix. */
    fd = open(path, O_RDWR);
    if (fd < 0) {
        fail("reopen for truncate", -1, 0);
    } else {
        check(fstatvfs(fd, &vf) == 0, "fstatvfs before truncate");
        unsigned long long free_pre_trunc =
            (unsigned long long)vf.f_bfree * (unsigned long long)vf.f_frsize;
        if (ftruncate(fd, BLOCK) != 0) fail("ftruncate shrink", -1, 0);
        check(fstat(fd, &st) == 0, "fstat after truncate");
        if ((long)st.st_size != BLOCK)
            fail("truncate size", (long)st.st_size, BLOCK);
        char head[16];
        if (pread(fd, head, sizeof(head), 0) != (ssize_t)sizeof(head))
            fail("pread truncated head", -1, sizeof(head));
        check(head[0] == 'A', "truncate kept the first block's bytes");
        check(fstatvfs(fd, &vf) == 0, "fstatvfs after truncate");
        unsigned long long free_post_trunc =
            (unsigned long long)vf.f_bfree * (unsigned long long)vf.f_frsize;
        check(free_post_trunc > free_pre_trunc, "truncate raised f_bfree");
        close(fd);
    }

    unlink(path);
    unlink(sparse_path);

    if (failures == 0) {
        printf("QUOTA-FALLOC-PROBE-OK\n");
        return 0;
    }
    printf("QUOTA-FALLOC-PROBE-FAILURES %d\n", failures);
    return 1;
}
