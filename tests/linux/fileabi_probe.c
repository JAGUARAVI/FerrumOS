/*
 * File-ABI completion probe for FerrumOS.
 *
 * Exercises the calls added by the fileabi batch against the live kernel:
 *   truncate(76), getdents(78), creat(85), mknod(133)/mknodat(259),
 *   readahead(187), utimes(235)/futimesat(261), remap_file_pages(216),
 *   epoll_create(213) + the ENOSYS legacy epoll entry points,
 *   POSIX AIO io_setup/io_destroy/io_getevents/io_submit/io_cancel/
 *   io_pgetevents, sync_file_range(277), vmsplice(278),
 *   preadv/pwritev/preadv2/pwritev2, fanotify_init/mark (live),
 *   name_to_handle_at/open_by_handle_at (EOPNOTSUPP), cachestat(451),
 *   lookup_dcookie(212, live registry: unknown cookie EINVAL) and legacy
 *   eventfd(284).
 *
 * Positive and negative cases are both asserted: glibc feature-probes some of
 * these calls and treats ENOSYS differently from EINVAL/EOPNOTSUPP.  The
 * binary is static and runs as a real Linux ELF under FerrumOS with no Linux
 * kernel or emulator involved.
 */
#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/eventfd.h>
#include <sys/timerfd.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <sys/types.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <unistd.h>

#include <linux/aio_abi.h>

#ifndef SYS_truncate
#define SYS_truncate 76
#endif
#ifndef SYS_getdents
#define SYS_getdents 78
#endif
#ifndef SYS_creat
#define SYS_creat 85
#endif
#ifndef SYS_mknod
#define SYS_mknod 133
#endif
#ifndef SYS_mknodat
#define SYS_mknodat 259
#endif
#ifndef SYS_readahead
#define SYS_readahead 187
#endif
#ifndef SYS_utimes
#define SYS_utimes 235
#endif
#ifndef SYS_futimesat
#define SYS_futimesat 261
#endif
#ifndef SYS_remap_file_pages
#define SYS_remap_file_pages 216
#endif
#ifndef SYS_epoll_create
#define SYS_epoll_create 213
#endif
#ifndef SYS_epoll_ctl_old
#define SYS_epoll_ctl_old 214
#endif
#ifndef SYS_epoll_wait_old
#define SYS_epoll_wait_old 215
#endif
#ifndef SYS_io_setup
#define SYS_io_setup 206
#endif
#ifndef SYS_io_destroy
#define SYS_io_destroy 207
#endif
#ifndef SYS_io_getevents
#define SYS_io_getevents 208
#endif
#ifndef SYS_io_submit
#define SYS_io_submit 209
#endif
#ifndef SYS_io_cancel
#define SYS_io_cancel 210
#endif
#ifndef SYS_io_pgetevents
#define SYS_io_pgetevents 333
#endif
#ifndef SYS_sync_file_range
#define SYS_sync_file_range 277
#endif
#ifndef SYS_vmsplice
#define SYS_vmsplice 278
#endif
#ifndef SYS_preadv
#define SYS_preadv 295
#endif
#ifndef SYS_pwritev
#define SYS_pwritev 296
#endif
#ifndef SYS_preadv2
#define SYS_preadv2 327
#endif
#ifndef SYS_pwritev2
#define SYS_pwritev2 328
#endif
#ifndef SYS_fanotify_init
#define SYS_fanotify_init 300
#endif
#ifndef SYS_fanotify_mark
#define SYS_fanotify_mark 301
#endif
#ifndef FAN_CLASS_NOTIF
#define FAN_CLASS_NOTIF 0
#endif
#ifndef FAN_MARK_ADD
#define FAN_MARK_ADD 0x1
#endif
#ifndef FAN_MARK_FLUSH
#define FAN_MARK_FLUSH 0x80
#endif
#ifndef SYS_name_to_handle_at
#define SYS_name_to_handle_at 303
#endif
#ifndef SYS_open_by_handle_at
#define SYS_open_by_handle_at 304
#endif
#ifndef SYS_cachestat
#define SYS_cachestat 451
#endif
#ifndef SYS_lookup_dcookie
#define SYS_lookup_dcookie 212
#endif
#ifndef SYS_eventfd
#define SYS_eventfd 284
#endif
#ifndef SYS_eventfd2
#define SYS_eventfd2 290
#endif

#ifndef AT_EMPTY_PATH
#define AT_EMPTY_PATH 0x1000
#endif

#ifndef RWF_DSYNC
#define RWF_DSYNC 0x2
#endif
#ifndef RWF_APPEND
#define RWF_APPEND 0x10
#endif

struct probe_cachestat_range {
    uint64_t off;
    uint64_t len;
};
struct probe_cachestat {
    uint64_t nr_cache;
    uint64_t nr_dirty;
    uint64_t nr_writeback;
    uint64_t nr_evicted;
    uint64_t nr_recently_evicted;
};

static int failures;

static void fail(const char *what) {
    int e = errno;
    printf("FILEABI-FAIL %s errno=%d (%s)\n", what, e, strerror(e));
    failures++;
}

#define CHECK(cond, what)                                                      \
    do {                                                                       \
        if (!(cond)) {                                                         \
            fail(what);                                                        \
        }                                                                      \
    } while (0)

#define CHECK_ERR(expr, want, what)                                            \
    do {                                                                       \
        errno = 0;                                                             \
        long _r = (long)(expr);                                                \
        if (_r != -1 || errno != (want)) {                                     \
            printf("FILEABI-MISMATCH %s got=%ld errno=%d want_errno=%d\n",     \
                   (what), _r, errno, (want));                                 \
            failures++;                                                        \
        }                                                                      \
    } while (0)

#define CHECK_OK(expr, what)                                                   \
    do {                                                                       \
        errno = 0;                                                             \
        long _r = (long)(expr);                                                \
        if (_r != 0) {                                                         \
            printf("FILEABI-MISMATCH %s got=%ld errno=%d want=0\n",            \
                   (what), _r, errno);                                         \
            failures++;                                                        \
        }                                                                      \
    } while (0)

/* A small ring of path buffers: a test may hold several paths at once, and a
   single static buffer would silently alias them. */
static const char *tmp_path(const char *name) {
    static char bufs[16][256];
    static unsigned idx;
    char *buf = bufs[idx++ % 16];
    snprintf(buf, 256, "/tmp/%s", name);
    return buf;
}

static const char *disk_path(const char *name) {
    static char bufs[16][256];
    static unsigned idx;
    char *buf = bufs[idx++ % 16];
    snprintf(buf, 256, "/disk/%s", name);
    return buf;
}

static void fill(char *p, size_t n, char c) {
    memset(p, c, n);
}

static void test_truncate_creat(void) {
    const char *p = tmp_path("fileabi-trunc");
    int fd = open(p, O_RDWR | O_CREAT | O_TRUNC, 0600);
    CHECK(fd >= 0, "truncate: create");
    if (fd < 0) return;
    char buf[8192];
    fill(buf, sizeof(buf), 'T');
    CHECK(write(fd, buf, sizeof(buf)) == (ssize_t)sizeof(buf), "truncate: fill");
    close(fd);

    CHECK_OK(syscall(SYS_truncate, p, 4096), "truncate shrink");
    struct stat st;
    CHECK(stat(p, &st) == 0 && st.st_size == 4096, "truncate shrink size");
    CHECK_OK(syscall(SYS_truncate, p, 6000), "truncate grow");
    CHECK(stat(p, &st) == 0 && st.st_size == 6000, "truncate grow size");
    fd = open(p, O_RDONLY);
    CHECK(fd >= 0, "truncate: reopen");
    if (fd >= 0) {
        char tail[16];
        memset(tail, 0x7f, sizeof(tail));
        ssize_t n = pread(fd, tail, sizeof(tail), 5900);
        CHECK(n == 16, "truncate grow: read tail");
        int zero = 1;
        for (size_t i = 4; i < sizeof(tail); i++)
            if (tail[i] != 0) zero = 0;
        CHECK(zero, "truncate grow: zero fill");
        close(fd);
    }
    CHECK_ERR(syscall(SYS_truncate, tmp_path("fileabi-missing"), 0),
              ENOENT, "truncate missing ENOENT");
    CHECK_ERR(syscall(SYS_truncate, "/tmp", 0), EISDIR, "truncate dir EISDIR");
    CHECK_ERR(syscall(SYS_truncate, "/tmp/fileabi-trunc/", 0),
              ENOTDIR, "truncate file/ ENOTDIR");

    const char *c = tmp_path("fileabi-creat");
    unlink(c);
    errno = 0;
    long r = syscall(SYS_creat, c, 0600);
    CHECK(r >= 0, "creat new file");
    if (r >= 0) {
        CHECK(write((int)r, "abc", 3) == 3, "creat write");
        close((int)r);
        CHECK(stat(c, &st) == 0 && st.st_size == 3, "creat size");
        CHECK((st.st_mode & 0777) == 0600, "creat mode");
        fd = open(c, O_RDWR);
        CHECK(fd >= 0, "creat reopen");
        if (fd >= 0) {
            CHECK(write(fd, "0123456789", 10) == 10, "creat grow to 10");
            close(fd);
        }
        errno = 0;
        r = syscall(SYS_creat, c, 0600);
        CHECK(r >= 0, "creat existing");
        if (r >= 0) {
            CHECK(stat(c, &st) == 0 && st.st_size == 0, "creat truncates");
            close((int)r);
        }
    }
    CHECK_ERR(syscall(SYS_creat, "/tmp", 0600), EISDIR, "creat dir EISDIR");
    unlink(c);
    unlink(p);
    printf("FILEABI-TRUNCATE-OK\n");
}

/* ftruncate(2) is authorized by the open file description.  wlroots opens a
 * /dev/shm keymap file, fchmods the fd to 0, then ftruncates it; re-reading
 * the inode mode there would wrongly report EACCES. */
static void test_ftruncate_after_fchmod(void) {
    const char *p = tmp_path("fileabi-chmod0");
    unlink(p);
    int fd = open(p, O_RDWR | O_CREAT | O_TRUNC, 0600);
    CHECK(fd >= 0, "chmod0: create");
    if (fd >= 0) {
        CHECK(fchmod(fd, 0) == 0, "chmod0: fchmod");
        errno = 0;
        CHECK_OK(ftruncate(fd, 4096), "ftruncate after fchmod(fd,0)");
        CHECK(lseek(fd, 0, SEEK_SET) == 0, "chmod0: seek");
        CHECK(write(fd, "x", 1) == 1, "write after fchmod(fd,0)");
        CHECK(close(fd) == 0, "chmod0: close");
    }
    struct stat st;
    CHECK(stat(p, &st) == 0 && st.st_size == 4096, "chmod0: size");
    CHECK(stat(p, &st) == 0 && (st.st_mode & 0777) == 0, "chmod0: mode kept");
    unlink(p);
    printf("FILEABI-OPEN-FTRUNCATE-OK\n");
}

static void test_mknod(void) {
    const char *p = tmp_path("fileabi-mknod");
    unlink(p);
    CHECK_OK(syscall(SYS_mknod, p, S_IFREG | 0600, 0), "mknod regular");
    struct stat st;
    CHECK(stat(p, &st) == 0 && S_ISREG(st.st_mode), "mknod regular type");
    CHECK_ERR(syscall(SYS_mknod, p, S_IFIFO | 0600, 0), EEXIST,
              "mknod existing EEXIST");
    CHECK_ERR(syscall(SYS_mknod, tmp_path("fileabi-miss/x"), S_IFREG | 0600, 0),
              ENOENT, "mknod missing parent ENOENT");
    CHECK_ERR(syscall(SYS_mknod, tmp_path("fileabi-fifo"), S_IFIFO | 0600, 0),
              EPERM, "mknod fifo EPERM (no special inodes)");
    CHECK_ERR(syscall(SYS_mknod, tmp_path("fileabi-chr"), S_IFCHR | 0600, 0),
              EPERM, "mknod chr EPERM");
    CHECK_ERR(syscall(SYS_mknod, tmp_path("fileabi-bad"), 0xf000 | 0600, 0),
              EINVAL, "mknod bad type EINVAL");
    const char *a = tmp_path("fileabi-mknodat");
    unlink(a);
    CHECK_OK(syscall(SYS_mknodat, AT_FDCWD, a, S_IFREG | 0600, 0),
             "mknodat regular");
    CHECK(stat(a, &st) == 0 && S_ISREG(st.st_mode), "mknodat type");
    CHECK_ERR(syscall(SYS_mknodat, AT_FDCWD, tmp_path("fileabi-miss2/y"),
                      S_IFREG | 0600, 0),
              ENOENT, "mknodat missing parent ENOENT");
    unlink(a);
    unlink(p);
    printf("FILEABI-MKNOD-OK\n");
}

static int parse_legacy_dents(const unsigned char *buf, long n,
                              char names[][64], int max, unsigned char *types) {
    int got = 0;
    long off = 0;
    while (off < n) {
        if (off + 18 > n) return -1;
        unsigned short reclen;
        memcpy(&reclen, buf + off + 16, 2);
        if (reclen < 20 || off + reclen > n) return -1;
        if (reclen & 7) return -2;
        if (buf[off + 18 + strlen((const char *)buf + off + 18)] != 0) return -3;
        if (got < max) {
            size_t nl = strlen((const char *)(buf + off + 18));
            if (nl > 63) nl = 63;
            memcpy(names[got], buf + off + 18, nl);
            names[got][nl] = 0;
            types[got] = buf[off + reclen - 1];
        }
        got++;
        off += reclen;
    }
    return got;
}

static void test_getdents(void) {
    const char *d = tmp_path("fileabi-dir");
    mkdir(d, 0700);
    const char *f1 = tmp_path("fileabi-dir/alpha");
    const char *f2 = tmp_path("fileabi-dir/beta");
    int fd = open(f1, O_CREAT | O_WRONLY | O_TRUNC, 0600);
    if (fd >= 0) close(fd);
    fd = open(f2, O_CREAT | O_WRONLY | O_TRUNC, 0600);
    if (fd >= 0) close(fd);

    fd = open(d, O_RDONLY | O_DIRECTORY);
    CHECK(fd >= 0, "getdents: open dir");
    if (fd < 0) return;

    /* Legacy records: 18-byte header, d_type in the last byte. */
    unsigned char buf[4096];
    long n = syscall(SYS_getdents, fd, buf, sizeof(buf));
    CHECK(n >= 0, "getdents");
    if (n > 0) {
        char names[32][64];
        unsigned char types[32];
        int got = parse_legacy_dents(buf, n, names, 32, types);
        CHECK(got >= 4, "getdents record count");
        if (got >= 4) {
            CHECK(strcmp(names[0], ".") == 0, "getdents first .");
            CHECK(strcmp(names[1], "..") == 0, "getdents second ..");
            CHECK(types[0] == DT_DIR && types[1] == DT_DIR,
                  "getdents d_type dir");
            int saw_alpha = 0, saw_beta = 0;
            for (int i = 2; i < got; i++) {
                if (strcmp(names[i], "alpha") == 0) {
                    saw_alpha = 1;
                    CHECK(types[i] == DT_REG, "getdents d_type reg");
                }
                if (strcmp(names[i], "beta") == 0) saw_beta = 1;
            }
            CHECK(saw_alpha && saw_beta, "getdents entries present");
        }
    }
    CHECK_ERR(syscall(SYS_getdents, -1, buf, sizeof(buf)), EBADF,
              "getdents bad fd EBADF");

    /* Small buffer: one complete 24-byte record, then continue. */
    close(fd);
    fd = open(d, O_RDONLY | O_DIRECTORY);
    unsigned char small[24];
    n = syscall(SYS_getdents, fd, small, sizeof(small));
    CHECK(n == 24, "getdents small buffer first record");
    unsigned short reclen = 0;
    if (n == 24) memcpy(&reclen, small + 16, 2);
    CHECK(reclen == 24 && small[18] == '.', "getdents small record layout");
    n = syscall(SYS_getdents, fd, buf, sizeof(buf));
    CHECK(n >= 24 && buf[18] == '.' && buf[19] == '.', "getdents continues at ..");
    close(fd);

    /* getdents64 must expose the same names with a 19-byte header. */
    fd = open(d, O_RDONLY | O_DIRECTORY);
    n = syscall(SYS_getdents64, fd, buf, sizeof(buf));
    CHECK(n >= 0, "getdents64");
    if (n > 0) {
        long off = 0;
        int saw_alpha = 0;
        while (off < n) {
            unsigned short rl;
            memcpy(&rl, buf + off + 16, 2);
            if (rl < 20 || off + rl > n) break;
            const char *name = (const char *)(buf + off + 19);
            if (strcmp(name, "alpha") == 0) saw_alpha = 1;
            off += rl;
        }
        CHECK(saw_alpha, "getdents64 entry present");
    }
    close(fd);

    /* /proc synthesises getdents64 records; the legacy call must convert
       them without losing entries. */
    int pfd = open("/proc/self/fd", O_RDONLY | O_DIRECTORY);
    CHECK(pfd >= 0, "getdents /proc/self/fd open");
    if (pfd >= 0) {
        n = syscall(SYS_getdents, pfd, buf, sizeof(buf));
        CHECK(n > 0, "getdents /proc legacy records");
        close(pfd);
    }
    unlink(f1);
    unlink(f2);
    rmdir(d);
    printf("FILEABI-GETDENTS-OK\n");
}

static void test_readahead_sync(void) {
    const char *p = tmp_path("fileabi-advice");
    int fd = open(p, O_RDWR | O_CREAT | O_TRUNC, 0600);
    CHECK(fd >= 0, "advice: create");
    if (fd < 0) return;
    char buf[8192];
    fill(buf, sizeof(buf), 'R');
    CHECK(write(fd, buf, sizeof(buf)) == (ssize_t)sizeof(buf), "advice: fill");
    CHECK_OK(syscall(SYS_readahead, fd, 0, 8192), "readahead file");
    CHECK_OK(syscall(SYS_readahead, fd, 0, 0), "readahead count 0");
    CHECK_ERR(syscall(SYS_readahead, -1, 0, 4096), EBADF, "readahead bad fd");
    CHECK_ERR(syscall(SYS_readahead, fd, (long)-1, 4096), EINVAL,
              "readahead negative offset");
    int wo = open(p, O_WRONLY);
    CHECK(wo >= 0, "advice: write-only open");
    if (wo >= 0) {
        CHECK_ERR(syscall(SYS_readahead, wo, 0, 4096), EBADF,
                  "readahead write-only EBADF");
        close(wo);
    }
    int pp[2];
    CHECK(pipe(pp) == 0, "advice: pipe");
    if (pp[0] >= 0) {
        CHECK_ERR(syscall(SYS_readahead, pp[0], 0, 4096), EINVAL,
                  "readahead pipe EINVAL");
        close(pp[0]);
        close(pp[1]);
    }

    CHECK_OK(syscall(SYS_sync_file_range, fd, 0, 4096, 0),
             "sync_file_range flags 0");
    CHECK_OK(syscall(SYS_sync_file_range, fd, 0, 4096, 2),
             "sync_file_range WRITE");
    CHECK_OK(syscall(SYS_sync_file_range, fd, 0, 4096, 7),
             "sync_file_range all flags");
    CHECK_ERR(syscall(SYS_sync_file_range, fd, 0, 4096, 8), EINVAL,
              "sync_file_range bad flag EINVAL");
    CHECK_ERR(syscall(SYS_sync_file_range, -1, 0, 4096, 0), EBADF,
              "sync_file_range bad fd EBADF");
    /* A negative offset and an offset+len overflow are EINVAL (a 7.0 host
     * answers both that way); a saturating add would silently sync a
     * nonsense range instead. */
    CHECK_ERR(syscall(SYS_sync_file_range, fd, -1L, 4096, 2), EINVAL,
              "sync_file_range negative offset EINVAL");
    CHECK_ERR(syscall(SYS_sync_file_range, fd, 0x7fffffffffffffffL,
                      0x7fffffffffffffffL, 2), EINVAL,
              "sync_file_range overflow EINVAL");
    int dr = open("/tmp", O_RDONLY | O_DIRECTORY);
    CHECK(dr >= 0, "sync_file_range: open dir");
    if (dr >= 0) {
        CHECK_OK(syscall(SYS_sync_file_range, dr, 0, 4096, 2),
                 "sync_file_range directory");
        close(dr);
    }
    int pp2[2];
    CHECK(pipe(pp2) == 0, "sync_file_range: pipe");
    if (pp2[0] >= 0) {
        CHECK_ERR(syscall(SYS_sync_file_range, pp2[0], 0, 4096, 0), ESPIPE,
                  "sync_file_range pipe ESPIPE");
        close(pp2[0]);
        close(pp2[1]);
    }
    close(fd);
    unlink(p);
    printf("FILEABI-ADVICE-OK\n");
}

static void test_utimes(void) {
    const char *p = tmp_path("fileabi-utimes");
    int fd = open(p, O_RDWR | O_CREAT | O_TRUNC, 0600);
    CHECK(fd >= 0, "utimes: create");
    if (fd < 0) return;
    struct timeval tv[2] = {{1000, 0}, {2000, 0}};
    CHECK_OK(syscall(SYS_utimes, p, tv), "utimes explicit");
    struct stat st;
    CHECK(stat(p, &st) == 0, "utimes stat");
    CHECK(st.st_atim.tv_sec == 1000, "utimes atime");
    CHECK(st.st_mtim.tv_sec == 2000, "utimes mtime");
    struct timeval bad[2] = {{1, 1000000}, {2, 0}};
    CHECK_ERR(syscall(SYS_utimes, p, bad), EINVAL, "utimes bad usec EINVAL");
    struct timeval tv2[2] = {{3000, 0}, {4000, 0}};
    CHECK_OK(syscall(SYS_futimesat, fd, NULL, tv2), "futimesat fd NULL");
    CHECK(stat(p, &st) == 0 && st.st_atim.tv_sec == 3000 &&
              st.st_mtim.tv_sec == 4000,
          "futimesat fd updates times");
    CHECK_OK(syscall(SYS_futimesat, AT_FDCWD, p, tv), "futimesat path");
    CHECK(stat(p, &st) == 0 && st.st_atim.tv_sec == 1000 &&
              st.st_mtim.tv_sec == 2000,
          "futimesat path updates times");
    CHECK_ERR(syscall(SYS_futimesat, AT_FDCWD, NULL, tv), EFAULT,
              "futimesat AT_FDCWD NULL EFAULT");
    CHECK_ERR(syscall(SYS_futimesat, -1, NULL, tv), EBADF,
              "futimesat bad fd EBADF");
    CHECK_ERR(syscall(SYS_utimes, tmp_path("fileabi-missing-u"), tv), ENOENT,
              "utimes missing ENOENT");
    close(fd);
    unlink(p);
    printf("FILEABI-UTIMES-OK\n");
}

static int system_eventfd(void) {
    return (int)syscall(SYS_eventfd2, 0, EFD_NONBLOCK);
}

/* Closing a watched eventfd must not let a reused eventfd slot retarget the
 * epoll entry. */
static void test_epoll_refs(void) {
    int e1 = eventfd(0, EFD_NONBLOCK);
    int ep = epoll_create1(0);
    CHECK(e1 >= 0 && ep >= 0, "EPOLL-REF setup");
    if (e1 >= 0 && ep >= 0) {
        struct epoll_event ev;
        memset(&ev, 0, sizeof(ev));
        ev.events = EPOLLIN;
        ev.data.u64 = 0x5151;
        CHECK(epoll_ctl(ep, EPOLL_CTL_ADD, e1, &ev) == 0, "EPOLL-REF add");
        close(e1);
        int e2 = eventfd(0, EFD_NONBLOCK);
        CHECK(e2 >= 0, "EPOLL-REF reusable eventfd");
        if (e2 >= 0) {
            uint64_t one = 1;
            CHECK(write(e2, &one, sizeof(one)) == 8, "EPOLL-REF write new fd");
            struct epoll_event out;
            CHECK(epoll_wait(ep, &out, 1, 0) == 0,
                  "EPOLL-REF closed target did not watch reused slot");
            close(e2);
        }
        close(ep);
    } else {
        if (e1 >= 0) close(e1);
        if (ep >= 0) close(ep);
    }

    /* Closed objects must return their fixed slots. */
    for (int i = 0; i < 24; i++) {
        int e = system_eventfd();
        if (e < 0) { CHECK(0, "eventfd slot reclaim"); break; }
        close(e);
    }
    for (int i = 0; i < 24; i++) {
        int t = timerfd_create(CLOCK_MONOTONIC, TFD_NONBLOCK);
        if (t < 0) { CHECK(0, "timerfd slot reclaim"); break; }
        close(t);
    }
    for (int i = 0; i < 48; i++) {
        int e = epoll_create1(0);
        if (e < 0) { CHECK(0, "epoll slot reclaim"); break; }
        close(e);
    }
}

static void test_eventfd_epoll(void) {
    errno = 0;
    long efd = syscall(SYS_eventfd, 0);
    CHECK(efd >= 0, "eventfd legacy");
    if (efd >= 0) {
        uint64_t v = 7;
        CHECK(write((int)efd, &v, sizeof(v)) == 8, "eventfd legacy write");
        uint64_t got = 0;
        CHECK(read((int)efd, &got, sizeof(got)) == 8, "eventfd legacy read");
        CHECK(got == 7, "eventfd legacy count");
        close((int)efd);
    }
    CHECK_ERR(syscall(SYS_epoll_create, 0), EINVAL, "epoll_create(0) EINVAL");
    errno = 0;
    long ep = syscall(SYS_epoll_create, 8);
    CHECK(ep >= 0, "epoll_create(8)");
    int pp[2];
    CHECK(pipe(pp) == 0, "epoll_create: pipe");
    if (ep >= 0 && pp[0] >= 0) {
        struct epoll_event ev;
        memset(&ev, 0, sizeof(ev));
        ev.events = EPOLLIN;
        ev.data.u64 = 0x1234;
        CHECK(epoll_ctl((int)ep, EPOLL_CTL_ADD, pp[0], &ev) == 0,
              "epoll_create: ctl add");
        CHECK(write(pp[1], "x", 1) == 1, "epoll_create: pipe write");
        struct epoll_event out;
        memset(&out, 0, sizeof(out));
        int n = epoll_wait((int)ep, &out, 1, 1000);
        CHECK(n == 1 && out.data.u64 == 0x1234, "epoll_create: wait");
    }
    if (ep >= 0) close((int)ep);
    if (pp[0] >= 0) {
        close(pp[0]);
        close(pp[1]);
    }
    CHECK_ERR(syscall(SYS_epoll_ctl_old, 0, 0, 0, 0), ENOSYS,
              "epoll_ctl_old ENOSYS");
    CHECK_ERR(syscall(SYS_epoll_wait_old, 0, 0, 0, 0), ENOSYS,
              "epoll_wait_old ENOSYS");
    CHECK_ERR(syscall(SYS_lookup_dcookie, 0, 0, 0), EINVAL,
              "lookup_dcookie unknown cookie EINVAL");
    errno = 0;
    long fan = syscall(SYS_fanotify_init, FAN_CLASS_NOTIF, 0);
    CHECK(fan >= 0, "fanotify_init notification group");
    if (fan >= 0) {
        CHECK(syscall(SYS_fanotify_mark, fan, FAN_MARK_FLUSH, 0,
                      AT_FDCWD, NULL) == 0,
              "fanotify_mark flush");
        close((int)fan);
    }
    CHECK_ERR(syscall(SYS_fanotify_mark, -1, FAN_MARK_ADD, 1, AT_FDCWD,
                      "/disk"),
              EBADF, "fanotify_mark bad fd");
    printf("FILEABI-EVENTFD-OK\n");
}

static void test_vmsplice(void) {
    int pp[2];
    CHECK(pipe(pp) == 0, "vmsplice: pipe");
    if (pp[0] < 0) return;
    char a[8], b[8];
    fill(a, sizeof(a), 'a');
    fill(b, sizeof(b), 'b');
    struct iovec iov[2] = {{a, sizeof(a)}, {b, sizeof(b)}};
    errno = 0;
    long n = syscall(SYS_vmsplice, pp[1], iov, 2, 0);
    CHECK(n == 16, "vmsplice two iovecs");
    char got[16];
    CHECK(read(pp[0], got, sizeof(got)) == 16, "vmsplice read back");
    CHECK(memcmp(got, a, 8) == 0 && memcmp(got + 8, b, 8) == 0,
          "vmsplice data");
    CHECK_ERR(syscall(SYS_vmsplice, pp[1], iov, 2, 0x10), EINVAL,
              "vmsplice bad flag EINVAL");
    int fd = open(tmp_path("fileabi-vmsplice"), O_RDWR | O_CREAT | O_TRUNC, 0600);
    if (fd >= 0) {
        CHECK_ERR(syscall(SYS_vmsplice, fd, iov, 1, 0), EBADF,
                  "vmsplice regular file EBADF");
        close(fd);
        unlink(tmp_path("fileabi-vmsplice"));
    }
    close(pp[0]);
    close(pp[1]);
    printf("FILEABI-VMSPLICE-OK\n");
}

static void test_vectored(void) {
    const char *p = disk_path("fileabi-vectored");
    int fd = open(p, O_RDWR | O_CREAT | O_TRUNC, 0600);
    CHECK(fd >= 0, "vectored: create");
    if (fd < 0) return;
    char buf[8192];
    fill(buf, sizeof(buf), 'V');
    CHECK(write(fd, buf, sizeof(buf)) == (ssize_t)sizeof(buf), "vectored: fill");
    CHECK(lseek(fd, 0, SEEK_SET) == 0, "vectored: rewind");

    char r1[10], r2[5];
    struct iovec riov[2] = {{r1, sizeof(r1)}, {r2, sizeof(r2)}};
    errno = 0;
    long n = syscall(SYS_preadv, fd, riov, 2, 100);
    CHECK(n == 15, "preadv byte count");
    CHECK(memcmp(r1, "VVVVVVVVVV", 10) == 0 && memcmp(r2, "VVVVV", 5) == 0,
          "preadv data");
    CHECK(lseek(fd, 0, SEEK_CUR) == 0, "preadv leaves file offset");
    CHECK_ERR(syscall(SYS_preadv, fd, riov, -1, 0), EINVAL,
              "preadv iovcnt -1 EINVAL");

    memset(r1, 0, sizeof(r1));
    struct iovec one = {r1, 3};
    CHECK(lseek(fd, 4, SEEK_SET) == 4, "preadv2: seek");
    n = syscall(SYS_preadv2, fd, &one, 1, (long)-1, 0);
    CHECK(n == 3 && memcmp(r1, "VVV", 3) == 0, "preadv2 offset -1 data");
    CHECK(lseek(fd, 0, SEEK_CUR) == 7, "preadv2 -1 advances offset");

    char w1[6] = "hello", w2[5] = "world";
    struct iovec wiov[2] = {{w1, 5}, {w2, 5}};
    errno = 0;
    n = syscall(SYS_pwritev, fd, wiov, 2, 200);
    CHECK(n == 10, "pwritev byte count");
    char check[16];
    memset(check, 0, sizeof(check));
    CHECK(pread(fd, check, 10, 200) == 10, "pwritev readback");
    CHECK(memcmp(check, "helloworld", 10) == 0, "pwritev data");
    CHECK(lseek(fd, 0, SEEK_CUR) == 7, "pwritev leaves file offset");

    /* RWF_APPEND writes at EOF regardless of the offset argument. */
    struct stat st;
    CHECK(fstat(fd, &st) == 0, "pwritev2 append stat");
    off_t before = st.st_size;
    char tail[4] = "TAIL";
    struct iovec tiov = {tail, 4};
    errno = 0;
    n = syscall(SYS_pwritev2, fd, &tiov, 1, 0, RWF_APPEND);
    CHECK(n == 4, "pwritev2 RWF_APPEND");
    CHECK(fstat(fd, &st) == 0 && st.st_size == before + 4,
          "pwritev2 append grows file");
    memset(check, 0, sizeof(check));
    CHECK(pread(fd, check, 4, before) == 4 && memcmp(check, "TAIL", 4) == 0,
          "pwritev2 append data");

    errno = 0;
    n = syscall(SYS_pwritev2, fd, &tiov, 1, 0, RWF_DSYNC);
    CHECK(n == 4, "pwritev2 RWF_DSYNC");

    int pp[2];
    CHECK(pipe(pp) == 0, "preadv pipe");
    if (pp[0] >= 0) {
        CHECK_ERR(syscall(SYS_preadv, pp[0], &one, 1, 0), ESPIPE,
                  "preadv pipe ESPIPE");
        CHECK_ERR(syscall(SYS_pwritev, pp[1], &one, 1, 0), ESPIPE,
                  "pwritev pipe ESPIPE");
        close(pp[0]);
        close(pp[1]);
    }
    close(fd);
    unlink(p);
    printf("FILEABI-VECTORED-OK\n");
}

static void test_remap(void) {
    const char *p = disk_path("fileabi-remap");
    unlink(p);
    int fd = open(p, O_RDWR | O_CREAT | O_TRUNC, 0600);
    CHECK(fd >= 0, "remap: create");
    if (fd < 0) return;
    char page[4096];
    fill(page, sizeof(page), 'A');
    CHECK(write(fd, page, sizeof(page)) == 4096, "remap: page A");
    fill(page, sizeof(page), 'B');
    CHECK(write(fd, page, sizeof(page)) == 4096, "remap: page B");
    void *m = mmap(NULL, 8192, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    CHECK(m != MAP_FAILED, "remap: mmap");
    if (m == MAP_FAILED) {
        close(fd);
        unlink(p);
        return;
    }
    CHECK(((char *)m)[0] == 'A' && ((char *)m)[4096] == 'B', "remap: initial pages");
    CHECK_OK(syscall(SYS_remap_file_pages, m, 4096, 0, 1, 0),
             "remap pgoff 1");
    CHECK(((char *)m)[0] == 'B', "remap page 0 now B");
    CHECK_OK(syscall(SYS_remap_file_pages, m, 4096, 0, 0, 0),
             "remap pgoff 0");
    CHECK(((char *)m)[0] == 'A', "remap page 0 back to A");
    CHECK_ERR(syscall(SYS_remap_file_pages, m, 4096, PROT_READ, 0, 0),
              EINVAL, "remap prot EINVAL");
    CHECK_ERR(syscall(SYS_remap_file_pages, m, 12288, 0, 0, 0),
              EINVAL, "remap size past VMA EINVAL");
    CHECK_ERR(syscall(SYS_remap_file_pages, m, 0, 0, 0, 0),
              EINVAL, "remap size 0 EINVAL");
    CHECK_ERR(syscall(SYS_remap_file_pages, (char *)m + 0x40000000, 4096, 0, 0, 0),
              EINVAL, "remap unmapped EINVAL");
    void *priv = mmap(NULL, 8192, PROT_READ, MAP_PRIVATE, fd, 0);
    if (priv != MAP_FAILED) {
        CHECK_ERR(syscall(SYS_remap_file_pages, priv, 4096, 0, 0, 0),
                  EINVAL, "remap private VMA EINVAL");
        munmap(priv, 8192);
    }
    CHECK_OK(syscall(SYS_remap_file_pages, m, 4096, 0, 0, 7),
             "remap flags ignored");
    munmap(m, 8192);
    close(fd);
    unlink(p);
    printf("FILEABI-REMAP-OK\n");
}

static void test_cachestat(void) {
    const char *p = disk_path("fileabi-cachestat");
    unlink(p);
    int fd = open(p, O_RDWR | O_CREAT | O_TRUNC, 0600);
    CHECK(fd >= 0, "cachestat: create");
    if (fd < 0) return;
    char page[4096];
    fill(page, sizeof(page), 'C');
    CHECK(write(fd, page, sizeof(page)) == 4096, "cachestat: fill");
    CHECK(pread(fd, page, 4096, 0) == 4096, "cachestat: prime cache");

    struct probe_cachestat_range cr = {0, 4096};
    struct probe_cachestat cs;
    memset(&cs, 0xcd, sizeof(cs));
    CHECK_OK(syscall(SYS_cachestat, fd, &cr, &cs, 0), "cachestat file");
    CHECK(cs.nr_cache >= 1, "cachestat sees cached page");
    struct probe_cachestat_range whole = {0, 0};
    memset(&cs, 0xcd, sizeof(cs));
    CHECK_OK(syscall(SYS_cachestat, fd, &whole, &cs, 0), "cachestat len 0");
    CHECK(cs.nr_cache >= 1, "cachestat len 0 counts to EOF");
    CHECK_ERR(syscall(SYS_cachestat, fd, &cr, &cs, 1), EINVAL,
              "cachestat flags EINVAL");
    CHECK_ERR(syscall(SYS_cachestat, -1, &cr, &cs, 0), EBADF,
              "cachestat bad fd EBADF");
    CHECK_ERR(syscall(SYS_cachestat, fd, NULL, &cs, 0), EFAULT,
              "cachestat NULL range EFAULT");
    int pp[2];
    CHECK(pipe(pp) == 0, "cachestat: pipe");
    if (pp[0] >= 0) {
        memset(&cs, 0xcd, sizeof(cs));
        CHECK_OK(syscall(SYS_cachestat, pp[0], &cr, &cs, 0),
                 "cachestat pipe succeeds");
        CHECK(cs.nr_cache == 0, "cachestat pipe has no pages");
        close(pp[0]);
        close(pp[1]);
    }
    close(fd);
    unlink(p);
    printf("FILEABI-CACHESTAT-OK\n");
}

static void test_handles(void) {
    const char *p = tmp_path("fileabi-handle");
    int fd = open(p, O_RDWR | O_CREAT | O_TRUNC, 0600);
    CHECK(fd >= 0, "handle: create");
    if (fd < 0) return;
    unsigned char hbuf[8 + 128];
    memset(hbuf, 0, sizeof(hbuf));
    *(uint32_t *)hbuf = 128;
    int mntid = 0;
    CHECK_ERR(syscall(SYS_name_to_handle_at, AT_FDCWD, p, hbuf, &mntid, 0),
              EOPNOTSUPP, "name_to_handle_at EOPNOTSUPP");
    CHECK_ERR(syscall(SYS_name_to_handle_at, AT_FDCWD,
                      tmp_path("fileabi-missing-h"), hbuf, &mntid, 0),
              ENOENT, "name_to_handle_at missing ENOENT");
    CHECK_ERR(syscall(SYS_name_to_handle_at, AT_FDCWD, p, hbuf, &mntid, 1),
              EINVAL, "name_to_handle_at flags EINVAL");
    CHECK_ERR(syscall(SYS_name_to_handle_at, AT_FDCWD, p, NULL, &mntid, 0),
              EFAULT, "name_to_handle_at NULL handle EFAULT");
    CHECK_ERR(syscall(SYS_name_to_handle_at, fd, "", hbuf, &mntid, AT_EMPTY_PATH),
              EOPNOTSUPP, "name_to_handle_at AT_EMPTY_PATH EOPNOTSUPP");
    CHECK_ERR(syscall(SYS_open_by_handle_at, -1, hbuf, 0), EBADF,
              "open_by_handle_at bad mount fd EBADF");
    CHECK_ERR(syscall(SYS_open_by_handle_at, fd, hbuf, 0), EOPNOTSUPP,
              "open_by_handle_at EOPNOTSUPP");
    *(uint32_t *)hbuf = 0;
    CHECK_ERR(syscall(SYS_open_by_handle_at, fd, hbuf, 0), EINVAL,
              "open_by_handle_at zero handle EINVAL");
    close(fd);
    unlink(p);
    printf("FILEABI-HANDLES-OK\n");
}

static void test_aio(void) {
    const char *p = disk_path("fileabi-aio");
    unlink(p);
    int fd = open(p, O_RDWR | O_CREAT | O_TRUNC, 0600);
    CHECK(fd >= 0, "aio: create");
    if (fd < 0) return;
    char src[32];
    memset(src, 0, sizeof(src));
    memcpy(src, "aio-data", 8);

    aio_context_t ctx = 0;
    CHECK_ERR(syscall(SYS_io_setup, 0, &ctx), EINVAL, "io_setup(0) EINVAL");
    CHECK_ERR(syscall(SYS_io_setup, 4, NULL), EFAULT, "io_setup NULL ctxp");
    CHECK_ERR(syscall(SYS_io_setup, 100000, &ctx), EAGAIN,
              "io_setup too large EAGAIN");
    errno = 0;
    long r = syscall(SYS_io_setup, 4, &ctx);
    CHECK(r == 0 && ctx != 0, "io_setup(4)");
    if (r != 0 || ctx == 0) {
        close(fd);
        unlink(p);
        return;
    }

    struct iocb cb;
    memset(&cb, 0, sizeof(cb));
    cb.aio_data = 0x1111;
    cb.aio_lio_opcode = IOCB_CMD_PWRITE;
    cb.aio_fildes = fd;
    cb.aio_buf = (uint64_t)(uintptr_t)src;
    cb.aio_nbytes = 8;
    cb.aio_offset = 0;
    struct iocb *cbs[1] = {&cb};
    errno = 0;
    r = syscall(SYS_io_submit, ctx, 1, cbs);
    CHECK(r == 1, "io_submit PWRITE");
    struct io_event ev;
    memset(&ev, 0xcd, sizeof(ev));
    struct timespec zero = {0, 0};
    r = syscall(SYS_io_getevents, ctx, 1, 1, &ev, &zero);
    CHECK(r == 1, "io_getevents PWRITE");
    CHECK(ev.data == 0x1111 && ev.obj == (uint64_t)(uintptr_t)&cb &&
              ev.res == 8 && ev.res2 == 0,
          "io_event PWRITE fields");

    char dst[16];
    memset(dst, 0, sizeof(dst));
    memset(&cb, 0, sizeof(cb));
    cb.aio_data = 0x2222;
    cb.aio_lio_opcode = IOCB_CMD_PREAD;
    cb.aio_fildes = fd;
    cb.aio_buf = (uint64_t)(uintptr_t)dst;
    cb.aio_nbytes = 8;
    cb.aio_offset = 0;
    r = syscall(SYS_io_submit, ctx, 1, cbs);
    CHECK(r == 1, "io_submit PREAD");
    r = syscall(SYS_io_pgetevents, ctx, 1, 1, &ev, &zero, NULL);
    CHECK(r == 1, "io_pgetevents PREAD");
    CHECK(ev.data == 0x2222 && ev.res == 8 && memcmp(dst, "aio-data", 8) == 0,
          "io_pgetevents data");

    /* Vectored write: aio_buf names the iovec array and aio_nbytes is the
       segment count, exactly as Linux's aio ABI specifies. */
    char vbuf[8] = "VECTOAI";
    struct iovec viov[2] = {{vbuf, 4}, {vbuf + 4, 4}};
    memset(&cb, 0, sizeof(cb));
    cb.aio_data = 0x5a5a;
    cb.aio_lio_opcode = IOCB_CMD_PWRITEV;
    cb.aio_fildes = fd;
    cb.aio_buf = (uint64_t)(uintptr_t)viov;
    cb.aio_nbytes = 2;
    cb.aio_offset = 16;
    errno = 0;
    r = syscall(SYS_io_submit, ctx, 1, cbs);
    CHECK(r == 1, "io_submit PWRITEV");
    r = syscall(SYS_io_getevents, ctx, 1, 1, &ev, &zero);
    CHECK(r == 1 && ev.data == 0x5a5a && ev.res == 8, "io_getevents PWRITEV");
    memset(dst, 0, sizeof(dst));
    CHECK(pread(fd, dst, 8, 16) == 8 && memcmp(dst, vbuf, 8) == 0,
          "io_submit PWRITEV data");

    /* Negative checks at submit time. */
    struct iocb bad = cb;
    bad.aio_fildes = 999;
    struct iocb *badp[1] = {&bad};
    CHECK_ERR(syscall(SYS_io_submit, ctx, 1, badp), EBADF,
              "io_submit bad fd EBADF");
    bad = cb;
    bad.aio_lio_opcode = 99;
    CHECK_ERR(syscall(SYS_io_submit, ctx, 1, badp), EINVAL,
              "io_submit bad opcode EINVAL");
    bad = cb;
    bad.aio_offset = -1;
    CHECK_ERR(syscall(SYS_io_submit, ctx, 1, badp), EINVAL,
              "io_submit negative offset EINVAL");

    /* A bad user buffer is reported in the event. */
    bad = cb;
    bad.aio_buf = 1;
    bad.aio_data = 0x3333;
    r = syscall(SYS_io_submit, ctx, 1, badp);
    CHECK(r == 1, "io_submit bad buffer accepted");
    r = syscall(SYS_io_getevents, ctx, 1, 1, &ev, &zero);
    CHECK(r == 1 && ev.res == -EFAULT, "io_submit bad buffer event EFAULT");

    /* Partial submission: second iocb pointer is invalid. */
    struct iocb ok = cb;
    ok.aio_data = 0x4444;
    struct iocb *partial[2] = {&ok, (struct iocb *)0x8};
    errno = 0;
    r = syscall(SYS_io_submit, ctx, 2, partial);
    CHECK(r == 1, "io_submit partial count");
    r = syscall(SYS_io_getevents, ctx, 1, 1, &ev, &zero);
    CHECK(r == 1 && ev.data == 0x4444, "partial event");

    CHECK_ERR(syscall(SYS_io_getevents, ctx, 2, 1, &ev, &zero), EINVAL,
              "io_getevents min>nr EINVAL");
    r = syscall(SYS_io_getevents, ctx, 1, 1, &ev, &zero);
    CHECK(r == 0, "io_getevents empty timeout 0");
    CHECK_ERR(syscall(SYS_io_cancel, ctx, &cb, &ev), EINVAL,
              "io_cancel completed EINVAL");
    CHECK_ERR(syscall(SYS_io_cancel, 0, &cb, &ev), EINVAL,
              "io_cancel ctx 0 EINVAL");

    /* A context belongs to its address space: the fork child cannot use it. */
    pid_t pid = fork();
    if (pid == 0) {
        errno = 0;
        long cr = syscall(SYS_io_getevents, ctx, 0, 1, &ev, &zero);
        if (cr == -1 && errno == EINVAL) _exit(0);
        _exit(1);
    }
    int status = 0;
    if (pid > 0) {
        waitpid(pid, &status, 0);
        CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0,
              "fork child io context EINVAL");
    }

    CHECK_OK(syscall(SYS_io_destroy, ctx), "io_destroy");
    CHECK_ERR(syscall(SYS_io_destroy, ctx), EINVAL, "io_destroy again EINVAL");
    CHECK_ERR(syscall(SYS_io_destroy, 0), EINVAL, "io_destroy(0) EINVAL");
    close(fd);
    unlink(p);
    printf("FILEABI-AIO-OK\n");
}

/* Permission errors from the new calls, exercised as an unprivileged uid. */
static void test_permissions(void) {
    const char *p = tmp_path("fileabi-perm");
    int fd = open(p, O_RDWR | O_CREAT | O_TRUNC, 0600);
    CHECK(fd >= 0, "perm: create root-owned file");
    if (fd >= 0) {
        CHECK(write(fd, "x", 1) == 1, "perm: fill");
        close(fd);
    }
    pid_t pid = fork();
    if (pid == 0) {
        int dfd = open("/tmp", O_RDONLY | O_DIRECTORY);
        if (setuid(65534) != 0) _exit(2);
        errno = 0;
        long r = syscall(SYS_truncate, p, 0);
        int ok = (r == -1 && errno == EACCES);
        unsigned char hb[8 + 128];
        memset(hb, 0, sizeof(hb));
        *(uint32_t *)hb = 8;
        errno = 0;
        long h = dfd >= 0
                     ? syscall(SYS_open_by_handle_at, dfd, hb, 0)
                     : -1;
        if (!(h == -1 && errno == EPERM)) ok = 0;
        if (dfd >= 0) close(dfd);
        _exit(ok ? 0 : 1);
    }
    int status = 0;
    if (pid > 0) {
        waitpid(pid, &status, 0);
        CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0,
              "unprivileged truncate EACCES / open_by_handle_at EPERM");
    }
    unlink(p);
    printf("FILEABI-PERM-OK\n");
}

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    test_truncate_creat();
    test_ftruncate_after_fchmod();
    test_mknod();
    test_getdents();
    test_readahead_sync();
    test_utimes();
    test_epoll_refs();
    test_eventfd_epoll();
    test_vmsplice();
    test_vectored();
    test_remap();
    test_cachestat();
    test_handles();
    test_aio();
    test_permissions();
    if (failures != 0) {
        printf("FILEABI-FAILED %d\n", failures);
        return 1;
    }
    printf("FILEABI-OK\n");
    return 0;
}
