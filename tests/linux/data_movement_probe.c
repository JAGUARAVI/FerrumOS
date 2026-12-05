/*
 * FerrumOS Linux data-movement probe.
 *
 * Exercises real bytes and errno values, not markers:
 *   process_vm_readv/writev across fork, partial remote ranges and EPERM,
 *   splice/tee across pipes, EFS2 files and memfds,
 *   copy_file_range with explicit/null offsets, EOF and overlap checks,
 *   fallocate mode 0 / PUNCH_HOLE|KEEP_SIZE / ZERO_RANGE / COLLAPSE_RANGE,
 *   sendfile to pipes and AF_UNIX sockets with offsets and partial counts.
 *
 * Raw syscall numbers are used so the probe proves the kernel entry points,
 * not a host libc fallback.  The binary is static and runs as a Linux ELF
 * under FerrumOS.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef SYS_splice
#define SYS_splice 275
#endif
#ifndef SYS_tee
#define SYS_tee 276
#endif
#ifndef SYS_fallocate
#define SYS_fallocate 285
#endif
#ifndef SYS_process_vm_readv
#define SYS_process_vm_readv 310
#endif
#ifndef SYS_process_vm_writev
#define SYS_process_vm_writev 311
#endif
#ifndef SYS_copy_file_range
#define SYS_copy_file_range 326
#endif

#define FALLOC_FL_KEEP_SIZE      0x01
#define FALLOC_FL_PUNCH_HOLE     0x02
#define FALLOC_FL_COLLAPSE_RANGE 0x08
#define FALLOC_FL_ZERO_RANGE     0x10
#define FALLOC_FL_INSERT_RANGE   0x20

#ifndef SPLICE_F_NONBLOCK
#define SPLICE_F_NONBLOCK 0x2
#endif

static int failures;
static char test_dir[96] = "/disk";

static void fail(const char *what, long got, long want, int err)
{
    printf("DM-FAIL %s got=%ld want=%ld errno=%d (%s)\n",
           what, got, want, err, strerror(err));
    failures++;
}

#define CHECK(cond, what)                                                      \
    do {                                                                       \
        if (!(cond)) {                                                         \
            fail(what, (long)(cond), 1, errno);                                \
        }                                                                      \
    } while (0)

#define CHECK_RET(expr, want, what)                                            \
    do {                                                                       \
        errno = 0;                                                             \
        long _r = (long)(expr);                                                \
        if (_r != (long)(want)) {                                              \
            fail(what, _r, (long)(want), errno);                               \
        }                                                                      \
    } while (0)

#define CHECK_ERR(expr, want, what)                                            \
    do {                                                                       \
        errno = 0;                                                             \
        long _r = (long)(expr);                                                \
        if (_r != -1 || errno != (want)) {                                     \
            fail(what, _r, -1, errno);                                         \
            if (errno != (want))                                               \
                printf("DM-WANTERR %s want=%d\n", what, (want));               \
        }                                                                      \
    } while (0)

static int write_all(int fd, const void *buf, size_t len)
{
    const char *p = buf;
    while (len) {
        ssize_t n = write(fd, p, len);
        if (n <= 0)
            return -1;
        p += n;
        len -= (size_t)n;
    }
    return 0;
}

static int read_exact(int fd, void *buf, size_t len)
{
    char *p = buf;
    while (len) {
        ssize_t n = read(fd, p, len);
        if (n <= 0)
            return -1;
        p += n;
        len -= (size_t)n;
    }
    return 0;
}

static int make_file(const char *path, const void *data, size_t len)
{
    int fd = open(path, O_CREAT | O_TRUNC | O_RDWR, 0600);
    if (fd < 0)
        return -1;
    if (len && write_all(fd, data, len) != 0) {
        close(fd);
        return -1;
    }
    return fd;
}

static void test_sendfile(void)
{
    const char *path = "/tmp/dm-sendfile";
    int fd = make_file(path, "abcdefghij", 10);
    if (fd < 0) {
        fail("sendfile create", -1, 0, errno);
        return;
    }
    int p[2];
    CHECK_RET(pipe(p), 0, "sendfile pipe");
    off_t off = 2;
    errno = 0;
    long n = syscall(SYS_sendfile, p[1], fd, &off, 5);
    CHECK_RET(n, 5, "sendfile file->pipe count");
    CHECK(off == 7, "sendfile explicit offset updated");
    char buf[16];
    memset(buf, 0, sizeof(buf));
    CHECK_RET(read_exact(p[0], buf, 5), 0, "sendfile pipe payload read");
    CHECK(memcmp(buf, "cdefg", 5) == 0, "sendfile pipe payload bytes");

    int sv[2];
    CHECK_RET(socketpair(AF_UNIX, SOCK_STREAM, 0, sv), 0, "sendfile socketpair");
    CHECK_RET(lseek(fd, 0, SEEK_SET), 0, "sendfile rewind");
    errno = 0;
    n = syscall(SYS_sendfile, sv[0], fd, NULL, 4);
    CHECK_RET(n, 4, "sendfile file->socket count");
    memset(buf, 0, sizeof(buf));
    CHECK_RET(read_exact(sv[1], buf, 4), 0, "sendfile socket payload read");
    CHECK(memcmp(buf, "abcd", 4) == 0, "sendfile socket payload bytes");
    CHECK_RET(lseek(fd, 0, SEEK_CUR), 4, "sendfile null offset advanced");

    off_t eof_off = 8;
    errno = 0;
    n = syscall(SYS_sendfile, p[1], fd, &eof_off, 100);
    CHECK_RET(n, 2, "sendfile EOF short count");
    CHECK(eof_off == 10, "sendfile EOF offset");
    memset(buf, 0, sizeof(buf));
    CHECK_RET(read_exact(p[0], buf, 2), 0, "sendfile EOF payload read");
    CHECK(memcmp(buf, "ij", 2) == 0, "sendfile EOF payload bytes");

    off_t same = 0;
    CHECK_ERR(syscall(SYS_sendfile, fd, fd, &same, 1), EINVAL,
              "sendfile same fd EINVAL");

    /* memfd destination and O_APPEND destination refusal. */
    int mfd = (int)syscall(SYS_memfd_create, "dm-sendfile", 0);
    if (mfd < 0) {
        fail("sendfile memfd_create", -1, 0, errno);
    } else {
        off_t moff = 0;
        errno = 0;
        n = syscall(SYS_sendfile, mfd, fd, &moff, 6);
        CHECK_RET(n, 6, "sendfile file->memfd count");
        CHECK(moff == 6, "sendfile memfd offset");
        memset(buf, 0, sizeof(buf));
        CHECK_RET(pread(mfd, buf, 6, 0), 6, "sendfile memfd payload read");
        CHECK(memcmp(buf, "abcdef", 6) == 0, "sendfile memfd payload bytes");
        close(mfd);
    }
    int afd = open("/tmp/dm-sendfile-append", O_CREAT | O_TRUNC | O_WRONLY |
                   O_APPEND, 0600);
    if (afd < 0) {
        fail("sendfile append open", -1, 0, errno);
    } else {
        CHECK_ERR(syscall(SYS_sendfile, afd, fd, NULL, 1), EINVAL,
                  "sendfile O_APPEND output EINVAL");
        close(afd);
        unlink("/tmp/dm-sendfile-append");
    }

    /* A non-blocking pipe with three free bytes accepts a short count and
       advances the input offset by exactly those bytes. */
    int np[2];
    CHECK_RET(pipe(np), 0, "sendfile partial pipe");
    (void)fcntl(np[1], F_SETFL, O_NONBLOCK);
    char filler[4093];
    memset(filler, 'Q', sizeof(filler));
    CHECK_RET(write_all(np[1], filler, sizeof(filler)), 0,
              "sendfile partial pipe fill");
    off_t poff = 0;
    CHECK_RET(lseek(fd, 0, SEEK_SET), 0, "sendfile partial rewind");
    errno = 0;
    n = syscall(SYS_sendfile, np[1], fd, &poff, 10);
    CHECK_RET(n, 3, "sendfile partial pipe count");
    CHECK(poff == 3, "sendfile partial pipe offset");
    char drain[4096];
    memset(drain, 0, sizeof(drain));
    CHECK_RET(read_exact(np[0], drain, sizeof(drain)), 0,
              "sendfile partial pipe drain");
    int filler_ok = 1;
    for (int i = 0; i < 4093; i++)
        if (drain[i] != 'Q')
            filler_ok = 0;
    CHECK(filler_ok, "sendfile partial pipe filler intact");
    CHECK(memcmp(drain + 4093, "abc", 3) == 0,
          "sendfile partial pipe tail bytes");
    close(np[0]);
    close(np[1]);

    close(sv[0]);
    close(sv[1]);
    close(p[0]);
    close(p[1]);
    close(fd);
    unlink(path);
    printf("DM-SENDFILE-OK\n");
}

static void test_splice(void)
{
    const char *path = "/tmp/dm-splice";
    int file = make_file(path, "HELLOWORLD", 10);
    if (file < 0) {
        fail("splice create", -1, 0, errno);
        return;
    }
    int p[2];
    CHECK_RET(pipe(p), 0, "splice pipe");
    CHECK_RET(write_all(p[1], "HELLOWORLD", 10), 0, "splice pipe fill");
    off_t out_off = 0;
    errno = 0;
    long n = syscall(SYS_splice, p[0], NULL, file, &out_off, 5, 0);
    CHECK_RET(n, 5, "splice pipe->file count");
    CHECK(out_off == 5, "splice out offset updated");
    char buf[16];
    memset(buf, 0, sizeof(buf));
    CHECK_RET(pread(file, buf, 5, 0), 5, "splice file payload read");
    CHECK(memcmp(buf, "HELLO", 5) == 0, "splice file payload bytes");
    memset(buf, 0, sizeof(buf));
    CHECK_RET(read_exact(p[0], buf, 5), 0, "splice pipe remainder read");
    CHECK(memcmp(buf, "WORLD", 5) == 0, "splice pipe remainder bytes");

    off_t in_off = 0;
    errno = 0;
    n = syscall(SYS_splice, file, &in_off, p[1], NULL, 5, 0);
    CHECK_RET(n, 5, "splice file->pipe count");
    CHECK(in_off == 5, "splice in offset updated");
    memset(buf, 0, sizeof(buf));
    CHECK_RET(read_exact(p[0], buf, 5), 0, "splice file->pipe payload read");
    CHECK(memcmp(buf, "HELLO", 5) == 0, "splice file->pipe payload bytes");

    /* EOF short count. */
    off_t eof_off = 8;
    errno = 0;
    n = syscall(SYS_splice, file, &eof_off, p[1], NULL, 10, 0);
    CHECK_RET(n, 2, "splice EOF short count");
    CHECK(eof_off == 10, "splice EOF offset");
    memset(buf, 0, sizeof(buf));
    CHECK_RET(read_exact(p[0], buf, 2), 0, "splice EOF payload read");
    CHECK(memcmp(buf, "LD", 2) == 0, "splice EOF payload bytes");

    /* Pipe -> pipe and tee order preservation. */
    int a[2], b[2];
    CHECK_RET(pipe(a), 0, "splice pipe a");
    CHECK_RET(pipe(b), 0, "splice pipe b");
    CHECK_RET(write_all(a[1], "abcdef", 6), 0, "tee source fill");
    errno = 0;
    n = syscall(SYS_tee, a[0], b[1], 3, 0);
    CHECK_RET(n, 3, "tee count");
    memset(buf, 0, sizeof(buf));
    CHECK_RET(read_exact(b[0], buf, 3), 0, "tee dest read");
    CHECK(memcmp(buf, "abc", 3) == 0, "tee dest bytes");
    memset(buf, 0, sizeof(buf));
    CHECK_RET(read_exact(a[0], buf, 6), 0, "tee source still intact");
    CHECK(memcmp(buf, "abcdef", 6) == 0, "tee source order preserved");

    CHECK_RET(write_all(a[1], "xyz", 3), 0, "splice pipe2 fill");
    errno = 0;
    n = syscall(SYS_splice, a[0], NULL, b[1], NULL, 3, 0);
    CHECK_RET(n, 3, "splice pipe->pipe count");
    memset(buf, 0, sizeof(buf));
    CHECK_RET(read_exact(b[0], buf, 3), 0, "splice pipe->pipe payload read");
    CHECK(memcmp(buf, "xyz", 3) == 0, "splice pipe->pipe payload bytes");

    /* memfd destination. */
    int mfd = (int)syscall(SYS_memfd_create, "dm-splice", 0);
    if (mfd < 0) {
        fail("splice memfd_create", -1, 0, errno);
    } else {
        CHECK_RET(write_all(b[1], "memfd", 5), 0, "splice memfd pipe fill");
        off_t moff = 0;
        errno = 0;
        n = syscall(SYS_splice, b[0], NULL, mfd, &moff, 5, 0);
        CHECK_RET(n, 5, "splice pipe->memfd count");
        CHECK(moff == 5, "splice memfd offset");
        memset(buf, 0, sizeof(buf));
        CHECK_RET(pread(mfd, buf, 5, 0), 5, "splice memfd payload read");
        CHECK(memcmp(buf, "memfd", 5) == 0, "splice memfd payload bytes");
        close(mfd);
    }

    /* Socket endpoints: pipe -> AF_UNIX stream and stream -> pipe. */
    int sv[2];
    CHECK_RET(socketpair(AF_UNIX, SOCK_STREAM, 0, sv), 0,
              "splice socketpair");
    CHECK_RET(write_all(p[1], "SOCK", 4), 0, "splice socket pipe fill");
    errno = 0;
    n = syscall(SYS_splice, p[0], NULL, sv[0], NULL, 4, 0);
    CHECK_RET(n, 4, "splice pipe->socket count");
    memset(buf, 0, sizeof(buf));
    CHECK_RET(read_exact(sv[1], buf, 4), 0, "splice socket payload read");
    CHECK(memcmp(buf, "SOCK", 4) == 0, "splice socket payload bytes");
    CHECK_RET(write_all(sv[0], "BACK", 4), 0, "splice socket send");
    errno = 0;
    n = syscall(SYS_splice, sv[1], NULL, p[1], NULL, 4, 0);
    CHECK_RET(n, 4, "splice socket->pipe count");
    memset(buf, 0, sizeof(buf));
    CHECK_RET(read_exact(p[0], buf, 4), 0, "splice socket->pipe payload read");
    CHECK(memcmp(buf, "BACK", 4) == 0, "splice socket->pipe payload bytes");
    close(sv[0]);
    close(sv[1]);

    /* An empty pipe with no writers is EOF, not EAGAIN. */
    int eofp[2];
    CHECK_RET(pipe(eofp), 0, "splice eof pipe");
    close(eofp[1]);
    off_t eof_out = 0;
    errno = 0;
    n = syscall(SYS_splice, eofp[0], NULL, file, &eof_out, 10, 0);
    CHECK_RET(n, 0, "splice empty pipe EOF count");
    close(eofp[0]);

    /* Error cases. */
    off_t o1 = 0, o2 = 0;
    CHECK_ERR(syscall(SYS_splice, file, &o1, file, &o2, 1, 0), EINVAL,
              "splice same fd EINVAL");
    CHECK_ERR(syscall(SYS_splice, p[0], NULL, file, &out_off, 1, 0x100), EINVAL,
              "splice bad flags EINVAL");
    off_t pipe_off = 0;
    CHECK_ERR(syscall(SYS_splice, p[0], &pipe_off, file, &out_off, 1, 0), ESPIPE,
              "splice pipe offset ESPIPE");
    int other = open(path, O_RDWR);
    CHECK_ERR(syscall(SYS_splice, file, &o1, other, &o2, 1, 0), EINVAL,
              "splice neither pipe EINVAL");
    if (other >= 0)
        close(other);
    CHECK_ERR(syscall(SYS_tee, file, b[1], 1, 0), EINVAL,
              "tee non-pipe EINVAL");
    /* Re-fill the source pipe: the earlier splice/tee cases drained it, and
     * tee copies without consuming, so one fill covers the flag checks. */
    CHECK_RET(write(a[1], "T", 1), 1, "tee refill");
    /* tee accepts the defined splice hint bits (0x1..0x8); a 7.0 host
     * succeeds for SPLICE_F_MOVE and only undefined bits are EINVAL. */
    CHECK_RET(syscall(SYS_tee, a[0], b[1], 1, 1), 1,
              "tee MOVE flag accepted");
    CHECK_ERR(syscall(SYS_tee, a[0], b[1], 1, 0x10), EINVAL,
              "tee undefined flag EINVAL");
    /* Drain the single byte, then tee on an empty pipe with NONBLOCK is
     * EAGAIN (the EINVAL/EAGAIN split is the point of the check). */
    char drain;
    CHECK_RET(read(a[0], &drain, 1), 1, "tee drain");
    CHECK_ERR(syscall(SYS_tee, a[0], b[1], 1, SPLICE_F_NONBLOCK), EAGAIN,
              "tee NONBLOCK flag accepted");
    close(a[0]);
    close(a[1]);
    close(b[0]);
    close(b[1]);
    close(p[0]);
    close(p[1]);
    close(file);
    unlink(path);
    printf("DM-SPLICE-OK\n");
}

static void test_copy_file_range(void)
{
    char srcp[160], dstp[160];
    snprintf(srcp, sizeof(srcp), "%s/dm-cfr-src", test_dir);
    snprintf(dstp, sizeof(dstp), "%s/dm-cfr-dst", test_dir);
    int src = make_file(srcp, "0123456789", 10);
    int dst = make_file(dstp, "", 0);
    if (src < 0 || dst < 0) {
        fail("cfr create", -1, 0, errno);
        return;
    }
    off_t in_off = 2, out_off = 10;
    errno = 0;
    long n = syscall(SYS_copy_file_range, src, &in_off, dst, &out_off, 5, 0);
    CHECK_RET(n, 5, "cfr explicit count");
    CHECK(in_off == 7 && out_off == 15, "cfr explicit offsets");
    char buf[32];
    memset(buf, 0, sizeof(buf));
    CHECK_RET(pread(dst, buf, 5, 10), 5, "cfr dst payload read");
    CHECK(memcmp(buf, "23456", 5) == 0, "cfr dst payload bytes");
    memset(buf, 0xff, sizeof(buf));
    CHECK_RET(pread(dst, buf, 10, 0), 10, "cfr dst hole read");
    int zero = 1;
    for (int i = 0; i < 10; i++)
        if (buf[i] != 0)
            zero = 0;
    CHECK(zero, "cfr dst hole is zero");

    CHECK_RET(lseek(src, 1, SEEK_SET), 1, "cfr src lseek");
    CHECK_RET(lseek(dst, 0, SEEK_SET), 0, "cfr dst lseek");
    errno = 0;
    n = syscall(SYS_copy_file_range, src, NULL, dst, NULL, 3, 0);
    CHECK_RET(n, 3, "cfr null-offset count");
    CHECK_RET(lseek(src, 0, SEEK_CUR), 4, "cfr src offset advanced");
    CHECK_RET(lseek(dst, 0, SEEK_CUR), 3, "cfr dst offset advanced");
    memset(buf, 0, sizeof(buf));
    CHECK_RET(pread(dst, buf, 3, 0), 3, "cfr null payload read");
    CHECK(memcmp(buf, "123", 3) == 0, "cfr null payload bytes");

    off_t eof = 8;
    out_off = 0;
    errno = 0;
    n = syscall(SYS_copy_file_range, src, &eof, dst, &out_off, 100, 0);
    CHECK_RET(n, 2, "cfr EOF short count");
    CHECK(eof == 10 && out_off == 2, "cfr EOF offsets");

    off_t ov_in = 0, ov_out = 2;
    CHECK_ERR(syscall(SYS_copy_file_range, dst, &ov_in, dst, &ov_out, 5, 0),
              EINVAL, "cfr same-file overlap EINVAL");
    in_off = 0;
    out_off = 0;
    CHECK_ERR(syscall(SYS_copy_file_range, src, &in_off, dst, &out_off, 1, 1),
              EINVAL, "cfr bad flags EINVAL");
    int p[2];
    CHECK_RET(pipe(p), 0, "cfr pipe");
    CHECK_ERR(syscall(SYS_copy_file_range, p[0], NULL, dst, &out_off, 1, 0),
              EINVAL, "cfr pipe input EINVAL");
    close(p[0]);
    close(p[1]);

    /* Same file, non-overlapping ranges are legal. */
    off_t self_in = 0, self_out = 100;
    errno = 0;
    n = syscall(SYS_copy_file_range, dst, &self_in, dst, &self_out, 2, 0);
    CHECK_RET(n, 2, "cfr same-file nonoverlap count");
    CHECK(self_in == 2 && self_out == 102, "cfr same-file offsets");
    memset(buf, 0, sizeof(buf));
    CHECK_RET(pread(dst, buf, 2, 100), 2, "cfr same-file payload read");
    CHECK(memcmp(buf, "89", 2) == 0, "cfr same-file payload bytes");

    /* Access-mode and O_APPEND refusals. */
    int ro = open(dstp, O_RDONLY);
    if (ro >= 0) {
        CHECK_ERR(syscall(SYS_copy_file_range, src, NULL, ro, NULL, 1, 0),
                  EBADF, "cfr read-only dst EBADF");
        close(ro);
    }
    int adst = open(dstp, O_WRONLY | O_APPEND);
    if (adst >= 0) {
        off_t ai = 0;
        CHECK_ERR(syscall(SYS_copy_file_range, src, &ai, adst, NULL, 1, 0),
                  EINVAL, "cfr O_APPEND dst EINVAL");
        close(adst);
    }

    /* memfd source and destination, explicit offsets and overlap. */
    int ms = (int)syscall(SYS_memfd_create, "cfr-src", 0);
    int md = (int)syscall(SYS_memfd_create, "cfr-dst", 0);
    if (ms < 0 || md < 0) {
        fail("cfr memfd_create", -1, 0, errno);
    } else {
        CHECK_RET(write_all(ms, "MEMCPY", 6), 0, "cfr memfd fill");
        off_t mi = 0, mo = 4096;
        errno = 0;
        n = syscall(SYS_copy_file_range, ms, &mi, md, &mo, 6, 0);
        CHECK_RET(n, 6, "cfr memfd count");
        CHECK(mi == 6 && mo == 4102, "cfr memfd offsets");
        memset(buf, 0, sizeof(buf));
        CHECK_RET(pread(md, buf, 6, 4096), 6, "cfr memfd payload read");
        CHECK(memcmp(buf, "MEMCPY", 6) == 0, "cfr memfd payload bytes");
        CHECK_ERR(syscall(SYS_copy_file_range, md, &mo, md, &mo, 1, 0),
                  EINVAL, "cfr memfd overlap EINVAL");
        (void)fcntl(md, F_SETFL, O_APPEND);
        mi = 0;
        CHECK_ERR(syscall(SYS_copy_file_range, ms, &mi, md, &mo, 1, 0),
                  EINVAL, "cfr memfd O_APPEND EINVAL");
        close(ms);
        close(md);
    }
    close(src);
    close(dst);
    unlink(srcp);
    unlink(dstp);
    printf("DM-COPY-RANGE-OK\n");
}

static int all_zero(const char *p, size_t n)
{
    for (size_t i = 0; i < n; i++)
        if (p[i] != 0)
            return 0;
    return 1;
}

static int all_byte(const char *p, size_t n, char c)
{
    for (size_t i = 0; i < n; i++)
        if (p[i] != c)
            return 0;
    return 1;
}

static void test_fallocate(void)
{
    char path[160];
    snprintf(path, sizeof(path), "%s/dm-fallocate", test_dir);
    int fd = make_file(path, "ABCDEFGH", 8);
    if (fd < 0) {
        fail("fallocate create", -1, 0, errno);
        return;
    }
    errno = 0;
    CHECK_RET(syscall(SYS_fallocate, fd, 0, 0, 8192), 0, "fallocate grow");
    struct stat st;
    CHECK_RET(fstat(fd, &st), 0, "fallocate fstat");
    CHECK(st.st_size == 8192, "fallocate grow size");
    char buf[4096];
    memset(buf, 0xff, sizeof(buf));
    CHECK_RET(pread(fd, buf, 8, 0), 8, "fallocate prefix read");
    CHECK(memcmp(buf, "ABCDEFGH", 8) == 0, "fallocate prefix preserved");
    memset(buf, 0xff, sizeof(buf));
    CHECK_RET(pread(fd, buf, 16, 8), 16, "fallocate hole read");
    CHECK(all_zero(buf, 16), "fallocate hole is zero");
    errno = 0;
    CHECK_RET(syscall(SYS_fallocate, fd, FALLOC_FL_KEEP_SIZE, 0, 4096), 0,
              "fallocate keep-size within EOF");

    errno = 0;
    CHECK_RET(syscall(SYS_fallocate, fd,
                      FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE,
                      4096, 4096), 0, "fallocate punch");
    CHECK_RET(fstat(fd, &st), 0, "fallocate punch fstat");
    CHECK(st.st_size == 8192, "fallocate punch keeps size");
    memset(buf, 0xff, sizeof(buf));
    CHECK_RET(pread(fd, buf, 16, 4096), 16, "fallocate punch read");
    CHECK(all_zero(buf, 16), "fallocate punch zeroed");

    const char *zz = "ZZZZ";
    CHECK_RET(lseek(fd, 4096, SEEK_SET), 4096, "fallocate rewrite seek");
    CHECK_RET(write(fd, zz, 4), 4, "fallocate rewrite");
    errno = 0;
    CHECK_RET(syscall(SYS_fallocate, fd, FALLOC_FL_ZERO_RANGE, 4096, 2048),
              0, "fallocate zero range");
    memset(buf, 0xff, sizeof(buf));
    CHECK_RET(pread(fd, buf, 8, 4096), 8, "fallocate zero-range read");
    CHECK(all_zero(buf, 8), "fallocate zero-range bytes");

    errno = 0;
    CHECK_RET(syscall(SYS_fallocate, fd, FALLOC_FL_ZERO_RANGE, 8192, 4096),
              0, "fallocate zero extend");
    CHECK_RET(fstat(fd, &st), 0, "fallocate zero extend fstat");
    CHECK(st.st_size == 12288, "fallocate zero extend size");
    memset(buf, 0xff, sizeof(buf));
    CHECK_RET(pread(fd, buf, 16, 12000), 16, "fallocate zero extend read");
    CHECK(all_zero(buf, 16), "fallocate zero extend bytes");
    close(fd);
    unlink(path);

    /* COLLAPSE_RANGE removes a whole block and shifts the tail left. */
    fd = open(path, O_CREAT | O_TRUNC | O_RDWR, 0600);
    if (fd < 0) {
        fail("fallocate collapse create", -1, 0, errno);
        return;
    }
    char block[4096];
    memset(block, 'A', sizeof(block));
    CHECK_RET(write(fd, block, sizeof(block)), 4096, "collapse block A");
    memset(block, 'B', sizeof(block));
    CHECK_RET(write(fd, block, sizeof(block)), 4096, "collapse block B");
    memset(block, 'C', sizeof(block));
    CHECK_RET(write(fd, block, sizeof(block)), 4096, "collapse block C");
    errno = 0;
    CHECK_RET(syscall(SYS_fallocate, fd, FALLOC_FL_COLLAPSE_RANGE, 4096, 4096),
              0, "fallocate collapse");
    CHECK_RET(fstat(fd, &st), 0, "fallocate collapse fstat");
    CHECK(st.st_size == 8192, "fallocate collapse size");
    memset(buf, 0xff, sizeof(buf));
    CHECK_RET(pread(fd, buf, 4096, 0), 4096, "collapse first block read");
    CHECK(all_byte(buf, 4096, 'A'), "collapse first block A");
    memset(buf, 0xff, sizeof(buf));
    CHECK_RET(pread(fd, buf, 4096, 4096), 4096, "collapse second block read");
    CHECK(all_byte(buf, 4096, 'C'), "collapse second block C");
    close(fd);
    unlink(path);

    /* Honest unsupported modes and argument errors. */
    fd = open(path, O_CREAT | O_TRUNC | O_RDWR, 0600);
    if (fd >= 0) {
        CHECK_ERR(syscall(SYS_fallocate, fd, FALLOC_FL_PUNCH_HOLE, 0, 4096),
                  EINVAL, "fallocate punch without keep EINVAL");
        CHECK_ERR(syscall(SYS_fallocate, fd, FALLOC_FL_KEEP_SIZE, 0, 4096),
                  EOPNOTSUPP, "fallocate keep-size EOPNOTSUPP");
        CHECK_ERR(syscall(SYS_fallocate, fd, FALLOC_FL_INSERT_RANGE, 0, 4096),
                  EOPNOTSUPP, "fallocate insert EOPNOTSUPP");
        CHECK_ERR(syscall(SYS_fallocate, fd, FALLOC_FL_COLLAPSE_RANGE, 0, 0),
                  EINVAL, "fallocate zero length EINVAL");
        close(fd);
        fd = open(path, O_RDONLY);
        if (fd >= 0) {
            CHECK_ERR(syscall(SYS_fallocate, fd, 0, 0, 4096), EBADF,
                      "fallocate read-only EBADF");
            close(fd);
        }
        int fp[2];
        CHECK_RET(pipe(fp), 0, "fallocate pipe");
        CHECK_ERR(syscall(SYS_fallocate, fp[0], 0, 0, 4096), ESPIPE,
                  "fallocate pipe ESPIPE");
        close(fp[0]);
        close(fp[1]);
        unlink(path);
    }

    /* memfd fallocate: sparse grow, zero range and hole punch. */
    int mfd = (int)syscall(SYS_memfd_create, "dm-falloc", 0);
    if (mfd < 0) {
        fail("fallocate memfd_create", -1, 0, errno);
    } else {
        CHECK_RET(syscall(SYS_fallocate, mfd, 0, 0, 8192), 0,
                  "fallocate memfd grow");
        CHECK_RET(lseek(mfd, 0, SEEK_END), 8192, "fallocate memfd size");
        memset(buf, 0xff, sizeof(buf));
        CHECK_RET(pread(mfd, buf, 16, 0), 16, "fallocate memfd read");
        CHECK(all_zero(buf, 16), "fallocate memfd zeros");
        CHECK_RET(lseek(mfd, 0, SEEK_SET), 0, "fallocate memfd rewind");
        CHECK_RET(write(mfd, "WXYZ", 4), 4, "fallocate memfd write");
        memset(buf, 0, sizeof(buf));
        CHECK_RET(pread(mfd, buf, 4, 0), 4, "fallocate memfd write read");
        CHECK(memcmp(buf, "WXYZ", 4) == 0, "fallocate memfd write bytes");
        CHECK_RET(syscall(SYS_fallocate, mfd, FALLOC_FL_ZERO_RANGE, 0, 4), 0,
                  "fallocate memfd zero");
        memset(buf, 0xff, sizeof(buf));
        CHECK_RET(pread(mfd, buf, 4, 0), 4, "fallocate memfd zero read");
        CHECK(all_zero(buf, 4), "fallocate memfd zero bytes");
        CHECK_RET(lseek(mfd, 0, SEEK_END), 8192,
                  "fallocate memfd size after zero");
        CHECK_RET(lseek(mfd, 0, SEEK_SET), 0, "fallocate memfd punch rewind");
        CHECK_RET(write(mfd, "HOLE", 4), 4, "fallocate memfd punch write");
        CHECK_RET(syscall(SYS_fallocate, mfd,
                          FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE, 0, 4), 0,
                  "fallocate memfd punch");
        memset(buf, 0xff, sizeof(buf));
        CHECK_RET(pread(mfd, buf, 4, 0), 4, "fallocate memfd punch read");
        CHECK(all_zero(buf, 4), "fallocate memfd punch bytes");
        CHECK_RET(lseek(mfd, 0, SEEK_END), 8192,
                  "fallocate memfd punch keeps size");
        close(mfd);
    }
    printf("DM-FALLOCATE-OK\n");
}

static volatile char child_buf[64] = "child-secret";
static char perm_src[32] = "parent-only";

static void test_process_vm(void)
{
    char local[64];
    memset(local, 0, sizeof(local));
    struct iovec li = { local, 16 };
    struct iovec ri = { (void *)child_buf, 16 };
    char same[32] = "same-process";
    struct iovec sli = { local, 16 };
    struct iovec sri = { same, 16 };
    errno = 0;
    long n = syscall(SYS_process_vm_readv, getpid(), &sli, 1, &sri, 1, 0);
    CHECK_RET(n, 16, "pvm same-process read count");
    CHECK(memcmp(local, same, 16) == 0, "pvm same-process read bytes");
    char newdata[8] = "written";
    struct iovec wli = { newdata, 7 };
    struct iovec wri = { same, 7 };
    CHECK_RET(syscall(SYS_process_vm_writev, getpid(), &wli, 1, &wri, 1, 0),
              7, "pvm same-process write count");
    CHECK(memcmp(same, "written", 7) == 0, "pvm same-process write bytes");
    CHECK_ERR(syscall(SYS_process_vm_readv, getpid(), &sli, 1, &sri, 1, 1),
              EINVAL, "pvm flags EINVAL");
    CHECK_ERR(syscall(SYS_process_vm_readv, 0x7fffffff, &sli, 1, &sri, 1, 0),
              ESRCH, "pvm bad pid ESRCH");
    CHECK_ERR(syscall(SYS_process_vm_readv, -1, &sli, 1, &sri, 1, 0),
              EINVAL, "pvm negative pid EINVAL");
    CHECK_ERR(syscall(SYS_process_vm_readv, 0x7fffffff, (void *)8, 1, &sri, 1, 0),
              EFAULT, "pvm malformed local iovec EFAULT");
    struct iovec many[1] = { { local, 1 } };
    CHECK_ERR(syscall(SYS_process_vm_readv, getpid(), many, 1025, many, 1, 0),
              EINVAL, "pvm iovcnt EINVAL");
    CHECK_ERR(syscall(SYS_process_vm_readv, getpid(), &sli, 1, (void *)8, 1, 0),
              EFAULT, "pvm bad remote iovec EFAULT");

    int up[2], down[2], ap[2], rp[2];
    CHECK_RET(pipe(up), 0, "pvm up pipe");
    CHECK_RET(pipe(down), 0, "pvm down pipe");
    CHECK_RET(pipe(ap), 0, "pvm addr pipe");
    CHECK_RET(pipe(rp), 0, "pvm result pipe");
    errno = 0;
    pid_t child = fork();
    if (child < 0) {
        fail("pvm fork", -1, 0, errno);
        return;
    }
    if (child == 0) {
        char *map = mmap(NULL, 8192, PROT_READ | PROT_WRITE,
                         MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (map != MAP_FAILED) {
            memset(map, 'P', 4096);
            munmap(map + 4096, 4096);
        }
        uint64_t addr = (uint64_t)(uintptr_t)map;
        (void)!write(ap[1], &addr, sizeof(addr));
        (void)!write(up[1], "R", 1);
        char go = 0;
        if (read(down[0], &go, 1) != 1)
            _exit(2);
        char ok = 1;
        if (memcmp((const void *)child_buf, "parent-wrote", 12) != 0)
            ok = 0;
        if (memcmp(map, "QQQQQQQQ", 8) != 0)
            ok = 0;
        (void)!write(rp[1], &ok, 1);
        _exit(0);
    }
    uint64_t remote_map = 0;
    CHECK_RET(read_exact(ap[0], &remote_map, sizeof(remote_map)), 0,
              "pvm addr read");
    char sig = 0;
    CHECK_RET(read_exact(up[0], &sig, 1), 0, "pvm child ready");

    memset(local, 0, sizeof(local));
    struct iovec cli = { local, 16 };
    struct iovec cri = { (void *)child_buf, 16 };
    errno = 0;
    n = syscall(SYS_process_vm_readv, child, &cli, 1, &cri, 1, 0);
    CHECK_RET(n, 16, "pvm child read count");
    CHECK(memcmp(local, "child-secret", 12) == 0, "pvm child read bytes");

    char wdata[16] = "parent-wrote";
    struct iovec pwi = { wdata, 12 };
    struct iovec pwr = { (void *)child_buf, 12 };
    CHECK_RET(syscall(SYS_process_vm_writev, child, &pwi, 1, &pwr, 1, 0),
              12, "pvm child write count");

    /* One valid page followed by an unmapped page: partial count, not EFAULT. */
    char part[8192];
    memset(part, 0, sizeof(part));
    struct iovec pli = { part, 8192 };
    struct iovec pri = { (void *)(uintptr_t)remote_map, 8192 };
    errno = 0;
    n = syscall(SYS_process_vm_readv, child, &pli, 1, &pri, 1, 0);
    CHECK_RET(n, 4096, "pvm partial read count");
    CHECK(memcmp(part, "PPPPPPPP", 8) == 0, "pvm partial read bytes");

    /* One valid page followed by an unmapped page on the write side: the
       first page is written and the partial count is 4096. */
    char qpart[8192];
    memset(qpart, 'Q', sizeof(qpart));
    struct iovec qli = { qpart, 8192 };
    struct iovec qri = { (void *)(uintptr_t)remote_map, 8192 };
    errno = 0;
    n = syscall(SYS_process_vm_writev, child, &qli, 1, &qri, 1, 0);
    CHECK_RET(n, 4096, "pvm partial write count");

    CHECK_RET(write_all(down[1], "g", 1), 0, "pvm release child");
    char ok = 0;
    CHECK_RET(read_exact(rp[0], &ok, 1), 0, "pvm child result read");
    CHECK(ok == 1, "pvm child verified write");
    int st = 0;
    CHECK_RET(waitpid(child, &st, 0), child, "pvm wait");
    CHECK(WIFEXITED(st) && WEXITSTATUS(st) == 0, "pvm child exit");

    /* Non-root caller, root target: EPERM. */
    int pp[2], pr[2];
    CHECK_RET(pipe(pp), 0, "pvm perm pipe");
    CHECK_RET(pipe(pr), 0, "pvm perm result pipe");
    child = fork();
    if (child == 0) {
        if (setuid(12345) != 0)
            _exit(3);
        char l[16];
        struct iovec ll = { l, 16 };
        struct iovec rr = { perm_src, 16 };
        errno = 0;
        long r = syscall(SYS_process_vm_readv, getppid(), &ll, 1, &rr, 1, 0);
        char verdict = (r == -1 && errno == EPERM) ? 1 : 0;
        (void)!write(pr[1], &verdict, 1);
        _exit(0);
    }
    char verdict = 0;
    CHECK_RET(read_exact(pr[0], &verdict, 1), 0, "pvm perm result read");
    CHECK(verdict == 1, "pvm non-root -> root EPERM");
    CHECK_RET(waitpid(child, &st, 0), child, "pvm perm wait");
    close(up[0]); close(up[1]);
    close(down[0]); close(down[1]);
    close(ap[0]); close(ap[1]);
    close(rp[0]); close(rp[1]);
    close(pp[0]); close(pp[1]);
    close(pr[0]); close(pr[1]);
    (void)li; (void)ri;
    printf("DM-PROCESS-VM-OK\n");
}

int main(int argc, char **argv)
{
    if (argc > 1 && argv[1][0] != '\0')
        snprintf(test_dir, sizeof(test_dir), "%s", argv[1]);
    printf("DM-DIR %s\n", test_dir);
    test_sendfile();
    test_splice();
    test_copy_file_range();
    test_fallocate();
    test_process_vm();
    if (failures) {
        printf("DM-FAILED %d\n", failures);
        return 1;
    }
    printf("DM-OK\n");
    return 0;
}
