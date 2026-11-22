/*
 * POSIX timestamp probe for FerrumOS's Linux ABI.
 *
 * Proves:
 *   - a fresh memfs (/tmp) file reports a post-2020, non-zero mtime in stat(2);
 *   - utimensat(2) sets exact atime/mtime seconds (nanoseconds are not stored);
 *   - futimens(2), including UTIME_OMIT/UTIME_NOW, updates the right field;
 *   - statx(2) maps atime/mtime/ctime into the x86_64 statx layout;
 *   - a FerrumFS1 (/disk) file keeps its timestamp across close/re-stat;
 *   - an optional mounted FFS2 (/mnt/ffs) and FAT32 (/mnt/fat) follow their
 *     documented timestamp mappings;
 *   - ENOENT and a bad user times pointer return the expected errno.
 *
 * Build: gcc -static -O2 -no-pie utime_probe.c -o utimeprobe
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <time.h>
#include <utime.h>
#include <unistd.h>

#ifndef UTIME_NOW
#define UTIME_NOW ((1l << 30) - 1l)
#endif
#ifndef UTIME_OMIT
#define UTIME_OMIT ((1l << 30) - 2l)
#endif
#ifndef AT_EMPTY_PATH
#define AT_EMPTY_PATH 0x1000
#endif

#define POST_2020 1577836800L
#define FIXED_ATIME 1600000000L
#define FIXED_MTIME 1600000100L
#define FIXED_UTIME 1600000200L

static int failures;

static void fail(const char *what, const char *detail) {
    failures++;
    printf("UTIME-FAIL %s%s%s\n", what, detail ? ": " : "",
           detail ? detail : "");
}

static int write_file(const char *path) {
    int fd = open(path, O_CREAT | O_TRUNC | O_WRONLY, 0644);
    if (fd < 0) {
        fail(path, strerror(errno));
        return -1;
    }
    if (write(fd, "utime\n", 6) != 6) {
        fail(path, "short write");
        close(fd);
        return -1;
    }
    close(fd);
    return 0;
}

static int stat_path(const char *path, struct stat *st) {
    if (stat(path, st) != 0) {
        fail(path, strerror(errno));
        return -1;
    }
    return 0;
}

static void check_times(const char *tag, const struct stat *st,
                        long atime, long mtime) {
    if (atime >= 0 && st->st_atime != atime) {
        char d[128];
        snprintf(d, sizeof(d), "atime=%ld want %ld", (long)st->st_atime, atime);
        fail(tag, d);
    }
    if (mtime >= 0 && st->st_mtime != mtime) {
        char d[128];
        snprintf(d, sizeof(d), "mtime=%ld want %ld", (long)st->st_mtime, mtime);
        fail(tag, d);
    }
}

static void fresh_file(const char *path, const char *tag) {
    struct stat st;
    if (write_file(path) != 0)
        return;
    if (stat_path(path, &st) != 0)
        return;
    if (st.st_mtime < POST_2020) {
        char d[128];
        snprintf(d, sizeof(d), "mtime=%ld (not post-2020)",
                 (long)st.st_mtime);
        fail(tag, d);
    } else if (st.st_mtime == 0 || st.st_atime == 0 || st.st_ctime == 0) {
        fail(tag, "zero timestamp in stat");
    } else {
        printf("UTIME-FRESH %s atime=%ld mtime=%ld ctime=%ld\n", tag,
               (long)st.st_atime, (long)st.st_mtime, (long)st.st_ctime);
    }
}

/* Returns 0 when the optional mountpoint exists. */
static int have_dir(const char *path) {
    struct stat st;
    return stat(path, &st) == 0 && S_ISDIR(st.st_mode) ? 0 : -1;
}

static void probe_path(const char *dir, const char *name, const char *tag,
                       int fat) {
    char path[256];
    struct stat st;
    struct timespec ts[2];
    snprintf(path, sizeof(path), "%s/%s", dir, name);
    if (write_file(path) != 0)
        return;
    if (stat_path(path, &st) != 0)
        return;
    if (st.st_mtime < POST_2020) {
        char d[128];
        snprintf(d, sizeof(d), "fresh mtime=%ld (not post-2020)",
                 (long)st.st_mtime);
        fail(tag, d);
    }
    ts[0].tv_sec = FIXED_ATIME;
    ts[0].tv_nsec = 0;
    ts[1].tv_sec = FIXED_MTIME;
    ts[1].tv_nsec = 0;
    if (utimensat(AT_FDCWD, path, ts, 0) != 0) {
        fail(tag, strerror(errno));
        return;
    }
    if (stat_path(path, &st) != 0)
        return;
    if (fat) {
        /* FAT32 stores only the DOS write time; stat reports it for all
         * three POSIX fields (documented lossy mapping). */
        check_times(tag, &st, FIXED_MTIME, FIXED_MTIME);
        if (st.st_ctime != FIXED_MTIME)
            fail(tag, "ctime does not mirror the DOS write time");
    } else {
        check_times(tag, &st, FIXED_ATIME, FIXED_MTIME);
    }
    printf("UTIME-%s-OK atime=%ld mtime=%ld ctime=%ld\n", tag,
           (long)st.st_atime, (long)st.st_mtime, (long)st.st_ctime);
}

int main(void) {
    const char *tmp_path = "/tmp/utime-probe";
    struct stat st;
    struct timespec ts[2];

    /* 1. Fresh memfs file: non-zero, post-2020 metadata. */
    fresh_file(tmp_path, "TMP");
    if (stat_path(tmp_path, &st) == 0 &&
        st.st_mtime >= POST_2020 && st.st_atime != 0 && st.st_ctime != 0)
        printf("UTIME-TMP-OK\n");

    /* 2. utimensat with two explicit timestamps. */
    ts[0].tv_sec = FIXED_ATIME;
    ts[0].tv_nsec = 0;
    ts[1].tv_sec = FIXED_MTIME;
    ts[1].tv_nsec = 0;
    if (utimensat(AT_FDCWD, tmp_path, ts, 0) != 0) {
        fail("UTIME-SET", strerror(errno));
    } else if (stat_path(tmp_path, &st) == 0) {
        check_times("UTIME-SET", &st, FIXED_ATIME, FIXED_MTIME);
        if (st.st_ctime < POST_2020)
            fail("UTIME-SET", "ctime did not advance to the current clock");
        else
            printf("UTIME-SET-OK atime=%ld mtime=%ld ctime=%ld\n",
                   (long)st.st_atime, (long)st.st_mtime, (long)st.st_ctime);
    }

    /* 3. statx maps atime/mtime/ctime into the documented offsets. */
    {
        struct statx sx;
        memset(&sx, 0, sizeof(sx));
        if (statx(AT_FDCWD, tmp_path, 0, STATX_BASIC_STATS, &sx) != 0) {
            fail("UTIME-STATX", strerror(errno));
        } else if (sx.stx_atime.tv_sec != FIXED_ATIME ||
                   sx.stx_mtime.tv_sec != FIXED_MTIME ||
                   sx.stx_ctime.tv_sec < POST_2020) {
            char d[160];
            snprintf(d, sizeof(d), "a=%ld m=%ld c=%ld",
                     (long)sx.stx_atime.tv_sec, (long)sx.stx_mtime.tv_sec,
                     (long)sx.stx_ctime.tv_sec);
            fail("UTIME-STATX", d);
        } else {
            printf("UTIME-STATX-OK a=%ld m=%ld c=%ld\n",
                   (long)sx.stx_atime.tv_sec, (long)sx.stx_mtime.tv_sec,
                   (long)sx.stx_ctime.tv_sec);
        }
    }

    /* 4. futimens: first pin both fields, then UTIME_OMIT atime + UTIME_NOW
     * mtime.  atime must stay put and mtime must move to the wall clock. */
    {
        int fd = open(tmp_path, O_RDWR);
        if (fd < 0) {
            fail("UTIME-FUTIMENS", strerror(errno));
        } else {
            struct stat before;
            if (fstat(fd, &before) != 0) {
                fail("UTIME-FUTIMENS", strerror(errno));
            } else {
                ts[0].tv_sec = FIXED_ATIME + 50;
                ts[0].tv_nsec = 0;
                ts[1].tv_sec = FIXED_MTIME + 50;
                ts[1].tv_nsec = 0;
                if (futimens(fd, ts) != 0) {
                    fail("UTIME-FUTIMENS", strerror(errno));
                } else {
                    ts[0].tv_sec = 0;
                    ts[0].tv_nsec = UTIME_OMIT;
                    ts[1].tv_sec = 0;
                    ts[1].tv_nsec = UTIME_NOW;
                    if (futimens(fd, ts) != 0) {
                        fail("UTIME-FUTIMENS", strerror(errno));
                    } else if (fstat(fd, &before) != 0) {
                        fail("UTIME-FUTIMENS", strerror(errno));
                    } else if (before.st_atime != FIXED_ATIME + 50) {
                        char d[128];
                        snprintf(d, sizeof(d), "UTIME_OMIT atime=%ld",
                                 (long)before.st_atime);
                        fail("UTIME-FUTIMENS", d);
                    } else if (before.st_mtime <= FIXED_MTIME + 50 ||
                               before.st_mtime < POST_2020) {
                        char d[128];
                        snprintf(d, sizeof(d), "UTIME_NOW mtime=%ld",
                                 (long)before.st_mtime);
                        fail("UTIME-FUTIMENS", d);
                    } else {
                        printf("UTIME-FUTIMENS-OK atime=%ld mtime=%ld\n",
                               (long)before.st_atime, (long)before.st_mtime);
                    }
                }
            }
            close(fd);
        }
    }

    /* 5. Legacy utime(2) path with write permission. */
    {
        struct utimbuf ut;
        ut.actime = FIXED_UTIME;
        ut.modtime = FIXED_UTIME + 10;
        if (utime(tmp_path, &ut) != 0) {
            fail("UTIME-LEGACY", strerror(errno));
        } else if (stat_path(tmp_path, &st) == 0) {
            check_times("UTIME-LEGACY", &st, FIXED_UTIME, FIXED_UTIME + 10);
            printf("UTIME-LEGACY-OK atime=%ld mtime=%ld\n",
                   (long)st.st_atime, (long)st.st_mtime);
        }
    }

    /* 6. Error cases. */
    {
        struct timespec bad[2];
        bad[0].tv_sec = 0;
        bad[0].tv_nsec = 0;
        bad[1].tv_sec = 0;
        bad[1].tv_nsec = 0;
        errno = 0;
        if (utimensat(AT_FDCWD, "/tmp/utime-does-not-exist", bad, 0) != -1 ||
            errno != ENOENT) {
            char d[96];
            snprintf(d, sizeof(d), "ENOENT got errno=%d", errno);
            fail("UTIME-ERR", d);
        } else if (utimensat(AT_FDCWD, tmp_path,
                             (const struct timespec *)1, 0) != -1 ||
                   errno != EFAULT) {
            char d[96];
            snprintf(d, sizeof(d), "EFAULT got errno=%d", errno);
            fail("UTIME-ERR", d);
        } else if (utimensat(AT_FDCWD, tmp_path, bad, 0x8000) != -1 ||
                   errno != EINVAL) {
            char d[96];
            snprintf(d, sizeof(d), "bad flags got errno=%d", errno);
            fail("UTIME-ERR", d);
        } else {
            printf("UTIME-ERR-OK\n");
        }
    }

    /* 6b. times == NULL means both fields become the current time. */
    if (utimensat(AT_FDCWD, tmp_path, NULL, 0) != 0) {
        fail("UTIME-NULL", strerror(errno));
    } else if (stat_path(tmp_path, &st) == 0) {
        if (st.st_atime < POST_2020 || st.st_mtime < POST_2020)
            fail("UTIME-NULL", "NULL times did not use the wall clock");
        else
            printf("UTIME-NULL-OK atime=%ld mtime=%ld\n",
                   (long)st.st_atime, (long)st.st_mtime);
    }

    /* 6c. AT_EMPTY_PATH with an empty pathname operates on the descriptor. */
    {
        int fd = open(tmp_path, O_RDWR);
        if (fd < 0) {
            fail("UTIME-EMPTY", strerror(errno));
        } else {
            ts[0].tv_sec = FIXED_UTIME + 100;
            ts[0].tv_nsec = 0;
            ts[1].tv_sec = FIXED_UTIME + 110;
            ts[1].tv_nsec = 0;
            if (syscall(SYS_utimensat, fd, "", ts, AT_EMPTY_PATH) != 0) {
                fail("UTIME-EMPTY", strerror(errno));
            } else if (fstat(fd, &st) != 0) {
                fail("UTIME-EMPTY", strerror(errno));
            } else if (st.st_atime != FIXED_UTIME + 100 ||
                       st.st_mtime != FIXED_UTIME + 110) {
                char d[128];
                snprintf(d, sizeof(d), "a=%ld m=%ld", (long)st.st_atime,
                         (long)st.st_mtime);
                fail("UTIME-EMPTY", d);
            } else {
                printf("UTIME-EMPTY-OK atime=%ld mtime=%ld\n",
                       (long)st.st_atime, (long)st.st_mtime);
            }
            close(fd);
        }
    }

    /* 7. Persistent FerrumFS1: write, set, close, reopen and re-stat.
     * FerrumFS1 stores only mtime, so use one value for both arguments and
     * verify that stat mirrors it into atime/ctime. */
    fresh_file("/disk/utime-disk", "DISK");
    {
        int fd = open("/disk/utime-disk", O_RDWR);
        if (fd < 0) {
            fail("UTIME-DISK", strerror(errno));
        } else {
            ts[0].tv_sec = FIXED_MTIME;
            ts[0].tv_nsec = 0;
            ts[1].tv_sec = FIXED_MTIME;
            ts[1].tv_nsec = 0;
            if (futimens(fd, ts) != 0) {
                fail("UTIME-DISK", strerror(errno));
            }
            close(fd);
            if (stat_path("/disk/utime-disk", &st) == 0) {
                check_times("UTIME-DISK", &st, FIXED_MTIME, FIXED_MTIME);
                if (st.st_atime != st.st_mtime || st.st_ctime != st.st_mtime)
                    fail("UTIME-DISK",
                         "FerrumFS1 must mirror mtime into atime/ctime");
                else
                    printf("UTIME-DISK-OK mtime=%ld (mirrored to atime/ctime)\n",
                           (long)st.st_mtime);
            }
        }
    }

    /* 8. Optional FFS2 and FAT32 mounts supplied by the test harness. */
    if (have_dir("/mnt/ffs") == 0) {
        probe_path("/mnt/ffs", "utime-ffs", "FFS", 0);
    } else {
        printf("UTIME-FFS-SKIP no /mnt/ffs mount\n");
    }
    if (have_dir("/mnt/fat") == 0) {
        probe_path("/mnt/fat", "UTIME.TXT", "FAT", 1);
    } else {
        printf("UTIME-FAT-SKIP no /mnt/fat mount\n");
    }

    if (failures == 0) {
        printf("UTIME-PROBE-OK\n");
        return 0;
    }
    printf("UTIME-PROBE-FAILED %d\n", failures);
    return 1;
}
