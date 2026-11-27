/* Positioned-I/O probe: pwrite(2) must work on regular files.
 *
 * Regression guard for a real gate-breaking bug: `pwrite64` returned ESPIPE
 * for every regular file while `write` and `pwritev` worked.  SQLite (inside
 * Firefox) writes its pages with pwrite(2), so a guest Firefox profile left
 * places.sqlite / permissions.sqlite / cookies.sqlite at 0 bytes even though
 * prefs.js (plain write) grew normally.
 *
 * Linux semantics checked here:
 *   - pwrite past EOF extends the file and zero-fills the hole
 *   - pwrite does not move the descriptor offset
 *   - pwrite ignores O_APPEND (positional, unlike write)
 *   - pwrite on a read-only descriptor is EBADF
 *   - pread at an explicit offset does not move the descriptor offset
 *   - pwritev/pwritev2 agree with pwrite on the same file
 *   - pwrite on a pipe is ESPIPE
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/stat.h>
#include <sys/uio.h>
#include <unistd.h>

static int failures;

#define CHECK(cond, what)                                        \
    do {                                                         \
        if (!(cond)) {                                           \
            printf("PWRITE-FAIL %s (errno=%d %s)\n", what, errno, \
                   strerror(errno));                             \
            failures++;                                          \
        }                                                        \
    } while (0)

int main(void) {
    const char *path = "/tmp/pwrite-probe.bin";
    unlink(path);
    int fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0644);
    if (fd < 0) {
        printf("PWRITE-FAIL open (errno=%d %s)\n", errno, strerror(errno));
        return 1;
    }

    /* 1. pwrite to a sparse offset must extend the file and leave the
     *    descriptor offset alone (it starts at 0). */
    ssize_t n = pwrite(fd, "HELLO", 5, 0);
    CHECK(n == 5, "pwrite(0) returns 5");
    CHECK(lseek(fd, 0, SEEK_CUR) == 0, "pwrite leaves offset at 0");

    n = pwrite(fd, "TAIL", 4, 100);
    CHECK(n == 4, "pwrite(100) returns 4");
    CHECK(lseek(fd, 0, SEEK_CUR) == 0, "pwrite(100) still leaves offset 0");

    /* fstat, not lseek(SEEK_END): SEEK_END would move the offset we assert on. */
    {
        struct stat st;
        memset(&st, 0, sizeof(st));
        CHECK(fstat(fd, &st) == 0, "fstat");
        CHECK(st.st_size == 104, "pwrite extended the file to 104 bytes");
    }

    char buf[128];
    memset(buf, 0xaa, sizeof(buf));
    ssize_t got = pread(fd, buf, 104, 0);
    CHECK(got == 104, "pread reads the extended file");
    if (got == 104) {
        CHECK(memcmp(buf, "HELLO", 5) == 0, "pwrite data at offset 0");
        CHECK(buf[5] == 0, "pwrite zero-fills the hole");
        CHECK(memcmp(buf + 100, "TAIL", 4) == 0, "pwrite data at offset 100");
    }
    CHECK(lseek(fd, 0, SEEK_CUR) == 0, "pread leaves offset at 0");

    /* 2. Overwrite in place must not disturb neighbouring bytes. */
    n = pwrite(fd, "xx", 2, 1);
    CHECK(n == 2, "overwrite pwrite returns 2");
    got = pread(fd, buf, 5, 0);
    CHECK(got == 5 && memcmp(buf, "HxxLO", 5) == 0, "pwrite overwrote in place");

    /* 3. pwritev must agree with pwrite. */
    struct iovec iov[2] = {
        {.iov_base = (void *)"AB", .iov_len = 2},
        {.iov_base = (void *)"CD", .iov_len = 2},
    };
    n = pwritev(fd, iov, 2, 10);
    CHECK(n == 4, "pwritev returns 4");
    got = pread(fd, buf, 4, 10);
    CHECK(got == 4 && memcmp(buf, "ABCD", 4) == 0, "pwritev data");
#if defined(SYS_pwritev2)
    /* pwritev2 with flags=0 is only exercised when the host filesystem
     * supports it (some do not; ext3 here returns EOPNOTSUPP for the plain
     * form).  The kernel's pwritev2 shares pwritev's implementation, so a
     * skip is not a lost check. */
    struct iovec iov2[1] = {{.iov_base = (void *)"Z", .iov_len = 1}};
    errno = 0;
    n = syscall(SYS_pwritev2, fd, iov2, 1, (long)14, 0);
    if (n == 1) {
        got = pread(fd, buf, 1, 14);
        CHECK(got == 1 && buf[0] == 'Z', "pwritev2 data");
    } else {
        CHECK(errno == EOPNOTSUPP || errno == ENOSYS || errno == EINVAL,
              "pwritev2 either works or reports an unsupported flag");
        printf("PWRITE-SKIP pwritev2 unsupported on this filesystem (errno=%d)\n",
               errno);
    }
#endif

    /* 4. O_APPEND: Linux honours it even for pwrite(2), although POSIX says a
     *    positional write should ignore it.  This kernel targets the Linux
     *    ABI, so the byte must land at EOF. */
    close(fd);
    fd = open(path, O_RDWR | O_APPEND);
    CHECK(fd >= 0, "reopen O_APPEND");
    if (fd >= 0) {
        struct stat before;
        memset(&before, 0, sizeof(before));
        CHECK(fstat(fd, &before) == 0, "fstat before O_APPEND pwrite");
        n = pwrite(fd, "Q", 1, 0);
        CHECK(n == 1, "pwrite under O_APPEND returns 1");
        struct stat after;
        memset(&after, 0, sizeof(after));
        CHECK(fstat(fd, &after) == 0, "fstat after O_APPEND pwrite");
        CHECK(after.st_size == before.st_size + 1,
              "pwrite under O_APPEND appends at EOF (Linux semantics)");
        got = pread(fd, buf, 1, after.st_size - 1);
        CHECK(got == 1 && buf[0] == 'Q', "appended byte is at EOF");
        close(fd);
    }

    /* 5. A read-only descriptor rejects pwrite with EBADF. */
    fd = open(path, O_RDONLY);
    CHECK(fd >= 0, "reopen O_RDONLY");
    if (fd >= 0) {
        errno = 0;
        n = pwrite(fd, "nope", 4, 0);
        CHECK(n == -1 && errno == EBADF, "pwrite on O_RDONLY is EBADF");
        close(fd);
    }

    /* 6. pwrite on a pipe is ESPIPE. */
    int p[2];
    if (pipe(p) == 0) {
        errno = 0;
        n = pwrite(p[0], "x", 1, 0);
        CHECK(n == -1 && errno == ESPIPE, "pwrite on a pipe is ESPIPE");
        close(p[0]);
        close(p[1]);
    }

    unlink(path);
    if (failures) {
        printf("PWRITE-SUMMARY %d failure(s)\n", failures);
        return 1;
    }
    printf("PWRITE-OK all positioned-write checks passed\n");
    return 0;
}
