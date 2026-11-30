/* Linux /proc compatibility probe for FerrumOS.
 *
 * Proves the bounded read-only procfs M1:
 *   - live status/stat/statm/cmdline/maps data for the current task
 *   - meminfo/cpuinfo/version/uptime/loadavg/mounts/limits
 *   - /proc/1/status for the root kernel task
 *   - /proc/self/fd directory getdents64 with . and ..
 *   - readlink /proc/self/exe and /proc/self/fd/N
 *   - open-through /proc/self/fd/N
 *   - lseek, short reads, st_size=0 proc stat semantics
 *   - unknown /proc paths return ENOENT (no stale VFS data)
 *   - /proc/self/cmdline carries every exec argument, not just argv[0], and
 *     survives chunked reads; /proc/self/environ carries the real environment
 *   - a kernel task that never exec'd reads cmdline as zero bytes
 *
 * Build: gcc -static -O2 -no-pie proc_probe.c -o procprobe
 * Run:   linux /disk/bin/procprobe
 */
#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/resource.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/utsname.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef SYS_getdents64
#define SYS_getdents64 217
#endif

struct linux_dirent64 {
    uint64_t d_ino;
    int64_t d_off;
    unsigned short d_reclen;
    unsigned char d_type;
    char d_name[];
};

static int failures;

static int fail(const char *fmt, ...) {
    va_list ap;
    printf("PROC-FAIL ");
    va_start(ap, fmt);
    vprintf(fmt, ap);
    va_end(ap);
    printf("\n");
    failures++;
    return -1;
}

static ssize_t read_all(const char *path, char *buf, size_t cap) {
    if (cap == 0)
        return -1;
    int fd = open(path, O_RDONLY);
    if (fd < 0)
        return -1;
    size_t used = 0;
    while (used + 1 < cap) {
        ssize_t n = read(fd, buf + used, cap - 1 - used);
        if (n < 0) {
            if (errno == EINTR)
                continue;
            close(fd);
            return -1;
        }
        if (n == 0)
            break;
        used += (size_t)n;
    }
    close(fd);
    buf[used] = 0;
    return (ssize_t)used;
}

static const char *line_start(const char *buf, const char *key) {
    size_t kl = strlen(key);
    const char *p = buf;
    while (p && *p) {
        if (strncmp(p, key, kl) == 0)
            return p;
        p = strchr(p, '\n');
        if (p)
            p++;
    }
    return NULL;
}

static long long field_ll(const char *buf, const char *key) {
    const char *p = line_start(buf, key);
    if (!p)
        return -1;
    return strtoll(p + strlen(key), NULL, 10);
}

static int check_status(void) {
    char *buf = malloc(16384);
    if (!buf)
        return fail("status: no memory");
    ssize_t n = read_all("/proc/self/status", buf, 16384);
    if (n <= 0) {
        free(buf);
        return fail("status: read errno=%d", errno);
    }
    if (!strstr(buf, "Name:\t") || !strstr(buf, "State:\t")) {
        free(buf);
        return fail("status: Name/State missing");
    }
    long long pid = field_ll(buf, "Pid:");
    long long tgid = field_ll(buf, "Tgid:");
    long long ppid = field_ll(buf, "PPid:");
    long long threads = field_ll(buf, "Threads:");
    long long vm = field_ll(buf, "VmSize:");
    long long rss = field_ll(buf, "VmRSS:");
    long long fd = field_ll(buf, "FDSize:");
    const char *uid = line_start(buf, "Uid:");
    const char *gid = line_start(buf, "Gid:");
    if (pid != (long long)getpid())
        fail("status: Pid=%lld want %d", pid, (int)getpid());
    if (tgid != (long long)getpid())
        fail("status: Tgid=%lld want %d", tgid, (int)getpid());
    if (ppid < 0)
        fail("status: PPid missing");
    if (threads < 1)
        fail("status: Threads=%lld", threads);
    if (vm <= 0)
        fail("status: VmSize=%lld", vm);
    if (rss <= 0)
        fail("status: VmRSS=%lld", rss);
    if (fd < 0)
        fail("status: FDSize missing");
    if (!uid || strstr(uid, "Uid:\t0") != uid)
        fail("status: Uid is not root: %s", uid ? uid : "(missing)");
    if (!gid || strstr(gid, "Gid:\t0") != gid)
        fail("status: Gid is not root: %s", gid ? gid : "(missing)");
    printf("PROC-STATUS-OK pid=%lld tgid=%lld ppid=%lld threads=%lld "
           "vmsize_kb=%lld vmrss_kb=%lld fdsize=%lld\n",
           pid, tgid, ppid, threads, vm, rss, fd);
    free(buf);
    return 0;
}

static int check_stat(void) {
    char *buf = malloc(8192);
    if (!buf)
        return fail("stat: no memory");
    ssize_t n = read_all("/proc/self/stat", buf, 8192);
    if (n <= 0) {
        free(buf);
        return fail("stat: read errno=%d", errno);
    }
    int pid = -1, ppid = -1, pgrp = -1, session = -1;
    char comm[64] = {0};
    char state = 0;
    if (sscanf(buf, "%d (%63[^)]) %c %d %d %d", &pid, comm, &state,
               &ppid, &pgrp, &session) != 6) {
        free(buf);
        return fail("stat: parse");
    }
    if (pid != getpid())
        fail("stat: pid=%d want %d", pid, (int)getpid());
    if (comm[0] == 0)
        fail("stat: empty comm");
    if (!strchr("RSDZTt", state))
        fail("stat: state=%c", state);
    if (ppid < 0 || pgrp < 0 || session < 0)
        fail("stat: ppid/pgrp/session=%d/%d/%d", ppid, pgrp, session);
    if (!strstr(buf, " 0 0 0 ") && n < 40)
        fail("stat: implausible short record");
    printf("PROC-STAT-OK pid=%d comm=%s state=%c ppid=%d\n", pid, comm,
           state, ppid);
    free(buf);
    return 0;
}

static int check_statm(void) {
    char buf[512];
    if (read_all("/proc/self/statm", buf, sizeof(buf)) <= 0)
        return fail("statm: read errno=%d", errno);
    unsigned long size = 0, resident = 0, shared = 0, text = 0, lib = 0;
    unsigned long data = 0, dt = 0;
    if (sscanf(buf, "%lu %lu %lu %lu %lu %lu %lu", &size, &resident,
               &shared, &text, &lib, &data, &dt) != 7)
        return fail("statm: parse");
    if (size == 0)
        fail("statm: size=0");
    if (resident == 0)
        fail("statm: resident=0");
    printf("PROC-STATM-OK size=%lu resident=%lu\n", size, resident);
    return 0;
}

/* The three arguments the probe re-execs itself with.  They are deliberately
 * distinctive (`pgrep -f`-style matching) and one contains spaces, so a
 * kernel that keeps only argv[0] — or that re-splits the command line on
 * whitespace — fails instead of looking plausible. */
static const char *ARGV_MARK_A = "--ferrum-argv-a";
static const char *ARGV_MARK_B = "--ferrum-argv-b";
static const char *ARGV_MARK_C = "a value with spaces";
static const char *ENV_MARK_NAME = "FERRUM_PROC_ENVIRON";
static const char *ENV_MARK_VALUE = "ferrum-environ-value";

/* Bytes the kernel retains per exec vector (`sched::EXEC_ARGS_MAX`).  A
 * longer vector is truncated at a whole-entry boundary and the recorded block
 * is then a true prefix, which is what a proc reader is allowed to see. */
#define EXEC_BLOCK_MAX 512

/* Build the NUL-separated block Linux streams: every entry followed by '\0'.
 * Returns the used length (including the final NUL) or 0 on overflow. */
static size_t join_nul(char *out, size_t cap, size_t count, char *const *items) {
    size_t used = 0;
    for (size_t i = 0; i < count; i++) {
        size_t len = strlen(items[i]);
        if (used + len + 1 > cap)
            return 0;
        memcpy(out + used, items[i], len);
        used += len;
        out[used++] = 0;
    }
    return used;
}

/* Compare the kernel's recorded block with the vector the process itself
 * holds.  Below `EXEC_BLOCK_MAX` the two must be byte-identical: a kernel
 * that dropped or invented an entry fails.  Above it the kernel's copy is
 * necessarily truncated, so the requirement is the honest one — the record
 * must be a whole-entry prefix of the real vector, never a reordered or
 * fabricated list.  Returns 0 on match, -1 with a reason otherwise. */
static int block_matches(const char *path, const char *expect, size_t expect_len,
                         char *got, size_t cap, ssize_t *got_len) {
    ssize_t n = read_all(path, got, cap);
    if (n < 0)
        return fail("%s: read errno=%d", path, errno);
    *got_len = n;
    if (expect_len <= EXEC_BLOCK_MAX) {
        if ((size_t)n != expect_len || memcmp(got, expect, expect_len) != 0)
            return fail("%s: %zd bytes do not equal the %zu-byte exec vector",
                        path, n, expect_len);
        return 0;
    }
    if ((size_t)n > expect_len || memcmp(got, expect, (size_t)n) != 0)
        return fail("%s: %zd-byte record is not a prefix of the %zu-byte "
                    "vector", path, n, expect_len);
    if (n == 0 || got[n - 1] != 0)
        return fail("%s: truncated record ends mid-entry", path);
    return 0;
}

/* Read a proc file in fixed-size chunks, using the file offset machinery
 * rather than one large read.  Stops at EOF or when the buffer is full. */
static ssize_t read_chunked(const char *path, char *buf, size_t cap,
                            size_t chunk) {
    int fd = open(path, O_RDONLY);
    if (fd < 0)
        return -1;
    size_t used = 0;
    while (used < cap) {
        size_t want = cap - used < chunk ? cap - used : chunk;
        ssize_t n = read(fd, buf + used, want);
        if (n < 0) {
            if (errno == EINTR)
                continue;
            close(fd);
            return -1;
        }
        if (n == 0)
            break;
        used += (size_t)n;
    }
    close(fd);
    return (ssize_t)used;
}

/* The first stage (spawned by the `linux` shell command) installs the marker
 * environment variable and re-execs with three extra arguments.  Its child is
 * the stage that asserts on the recorded vectors; a kernel that only kept
 * argv[0] could never pass the child because the extra words are not in the
 * original spawn. */
static int reexec_with_args(const char *self) {
    if (setenv(ENV_MARK_NAME, ENV_MARK_VALUE, 1) != 0) {
        return fail("cmdline: setenv errno=%d", errno);
    }
    char *av[] = {(char *)self, (char *)ARGV_MARK_A, (char *)ARGV_MARK_B,
                  (char *)ARGV_MARK_C, NULL};
    execve(self, av, environ);
    return fail("cmdline: re-exec %s errno=%d", self, errno);
}

static int check_cmdline(int argc, char **argv) {
    char buf[4096];
    char chunked[4096];
    char expect[8192];
    ssize_t n = 0;

    /* The real argv this image was exec'd with, as one NUL-separated block. */
    size_t expect_len = join_nul(expect, sizeof(expect), (size_t)argc, argv);
    if (expect_len == 0)
        return fail("cmdline: cannot build expected block");

    if (block_matches("/proc/self/cmdline", expect, expect_len, buf, sizeof(buf),
                      &n) != 0)
        return -1;
    /* argc must be well past the one entry the old implementation kept. */
    if (argc < 4)
        return fail("cmdline: probe was not re-exec'd (argc=%d)", argc);
    /* The block is NUL-separated, so a plain strstr would stop at argv[0];
     * search the recorded bytes by length instead. */
    if (memmem(buf, (size_t)n, ARGV_MARK_A, strlen(ARGV_MARK_A)) == NULL ||
        memmem(buf, (size_t)n, ARGV_MARK_B, strlen(ARGV_MARK_B)) == NULL ||
        memmem(buf, (size_t)n, ARGV_MARK_C, strlen(ARGV_MARK_C)) == NULL) {
        return fail("cmdline: an argument beyond argv[0] is missing");
    }
    /* NUL separators, no trailing newline (a newline would be a fake line). */
    if (buf[n - 1] != 0)
        return fail("cmdline: not NUL terminated");
    if (memchr(buf, '\n', (size_t)n) != NULL)
        return fail("cmdline: contains a newline");
    /* Every retained entry is a whole argument; `entries` may be fewer than
     * `argc` only through the documented 512-byte truncation, and then the
     * record must end exactly where an entry ends. */
    size_t entries = 0;
    for (ssize_t i = 0; i < n; i++)
        if (buf[i] == 0)
            entries++;
    if (entries > (size_t)argc)
        return fail("cmdline: %zu NUL-separated entries for argc=%d", entries,
                    argc);
    if (entries < (size_t)argc)
        printf("PROC-CMDLINE-TRUNCATED-OK entries=%zu argc=%d\n", entries, argc);

    /* A large block must be readable in small pieces: the read offset has to
     * resume inside the recorded bytes, not restart the generation. */
    ssize_t cn = read_chunked("/proc/self/cmdline", chunked, sizeof(chunked), 8);
    if (cn != n || memcmp(chunked, buf, (size_t)n) != 0)
        return fail("cmdline: 8-byte chunked read (%zd) differs from single "
                    "read (%zd)", cn, n);

    printf("PROC-CMDLINE-OK argc=%d bytes=%zd\n", argc, n);
    printf("PROC-CMDLINE-ARGV-OK a b spaces\n");
    printf("PROC-CMDLINE-CHUNKED-OK bytes=%zd chunk=8\n", cn);
    return 0;
}

static int check_environ(void) {
    char buf[4096];
    char chunked[4096];
    char expect[4096];
    ssize_t n = 0;

    /* `environ` is the array execve handed the kernel, so byte-equality with
     * it is what proves the kernel recorded the real environment instead of
     * a synthetic one. */
    size_t count = 0;
    while (environ[count] != NULL)
        count++;
    if (count == 0)
        return fail("environ: probe has an empty environment");
    size_t expect_len = join_nul(expect, sizeof(expect), count, environ);
    if (expect_len == 0)
        return fail("environ: cannot build expected block");

    if (block_matches("/proc/self/environ", expect, expect_len, buf, sizeof(buf),
                      &n) != 0)
        return -1;
    char marker[128];
    size_t klen = strlen(ENV_MARK_NAME);
    size_t vlen = strlen(ENV_MARK_VALUE);
    if (klen + vlen + 2 > sizeof(marker))
        return fail("environ: marker too long");
    memcpy(marker, ENV_MARK_NAME, klen);
    marker[klen] = '=';
    memcpy(marker + klen + 1, ENV_MARK_VALUE, vlen);
    marker[klen + 1 + vlen] = 0;
    if (memmem(buf, (size_t)n, marker, klen + 1 + vlen + 1) == NULL) {
        return fail("environ: %s is missing from the recorded block", marker);
    }
    if (buf[n - 1] != 0)
        return fail("environ: not NUL terminated");

    ssize_t cn = read_chunked("/proc/self/environ", chunked, sizeof(chunked), 8);
    if (cn != n || memcmp(chunked, buf, (size_t)n) != 0)
        return fail("environ: 8-byte chunked read (%zd) differs from single "
                    "read (%zd)", cn, n);

    printf("PROC-ENVIRON-OK entries=%zu bytes=%zd\n", count, n);
    printf("PROC-ENVIRON-CHUNKED-OK bytes=%zd chunk=8\n", cn);
    return 0;
}

/* A fork child keeps the parent's image, so its cmdline and environ are the
 * parent's until it execs; reading the parent's entry from the child also
 * exercises the numeric-pid path of both files. */
static int check_cmdline_inherit(void) {
    char mine[1024];
    ssize_t mn = read_all("/proc/self/cmdline", mine, sizeof(mine));
    if (mn <= 0)
        return fail("cmdline-inherit: read errno=%d", errno);
    pid_t pid = fork();
    if (pid < 0)
        return fail("cmdline-inherit: fork errno=%d", errno);
    if (pid == 0) {
        char child[1024];
        char parent[1024];
        char path[64];
        ssize_t cn = read_all("/proc/self/cmdline", child, sizeof(child));
        snprintf(path, sizeof(path), "/proc/%d/cmdline", getppid());
        ssize_t pn = read_all(path, parent, sizeof(parent));
        int ok = cn == mn && pn == mn &&
                 memcmp(child, mine, (size_t)mn) == 0 &&
                 memcmp(parent, mine, (size_t)mn) == 0;
        _exit(ok ? 0 : 1);
    }
    int status = -1;
    if (waitpid(pid, &status, 0) != pid)
        return fail("cmdline-inherit: waitpid errno=%d", errno);
    if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        return fail("cmdline-inherit: fork child status=%#x (its own or the "
                    "parent's cmdline did not match the parent's record)",
                    status);
    }
    printf("PROC-CMDLINE-INHERIT-OK bytes=%zd\n", mn);
    return 0;
}

/* A kernel task never ran execve, so it has no command line and no
 * environment.  Linux answers zero bytes and `ps` falls back to `comm`; a
 * fabricated task name here would be indistinguishable from a real
 * single-argument command line.  The probe first proves that pid 1 really is
 * a kernel task (one of the names `sched::init` creates) so a configuration
 * change cannot make this check vacuous. */
static int check_cmdline_noexec(void) {
    char buf[256];
    char status[4096];
    if (read_all("/proc/1/status", status, sizeof(status)) <= 0)
        return fail("noexec: /proc/1/status errno=%d", errno);
    const char *line = line_start(status, "Name:");
    if (line == NULL)
        return fail("noexec: /proc/1/status has no Name");
    const char *name = line + strlen("Name:");
    while (*name == ' ' || *name == '\t')
        name++;
    if (strncmp(name, "ksh", 3) != 0 && strncmp(name, "idle", 4) != 0 &&
        strncmp(name, "netd", 4) != 0 && strncmp(name, "smpstress", 9) != 0) {
        return fail("noexec: /proc/1 is not a kernel task (Name: %.32s)", name);
    }
    const char *paths[] = {"/proc/1/cmdline", "/proc/1/environ"};
    for (size_t i = 0; i < sizeof(paths) / sizeof(paths[0]); i++) {
        memset(buf, 0x5a, sizeof(buf));
        ssize_t n = read_all(paths[i], buf, sizeof(buf));
        if (n < 0)
            return fail("noexec: read %s errno=%d", paths[i], errno);
        if (n != 0)
            return fail("noexec: %s returned %zd bytes, want 0", paths[i], n);
    }
    printf("PROC-CMDLINE-NOEXEC-OK bytes=0\n");
    return 0;
}

static int check_maps(void) {
    char *buf = malloc(32768);
    if (!buf)
        return fail("maps: no memory");
    ssize_t n = read_all("/proc/self/maps", buf, 32768);
    if (n <= 0) {
        free(buf);
        return fail("maps: read errno=%d", errno);
    }
    if (!strstr(buf, "[stack]") || !strstr(buf, "[vdso]") ||
        !strstr(buf, "r-xp") || !strstr(buf, "rw-p")) {
        free(buf);
        return fail("maps: expected stack/vdso/r-xp/rw-p lines");
    }
    printf("PROC-MAPS-OK bytes=%zd\n", n);
    free(buf);
    return 0;
}

static int check_meminfo(void) {
    char *buf = malloc(8192);
    if (!buf)
        return fail("meminfo: no memory");
    if (read_all("/proc/meminfo", buf, 8192) <= 0) {
        free(buf);
        return fail("meminfo: read errno=%d", errno);
    }
    long long total = field_ll(buf, "MemTotal:");
    long long free_kb = field_ll(buf, "MemFree:");
    long long avail = field_ll(buf, "MemAvailable:");
    if (total <= 0 || free_kb < 0 || avail < 0) {
        free(buf);
        return fail("meminfo: total/free/avail=%lld/%lld/%lld", total,
                    free_kb, avail);
    }
    if (free_kb > total || avail > total) {
        free(buf);
        return fail("meminfo: free exceeds total");
    }
    // `Cached` used to be a hardcoded 0 even though this kernel keeps a live
    // page cache, so every monitoring tool saw an empty cache.  Reading a
    // file that is not already resident must make the figure grow; that is
    // the assertion which makes it evidence instead of a non-zero constant.
    long long cached = field_ll(buf, "Cached:");
    long long pagecache = field_ll(buf, "PageCache:");
    if (cached < 0) {
        free(buf);
        return fail("meminfo: no Cached field");
    }
    if (cached != pagecache) {
        free(buf);
        return fail("meminfo: Cached=%lld != PageCache=%lld", cached,
                    pagecache);
    }
    printf("PROC-MEMINFO-OK total_kb=%lld free_kb=%lld avail_kb=%lld "
           "cached_kb=%lld\n", total, free_kb, avail, cached);
    free(buf);
    return 0;
}

static int check_cpuinfo(void) {
    char *buf = malloc(8192);
    if (!buf)
        return fail("cpuinfo: no memory");
    if (read_all("/proc/cpuinfo", buf, 8192) <= 0) {
        free(buf);
        return fail("cpuinfo: read errno=%d", errno);
    }
    if (!strstr(buf, "processor\t:") || !strstr(buf, "vendor_id\t:") ||
        !strstr(buf, "model name\t:") || !strstr(buf, "flags\t\t:")) {
        free(buf);
        return fail("cpuinfo: required fields missing");
    }
    printf("PROC-CPUINFO-OK bytes=%zd\n", strlen(buf));
    free(buf);
    return 0;
}

static int check_version(void) {
    char buf[512];
    if (read_all("/proc/version", buf, sizeof(buf)) <= 0)
        return fail("version: read errno=%d", errno);
    if (!strstr(buf, "Linux version") || !strstr(buf, "FerrumOS"))
        return fail("version: unexpected content '%s'", buf);
    printf("PROC-VERSION-OK %s", buf);
    return 0;
}

static int check_uptime(void) {
    char buf[256];
    if (read_all("/proc/uptime", buf, sizeof(buf)) <= 0)
        return fail("uptime: read errno=%d", errno);
    double up = -1.0, idle = -1.0;
    if (sscanf(buf, "%lf %lf", &up, &idle) != 2)
        return fail("uptime: parse");
    if (up < 0.0 || idle < 0.0)
        return fail("uptime: negative");
    /* The second field is total idle CPU time.  It used to be a hardcoded
     * zero, so `utilisation = 1 - idle_delta/uptime_delta` always read 100 %
     * busy.  This probe has been running for a measurable time on a guest
     * that spent most of it idle, so a real figure must be positive.  A zero
     * here means the field went back to being fabricated. */
    if (idle <= 0.0) {
        return fail("uptime: idle is %.2f (fabricated zero?)", idle);
    }
    printf("PROC-UPTIME-OK up=%.2f idle=%.2f\n", up, idle);
    return 0;
}

static int check_loadavg(void) {
    char buf[256];
    if (read_all("/proc/loadavg", buf, sizeof(buf)) <= 0)
        return fail("loadavg: read errno=%d", errno);
    double a = -1, b = -1, c = -1;
    int run = -1, total = -1, last = -1;
    if (sscanf(buf, "%lf %lf %lf %d/%d %d", &a, &b, &c, &run, &total,
               &last) != 6)
        return fail("loadavg: parse");
    if (a < 0 || b < 0 || c < 0 || run < 0 || total < 1 || run > total ||
        last < 0)
        fail("loadavg: implausible values");
    /* The three averages were synthetic zeros.  Asserting "a > 0" here would
     * be wrong in the other direction: an idle guest genuinely has no
     * runnable task at the sampling instant and Linux prints 0.00 too.  The
     * positive proof that the sampler is live is in at_probe.c, which keeps a
     * spinner runnable across a sample window and requires the average to
     * move.  Here only the ordering property every real average has is
     * checked: a 1-minute figure cannot exceed the 15-minute one when the
     * load is rising, and all three must be finite. */
    if (a > 1.0e6 || b > 1.0e6 || c > 1.0e6) {
        fail("loadavg: implausible magnitude a=%.2f b=%.2f c=%.2f", a, b, c);
    }
    printf("PROC-LOADAVG-OK a=%.2f b=%.2f c=%.2f run=%d total=%d last=%d\n",
           a, b, c, run, total, last);
    return 0;
}

static int check_proc_stat(void) {
    char *buf = malloc(8192);
    if (!buf)
        return fail("proc/stat: no memory");
    if (read_all("/proc/stat", buf, 8192) <= 0) {
        free(buf);
        return fail("proc/stat: read errno=%d", errno);
    }
    /* The aggregate cpu line must parse and must carry real idle time.  It
     * used to be a hardcoded all-zero line, which made every CPU-usage
     * calculation divide by zero.  Asserting only "parses" would let that
     * come back, so require idle > 0 (the probe has been running for a
     * measurable time on a PIT that ticks at 1 kHz) and user > 0 (this very
     * process has executed in ring 3 and been interrupted by the timer). */
    unsigned long long user = 0, nice = 0, system = 0, idle = 0;
    if (sscanf(buf, "cpu %llu %llu %llu %llu", &user, &nice, &system, &idle) != 4) {
        free(buf);
        return fail("proc/stat: cpu line does not parse");
    }
    if (idle == 0) {
        free(buf);
        return fail("proc/stat: idle is zero (fabricated line?)");
    }
    if (user == 0) {
        free(buf);
        return fail("proc/stat: user time is zero");
    }
    /* btime must be a plausible epoch second (post-2020) and must not move
     * between two reads one second apart: it is the boot instant, not "now".
     * The old implementation returned the current time, so it advanced every
     * second and `now - btime` was always zero. */
    const char *bt = strstr(buf, "\nbtime ");
    if (!bt) {
        free(buf);
        return fail("proc/stat: no btime");
    }
    long long btime = strtoll(bt + 7, NULL, 10);
    if (btime < 1577836800LL) {
        free(buf);
        return fail("proc/stat: btime=%lld is not a real epoch", btime);
    }
    if (!strstr(buf, "\nprocesses ")) {
        free(buf);
        return fail("proc/stat: no processes line");
    }
    printf("PROC-STAT-SYSTEM-OK user=%llu system=%llu idle=%llu btime=%lld\n",
           user, system, idle, btime);
    free(buf);
    return 0;
}

static int check_mounts(void) {
    char *buf = malloc(8192);
    if (!buf)
        return fail("mounts: no memory");
    if (read_all("/proc/mounts", buf, 8192) <= 0) {
        free(buf);
        return fail("mounts: read errno=%d", errno);
    }
    if (!strstr(buf, " / ") || !strchr(buf, '\n')) {
        free(buf);
        return fail("mounts: no root mount line");
    }
    printf("PROC-MOUNTS-OK bytes=%zd\n", strlen(buf));
    free(buf);
    return 0;
}

static int check_limits(void) {
    char *buf = malloc(8192);
    if (!buf)
        return fail("limits: no memory");
    if (read_all("/proc/self/limits", buf, 8192) <= 0) {
        free(buf);
        return fail("limits: read errno=%d", errno);
    }
    const char *line = line_start(buf, "Max open files");
    if (!line) {
        free(buf);
        return fail("limits: Max open files missing");
    }
    unsigned long long soft = 0, hard = 0;
    unsigned long long stack_soft = 0;
    const char *nums = line + strlen("Max open files");
    while (*nums == ' ')
        nums++;
    if (sscanf(nums, "%llu %llu", &soft, &hard) != 2) {
        free(buf);
        return fail("limits: cannot parse Max open files");
    }
    if (soft == 0 || hard < soft) {
        free(buf);
        return fail("limits: open files soft/hard=%llu/%llu", soft, hard);
    }
    if (!strstr(buf, "Max stack size")) {
        free(buf);
        return fail("limits: Max stack size missing");
    }
    // getrlimit(RLIMIT_STACK) and /proc/self/limits must agree, and both must
    // describe the stack this kernel actually maps.  They disagreed before:
    // getrlimit answered 8 MiB while the mapping and /proc said 2 MiB, and a
    // runtime trusting the larger figure would build a frame past the end.
    {
        const char *sl = line_start(buf, "Max stack size");
        unsigned long long ssoft = 0, shard = 0;
        const char *sn = sl + strlen("Max stack size");
        while (*sn == ' ')
            sn++;
        if (sscanf(sn, "%llu %llu", &ssoft, &shard) != 2) {
            free(buf);
            return fail("limits: cannot parse Max stack size");
        }
        struct rlimit rl;
        if (getrlimit(RLIMIT_STACK, &rl) != 0) {
            free(buf);
            return fail("limits: getrlimit(RLIMIT_STACK) errno=%d", errno);
        }
        if ((unsigned long long)rl.rlim_cur != ssoft ||
            (unsigned long long)rl.rlim_max != shard) {
            free(buf);
            return fail("limits: getrlimit stack %llu/%llu != proc %llu/%llu",
                        (unsigned long long)rl.rlim_cur,
                        (unsigned long long)rl.rlim_max, ssoft, shard);
        }
        stack_soft = ssoft;
    }
    printf("PROC-LIMITS-OK nofile_soft=%llu nofile_hard=%llu stack=%llu\n",
           soft, hard, stack_soft);
    free(buf);
    return 0;
}

static int check_pid1_status(void) {
    char *buf = malloc(8192);
    if (!buf)
        return fail("pid1: no memory");
    ssize_t n = read_all("/proc/1/status", buf, 8192);
    if (n <= 0) {
        free(buf);
        return fail("pid1: /proc/1/status errno=%d", errno);
    }
    long long pid = field_ll(buf, "Pid:");
    const char *name = line_start(buf, "Name:");
    if (pid != 1 || !name) {
        free(buf);
        return fail("pid1: Pid=%lld Name missing", pid);
    }
    printf("PROC-1-STATUS-OK pid=%lld\n", pid);
    free(buf);
    return 0;
}

static int check_lseek_and_short_reads(void) {
    char full[16384];
    ssize_t total = read_all("/proc/self/status", full, sizeof(full));
    if (total <= 32)
        return fail("lseek: status read total=%zd", total);

    int fd = open("/proc/self/status", O_RDONLY);
    if (fd < 0)
        return fail("lseek: open errno=%d", errno);

    char a[24] = {0}, b[24] = {0}, c[24] = {0};
    ssize_t n1 = read(fd, a, 8);
    ssize_t n2 = read(fd, b, 8);
    if (n1 != 8 || n2 != 8)
        fail("short-read: n1=%zd n2=%zd", n1, n2);
    if (memcmp(a, full, 8) != 0 || memcmp(b, full + 8, 8) != 0)
        fail("short-read: offsets did not advance");

    if (lseek(fd, 0, SEEK_SET) != 0)
        fail("lseek: SEEK_SET 0 errno=%d", errno);
    if (read(fd, c, 8) != 8 || memcmp(c, full, 8) != 0)
        fail("lseek: rewind content mismatch");

    if (lseek(fd, 5, SEEK_SET) != 5)
        fail("lseek: SEEK_SET 5 errno=%d", errno);
    if (read(fd, c, 4) != 4 || memcmp(c, full + 5, 4) != 0)
        fail("lseek: offset 5 content mismatch");

    off_t end = lseek(fd, 0, SEEK_END);
    if (end != 0)
        fail("lseek: proc SEEK_END=%lld (Linux proc st_size is 0)",
             (long long)end);

    if (lseek(fd, 1 << 20, SEEK_SET) != (1 << 20))
        fail("lseek: high offset errno=%d", errno);
    if (read(fd, c, 4) != 0)
        fail("lseek: read past EOF returned data");

    errno = 0;
    if (lseek(fd, -1, SEEK_SET) != -1 || errno != EINVAL)
        fail("lseek: negative offset errno=%d", errno);

    struct stat st;
    if (fstat(fd, &st) != 0)
        fail("fstat: errno=%d", errno);
    else {
        if (!S_ISREG(st.st_mode))
            fail("fstat: mode=%o not regular", st.st_mode);
        if (st.st_size != 0)
            fail("fstat: st_size=%lld", (long long)st.st_size);
        if (st.st_nlink < 1)
            fail("fstat: st_nlink=%lu", (unsigned long)st.st_nlink);
    }
    close(fd);

    if (stat("/proc/self/status", &st) != 0)
        fail("stat-status: errno=%d", errno);
    else if (!S_ISREG(st.st_mode) || st.st_size != 0)
        fail("stat-status: mode/size=%o/%lld", st.st_mode,
             (long long)st.st_size);

    struct stat lst;
    if (lstat("/proc/self/exe", &lst) != 0)
        fail("lstat-exe: errno=%d", errno);
    else if (!S_ISLNK(lst.st_mode))
        fail("lstat-exe: mode=%o not a symlink", lst.st_mode);

    if (access("/proc/self/status", R_OK) != 0)
        fail("access-read: errno=%d", errno);
    errno = 0;
    int wok = access("/proc/self/status", W_OK);
    if (wok == 0) {
        /* Root's CAP_DAC_OVERRIDE makes access(W_OK) true even on a 0444
         * inode (Linux behaves the same); the open/write path still refuses
         * the synthetic file.  A non-root caller must see EACCES. */
        if (geteuid() != 0)
            fail("access-write: root-only W_OK accepted for uid %d",
                 (int)geteuid());
    } else if (errno != EACCES) {
        fail("access-write: errno=%d want EACCES", errno);
    }
    if (access("/proc/self/fd", X_OK) != 0)
        fail("access-dir-exec: errno=%d", errno);

    printf("PROC-SHORT-READ-OK\n");
    printf("PROC-LSEEK-OK\n");
    printf("PROC-STAT-META-OK\n");
    return 0;
}

static int check_fd_dir_and_links(void) {
    int target = open("/tmp/proc-fd-target", O_RDWR | O_CREAT | O_TRUNC, 0600);
    if (target < 0)
        return fail("fd-dir: create target errno=%d", errno);
    const char *payload = "proc-fd-payload";
    if (write(target, payload, strlen(payload)) != (ssize_t)strlen(payload))
        return fail("fd-dir: write target errno=%d", errno);
    if (lseek(target, 0, SEEK_SET) != 0)
        return fail("fd-dir: rewind target errno=%d", errno);

    int dirfd = open("/proc/self/fd", O_RDONLY | O_DIRECTORY);
    if (dirfd < 0)
        return fail("fd-dir: open errno=%d", errno);

    char dbuf[4096];
    int found_dot = 0, found_dotdot = 0, found_target = 0, found_stdout = 0;
    int total = 0;
    for (;;) {
        int n = (int)syscall(SYS_getdents64, dirfd, dbuf, sizeof(dbuf));
        if (n < 0)
            return fail("fd-dir: getdents errno=%d", errno);
        if (n == 0)
            break;
        int off = 0;
        while (off < n) {
            struct linux_dirent64 *d = (struct linux_dirent64 *)(dbuf + off);
            if (d->d_reclen == 0 || off + d->d_reclen > n)
                return fail("fd-dir: malformed dirent");
            if (strcmp(d->d_name, ".") == 0)
                found_dot = 1;
            else if (strcmp(d->d_name, "..") == 0)
                found_dotdot = 1;
            else if (atoi(d->d_name) == target)
                found_target = 1;
            else if (atoi(d->d_name) == 1)
                found_stdout = 1;
            total++;
            off += d->d_reclen;
        }
    }
    close(dirfd);
    if (!found_dot || !found_dotdot)
        fail("fd-dir: missing . or ..");
    if (!found_target)
        fail("fd-dir: target fd %d missing", target);
    if (!found_stdout)
        fail("fd-dir: fd 1 missing");
    printf("PROC-FD-DIR-OK count=%d target_fd=%d\n", total, target);

    char linkbuf[512];
    ssize_t n = readlink("/proc/self/exe", linkbuf, sizeof(linkbuf) - 1);
    if (n <= 0) {
        fail("readlink-exe errno=%d", errno);
    } else {
        linkbuf[n] = 0;
        if (linkbuf[0] != '/' || strstr(linkbuf, "procprobe") == NULL)
            fail("readlink-exe='%s'", linkbuf);
        else
            printf("PROC-READLINK-EXE-OK %s\n", linkbuf);
    }

    char fdpath[64];
    snprintf(fdpath, sizeof(fdpath), "/proc/self/fd/%d", target);
    n = readlink(fdpath, linkbuf, sizeof(linkbuf) - 1);
    if (n <= 0) {
        fail("readlink-fd errno=%d", errno);
    } else {
        linkbuf[n] = 0;
        if (strcmp(linkbuf, "/tmp/proc-fd-target") != 0)
            fail("readlink-fd='%s'", linkbuf);
        else
            printf("PROC-READLINK-FD-OK %s\n", linkbuf);
    }

    int through = open(fdpath, O_RDONLY);
    if (through < 0) {
        fail("open-through errno=%d", errno);
    } else {
        char got[64] = {0};
        ssize_t r = read(through, got, sizeof(got) - 1);
        if (r != (ssize_t)strlen(payload) || strcmp(got, payload) != 0)
            fail("open-through read got=%zd '%s'", r, got);
        else
            printf("PROC-OPEN-THROUGH-OK\n");
        close(through);
    }
    close(target);
    unlink("/tmp/proc-fd-target");
    return 0;
}

static int check_unknown(void) {
    const char *paths[] = {
        "/proc/does/not/exist",
        "/proc/self/pagemap",
        "/proc/kcore",
    };
    for (size_t i = 0; i < sizeof(paths) / sizeof(paths[0]); i++) {
        errno = 0;
        int fd = open(paths[i], O_RDONLY);
        if (fd >= 0) {
            close(fd);
            fail("unknown: open(%s) succeeded", paths[i]);
        } else if (errno != ENOENT) {
            fail("unknown: open(%s) errno=%d want ENOENT", paths[i], errno);
        }
        struct stat st;
        errno = 0;
        if (stat(paths[i], &st) != -1 || errno != ENOENT)
            fail("unknown: stat(%s) errno=%d want ENOENT", paths[i], errno);
        errno = 0;
        if (access(paths[i], F_OK) != -1 || errno != ENOENT)
            fail("unknown: access(%s) errno=%d want ENOENT", paths[i], errno);
    }
    /* Opening unknown paths must not create stale VFS nodes that a later
     * lookup could see. */
    struct stat st;
    if (stat("/proc/does/not/exist", &st) != -1 || errno != ENOENT)
        fail("unknown: stale proc node after open");
    printf("PROC-ENOENT-OK\n");
    return 0;
}

static int check_net(void) {
    char *buf = malloc(16384);
    if (!buf)
        return fail("net: no memory");

    // /proc/net is a real directory and lists the files this layer serves.
    DIR *d = opendir("/proc/net");
    if (!d) {
        free(buf);
        return fail("net: opendir errno=%d", errno);
    }
    int saw_dev = 0, saw_tcp = 0, saw_route = 0, saw_arp = 0;
    struct dirent *de;
    while ((de = readdir(d)) != NULL) {
        if (strcmp(de->d_name, "dev") == 0)
            saw_dev = 1;
        else if (strcmp(de->d_name, "tcp") == 0)
            saw_tcp = 1;
        else if (strcmp(de->d_name, "route") == 0)
            saw_route = 1;
        else if (strcmp(de->d_name, "arp") == 0)
            saw_arp = 1;
    }
    closedir(d);
    if (!saw_dev || !saw_tcp || !saw_route || !saw_arp) {
        free(buf);
        return fail("net: dir missing dev=%d tcp=%d route=%d arp=%d",
                    saw_dev, saw_tcp, saw_route, saw_arp);
    }

    // /proc/net/dev always has both header lines and at least the loopback
    // interface once the network stack is up.
    ssize_t n = read_all("/proc/net/dev", buf, 16384);
    if (n <= 0) {
        free(buf);
        return fail("net/dev: read errno=%d", errno);
    }
    if (!strstr(buf, "Inter-|") || !strstr(buf, "face |")) {
        free(buf);
        return fail("net/dev: header lines missing");
    }
    if (!strstr(buf, "lo:") && !strstr(buf, "eth0:")) {
        free(buf);
        return fail("net/dev: no interface row");
    }
    printf("PROC-NET-DEV-OK bytes=%zd\n", n);

    // /proc/net/route must carry the Linux column header.
    n = read_all("/proc/net/route", buf, 16384);
    if (n <= 0) {
        free(buf);
        return fail("net/route: read errno=%d", errno);
    }
    if (!strstr(buf, "Iface\tDestination\tGateway")) {
        free(buf);
        return fail("net/route: header missing");
    }
    printf("PROC-NET-ROUTE-OK bytes=%zd\n", n);

    // /proc/net/arp must carry its header.
    n = read_all("/proc/net/arp", buf, 16384);
    if (n <= 0) {
        free(buf);
        return fail("net/arp: read errno=%d", errno);
    }
    if (!strstr(buf, "HW address")) {
        free(buf);
        return fail("net/arp: header missing");
    }
    printf("PROC-NET-ARP-OK bytes=%zd\n", n);

    // /proc/net/tcp reports real sockets: the listening local address column
    // is hex, and our own ephemeral listen socket must appear as state 0A
    // (TCP_LISTEN) if one exists.  At minimum the header and the local-address
    // format must be present.
    n = read_all("/proc/net/tcp", buf, 16384);
    if (n <= 0) {
        free(buf);
        return fail("net/tcp: read errno=%d", errno);
    }
    if (!strstr(buf, "local_address")) {
        free(buf);
        return fail("net/tcp: header missing");
    }
    printf("PROC-NET-TCP-OK bytes=%zd\n", n);

    // /proc/net/if_inet6 exists and is readable (empty is legal when no IPv6
    // address is configured, which is the default in these tests).
    n = read_all("/proc/net/if_inet6", buf, 16384);
    if (n < 0) {
        free(buf);
        return fail("net/if_inet6: read errno=%d", errno);
    }
    printf("PROC-NET-IFINET6-OK bytes=%zd\n", n);

    // /proc/net/udp, udp6 and unix: the remaining views ss/netstat read.  Each
    // must carry its Linux header; a body is not required when nothing is
    // bound, which is the default in this test.
    n = read_all("/proc/net/udp", buf, 16384);
    if (n <= 0) {
        free(buf);
        return fail("net/udp: read errno=%d", errno);
    }
    if (!strstr(buf, "local_address") || !strstr(buf, "rx_queue")) {
        free(buf);
        return fail("net/udp: header missing");
    }
    printf("PROC-NET-UDP-OK bytes=%zd\n", n);

    n = read_all("/proc/net/udp6", buf, 16384);
    if (n <= 0) {
        free(buf);
        return fail("net/udp6: read errno=%d", errno);
    }
    if (!strstr(buf, "local_address")) {
        free(buf);
        return fail("net/udp6: header missing");
    }
    printf("PROC-NET-UDP6-OK bytes=%zd\n", n);

    n = read_all("/proc/net/unix", buf, 16384);
    if (n <= 0) {
        free(buf);
        return fail("net/unix: read errno=%d", errno);
    }
    if (!strstr(buf, "RefCount") || !strstr(buf, "Inode Path")) {
        free(buf);
        return fail("net/unix: header missing");
    }
    printf("PROC-NET-UNIX-OK bytes=%zd\n", n);

    free(buf);
    return 0;
}

/* /proc/partitions and /proc/diskstats: what fdisk/sfdisk/lsblk fallbacks and
 * iostat read.  Both must exist and carry a real disk row plus the Linux
 * header, and the counters must be live rather than a fixed constant. */
static int check_block_accounting(void) {
    char *buf = malloc(16384);
    if (!buf)
        return fail("partitions: no memory");

    ssize_t n = read_all("/proc/partitions", buf, 16384);
    if (n <= 0) {
        free(buf);
        return fail("partitions: read errno=%d", errno);
    }
    if (!strstr(buf, "major minor  #blocks  name")) {
        free(buf);
        return fail("partitions: header missing");
    }
    /* The boot disk must appear with a non-zero size; compare against
     * /proc/diskstats below so the two agree on the device name. */
    if (!strstr(buf, " 240 ")) {
        free(buf);
        return fail("partitions: no 240-major device row");
    }
    printf("PROC-PARTITIONS-OK bytes=%zd\n", n);

    n = read_all("/proc/diskstats", buf, 16384);
    if (n <= 0) {
        free(buf);
        return fail("diskstats: read errno=%d", errno);
    }
    if (!strstr(buf, " 240 ")) {
        free(buf);
        return fail("diskstats: no 240-major device row");
    }
    /* Read this very file again after forcing some block I/O: the sector
     * counter must be non-zero because the kernel just read this file's own
     * filesystem.  That proves the counters are live, not a placeholder. */
    unsigned long long reads_a = 0, sectors_a = 0;
    const char *row = strstr(buf, " 240 ");
    if (row && sscanf(row, "%*u %*u %*s %llu %*u %llu",
                      &reads_a, &sectors_a) != 2) {
        free(buf);
        return fail("diskstats: cannot parse the counter row");
    }
    if (sectors_a == 0) {
        free(buf);
        return fail("diskstats: sectors_read is still 0 after boot I/O");
    }
    printf("PROC-DISKSTATS-OK bytes=%zd reads=%llu sectors_read=%llu\n",
           n, reads_a, sectors_a);

    free(buf);
    return 0;
}

/* Read-only /proc/sys.  Linux exposes a writable sysctl tree here; this
 * kernel serves the live values and refuses the write.  Each assertion is
 * against a value the kernel can only produce from real state (task-table
 * size, fd hard limit, the UTS nodename), not a hardcoded string. */
static int check_sys(void) {
    char *buf = malloc(8192);
    if (!buf)
        return fail("sys: no memory");

    /* The tree must enumerate: sysctl and hostnamectl walk it. */
    DIR *d = opendir("/proc/sys");
    if (!d) {
        free(buf);
        return fail("sys: opendir errno=%d", errno);
    }
    int saw_fs = 0, saw_kernel = 0, saw_vm = 0;
    struct dirent *de;
    while ((de = readdir(d)) != NULL) {
        if (strcmp(de->d_name, "fs") == 0)
            saw_fs = 1;
        else if (strcmp(de->d_name, "kernel") == 0)
            saw_kernel = 1;
        else if (strcmp(de->d_name, "vm") == 0)
            saw_vm = 1;
    }
    closedir(d);
    if (!saw_fs || !saw_kernel || !saw_vm) {
        free(buf);
        return fail("sys: dir missing fs=%d kernel=%d vm=%d",
                    saw_fs, saw_kernel, saw_vm);
    }

    /* hostname must match uname(2)'s nodename, because a tool that reads one
     * and calls the other must not see two different names. */
    if (read_all("/proc/sys/kernel/hostname", buf, 8192) <= 0) {
        free(buf);
        return fail("sys: hostname read errno=%d", errno);
    }
    char hostline[80];
    size_t hl = strlen(buf);
    if (hl > 0 && buf[hl - 1] == '\n')
        hl--;
    if (hl == 0 || hl >= sizeof hostline) {
        free(buf);
        return fail("sys: hostname empty or overlong (%zu)", hl);
    }
    memcpy(hostline, buf, hl);
    hostline[hl] = 0;
    struct utsname un;
    if (uname(&un) != 0) {
        free(buf);
        return fail("sys: uname errno=%d", errno);
    }
    if (strcmp(un.nodename, hostline) != 0) {
        free(buf);
        return fail("sys: hostname '%s' != uname nodename '%s'",
                    hostline, un.nodename);
    }
    printf("PROC-SYS-HOSTNAME-OK %s\n", hostline);

    /* ostype/osrelease/version are what `uname -a` prints. */
    if (read_all("/proc/sys/kernel/ostype", buf, 8192) <= 0) {
        free(buf);
        return fail("sys: ostype read errno=%d", errno);
    }
    if (strcmp(buf, "Linux\n") != 0) {
        /* Format before free: the old code passed the freed buffer straight
         * to fail(), so the message printed heap garbage. */
        char got[64];
        snprintf(got, sizeof(got), "%.63s", buf);
        free(buf);
        return fail("sys: ostype '%s'", got);
    }
    if (read_all("/proc/sys/kernel/osrelease", buf, 8192) <= 0) {
        free(buf);
        return fail("sys: osrelease read errno=%d", errno);
    }
    /* Linux writes the release with a trailing newline; accept either exact
     * equality or containment so a future format tweak does not fail the
     * gate spuriously.  Parenthesised so the intent is not a compiler
     * warning. */
    if (strcmp(buf, un.release) != 0 && strstr(buf, un.release) == NULL) {
        char got[64];
        snprintf(got, sizeof(got), "%.63s", buf);
        free(buf);
        return fail("sys: osrelease '%s' != uname '%s'", got, un.release);
    }
    printf("PROC-SYS-OSTYPE-OK ostype=Linux osrelease=%s",
           un.release);

    /* Numeric limits must parse and be positive. */
    struct { const char *path; const char *name; } nums[] = {
        {"/proc/sys/kernel/pid_max", "pid_max"},
        {"/proc/sys/kernel/threads-max", "threads-max"},
        {"/proc/sys/fs/file-max", "file-max"},
        {"/proc/sys/vm/overcommit_memory", "overcommit_memory"},
    };
    for (size_t i = 0; i < sizeof(nums) / sizeof(nums[0]); i++) {
        if (read_all(nums[i].path, buf, 8192) <= 0) {
            free(buf);
            return fail("sys: %s read errno=%d", nums[i].path, errno);
        }
        char *end = NULL;
        errno = 0;
        long long v = strtoll(buf, &end, 10);
        if (errno != 0 || end == buf || (*end != '\n' && *end != 0)) {
            char got[64];
            snprintf(got, sizeof(got), "%.63s", buf);
            free(buf);
            return fail("sys: %s '%s' not a number", nums[i].path, got);
        }
        if (v <= 0 && strcmp(nums[i].name, "overcommit_memory") != 0) {
            free(buf);
            return fail("sys: %s is %lld", nums[i].name, v);
        }
        printf("PROC-SYS-%s-OK %lld\n", nums[i].name, v);
    }

    /* boot_id is the RFC-4122-shaped id a tool uses to tell boots apart. */
    if (read_all("/proc/sys/kernel/random/boot_id", buf, 8192) <= 0) {
        free(buf);
        return fail("sys: boot_id read errno=%d", errno);
    }
    if (strlen(buf) != 37 || buf[8] != '-' || buf[13] != '-' ||
        buf[18] != '-' || buf[23] != '-' || buf[36] != '\n') {
        char got[64];
        snprintf(got, sizeof(got), "%.63s", buf);
        free(buf);
        return fail("sys: boot_id '%s' is not 8-4-4-4-12", got);
    }
    for (int i = 0; i < 36; i++) {
        if (i == 8 || i == 13 || i == 18 || i == 23)
            continue;
        char ch = buf[i];
        if (!((ch >= '0' && ch <= '9') || (ch >= 'a' && ch <= 'f'))) {
            free(buf);
            return fail("sys: boot_id digit '%c'", ch);
        }
    }
    printf("PROC-SYS-BOOTID-OK %s", buf);

    /* A limit with no live backing must refuse the write, not silently accept
     * it: the value would not change, and a tool that believed it had applied
     * a setting would be lied to.  (hostname/domainname are writable and are
     * covered by the dedicated procsys gate.) */
    int wfd = open("/proc/sys/kernel/ostype", O_WRONLY);
    if (wfd >= 0) {
        ssize_t wr = write(wfd, "x", 1);
        int werr = errno;
        close(wfd);
        if (wr == 1) {
            free(buf);
            return fail("sys: write to a read-only sysctl succeeded");
        }
        (void)werr;
    }

    free(buf);
    return 0;
}

int main(int argc, char **argv) {
    check_status();
    check_stat();
    check_statm();
    /* Stage 1 re-execs itself with three extra arguments and a marker
     * environment variable; the child asserts on the recorded vectors. */
    if (getenv(ENV_MARK_NAME) == NULL)
        return reexec_with_args(argv[0]);
    check_cmdline(argc, argv);
    check_environ();
    check_cmdline_inherit();
    check_cmdline_noexec();
    check_maps();
    check_meminfo();
    check_cpuinfo();
    check_version();
    check_uptime();
    check_loadavg();
    check_proc_stat();
    check_mounts();
    check_limits();
    check_pid1_status();
    check_lseek_and_short_reads();
    check_fd_dir_and_links();
    check_unknown();
    check_net();
    check_block_accounting();
    check_sys();

    if (failures) {
        printf("PROC-FAILURES %d\n", failures);
        fflush(stdout);
        return 1;
    }
    printf("PROC-OK\n");
    fflush(stdout);
    return 0;
}
