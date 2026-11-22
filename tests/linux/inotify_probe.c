/* Linux inotify probe: directory watch, create/modify/move/delete, file
 * watch and IN_IGNORED on rm_watch. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdio.h>
#include <string.h>
#include <sys/inotify.h>
#include <sys/stat.h>
#include <unistd.h>

static unsigned seen;
#define S_CREATE   (1u << 0)
#define S_MODIFY   (1u << 1)
#define S_FROM     (1u << 2)
#define S_TO       (1u << 3)
#define S_DELETE   (1u << 4)
#define S_IGNORED  (1u << 5)
#define S_FILE_MOD (1u << 6)

#define WANT_DIR (S_CREATE | S_MODIFY | S_FROM | S_TO | S_DELETE)

static int fail(const char *what) {
    printf("INOTIFY-FAIL %s errno=%d\n", what, errno);
    return 1;
}

static int drain(int fd) {
    char buf[4096] __attribute__((aligned(__alignof__(struct inotify_event))));
    ssize_t n = read(fd, buf, sizeof(buf));
    if (n < 0) {
        if (errno == EAGAIN) return 0;
        return -1;
    }
    for (char *p = buf; p < buf + n;) {
        struct inotify_event *ev = (struct inotify_event *)p;
        if (ev->mask & IN_CREATE) seen |= S_CREATE;
        if (ev->mask & IN_MODIFY) {
            if (ev->len == 0) seen |= S_FILE_MOD;
            else seen |= S_MODIFY;
        }
        if (ev->mask & IN_MOVED_FROM) seen |= S_FROM;
        if (ev->mask & IN_MOVED_TO) seen |= S_TO;
        if (ev->mask & IN_DELETE) seen |= S_DELETE;
        if (ev->mask & IN_IGNORED) seen |= S_IGNORED;
        p += sizeof(struct inotify_event) + ev->len;
    }
    return 1;
}

static int wait_for(int fd, unsigned want, int ms) {
    for (int elapsed = 0; elapsed < ms; elapsed += 20) {
        struct pollfd p = { .fd = fd, .events = POLLIN };
        int pr = poll(&p, 1, 20);
        if (pr < 0) return fail("poll");
        if (pr > 0 && drain(fd) < 0) return fail("read");
        if ((seen & want) == want) return 0;
    }
    return 1;
}

int main(void) {
    mkdir("/tmp/inotest", 0755);
    unlink("/tmp/inotest/a");
    unlink("/tmp/inotest/b");
    unlink("/tmp/inotest/f");

    int fd = inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
    if (fd < 0) return fail("init1");
    int wd = inotify_add_watch(fd, "/tmp/inotest",
                               IN_CREATE | IN_MODIFY | IN_DELETE |
                               IN_MOVED_FROM | IN_MOVED_TO);
    if (wd < 0) return fail("add-watch-dir");

    int a = open("/tmp/inotest/a", O_CREAT | O_RDWR, 0644);
    if (a < 0) return fail("create-a");
    if (write(a, "x", 1) != 1) return fail("write-a");
    close(a);
    if (rename("/tmp/inotest/a", "/tmp/inotest/b") != 0) return fail("rename");
    if (unlink("/tmp/inotest/b") != 0) return fail("unlink-b");

    if (wait_for(fd, WANT_DIR, 2000) != 0) {
        printf("INOTIFY-MISSING seen=0x%x\n", seen);
        return fail("dir-events");
    }

    if (inotify_rm_watch(fd, wd) != 0) return fail("rm-watch");
    seen = 0;
    if (wait_for(fd, S_IGNORED, 1000) != 0) return fail("ignored");

    /* A watch on a file itself gets MODIFY with len == 0. */
    int f = open("/tmp/inotest/f", O_CREAT | O_RDWR, 0644);
    if (f < 0) return fail("create-f");
    int wd2 = inotify_add_watch(fd, "/tmp/inotest/f", IN_MODIFY);
    if (wd2 < 0) return fail("add-watch-file");
    if (write(f, "y", 1) != 1) return fail("write-f");
    close(f);
    seen = 0;
    if (wait_for(fd, S_FILE_MOD, 1000) != 0) return fail("file-modify");

    errno = 0;
    if (inotify_add_watch(fd, "/tmp/inotest", 0xdeadbeef) != -1 ||
        errno != EINVAL)
        return fail("bad-mask");
    errno = 0;
    if (inotify_add_watch(fd, "/tmp/no-such-inotify", IN_CREATE) != -1 ||
        errno != ENOENT)
        return fail("missing-path");

    close(fd);
    unlink("/tmp/inotest/f");
    rmdir("/tmp/inotest");
    printf("INOTIFY-OK\n");
    return 0;
}
