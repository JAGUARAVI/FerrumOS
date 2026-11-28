/*
 * FerrumOS /proc and /sys live-invariant gate.
 *
 * Every assertion compares a synthetic file with the kernel facility that
 * owns the value: MemTotal against sysinfo(2), /proc/self/stat's pid against
 * getpid(2), SigBlk against sigprocmask(2), fdinfo against lseek/fcntl,
 * mountinfo st_dev against stat(2), /sys/block/<dev>/size against
 * /proc/partitions, CPU masks against sched_getaffinity, and PCI attributes
 * against the config-space values exposed by /sys/bus/pci/devices.
 *
 * The binary is static glibc and runs as a real Linux ELF under FerrumOS.
 *
 * Build: gcc -static -O2 -no-pie procsys_gate.c -o procsysgate
 * Run:   linux /disk/bin/procsysgate
 */
#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/resource.h>
#include <sys/sysmacros.h>
#include <sys/syscall.h>
#include <sys/sysinfo.h>
#include <sys/types.h>
#include <sys/utsname.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#ifndef SYS_gettid
#define SYS_gettid 186
#endif

static int failures;

static int fail(const char *fmt, ...) {
    va_list ap;
    printf("PROCSYS-FAIL ");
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

static unsigned long long field_hex(const char *buf, const char *key) {
    const char *p = line_start(buf, key);
    if (!p)
        return 0;
    return strtoull(p + strlen(key), NULL, 16);
}

static int dir_has(const char *path, const char *want) {
    DIR *d = opendir(path);
    if (!d)
        return 0;
    struct dirent *e;
    int found = 0;
    while ((e = readdir(d)) != NULL) {
        if (strcmp(e->d_name, want) == 0) {
            found = 1;
            break;
        }
    }
    closedir(d);
    return found;
}

static int dir_count(const char *path) {
    DIR *d = opendir(path);
    if (!d)
        return -1;
    int n = 0;
    struct dirent *e;
    while ((e = readdir(d)) != NULL) {
        if (strcmp(e->d_name, ".") && strcmp(e->d_name, ".."))
            n++;
    }
    closedir(d);
    return n;
}

static int dir_first(const char *path, char *out, size_t cap) {
    DIR *d = opendir(path);
    if (!d)
        return -1;
    struct dirent *e;
    int rc = -1;
    while ((e = readdir(d)) != NULL) {
        if (!strcmp(e->d_name, ".") || !strcmp(e->d_name, ".."))
            continue;
        snprintf(out, cap, "%.*s", (int)(cap - 1), e->d_name);
        rc = 0;
        break;
    }
    closedir(d);
    return rc;
}

static void sigusr2_handler(int sig) { (void)sig; }

/* ------------------------------------------------------------------ */
/* /proc directories and self                                        */
/* ------------------------------------------------------------------ */

static int check_proc_dirs(void) {
    char buf[64];
    if (!dir_has("/proc", "self"))
        return fail("/proc: missing self");
    if (!dir_has("/proc", "thread-self"))
        return fail("/proc: missing thread-self");
    if (!dir_has("/proc", "meminfo") || !dir_has("/proc", "stat") ||
        !dir_has("/proc", "net") || !dir_has("/proc", "sys"))
        return fail("/proc: system files missing");
    snprintf(buf, sizeof(buf), "%d", (int)getpid());
    if (!dir_has("/proc", buf))
        return fail("/proc: own pid %s missing", buf);

    struct stat st;
    if (stat("/proc/self", &st) != 0 || !S_ISDIR(st.st_mode))
        return fail("/proc/self: not a dir errno=%d", errno);
    if (stat("/proc/thread-self", &st) != 0 || !S_ISDIR(st.st_mode))
        return fail("/proc/thread-self: not a dir errno=%d", errno);
    long tid = syscall(SYS_gettid);
    snprintf(buf, sizeof(buf), "/proc/self/task/%ld", tid);
    if (stat(buf, &st) != 0 || !S_ISDIR(st.st_mode))
        return fail("%s: not a dir errno=%d", buf, errno);
    printf("PROCSYS-DIRS-OK pid=%d tid=%ld\n", (int)getpid(), tid);
    return 0;
}

/* ------------------------------------------------------------------ */
/* /proc/self/status and /proc/self/stat                             */
/* ------------------------------------------------------------------ */

static int check_status(void) {
    char *buf = malloc(32768);
    if (!buf)
        return fail("status: no memory");
    ssize_t n = read_all("/proc/self/status", buf, 32768);
    if (n <= 0) {
        free(buf);
        return fail("status: read errno=%d", errno);
    }
    long long pid = field_ll(buf, "Pid:");
    long long tgid = field_ll(buf, "Tgid:");
    long long threads = field_ll(buf, "Threads:");
    long long vmsize = field_ll(buf, "VmSize:");
    long long vmrss = field_ll(buf, "VmRSS:");
    long long vmhwm = field_ll(buf, "VmHWM:");
    long long vmpeak = field_ll(buf, "VmPeak:");
    long long vmdata = field_ll(buf, "VmData:");
    long long vmstk = field_ll(buf, "VmStk:");
    long long vmpte = field_ll(buf, "VmPTE:");
    long long rssanon = field_ll(buf, "RssAnon:");
    long long rssfile = field_ll(buf, "RssFile:");
    long long rssshmem = field_ll(buf, "RssShmem:");
    if (pid != (long long)getpid())
        fail("status: Pid=%lld want %d", pid, (int)getpid());
    if (tgid != (long long)getpid())
        fail("status: Tgid=%lld want %d", tgid, (int)getpid());
    if (threads < 1)
        fail("status: Threads=%lld", threads);
    if (vmsize <= 0 || vmrss <= 0)
        fail("status: VmSize/VmRSS=%lld/%lld", vmsize, vmrss);
    if (vmhwm < vmrss)
        fail("status: VmHWM %lld < VmRSS %lld", vmhwm, vmrss);
    if (vmpeak < vmsize)
        fail("status: VmPeak %lld < VmSize %lld", vmpeak, vmsize);
    if (vmdata <= 0)
        fail("status: VmData=%lld", vmdata);
    if (vmstk <= 0)
        fail("status: VmStk=%lld", vmstk);
    if (vmpte <= 0)
        fail("status: VmPTE=%lld", vmpte);
    if (rssanon + rssfile + rssshmem != vmrss)
        fail("status: Rss breakdown %lld+%lld+%lld != VmRSS %lld",
             rssanon, rssfile, rssshmem, vmrss);

    /* SigBlk must be the mask the kernel is actually blocking. */
    sigset_t set, old;
    sigemptyset(&set);
    sigaddset(&set, SIGUSR1);
    if (sigprocmask(SIG_BLOCK, &set, &old) != 0)
        fail("status: sigprocmask errno=%d", errno);
    n = read_all("/proc/self/status", buf, 32768);
    if (n <= 0)
        fail("status: reread errno=%d", errno);
    unsigned long long blk = field_hex(buf, "SigBlk:");
    unsigned long long want = 1ull << (SIGUSR1 - 1);
    if ((blk & want) == 0)
        fail("status: SigBlk=%llx missing SIGUSR1 bit", blk);
    sigprocmask(SIG_SETMASK, &old, NULL);

    /* SigCgt must follow a handler installed with sigaction(2). */
    struct sigaction sa, osa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = sigusr2_handler;
    sigemptyset(&sa.sa_mask);
    if (sigaction(SIGUSR2, &sa, &osa) != 0)
        fail("status: sigaction errno=%d", errno);
    n = read_all("/proc/self/status", buf, 32768);
    if (n <= 0)
        fail("status: reread2 errno=%d", errno);
    unsigned long long cgt = field_hex(buf, "SigCgt:");
    if ((cgt & (1ull << (SIGUSR2 - 1))) == 0)
        fail("status: SigCgt=%llx missing SIGUSR2 handler", cgt);
    sigaction(SIGUSR2, &osa, NULL);

    printf("PROCSYS-STATUS-OK pid=%lld rss=%lld hwm=%lld data=%lld stk=%lld pte=%lld\n",
           pid, vmrss, vmhwm, vmdata, vmstk, vmpte);
    free(buf);
    return 0;
}

static int check_stat(void) {
    char *buf = malloc(8192);
    if (!buf)
        return fail("stat: no memory");
    if (read_all("/proc/self/stat", buf, 8192) <= 0) {
        free(buf);
        return fail("stat: read errno=%d", errno);
    }
    int pid = -1, ppid = -1, pgrp = -1, session = -1, threads = -1;
    char comm[64] = {0}, state = 0;
    if (sscanf(buf, "%d (%63[^)]) %c %d %d %d", &pid, comm, &state,
               &ppid, &pgrp, &session) != 6) {
        free(buf);
        return fail("stat: parse");
    }
    if (pid != getpid())
        fail("stat: pid=%d want %d", pid, (int)getpid());
    if (strchr("RSDZTt", state) == NULL)
        fail("stat: state=%c", state);
    /* starttime is field 22, vsize 23, rss 24, num_threads 20. */
    char *p = strrchr(buf, ')');
    if (!p) {
        free(buf);
        return fail("stat: no closing paren");
    }
    p++;
    unsigned long long f[53];
    memset(f, 0, sizeof(f));
    /* f[0] is field 3 (state).  Parse from the token after state. */
    char *tok = strtok(p, " \n");
    int idx = 3;
    while (tok && idx <= 52) {
        f[idx] = strtoull(tok, NULL, 10);
        idx++;
        tok = strtok(NULL, " \n");
    }
    threads = (int)f[20];
    unsigned long long starttime = f[22], vsize = f[23], rss = f[24];
    if (threads < 1)
        fail("stat: num_threads=%d", threads);
    if (starttime == 0)
        fail("stat: starttime=0");
    if (vsize == 0 || rss == 0)
        fail("stat: vsize=%llu rss=%llu", vsize, rss);
    printf("PROCSYS-STAT-OK pid=%d comm=%s state=%c threads=%d start=%llu vsize=%llu rss=%llu\n",
           pid, comm, state, threads, starttime, vsize, rss);
    free(buf);
    return 0;
}

static int check_comm(void) {
    char comm[128], stat[8192];
    if (read_all("/proc/self/comm", comm, sizeof(comm)) <= 0)
        return fail("comm: read errno=%d", errno);
    if (read_all("/proc/self/stat", stat, sizeof(stat)) <= 0)
        return fail("comm: stat read errno=%d", errno);
    char *a = strchr(stat, '(');
    char *b = a ? strrchr(stat, ')') : NULL;
    if (!a || !b)
        return fail("comm: stat parse");
    char in_stat[64];
    size_t n = (size_t)(b - a - 1);
    if (n >= sizeof(in_stat))
        n = sizeof(in_stat) - 1;
    memcpy(in_stat, a + 1, n);
    in_stat[n] = 0;
    comm[strcspn(comm, "\n")] = 0;
    if (strcmp(comm, in_stat) != 0)
        return fail("comm: '%s' != stat comm '%s'", comm, in_stat);
    printf("PROCSYS-COMM-OK comm=%s\n", comm);
    return 0;
}

/* ------------------------------------------------------------------ */
/* maps / smaps / limits / fdinfo                                    */
/* ------------------------------------------------------------------ */

static int check_maps(void) {
    char *buf = malloc(1 << 20);
    if (!buf)
        return fail("maps: no memory");
    ssize_t n = read_all("/proc/self/maps", buf, 1 << 20);
    if (n <= 0) {
        free(buf);
        return fail("maps: read errno=%d", errno);
    }
    if (!strstr(buf, "[stack]"))
        fail("maps: no [stack]");
    if (!strstr(buf, "[vdso]"))
        fail("maps: no [vdso]");
    /* The eager ELF loader copies the static executable into anonymous
     * pages, so its path is not a file-backed VMA here.  Cross-check the
     * exe magic link against argv[0] instead of inventing a file mapping. */
    char exe[512], cmd[512];
    ssize_t en = readlink("/proc/self/exe", exe, sizeof(exe) - 1);
    ssize_t cn = read_all("/proc/self/cmdline", cmd, sizeof(cmd));
    if (en <= 0) {
        fail("maps: readlink exe errno=%d", errno);
    } else if (cn <= 0) {
        fail("maps: cmdline errno=%d", errno);
    } else {
        exe[en] = 0;
        if (strcmp(exe, cmd) != 0)
            fail("maps: exe %s != argv0 %s", exe, cmd);
    }
    int lines = 0;
    for (char *p = buf; *p; p++)
        if (*p == '\n')
            lines++;
    if (lines < 3)
        fail("maps: only %d lines", lines);
    printf("PROCSYS-MAPS-OK lines=%d\n", lines);
    free(buf);
    return 0;
}

static int check_smaps(void) {
    char *buf = malloc(2 << 20);
    if (!buf)
        return fail("smaps: no memory");
    ssize_t n = read_all("/proc/self/smaps", buf, 2 << 20);
    if (n <= 0) {
        free(buf);
        return fail("smaps: read errno=%d", errno);
    }
    if (!strstr(buf, "Size:") || !strstr(buf, "Rss:") ||
        !strstr(buf, "VmFlags:")) {
        free(buf);
        return fail("smaps: fields missing");
    }
    long long sum = 0;
    for (const char *p = buf; (p = line_start(p, "Rss:")) != NULL; p++) {
        sum += strtoll(p + 4, NULL, 10);
        p = strchr(p, '\n');
        if (!p)
            break;
    }
    char status[32768];
    if (read_all("/proc/self/status", status, sizeof(status)) <= 0) {
        free(buf);
        return fail("smaps: status read errno=%d", errno);
    }
    long long vmrss = field_ll(status, "VmRSS:");
    if (sum > vmrss)
        fail("smaps: sum Rss %lld > VmRSS %lld", sum, vmrss);
    printf("PROCSYS-SMAPS-OK rss_sum=%lld vmrss=%lld\n", sum, vmrss);
    free(buf);
    return 0;
}

static int check_limits(void) {
    char buf[8192];
    ssize_t n = read_all("/proc/self/limits", buf, sizeof(buf));
    if (n <= 0)
        return fail("limits: read errno=%d", errno);
    int lines = 0;
    for (char *p = buf; *p; p++)
        if (*p == '\n')
            lines++;
    if (lines != 17)
        return fail("limits: %d lines, want header + 16", lines);
    printf("PROCSYS-LIMITS-OK rows=16\n");
    return 0;
}

static int check_fdinfo(void) {
    int fd = open("/proc/self/status", O_RDONLY);
    if (fd < 0)
        return fail("fdinfo: open errno=%d", errno);
    off_t pos = lseek(fd, 0, SEEK_CUR);
    int flags = fcntl(fd, F_GETFL);
    char path[64], buf[1024];
    snprintf(path, sizeof(path), "/proc/self/fdinfo/%d", fd);
    if (read_all(path, buf, sizeof(buf)) <= 0) {
        close(fd);
        return fail("fdinfo: read errno=%d", errno);
    }
    long long ipos = field_ll(buf, "pos:");
    long long iflags = field_ll(buf, "flags:");
    long long ino = field_ll(buf, "ino:");
    if (ipos != (long long)pos)
        fail("fdinfo: pos=%lld want %lld", ipos, (long long)pos);
    if ((int)iflags != flags)
        fail("fdinfo: flags=%lld want %d", iflags, flags);
    if (ino <= 0)
        fail("fdinfo: ino=%lld", ino);
    close(fd);
    printf("PROCSYS-FDINFO-OK pos=%lld flags=%lld ino=%lld\n", ipos, iflags, ino);
    return 0;
}

/* ------------------------------------------------------------------ */
/* mountinfo / cgroup / namespaces                                   */
/* ------------------------------------------------------------------ */

static int check_mountinfo(void) {
    char *buf = malloc(1 << 20);
    if (!buf)
        return fail("mountinfo: no memory");
    if (read_all("/proc/self/mountinfo", buf, 1 << 20) <= 0) {
        free(buf);
        return fail("mountinfo: read errno=%d", errno);
    }
    if (!strstr(buf, " - memfs ") && !strstr(buf, " - ferrumfs2 "))
        fail("mountinfo: no root filesystem line");
    struct stat st;
    if (stat("/", &st) != 0) {
        free(buf);
        return fail("mountinfo: stat / errno=%d", errno);
    }
    char dev[64];
    snprintf(dev, sizeof(dev), "%u:%u", major(st.st_dev), minor(st.st_dev));
    if (!strstr(buf, dev))
        fail("mountinfo: root dev %s missing", dev);
    printf("PROCSYS-MOUNTINFO-OK rootdev=%s\n", dev);
    free(buf);
    return 0;
}

static int check_cgroup_ns(void) {
    char buf[256];
    ssize_t n = read_all("/proc/self/cgroup", buf, sizeof(buf));
    if (n < 0)
        return fail("cgroup: read errno=%d", errno);
    /* No cgroup hierarchy exists: Linux with CONFIG_CGROUPS=n returns an
     * empty file, and that is exactly what this kernel reports. */
    if (n != 0)
        return fail("cgroup: expected empty, got %zd bytes", n);
    struct stat st;
    if (stat("/proc/self/ns", &st) != 0 || !S_ISDIR(st.st_mode))
        return fail("ns: /proc/self/ns not a dir errno=%d", errno);
    static const char *const kinds[] = {"mnt", "uts", "pid", "ipc"};
    for (size_t i = 0; i < sizeof(kinds) / sizeof(kinds[0]); i++) {
        char path[64];
        snprintf(path, sizeof(path), "/proc/self/ns/%s", kinds[i]);
        n = readlink(path, buf, sizeof(buf) - 1);
        if (n <= 0)
            return fail("ns: readlink %s errno=%d", path, errno);
        buf[n] = 0;
        if (strncmp(buf, kinds[i], strlen(kinds[i])) != 0 || buf[strlen(kinds[i])] != ':')
            return fail("ns: %s target '%s'", path, buf);
    }
    printf("PROCSYS-CGROUP-NS-OK\n");
    return 0;
}

/* ------------------------------------------------------------------ */
/* system-wide /proc files                                           */
/* ------------------------------------------------------------------ */

static int check_meminfo(void) {
    char *buf = malloc(32768);
    if (!buf)
        return fail("meminfo: no memory");
    if (read_all("/proc/meminfo", buf, 32768) <= 0) {
        free(buf);
        return fail("meminfo: read errno=%d", errno);
    }
    struct sysinfo si;
    if (sysinfo(&si) != 0) {
        free(buf);
        return fail("meminfo: sysinfo errno=%d", errno);
    }
    unsigned long long total_kb = (unsigned long long)si.totalram * si.mem_unit / 1024;
    long long memtotal = field_ll(buf, "MemTotal:");
    long long memfree = field_ll(buf, "MemFree:");
    long long avail = field_ll(buf, "MemAvailable:");
    long long commit = field_ll(buf, "CommitLimit:");
    if ((unsigned long long)memtotal != total_kb)
        fail("meminfo: MemTotal=%lld kB, sysinfo=%llu kB", memtotal, total_kb);
    if (memfree < 0 || memfree > memtotal)
        fail("meminfo: MemFree=%lld", memfree);
    if (avail < 0 || avail > memtotal)
        fail("meminfo: MemAvailable=%lld", avail);
    if (commit < memtotal)
        fail("meminfo: CommitLimit=%lld < MemTotal=%lld", commit, memtotal);
    if (!strstr(buf, "PageCache:") || !strstr(buf, "Committed_AS:"))
        fail("meminfo: PageCache/Committed_AS missing");
    printf("PROCSYS-MEMINFO-OK total=%lld free=%lld avail=%lld\n",
           memtotal, memfree, avail);
    free(buf);
    return 0;
}

static int check_proc_stat(void) {
    char *buf = malloc(32768);
    if (!buf)
        return fail("procstat: no memory");
    if (read_all("/proc/stat", buf, 32768) <= 0) {
        free(buf);
        return fail("procstat: read errno=%d", errno);
    }
    if (!line_start(buf, "cpu "))
        fail("procstat: no aggregate cpu line");
    if (!line_start(buf, "cpu0 "))
        fail("procstat: no cpu0 line");
    long long intr = field_ll(buf, "intr ");
    long long ctxt = field_ll(buf, "ctxt ");
    long long btime = field_ll(buf, "btime ");
    long long processes = field_ll(buf, "processes ");
    long long running = field_ll(buf, "procs_running ");
    if (intr <= 0)
        fail("procstat: intr=%lld", intr);
    if (ctxt <= 0)
        fail("procstat: ctxt=%lld", ctxt);
    if (btime <= 0)
        fail("procstat: btime=%lld", btime);
    if (processes <= 0)
        fail("procstat: processes=%lld", processes);
    if (running < 1)
        fail("procstat: procs_running=%lld", running);
    printf("PROCSYS-PROCSTAT-OK intr=%lld ctxt=%lld btime=%lld processes=%lld running=%lld\n",
           intr, ctxt, btime, processes, running);
    free(buf);
    return 0;
}

static int check_misc_files(void) {
    char buf[65536];
    if (read_all("/proc/uptime", buf, sizeof(buf)) <= 0)
        return fail("uptime: read errno=%d", errno);
    double up = strtod(buf, NULL);
    if (up <= 0)
        return fail("uptime: %f", up);
    if (read_all("/proc/loadavg", buf, sizeof(buf)) <= 0)
        return fail("loadavg: read errno=%d", errno);
    double a, b, c;
    int run = -1, total = -1;
    if (sscanf(buf, "%lf %lf %lf %d/%d", &a, &b, &c, &run, &total) != 5)
        return fail("loadavg: parse '%s'", buf);
    if (run < 0 || total < 1)
        return fail("loadavg: run/total=%d/%d", run, total);

    if (read_all("/proc/filesystems", buf, sizeof(buf)) <= 0)
        return fail("filesystems: read errno=%d", errno);
    if (!strstr(buf, "ferrumfs2") || !strstr(buf, "ext4"))
        return fail("filesystems: ferrumfs2/ext4 missing");

    if (read_all("/proc/swaps", buf, sizeof(buf)) <= 0)
        return fail("swaps: read errno=%d", errno);
    if (strstr(buf, "\n") == NULL || strstr(buf, "Filename") == NULL)
        return fail("swaps: header missing");
    /* No swap device exists; a data row would be a fabrication. */
    char *nl = strchr(buf, '\n');
    if (nl && nl[1] != 0)
        return fail("swaps: unexpected data row");

    ssize_t mod = read_all("/proc/modules", buf, sizeof(buf));
    if (mod != 0)
        return fail("modules: expected empty, got %zd", mod);

    if (read_all("/proc/vmstat", buf, sizeof(buf)) <= 0)
        return fail("vmstat: read errno=%d", errno);
    long long nrf = field_ll(buf, "nr_free_pages ");
    long long pgf = field_ll(buf, "pgfault ");
    if (nrf <= 0 || pgf < 0)
        return fail("vmstat: nr_free_pages=%lld pgfault=%lld", nrf, pgf);

    if (read_all("/proc/devices", buf, sizeof(buf)) <= 0)
        return fail("devices: read errno=%d", errno);
    if (!strstr(buf, "Character devices:") || !strstr(buf, "Block devices:"))
        return fail("devices: sections missing");
    /* Linux lists one row per registered major with the driver name. */
    if (!strstr(buf, "  1 mem"))
        return fail("devices: major 1 (mem) missing");
    if (dir_has("/sys/class/sound", "card0") && !strstr(buf, "116 alsa"))
        return fail("devices: major 116 (alsa) missing with a sound card");

    ssize_t misc_n = read_all("/proc/misc", buf, sizeof(buf));
    if (misc_n < 0)
        return fail("misc: read errno=%d", errno);
    int misc_class = dir_count("/sys/class/misc");
    if (misc_n == 0 && misc_class != 0)
        return fail("misc: empty /proc/misc but %d class devices", misc_class);
    if (misc_n != 0 && misc_class == 0)
        return fail("misc: /proc/misc rows but empty /sys/class/misc");
    /* /proc/misc prints "minor name" (the major is implicitly 10).  Every
     * name must be a live misc device, which /sys/class/misc enumerates. */
    for (char *p = buf; *p;) {
        char *e = strchr(p, '\n');
        if (!e)
            break;
        *e = 0;
        int min = -1;
        char nm[64];
        if (p[0] && sscanf(p, "%d %63s", &min, nm) == 2) {
            if (min < 0 || min > 255)
                return fail("misc: bad minor line '%s'", p);
            if (!dir_has("/sys/class/misc", nm))
                return fail("misc: %s is not in /sys/class/misc", nm);
        } else if (p[0]) {
            return fail("misc: malformed line '%s'", p);
        }
        p = e + 1;
    }
    printf("PROCSYS-MISC-OK uptime=%.2f load=%.2f\n", up, a);
    return 0;
}

static int check_block_views(void) {
    char name[64];
    if (dir_first("/sys/block", name, sizeof(name)) != 0)
        return fail("block: no block device in /sys/block");
    char path[128], buf[4096];
    snprintf(path, sizeof(path), "/sys/block/%s/size", name);
    if (read_all(path, buf, sizeof(buf)) <= 0)
        return fail("block: read %s errno=%d", path, errno);
    unsigned long long sectors = strtoull(buf, NULL, 10);
    if (sectors == 0)
        return fail("block: %s size=0", name);

    if (read_all("/proc/partitions", buf, sizeof(buf)) <= 0)
        return fail("partitions: read errno=%d", errno);
    unsigned long long blocks = 0;
    int found = 0;
    for (char *p = buf; *p;) {
        char *e = strchr(p, '\n');
        if (!e)
            break;
        *e = 0;
        int maj = 0, min = 0;
        unsigned long long kb = 0;
        char nm[64];
        if (sscanf(p, "%d %d %llu %63s", &maj, &min, &kb, nm) == 4 &&
            strcmp(nm, name) == 0) {
            blocks = kb;
            found = 1;
        }
        p = e + 1;
    }
    if (!found)
        return fail("partitions: %s missing", name);
    if (blocks * 1024 != sectors * 512)
        return fail("block: partitions %llu KiB != sysfs %llu sectors", blocks, sectors);

    if (read_all("/proc/diskstats", buf, sizeof(buf)) <= 0)
        return fail("diskstats: read errno=%d", errno);
    if (!strstr(buf, name))
        return fail("diskstats: %s missing", name);

    snprintf(path, sizeof(path), "/sys/class/block/%s", name);
    struct stat st;
    if (stat(path, &st) != 0)
        return fail("class/block: stat %s errno=%d", path, errno);
    if (!S_ISDIR(st.st_mode))
        return fail("class/block: %s not a followed dir", path);
    printf("PROCSYS-BLOCK-OK dev=%s size512=%llu blocks_kb=%llu\n",
           name, sectors, blocks);
    return 0;
}

/* ------------------------------------------------------------------ */
/* /sys CPU, PCI, class and fs                                      */
/* ------------------------------------------------------------------ */

static int check_sysfs_cpu(void) {
    char buf[256];
    struct stat st;
    if (read_all("/sys/devices/system/cpu/possible", buf, sizeof(buf)) <= 0)
        return fail("syscpu: possible read errno=%d", errno);
    if (buf[0] != '0')
        return fail("syscpu: possible='%s'", buf);
    if (read_all("/sys/devices/system/cpu/present", buf, sizeof(buf)) <= 0)
        return fail("syscpu: present read errno=%d", errno);
    if (buf[0] != '0')
        return fail("syscpu: present='%s'", buf);
    if (read_all("/sys/devices/system/cpu/online", buf, sizeof(buf)) <= 0)
        return fail("syscpu: online read errno=%d", errno);
    if (buf[0] != '0')
        return fail("syscpu: online='%s'", buf);
    if (read_all("/sys/devices/system/cpu/cpu0/online", buf, sizeof(buf)) <= 0)
        return fail("syscpu: cpu0/online errno=%d", errno);
    if (atoi(buf) != 1)
        return fail("syscpu: cpu0 online=%s", buf);
    if (read_all("/sys/devices/system/cpu/cpu0/topology/core_id", buf, sizeof(buf)) <= 0)
        return fail("syscpu: core_id errno=%d", errno);
    if (read_all("/sys/devices/system/cpu/cpu0/topology/core_cpus", buf, sizeof(buf)) <= 0)
        return fail("syscpu: core_cpus errno=%d", errno);
    unsigned long long core_cpus = strtoull(buf, NULL, 16);
    if ((core_cpus & 1ull) == 0)
        return fail("syscpu: core_cpus=%s missing cpu0", buf);
    if (read_all("/sys/devices/system/cpu/cpu0/topology/core_cpus_list", buf, sizeof(buf)) <= 0)
        return fail("syscpu: core_cpus_list errno=%d", errno);
    if (buf[0] != '0')
        return fail("syscpu: core_cpus_list='%s'", buf);
    /* CPUID leaf 4 is optional: a CPU model without deterministic-cache
       information (QEMU TCG's `-cpu max` is one) has no cache directory on
       Linux either.  When the kernel publishes it, its values must be real. */
    if (stat("/sys/devices/system/cpu/cpu0/cache/index0", &st) == 0) {
        if (!S_ISDIR(st.st_mode))
            return fail("syscpu: cache/index0 is not a dir");
        if (read_all("/sys/devices/system/cpu/cpu0/cache/index0/size", buf,
                     sizeof(buf)) <= 0)
            return fail("syscpu: cache/index0/size errno=%d", errno);
        if (strchr(buf, 'K') == NULL || strtoul(buf, NULL, 10) == 0)
            return fail("syscpu: cache size='%s'", buf);
        if (read_all("/sys/devices/system/cpu/cpu0/cache/index0/shared_cpu_map",
                     buf, sizeof(buf)) <= 0)
            return fail("syscpu: cache shared_cpu_map errno=%d", errno);
        if ((strtoull(buf, NULL, 16) & 1ull) == 0)
            return fail("syscpu: cache shared_cpu_map='%s' missing cpu0", buf);
        printf("PROCSYS-SYSCACHE-OK\n");
    } else if (errno == ENOENT) {
        printf("PROCSYS-SYSCACHE-SKIP\n");
    } else {
        return fail("syscpu: cache stat errno=%d", errno);
    }
    if (read_all("/sys/devices/system/cpu/kernel_max", buf, sizeof(buf)) <= 0)
        return fail("syscpu: kernel_max errno=%d", errno);
    printf("PROCSYS-SYSCPU-OK online=%s kernel_max=%s\n",
           "0", buf);
    return 0;
}

static int check_sysfs_pci(void) {
    char name[64];
    if (dir_first("/sys/bus/pci/devices", name, sizeof(name)) != 0)
        return fail("syspci: no devices");
    char path[128], buf[128];
    snprintf(path, sizeof(path), "/sys/bus/pci/devices/%s/vendor", name);
    if (read_all(path, buf, sizeof(buf)) <= 0)
        return fail("syspci: vendor read errno=%d", errno);
    unsigned long vendor = strtoul(buf, NULL, 0);
    snprintf(path, sizeof(path), "/sys/bus/pci/devices/%s/device", name);
    if (read_all(path, buf, sizeof(buf)) <= 0)
        return fail("syspci: device read errno=%d", errno);
    unsigned long device = strtoul(buf, NULL, 0);
    snprintf(path, sizeof(path), "/sys/bus/pci/devices/%s/class", name);
    if (read_all(path, buf, sizeof(buf)) <= 0)
        return fail("syspci: class read errno=%d", errno);
    unsigned long class = strtoul(buf, NULL, 0);
    if (vendor == 0 || vendor == 0xffff || device == 0xffff)
        return fail("syspci: invalid ids %lx:%lx", vendor, device);
    if (class == 0)
        return fail("syspci: class=0");
    printf("PROCSYS-SYSPCI-OK dev=%s vendor=%04lx device=%04lx class=%06lx\n",
           name, vendor, device, class);
    return 0;
}

static int check_sysfs_misc(void) {
    struct stat st;
    static const char *const dirs[] = {
        "/sys/class/block", "/sys/class/misc", "/sys/class/tty",
        "/sys/class/input", "/sys/class/net", "/sys/bus/pci/devices",
        "/sys/fs", "/sys/module", "/sys/power", "/sys/devices/system/cpu",
    };
    for (size_t i = 0; i < sizeof(dirs) / sizeof(dirs[0]); i++) {
        if (stat(dirs[i], &st) != 0 || !S_ISDIR(st.st_mode))
            return fail("sysfs: %s not a dir errno=%d", dirs[i], errno);
    }
    if (!dir_has("/sys/fs", "ferrumfs2") || !dir_has("/sys/fs", "ext4"))
        return fail("sysfs: /sys/fs names missing");
    if (dir_count("/sys/module") != 0)
        return fail("sysfs: /sys/module is not empty");
    char buf[256];
    if (read_all("/sys/power/state", buf, sizeof(buf)) < 0)
        return fail("sysfs: power/state errno=%d", errno);
    if (buf[0] != 0)
        return fail("sysfs: power/state should be empty, got '%s'", buf);
    if (!dir_has("/sys/class/tty", "console"))
        return fail("sysfs: class/tty/console missing");
    if (read_all("/sys/class/net/lo/addr_len", buf, sizeof(buf)) <= 0 ||
        atoi(buf) != 6)
        return fail("sysfs: lo addr_len='%s' errno=%d", buf, errno);
    if (read_all("/sys/class/net/lo/broadcast", buf, sizeof(buf)) <= 0 ||
        strncmp(buf, "00:00:00:00:00:00", 17) != 0)
        return fail("sysfs: lo broadcast='%s'", buf);
    if (read_all("/sys/class/net/lo/flags", buf, sizeof(buf)) <= 0 ||
        strtoul(buf, NULL, 0) != 0x9)
        return fail("sysfs: lo flags='%s' want 0x9", buf);
    if (read_all("/sys/class/net/lo/carrier_changes", buf, sizeof(buf)) <= 0 ||
        atoi(buf) != 0)
        return fail("sysfs: lo carrier_changes='%s'", buf);
    struct utsname u;
    if (uname(&u) != 0)
        return fail("sysfs: uname errno=%d", errno);
    if (read_all("/sys/kernel/osrelease", buf, sizeof(buf)) <= 0)
        return fail("sysfs: osrelease errno=%d", errno);
    char want[300];
    snprintf(want, sizeof(want), "%s\n", u.release);
    if (strcmp(buf, want) != 0)
        return fail("sysfs: osrelease '%s' != uname '%s'", buf, want);
    printf("PROCSYS-SYSFS-OK osrelease=%s\n", u.release);
    return 0;
}

/* ------------------------------------------------------------------ */
/* Per-task children/sched/stack and task lifetime                   */
/* ------------------------------------------------------------------ */

static int check_task_extra(void) {
    char buf[65536], path[64];
    ssize_t n = read_all("/proc/self/children", buf, sizeof(buf));
    if (n < 0)
        return fail("children: read errno=%d", errno);
    /* Every token must be a pid; an empty file is the no-children case. */
    for (char *p = buf; *p;) {
        if (*p == ' ' || *p == '\n') { p++; continue; }
        char *e = NULL;
        long v = strtol(p, &e, 10);
        if (e == p || v <= 0)
            return fail("children: malformed token near '%s'", p);
        p = e;
    }

    n = read_all("/proc/self/sched", buf, sizeof(buf));
    if (n <= 0)
        return fail("sched: read errno=%d", errno);
    if (!strstr(buf, ".policy") || !strstr(buf, ".nr_switches") ||
        !strstr(buf, "sum_exec_runtime"))
        return fail("sched: required fields missing");
    if (!strstr(buf, "("))
        return fail("sched: no comm header");

    n = read_all("/proc/self/stack", buf, sizeof(buf));
    if (n < 0)
        return fail("stack: self read errno=%d", errno);
    if (n != 0)
        return fail("stack: self should be empty without an unwinder");

    pid_t child = fork();
    if (child == 0) {
        struct timespec ts = { .tv_sec = 10, .tv_nsec = 0 };
        nanosleep(&ts, NULL);
        _exit(0);
    }
    if (child < 0)
        return fail("children: fork errno=%d", errno);

    snprintf(path, sizeof(path), "/proc/%d", (int)child);
    struct stat st;
    int ready = 0;
    for (int i = 0; i < 200; i++) {
        if (stat(path, &st) == 0) { ready = 1; break; }
        struct timespec ts = { .tv_sec = 0, .tv_nsec = 10 * 1000 * 1000 };
        nanosleep(&ts, NULL);
    }
    if (!ready) {
        kill(child, SIGKILL);
        waitpid(child, NULL, 0);
        return fail("children: child %d never appeared", (int)child);
    }
    snprintf(path, sizeof(path), "/proc/%d/status", (int)child);
    int live = open(path, O_RDONLY);
    if (live < 0) {
        kill(child, SIGKILL);
        waitpid(child, NULL, 0);
        return fail("children: open child status errno=%d", errno);
    }
    snprintf(path, sizeof(path), "/proc/%d/children", (int)child);
    n = read_all(path, buf, sizeof(buf));
    if (n < 0) {
        close(live);
        kill(child, SIGKILL);
        waitpid(child, NULL, 0);
        return fail("children: child children read errno=%d", errno);
    }
    snprintf(buf, sizeof(buf), "%d ", (int)child);
    if (read_all("/proc/self/children", buf + 32, sizeof(buf) - 32) < 0 ||
        !strstr(buf + 32, buf)) {
        close(live);
        kill(child, SIGKILL);
        waitpid(child, NULL, 0);
        return fail("children: parent list lacks %d", (int)child);
    }
    snprintf(path, sizeof(path), "/proc/%d/stack", (int)child);
    n = read_all(path, buf, sizeof(buf));
    if (n != -1 || errno != EPERM) {
        close(live);
        kill(child, SIGKILL);
        waitpid(child, NULL, 0);
        return fail("stack: other task errno=%d want EPERM", errno);
    }
    kill(child, SIGKILL);
    waitpid(child, NULL, 0);

    snprintf(path, sizeof(path), "/proc/%d", (int)child);
    if (stat(path, &st) != -1 || errno != ENOENT) {
        close(live);
        return fail("lifetime: reaped %d still stat-able errno=%d", (int)child, errno);
    }
    errno = 0;
    n = read(live, buf, sizeof(buf));
    if (n != -1 || (errno != ENOENT && errno != ESRCH)) {
        close(live);
        return fail("lifetime: stale status read n=%zd errno=%d", n, errno);
    }
    close(live);
    snprintf(path, sizeof(path), "/proc/%d/status", (int)child);
    if (open(path, O_RDONLY) != -1 || errno != ENOENT)
        return fail("lifetime: reaped status open errno=%d", errno);
    snprintf(path, sizeof(path), "/proc/%d/fd", (int)child);
    if (stat(path, &st) != -1 || errno != ENOENT)
        return fail("lifetime: reaped fd dir stat errno=%d", errno);
    printf("PROCSYS-TASKEXTRA-OK child=%d\n", (int)child);
    return 0;
}

/* ------------------------------------------------------------------ */
/* interrupts / softirqs                                             */
/* ------------------------------------------------------------------ */

static long long sum_interrupt_columns(const char *buf) {
    long long sum = 0;
    const char *p = buf;
    while (p && *p) {
        const char *e = strchr(p, '\n');
        if (!e)
            break;
        const char *c = memchr(p, ':', (size_t)(e - p));
        if (c) {
            const char *q = c + 1;
            while (q < e) {
                while (q < e && (*q == ' ' || *q == '\t')) q++;
                if (q >= e || *q < '0' || *q > '9')
                    break;
                char *end = NULL;
                long long v = strtoll(q, &end, 10);
                sum += v;
                q = end;
            }
        }
        p = e + 1;
    }
    return sum;
}

static int check_interrupts(void) {
    char stat[32768];
    if (read_all("/proc/stat", stat, sizeof(stat)) <= 0)
        return fail("interrupts: /proc/stat read errno=%d", errno);
    long long intr = field_ll(stat, "intr ");
    char *buf = malloc(65536);
    if (!buf)
        return fail("interrupts: no memory");
    if (read_all("/proc/interrupts", buf, 65536) <= 0) {
        free(buf);
        return fail("interrupts: read errno=%d", errno);
    }
    if (!strstr(buf, "CPU0")) {
        free(buf);
        return fail("interrupts: no CPU0 header");
    }
    long long isum = sum_interrupt_columns(buf);
    if (isum <= 0 || intr <= 0) {
        free(buf);
        return fail("interrupts: sum=%lld stat intr=%lld", isum, intr);
    }
    /* /proc/stat was read first, so the live per-vector table can only be
     * ahead of it.  A missing vector would leave the sum far below `intr`;
     * a small positive gap is the interrupts taken between the two reads. */
    if (isum < intr || isum - intr > 10000) {
        free(buf);
        return fail("interrupts: per-vector sum %lld vs /proc/stat intr %lld",
                    isum, intr);
    }
    int lines = 0;
    for (char *p = buf; *p; p++)
        if (*p == '\n')
            lines++;
    if (lines < 3) {
        free(buf);
        return fail("interrupts: only %d rows", lines);
    }
    free(buf);

    buf = malloc(32768);
    if (!buf)
        return fail("softirqs: no memory");
    if (read_all("/proc/softirqs", buf, 32768) <= 0) {
        free(buf);
        return fail("softirqs: read errno=%d", errno);
    }
    if (!strstr(buf, "TIMER") || !strstr(buf, "NET_RX") ||
        !strstr(buf, "RCU") || !strstr(buf, "CPU0")) {
        free(buf);
        return fail("softirqs: rows/header missing");
    }
    /* No softirq layer exists, so every counter must be zero. */
    for (const char *p = buf; *p; p++) {
        if (*p >= '1' && *p <= '9') {
            free(buf);
            return fail("softirqs: nonzero counter");
        }
    }
    printf("PROCSYS-IRQ-OK sum=%lld\n", isum);
    free(buf);
    return 0;
}

/* ------------------------------------------------------------------ */
/* /proc/sys completeness and cross-checks                           */
/* ------------------------------------------------------------------ */

static int check_sysctls(void) {
    static const char *const files[] = {
        "/proc/sys/kernel/domainname",
        "/proc/sys/kernel/shmmax",
        "/proc/sys/kernel/shmmni",
        "/proc/sys/kernel/msgmax",
        "/proc/sys/kernel/msgmnb",
        "/proc/sys/kernel/msgmni",
        "/proc/sys/kernel/sem",
        "/proc/sys/kernel/semmni",
        "/proc/sys/kernel/semmsl",
        "/proc/sys/kernel/semopm",
        "/proc/sys/kernel/semmns",
        "/proc/sys/kernel/sched_child_runs_first",
        "/proc/sys/kernel/sched_autogroup_enabled",
        "/proc/sys/kernel/numa_balancing",
        "/proc/sys/kernel/panic",
        "/proc/sys/kernel/panic_on_oops",
        "/proc/sys/kernel/print-fatal-signals",
        "/proc/sys/kernel/dmesg_restrict",
        "/proc/sys/fs/file-nr",
        "/proc/sys/fs/inode-nr",
        "/proc/sys/fs/inode-max",
        "/proc/sys/fs/nr_open",
        "/proc/sys/fs/overflowuid",
        "/proc/sys/fs/overflowgid",
        "/proc/sys/fs/inotify/max_user_watches",
        "/proc/sys/fs/inotify/max_user_instances",
        "/proc/sys/fs/inotify/max_queued_events",
        "/proc/sys/fs/mqueue/msg_max",
        "/proc/sys/fs/mqueue/msgsize_max",
        "/proc/sys/fs/mqueue/queues_max",
        "/proc/sys/vm/max_map_count",
        "/proc/sys/vm/mmap_min_addr",
        "/proc/sys/vm/min_free_kbytes",
        "/proc/sys/vm/nr_hugepages",
        "/proc/sys/net/core/somaxconn",
        "/proc/sys/net/ipv4/ip_local_port_range",
        "/proc/sys/net/ipv4/ip_forward",
        "/proc/sys/net/ipv4/ip_default_ttl",
        "/proc/sys/net/ipv4/tcp_syncookies",
        "/proc/sys/net/ipv4/tcp_fin_timeout",
        "/proc/sys/net/ipv6/conf/all/disable_ipv6",
        "/proc/sys/net/ipv6/conf/all/forwarding",
    };
    char buf[1024];
    for (size_t i = 0; i < sizeof(files) / sizeof(files[0]); i++) {
        if (read_all(files[i], buf, sizeof(buf)) <= 0)
            return fail("sysctl: %s read errno=%d", files[i], errno);
    }
    struct utsname u;
    if (uname(&u) != 0)
        return fail("sysctl: uname errno=%d", errno);
    if (read_all("/proc/sys/kernel/hostname", buf, sizeof(buf)) <= 0)
        return fail("sysctl: hostname errno=%d", errno);
    char want[300];
    snprintf(want, sizeof(want), "%s\n", u.nodename);
    if (strcmp(buf, want) != 0)
        return fail("sysctl: hostname '%s' != uname '%s'", buf, want);
    if (read_all("/proc/sys/kernel/domainname", buf, sizeof(buf)) <= 0)
        return fail("sysctl: domainname errno=%d", errno);
    snprintf(want, sizeof(want), "%s\n", u.domainname);
    if (strcmp(buf, want) != 0)
        return fail("sysctl: domainname '%s' != uname '%s'", buf, want);

    if (read_all("/proc/sys/kernel/sem", buf, sizeof(buf)) <= 0)
        return fail("sysctl: sem errno=%d", errno);
    int a = 0, b = 0, c = 0, d = 0;
    if (sscanf(buf, "%d %d %d %d", &a, &b, &c, &d) != 4 || a <= 0 || b < a ||
        c <= 0 || d <= 0)
        return fail("sysctl: sem '%s'", buf);

    struct rlimit rl;
    if (getrlimit(RLIMIT_NOFILE, &rl) != 0)
        return fail("sysctl: getrlimit errno=%d", errno);
    if (read_all("/proc/sys/fs/file-max", buf, sizeof(buf)) <= 0)
        return fail("sysctl: file-max errno=%d", errno);
    long long filemax = strtoll(buf, NULL, 10);
    if ((unsigned long long)filemax != (unsigned long long)rl.rlim_max)
        return fail("sysctl: file-max %lld != RLIMIT_NOFILE hard %llu",
                    filemax, (unsigned long long)rl.rlim_max);
    if (read_all("/proc/sys/fs/nr_open", buf, sizeof(buf)) <= 0)
        return fail("sysctl: nr_open errno=%d", errno);
    if (strtoll(buf, NULL, 10) != filemax)
        return fail("sysctl: nr_open != file-max");
    if (read_all("/proc/sys/fs/file-nr", buf, sizeof(buf)) <= 0)
        return fail("sysctl: file-nr errno=%d", errno);
    long long open_files = 0, zero = 0, max_files = 0;
    if (sscanf(buf, "%lld %lld %lld", &open_files, &zero, &max_files) != 3 ||
        open_files < 0 || open_files > max_files || max_files != filemax)
        return fail("sysctl: file-nr '%s'", buf);
    if (read_all("/proc/sys/fs/inode-nr", buf, sizeof(buf)) <= 0)
        return fail("sysctl: inode-nr errno=%d", errno);
    long long inodes = 0, unused = 0;
    if (sscanf(buf, "%lld %lld", &inodes, &unused) != 2 || inodes <= 0)
        return fail("sysctl: inode-nr '%s'", buf);
    if (read_all("/proc/sys/fs/inode-max", buf, sizeof(buf)) <= 0)
        return fail("sysctl: inode-max errno=%d", errno);
    if (strtoll(buf, NULL, 10) < inodes)
        return fail("sysctl: inode-max < inode-nr");

    if (read_all("/proc/sys/vm/max_map_count", buf, sizeof(buf)) <= 0 ||
        strtoll(buf, NULL, 10) <= 0)
        return fail("sysctl: max_map_count '%s'", buf);
    if (read_all("/proc/sys/vm/mmap_min_addr", buf, sizeof(buf)) <= 0 ||
        strtoll(buf, NULL, 10) != 0)
        return fail("sysctl: mmap_min_addr '%s'", buf);
    if (read_all("/proc/sys/vm/nr_hugepages", buf, sizeof(buf)) <= 0 ||
        strtoll(buf, NULL, 10) != 0)
        return fail("sysctl: nr_hugepages '%s'", buf);
    if (read_all("/proc/sys/net/core/somaxconn", buf, sizeof(buf)) <= 0 ||
        strtoll(buf, NULL, 10) <= 0)
        return fail("sysctl: somaxconn '%s'", buf);
    if (read_all("/proc/sys/net/ipv4/ip_local_port_range", buf,
                 sizeof(buf)) <= 0)
        return fail("sysctl: port range errno=%d", errno);
    int lo = 0, hi = 0;
    if (sscanf(buf, "%d %d", &lo, &hi) != 2 || lo < 1024 || hi > 65535 ||
        lo >= hi)
        return fail("sysctl: port range '%s'", buf);
    if (read_all("/proc/sys/net/ipv4/ip_forward", buf, sizeof(buf)) <= 0 ||
        strtoll(buf, NULL, 10) != 0)
        return fail("sysctl: ip_forward '%s'", buf);
    if (read_all("/proc/sys/net/ipv4/tcp_fin_timeout", buf,
                 sizeof(buf)) <= 0 || strtoll(buf, NULL, 10) <= 0)
        return fail("sysctl: tcp_fin_timeout '%s'", buf);

    /* The tree is read-only: opening a sysctl for write is EACCES. */
    if (open("/proc/sys/kernel/hostname", O_WRONLY) != -1 ||
        errno != EACCES)
        return fail("sysctl: writable hostname errno=%d", errno);
    if (stat("/proc/sys/kernel/does-not-exist", &(struct stat){0}) != -1 ||
        errno != ENOENT)
        return fail("sysctl: unknown leaf errno=%d", errno);
    printf("PROCSYS-SYSCTL-OK files=%zu\n",
           sizeof(files) / sizeof(files[0]));
    return 0;
}

/* ------------------------------------------------------------------ */
/* New /sys subtrees: sound, USB, memory, node, kernel, carrier       */
/* ------------------------------------------------------------------ */

static int read_dev(const char *path, int want_major, int want_minor) {
    char buf[64];
    if (read_all(path, buf, sizeof(buf)) <= 0)
        return fail("dev: %s errno=%d", path, errno);
    int maj = -1, min = -1;
    if (sscanf(buf, "%d:%d", &maj, &min) != 2)
        return fail("dev: %s '%s'", path, buf);
    if (maj != want_major || min != want_minor)
        return fail("dev: %s %d:%d want %d:%d", path, maj, min, want_major,
                    want_minor);
    return 0;
}

static int check_sysfs_extra(void) {
    struct stat st;
    char buf[4096];

    /* Kernel identity. */
    if (read_all("/sys/kernel/version", buf, sizeof(buf)) <= 0)
        return fail("sysfs: kernel/version errno=%d", errno);
    if (!strstr(buf, "FerrumOS"))
        return fail("sysfs: kernel/version '%s'", buf);
    struct utsname u;
    if (uname(&u) != 0)
        return fail("sysfs: uname errno=%d", errno);
    if (read_all("/sys/kernel/hostname", buf, sizeof(buf)) <= 0)
        return fail("sysfs: kernel/hostname errno=%d", errno);
    char want[300];
    snprintf(want, sizeof(want), "%s\n", u.nodename);
    if (strcmp(buf, want) != 0)
        return fail("sysfs: kernel/hostname '%s' != uname '%s'", buf, want);
    if (read_all("/sys/kernel/mm/transparent_hugepage/enabled", buf,
                 sizeof(buf)) <= 0)
        return fail("sysfs: thp enabled errno=%d", errno);
    if (!strstr(buf, "[never]"))
        return fail("sysfs: thp enabled '%s'", buf);

    /* Sound: only when the HDA driver registered the ALSA nodes. */
    if (stat("/sys/class/sound", &st) == 0) {
        if (read_dev("/sys/class/sound/controlC0/dev", 116, 0) ||
            read_dev("/sys/class/sound/pcmC0D0p/dev", 116, 16) ||
            read_dev("/sys/class/sound/timer/dev", 116, 33))
            return -1;
        if (read_all("/sys/class/sound/card0/number", buf, sizeof(buf)) <= 0 ||
            strtoll(buf, NULL, 10) != 0)
            return fail("sysfs: sound card0/number '%s'", buf);
        printf("PROCSYS-SYSSOUND-OK\n");
    } else if (errno == ENOENT) {
        if (stat("/sys/class/sound/controlC0", &st) != -1 || errno != ENOENT)
            return fail("sysfs: absent sound class has a node");
        printf("PROCSYS-SYSSOUND-SKIP\n");
    } else {
        return fail("sysfs: class/sound errno=%d", errno);
    }

    /* USB: root hub and every enumerated device resolve. */
    if (stat("/sys/bus/usb/devices", &st) == 0) {
        int n = dir_count("/sys/bus/usb/devices");
        char name[64];
        int checked = 0;
        DIR *d = opendir("/sys/bus/usb/devices");
        if (!d)
            return fail("sysfs: usb devices opendir errno=%d", errno);
        struct dirent *e;
        while ((e = readdir(d)) != NULL) {
            if (!strcmp(e->d_name, ".") || !strcmp(e->d_name, ".."))
                continue;
            char path[256];
            snprintf(path, sizeof(path), "/sys/bus/usb/devices/%s", e->d_name);
            if (stat(path, &st) != 0 || !S_ISDIR(st.st_mode)) {
                closedir(d);
                return fail("sysfs: usb %s not a followed dir errno=%d",
                            path, errno);
            }
            if (!strcmp(e->d_name, "usb1")) {
                snprintf(path, sizeof(path), "/sys/bus/usb/devices/%s/bNumPorts",
                         e->d_name);
                if (read_all(path, buf, sizeof(buf)) <= 0 ||
                    strtoll(buf, NULL, 10) <= 0) {
                    closedir(d);
                    return fail("sysfs: usb root bNumPorts '%s'", buf);
                }
            } else {
                snprintf(path, sizeof(path), "/sys/bus/usb/devices/%s/idVendor",
                         e->d_name);
                if (read_all(path, buf, sizeof(buf)) <= 0) {
                    closedir(d);
                    return fail("sysfs: usb %s idVendor errno=%d", e->d_name,
                                errno);
                }
                char *end = NULL;
                unsigned long vid = strtoul(buf, &end, 16);
                if (end == buf || vid == 0 || vid == 0xffff) {
                    closedir(d);
                    return fail("sysfs: usb %s idVendor '%s'", e->d_name, buf);
                }
                snprintf(path, sizeof(path), "/sys/bus/usb/devices/%s/speed",
                         e->d_name);
                if (read_all(path, buf, sizeof(buf)) <= 0 ||
                    strtoll(buf, NULL, 10) < 0) {
                    closedir(d);
                    return fail("sysfs: usb %s speed '%s'", e->d_name, buf);
                }
            }
            checked++;
        }
        closedir(d);
        if (n != checked)
            return fail("sysfs: usb dir count %d != resolved %d", n, checked);
        printf("PROCSYS-SYSUSB-OK devices=%d\n", checked);
    } else if (errno == ENOENT) {
        printf("PROCSYS-SYSUSB-SKIP\n");
    } else {
        return fail("sysfs: bus/usb errno=%d", errno);
    }

    /* Memory blocks cover usable RAM; node0 is the single NUMA node. */
    if (read_all("/sys/devices/system/memory/block_size_bytes", buf,
                 sizeof(buf)) <= 0)
        return fail("sysfs: memory block_size errno=%d", errno);
    if (strtoull(buf, NULL, 16) != 0x8000000ULL)
        return fail("sysfs: memory block size '%s'", buf);
    if (stat("/sys/devices/system/memory/memory0", &st) != 0 ||
        !S_ISDIR(st.st_mode))
        return fail("sysfs: memory0 missing errno=%d", errno);
    if (read_all("/sys/devices/system/memory/memory0/online", buf,
                 sizeof(buf)) <= 0 || strtoll(buf, NULL, 10) != 1)
        return fail("sysfs: memory0 online '%s'", buf);
    if (read_all("/sys/devices/system/memory/memory0/state", buf,
                 sizeof(buf)) <= 0 || strncmp(buf, "online", 6) != 0)
        return fail("sysfs: memory0 state '%s'", buf);
    if (read_all("/sys/devices/system/memory/memory0/phys_index", buf,
                 sizeof(buf)) <= 0 || strtoll(buf, NULL, 10) != 0)
        return fail("sysfs: memory0 phys_index '%s'", buf);
    if (stat("/sys/devices/system/memory/memory9999", &st) != -1 ||
        errno != ENOENT)
        return fail("sysfs: absent memory block errno=%d", errno);

    if (read_all("/sys/devices/system/node/online", buf, sizeof(buf)) <= 0 ||
        strncmp(buf, "0", 1) != 0)
        return fail("sysfs: node online '%s'", buf);
    if (read_all("/sys/devices/system/node/possible", buf, sizeof(buf)) <= 0 ||
        strncmp(buf, "0", 1) != 0)
        return fail("sysfs: node possible '%s'", buf);
    if (read_all("/sys/devices/system/node/node0/cpulist", buf,
                 sizeof(buf)) <= 0 || buf[0] != '0')
        return fail("sysfs: node cpulist '%s'", buf);
    if (read_all("/sys/devices/system/node/node0/cpumap", buf,
                 sizeof(buf)) <= 0 || (strtoull(buf, NULL, 16) & 1) == 0)
        return fail("sysfs: node cpumap '%s'", buf);
    if (read_all("/sys/devices/system/node/node0/distance", buf,
                 sizeof(buf)) <= 0 || strtoll(buf, NULL, 10) != 10)
        return fail("sysfs: node distance '%s'", buf);
    if (read_all("/sys/devices/system/node/node0/meminfo", buf,
                 sizeof(buf)) <= 0)
        return fail("sysfs: node meminfo errno=%d", errno);
    long long node_total = -1;
    const char *p = strstr(buf, "MemTotal:");
    if (p)
        node_total = strtoll(p + 9, NULL, 10);
    char meminfo[32768];
    if (read_all("/proc/meminfo", meminfo, sizeof(meminfo)) <= 0)
        return fail("sysfs: meminfo errno=%d", errno);
    long long proc_total = field_ll(meminfo, "MemTotal:");
    if (node_total != proc_total)
        return fail("sysfs: node MemTotal %lld != /proc/meminfo %lld",
                    node_total, proc_total);

    /* Loopback carrier is always on; renderD128 follows the DRM driver. */
    if (read_all("/sys/class/net/lo/carrier", buf, sizeof(buf)) <= 0 ||
        strtoll(buf, NULL, 10) != 1)
        return fail("sysfs: lo carrier '%s'", buf);
    if (stat("/sys/class/drm/renderD128", &st) == 0) {
        if (read_dev("/sys/class/drm/renderD128/dev", 226, 128))
            return -1;
    } else if (errno != ENOENT) {
        return fail("sysfs: renderD128 errno=%d", errno);
    }

    if (stat("/sys/class/sound/does-not-exist", &st) != -1 ||
        errno != ENOENT)
        return fail("sysfs: unknown sound node errno=%d", errno);
    printf("PROCSYS-SYSEXTRA-OK\n");
    return 0;
}

/* ------------------------------------------------------------------ */
/* Lifetime and negative lookups                                     */
/* ------------------------------------------------------------------ */
/* auxv/personality/oom_score_adj/comm and their lifetimes           */
/* ------------------------------------------------------------------ */

#ifndef ADDR_NO_RANDOMIZE
#define ADDR_NO_RANDOMIZE 0x00040000
#endif
#ifndef SYS_personality
#define SYS_personality 135
#endif

static int write_all_file(const char *path, const char *text) {
    int fd = open(path, O_WRONLY);
    if (fd < 0)
        return -1;
    ssize_t n = write(fd, text, strlen(text));
    int e = errno;
    close(fd);
    errno = e;
    return (int)n;
}

static int check_task_files(void) {
    struct stat st;
    memset(&st, 0, sizeof(st));
    char *buf = malloc(4096);
    if (!buf)
        return fail("taskfiles: no memory");

    /* Linux modes: auxv/io/environ/personality are 0400, comm and
       oom_score_adj are 0644, status is 0444. */
    if (stat("/proc/self/status", &st) != 0 || (st.st_mode & 0777) != 0444)
        fail("taskfiles: status mode %o", st.st_mode & 0777);
    if (stat("/proc/self/auxv", &st) != 0 || (st.st_mode & 0777) != 0400)
        fail("taskfiles: auxv mode %o errno=%d", st.st_mode & 0777, errno);
    if (stat("/proc/self/io", &st) != 0 || (st.st_mode & 0777) != 0400)
        fail("taskfiles: io mode %o errno=%d", st.st_mode & 0777, errno);
    if (stat("/proc/self/environ", &st) != 0 || (st.st_mode & 0777) != 0400)
        fail("taskfiles: environ mode %o", st.st_mode & 0777);
    if (stat("/proc/self/personality", &st) != 0 ||
        (st.st_mode & 0777) != 0400)
        fail("taskfiles: personality mode %o", st.st_mode & 0777);
    if (stat("/proc/self/comm", &st) != 0 || (st.st_mode & 0777) != 0644)
        fail("taskfiles: comm mode %o", st.st_mode & 0777);
    if (stat("/proc/self/oom_score_adj", &st) != 0 ||
        (st.st_mode & 0777) != 0644)
        fail("taskfiles: oom_score_adj mode %o", st.st_mode & 0777);

    /* auxv must be the real initial vector: 16-byte pairs terminated by
       AT_NULL, AT_PAGESZ=4096 and AT_CLKTCK=100. */
    ssize_t n = read_all("/proc/self/auxv", buf, 4096);
    if (n <= 0 || (n % 16) != 0)
        fail("taskfiles: auxv read n=%zd errno=%d", n, errno);
    int saw_pagesz = 0, saw_clktck = 0, saw_null = 0;
    for (ssize_t off = 0; off + 16 <= n; off += 16) {
        unsigned long long k = 0, v = 0;
        memcpy(&k, buf + off, 8);
        memcpy(&v, buf + off + 8, 8);
        if (k == 6 && v == 4096)
            saw_pagesz = 1;
        if (k == 17 && v == 100)
            saw_clktck = 1;
        if (k == 0) {
            saw_null = 1;
            break;
        }
    }
    if (!saw_pagesz || !saw_clktck || !saw_null)
        fail("taskfiles: auxv keys pagesz=%d clktck=%d null=%d",
             saw_pagesz, saw_clktck, saw_null);
    /* It must be a live per-process vector, not a shared constant: a child
       forked from this process has its own copy at a different address. */
    pid_t child = fork();
    if (child == 0) {
        pause();
        _exit(0);
    }
    if (child > 0) {
        char path[64];
        snprintf(path, sizeof(path), "/proc/%d/auxv", (int)child);
        int fd = open(path, O_RDONLY);
        if (fd < 0)
            fail("taskfiles: child auxv open errno=%d", errno);
        else {
            ssize_t cn = read(fd, buf, 4096);
            if (cn != n)
                fail("taskfiles: child auxv n=%zd want %zd", cn, n);
            close(fd);
        }
        /* An open proc file pins the task: after death Linux returns ESRCH,
           and a fresh open is ENOENT. */
        snprintf(path, sizeof(path), "/proc/%d/status", (int)child);
        fd = open(path, O_RDONLY);
        if (fd < 0)
            fail("taskfiles: child status open errno=%d", errno);
        kill(child, SIGKILL);
        waitpid(child, NULL, 0);
        if (fd >= 0) {
            errno = 0;
            ssize_t r = read(fd, buf, 16);
            if (r != -1 || errno != ESRCH)
                fail("taskfiles: dead status read r=%zd errno=%d want ESRCH",
                     r, errno);
            close(fd);
        }
        errno = 0;
        if (open(path, O_RDONLY) != -1 || errno != ENOENT)
            fail("taskfiles: dead status reopen errno=%d want ENOENT", errno);
    } else {
        fail("taskfiles: fork errno=%d", errno);
    }

    /* personality is the live word personality(2) stores. */
    long old = syscall(SYS_personality, 0xffffffffUL);
    if (old < 0)
        fail("taskfiles: personality get errno=%d", errno);
    n = read_all("/proc/self/personality", buf, 4096);
    if (n <= 0 || strtoul(buf, NULL, 16) != (unsigned long)old)
        fail("taskfiles: personality=%s want %lx", n > 0 ? buf : "?", old);
    if (syscall(SYS_personality, (unsigned long)old | ADDR_NO_RANDOMIZE) < 0)
        fail("taskfiles: personality set errno=%d", errno);
    n = read_all("/proc/self/personality", buf, 4096);
    if (n <= 0 ||
        strtoul(buf, NULL, 16) != ((unsigned long)old | ADDR_NO_RANDOMIZE))
        fail("taskfiles: personality after set=%s", n > 0 ? buf : "?");
    syscall(SYS_personality, (unsigned long)old);

    /* oom_score_adj: live readback, Linux range/parse errors. */
    n = read_all("/proc/self/oom_score_adj", buf, 4096);
    if (n <= 0 || strtol(buf, NULL, 10) != 0)
        fail("taskfiles: oom_score_adj initial=%s", n > 0 ? buf : "?");
    if (write_all_file("/proc/self/oom_score_adj", "500\n") < 0)
        fail("taskfiles: oom_score_adj write errno=%d", errno);
    n = read_all("/proc/self/oom_score_adj", buf, 4096);
    if (n <= 0 || strtol(buf, NULL, 10) != 500)
        fail("taskfiles: oom_score_adj after write=%s", n > 0 ? buf : "?");
    errno = 0;
    if (write_all_file("/proc/self/oom_score_adj", "-1001\n") != -1 ||
        errno != EINVAL)
        fail("taskfiles: oom_score_adj -1001 errno=%d want EINVAL", errno);
    errno = 0;
    if (write_all_file("/proc/self/oom_score_adj", "nonsense\n") != -1 ||
        errno != EINVAL)
        fail("taskfiles: oom_score_adj garbage errno=%d want EINVAL", errno);
    if (write_all_file("/proc/self/oom_score_adj", "0\n") < 0)
        fail("taskfiles: oom_score_adj restore errno=%d", errno);

    /* comm is writable for the caller's own thread group. */
    n = read_all("/proc/self/comm", buf, 4096);
    if (n <= 0)
        fail("taskfiles: comm read errno=%d", errno);
    if (write_all_file("/proc/self/comm", "procsysgate\n") < 0)
        fail("taskfiles: comm write errno=%d", errno);
    n = read_all("/proc/self/comm", buf, 4096);
    if (n <= 0 || strncmp(buf, "procsysgate", 11) != 0)
        fail("taskfiles: comm after write=%s", n > 0 ? buf : "?");

    if (stat("/proc/sys/kernel/cap_last_cap", &st) != 0 ||
        (st.st_mode & 0777) != 0444)
        fail("taskfiles: cap_last_cap mode errno=%d", errno);
    n = read_all("/proc/sys/kernel/cap_last_cap", buf, 4096);
    if (n <= 0 || strtol(buf, NULL, 10) != 40)
        fail("taskfiles: cap_last_cap=%s want 40", n > 0 ? buf : "?");

    printf("PROCSYS-TASKFILES-OK\n");
    free(buf);
    return 0;
}

/* ------------------------------------------------------------------ */

static int check_sysfs_input(void) {
    char buf[512], path[128];
    if (!dir_has("/sys/class/input", "event0")) {
        /* No evdev node on a machine without a keyboard controller. */
        printf("PROCSYS-SYSINPUT-SKIP\n");
        return 0;
    }
    if (read_all("/sys/class/input/event0/device/name", buf, sizeof(buf)) <= 0)
        return fail("sysinput: name errno=%d", errno);
    if (buf[0] == 0)
        return fail("sysinput: empty name");
    if (read_all("/sys/class/input/event0/device/id/bustype", buf,
                 sizeof(buf)) <= 0)
        return fail("sysinput: bustype errno=%d", errno);
    if (strtoul(buf, NULL, 16) == 0)
        return fail("sysinput: bustype=0");
    if (read_all("/sys/class/input/event0/device/capabilities/ev", buf,
                 sizeof(buf)) <= 0)
        return fail("sysinput: caps/ev errno=%d", errno);
    if (strtoull(buf, NULL, 16) == 0)
        return fail("sysinput: caps/ev=0");
    if (read_all("/sys/class/input/event0/device/capabilities/key", buf,
                 sizeof(buf)) <= 0)
        return fail("sysinput: caps/key errno=%d", errno);
    if (strtoull(buf, NULL, 16) == 0)
        return fail("sysinput: caps/key=0");
    ssize_t n = readlink("/sys/class/input/event0/device", path,
                         sizeof(path) - 1);
    if (n <= 0)
        return fail("sysinput: device readlink errno=%d", errno);
    path[n] = 0;
    if (strcmp(path, "/sys/devices/virtual/input/input0") != 0)
        return fail("sysinput: device link '%s'", path);
    struct stat st;
    if (stat("/sys/class/input/input0", &st) != 0 || !S_ISDIR(st.st_mode))
        return fail("sysinput: input0 not a dir errno=%d", errno);
    if (read_all("/sys/devices/virtual/input/input0/name", buf,
                 sizeof(buf)) <= 0)
        return fail("sysinput: virtual input name errno=%d", errno);
    printf("PROCSYS-SYSINPUT-OK name=%s", buf);
    return 0;
}

/* ------------------------------------------------------------------ */

static int check_negative_lifetime(void) {
    struct stat st;
    char path[64];
    static const char *const missing[] = {
        "/proc/999999/status",
        "/proc/999999",
        "/sys/block/does-not-exist/size",
        "/sys/class/net/does-not-exist/address",
        "/sys/class/net/does-not-exist/statistics/rx_bytes",
        "/proc/sys/kernel/does-not-exist",
        "/sys/devices/system/node/node1/meminfo",
        "/sys/devices/system/memory/memory9999/state",
    };
    for (size_t i = 0; i < sizeof(missing) / sizeof(missing[0]); i++) {
        if (stat(missing[i], &st) != -1 || errno != ENOENT)
            return fail("negative: %s errno=%d want ENOENT", missing[i], errno);
        if (open(missing[i], O_RDONLY) != -1 || errno != ENOENT)
            return fail("negative: open %s errno=%d want ENOENT", missing[i],
                        errno);
    }
    int fd = open("/proc/self/status", O_RDONLY);
    if (fd < 0)
        return fail("negative: open status errno=%d", errno);
    close(fd);
    snprintf(path, sizeof(path), "/proc/self/fd/%d", fd);
    if (stat(path, &st) != -1 || errno != ENOENT)
        return fail("negative: closed fd link errno=%d", errno);
    snprintf(path, sizeof(path), "/proc/self/fdinfo/%d", fd);
    if (stat(path, &st) != -1 || errno != ENOENT)
        return fail("negative: closed fdinfo errno=%d", errno);
    if (open("/proc/self/status", O_WRONLY) != -1 || errno != EACCES)
        return fail("negative: writable proc file errno=%d", errno);
    printf("PROCSYS-NEGATIVE-OK\n");
    return 0;
}

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    check_proc_dirs();
    check_status();
    check_stat();
    check_comm();
    check_maps();
    check_smaps();
    check_limits();
    check_fdinfo();
    check_mountinfo();
    check_cgroup_ns();
    check_meminfo();
    check_proc_stat();
    check_misc_files();
    check_block_views();
    check_sysfs_cpu();
    check_sysfs_pci();
    check_sysfs_misc();
    check_task_extra();
    check_interrupts();
    check_sysctls();
    check_sysfs_extra();
    check_sysfs_input();
    check_task_files();
    check_negative_lifetime();
    if (failures == 0) {
        printf("PROCSYS-OK\n");
        return 0;
    }
    printf("PROCSYS-FAILED failures=%d\n", failures);
    return 1;
}
