/*
 * Scheduler-priority regression probe (Linux ABI).
 *
 * Two properties are asserted:
 *
 *   1. Sleeping must not change scheduling priority.  `sleep_ms` used to
 *      decrement `Task.priority` permanently on every call, so a process
 *      that slept often (nanosleep chunks a request into 10 ms sleeps, the
 *      network/PTY pollers sleep every 2-5 ms) eventually outranked the
 *      shell and every default task.  `Task.priority` is visible as field 18
 *      of /proc/self/stat.
 *
 *   2. `nice` must map to a scheduler class without inverting the kernel
 *      classes: nice 0 keeps the historical user priority 10, nice 19 is
 *      lower, nice -20 higher, and no user nice value can reach the
 *      kernel/shell/idle classes (1..6 / 31).
 *
 * Output: "PRIO <name> <value> ok|FAIL" lines and a final "PRIO-DONE pass|fail".
 */
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/resource.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

static int fails;
static int max_prio_change;

static void check(int cond, const char *name, int value)
{
    printf("PRIO %s %d %s\n", name, value, cond ? "ok" : "FAIL");
    if (!cond)
        fails++;
}

/* Field 18 (priority) of /proc/self/stat.  comm is parenthesised, so parse
 * after the last ')'.  Returns a negative sentinel on failure. */
static int stat_priority(void)
{
    char buf[1024];
    int fd = open("/proc/self/stat", O_RDONLY);
    if (fd < 0)
        return -990 - errno;
    int n = (int)read(fd, buf, sizeof(buf) - 1);
    close(fd);
    if (n <= 0)
        return -980;
    buf[n] = 0;
    char *p = strrchr(buf, ')');
    if (!p)
        return -970;
    p++;
    int field = 3;
    for (char *tok = strtok(p, " \n"); tok; tok = strtok(NULL, " \n")) {
        if (field == 18)
            return atoi(tok);
        field++;
    }
    return -960;
}

static int raw_nice(void)
{
    errno = 0;
    long v = syscall(SYS_getpriority, PRIO_PROCESS, 0);
    if (v < 0 && errno)
        return -1;
    return (int)(20 - v);
}

static void set_nice(int nice)
{
    errno = 0;
    if (syscall(SYS_setpriority, PRIO_PROCESS, 0, nice) != 0)
        printf("PRIO set-nice %d errno=%d\n", nice, errno);
}

int main(void)
{
    int base = stat_priority();
    check(base == 10, "default-priority", base);
    check(raw_nice() == 0, "default-nice", raw_nice());

    /* Sleep enough times that the old decay (one level per sleep_ms call)
     * would have pushed the task to the floor. */
    for (int i = 0; i < 40; i++) {
        struct timespec ts = {0, 2 * 1000 * 1000};
        nanosleep(&ts, NULL);
    }
    int after = stat_priority();
    check(after == base, "sleep-keeps-priority", after);

    int lo = 0;
    for (int i = 0; i < 40; i++) {
        struct timespec ts = {0, 1 * 1000 * 1000};
        uint64_t a = (uint64_t)stat_priority();
        nanosleep(&ts, NULL);
        uint64_t b = (uint64_t)stat_priority();
        if (a != (uint64_t)base || b != (uint64_t)base)
            lo++;
    }
    check(lo == 0, "no-priority-drift", lo);

    set_nice(19);
    check(raw_nice() == 19, "nice19-raw", raw_nice());
    int p19 = stat_priority();
    check(p19 == 13, "nice19-priority", p19);

    set_nice(-20);
    check(raw_nice() == -20, "nice-20-raw", raw_nice());
    int pm20 = stat_priority();
    check(pm20 == 7, "nice-20-priority", pm20);

    check(p19 > pm20, "nice-order", p19 - pm20);

    set_nice(0);
    int restored = stat_priority();
    check(restored == base && raw_nice() == 0, "restore", restored);

    /* A high-nice task must still run and make progress. */
    set_nice(19);
    unsigned long spins = 0;
    for (int i = 0; i < 200000; i++)
        spins += (unsigned long)(i * 3 + 1);
    check(spins != 0 && stat_priority() == 13, "nice19-runs", (int)(spins & 1));
    set_nice(0);

    (void)max_prio_change;
    printf("PRIO-DONE %s\n", fails == 0 ? "pass" : "fail");
    return fails == 0 ? 0 : 1;
}
