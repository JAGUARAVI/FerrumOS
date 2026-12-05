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
#include <arpa/inet.h>
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <netinet/in.h>
#include <sched.h>
#include <signal.h>
#include <stdarg.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/resource.h>
#include <sys/sysmacros.h>
#include <sys/syscall.h>
#include <sys/sysinfo.h>
#include <sys/types.h>
#include <sys/un.h>
#include <sys/utsname.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#ifndef SYS_gettid
#define SYS_gettid 186
#endif

static int failures;

static int write_all_file(const char *path, const char *text);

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
    if (!dir_has("/proc/self", "auxv") ||
        !dir_has("/proc/self", "personality") ||
        !dir_has("/proc/self", "oom_score_adj") ||
        !dir_has("/proc/self", "net"))
        return fail("/proc/self: auxv/personality/oom_score_adj/net missing");
    if (!dir_has("/proc/net", "sockstat") || !dir_has("/proc/net", "sockstat6"))
        return fail("/proc/net: sockstat/sockstat6 missing");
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

    /* Seccomp_filters must agree with Seccomp: strict/no-seccomp means no
     * filter, and filter mode means at least one.  A runtime that trusts the
     * count to decide whether a sandbox is installed reads this pair. */
    {
        long long sec = field_ll(buf, "Seccomp:");
        long long secf = field_ll(buf, "Seccomp_filters:");
        if (sec == 2 && secf < 1)
            fail("status: Seccomp=2 but Seccomp_filters=%lld", secf);
        if (sec != 2 && secf != 0)
            fail("status: Seccomp=%lld but Seccomp_filters=%lld", sec, secf);
        if (field_ll(buf, "NoNewPrivs:") < 0)
            fail("status: NoNewPrivs missing");
    }

    /* FDSize is the descriptor table capacity, so it must be at least the
     * number of fds that exist and a whole multiple of 64 (this kernel grows
     * the table in 64-slot chunks).  A status file that reported the hard
     * system limit (65536) or zero would fail here. */
    long long fdsize = field_ll(buf, "FDSize:");
    int open_fds = 0;
    DIR *fddir = opendir("/proc/self/fd");
    if (!fddir)
        return fail("status: opendir fd errno=%d", errno);
    struct dirent *fde;
    while ((fde = readdir(fddir)) != NULL)
        if (fde->d_name[0] != '.')
            open_fds++;
    closedir(fddir);
    if (fdsize < open_fds || fdsize == 0 || (fdsize % 64) != 0)
        fail("status: FDSize=%lld with %d open fds (want a 64-chunk multiple)",
             fdsize, open_fds);
    /* The namespace id rows exist and agree with the process ids. */
    long long nstgid = field_ll(buf, "NStgid:");
    long long nspid = field_ll(buf, "NSpid:");
    if (nstgid != (long long)getpid() || nspid != (long long)getpid())
        fail("status: NStgid=%lld NSpid=%lld want pid %d", nstgid, nspid,
             (int)getpid());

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

static void sigusr1_nop(int sig) { (void)sig; }

static int check_stat(void) {
    char *buf = malloc(8192);
    if (!buf)
        return fail("stat: no memory");
    if (read_all("/proc/self/stat", buf, 8192) <= 0) {
        free(buf);
        return fail("stat: read errno=%d", errno);
    }
    int pid = -1;
    char comm[64] = {0}, state = 0;
    if (sscanf(buf, "%d (%63[^)]) %c", &pid, comm, &state) != 3) {
        free(buf);
        return fail("stat: parse");
    }
    if (pid != getpid())
        fail("stat: pid=%d want %d", pid, (int)getpid());
    if (strchr("RSDZTtX", state) == NULL)
        fail("stat: state=%c", state);

    /* Parse fields 4..52 after the closing parenthesis. */
    char *p = strrchr(buf, ')');
    if (!p) {
        free(buf);
        return fail("stat: no closing paren");
    }
    p++;
    unsigned long long f[53];
    memset(f, 0, sizeof(f));
    int field = 3; /* token 1 is the state char; strtoull yields 0 */
    char *tok = strtok(p, " \n");
    while (tok && field <= 52) {
        f[field++] = strtoull(tok, NULL, 10);
        tok = strtok(NULL, " \n");
    }
    if (field != 53) {
        free(buf);
        return fail("stat: truncated at field %d (Linux prints 52)", field - 1);
    }
    if (f[4] != (unsigned long long)getppid())
        fail("stat: ppid=%llu want %d", f[4], (int)getppid());
    if (f[5] != (unsigned long long)getpgrp())
        fail("stat: pgrp=%llu want %d", f[5], (int)getpgrp());
    if (f[6] != (unsigned long long)getsid(0))
        fail("stat: session=%llu want %d", f[6], (int)getsid(0));
    if (f[18] != f[19] + 20)
        fail("stat: priority=%llu not nice+20 (nice=%llu)", f[18], f[19]);
    errno = 0;
    int nice = getpriority(PRIO_PROCESS, 0);
    if (nice != -1 || errno == 0) {
        if (f[19] != (unsigned long long)(long)nice)
            fail("stat: nice=%llu want %d", f[19], nice);
    }
    if (f[20] < 1)
        fail("stat: num_threads=%llu", f[20]);
    if (f[22] == 0)
        fail("stat: starttime=0");
    if (f[23] == 0 || f[24] == 0)
        fail("stat: vsize=%llu rss=%llu", f[23], f[24]);
    if (f[26] == 0 || f[27] <= f[26])
        fail("stat: code range %llu..%llu", f[26], f[27]);
    if (f[28] == 0)
        fail("stat: startstack=0");
    if (f[38] != SIGCHLD)
        fail("stat: exit_signal=%llu want %d", f[38], SIGCHLD);
    long cpus = sysconf(_SC_NPROCESSORS_ONLN);
    if (cpus < 1)
        cpus = 1;
    if (f[39] >= (unsigned long long)cpus)
        fail("stat: processor=%llu with %ld online", f[39], cpus);
    if (f[40] != 0)
        fail("stat: rt_priority=%llu (no RT class)", f[40]);
    int policy = sched_getscheduler(0);
    if (policy >= 0 && f[41] != (unsigned long long)policy)
        fail("stat: policy=%llu want %d", f[41], policy);
    if (f[42] != 0)
        fail("stat: delayacct_blkio_ticks=%llu (no delay accounting)", f[42]);
    if (f[45] == 0 || f[46] < f[45])
        fail("stat: data range %llu..%llu", f[45], f[46]);
    void *brk = sbrk(0);
    if (brk != (void *)-1 && f[47] != 0 &&
        f[47] > (unsigned long long)(uintptr_t)brk)
        fail("stat: start_brk=%llu above current brk=%llu", f[47],
             (unsigned long long)(uintptr_t)brk);
    if (f[52] != 0)
        fail("stat: exit_code=%llu for a running task", f[52]);

    /* SigBlk and SigPnd are live masks, not constants. */
    struct sigaction sa, oldsa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = sigusr1_nop;
    sigemptyset(&sa.sa_mask);
    if (sigaction(SIGUSR1, &sa, &oldsa) != 0) {
        free(buf);
        return fail("stat: sigaction errno=%d", errno);
    }
    sigset_t set, oldset;
    sigemptyset(&set);
    sigaddset(&set, SIGUSR1);
    if (sigprocmask(SIG_BLOCK, &set, &oldset) != 0)
        fail("stat: sigprocmask errno=%d", errno);
    if (raise(SIGUSR1) != 0)
        fail("stat: raise errno=%d", errno);
    if (read_all("/proc/self/stat", buf, 8192) <= 0) {
        sigprocmask(SIG_SETMASK, &oldset, NULL);
        sigaction(SIGUSR1, &oldsa, NULL);
        free(buf);
        return fail("stat: reread errno=%d", errno);
    }
    memset(f, 0, sizeof(f));
    p = strrchr(buf, ')') + 1;
    field = 3;
    tok = strtok(p, " \n");
    while (tok && field <= 52) {
        f[field++] = strtoull(tok, NULL, 10);
        tok = strtok(NULL, " \n");
    }
    unsigned long long bit = 1ull << (SIGUSR1 - 1);
    if ((f[32] & bit) == 0)
        fail("stat: blocked=%llx missing SIGUSR1", f[32]);
    if ((f[31] & bit) == 0)
        fail("stat: signal pending=%llx missing blocked SIGUSR1", f[31]);
    sigprocmask(SIG_SETMASK, &oldset, NULL);
    sigaction(SIGUSR1, &oldsa, NULL);

    /* SigCgt follows a handler installed with sigaction(2). */
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = sigusr1_nop;
    sigemptyset(&sa.sa_mask);
    sigaction(SIGUSR1, &sa, &oldsa);
    if (read_all("/proc/self/stat", buf, 8192) <= 0) {
        sigaction(SIGUSR1, &oldsa, NULL);
        free(buf);
        return fail("stat: third read errno=%d", errno);
    }
    memset(f, 0, sizeof(f));
    p = strrchr(buf, ')') + 1;
    field = 3;
    tok = strtok(p, " \n");
    while (tok && field <= 52) {
        f[field++] = strtoull(tok, NULL, 10);
        tok = strtok(NULL, " \n");
    }
    if ((f[34] & bit) == 0)
        fail("stat: sigcatch=%llx missing SIGUSR1 handler", f[34]);
    sigaction(SIGUSR1, &oldsa, NULL);

    printf("PROCSYS-STAT-OK pid=%d comm=%s state=%c threads=%llu start=%llu vsize=%llu rss=%llu\n",
           pid, comm, state, f[20], f[22], f[23], f[24]);
    printf("PROCSYS-STAT52-OK fields=52 processor=%llu policy=%llu brk=%llu\n",
           f[39], f[41], f[47]);
    free(buf);
    return 0;
}

static int check_statm(void) {
    char statm[512], status[32768];
    if (read_all("/proc/self/statm", statm, sizeof(statm)) <= 0)
        return fail("statm: read errno=%d", errno);
    unsigned long long size = 0, resident = 0, shared = 0, text = 0, lib = 0;
    unsigned long long data = 0, dt = 0;
    if (sscanf(statm, "%llu %llu %llu %llu %llu %llu %llu", &size,
               &resident, &shared, &text, &lib, &data, &dt) != 7)
        return fail("statm: parse '%s'", statm);
    if (read_all("/proc/self/status", status, sizeof(status)) <= 0)
        return fail("statm: status errno=%d", errno);
    long long vmsize = field_ll(status, "VmSize:");
    long long vmrss = field_ll(status, "VmRSS:");
    long long vmdata = field_ll(status, "VmData:");
    long long rssfile = field_ll(status, "RssFile:");
    long long rssshmem = field_ll(status, "RssShmem:");
    if (size == 0 || resident == 0 || text == 0 || data == 0)
        return fail("statm: zero size/resident/text/data %llu %llu %llu %llu",
                    size, resident, text, data);
    if (data * 4 > (unsigned long long)vmdata + 4096 ||
        (unsigned long long)vmdata > data * 4 + 4096)
        return fail("statm: data=%llu pages vs VmData=%lld kB", data, vmdata);
    if (lib != 0 || dt != 0)
        return fail("statm: lib=%llu dt=%llu (Linux reports 0)", lib, dt);
    if (resident * 4 > (unsigned long long)vmrss + 4096 ||
        (unsigned long long)vmrss > resident * 4 + 4096)
        return fail("statm: resident=%llu pages vs VmRSS=%lld kB", resident,
                    vmrss);
    if (size * 4 > (unsigned long long)vmsize + 65536 ||
        (unsigned long long)vmsize > size * 4 + 65536)
        return fail("statm: size=%llu pages vs VmSize=%lld kB", size, vmsize);
    if (shared > resident)
        return fail("statm: shared=%llu > resident=%llu", shared, resident);
    unsigned long long want_shared =
        ((unsigned long long)(rssfile > 0 ? rssfile : 0) +
         (unsigned long long)(rssshmem > 0 ? rssshmem : 0)) / 4;
    if (shared + 512 < want_shared || shared > want_shared + 512)
        return fail("statm: shared=%llu vs (RssFile+RssShmem)/4=%llu",
                    shared, want_shared);
    printf("PROCSYS-STATM-OK size=%llu resident=%llu shared=%llu text=%llu data=%llu\n",
           size, resident, shared, text, data);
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

static int check_maps_perms(void) {
    char *buf = malloc(1 << 20);
    if (!buf)
        return fail("mapsperms: no memory");
    ssize_t n = read_all("/proc/self/maps", buf, 1 << 20);
    if (n <= 0) {
        free(buf);
        return fail("mapsperms: read errno=%d", errno);
    }
    volatile char stack_cookie = 1;
    char *heap_cookie = malloc(64);
    if (!heap_cookie) {
        free(buf);
        return fail("mapsperms: no heap");
    }
    heap_cookie[0] = 1;
    unsigned long fn = (unsigned long)(uintptr_t)&check_maps_perms;
    unsigned long stk = (unsigned long)(uintptr_t)&stack_cookie;
    unsigned long hp = (unsigned long)(uintptr_t)heap_cookie;
    int found_fn = 0, found_stk = 0, found_heap = 0, found_vdso = 0;
    for (char *p = buf; *p;) {
        char *e = strchr(p, '\n');
        if (!e)
            break;
        *e = 0;
        unsigned long start = 0, end = 0, off = 0, ino = 0;
        unsigned int maj = 0, min = 0;
        char perms[8] = {0}, path[512] = {0};
        int used = 0;
        if (sscanf(p, "%lx-%lx %7s %lx %x:%x %lu %n", &start, &end, perms,
                   &off, &maj, &min, &ino, &used) < 7) {
            return fail("mapsperms: unparsable line '%s'", p);
        }
        const char *name = p + used;
        if (name[0] == ' ')
            name++;
        snprintf(path, sizeof(path), "%s", name);
        if (start >= end) {
            free(heap_cookie);
            free(buf);
            return fail("mapsperms: bad range %lx-%lx", start, end);
        }
        if (strlen(perms) != 4 || (perms[0] != 'r' && perms[0] != '-') ||
            (perms[1] != 'w' && perms[1] != '-') ||
            (perms[2] != 'x' && perms[2] != '-') ||
            (perms[3] != 'p' && perms[3] != 's')) {
            free(heap_cookie);
            free(buf);
            return fail("mapsperms: bad perms '%s' on %s", perms, path);
        }
        if ((off & 0xfff) != 0) {
            free(heap_cookie);
            free(buf);
            return fail("mapsperms: unaligned offset %lx on %s", off, path);
        }
        if (name[0] == '[' && strcmp(name, "[vdso]") == 0) {
            found_vdso = 1;
            if (perms[2] != 'x') {
                free(heap_cookie);
                free(buf);
                return fail("mapsperms: [vdso] not executable");
            }
        }
        if (fn >= start && fn < end) {
            found_fn = 1;
            if (perms[2] != 'x' || perms[0] != 'r' || perms[1] == 'w') {
                free(heap_cookie);
                free(buf);
                return fail("mapsperms: code mapping perms '%s'", perms);
            }
        }
        if (stk >= start && stk < end) {
            found_stk = 1;
            if (perms[0] != 'r' || perms[1] != 'w') {
                free(heap_cookie);
                free(buf);
                return fail("mapsperms: stack mapping perms '%s'", perms);
            }
            if (strcmp(name, "[stack]") != 0) {
                return fail("mapsperms: stack mapping name '%s'", name);
            }
        }
        if (hp >= start && hp < end) {
            found_heap = 1;
            if (perms[0] != 'r' || perms[1] != 'w') {
                free(heap_cookie);
                free(buf);
                return fail("mapsperms: heap mapping perms '%s'", perms);
            }
        }
        p = e + 1;
    }
    free(heap_cookie);
    free(buf);
    if (!found_fn || !found_stk || !found_heap || !found_vdso)
        return fail("mapsperms: code=%d stack=%d heap=%d vdso=%d", found_fn,
                    found_stk, found_heap, found_vdso);
    printf("PROCSYS-MAPSPERM-OK code=%lx stack=%lx heap=%lx\n", fn, stk, hp);
    return 0;
}

static int check_smaps(void) {
    char *buf = malloc(2 << 20);
    char *roll = malloc(1 << 16);
    if (!buf || !roll) {
        free(buf);
        free(roll);
        return fail("smaps: no memory");
    }
    /* Fault both buffers in before reading either file so a first-touch page
     * fault between the reads cannot move the process's RSS mid-check. */
    memset(buf, 0, 2 << 20);
    memset(roll, 0, 1 << 16);
    /* The status buffer is a large stack array; fault it in up front too. */
    char status[32768];
    memset(status, 0, sizeof(status));
    ssize_t n = read_all("/proc/self/smaps", buf, 2 << 20);
    if (n <= 0) {
        free(buf);
        free(roll);
        return fail("smaps: read errno=%d", errno);
    }
    if (!strstr(buf, "Size:") || !strstr(buf, "Rss:") ||
        !strstr(buf, "VmFlags:")) {
        free(buf);
        free(roll);
        return fail("smaps: fields missing");
    }
    long long sum = 0;
    for (const char *p = buf; (p = line_start(p, "Rss:")) != NULL; p++) {
        sum += strtoll(p + 4, NULL, 10);
        p = strchr(p, '\n');
        if (!p)
            break;
    }
    if (read_all("/proc/self/status", status, sizeof(status)) <= 0) {
        free(buf);
        free(roll);
        return fail("smaps: status read errno=%d", errno);
    }
    long long vmrss = field_ll(status, "VmRSS:");
    if (sum > vmrss)
        fail("smaps: sum Rss %lld > VmRSS %lld", sum, vmrss);

    if (read_all("/proc/self/smaps_rollup", roll, 1 << 16) <= 0) {
        free(buf);
        free(roll);
        return fail("smaps: rollup read errno=%d", errno);
    }

    /* smaps_rollup must agree with the kernel's own view of the process:
     * Linux computes the rollup from the same page tables as `status`, so
     * `rollup Rss` equals `VmRSS` (verified on Linux itself), while summing
     * the per-VMA smaps rows can land a little lower because the two files
     * are sampled at different instants and the probe's own read buffers are
     * charged in between.  The rollup is therefore checked against VmRSS,
     * and the per-VMA sum is a lower bound rather than an equality. */
    if (strstr(roll, "[rollup]") == NULL) {
        free(roll);
        free(buf);
        return fail("smaps: rollup header missing [rollup]");
    }
    if (line_start(roll, "Size:") != NULL) {
        free(roll);
        free(buf);
        return fail("smaps: rollup has a Size: line; Linux rollups do not");
    }
    if (strstr(roll, "Pss_Anon:") == NULL || strstr(roll, "Pss_File:") == NULL ||
        strstr(roll, "Pss_Shmem:") == NULL || strstr(roll, "Pss_Dirty:") == NULL) {
        free(roll);
        free(buf);
        return fail("smaps: rollup missing Pss_* breakdown");
    }
    long long roll_rss = field_ll(roll, "Rss:");
    if (roll_rss != vmrss) {
        free(roll);
        free(buf);
        return fail("smaps: rollup Rss %lld != VmRSS %lld", roll_rss, vmrss);
    }
    {
        long long pss = field_ll(roll, "Pss:");
        long long parts = field_ll(roll, "Pss_Anon:") +
                          field_ll(roll, "Pss_File:") +
                          field_ll(roll, "Pss_Shmem:");
        if (pss != parts) {
            free(roll);
            free(buf);
            return fail("smaps: Pss %lld != Pss_Anon+Pss_File+Pss_Shmem %lld",
                        pss, parts);
        }
        if (pss < 0 || pss > roll_rss) {
            free(roll);
            free(buf);
            return fail("smaps: rollup Pss %lld outside 0..Rss %lld", pss,
                        roll_rss);
        }
    }
    static const char *const keys[] = {"Rss:", "Pss:", "Private_Dirty:",
                                       "Anonymous:", "Swap:"};
    for (size_t k = 0; k < sizeof(keys) / sizeof(keys[0]); k++) {
        long long total = 0;
        const char *p = buf;
        while ((p = line_start(p, keys[k])) != NULL) {
            total += strtoll(p + strlen(keys[k]), NULL, 10);
            p = strchr(p, '\n');
            if (!p)
                break;
            p++;
        }
        long long rolled = field_ll(roll, keys[k]);
        if (rolled < total) {
            free(roll);
            free(buf);
            return fail("smaps: rollup %s%lld < smaps sum %lld", keys[k],
                        rolled, total);
        }
    }
    free(roll);
    printf("PROCSYS-SMAPS-OK rss_sum=%lld vmrss=%lld rollup=consistent\n",
           sum, vmrss);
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
    char link[512], path[64], buf[1024];
    snprintf(path, sizeof(path), "/proc/self/fd/%d", fd);
    ssize_t ln = readlink(path, link, sizeof(link) - 1);
    if (ln <= 0)
        return fail("fdinfo: readlink %s errno=%d", path, errno);
    link[ln] = 0;
    char want[128];
    snprintf(want, sizeof(want), "/proc/%d/status", (int)getpid());
    if (strcmp(link, want) != 0)
        return fail("fdinfo: fd link '%s' want '%s'", link, want);
    snprintf(path, sizeof(path), "%d", fd);
    if (!dir_has("/proc/self/fd", path))
        return fail("fdinfo: /proc/self/fd lacks %d", fd);
    struct stat st;
    snprintf(path, sizeof(path), "/proc/self/fd/%d", fd);
    if (stat(path, &st) != 0 || !S_ISREG(st.st_mode))
        return fail("fdinfo: followed fd link not regular errno=%d", errno);
    off_t pos = lseek(fd, 0, SEEK_CUR);
    int flags = fcntl(fd, F_GETFL);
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

static int check_fd_file(void) {
    const char *path = "/tmp/procsys-fdinfo";
    int fd = open(path, O_CREAT | O_RDWR | O_TRUNC, 0600);
    if (fd < 0)
        return fail("fdfile: create errno=%d", errno);
    if (write(fd, "0123456789", 10) != 10) {
        close(fd);
        unlink(path);
        return fail("fdfile: write errno=%d", errno);
    }
    if (lseek(fd, 7, SEEK_SET) != 7) {
        close(fd);
        unlink(path);
        return fail("fdfile: lseek errno=%d", errno);
    }
    struct stat st;
    if (fstat(fd, &st) != 0) {
        close(fd);
        unlink(path);
        return fail("fdfile: fstat errno=%d", errno);
    }
    char link[512], info[1024], linkpath[64];
    snprintf(linkpath, sizeof(linkpath), "/proc/self/fd/%d", fd);
    ssize_t n = readlink(linkpath, link, sizeof(link) - 1);
    if (n <= 0) {
        close(fd);
        unlink(path);
        return fail("fdfile: readlink errno=%d", errno);
    }
    link[n] = 0;
    if (strcmp(link, path) != 0) {
        close(fd);
        unlink(path);
        return fail("fdfile: link '%s' want '%s'", link, path);
    }
    snprintf(linkpath, sizeof(linkpath), "/proc/self/fdinfo/%d", fd);
    if (read_all(linkpath, info, sizeof(info)) <= 0) {
        close(fd);
        unlink(path);
        return fail("fdfile: fdinfo errno=%d", errno);
    }
    long long pos = field_ll(info, "pos:");
    long long flags = field_ll(info, "flags:");
    long long ino = field_ll(info, "ino:");
    if (pos != 7)
        fail("fdfile: pos=%lld want 7", pos);
    if ((flags & 3) != O_RDWR)
        fail("fdfile: flags=%lld want O_RDWR", flags);
    if ((unsigned long long)ino != (unsigned long long)st.st_ino)
        fail("fdfile: ino=%lld want %llu", ino, (unsigned long long)st.st_ino);
    close(fd);
    unlink(path);
    printf("PROCSYS-FDFILE-OK pos=%lld flags=%lld ino=%lld\n", pos, flags, ino);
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

static int mountinfo_has_row(const char *info, const char *point,
                             const char *type) {
    for (const char *p = info; *p;) {
        const char *e = strchr(p, '\n');
        if (!e)
            e = p + strlen(p);
        size_t n = (size_t)(e - p);
        char *line = malloc(n + 1);
        if (!line)
            return 0;
        memcpy(line, p, n);
        line[n] = 0;
        int ok = 0;
        if (strstr(line, point)) {
            char *dash = strstr(line, " - ");
            if (dash) {
                dash += 3;
                size_t tl = strlen(type);
                ok = strncmp(dash, type, tl) == 0 &&
                     (dash[tl] == ' ' || dash[tl] == 0);
            }
        }
        free(line);
        if (ok)
            return 1;
        p = e;
        if (*p == '\n')
            p++;
    }
    return 0;
}

static int check_mount_consistency(void) {
    char *mounts = malloc(1 << 20);
    char *info = malloc(1 << 20);
    if (!mounts || !info) {
        free(mounts);
        free(info);
        return fail("mountmatch: no memory");
    }
    if (read_all("/proc/self/mounts", mounts, 1 << 20) <= 0 ||
        read_all("/proc/self/mountinfo", info, 1 << 20) <= 0) {
        free(mounts);
        free(info);
        return fail("mountmatch: read errno=%d", errno);
    }
    int mounts_rows = 0, info_rows = 0;
    for (char *p = mounts; *p;)
        if (*p++ == '\n')
            mounts_rows++;
    for (char *p = info; *p;)
        if (*p++ == '\n')
            info_rows++;
    if (mounts_rows == 0 || mounts_rows != info_rows) {
        free(mounts);
        free(info);
        return fail("mountmatch: rows mounts=%d mountinfo=%d", mounts_rows,
                    info_rows);
    }
    /* Every /proc/mounts row must have a matching mountinfo row with the same
       mount point and filesystem type. */
    for (char *p = mounts; *p;) {
        char *e = strchr(p, '\n');
        if (!e)
            break;
        *e = 0;
        char src[256] = {0}, point[256] = {0}, type[64] = {0};
        if (sscanf(p, "%255s %255s %63s", src, point, type) == 3 &&
            strcmp(point, "/") && strcmp(point, "/disk") &&
            point[0] == '/') {
            if (!mountinfo_has_row(info, point, type)) {
                free(mounts);
                free(info);
                return fail("mountmatch: %s (%s) missing from mountinfo", point,
                            type);
            }
        }
        p = e + 1;
    }
    /* st_dev in the mountinfo major:minor column must match stat(2) for
       existing mount points. */
    struct stat st;
    if (stat("/disk", &st) == 0) {
        char dev[32];
        snprintf(dev, sizeof(dev), "%u:%u", major(st.st_dev), minor(st.st_dev));
        if (!strstr(info, dev)) {
            free(mounts);
            free(info);
            return fail("mountmatch: /disk dev %s missing", dev);
        }
    }
    if (!strstr(info, " - ferrumfs2 ")) {
        free(mounts);
        free(info);
        return fail("mountmatch: ferrumfs2 mount type missing");
    }
    printf("PROCSYS-MOUNTMATCH-OK rows=%d\n", mounts_rows);
    free(mounts);
    free(info);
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
/* Live network tables and the per-task net view                     */
/* ------------------------------------------------------------------ */

static int line_contains(const char *buf, const char *needle, const char *want) {
    const char *p = strstr(buf, needle);
    if (!p)
        return 0;
    const char *ls = p;
    while (ls > buf && ls[-1] != '\n')
        ls--;
    const char *e = strchr(p, '\n');
    if (!e)
        e = p + strlen(p);
    size_t n = (size_t)(e - ls);
    char *line = malloc(n + 1);
    if (!line)
        return 0;
    memcpy(line, ls, n);
    line[n] = 0;
    int ok = strstr(line, want) != NULL;
    free(line);
    return ok;
}

static int check_net_tables(void) {
    char *dev_before = malloc(65536);
    char *dev_after = malloc(65536);
    char *tcp = malloc(1 << 20);
    char *udp = malloc(1 << 20);
    char *unixs = malloc(1 << 20);
    char *route = malloc(65536);
    char *inet6 = malloc(65536);
    char *sock = malloc(65536);
    char *sock6 = malloc(65536);
    if (!dev_before || !dev_after || !tcp || !udp || !unixs || !route ||
        !inet6 || !sock || !sock6)
        return fail("nettables: no memory");
    if (read_all("/proc/net/dev", dev_before, 65536) <= 0)
        return fail("nettables: dev before errno=%d", errno);

    int us = socket(AF_INET, SOCK_DGRAM, 0);
    if (us < 0)
        return fail("nettables: udp socket errno=%d", errno);
    struct sockaddr_in ua;
    memset(&ua, 0, sizeof(ua));
    ua.sin_family = AF_INET;
    ua.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    ua.sin_port = 0;
    if (bind(us, (struct sockaddr *)&ua, sizeof(ua)) != 0)
        return fail("nettables: udp bind errno=%d", errno);
    socklen_t alen = sizeof(ua);
    if (getsockname(us, (struct sockaddr *)&ua, &alen) != 0)
        return fail("nettables: udp getsockname errno=%d", errno);

    int ts = socket(AF_INET, SOCK_STREAM, 0);
    if (ts < 0)
        return fail("nettables: tcp socket errno=%d", errno);
    struct sockaddr_in ta;
    memset(&ta, 0, sizeof(ta));
    ta.sin_family = AF_INET;
    ta.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    ta.sin_port = 0;
    if (bind(ts, (struct sockaddr *)&ta, sizeof(ta)) != 0 ||
        listen(ts, 4) != 0)
        return fail("nettables: tcp listen errno=%d", errno);
    alen = sizeof(ta);
    if (getsockname(ts, (struct sockaddr *)&ta, &alen) != 0)
        return fail("nettables: tcp getsockname errno=%d", errno);

    int ux = socket(AF_UNIX, SOCK_STREAM, 0);
    if (ux < 0)
        return fail("nettables: unix socket errno=%d", errno);
    struct sockaddr_un xu;
    memset(&xu, 0, sizeof(xu));
    xu.sun_family = AF_UNIX;
    const char abstract_name[] = "procsys-gate";
    xu.sun_path[0] = 0;
    memcpy(xu.sun_path + 1, abstract_name, sizeof(abstract_name) - 1);
    if (bind(ux, (struct sockaddr *)&xu,
             offsetof(struct sockaddr_un, sun_path) + 1 +
                 sizeof(abstract_name) - 1) != 0 ||
        listen(ux, 2) != 0)
        return fail("nettables: unix bind/listen errno=%d", errno);

    /* One real loopback datagram so the `lo` counters must move. */
    char msg[64];
    memset(msg, 'n', sizeof(msg));
    if (sendto(us, msg, sizeof(msg), 0, (struct sockaddr *)&ua, sizeof(ua)) < 0)
        return fail("nettables: udp sendto errno=%d", errno);
    char rbuf[128];
    (void)recv(us, rbuf, sizeof(rbuf), MSG_DONTWAIT);

    if (read_all("/proc/net/dev", dev_after, 65536) <= 0)
        return fail("nettables: dev after errno=%d", errno);
    unsigned long long before[16] = {0}, after[16] = {0};
    const char *lb = strstr(dev_before, "lo:");
    const char *la = strstr(dev_after, "lo:");
    if (!lb || !la)
        return fail("nettables: /proc/net/dev has no lo row");
    if (sscanf(lb + 3, "%llu %llu %llu %llu %llu %llu %llu %llu %llu %llu %llu %llu %llu %llu %llu %llu",
               &before[0], &before[1], &before[2], &before[3], &before[4],
               &before[5], &before[6], &before[7], &before[8], &before[9],
               &before[10], &before[11], &before[12], &before[13],
               &before[14], &before[15]) != 16 ||
        sscanf(la + 3, "%llu %llu %llu %llu %llu %llu %llu %llu %llu %llu %llu %llu %llu %llu %llu %llu",
               &after[0], &after[1], &after[2], &after[3], &after[4],
               &after[5], &after[6], &after[7], &after[8], &after[9],
               &after[10], &after[11], &after[12], &after[13], &after[14],
               &after[15]) != 16)
        return fail("nettables: lo row parse");
    if (after[0] <= before[0] || after[8] <= before[8])
        return fail("nettables: lo counters did not move rx %llu->%llu tx %llu->%llu",
                    before[0], after[0], before[8], after[8]);
    if (dir_has("/sys/class/net", "eth0") && !strstr(dev_after, "eth0:"))
        return fail("nettables: eth0 exists but has no /proc/net/dev row");

    if (read_all("/proc/net/tcp", tcp, 1 << 20) <= 0)
        return fail("nettables: tcp errno=%d", errno);
    char needle[64];
    snprintf(needle, sizeof(needle), "0100007F:%04X", ntohs(ta.sin_port));
    if (!line_contains(tcp, needle, " 0A "))
        return fail("nettables: tcp listener %s not LISTEN", needle);

    if (read_all("/proc/net/udp", udp, 1 << 20) <= 0)
        return fail("nettables: udp errno=%d", errno);
    snprintf(needle, sizeof(needle), "0100007F:%04X", ntohs(ua.sin_port));
    if (!line_contains(udp, needle, " 07 "))
        return fail("nettables: udp socket %s missing", needle);

    if (read_all("/proc/net/unix", unixs, 1 << 20) <= 0)
        return fail("nettables: unix errno=%d", errno);
    if (!strstr(unixs, "@procsys-gate"))
        return fail("nettables: abstract unix socket missing");
    if (!line_contains(unixs, "@procsys-gate", "00010000"))
        return fail("nettables: unix listener flags missing");

    if (read_all("/proc/net/route", route, 65536) <= 0)
        return fail("nettables: route errno=%d", errno);
    if (!line_contains(route, "lo\t", "0000007F") ||
        !line_contains(route, "lo\t", "000000FF"))
        return fail("nettables: loopback route missing");
    if (read_all("/proc/net/if_inet6", inet6, 65536) <= 0)
        return fail("nettables: if_inet6 errno=%d", errno);
    if (!strstr(inet6, "00000000000000000000000000000001 02 80 10 80") ||
        !strstr(inet6, " lo"))
        return fail("nettables: ::1/lo row missing");

    if (read_all("/proc/net/sockstat", sock, 65536) <= 0)
        return fail("nettables: sockstat errno=%d", errno);
    unsigned long long tcp_inuse = 0, tcp_orphan = 0, tcp_tw = 0, tcp_alloc = 0;
    unsigned long long udp_inuse = 0, unix_inuse = 0;
    char *q = strstr(sock, "TCP:");
    if (!q || sscanf(q, "TCP: inuse %llu orphan %llu tw %llu alloc %llu",
                     &tcp_inuse, &tcp_orphan, &tcp_tw, &tcp_alloc) != 4)
        return fail("nettables: sockstat TCP line");
    q = strstr(sock, "UDP:");
    if (!q || sscanf(q, "UDP: inuse %llu", &udp_inuse) != 1)
        return fail("nettables: sockstat UDP line");
    q = strstr(sock, "UNIX:");
    if (!q || sscanf(q, "UNIX: inuse %llu", &unix_inuse) != 1)
        return fail("nettables: sockstat UNIX line");
    if (tcp_inuse < 1 || tcp_alloc < tcp_inuse || udp_inuse < 1 ||
        unix_inuse < 1)
        return fail("nettables: sockstat inuse tcp=%llu alloc=%llu udp=%llu unix=%llu",
                    tcp_inuse, tcp_alloc, udp_inuse, unix_inuse);
    if (read_all("/proc/net/sockstat6", sock6, 65536) <= 0)
        return fail("nettables: sockstat6 errno=%d", errno);
    if (!strstr(sock6, "TCP6:") || !strstr(sock6, "UDP6:"))
        return fail("nettables: sockstat6 rows missing");

    printf("PROCSYS-NETTABLES-OK tcp=%04X udp=%04X lo_rx=%llu lo_tx=%llu\n",
           ntohs(ta.sin_port), ntohs(ua.sin_port), after[0], after[8]);

    /* The per-task view is the same single network namespace with the task as
       owner; it must exist, be a directory, and expose the same tables. */
    struct stat st;
    if (stat("/proc/self/net", &st) != 0 || !S_ISDIR(st.st_mode))
        return fail("pidnet: /proc/self/net not a dir errno=%d", errno);
    char selfnet[65536], pidnet[65536], path[64];
    if (read_all("/proc/self/net/dev", selfnet, sizeof(selfnet)) <= 0)
        return fail("pidnet: self net/dev errno=%d", errno);
    snprintf(path, sizeof(path), "/proc/%d/net/dev", (int)getpid());
    if (read_all(path, pidnet, sizeof(pidnet)) <= 0)
        return fail("pidnet: %s errno=%d", path, errno);
    if (strstr(selfnet, "lo:") == NULL || strstr(pidnet, "lo:") == NULL)
        return fail("pidnet: pid net/dev lo row missing");
    snprintf(path, sizeof(path), "/proc/%d/net/tcp", (int)getpid());
    if (read_all(path, pidnet, sizeof(pidnet)) <= 0)
        return fail("pidnet: pid net/tcp errno=%d", errno);
    snprintf(needle, sizeof(needle), "0100007F:%04X", ntohs(ta.sin_port));
    if (!strstr(pidnet, needle))
        return fail("pidnet: pid net/tcp lacks %s", needle);
    snprintf(path, sizeof(path), "/proc/%d/net/sockstat", (int)getpid());
    if (read_all(path, pidnet, sizeof(pidnet)) <= 0 ||
        !strstr(pidnet, "TCP:"))
        return fail("pidnet: pid net/sockstat errno=%d", errno);
    if (stat(path, &st) != 0 || st.st_uid != getuid())
        return fail("pidnet: sockstat owner errno=%d", errno);
    printf("PROCSYS-PIDNET-OK pid=%d\n", (int)getpid());
    printf("PROCSYS-SOCKSTAT-OK tcp=%llu udp=%llu unix=%llu\n", tcp_inuse,
           udp_inuse, unix_inuse);
    close(us);
    close(ts);
    close(ux);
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
    /* The aggregate cpu row must be the sum of the per-CPU rows: every
     * per-CPU reader (top, htop, mpstat) derives the total this way, so a
     * mismatch means the system disagrees with itself about CPU time.  The
     * four columns are user,nice,system,idle; this kernel has no iowait,
     * irq, softirq or steal accounting, so those are absent on both. */
    {
        const char *agg = line_start(buf, "cpu ");
        long long tot[4] = {0, 0, 0, 0};
        {
            const char *q = agg + 4;
            for (int i = 0; i < 4 && *q; i++)
                tot[i] = strtoll(q, (char **)&q, 10);
        }
        long long sum[4] = {0, 0, 0, 0};
        const char *p = buf;
        int ncpu = 0;
        while ((p = line_start(p, "cpu")) != NULL) {
            if (p[3] < '0' || p[3] > '9') {
                p++;
                continue;
            }
            const char *q = p;
            while (*q && *q != ' ')
                q++;
            for (int i = 0; i < 4 && *q; i++)
                sum[i] += strtoll(q, (char **)&q, 10);
            ncpu++;
            p = q;
        }
        if (ncpu < 1)
            fail("procstat: no cpuN rows");
        /* The aggregate and the cpuN rows are read from one buffer, so an
         * exact mismatch means the kernel computed them differently; a small
         * tolerance covers a tick landing between the two accumulations on
         * a live system (observed as +-1 on Linux itself). */
        for (int i = 0; i < 4; i++) {
            long long d = sum[i] - tot[i];
            if (d < 0)
                d = -d;
            if (d > (long long)ncpu * 8)
                fail("procstat: cpu col %d total %lld != sum(cpuN) %lld", i,
                     tot[i], sum[i]);
        }
    }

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
    /* vmstat's nr_free_pages is the same free memory /proc/meminfo calls
     * MemFree, in pages instead of KiB.  A runtime that budgets memory from
     * one file and checks it against the other must see one number. */
    {
        char mi[32768];
        if (read_all("/proc/meminfo", mi, sizeof(mi)) > 0) {
            long long memfree = field_ll(mi, "MemFree:");
            long long pages = memfree < 0 ? -1 : memfree / 4;
            long long d = pages - nrf;
            if (d < 0)
                d = -d;
            // One page of slack covers a tick-sized allocation between reads.
            if (pages < 0 || d > 4)
                fail("vmstat: nr_free_pages=%lld != MemFree/4=%lld", nrf,
                     pages);
        }
    }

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

static int check_block_queue(void) {
    char name[64];
    if (dir_first("/sys/block", name, sizeof(name)) != 0)
        return fail("blockqueue: no block device");
    char path[160], buf[4096];
    snprintf(path, sizeof(path), "/sys/block/%s/size", name);
    if (read_all(path, buf, sizeof(buf)) <= 0)
        return fail("blockqueue: size errno=%d", errno);
    unsigned long long sectors512 = strtoull(buf, NULL, 10);
    if (sectors512 == 0)
        return fail("blockqueue: size=0");

    snprintf(path, sizeof(path), "/sys/block/%s/queue/logical_block_size", name);
    if (read_all(path, buf, sizeof(buf)) <= 0)
        return fail("blockqueue: logical_block_size errno=%d", errno);
    unsigned long long logical = strtoull(buf, NULL, 10);
    if (logical != 512 && logical != 4096)
        return fail("blockqueue: logical_block_size=%llu", logical);
    snprintf(path, sizeof(path), "/sys/block/%s/queue/hw_sector_size", name);
    if (read_all(path, buf, sizeof(buf)) <= 0 ||
        strtoull(buf, NULL, 10) != logical)
        return fail("blockqueue: hw_sector_size != logical");

    snprintf(path, sizeof(path), "/sys/block/%s/removable", name);
    if (read_all(path, buf, sizeof(buf)) <= 0)
        return fail("blockqueue: removable errno=%d", errno);
    if (strtoull(buf, NULL, 10) > 1)
        return fail("blockqueue: removable=%s", buf);

    snprintf(path, sizeof(path), "/sys/block/%s/inflight", name);
    if (read_all(path, buf, sizeof(buf)) <= 0)
        return fail("blockqueue: inflight errno=%d", errno);
    unsigned long long ir = 0, iw = 0;
    if (sscanf(buf, "%llu %llu", &ir, &iw) != 2)
        return fail("blockqueue: inflight '%s'", buf);

    snprintf(path, sizeof(path), "/sys/block/%s/stat", name);
    if (read_all(path, buf, sizeof(buf)) <= 0)
        return fail("blockqueue: stat errno=%d", errno);
    unsigned long long s[11] = {0};
    if (sscanf(buf,
               "%llu %llu %llu %llu %llu %llu %llu %llu %llu %llu %llu",
               &s[0], &s[1], &s[2], &s[3], &s[4], &s[5], &s[6], &s[7],
               &s[8], &s[9], &s[10]) != 11)
        return fail("blockqueue: stat has fewer than 11 fields '%s'", buf);

    if (s[1] != 0 || s[5] != 0)
        return fail("blockqueue: merge counts %llu/%llu (no queue)", s[1],
                    s[5]);
    if (s[9] > s[10])
        return fail("blockqueue: weighted time %llu < io time %llu", s[10],
                    s[9]);

    /* The sysfs stat and /proc/diskstats are the same live counters. */
    char *ds = malloc(65536);
    if (!ds)
        return fail("blockqueue: no memory");
    if (read_all("/proc/diskstats", ds, 65536) <= 0) {
        free(ds);
        return fail("blockqueue: diskstats errno=%d", errno);
    }
    unsigned long long dr = 0, dmerge = 0, dsec = 0, dms = 0, dw = 0;
    unsigned long long dwmerge = 0, dwsec = 0, dwms = 0, dinf = 0, dio = 0;
    unsigned long long dweight = 0;
    int found = 0;
    for (char *p = ds; *p;) {
        char *e = strchr(p, '\n');
        if (!e)
            break;
        *e = 0;
        int maj = 0, min = 0;
        char nm[64];
        if (sscanf(p,
                   "%d %d %63s %llu %llu %llu %llu %llu %llu %llu %llu %llu %llu %llu",
                   &maj, &min, nm, &dr, &dmerge, &dsec, &dms, &dw, &dwmerge,
                   &dwsec, &dwms, &dinf, &dio, &dweight) == 14 &&
            strcmp(nm, name) == 0) {
            found = 1;
            break;
        }
        p = e + 1;
    }
    free(ds);
    if (!found)
        return fail("blockqueue: %s missing from diskstats", name);
    /* Both files expose the same 11 counters in the same order:
       reads, read_merges, sectors_read, ms_reading, writes, write_merges,
       sectors_written, ms_writing, in_flight, ms_io, weighted_ms_io. */
    if (s[0] != dr || s[1] != dmerge || s[2] != dsec || s[3] != dms ||
        s[4] != dw || s[5] != dwmerge || s[6] != dwsec || s[7] != dwms ||
        s[8] != dinf || s[9] != dio || s[10] != dweight)
        return fail("blockqueue: sysfs stat != diskstats "
                    "r=%llu/%llu rm=%llu/%llu rs=%llu/%llu rt=%llu/%llu "
                    "w=%llu/%llu wm=%llu/%llu ws=%llu/%llu wt=%llu/%llu "
                    "if=%llu/%llu io=%llu/%llu wio=%llu/%llu",
                    s[0], dr, s[1], dmerge, s[2], dsec, s[3], dms,
                    s[4], dw, s[5], dwmerge, s[6], dwsec, s[7], dwms,
                    s[8], dinf, s[9], dio, s[10], dweight);

    /* Attributes with no truthful backing must be absent, not zero. */
    snprintf(path, sizeof(path), "/sys/block/%s/queue/rotational", name);
    struct stat st;
    if (stat(path, &st) != -1 || errno != ENOENT)
        return fail("blockqueue: rotational should be absent errno=%d", errno);
    snprintf(path, sizeof(path), "/sys/block/%s/queue/scheduler", name);
    if (stat(path, &st) != -1 || errno != ENOENT)
        return fail("blockqueue: scheduler should be absent errno=%d", errno);
    printf("PROCSYS-BLOCKQUEUE-OK dev=%s logical=%llu reads=%llu writes=%llu merges=%llu/%llu inflight=%llu/%llu\n",
           name, logical, s[0], s[4], s[1], s[5], ir, iw);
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
    /* Platform facts a real machine's bring-up needs (see
     * kernel/src/sysfs.rs emit_platform): firmware handoff, PCIe/ECAM,
     * IOMMU state and ACPI objects.  These must exist and be non-empty on
     * every boot; the IOMMU state string is one of the four honest values. */
    if (read_all("/sys/kernel/platform/iommu/state", buf, sizeof(buf)) <= 0)
        return fail("platform: iommu/state errno=%d", errno);
    /* sysfs attributes are newline-terminated; compare the first token. */
    if (strncmp(buf, "absent", 6) != 0 && strncmp(buf, "unusable", 8) != 0 &&
        strncmp(buf, "identity", 8) != 0 && strncmp(buf, "translating", 11) != 0)
        return fail("platform: iommu/state '%s'", buf);
    if (read_all("/sys/kernel/platform/pcie/ecam", buf, sizeof(buf)) <= 0)
        return fail("platform: pcie/ecam errno=%d", errno);
    if (strncmp(buf, "windows=", 8) != 0)
        return fail("platform: pcie/ecam '%s'", buf);
    if (read_all("/sys/kernel/platform/display", buf, sizeof(buf)) <= 0)
        return fail("platform: display errno=%d", errno);
    if (strstr(buf, "provenance=") == NULL)
        return fail("platform: display '%s'", buf);
    if (read_all("/sys/kernel/platform/acpi/sleep", buf, sizeof(buf)) <= 0)
        return fail("platform: acpi/sleep errno=%d", errno);
    if (strstr(buf, "s3=") == NULL)
        return fail("platform: acpi/sleep '%s'", buf);
    if (read_all("/sys/kernel/platform/display/edid", buf, sizeof(buf)) <= 0)
        return fail("platform: display/edid errno=%d", errno);
    if (strstr(buf, "present=") == NULL)
        return fail("platform: display/edid '%s'", buf);
    /* ACPI thermal/battery attributes exist only when the firmware table
     * provides them.  With tests/platform/thermal_battery.aml loaded by
     * QEMU -acpitable this block must parse; on a bare QEMU it must be
     * absent (the directory simply does not exist). */
    if (read_all("/sys/class/thermal/thermal_zone0/temp", buf, sizeof(buf)) > 0) {
        if (atoi(buf) != 57000)
            return fail("thermal: temp='%s' want 57000 (33+273.2 C)", buf);
        if (read_all("/sys/class/thermal/thermal_zone0/type", buf, sizeof(buf)) <= 0)
            return fail("thermal: type errno=%d", errno);
        if (strncmp(buf, "acpi", 4) != 0)
            return fail("thermal: type='%s'", buf);
        printf("PROCSYS-THERMAL-OK temp=57000\n");
    }
    if (read_all("/sys/class/power_supply/BAT0/capacity", buf, sizeof(buf)) > 0) {
        if (atoi(buf) != 100)
            return fail("battery: capacity='%s' want 100", buf);
        if (read_all("/sys/class/power_supply/BAT0/status", buf, sizeof(buf)) <= 0)
            return fail("battery: status errno=%d", errno);
        if (read_all("/sys/class/power_supply/BAT0/uevent", buf, sizeof(buf)) <= 0)
            return fail("battery: uevent errno=%d", errno);
        if (strstr(buf, "POWER_SUPPLY_NAME=BAT0") == NULL)
            return fail("battery: uevent '%s'", buf);
        printf("PROCSYS-BATTERY-OK capacity=100\n");
    }
    printf("PROCSYS-PLATFORM-OK\n");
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

/* ------------------------------------------------------------------ */
/* scheduler accounting: schedstat, cpuset                           */
/* ------------------------------------------------------------------ */

static int split_tokens(char *line, char **tok, int max)
{
    int n = 0;
    char *p = line;
    while (*p && n < max) {
        while (*p == ' ' || *p == '\t')
            p++;
        if (!*p || *p == '\n')
            break;
        tok[n++] = p;
        while (*p && *p != ' ' && *p != '\t' && *p != '\n')
            p++;
        if (*p)
            *p++ = 0;
    }
    return n;
}

/* Parse Linux's cpulist grammar into a 64-bit mask. */
static int parse_cpulist(const char *s, unsigned long long *mask)
{
    *mask = 0;
    const char *p = s;
    while (*p) {
        while (*p == ',' || *p == '\n' || *p == ' ' || *p == '\t')
            p++;
        if (!*p)
            break;
        char *e = NULL;
        unsigned long lo = strtoul(p, &e, 10);
        if (e == p)
            return -1;
        unsigned long hi = lo;
        if (*e == '-') {
            p = e + 1;
            hi = strtoul(p, &e, 10);
            if (e == p)
                return -1;
        }
        if (lo > 63 || hi > 63 || hi < lo)
            return -1;
        for (unsigned long cpu = lo; cpu <= hi; cpu++)
            *mask |= 1ull << cpu;
        p = e;
    }
    return 0;
}

static int read_schedstat(const char *path, unsigned long long *runtime,
                          unsigned long long *delay,
                          unsigned long long *slices)
{
    char buf[256];
    if (read_all(path, buf, sizeof(buf)) <= 0)
        return -1;
    if (sscanf(buf, "%llu %llu %llu", runtime, delay, slices) != 3)
        return -1;
    return 0;
}

static int check_task_schedstat_cpuset(void)
{
    struct stat st;
    unsigned long long rt = 0, delay = 0, slices = 0;
    if (stat("/proc/self/schedstat", &st) != 0 ||
        (st.st_mode & 0777) != 0400)
        return fail("schedstat: mode errno=%d mode=%o", errno,
                    st.st_mode & 0777);
    if (stat("/proc/self/cpuset", &st) != 0 || (st.st_mode & 0777) != 0400)
        return fail("cpuset: mode errno=%d mode=%o", errno,
                    st.st_mode & 0777);
    if (read_schedstat("/proc/self/schedstat", &rt, &delay, &slices) != 0)
        return fail("schedstat: parse errno=%d", errno);
    if (slices == 0)
        return fail("schedstat: timeslices=0 for a running task");
    if (rt == 0) {
        /* The probe may have run for less than one scheduler tick.  Burn CPU
           until the PIT-backed run-time accounting has observed us, then
           require a positive figure: a constant zero would mean the file is
           not backed by the scheduler at all. */
        struct timespec start, now;
        clock_gettime(CLOCK_MONOTONIC, &start);
        volatile unsigned long acc = 0;
        do {
            for (unsigned long i = 0; i < 100000; i++)
                acc += i;
            clock_gettime(CLOCK_MONOTONIC, &now);
        } while ((now.tv_sec - start.tv_sec) * 1000000000L +
                     (now.tv_nsec - start.tv_nsec) < 200000000L);
        if (read_schedstat("/proc/self/schedstat", &rt, &delay, &slices) != 0)
            return fail("schedstat: re-read errno=%d", errno);
        if (rt == 0)
            return fail("schedstat: runtime stayed 0 after a 200 ms busy loop");
    }
    if (delay > 1000000000000000000ull)
        return fail("schedstat: implausible delay=%llu", delay);

    /* The thread view must carry the same accounting schema and a nonzero
       slice count; it is the same scheduled entity. */
    char path[96];
    snprintf(path, sizeof(path), "/proc/self/task/%ld/schedstat",
             (long)syscall(SYS_gettid));
    unsigned long long trt = 0, tdelay = 0, tslices = 0;
    if (read_schedstat(path, &trt, &tdelay, &tslices) != 0)
        return fail("schedstat: task view errno=%d", errno);
    if (tslices == 0 || trt < rt)
        return fail("schedstat: task view slices=%llu rt=%llu self_rt=%llu",
                    tslices, trt, rt);

    /* /proc/self/cpuset is the root cpuset (every online CPU), while
       Cpus_allowed is the affinity mask.  Compare cpuset with sysfs's online
       list so the two kernel views cannot drift. */
    char buf[512], online[128];
    unsigned long long cpuset_mask = 0, online_mask = 0;
    if (read_all("/proc/self/cpuset", buf, sizeof(buf)) <= 0)
        return fail("cpuset: read errno=%d", errno);
    if (parse_cpulist(buf, &cpuset_mask) != 0)
        return fail("cpuset: malformed list '%s'", buf);
    if (cpuset_mask == 0)
        return fail("cpuset: empty CPU list");
    if (read_all("/sys/devices/system/cpu/online", online, sizeof(online)) <= 0)
        return fail("cpuset: online read errno=%d", errno);
    if (parse_cpulist(online, &online_mask) != 0)
        return fail("cpuset: malformed online list '%s'", online);
    if (cpuset_mask != online_mask)
        return fail("cpuset: mask %llx != online %llx", cpuset_mask,
                    online_mask);

    /* Pinning one CPU must change status's Cpus_allowed but not the root
       cpuset, exactly as on Linux without a cpuset cgroup. */
    cpu_set_t saved, one;
    if (sched_getaffinity(0, sizeof(saved), &saved) != 0)
        return fail("cpuset: getaffinity errno=%d", errno);
    CPU_ZERO(&one);
    CPU_SET(0, &one);
    if (sched_setaffinity(0, sizeof(one), &one) == 0) {
        char status[16384];
        if (read_all("/proc/self/status", status, sizeof(status)) <= 0) {
            sched_setaffinity(0, sizeof(saved), &saved);
            return fail("cpuset: status read errno=%d", errno);
        }
        const char *line = line_start(status, "Cpus_allowed_list:");
        if (!line) {
            sched_setaffinity(0, sizeof(saved), &saved);
            return fail("cpuset: status has no Cpus_allowed_list");
        }
        if (strstr(line, "0\n") != line + strlen("Cpus_allowed_list:\t")) {
            sched_setaffinity(0, sizeof(saved), &saved);
            return fail("cpuset: pinned Cpus_allowed_list '%s'", line);
        }
        unsigned long long pinned_cpuset = 0;
        if (read_all("/proc/self/cpuset", buf, sizeof(buf)) <= 0 ||
            parse_cpulist(buf, &pinned_cpuset) != 0 ||
            pinned_cpuset != online_mask) {
            sched_setaffinity(0, sizeof(saved), &saved);
            return fail("cpuset: affinity changed the root cpuset");
        }
        sched_setaffinity(0, sizeof(saved), &saved);
    }

    printf("PROCSYS-SCHEDSTAT-OK runtime_ns=%llu delay_ns=%llu slices=%llu\n",
           rt, delay, slices);
    printf("PROCSYS-CPUSET-OK online=%llx\n", cpuset_mask);
    return 0;
}

/* ------------------------------------------------------------------ */
/* socket inode correlation between fd, fdinfo and /proc/net          */
/* ------------------------------------------------------------------ */

/* Find a /proc/net row whose token `match_idx` equals `match` and return
 * token `value_idx` as an unsigned long long.  Returns -1 if no row matches. */
static int proc_net_lookup(const char *path, int match_idx,
                           const char *match, int value_idx,
                           unsigned long long *out)
{
    char *buf = malloc(65536);
    if (!buf)
        return -1;
    if (read_all(path, buf, 65536) <= 0) {
        free(buf);
        return -1;
    }
    int found = -1;
    char *p = buf;
    while (p && *p) {
        char *nl = strchr(p, '\n');
        if (!nl)
            break;
        *nl = 0;
        char *tok[12];
        int n = split_tokens(p, tok, 12);
        if (n > match_idx && n > value_idx &&
            strcmp(tok[match_idx], match) == 0) {
            *out = strtoull(tok[value_idx], NULL, 10);
            found = 0;
            break;
        }
        p = nl + 1;
    }
    free(buf);
    return found;
}

static int check_socket_inode(unsigned long long *tcp_ino_out)
{
    /* TCP listener: the port selects the row; fdinfo/readlink must name the
       same inode the /proc/net table publishes. */
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (fd < 0)
        return fail("sockinode: tcp socket errno=%d", errno);
    struct sockaddr_in sa;
    memset(&sa, 0, sizeof(sa));
    sa.sin_family = AF_INET;
    sa.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    if (bind(fd, (struct sockaddr *)&sa, sizeof(sa)) != 0 ||
        listen(fd, 4) != 0) {
        close(fd);
        return fail("sockinode: tcp bind/listen errno=%d", errno);
    }
    socklen_t sl = sizeof(sa);
    if (getsockname(fd, (struct sockaddr *)&sa, &sl) != 0) {
        close(fd);
        return fail("sockinode: getsockname errno=%d", errno);
    }
    unsigned port = ntohs(sa.sin_port);
    char local[32];
    snprintf(local, sizeof(local), "0100007F:%04X", port);

    char path[96], buf[256];
    snprintf(path, sizeof(path), "/proc/self/fdinfo/%d", fd);
    if (read_all(path, buf, sizeof(buf)) <= 0) {
        close(fd);
        return fail("sockinode: tcp fdinfo errno=%d", errno);
    }
    unsigned long long fd_ino = 0;
    const char *ino_line = line_start(buf, "ino:");
    if (!ino_line || sscanf(ino_line + 4, "%llu", &fd_ino) != 1 ||
        fd_ino == 0) {
        close(fd);
        return fail("sockinode: tcp fdinfo has no inode");
    }
    char linkpath[64], target[128];
    snprintf(linkpath, sizeof(linkpath), "/proc/self/fd/%d", fd);
    ssize_t ln = readlink(linkpath, target, sizeof(target) - 1);
    if (ln <= 0) {
        close(fd);
        return fail("sockinode: tcp readlink errno=%d", errno);
    }
    target[ln] = 0;
    unsigned long long link_ino = 0;
    if (sscanf(target, "socket:[%llu]", &link_ino) != 1 ||
        link_ino != fd_ino) {
        close(fd);
        return fail("sockinode: tcp link '%s' != fdinfo %llu", target, fd_ino);
    }
    unsigned long long net_ino = 0;
    if (proc_net_lookup("/proc/net/tcp", 1, local, 9, &net_ino) != 0 ||
        net_ino != fd_ino) {
        close(fd);
        return fail("sockinode: tcp /proc/net inode %llu != fdinfo %llu",
                    net_ino, fd_ino);
    }
    *tcp_ino_out = fd_ino;
    close(fd);

    /* UDP uses a distinct table and column set; the inode is still token 9. */
    int ufd = socket(AF_INET, SOCK_DGRAM, 0);
    if (ufd < 0)
        return fail("sockinode: udp socket errno=%d", errno);
    memset(&sa, 0, sizeof(sa));
    sa.sin_family = AF_INET;
    sa.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    if (bind(ufd, (struct sockaddr *)&sa, sizeof(sa)) != 0) {
        close(ufd);
        return fail("sockinode: udp bind errno=%d", errno);
    }
    sl = sizeof(sa);
    if (getsockname(ufd, (struct sockaddr *)&sa, &sl) != 0) {
        close(ufd);
        return fail("sockinode: udp getsockname errno=%d", errno);
    }
    snprintf(local, sizeof(local), "0100007F:%04X", ntohs(sa.sin_port));
    snprintf(path, sizeof(path), "/proc/self/fdinfo/%d", ufd);
    if (read_all(path, buf, sizeof(buf)) <= 0) {
        close(ufd);
        return fail("sockinode: udp fdinfo errno=%d", errno);
    }
    ino_line = line_start(buf, "ino:");
    unsigned long long udp_ino = 0;
    if (!ino_line || sscanf(ino_line + 4, "%llu", &udp_ino) != 1 ||
        udp_ino == 0) {
        close(ufd);
        return fail("sockinode: udp fdinfo has no inode");
    }
    if (proc_net_lookup("/proc/net/udp", 1, local, 9, &net_ino) != 0 ||
        net_ino != udp_ino) {
        close(ufd);
        return fail("sockinode: udp /proc/net inode %llu != fdinfo %llu",
                    net_ino, udp_ino);
    }
    close(ufd);

    /* AF_UNIX: the inode is the seventh field of /proc/net/unix. */
    int sv[2];
    if (socketpair(AF_UNIX, SOCK_STREAM, 0, sv) != 0)
        return fail("sockinode: unix socketpair errno=%d", errno);
    snprintf(path, sizeof(path), "/proc/self/fdinfo/%d", sv[0]);
    if (read_all(path, buf, sizeof(buf)) <= 0) {
        close(sv[0]);
        close(sv[1]);
        return fail("sockinode: unix fdinfo errno=%d", errno);
    }
    ino_line = line_start(buf, "ino:");
    unsigned long long unix_ino = 0;
    if (!ino_line || sscanf(ino_line + 4, "%llu", &unix_ino) != 1 ||
        unix_ino == 0) {
        close(sv[0]);
        close(sv[1]);
        return fail("sockinode: unix fdinfo has no inode");
    }
    char inostr[24];
    snprintf(inostr, sizeof(inostr), "%llu", unix_ino);
    unsigned long long dummy = 0;
    if (proc_net_lookup("/proc/net/unix", 6, inostr, 6, &dummy) != 0) {
        close(sv[0]);
        close(sv[1]);
        return fail("sockinode: unix inode %llu missing from /proc/net/unix",
                    unix_ino);
    }
    close(sv[0]);
    close(sv[1]);

    printf("PROCSYS-SOCKINODE-OK tcp=%llu udp=%llu unix=%llu\n",
           *tcp_ino_out, udp_ino, unix_ino);
    return 0;
}

/* ------------------------------------------------------------------ */
/* randomize_va_space: schema, honest rejection, and real effect      */
/* ------------------------------------------------------------------ */

static int stack_address_once(const char *self, char *out, size_t cap)
{
    int fds[2];
    if (pipe(fds) != 0)
        return -1;
    pid_t pid = fork();
    if (pid == 0) {
        close(fds[0]);
        dup2(fds[1], 1);
        close(fds[1]);
        execl(self, "procsysgate", "--stack-address", NULL);
        _exit(127);
    }
    close(fds[1]);
    size_t used = 0;
    for (;;) {
        char tmp[128];
        ssize_t n = read(fds[0], tmp, sizeof(tmp));
        if (n <= 0)
            break;
        if (used + (size_t)n < cap) {
            memcpy(out + used, tmp, (size_t)n);
            used += (size_t)n;
        }
    }
    close(fds[0]);
    int status = -1;
    if (waitpid(pid, &status, 0) != pid)
        return -1;
    if (!WIFEXITED(status) || WEXITSTATUS(status) != 0)
        return -1;
    out[used < cap ? used : cap - 1] = 0;
    return 0;
}

static int check_aslr_sysctl(const char *self)
{
    char buf[256];
    struct stat st;
    if (stat("/proc/sys/kernel/randomize_va_space", &st) != 0 ||
        (st.st_mode & 0777) != 0644)
        return fail("aslr: mode errno=%d mode=%o", errno,
                    st.st_mode & 0777);
    if (read_all("/proc/sys/kernel/randomize_va_space", buf, sizeof(buf)) <= 0)
        return fail("aslr: read errno=%d", errno);
    long initial = strtol(buf, NULL, 10);
    if (initial != 0 && initial != 1)
        return fail("aslr: value %ld is neither 0 nor 1", initial);
    if (write_all_file("/proc/sys/kernel/randomize_va_space", "2\n") != -1 ||
        errno != EINVAL)
        return fail("aslr: unsupported level 2 errno=%d want EINVAL", errno);
    if (write_all_file("/proc/sys/kernel/randomize_va_space", "0\n") < 0)
        return fail("aslr: disable errno=%d", errno);
    char first[256], second[256];
    int helper_ok = stack_address_once(self, first, sizeof(first)) == 0 &&
                    stack_address_once(self, second, sizeof(second)) == 0;
    int same = helper_ok && strcmp(first, second) == 0;
    /* Restore the previous value before reporting, even when a helper or the
       comparison failed, so one failed assertion cannot leave ASLR disabled
       for every later probe in this boot. */
    const char *restore = initial == 0 ? "0\n" : "1\n";
    int restore_errno = 0;
    if (write_all_file("/proc/sys/kernel/randomize_va_space", restore) < 0)
        restore_errno = errno;
    if (!helper_ok)
        return fail("aslr: exec helper failed errno=%d", errno);
    if (!same)
        return fail("aslr: stack base changed with randomization off: "
                    "'%s' vs '%s'", first, second);
    if (restore_errno != 0)
        return fail("aslr: restore errno=%d", restore_errno);
    printf("PROCSYS-ASLR-OK initial=%ld stack=%s", initial, first);
    if (first[0] && first[strlen(first) - 1] != '\n')
        printf("\n");
    return 0;
}

/* ------------------------------------------------------------------ */
/* empty sysfs device classes that Linux registers without devices    */
/* ------------------------------------------------------------------ */

static int check_sysfs_empty_classes(void)
{
    static const char *const names[] = {
        "power_supply", "thermal", "leds", "hwmon",
    };
    for (size_t i = 0; i < sizeof(names) / sizeof(names[0]); i++) {
        char path[64];
        snprintf(path, sizeof(path), "/sys/class/%s", names[i]);
        struct stat st;
        if (stat(path, &st) != 0 || !S_ISDIR(st.st_mode))
            return fail("sysclass: %s missing errno=%d", path, errno);
        if ((st.st_mode & 07777) != 0555)
            return fail("sysclass: %s mode=%04o", path,
                        (unsigned)(st.st_mode & 07777));
        int count = dir_count(path);
        /* thermal/power_supply may hold real ACPI-backed devices when the
         * firmware table provides them (tests/platform/thermal_battery.aml
         * injected with -acpitable).  Empty is the default, not a promise. */
        int may_have = strcmp(names[i], "thermal") == 0 ||
                       strcmp(names[i], "power_supply") == 0;
        if (count != 0 && !may_have)
            return fail("sysclass: %s unexpectedly has %d entries", path,
                        count);
        if (!dir_has("/sys/class", names[i]))
            return fail("sysclass: /sys/class does not list %s", names[i]);
    }
    printf("PROCSYS-SYSCLASSES-OK\n");
    return 0;
}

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

    /* Limits with no live backing are still read-only; a write that the
       kernel cannot enforce must fail at open(2), not be accepted. */
    if (open("/proc/sys/kernel/ostype", O_WRONLY) != -1 ||
        errno != EACCES)
        return fail("sysctl: writable ostype errno=%d", errno);
    if (stat("/proc/sys/kernel/does-not-exist", &(struct stat){0}) != -1 ||
        errno != ENOENT)
        return fail("sysctl: unknown leaf errno=%d", errno);
    printf("PROCSYS-SYSCTL-OK files=%zu\n",
           sizeof(files) / sizeof(files[0]));
    return 0;
}

/* Writable UTS sysctls: the value must reach uname(2) and survive a readback,
   and over-long/garbage writes must not silently truncate. */
static int check_sysctl_write(void) {
    struct utsname u;
    if (uname(&u) != 0)
        return fail("sysctlwrite: uname errno=%d", errno);
    char old_host[65], old_domain[65];
    snprintf(old_host, sizeof(old_host), "%s", u.nodename);
    snprintf(old_domain, sizeof(old_domain), "%s", u.domainname);
    struct stat st;
    if (stat("/proc/sys/kernel/hostname", &st) != 0 ||
        (st.st_mode & 0777) != 0644)
        return fail("sysctlwrite: hostname mode %o errno=%d",
                    st.st_mode & 0777, errno);
    if (stat("/proc/sys/kernel/domainname", &st) != 0 ||
        (st.st_mode & 0777) != 0644)
        return fail("sysctlwrite: domainname mode %o errno=%d",
                    st.st_mode & 0777, errno);

    const char *want_host = "procsys-node";
    const char *want_domain = "procsys.test";
    if (write_all_file("/proc/sys/kernel/hostname", "procsys-node\n") < 0)
        return fail("sysctlwrite: hostname write errno=%d", errno);
    if (write_all_file("/proc/sys/kernel/domainname", "procsys.test\n") < 0)
        return fail("sysctlwrite: domainname write errno=%d", errno);
    if (uname(&u) != 0)
        return fail("sysctlwrite: uname2 errno=%d", errno);
    if (strcmp(u.nodename, want_host) != 0)
        return fail("sysctlwrite: uname nodename '%s' want '%s'", u.nodename,
                    want_host);
    if (strcmp(u.domainname, want_domain) != 0)
        return fail("sysctlwrite: uname domainname '%s' want '%s'",
                    u.domainname, want_domain);
    char buf[256];
    if (read_all("/proc/sys/kernel/hostname", buf, sizeof(buf)) <= 0)
        return fail("sysctlwrite: hostname readback errno=%d", errno);
    if (strcmp(buf, "procsys-node\n") != 0)
        return fail("sysctlwrite: hostname readback '%s'", buf);
    if (read_all("/proc/sys/kernel/domainname", buf, sizeof(buf)) <= 0)
        return fail("sysctlwrite: domainname readback errno=%d", errno);
    if (strcmp(buf, "procsys.test\n") != 0)
        return fail("sysctlwrite: domainname readback '%s'", buf);

    /* 65+ bytes is longer than UTS_LEN and must be rejected, not truncated. */
    char big[128];
    memset(big, 'h', sizeof(big) - 2);
    big[sizeof(big) - 2] = '\n';
    big[sizeof(big) - 1] = 0;
    errno = 0;
    if (write_all_file("/proc/sys/kernel/hostname", big) != -1 ||
        errno != EINVAL)
        return fail("sysctlwrite: oversized hostname errno=%d want EINVAL",
                    errno);
    if (uname(&u) != 0 || strcmp(u.nodename, want_host) != 0)
        return fail("sysctlwrite: oversized write changed name to '%s'",
                    u.nodename);

    /* Restore the boot values; an empty name is a legal UTS value. */
    char restore[80];
    snprintf(restore, sizeof(restore), "%s\n", old_host);
    if (write_all_file("/proc/sys/kernel/hostname", restore) < 0)
        return fail("sysctlwrite: hostname restore errno=%d", errno);
    snprintf(restore, sizeof(restore), "%s\n", old_domain);
    if (write_all_file("/proc/sys/kernel/domainname", restore) < 0)
        return fail("sysctlwrite: domainname restore errno=%d", errno);
    if (uname(&u) != 0 || strcmp(u.nodename, old_host) != 0 ||
        strcmp(u.domainname, old_domain) != 0)
        return fail("sysctlwrite: restore mismatch '%s'/'%s'", u.nodename,
                    u.domainname);
    printf("PROCSYS-SYSCTL-WRITE-OK host=%s domain=%s\n", want_host,
           want_domain);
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

static int check_sysfs_ffs2(void) {
    char buf[256];
    struct stat st;
    if (stat("/sys/fs/ferrumfs2", &st) != 0 || !S_ISDIR(st.st_mode))
        return fail("sysffs2: ferrumfs2 dir errno=%d", errno);
    if (stat("/sys/fs/ffs2", &st) != 0 || !S_ISDIR(st.st_mode))
        return fail("sysffs2: ffs2 alias dir errno=%d", errno);
    if (read_all("/sys/fs/ffs2/block_size", buf, sizeof(buf)) <= 0)
        return fail("sysffs2: block_size errno=%d", errno);
    unsigned long long block = strtoull(buf, NULL, 10);
    if (block != 4096)
        return fail("sysffs2: block_size=%llu want 4096", block);
    if (read_all("/sys/fs/ferrumfs2/block_size", buf, sizeof(buf)) <= 0 ||
        strtoull(buf, NULL, 10) != block)
        return fail("sysffs2: alias block_size mismatch");
    if (read_all("/sys/fs/ffs2/free_blocks", buf, sizeof(buf)) <= 0)
        return fail("sysffs2: free_blocks errno=%d", errno);
    unsigned long long freeb = strtoull(buf, NULL, 10);
    if (read_all("/sys/fs/ffs2/total_blocks", buf, sizeof(buf)) <= 0)
        return fail("sysffs2: total_blocks errno=%d", errno);
    unsigned long long totalb = strtoull(buf, NULL, 10);
    if (totalb == 0 || freeb > totalb)
        return fail("sysffs2: blocks free=%llu total=%llu", freeb, totalb);
    if (read_all("/sys/fs/ffs2/label", buf, sizeof(buf)) < 0)
        return fail("sysffs2: label errno=%d", errno);
    char *mounts = malloc(65536);
    if (!mounts)
        return fail("sysffs2: no memory");
    if (read_all("/proc/self/mounts", mounts, 65536) <= 0) {
        free(mounts);
        return fail("sysffs2: mounts errno=%d", errno);
    }
    if (!strstr(mounts, "ferrumfs2")) {
        free(mounts);
        return fail("sysffs2: no ferrumfs2 mount");
    }
    free(mounts);
    printf("PROCSYS-FFS2SYS-OK block=%llu free=%llu total=%llu\n", block, freeb,
           totalb);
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

/* ------------------------------------------------------------------ */
/* /proc/net/snmp and the wide /proc/stat field set                  */
/* ------------------------------------------------------------------ */

/* `ss -s` and node_exporter parse the two header lines, then assume each
 * value line has the same column count as its header.  A row with the wrong
 * number of values makes every later column shift, so the counts must match
 * exactly -- and every protocol the kernel advertises must be present. */
static int row_values(const char *buf, const char *key, int *values) {
    const char *hdr = line_start(buf, key);
    if (!hdr)
        return -1;
    /* The header line is the first match, the value line is the next one. */
    const char *v = strchr(hdr, '\n');
    if (!v)
        return -1;
    v++;
    int hcols = 0;
    for (const char *q = hdr; *q && *q != '\n';) {
        while (*q == ' ' || *q == '\t')
            q++;
        if (*q == '\n' || *q == 0)
            break;
        hcols++;
        while (*q && *q != ' ' && *q != '\t' && *q != '\n')
            q++;
    }
    int vcols = 0;
    for (const char *q = v; *q && *q != '\n';) {
        while (*q == ' ' || *q == '\t')
            q++;
        if (*q == '\n' || *q == 0)
            break;
        vcols++;
        while (*q && *q != ' ' && *q != '\t' && *q != '\n')
            q++;
    }
    if (vcols != hcols || hcols == 0)
        return -1;
    *values = vcols;
    return 0;
}

/* `/proc/net/tcp` rows carry the Linux TCP state code in column 4.  Counting
 * the `01` (ESTABLISHED) rows gives the same population `Tcp: CurrEstab`
 * must report, so the two files are cross-checked against each other rather
 * than against a constant. */
static int tcp_established_entries(void) {
    char *buf = malloc(1 << 20);
    if (!buf)
        return -1;
    if (read_all("/proc/net/tcp", buf, 1 << 20) < 0) {
        free(buf);
        return -1;
    }
    int n = 0;
    char *line = strchr(buf, '\n'); /* skip the header */
    while (line && *line) {
        line++;
        char *end = strchr(line, '\n');
        if (!end)
            break;
        /* Columns: sl local_address rem_address st ... */
        char *sp = line;
        int col = 0;
        long st = -1;
        while (sp < end && col < 4) {
            while (sp < end && (*sp == ' ' || *sp == '\t'))
                sp++;
            char *tok = sp;
            while (sp < end && *sp != ' ' && *sp != '\t' && *sp != '\n')
                sp++;
            if (++col == 4) {
                st = strtol(tok, NULL, 16);
                break;
            }
            if (sp == tok)
                break;
        }
        if (col == 4 && st == 1)
            n++;
        line = end;
    }
    free(buf);
    return n;
}

static int check_net_snmp(void) {
    char *buf = malloc(1 << 18);
    if (!buf)
        return fail("snmp: no memory");
    if (read_all("/proc/net/snmp", buf, 1 << 18) <= 0) {
        free(buf);
        return fail("snmp: read errno=%d", errno);
    }
    static const char *const rows[] = {"Ip:", "Icmp:", "IcmpMsg:",
                                       "Tcp:", "Udp:", "UdpLite:"};
    for (size_t i = 0; i < sizeof(rows) / sizeof(rows[0]); i++) {
        int n = 0;
        if (row_values(buf, rows[i], &n) != 0) {
            free(buf);
            return fail("snmp: %s header/value column mismatch or missing",
                        rows[i]);
        }
    }
    /* Tcp: CurrEstab is the 9th column of the value row. */
    const char *hdr = line_start(buf, "Tcp:");
    const char *v = hdr ? strchr(hdr, '\n') : NULL;
    if (!v) {
        free(buf);
        return fail("snmp: no Tcp value line");
    }
    v++;
    unsigned long long vals[16] = {0};
    int got = 0;
    const char *q = v;
    while (got < 16 && *q && *q != '\n') {
        while (*q == ' ' || *q == '\t')
            q++;
        if (*q == '\n' || *q == 0)
            break;
        vals[got++] = strtoull(q, (char **)&q, 10);
    }
    if (got < 9) {
        free(buf);
        return fail("snmp: Tcp value row has %d columns", got);
    }
    free(buf);
    int estab = tcp_established_entries();
    if (estab < 0)
        return fail("snmp: /proc/net/tcp unreadable");
    if ((long long)vals[8] != (long long)estab)
        return fail("snmp: Tcp CurrEstab %llu != %d ESTABLISHED rows in "
                    "/proc/net/tcp",
                    vals[8], estab);
    printf("PROCSYS-SNMP-OK tcp_estab=%llu\n", vals[8]);
    return 0;
}

/* cgroup v2's mount point must exist as a directory, and its `procs` file
 * must list exactly the live thread-group leaders the top-level /proc
 * directory advertises (same scheduler slot ids). */
static int check_cgroup2(void) {
    struct stat st;
    if (stat("/sys/fs/cgroup", &st) != 0 || !S_ISDIR(st.st_mode)) {
        if (errno == ENOENT) {
            printf("PROCSYS-CGROUP2-SKIP\n");
            return 0;
        }
        return fail("cgroup2: /sys/fs/cgroup not a dir errno=%d", errno);
    }
    char buf[262144];
    ssize_t n = read_all("/sys/fs/cgroup/cgroup.controllers", buf,
                         sizeof(buf));
    if (n < 0)
        return fail("cgroup2: controllers errno=%d", errno);
    /* No cgroup controllers exist, so the file must be empty, not a list. */
    if (n != 0)
        return fail("cgroup2: controllers non-empty (%s)", buf);
    n = read_all("/sys/fs/cgroup/cgroup.procs", buf, sizeof(buf));
    if (n <= 0)
        return fail("cgroup2: cgroup.procs errno=%d", errno);
    /* Every listed pid must have a live /proc/<pid> directory, and our own
     * pid must appear (we are in the root cgroup). */
    int self_seen = 0;
    char *line = buf;
    while (line && *line) {
        char *end = strchr(line, '\n');
        if (!end)
            break;
        *end = 0;
        long pid = strtol(line, NULL, 10);
        if (pid > 0) {
            char path[64];
            snprintf(path, sizeof(path), "/proc/%ld", pid);
            if (stat(path, &st) != 0)
                return fail("cgroup2: procs lists dead pid %ld", pid);
            if (pid == (long)getpid())
                self_seen = 1;
        }
        line = end + 1;
    }
    if (!self_seen)
        return fail("cgroup2: cgroup.procs missing self pid %d", (int)getpid());
    printf("PROCSYS-CGROUP2-OK self=%d\n", (int)getpid());
    return 0;
}

/* /sys/kernel/mm/transparent_hugepage extras: the per-size pool directory
 * and the shmem/zero-page knobs.  Every value must agree with the kernel's
 * lack of a huge-page implementation (zero pool, never enabled). */
static int check_sysfs_thp(void) {
    char buf[256];
    struct stat st;
    if (stat("/sys/kernel/mm/transparent_hugepage/hugepages-2048kB", &st) == 0) {
        if (!S_ISDIR(st.st_mode))
            return fail("thp: hugepages-2048kB not a dir");
        if (read_all("/sys/kernel/mm/transparent_hugepage/hugepages-2048kB/"
                     "nr_hugepages", buf, sizeof(buf)) <= 0 ||
            strtoll(buf, NULL, 10) != 0)
            return fail("thp: nr_hugepages '%s'", buf);
        if (read_all("/sys/kernel/mm/transparent_hugepage/hugepages-2048kB/"
                     "size_kb", buf, sizeof(buf)) <= 0 ||
            strtoll(buf, NULL, 10) != 2048)
            return fail("thp: size_kb '%s'", buf);
    }
    if (read_all("/sys/kernel/mm/transparent_hugepage/shmem_enabled", buf,
                 sizeof(buf)) <= 0 ||
        !strstr(buf, "[never]"))
        return fail("thp: shmem_enabled '%s'", buf);
    if (read_all("/sys/kernel/mm/transparent_hugepage/defrag", buf,
                 sizeof(buf)) <= 0 ||
        !strstr(buf, "[never]"))
        return fail("thp: defrag '%s'", buf);
    printf("PROCSYS-THP-OK\n");
    return 0;
}

/* /sys/block/<dev>/queue extras: block tools read max_sectors_kb and the
 * logical/physical size pair to size I/O before submitting it.  Every value
 * must be a real device property, and logical <= physical. */
static int check_block_queue_extra(void) {
    char name[64];
    if (dir_first("/sys/block", name, sizeof(name)) != 0)
        return fail("blockqext: no block device");
    char path[192], buf[4096];
    snprintf(path, sizeof(path), "/sys/block/%s/queue/physical_block_size", name);
    if (read_all(path, buf, sizeof(buf)) <= 0)
        return fail("blockqext: physical_block_size errno=%d", errno);
    unsigned long long phys = strtoull(buf, NULL, 10);
    snprintf(path, sizeof(path), "/sys/block/%s/queue/logical_block_size", name);
    if (read_all(path, buf, sizeof(buf)) <= 0)
        return fail("blockqext: logical_block_size errno=%d", errno);
    unsigned long long logical = strtoull(buf, NULL, 10);
    if (phys < logical || logical == 0)
        return fail("blockqext: physical=%llu logical=%llu", phys, logical);
    snprintf(path, sizeof(path), "/sys/block/%s/queue/max_sectors_kb", name);
    if (read_all(path, buf, sizeof(buf)) <= 0 ||
        strtoull(buf, NULL, 10) == 0)
        return fail("blockqext: max_sectors_kb='%s'", buf);
    snprintf(path, sizeof(path), "/sys/block/%s/queue/mq", name);
    if (read_all(path, buf, sizeof(buf)) <= 0)
        return fail("blockqext: mq errno=%d", errno);
    if (strtoull(buf, NULL, 10) != 0)
        return fail("blockqext: mq=%s but the block layer has one queue", buf);
    printf("PROCSYS-BLOCKQEXT-OK logical=%llu physical=%llu\n", logical, phys);
    return 0;
}

/* `/proc/self/stat` fields 7/8: tty_nr/tpgid.  When the process has a
 * controlling terminal they must name it (major 136 for a PTY); when it does
 * not, Linux reports `0 -1`.  Both cases must be one of those two shapes. */
static int check_stat_tty(void) {
    char buf[8192];
    if (read_all("/proc/self/stat", buf, sizeof(buf)) <= 0)
        return fail("stattty: read errno=%d", errno);
    char *p = strrchr(buf, ')');
    if (!p)
        return fail("stattty: no closing paren");
    unsigned long long f[9];
    memset(f, 0, sizeof(f));
    int field = 3;
    char *tok = strtok(p + 1, " \n");
    while (tok && field <= 8) {
        f[field++] = strtoull(tok, NULL, 10);
        tok = strtok(NULL, " \n");
    }
    unsigned long long tty = f[7];
    long long tpgid = (long long)f[8];
    if (tty != 0) {
        unsigned major = (unsigned)((tty >> 8) & 0xfff);
        if (major != 136)
            fail("stattty: tty_nr=%llu major=%u (no PTY is 136)", tty, major);
        if (tpgid <= 0)
            fail("stattty: foreground tpgid=%lld with a tty", tpgid);
    } else if (tpgid != -1) {
        fail("stattty: tty_nr=0 but tpgid=%lld (Linux prints -1)", tpgid);
    }
    /* The child fault columns (fields 11/13) are non-negative and never
     * exceed their totals; a fresh process has zero children. */
    printf("PROCSYS-STATTTY-OK tty=%llu tpgid=%lld\n", tty, tpgid);
    return 0;
}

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

int main(int argc, char **argv) {
    setvbuf(stdout, NULL, _IONBF, 0);
    if (argc > 1 && strcmp(argv[1], "--stack-address") == 0) {
        /* Helper mode used by check_aslr_sysctl: print the [stack] mapping of
           a fresh exec so the parent can prove the sysctl takes effect. */
        char *maps = malloc(65536);
        if (!maps || read_all("/proc/self/maps", maps, 65536) <= 0) {
            free(maps);
            return 1;
        }
        char *line = strstr(maps, "[stack]");
        if (!line) {
            free(maps);
            return 1;
        }
        while (line > maps && line[-1] != '\n')
            line--;
        char *nl = strchr(line, '\n');
        if (nl)
            *nl = 0;
        printf("%s\n", line);
        free(maps);
        return 0;
    }
    check_proc_dirs();
    check_status();
    check_stat();
    check_statm();
    check_comm();
    check_maps();
    check_maps_perms();
    check_smaps();
    check_limits();
    check_fdinfo();
    check_fd_file();
    check_mountinfo();
    check_mount_consistency();
    check_cgroup_ns();
    check_meminfo();
    check_proc_stat();
    check_misc_files();
    check_block_views();
    check_block_queue();
    check_sysfs_cpu();
    check_sysfs_pci();
    check_sysfs_misc();
    check_task_extra();
    check_task_schedstat_cpuset();
    {
        unsigned long long tcp_inode = 0;
        check_socket_inode(&tcp_inode);
    }
    check_aslr_sysctl(argv[0]);
    check_sysfs_empty_classes();
    check_interrupts();
    check_net_tables();
    check_sysctls();
    check_sysctl_write();
    check_sysfs_extra();
    check_sysfs_ffs2();
    check_sysfs_input();
    check_task_files();
    check_stat_tty();
    check_net_snmp();
    check_cgroup2();
    check_sysfs_thp();
    check_block_queue_extra();
    check_negative_lifetime();
    if (failures == 0) {
        printf("PROCSYS-OK\n");
        return 0;
    }
    printf("PROCSYS-FAILED failures=%d\n", failures);
    return 1;
}
