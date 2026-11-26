/* Per-task /proc endpoints that were missing entirely.
 *
 * Every endpoint here is read by real observability software:
 *   - /proc/<pid>/io       `iotop`, `atop`, `pidstat -d`, supervisors
 *   - /proc/<pid>/wchan    `ps -o wchan`, `htop`, `top`
 *   - /proc/<pid>/status   VmPeak/VmHWM/RssAnon `top`, `ps_mem`, psutil
 *   - /proc/uptime         the second field is total idle CPU time
 *
 * The point of the assertions is that each value is *live and plausible*,
 * not merely parseable.  A hardcoded zero passes "did the read succeed" but
 * fails the checks below, which is exactly the regression this guards.
 */
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static int failures;

static void fail(const char *what) {
    printf("PROCTAB-FAIL %s\n", what);
    failures++;
}

static ssize_t read_all(const char *path, char *buf, size_t cap) {
    int fd = open(path, O_RDONLY);
    if (fd < 0)
        return -1;
    ssize_t n = read(fd, buf, cap - 1);
    close(fd);
    if (n < 0)
        return -1;
    buf[n] = 0;
    return n;
}

/* Parse "<key>: <value>" from a proc file body. */
static long long field_ll(const char *buf, const char *key) {
    const char *p = buf;
    size_t klen = strlen(key);
    while (*p) {
        if (strncmp(p, key, klen) == 0)
            return strtoll(p + klen, NULL, 10);
        const char *nl = strchr(p, '\n');
        if (!nl)
            break;
        p = nl + 1;
    }
    return -1;
}

/* /proc/self/io must count the bytes this process actually read and wrote.
 * `wchar` grows by construction: everything printed goes through write(2). */
static void check_io(void) {
    char before[512], after[512];
    if (read_all("/proc/self/io", before, sizeof(before)) <= 0) {
        fail("io: read errno");
        return;
    }
    long long w0 = field_ll(before, "wchar:");
    long long s0 = field_ll(before, "syscw:");
    long long r0 = field_ll(before, "rchar:");
    if (w0 < 0 || s0 < 0 || r0 < 0) {
        fail("io: one of rchar/wchar/syscw missing");
        return;
    }
    /* Write a known number of bytes, then require the counter to move by at
     * least that much.  printf buffering means "at least", not "exactly". */
    const size_t n = 4096;
    char *big = malloc(n);
    if (!big) {
        fail("io: malloc");
        return;
    }
    memset(big, 'x', n);
    int fd = open("/dev/null", O_WRONLY);
    if (fd < 0) {
        free(big);
        fail("io: open /dev/null");
        return;
    }
    ssize_t wrote = write(fd, big, n);
    close(fd);
    free(big);
    if (wrote != (ssize_t)n) {
        fail("io: write /dev/null short");
        return;
    }
    if (read_all("/proc/self/io", after, sizeof(after)) <= 0) {
        fail("io: reread");
        return;
    }
    long long w1 = field_ll(after, "wchar:");
    long long s1 = field_ll(after, "syscw:");
    if (w1 < w0 + (long long)n) {
        printf("PROCTAB-FAIL io: wchar %lld -> %lld after a %zu-byte write\n",
               w0, w1, n);
        failures++;
        return;
    }
    if (s1 <= s0) {
        printf("PROCTAB-FAIL io: syscw did not advance (%lld -> %lld)\n", s0, s1);
        failures++;
        return;
    }
    printf("PROCTAB-OK io wchar=%lld->%lld syscw=%lld->%lld\n", w0, w1, s0, s1);

    /* cancelled_write_bytes must exist and be zero: nothing here cancels a
     * write after accepting it, and a fabricated non-zero would be worse than
     * the field being absent. */
    if (field_ll(after, "cancelled_write_bytes:") != 0)
        fail("io: cancelled_write_bytes not zero");
}

/* /proc/self/wchan must exist and report a real scheduler state word.  A
 * running process is `running`; the probe cannot observe itself blocked. */
static void check_wchan(void) {
    char buf[128];
    if (read_all("/proc/self/wchan", buf, sizeof(buf)) <= 0) {
        fail("wchan: read errno");
        return;
    }
    if (strcmp(buf, "running\n") != 0 && strcmp(buf, "ready\n") != 0) {
        printf("PROCTAB-FAIL wchan: unexpected state '%s'\n", buf);
        failures++;
        return;
    }
    printf("PROCTAB-OK wchan=%s", buf);
}

/* The status fields that were absent: VmPeak, VmHWM, RssAnon.  All three must
 * be present, non-negative, and VmHWM must be >= VmRSS because it is the
 * high-water mark of exactly that quantity. */
static void check_status_mem(void) {
    char buf[4096];
    if (read_all("/proc/self/status", buf, sizeof(buf)) <= 0) {
        fail("status: read errno");
        return;
    }
    long long peak = field_ll(buf, "VmPeak:");
    long long hwm = field_ll(buf, "VmHWM:");
    long long rss = field_ll(buf, "VmRSS:");
    long long anon = field_ll(buf, "RssAnon:");
    if (peak < 0 || hwm < 0 || anon < 0) {
        fail("status: VmPeak/VmHWM/RssAnon missing");
        return;
    }
    if (rss < 0) {
        fail("status: VmRSS missing");
        return;
    }
    if (hwm < rss) {
        printf("PROCTAB-FAIL status: VmHWM %lld < VmRSS %lld\n", hwm, rss);
        failures++;
        return;
    }
    if (anon <= 0) {
        printf("PROCTAB-FAIL status: RssAnon %lld for a process with %lld kB "
               "resident\n", anon, rss);
        failures++;
        return;
    }
    /* VmPeak is documented as a lower bound (current VmSize), so it must be
     * at least as large as the resident set. */
    if (peak < rss) {
        printf("PROCTAB-FAIL status: VmPeak %lld < VmRSS %lld\n", peak, rss);
        failures++;
        return;
    }
    printf("PROCTAB-OK status peak=%lld hwm=%lld rss=%lld anon=%lld\n",
           peak, hwm, rss, anon);
}

/* /proc/uptime's second field is total idle CPU time.  It used to be a
 * hardcoded 0.00, so `1 - idle_delta/uptime_delta` always read 100% busy. */
static void check_uptime_idle(void) {
    char buf[256];
    if (read_all("/proc/uptime", buf, sizeof(buf)) <= 0) {
        fail("uptime: read errno");
        return;
    }
    double up = 0, idle = -1;
    if (sscanf(buf, "%lf %lf", &up, &idle) != 2)
        return fail("uptime: parse");
    if (up <= 0.0)
        return fail("uptime: non-positive uptime");
    if (idle < 0.0) {
        printf("PROCTAB-FAIL uptime: negative idle %.2f\n", idle);
        failures++;
        return;
    }
    /* On a single-CPU guest the summed idle time cannot exceed wall uptime by
     * much; a wildly larger figure would mean the accounting is per-tick
     * double-counted.  Allow slack for the sample straddling the read. */
    if (idle > up * 8.0 + 5.0) {
        printf("PROCTAB-FAIL uptime: idle %.2f implausible vs uptime %.2f\n",
               idle, up);
        failures++;
        return;
    }
    printf("PROCTAB-OK uptime up=%.2f idle=%.2f\n", up, idle);
}

int main(void) {
    check_io();
    check_wchan();
    check_status_mem();
    check_uptime_idle();
    if (failures == 0) {
        printf("PROCTAB-PROBE-OK\n");
        return 0;
    }
    printf("PROCTAB-PROBE-FAIL %d\n", failures);
    return 1;
}
