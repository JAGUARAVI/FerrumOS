/*
 * Fanotify notification-class probe for FerrumOS.
 *
 * Exercises the real, bounded fanotify implementation:
 *   - fanotify_init notification groups, flag validation, content-class
 *     refusal (no permission gate), FID report-mode refusal;
 *   - fanotify_mark inode, mount and FAN_EVENT_ON_CHILD marks, ignore masks,
 *     REMOVE/FLUSH, ONLYDIR and mask validation;
 *   - FAN_OPEN / FAN_ACCESS / FAN_MODIFY / FAN_CLOSE_WRITE / FAN_CLOSE_NOWRITE
 *     delivery with a valid event descriptor and the triggering tgid;
 *   - poll(2) readiness, non-blocking EAGAIN and the FAN_Q_OVERFLOW record.
 *
 * The probe is plain glibc + raw syscalls on purpose: the guest headers are
 * new enough, but the exact metadata record is part of what is being tested.
 *
 * It also passes on real Linux for the notification-class common subset, so
 * the checks are written against the Linux ABI rather than FerrumOS details.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/fanotify.h>
#include <poll.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>

#ifndef SYS_fanotify_init
#define SYS_fanotify_init 300
#endif
#ifndef SYS_fanotify_mark
#define SYS_fanotify_mark 301
#endif

#ifndef FAN_REPORT_TID
#define FAN_REPORT_TID 0x00000100
#endif
#ifndef FAN_REPORT_FID
#define FAN_REPORT_FID 0x00000200
#endif
#ifndef FAN_REPORT_MNT
#define FAN_REPORT_MNT 0x00004000
#endif
#ifndef FAN_MARK_EVICTABLE
#define FAN_MARK_EVICTABLE 0x00000200
#endif
#ifndef FAN_MARK_IGNORE
#define FAN_MARK_IGNORE 0x00000400
#endif
#ifndef FAN_MARK_IGNORE_SURV
#define FAN_MARK_IGNORE_SURV 0x00000800
#endif
#ifndef FAN_CREATE
#define FAN_CREATE 0x00000100
#endif
#ifndef FAN_OPEN_EXEC
#define FAN_OPEN_EXEC 0x00001000
#endif

#define PATH_A "/disk/fanotify-a.dat"
#define PATH_B "/disk/fanotify-b.dat"
#define DIR_MNT "/disk"

static int failures;
static long events_seen;

#define CHECK(cond, msg)                                                       \
    do {                                                                       \
        if (!(cond)) {                                                         \
            printf("FANOTIFY-FAIL %s (line %d)\n", (msg), __LINE__);           \
            failures++;                                                        \
        }                                                                      \
    } while (0)

static long fan_init(unsigned int flags, unsigned int event_flags) {
    errno = 0;
    return syscall(SYS_fanotify_init, flags, event_flags);
}

static long fan_mark(int fd, unsigned int flags, uint64_t mask, int dfd,
                     const char *path) {
    errno = 0;
    return syscall(SYS_fanotify_mark, fd, flags, mask, dfd, path);
}

static void expect_errno(const char *what, long r, int want) {
    if (r != -1 || errno != want) {
        printf("FANOTIFY-FAIL %s got=%ld errno=%d want %d\n", what, r, errno,
               want);
        failures++;
    }
}

static void make_file(const char *path) {
    int fd = open(path, O_CREAT | O_WRONLY | O_TRUNC, 0600);
    CHECK(fd >= 0, "create fixture");
    if (fd >= 0) {
        CHECK(write(fd, "fanotify-fixture\n", 17) == 17, "write fixture");
        close(fd);
    }
}

struct ev_state {
    unsigned char buf[8192];
    size_t len;
    size_t off;
};

/* Return 1 with one metadata record copied out, 0 on no data, -errno on a
 * malformed/IO error.  Handles Linux's ability to pack several records in one
 * read(2); FerrumOS returns one record per call. */
static int next_meta(int fd, struct ev_state *st,
                     struct fanotify_event_metadata *out) {
    if (st->off + sizeof(*out) > st->len) {
        ssize_t n;
        do {
            n = read(fd, st->buf, sizeof(st->buf));
        } while (n < 0 && errno == EINTR);
        if (n < 0) {
            return -errno;
        }
        if (n == 0) {
            return 0;
        }
        st->len = (size_t)n;
        st->off = 0;
    }
    if (st->off + sizeof(*out) > st->len) {
        return -EIO;
    }
    memcpy(out, st->buf + st->off, sizeof(*out));
    if (out->event_len < sizeof(*out) ||
        st->off + out->event_len > st->len) {
        return -EIO;
    }
    st->off += out->event_len;
    return 1;
}

/* Drain buffered records without asserting on their contents. */
static void discard_buffered(struct ev_state *st) {
    st->off = st->len;
}

static void expect_no_event(int fd, struct ev_state *st, const char *what) {
    struct fanotify_event_metadata md;
    if (st->off < st->len) {
        printf("FANOTIFY-FAIL %s: buffered event not consumed\n", what);
        failures++;
        discard_buffered(st);
        return;
    }
    int r = next_meta(fd, st, &md);
    if (r != -EAGAIN) {
        printf("FANOTIFY-FAIL %s: read=%d errno=%d want EAGAIN\n", what, r,
               errno);
        failures++;
        if (r == 1) {
            if (md.fd >= 0) {
                close(md.fd);
            }
        }
    }
}

static void expect_event(int fd, struct ev_state *st, uint32_t want_mask,
                         ino_t want_ino, const char *what) {
    struct fanotify_event_metadata md;
    int r;
    do {
        r = next_meta(fd, st, &md);
    } while (r == 0);
    if (r != 1) {
        printf("FANOTIFY-FAIL %s: no event (r=%d errno=%d)\n", what, r, errno);
        failures++;
        return;
    }
    events_seen++;
    if (md.vers != 3 || md.metadata_len != 24 || md.event_len != 24) {
        printf("FANOTIFY-FAIL %s: metadata vers=%u len=%u evlen=%u\n", what,
               md.vers, md.metadata_len, md.event_len);
        failures++;
    }
    if (md.mask != want_mask) {
        printf("FANOTIFY-FAIL %s: mask=0x%llx want 0x%x\n", what,
               (unsigned long long)md.mask, want_mask);
        failures++;
    }
    if (md.pid != (int)getpid()) {
        printf("FANOTIFY-FAIL %s: pid=%d want %d\n", what, md.pid,
               (int)getpid());
        failures++;
    }
    if (md.fd < 0) {
        printf("FANOTIFY-FAIL %s: fd=%d\n", what, md.fd);
        failures++;
        return;
    }
    struct stat sst;
    if (fstat(md.fd, &sst) != 0 || sst.st_ino != want_ino) {
        printf("FANOTIFY-FAIL %s: event fd does not name the watched inode\n",
               what);
        failures++;
    }
    close(md.fd);
}

static void test_metadata_file(int fan, const char *path, ino_t ino) {
    struct ev_state st;
    int fd;

    memset(&st, 0, sizeof(st));
    CHECK(fan_mark(fan, FAN_MARK_ADD, FAN_OPEN | FAN_ACCESS | FAN_MODIFY |
                   FAN_CLOSE_WRITE | FAN_CLOSE_NOWRITE, AT_FDCWD, path) == 0,
          "add file mark");

    /* FAN_OPEN, FAN_ACCESS, FAN_CLOSE_NOWRITE. */
    fd = open(path, O_RDONLY);
    CHECK(fd >= 0, "open watched file for read");
    expect_event(fan, &st, FAN_OPEN, ino, "file FAN_OPEN");
    char c;
    CHECK(read(fd, &c, 1) == 1, "read watched file");
    expect_event(fan, &st, FAN_ACCESS, ino, "file FAN_ACCESS");
    close(fd);
    expect_event(fan, &st, FAN_CLOSE_NOWRITE, ino, "file FAN_CLOSE_NOWRITE");
    expect_no_event(fan, &st, "file read close drained");

    /* FAN_OPEN, FAN_MODIFY, FAN_CLOSE_WRITE. */
    fd = open(path, O_RDWR);
    CHECK(fd >= 0, "open watched file for write");
    expect_event(fan, &st, FAN_OPEN, ino, "file FAN_OPEN (write)");
    CHECK(write(fd, "x", 1) == 1, "write watched file");
    expect_event(fan, &st, FAN_MODIFY, ino, "file FAN_MODIFY");
    close(fd);
    expect_event(fan, &st, FAN_CLOSE_WRITE, ino, "file FAN_CLOSE_WRITE");

    /* poll(2) readiness and the non-blocking empty answer. */
    struct pollfd pfd = {.fd = fan, .events = POLLIN};
    CHECK(poll(&pfd, 1, 0) == 0, "poll empty group");
    fd = open(path, O_RDONLY);
    CHECK(fd >= 0, "open for poll");
    CHECK(poll(&pfd, 1, 1000) == 1 && (pfd.revents & POLLIN) != 0,
          "poll ready with pending event");
    expect_event(fan, &st, FAN_OPEN, ino, "poll FAN_OPEN");
    close(fd);
    expect_event(fan, &st, FAN_CLOSE_NOWRITE, ino, "poll close");
    expect_no_event(fan, &st, "poll queue drained");

    /* Removing the mark stops delivery; a second REMOVE is ENOENT. */
    CHECK(fan_mark(fan, FAN_MARK_REMOVE, FAN_OPEN | FAN_ACCESS | FAN_MODIFY |
                   FAN_CLOSE_WRITE | FAN_CLOSE_NOWRITE, AT_FDCWD, path) == 0,
          "remove file mark");
    fd = open(path, O_RDONLY);
    CHECK(fd >= 0, "open after mark removal");
    if (fd >= 0) close(fd);
    expect_no_event(fan, &st, "removed mark drops events");
    expect_errno("remove missing mark",
                 fan_mark(fan, FAN_MARK_REMOVE, FAN_OPEN, AT_FDCWD, path),
                 ENOENT);
}

static void test_ignore_mask(int fan, const char *path, ino_t ino) {
    struct ev_state st;
    memset(&st, 0, sizeof(st));

    /* Linux keeps the normal and ignored masks independently on one mark. */
    CHECK(fan_mark(fan, FAN_MARK_ADD, FAN_OPEN, AT_FDCWD, path) == 0,
          "add normal mark before ignore");
    CHECK(fan_mark(fan, FAN_MARK_ADD | FAN_MARK_IGNORED_MASK, FAN_OPEN,
                   AT_FDCWD, path) == 0,
          "add ignore mask to an existing mark");
    int fd = open(path, O_RDONLY);
    CHECK(fd >= 0, "open ignored file");
    if (fd >= 0) close(fd);
    expect_no_event(fan, &st, "ignore mask suppresses FAN_OPEN");

    /* A modify event clears a non-SURV ignore mask; the modify itself is not
     * requested by this mark, so no event is queued. */
    fd = open(path, O_RDWR);
    CHECK(fd >= 0, "open for the ignore-clearing write");
    if (fd >= 0) {
        CHECK(write(fd, "y", 1) == 1, "write clears non-SURV ignore");
        close(fd);
    }
    expect_no_event(fan, &st, "clearing modify is not a requested event");
    fd = open(path, O_RDONLY);
    CHECK(fd >= 0, "open after ignore cleared");
    expect_event(fan, &st, FAN_OPEN, ino, "FAN_OPEN after modify clears ignore");
    if (fd >= 0) close(fd);

    /* FAN_MARK_IGNORED_SURV_MODIFY keeps the ignore mask across a modify. */
    CHECK(fan_mark(fan, FAN_MARK_ADD | FAN_MARK_IGNORED_MASK |
                   FAN_MARK_IGNORED_SURV_MODIFY, FAN_OPEN, AT_FDCWD, path) == 0,
          "add surviving ignore mask");
    fd = open(path, O_RDWR);
    CHECK(fd >= 0, "open surviving-ignore file");
    if (fd >= 0) {
        CHECK(write(fd, "z", 1) == 1, "modify under SURV ignore");
        close(fd);
    }
    fd = open(path, O_RDONLY);
    CHECK(fd >= 0, "open under surviving ignore");
    if (fd >= 0) close(fd);
    expect_no_event(fan, &st, "SURV ignore survives modify");
    CHECK(fan_mark(fan, FAN_MARK_REMOVE | FAN_MARK_IGNORED_MASK, FAN_OPEN,
                   AT_FDCWD, path) == 0,
          "remove surviving ignore mask");
    fd = open(path, O_RDONLY);
    CHECK(fd >= 0, "open after SURV ignore removed");
    expect_event(fan, &st, FAN_OPEN, ino, "FAN_OPEN after SURV ignore removed");
    if (fd >= 0) close(fd);

    CHECK(fan_mark(fan, FAN_MARK_REMOVE, FAN_OPEN, AT_FDCWD, path) == 0,
          "remove normal mark");
    CHECK(fan_mark(fan, FAN_MARK_ADD | FAN_MARK_IGNORED_MASK, FAN_OPEN,
                   AT_FDCWD, path) == 0,
          "ignore-only mark without a normal mask");
    fd = open(path, O_RDONLY);
    CHECK(fd >= 0, "open ignore-only file");
    if (fd >= 0) close(fd);
    expect_no_event(fan, &st, "ignore-only mark requests no events");
    CHECK(fan_mark(fan, FAN_MARK_REMOVE | FAN_MARK_IGNORED_MASK, FAN_OPEN,
                   AT_FDCWD, path) == 0,
          "remove ignore-only mask");
}

/* A deleted inode's VFS slot can be recycled.  A stale mark carries the old
 * node generation and must not absorb a new mark for the new inode. */
static void test_recycled_node(int fan) {
    struct ev_state st;
    char path[] = "/tmp/fanotify-recycle.dat";
    memset(&st, 0, sizeof(st));
    unlink(path);
    int fd = open(path, O_CREAT | O_WRONLY | O_TRUNC, 0600);
    CHECK(fd >= 0, "create recycle fixture");
    if (fd >= 0) {
        CHECK(write(fd, "r", 1) == 1, "write recycle fixture");
        close(fd);
    }
    CHECK(fan_mark(fan, FAN_MARK_ADD, FAN_OPEN, AT_FDCWD, path) == 0,
          "mark recycle fixture");
    CHECK(unlink(path) == 0, "unlink marked recycle fixture");

    fd = open(path, O_CREAT | O_WRONLY | O_TRUNC, 0600);
    CHECK(fd >= 0, "recreate recycle fixture");
    if (fd >= 0) {
        CHECK(write(fd, "s", 1) == 1, "write recreated fixture");
        close(fd);
    }
    struct stat rs;
    CHECK(stat(path, &rs) == 0, "stat recreated fixture");
    CHECK(fan_mark(fan, FAN_MARK_ADD, FAN_OPEN, AT_FDCWD, path) == 0,
          "mark recreated fixture");
    fd = open(path, O_RDONLY);
    CHECK(fd >= 0, "open recreated fixture");
    expect_event(fan, &st, FAN_OPEN, rs.st_ino,
                 "recycled node still delivers FAN_OPEN");
    if (fd >= 0) close(fd);
    CHECK(fan_mark(fan, FAN_MARK_FLUSH, 0, AT_FDCWD, NULL) == 0,
          "flush recycle marks");
    unlink(path);
}

static void test_mount_mark(int fan, const char *path, ino_t ino) {
    struct ev_state st;
    memset(&st, 0, sizeof(st));
    CHECK(fan_mark(fan, FAN_MARK_FLUSH, 0, AT_FDCWD, NULL) == 0,
          "flush inode marks before mount test");
    CHECK(fan_mark(fan, FAN_MARK_ADD | FAN_MARK_MOUNT,
                   FAN_OPEN | FAN_ACCESS, AT_FDCWD, DIR_MNT) == 0,
          "add mount mark");
    int fd = open(path, O_RDONLY);
    CHECK(fd >= 0, "open under mount mark");
    expect_event(fan, &st, FAN_OPEN, ino, "mount mark FAN_OPEN");
    char c;
    CHECK(read(fd, &c, 1) == 1, "read under mount mark");
    expect_event(fan, &st, FAN_ACCESS, ino, "mount mark FAN_ACCESS");
    if (fd >= 0) close(fd);
    /* Linux documents FLUSH's mask and pathname as ignored; passing the same
     * mask/path used for the marks must still succeed. */
    CHECK(fan_mark(fan, FAN_MARK_FLUSH | FAN_MARK_MOUNT, FAN_OPEN,
                   AT_FDCWD, DIR_MNT) == 0,
          "flush mount marks with a mask and path");
    fd = open(path, O_RDONLY);
    CHECK(fd >= 0, "open after mount flush");
    if (fd >= 0) close(fd);
    expect_no_event(fan, &st, "flushed mount mark drops events");
}

static void test_child_mark(int fan, const char *path, ino_t ino) {
    struct ev_state st;
    memset(&st, 0, sizeof(st));
    CHECK(fan_mark(fan, FAN_MARK_ADD, FAN_OPEN | FAN_EVENT_ON_CHILD,
                   AT_FDCWD, DIR_MNT) == 0,
          "add child mark on directory");
    int fd = open(path, O_RDONLY);
    CHECK(fd >= 0, "open direct child");
    expect_event(fan, &st, FAN_OPEN, ino, "FAN_EVENT_ON_CHILD direct child");
    if (fd >= 0) close(fd);

    /* A grandchild is not covered by the directory's inode mark. */
    fd = open("/disk/bin/fanotify-probe", O_RDONLY);
    CHECK(fd >= 0, "open grandchild");
    if (fd >= 0) close(fd);
    expect_no_event(fan, &st, "child mark is not recursive");
    CHECK(fan_mark(fan, FAN_MARK_FLUSH, 0, AT_FDCWD, NULL) == 0,
          "flush child mark");
}

#define OVF_FILES 129

static void test_overflow(int fan) {
    struct ev_state st;
    char path[64];
    memset(&st, 0, sizeof(st));

    /* One mark per inode: Linux merges repeated events on the same object and
     * pid, so overflow needs distinct objects to defeat that (correct) merge. */
    for (int i = 0; i < OVF_FILES; i++) {
        snprintf(path, sizeof(path), "/tmp/fanotify-ovf-%03d.dat", i);
        int fd = open(path, O_CREAT | O_WRONLY | O_TRUNC, 0600);
        CHECK(fd >= 0, "create overflow fixture");
        if (fd >= 0) {
            CHECK(write(fd, "o", 1) == 1, "write overflow fixture");
            close(fd);
        }
        CHECK(fan_mark(fan, FAN_MARK_ADD, FAN_OPEN, AT_FDCWD, path) == 0,
              "overflow mark");
    }
    for (int i = 0; i < OVF_FILES; i++) {
        snprintf(path, sizeof(path), "/tmp/fanotify-ovf-%03d.dat", i);
        int fd = open(path, O_RDONLY);
        CHECK(fd >= 0, "open overflow fixture");
        if (fd >= 0) close(fd);
    }

    /* The 128-slot ring holds the first 128; the next read reports overflow. */
    int got = 0;
    struct fanotify_event_metadata md;
    while (got < 128) {
        int r = next_meta(fan, &st, &md);
        if (r != 1) {
            printf("FANOTIFY-FAIL overflow: event %d missing r=%d errno=%d\n",
                   got, r, errno);
            failures++;
            break;
        }
        CHECK(md.mask == FAN_OPEN, "overflow event mask");
        CHECK(md.fd >= 0, "overflow event fd");
        if (md.fd >= 0) close(md.fd);
        got++;
    }
    CHECK(got == 128, "overflow ring holds 128 events");
    int r = next_meta(fan, &st, &md);
    CHECK(r == 1 && md.mask == FAN_Q_OVERFLOW && md.fd == -1,
          "FAN_Q_OVERFLOW after a full ring");
    if (r == 1) {
        events_seen++;
    }
    CHECK(fan_mark(fan, FAN_MARK_FLUSH, 0, AT_FDCWD, NULL) == 0,
          "flush overflow marks");
    for (int i = 0; i < OVF_FILES; i++) {
        snprintf(path, sizeof(path), "/tmp/fanotify-ovf-%03d.dat", i);
        unlink(path);
    }
}

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);

    /* Initialisation validation.  A content/permission group cannot exist
     * because FerrumOS does not deliver permission events and never fakes a
     * gate; the group is refused instead of allowing everything silently. */
    expect_errno("content class refused",
                 fan_init(FAN_CLASS_CONTENT, O_RDONLY), EOPNOTSUPP);
    expect_errno("pre-content class refused",
                 fan_init(FAN_CLASS_PRE_CONTENT, O_RDONLY), EOPNOTSUPP);
    expect_errno("FID report mode refused",
                 fan_init(FAN_CLASS_NOTIF | FAN_REPORT_FID, O_RDONLY),
                 EOPNOTSUPP);
    expect_errno("unlimited queue refused",
                 fan_init(FAN_CLASS_NOTIF | FAN_UNLIMITED_QUEUE, O_RDONLY),
                 EOPNOTSUPP);
    expect_errno("unknown init flag",
                 fan_init(FAN_CLASS_NOTIF | 0x40000000u, O_RDONLY), EINVAL);
    /* Linux accepts all three access modes plus O_NONBLOCK for event fds. */
    long wo = fan_init(FAN_CLASS_NOTIF, O_WRONLY);
    CHECK(wo >= 0, "write-only event_f_flags accepted");
    if (wo >= 0) close((int)wo);
    long nb = fan_init(FAN_CLASS_NOTIF, O_NONBLOCK);
    CHECK(nb >= 0, "O_NONBLOCK event_f_flags accepted");
    if (nb >= 0) close((int)nb);
    expect_errno("open-only event fd flag",
                 fan_init(FAN_CLASS_NOTIF, O_DIRECTORY), EINVAL);
    expect_errno("create event fd flag",
                 fan_init(FAN_CLASS_NOTIF, O_CREAT), EINVAL);

    mkdir("/tmp", 0777);
    make_file(PATH_A);
    make_file(PATH_B);
    struct stat as, bs;
    CHECK(stat(PATH_A, &as) == 0, "stat A");
    CHECK(stat(PATH_B, &bs) == 0, "stat B");

    int fan = (int)fan_init(FAN_CLASS_NOTIF | FAN_NONBLOCK | FAN_CLOEXEC,
                            O_RDONLY | O_LARGEFILE | O_CLOEXEC);
    CHECK(fan >= 0, "fanotify_init notification group");
    if (fan < 0) {
        printf("FANOTIFY-FAIL cannot continue without a group\n");
        return 1;
    }
    CHECK((fcntl(fan, F_GETFD) & FD_CLOEXEC) != 0, "FAN_CLOEXEC on group fd");

    /* Mark-argument validation. */
    expect_errno("mark bad fd", fan_mark(-1, FAN_MARK_ADD, FAN_OPEN,
                                         AT_FDCWD, PATH_A),
                 EBADF);
    expect_errno("mark no operation",
                 fan_mark(fan, 0, FAN_OPEN, AT_FDCWD, PATH_A), EINVAL);
    expect_errno("mark empty mask",
                 fan_mark(fan, FAN_MARK_ADD, 0, AT_FDCWD, PATH_A), EINVAL);
    expect_errno("mark permission event on notification group",
                 fan_mark(fan, FAN_MARK_ADD, FAN_OPEN_PERM, AT_FDCWD, PATH_A),
                 EINVAL);
    expect_errno("mark unimplemented event class",
                 fan_mark(fan, FAN_MARK_ADD, FAN_CREATE, AT_FDCWD, PATH_A),
                 EOPNOTSUPP);
    expect_errno("mark filesystem scope",
                 fan_mark(fan, FAN_MARK_ADD | FAN_MARK_FILESYSTEM, FAN_OPEN,
                          AT_FDCWD, PATH_A),
                 EOPNOTSUPP);
    expect_errno("mark onlydir on a file",
                 fan_mark(fan, FAN_MARK_ADD | FAN_MARK_ONLYDIR, FAN_OPEN,
                          AT_FDCWD, PATH_A),
                 ENOTDIR);
    expect_errno("mark missing path",
                 fan_mark(fan, FAN_MARK_ADD, FAN_OPEN, AT_FDCWD,
                          "/disk/does-not-exist"),
                 ENOENT);

    test_metadata_file(fan, PATH_A, as.st_ino);
    test_ignore_mask(fan, PATH_B, bs.st_ino);
    test_recycled_node(fan);
    test_mount_mark(fan, PATH_A, as.st_ino);
    test_child_mark(fan, PATH_A, as.st_ino);
    test_overflow(fan);

    close(fan);

    /* Closing the group must remove its marks: a new group sees nothing. */
    int fan2 = (int)fan_init(FAN_CLASS_NOTIF | FAN_NONBLOCK, O_RDONLY);
    CHECK(fan2 >= 0, "second fanotify group");
    if (fan2 >= 0) {
        expect_no_event(fan2, &(struct ev_state){0}, "closed group marks gone");
        int fd = open(PATH_A, O_RDONLY);
        if (fd >= 0) close(fd);
        expect_no_event(fan2, &(struct ev_state){0}, "no stale mark");
        close(fan2);
    }

    unlink(PATH_A);
    unlink(PATH_B);

    if (failures) {
        printf("FANOTIFY-FAILURES %d\n", failures);
        return 1;
    }
    printf("FANOTIFY-OK events=%ld\n", events_seen);
    return 0;
}
