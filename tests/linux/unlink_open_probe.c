/* POSIX unlink-while-open and VFS node-reuse probe.
 *
 * An open descriptor must keep referring to the unlinked object even after
 * new files have been created (and may have reused VFS bookkeeping slots).
 * This is the K-10 regression: a stale fd must never read a replacement file.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

static int fail(const char *what) {
    printf("UNLINK-OPEN-FAIL %s errno=%d\n", what, errno);
    return 1;
}

int main(void) {
    const char *a = "/tmp/k10-a";
    const char *b = "/tmp/k10-b";
    char buf[16];

    unlink(a);
    unlink(b);

    int fa = open(a, O_RDWR | O_CREAT | O_TRUNC, 0644);
    if (fa < 0) return fail("create-a");
    if (write(fa, "AAAA", 4) != 4) return fail("write-a");
    if (unlink(a) != 0) return fail("unlink-a");

    /* Every new file can reuse a VFS node slot; the old fd must not follow. */
    int fb = open(b, O_RDWR | O_CREAT | O_TRUNC, 0644);
    if (fb < 0) return fail("create-b");
    if (write(fb, "BBBB", 4) != 4) return fail("write-b");
    if (lseek(fa, 0, SEEK_SET) != 0) return fail("seek-a");
    memset(buf, 0, sizeof(buf));
    if (read(fa, buf, 4) != 4) return fail("read-a");
    if (memcmp(buf, "AAAA", 4) != 0) return fail("stale-fd-content");

    struct stat st;
    if (fstat(fa, &st) != 0) return fail("fstat-a");
    if (st.st_size != 4) return fail("stale-fd-size");

    if (lseek(fb, 0, SEEK_SET) != 0) return fail("seek-b");
    memset(buf, 0, sizeof(buf));
    if (read(fb, buf, 4) != 4) return fail("read-b");
    if (memcmp(buf, "BBBB", 4) != 0) return fail("b-content");

    /* The unlinked name must be gone even while its description is open. */
    if (open(a, O_RDONLY) >= 0) return fail("unlinked-name-visible");
    if (errno != ENOENT) return fail("unlinked-name-errno");

    /* Writing through the surviving description must not touch b. */
    if (write(fa, "ZZZZ", 4) != 4) return fail("write-a-after");
    memset(buf, 0, sizeof(buf));
    if (pread(fb, buf, 4, 0) != 4) return fail("pread-b");
    if (memcmp(buf, "BBBB", 4) != 0) return fail("b-clobbered");

    close(fa);
    close(fb);
    unlink(b);

    /* After the last close the deferred node is reclaimed and the name can be
     * created fresh without inheriting old state. */
    int fc = open(a, O_RDWR | O_CREAT | O_TRUNC, 0644);
    if (fc < 0) return fail("recreate-a");
    if (fstat(fc, &st) != 0) return fail("fstat-c");
    if (st.st_size != 0) return fail("recreate-size");
    close(fc);
    unlink(a);

    printf("UNLINK-OPEN-OK\n");
    return 0;
}
