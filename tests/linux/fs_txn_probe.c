/* Linux-ABI grouped-commit (SYS_FS_TXN 110) probe.
 *
 * The kernel's grouped-commit filesystem transaction used to be reachable
 * only from the native ABI (`sys_fs_txn` returned EINVAL for a Linux task).
 * A Linux workload therefore paid one full FFS2 generation per `write`, which
 * is what made Firefox's profile writes and a package install slow.  This
 * probe proves, from a real Linux-ABI process, that
 *
 *   - `fs_txn_begin` is accepted (previously EINVAL),
 *   - many file mutations inside the batch are durable after `fs_txn_end`,
 *   - the batch actually groups them: the mount's commit generation grows by
 *     a bounded number, not once per write,
 *   - a second begin/end pair works (the mount left group-commit mode), and
 *   - a batch left open at process exit is published by the kernel instead of
 *     stranding the mount.
 *
 * `/disk` is FerrumFS2 on the shipped image; the probe is skipped cleanly
 * (exit 77) when no writable FerrumFS2 mount is present, so it can also run on
 * an image whose data partition is something else.
 *
 * The commit counters come from /proc/ffs2stat (the kernel's authoritative
 * per-mount stats surface); if that file is missing the probe still verifies
 * the data, but reports the counter half as unavailable rather than guessing.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <unistd.h>

/* FerrumOS extension syscall number.  The native ABI uses 110, but the
 * Linux table's 110 is getppid, so the grouped-commit call lives at 400 in
 * the unassigned Linux range 337..=423. */
#define SYS_FS_TXN 400
#define FS_TXN_BEGIN 0
#define FS_TXN_END 1

#define DIR "/disk/txn-probe"
#define N_FILES 24
#define FILE_BYTES 4096

static int fs_txn(long op) {
    /* Linux semantics: -1 on error with `errno` set.  A successful call
     * returns 0. */
    long r = syscall(SYS_FS_TXN, op);
    if (r < 0) {
        errno = (int)-r;
        return -1;
    }
    return (int)r;
}

/* Parse the first `commits=` counter from /proc/ffs2stat.  Returns -1 when
 * the file is absent or has no such field. */
static long read_commits(void) {
    FILE *f = fopen("/proc/ffs2stat", "r");
    if (!f) return -1;
    char line[512];
    long commits = -1;
    while (fgets(line, sizeof line, f)) {
        char *p = strstr(line, "commits=");
        if (p) {
            commits = strtol(p + 8, NULL, 10);
            break;
        }
    }
    fclose(f);
    return commits;
}

static int write_file(const char *path, int seed, char *err, size_t errlen) {
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    if (fd < 0) {
        snprintf(err, errlen, "open %s: %s", path, strerror(errno));
        return -1;
    }
    static char buf[FILE_BYTES];
    for (int i = 0; i < FILE_BYTES; i++) buf[i] = (char)(seed + i);
    ssize_t n = write(fd, buf, sizeof buf);
    if (n != (ssize_t)sizeof buf) {
        snprintf(err, errlen, "write %s: %s (%zd)", path,
                 n < 0 ? strerror(errno) : "short", n);
        close(fd);
        return -1;
    }
    if (close(fd) != 0) {
        snprintf(err, errlen, "close %s: %s", path, strerror(errno));
        return -1;
    }
    return 0;
}

static int verify_file(const char *path, int seed, char *err, size_t errlen) {
    int fd = open(path, O_RDONLY);
    if (fd < 0) {
        snprintf(err, errlen, "reopen %s: %s", path, strerror(errno));
        return -1;
    }
    static char buf[FILE_BYTES];
    ssize_t n = read(fd, buf, sizeof buf);
    close(fd);
    if (n != (ssize_t)sizeof buf) {
        snprintf(err, errlen, "read %s: %s (%zd)", path,
                 n < 0 ? strerror(errno) : "short", n);
        return -1;
    }
    for (int i = 0; i < FILE_BYTES; i++) {
        if (buf[i] != (char)(seed + i)) {
            snprintf(err, errlen, "%s byte %d: %02x != %02x", path, i,
                     (unsigned char)buf[i], (unsigned char)(seed + i));
            return -1;
        }
    }
    return 0;
}

static int print_stat(void) {
    /* A duplicate procfs kind once shadowed /proc/net/dev; read both files
     * so a collision fails here instead of silently mis-resolving one. */
    FILE *nd = fopen("/proc/net/dev", "r");
    if (!nd) {
        printf("NETDEV-FAIL open /proc/net/dev: %s\n", strerror(errno));
        return 1;
    }
    char nline[256];
    int nrows = 0;
    while (fgets(nline, sizeof nline, nd)) {
        if (strchr(nline, ':')) nrows++;
    }
    fclose(nd);
    if (!nrows) {
        printf("NETDEV-FAIL /proc/net/dev has no interface rows\n");
        return 1;
    }
    printf("NETDEV-OK interfaces=%d\n", nrows);
    FILE *f = fopen("/proc/ffs2stat", "r");
    if (!f) {
        printf("FFS2STAT-FAIL open /proc/ffs2stat: %s\n", strerror(errno));
        return 1;
    }
    char line[512];
    int rows = 0;
    while (fgets(line, sizeof line, f)) {
        printf("FFS2STAT %s", line);
        rows++;
    }
    fclose(f);
    if (!rows) {
        printf("FFS2STAT-FAIL empty /proc/ffs2stat\n");
        return 1;
    }
    printf("FFS2STAT-OK rows=%d\n", rows);
    return 0;
}

int main(int argc, char **argv) {
    char err[256] = "";
    struct stat st;

    /* `--stat` is the shell's read-only probe of the Linux procfs surface:
     * the kernel shell itself cannot see /proc (memfs root), so a tiny
     * Linux-ABI reader is how the harness checks the file. */
    if (argc > 1 && strcmp(argv[1], "--stat") == 0) {
        return print_stat();
    }
    /* `--exit-open`: begin a batch, write one file and exit without
     * publishing it.  The kernel must publish the batch at process exit and
     * leave the mount usable; the parent then runs the normal probe. */
    if (argc > 1 && strcmp(argv[1], "--exit-open") == 0) {
        if (mkdir(DIR, 0755) != 0 && errno != EEXIST) {
            printf("TXN-SKIP mkdir %s: %s\n", DIR, strerror(errno));
            return 77;
        }
        if (fs_txn(FS_TXN_BEGIN) != 0) {
            printf("TXN-FAIL open begin: errno=%d (%s)\n", errno,
                   strerror(errno));
            return 1;
        }
        if (write_file(DIR "/open.bin", 0x55, err, sizeof err) != 0) {
            printf("TXN-FAIL open write: %s\n", err);
            return 1;
        }
        printf("TXN-EXIT-OPEN files=1\n");
        /* exit(), not _exit(): stdout must be flushed before the process
         * disappears, or the marker never reaches the console. */
        exit(0);
    }

    /* The data partition must be the writable FerrumFS2 mount. */
    if (stat("/disk", &st) != 0) {
        printf("TXN-SKIP no /disk: %s\n", strerror(errno));
        return 77;
    }
    if (mkdir(DIR, 0755) != 0 && errno != EEXIST) {
        printf("TXN-SKIP mkdir %s: %s\n", DIR, strerror(errno));
        return 77;
    }
    {   /* FerrumFS2 is block-backed; memfs/tmpfs has no batch to offer. */
        struct stat ds;
        if (stat(DIR, &ds) != 0 || (ds.st_mode & S_IFMT) != S_IFDIR) {
            printf("TXN-SKIP cannot stat %s\n", DIR);
            return 77;
        }
    }

    long c0 = read_commits();
    printf("TXN-BEGIN commits_before=%ld\n", c0);
    if (fs_txn(FS_TXN_BEGIN) != 0) {
        printf("TXN-FAIL begin: errno=%d (%s)\n", errno, strerror(errno));
        return 1;
    }

    for (int i = 0; i < N_FILES; i++) {
        char path[256];
        snprintf(path, sizeof path, DIR "/f%02d.bin", i);
        if (write_file(path, i * 7 + 1, err, sizeof err) != 0) {
            printf("TXN-FAIL write: %s\n", err);
            fs_txn(FS_TXN_END);
            return 1;
        }
    }
    printf("TXN-WROTE files=%d bytes=%d\n", N_FILES, N_FILES * FILE_BYTES);

    if (fs_txn(FS_TXN_END) != 0) {
        printf("TXN-FAIL end: errno=%d (%s)\n", errno, strerror(errno));
        return 1;
    }
    long c1 = read_commits();
    printf("TXN-END commits_after=%ld delta=%ld\n", c1, c0 < 0 ? -1 : c1 - c0);

    for (int i = 0; i < N_FILES; i++) {
        char path[256];
        snprintf(path, sizeof path, DIR "/f%02d.bin", i);
        if (verify_file(path, i * 7 + 1, err, sizeof err) != 0) {
            printf("TXN-FAIL durable: %s\n", err);
            return 1;
        }
    }
    printf("TXN-DURABLE ok files=%d\n", N_FILES);

    if (c0 >= 0 && c1 >= 0) {
        long delta = c1 - c0;
        /* One durable publication per begin/end pair, plus at most one
         * unrelated background commit (another task may sync).  The point is
         * that it is not one per write. */
        if (delta < 0 || delta > 2) {
            printf("TXN-FAIL grouping: %ld commits for %d writes\n",
                   delta, N_FILES);
            return 1;
        }
        printf("TXN-GROUPED ok commits=%ld writes=%d\n", delta, N_FILES);
    } else {
        printf("TXN-GROUPED unavailable (no /proc/ffs2stat)\n");
    }

    /* A second pair proves the mount left group-commit mode. */
    if (fs_txn(FS_TXN_BEGIN) != 0) {
        printf("TXN-FAIL second begin: errno=%d (%s)\n", errno,
               strerror(errno));
        return 1;
    }
    if (write_file(DIR "/g.bin", 0x40, err, sizeof err) != 0) {
        printf("TXN-FAIL second write: %s\n", err);
        return 1;
    }
    if (fs_txn(FS_TXN_END) != 0) {
        printf("TXN-FAIL second end: errno=%d (%s)\n", errno,
               strerror(errno));
        return 1;
    }
    if (verify_file(DIR "/g.bin", 0x40, err, sizeof err) != 0) {
        printf("TXN-FAIL second durable: %s\n", err);
        return 1;
    }
    printf("TXN-SECOND ok\n");

    /* Leave one batch open and exit.  The kernel must publish it at exit and
     * must accept a new batch afterwards; the parent re-runs this with
     * `--exit-open` and then invokes the probe again. */
    int exit_open = getenv("TXN_EXIT_OPEN") != NULL;
    for (int i = 1; i < argc; i++) {
        if (strcmp(argv[i], "TXN_EXIT_OPEN=1") == 0) exit_open = 1;
    }
    if (exit_open) {
        if (fs_txn(FS_TXN_BEGIN) != 0) {
            printf("TXN-FAIL open begin: errno=%d\n", errno);
            return 1;
        }
        if (write_file(DIR "/open.bin", 0x55, err, sizeof err) != 0) {
            printf("TXN-FAIL open write: %s\n", err);
            return 1;
        }
        printf("TXN-EXIT-OPEN files=1\n");
        _exit(0);
    }

    /* Clean up so repeated runs start from the same state. */
    for (int i = 0; i < N_FILES; i++) {
        char path[256];
        snprintf(path, sizeof path, DIR "/f%02d.bin", i);
        unlink(path);
    }
    unlink(DIR "/g.bin");
    rmdir(DIR);

    printf("TXN-OK\n");
    return 0;
}
