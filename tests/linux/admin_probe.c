/*
 * FerrumOS administrative Linux-ABI probe.
 *
 * Exercises the syscalls that configure process-wide state rather than files:
 * interval timers, times(2), the wall-clock discipline, scheduling queries,
 * syslog reads, quotactl ABI errors, reboot argument/permission checks, chroot
 * and mount-information calls.  It also asserts the Linux errno for facilities
 * this kernel deliberately does not have (module loader, swap, kexec, NUMA,
 * SysV sysfs/_sysctl, the mount-configuration fd API) and the live semantics
 * of ustat, acct, iopl/ioperm and pivot_root's argument checks.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/resource.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <sys/times.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <sys/timex.h>
#include <time.h>
#include <unistd.h>

#ifndef SYS_getitimer
#define SYS_getitimer 36
#endif
#ifndef SYS_alarm
#define SYS_alarm 37
#endif
#ifndef SYS_setitimer
#define SYS_setitimer 38
#endif
#ifndef SYS_times
#define SYS_times 100
#endif
#ifndef SYS_syslog
#define SYS_syslog 103
#endif
#ifndef SYS_uselib
#define SYS_uselib 134
#endif
#ifndef SYS_ustat
#define SYS_ustat 136
#endif
#ifndef SYS_sysfs
#define SYS_sysfs 139
#endif
#ifndef SYS_sched_get_priority_max
#define SYS_sched_get_priority_max 146
#endif
#ifndef SYS_sched_get_priority_min
#define SYS_sched_get_priority_min 147
#endif
#ifndef SYS_sched_rr_get_interval
#define SYS_sched_rr_get_interval 148
#endif
#ifndef SYS_vhangup
#define SYS_vhangup 153
#endif
#ifndef SYS_pivot_root
#define SYS_pivot_root 155
#endif
#ifndef SYS__sysctl
#define SYS__sysctl 156
#endif
#ifndef SYS_adjtimex
#define SYS_adjtimex 159
#endif
#ifndef SYS_chroot
#define SYS_chroot 161
#endif
#ifndef SYS_acct
#define SYS_acct 163
#endif
#ifndef SYS_settimeofday
#define SYS_settimeofday 164
#endif
#ifndef SYS_swapon
#define SYS_swapon 167
#endif
#ifndef SYS_swapoff
#define SYS_swapoff 168
#endif
#ifndef SYS_reboot
#define SYS_reboot 169
#endif
#ifndef SYS_iopl
#define SYS_iopl 172
#endif
#ifndef SYS_ioperm
#define SYS_ioperm 173
#endif
#ifndef SYS_init_module
#define SYS_init_module 175
#endif
#ifndef SYS_create_module
#define SYS_create_module 174
#endif
#ifndef SYS_get_kernel_syms
#define SYS_get_kernel_syms 177
#endif
#ifndef SYS_query_module
#define SYS_query_module 178
#endif
#ifndef SYS_getpmsg
#define SYS_getpmsg 181
#endif
#ifndef SYS_putpmsg
#define SYS_putpmsg 182
#endif
#ifndef SYS_afs_syscall
#define SYS_afs_syscall 183
#endif
#ifndef SYS_tuxcall
#define SYS_tuxcall 184
#endif
#ifndef SYS_security
#define SYS_security 185
#endif
#ifndef SYS_delete_module
#define SYS_delete_module 176
#endif
#ifndef SYS_quotactl
#define SYS_quotactl 179
#endif
#ifndef SYS_nfsservctl
#define SYS_nfsservctl 180
#endif
#ifndef SYS_vserver
#define SYS_vserver 236
#endif
#ifndef SYS_mbind
#define SYS_mbind 237
#endif
#ifndef SYS_set_mempolicy
#define SYS_set_mempolicy 238
#endif
#ifndef SYS_get_mempolicy
#define SYS_get_mempolicy 239
#endif
#ifndef SYS_kexec_load
#define SYS_kexec_load 246
#endif
#ifndef SYS_ioprio_set
#define SYS_ioprio_set 251
#endif
#ifndef SYS_ioprio_get
#define SYS_ioprio_get 252
#endif
#ifndef SYS_migrate_pages
#define SYS_migrate_pages 256
#endif
#ifndef SYS_move_pages
#define SYS_move_pages 279
#endif
#ifndef SYS_clock_adjtime
#define SYS_clock_adjtime 305
#endif
#ifndef SYS_finit_module
#define SYS_finit_module 313
#endif
#ifndef SYS_kexec_file_load
#define SYS_kexec_file_load 320
#endif
#ifndef SYS_open_tree
#define SYS_open_tree 428
#endif
#ifndef SYS_move_mount
#define SYS_move_mount 429
#endif
#ifndef SYS_fsopen
#define SYS_fsopen 430
#endif
#ifndef SYS_fsconfig
#define SYS_fsconfig 431
#endif
#ifndef SYS_fsmount
#define SYS_fsmount 432
#endif
#ifndef SYS_fspick
#define SYS_fspick 433
#endif
#ifndef SYS_mount_setattr
#define SYS_mount_setattr 442
#endif
#ifndef SYS_quotactl_fd
#define SYS_quotactl_fd 443
#endif
#ifndef SYS_set_mempolicy_home_node
#define SYS_set_mempolicy_home_node 450
#endif
#ifndef SYS_statmount
#define SYS_statmount 457
#endif
#ifndef SYS_listmount
#define SYS_listmount 458
#endif

#ifndef CLOCK_REALTIME
#define CLOCK_REALTIME 0
#endif
#ifndef CLOCK_MONOTONIC
#define CLOCK_MONOTONIC 1
#endif
#ifndef TIMER_ABSTIME
#define TIMER_ABSTIME 1
#endif

#define LINUX_REBOOT_MAGIC1 0xfee1deadU
#define LINUX_REBOOT_MAGIC2 672274793U
#define LINUX_REBOOT_CMD_RESTART 0x01234567U
#define LINUX_REBOOT_CMD_CAD_OFF 0U
#define LINUX_REBOOT_CMD_CAD_ON 0x89abcdefU
#define LINUX_REBOOT_CMD_POWER_OFF 0x4321fedcU
#define LINUX_REBOOT_CMD_RESTART2 0xa1b2c3d4U
#define LINUX_REBOOT_CMD_SW_SUSPEND 0xd000fce2U
#define LINUX_REBOOT_CMD_KEXEC 0x45584543U

#define SUBCMDSHIFT 8
#define SUBCMDMASK 0x00ff
#define QCMD(cmd, type) (((cmd) << SUBCMDSHIFT) | ((type) & SUBCMDMASK))
#define Q_SYNC 0x800001
#define Q_GETQUOTA 0x800007

#define IOPRIO_CLASS_SHIFT 13
#define IOPRIO_PRIO_VALUE(class, data) (((class) << IOPRIO_CLASS_SHIFT) | (data))

#define SYSLOG_ACTION_READ_ALL 3
#define SYSLOG_ACTION_CLEAR 5
#define SYSLOG_ACTION_SIZE_UNREAD 9
#define SYSLOG_ACTION_SIZE_BUFFER 10

#define STATMOUNT_SB_BASIC 0x00000001ULL
#define STATMOUNT_MNT_BASIC 0x00000002ULL
#define STATMOUNT_MNT_ROOT 0x00000008ULL
#define STATMOUNT_MNT_POINT 0x00000010ULL
#define STATMOUNT_FS_TYPE 0x00000020ULL
#define LSMT_ROOT 0xffffffffffffffffULL

struct mnt_id_req_local {
    uint32_t size;
    uint32_t spare;
    uint64_t mnt_id;
    uint64_t param;
};

struct statmount_local {
    uint32_t size;
    uint32_t spare1;
    uint64_t mask;
    uint32_t sb_dev_major;
    uint32_t sb_dev_minor;
    uint64_t sb_magic;
    uint32_t sb_flags;
    uint32_t fs_type;
    uint64_t mnt_id;
    uint64_t mnt_parent_id;
    uint32_t mnt_id_old;
    uint32_t mnt_parent_id_old;
    uint64_t mnt_attr;
    uint64_t mnt_propagation;
    uint64_t mnt_peer_group;
    uint64_t mnt_master;
    uint64_t propagate_from;
    uint32_t mnt_root;
    uint32_t mnt_point;
    uint64_t spare2[50];
    char str[];
};

static int failures;

static void fail(const char *what, long got) {
    int e = errno;
    printf("ADMIN-FAIL %s got=%ld errno=%d (%s)\n", what, got, e,
           strerror(e));
    failures++;
}

#define CHECK(cond, what)                                                      \
    do {                                                                       \
        if (!(cond)) {                                                         \
            fail(what, (long)(cond));                                          \
        }                                                                      \
    } while (0)

static void sleep_ms(long ms) {
    struct timespec ts;
    ts.tv_sec = ms / 1000;
    ts.tv_nsec = (ms % 1000) * 1000000L;
    nanosleep(&ts, NULL);
}

static long long mono_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (long long)ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
}

static volatile sig_atomic_t alrm_got, vt_got, prof_got;

static void on_alrm(int sig) { (void)sig; alrm_got++; }
static void on_vt(int sig) { (void)sig; vt_got++; }
static void on_prof(int sig) { (void)sig; prof_got++; }

static void install(int sig, void (*fn)(int)) {
    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = fn;
    sigemptyset(&sa.sa_mask);
    if (sigaction(sig, &sa, NULL) != 0) fail("sigaction", -1);
}

static void test_itimer(void) {
    struct itimerval it, old;
    memset(&it, 0, sizeof(it));
    memset(&old, 0xff, sizeof(old));
    CHECK(syscall(SYS_getitimer, ITIMER_REAL, &it) == 0, "getitimer fresh");
    CHECK(it.it_value.tv_sec == 0 && it.it_value.tv_usec == 0 &&
              it.it_interval.tv_sec == 0 && it.it_interval.tv_usec == 0,
          "fresh itimer is zero");
    errno = 0;
    CHECK(syscall(SYS_getitimer, 3, &it) == -1 && errno == EINVAL,
          "getitimer bad which EINVAL");
    memset(&it, 0, sizeof(it));
    errno = 0;
    CHECK(syscall(SYS_setitimer, 3, &it, &old) == -1 && errno == EINVAL,
          "setitimer bad which EINVAL");
    errno = 0;
    CHECK(syscall(SYS_setitimer, ITIMER_REAL, (void *)1, &old) == -1 &&
              errno == EFAULT,
          "setitimer bad value pointer EFAULT");

    install(SIGALRM, on_alrm);
    alrm_got = 0;
    it.it_value.tv_sec = 0;
    it.it_value.tv_usec = 40000;
    CHECK(syscall(SYS_setitimer, ITIMER_REAL, &it, &old) == 0,
          "setitimer one-shot 40ms");
    CHECK(old.it_value.tv_sec == 0 && old.it_value.tv_usec == 0,
          "setitimer old value zero");
    for (int i = 0; i < 60 && alrm_got == 0; i++) sleep_ms(5);
    CHECK(alrm_got >= 1, "ITIMER_REAL SIGALRM delivered");
    it.it_value.tv_sec = 0;
    it.it_value.tv_usec = 0;
    CHECK(syscall(SYS_setitimer, ITIMER_REAL, &it, NULL) == 0,
          "disarm one-shot");

    alrm_got = 0;
    it.it_interval.tv_sec = 0;
    it.it_interval.tv_usec = 20000;
    it.it_value.tv_sec = 0;
    it.it_value.tv_usec = 20000;
    CHECK(syscall(SYS_setitimer, ITIMER_REAL, &it, NULL) == 0,
          "setitimer interval 20ms");
    for (int i = 0; i < 120 && alrm_got < 3; i++) sleep_ms(5);
    CHECK(alrm_got >= 3, "ITIMER_REAL is periodic");
    memset(&it, 0, sizeof(it));
    CHECK(syscall(SYS_setitimer, ITIMER_REAL, &it, &old) == 0,
          "read+disarm interval");
    CHECK(old.it_interval.tv_usec == 20000, "old interval reported");

    CHECK(syscall(SYS_alarm, 1) == 0, "alarm(1) from disarmed");
    memset(&it, 0, sizeof(it));
    CHECK(syscall(SYS_getitimer, ITIMER_REAL, &it) == 0, "getitimer alarm");
    long long alarm_rem =
        (long long)it.it_value.tv_sec * 1000000000LL +
        (long long)it.it_value.tv_usec * 1000LL;
    CHECK(alarm_rem > 900000000LL && alarm_rem <= 1000000000LL,
          "alarm installed a 1s timer");
    CHECK(syscall(SYS_alarm, 0) == 1, "alarm(0) returns remaining second");
    CHECK(syscall(SYS_getitimer, ITIMER_REAL, &it) == 0 &&
              it.it_value.tv_sec == 0 && it.it_value.tv_usec == 0,
          "alarm(0) disarms");

    /* ITIMER_VIRTUAL runs against process CPU ticks, so it only advances
     * while this process is executing: busy-loop instead of sleeping. */
    install(SIGVTALRM, on_vt);
    install(SIGPROF, on_prof);
    vt_got = 0;
    it.it_interval.tv_sec = 0;
    it.it_interval.tv_usec = 0;
    it.it_value.tv_sec = 0;
    it.it_value.tv_usec = 30000;
    CHECK(syscall(SYS_setitimer, ITIMER_VIRTUAL, &it, NULL) == 0,
          "setitimer VIRTUAL 30ms");
    /* CPU time, not wall time, drives ITIMER_VIRTUAL.  A shared KVM host
     * can deschedule the vCPU for longer than the old 400 ms wall bound, so
     * spin until the signal arrives with a generous upper bound; the
     * assertion still requires a real CPU-clock delivery. */
    long long end = mono_ms() + 5000;
    volatile unsigned long spin = 0;
    while (mono_ms() < end && vt_got == 0) spin++;
    CHECK(vt_got >= 1, "ITIMER_VIRTUAL uses the process CPU clock");
    it.it_value.tv_usec = 0;
    CHECK(syscall(SYS_setitimer, ITIMER_VIRTUAL, &it, NULL) == 0,
          "disarm VIRTUAL");

    prof_got = 0;
    it.it_value.tv_usec = 30000;
    CHECK(syscall(SYS_setitimer, ITIMER_PROF, &it, NULL) == 0,
          "setitimer PROF 30ms");
    end = mono_ms() + 5000;
    while (mono_ms() < end && prof_got == 0) spin++;
    CHECK(prof_got >= 1, "ITIMER_PROF uses the process CPU clock");
    it.it_value.tv_usec = 0;
    CHECK(syscall(SYS_setitimer, ITIMER_PROF, &it, NULL) == 0,
          "disarm PROF");
    puts("ADMIN-ITIMER-OK");
}

static void test_times(void) {
    struct tms tms;
    memset(&tms, 0xff, sizeof(tms));
    long t0 = syscall(SYS_times, NULL);
    CHECK(t0 >= 0, "times(NULL)");
    long t1 = syscall(SYS_times, &tms);
    CHECK(t1 >= t0, "times return advances");
    CHECK(tms.tms_utime >= 0 && tms.tms_stime >= 0,
          "times utime/stime non-negative");

    long utime0 = tms.tms_utime;
    volatile unsigned long spin = 0;
    /* Same shared-host rule: bound the burn by wall time only as a safety
     * valve; CPU accounting advances on guest ticks, not host wall time. */
    long long end = mono_ms() + 5000;
    while (mono_ms() < end) spin++;
    memset(&tms, 0, sizeof(tms));
    CHECK(syscall(SYS_times, &tms) >= 0, "times after CPU burn");
    CHECK(tms.tms_utime > utime0, "CPU time grows with execution");

    sleep_ms(120);
    long t2 = syscall(SYS_times, NULL);
    CHECK(t2 > t1, "times clock advances while sleeping");

    /* wait4's fourth argument (rusage) is r10 in the x86_64 syscall ABI; a
     * non-null rusage must be filled without touching an unrelated register. */
    pid_t w = fork();
    if (w == 0) {
        volatile unsigned long spin2 = 0;
        for (int i = 0; i < 200000; i++) spin2++;
        _exit(0);
    }
    struct rusage ru;
    memset(&ru, 0, sizeof(ru));
    int wst = 0;
    CHECK(w > 0 && wait4(w, &wst, 0, &ru) == w && WIFEXITED(wst) &&
              WEXITSTATUS(wst) == 0,
          "wait4 fills rusage");
    CHECK(ru.ru_utime.tv_sec >= 0 && ru.ru_stime.tv_sec >= 0,
          "wait4 rusage counters readable");
    errno = 0;
    CHECK(syscall(SYS_times, (void *)1) == -1 && errno == EFAULT,
          "times bad tms EFAULT");
    puts("ADMIN-TIMES-OK");
}

static void test_clock(void) {
    struct timeval saved, now, tv;
    struct timespec ts;
    struct timex tx;
    struct timespec good = {1, 0};
    CHECK(gettimeofday(&saved, NULL) == 0, "gettimeofday saved");
    CHECK(clock_gettime(CLOCK_REALTIME, &ts) == 0, "clock_gettime realtime");
    CHECK(ts.tv_sec == saved.tv_sec, "realtime/gettimeofday agree");

    memset(&tv, 0, sizeof(tv));
    CHECK(syscall(SYS_settimeofday, &saved, NULL) == 0,
          "settimeofday current time");
    tv = saved;
    tv.tv_usec = 1000000;
    errno = 0;
    CHECK(syscall(SYS_settimeofday, &tv, NULL) == -1 && errno == EINVAL,
          "settimeofday usec range EINVAL");
    errno = 0;
    CHECK(syscall(SYS_settimeofday, (void *)1, NULL) == -1 && errno == EFAULT,
          "settimeofday bad pointer EFAULT");
    struct timezone tz;
    memset(&tz, 0, sizeof(tz));
    tz.tz_minuteswest = 60;
    CHECK(syscall(SYS_settimeofday, NULL, &tz) == 0, "settimeofday timezone");
    memset(&tz, 0xff, sizeof(tz));
    CHECK(syscall(SYS_gettimeofday, NULL, &tz) == 0 &&
              tz.tz_minuteswest == 60,
          "gettimeofday returns stored timezone");
    memset(&tz, 0, sizeof(tz));
    CHECK(syscall(SYS_settimeofday, NULL, &tz) == 0, "reset timezone");

    CHECK(clock_settime(CLOCK_REALTIME, &ts) == 0, "clock_settime realtime");
    errno = 0;
    CHECK(clock_settime(CLOCK_MONOTONIC, &ts) == -1 && errno == EINVAL,
          "clock_settime monotonic EINVAL");
    ts.tv_sec = -1;
    ts.tv_nsec = 0;
    errno = 0;
    CHECK(clock_settime(CLOCK_REALTIME, &ts) == -1 && errno == EINVAL,
          "clock_settime pre-epoch EINVAL");

    memset(&tx, 0, sizeof(tx));
    int r = adjtimex(&tx);
    CHECK(r == TIME_OK || r == TIME_ERROR, "adjtimex read");
    CHECK(tx.tick == 10000, "adjtimex real tick");
    CHECK(tx.time.tv_sec > 0, "adjtimex reports realtime");
    errno = 0;
    CHECK(syscall(SYS_adjtimex, NULL) == -1 && errno == EFAULT,
          "adjtimex NULL EFAULT");
    tx.modes = ADJ_TICK;
    tx.tick = 9500;
    errno = 0;
    CHECK(adjtimex(&tx) == -1 && errno == EINVAL,
          "adjtimex tick programming refused");

    struct timeval before, after;
    CHECK(gettimeofday(&before, NULL) == 0, "clock before step");
    memset(&tx, 0, sizeof(tx));
    tx.modes = ADJ_SETOFFSET;
    tx.time.tv_sec = 1;
    CHECK(adjtimex(&tx) == 0, "ADJ_SETOFFSET +1s");
    CHECK(gettimeofday(&after, NULL) == 0, "clock after step");
    CHECK(after.tv_sec >= before.tv_sec + 1, "ADJ_SETOFFSET applied");
    memset(&tx, 0, sizeof(tx));
    tx.modes = ADJ_SETOFFSET;
    tx.time.tv_sec = -1;
    CHECK(adjtimex(&tx) == 0, "ADJ_SETOFFSET -1s");
    CHECK(gettimeofday(&after, NULL) == 0, "clock restored");
    CHECK(after.tv_sec <= saved.tv_sec + 2 && after.tv_sec >= saved.tv_sec - 1,
          "clock step restored");
    memset(&tx, 0, sizeof(tx));
    tx.modes = ADJ_FREQUENCY;
    tx.freq = 65536; /* 1 ppm */
    CHECK(adjtimex(&tx) == 0, "ADJ_FREQUENCY");
    memset(&tx, 0, sizeof(tx));
    tx.modes = ADJ_FREQUENCY;
    CHECK(adjtimex(&tx) == 0, "ADJ_FREQUENCY clear");
    memset(&tx, 0, sizeof(tx));
    tx.modes = ADJ_STATUS;
    tx.status = STA_PLL;
    CHECK(adjtimex(&tx) == 0 && (tx.status & STA_PLL) != 0,
          "ADJ_STATUS PLL bit stored");
    memset(&tx, 0, sizeof(tx));
    tx.modes = ADJ_STATUS;
    CHECK(adjtimex(&tx) == 0, "ADJ_STATUS clear");

    memset(&tx, 0, sizeof(tx));
    errno = 0;
    CHECK(syscall(SYS_clock_adjtime, CLOCK_MONOTONIC, &tx) == -1 &&
              errno == EOPNOTSUPP,
          "clock_adjtime monotonic EOPNOTSUPP");
    CHECK(syscall(SYS_clock_adjtime, CLOCK_REALTIME, &tx) == 0,
          "clock_adjtime realtime");
    errno = 0;
    CHECK(syscall(SYS_clock_adjtime, 1234, &tx) == -1 && errno == EINVAL,
          "clock_adjtime unknown clock EINVAL");

    CHECK(syscall(SYS_settimeofday, &saved, NULL) == 0,
          "restore wall clock");
    CHECK(gettimeofday(&now, NULL) == 0, "gettimeofday restored");
    CHECK(now.tv_sec >= saved.tv_sec - 1, "wall clock not left in the past");

    /* Non-root must not be able to set the clock or discipline it. */
    pid_t p = fork();
    if (p == 0) {
        if (setuid(65534) != 0) _exit(8);
        errno = 0;
        int ok = syscall(SYS_settimeofday, &saved, NULL) == -1 &&
                 errno == EPERM;
        errno = 0;
        ok &= clock_settime(CLOCK_REALTIME, &good) == -1 && errno == EPERM;
        memset(&tx, 0, sizeof(tx));
        tx.modes = ADJ_SETOFFSET;
        tx.time.tv_sec = 1;
        errno = 0;
        ok &= syscall(SYS_adjtimex, &tx) == -1 && errno == EPERM;
        _exit(ok ? 0 : 9);
    }
    int st = 0;
    CHECK(p > 0 && waitpid(p, &st, 0) == p && WIFEXITED(st) &&
              WEXITSTATUS(st) == 0,
          "non-root clock changes EPERM");
    puts("ADMIN-CLOCK-OK");
}

static void test_sched(void) {
    struct timespec ts;
    memset(&ts, 0xff, sizeof(ts));
    CHECK(syscall(SYS_sched_get_priority_max, 0) == 0, "SCHED_OTHER max");
    CHECK(syscall(SYS_sched_get_priority_min, 0) == 0, "SCHED_OTHER min");
    CHECK(syscall(SYS_sched_get_priority_max, 1) == 99, "SCHED_FIFO max");
    CHECK(syscall(SYS_sched_get_priority_min, 1) == 1, "SCHED_FIFO min");
    CHECK(syscall(SYS_sched_get_priority_max, 2) == 99, "SCHED_RR max");
    CHECK(syscall(SYS_sched_get_priority_min, 2) == 1, "SCHED_RR min");
    CHECK(syscall(SYS_sched_get_priority_max, 3) == 0, "SCHED_BATCH max");
    CHECK(syscall(SYS_sched_get_priority_max, 5) == 0, "SCHED_IDLE max");
    CHECK(syscall(SYS_sched_get_priority_max, 6) == 0, "SCHED_DEADLINE max");
    errno = 0;
    CHECK(syscall(SYS_sched_get_priority_max, 42) == -1 && errno == EINVAL,
          "bad policy EINVAL");

    CHECK(syscall(SYS_sched_rr_get_interval, 0, &ts) == 0,
          "sched_rr_get_interval self");
    CHECK(ts.tv_sec == 0 && ts.tv_nsec == 0, "non-RR quantum is zero");
    errno = 0;
    CHECK(syscall(SYS_sched_rr_get_interval, 99999, &ts) == -1 &&
              errno == ESRCH,
          "sched_rr_get_interval unknown pid ESRCH");
    errno = 0;
    CHECK(syscall(SYS_sched_rr_get_interval, -1, &ts) == -1 &&
              errno == EINVAL,
          "sched_rr_get_interval negative pid EINVAL");
    errno = 0;
    CHECK(syscall(SYS_sched_rr_get_interval, 0, NULL) == -1 &&
              errno == EFAULT,
          "sched_rr_get_interval NULL EFAULT");
    puts("ADMIN-SCHED-OK");
}

static void test_syslog(void) {
    static char buf[16384];
    memset(buf, 0, sizeof(buf));
    long n = syscall(SYS_syslog, SYSLOG_ACTION_READ_ALL, buf, sizeof(buf) - 1);
    CHECK(n > 0, "syslog READ_ALL");
    if (n > 0) {
        buf[n] = 0;
        // The 16 KiB ring may already have wrapped past the boot banner by
        // the time this probe runs; its own first line is the reliable marker.
        CHECK(strstr(buf, "ADMIN-PROBE") != NULL,
              "dmesg contains the probe's log line");
    }
    long size = syscall(SYS_syslog, SYSLOG_ACTION_SIZE_BUFFER, NULL, 0);
    CHECK(size == 16384, "SYSLOG_ACTION_SIZE_BUFFER");
    long unread = syscall(SYS_syslog, SYSLOG_ACTION_SIZE_UNREAD, NULL, 0);
    CHECK(unread >= 0 && unread <= size, "SYSLOG_ACTION_SIZE_UNREAD");
    long tail = syscall(SYS_syslog, SYSLOG_ACTION_READ_ALL, buf, 4096);
    CHECK(tail == (n < 4096 ? n : 4096), "READ_ALL returns the newest bytes");
    errno = 0;
    CHECK(syscall(SYS_syslog, SYSLOG_ACTION_READ_ALL, NULL, 16) == -1 &&
              errno == EINVAL,
          "syslog NULL buffer EINVAL");
    errno = 0;
    CHECK(syscall(SYS_syslog, 99, buf, 16) == -1 && errno == EINVAL,
          "syslog bad action EINVAL");
    errno = 0;
    CHECK(syscall(SYS_syslog, SYSLOG_ACTION_CLEAR, NULL, 0) == -1 &&
              errno == ENOSYS,
          "syslog CLEAR reports the missing console clear API");

    pid_t p = fork();
    if (p == 0) {
        if (setuid(65534) != 0) _exit(8);
        long r = syscall(SYS_syslog, SYSLOG_ACTION_READ_ALL, buf, 128);
        errno = 0;
        int ok = r > 0;
        ok &= syscall(SYS_syslog, SYSLOG_ACTION_CLEAR, NULL, 0) == -1 &&
              errno == EPERM;
        _exit(ok ? 0 : 9);
    }
    int st = 0;
    CHECK(p > 0 && waitpid(p, &st, 0) == p && WIFEXITED(st) &&
              WEXITSTATUS(st) == 0,
          "syslog permissions");
    puts("ADMIN-SYSLOG-OK");
}

static void test_quota(void) {
    char dq[128];
    memset(dq, 0, sizeof(dq));
    errno = 0;
    CHECK(syscall(SYS_quotactl, QCMD(Q_GETQUOTA, 0), "/disk", 0, dq) == -1 &&
              errno == ENOTBLK,
          "quotactl directory special ENOTBLK");
    errno = 0;
    CHECK(syscall(SYS_quotactl, QCMD(Q_GETQUOTA, 0), "/no/such/device", 0,
                  dq) == -1 &&
              errno == ENOENT,
          "quotactl missing special ENOENT");
    errno = 0;
    CHECK(syscall(SYS_quotactl, QCMD(Q_GETQUOTA, 3), "/disk", 0, dq) == -1 &&
              errno == EINVAL,
          "quotactl bad type EINVAL");
    errno = 0;
    CHECK(syscall(SYS_quotactl, QCMD(Q_GETQUOTA, 0), NULL, 0, dq) == -1 &&
              errno == ENODEV,
          "quotactl NULL special ENODEV");
    CHECK(syscall(SYS_quotactl, QCMD(Q_SYNC, 0), NULL, 0, NULL) == 0,
          "quotactl Q_SYNC without device succeeds");
    errno = 0;
    CHECK(syscall(SYS_quotactl, QCMD(Q_GETQUOTA, 0), (void *)1, 0, dq) == -1 &&
              errno == EFAULT,
          "quotactl bad special pointer EFAULT");
    errno = 0;
    CHECK(syscall(SYS_quotactl_fd, -1, QCMD(Q_GETQUOTA, 0), 0, dq) == -1 &&
              errno == EBADF,
          "quotactl_fd bad fd EBADF");
    errno = 0;
    CHECK(syscall(SYS_quotactl_fd, 0, QCMD(Q_GETQUOTA, 3), 0, dq) == -1 &&
              errno == EINVAL,
          "quotactl_fd bad type EINVAL");
    int fd = open("/disk", O_RDONLY);
    CHECK(fd >= 0, "open /disk for quotactl_fd");
    if (fd >= 0) {
        errno = 0;
        CHECK(syscall(SYS_quotactl_fd, fd, QCMD(Q_GETQUOTA, 0), 0, dq) == -1 &&
                  errno == ENOSYS,
              "quotactl_fd mounted superblock without quota ops ENOSYS");
        close(fd);
    }
    puts("ADMIN-QUOTA-OK");
}

static void test_reboot(void) {
    errno = 0;
    CHECK(syscall(SYS_reboot, 0xdeadbeefU, LINUX_REBOOT_MAGIC2,
                  LINUX_REBOOT_CMD_RESTART, NULL) == -1 &&
              errno == EINVAL,
          "reboot bad magic1 EINVAL");
    errno = 0;
    CHECK(syscall(SYS_reboot, LINUX_REBOOT_MAGIC1, 12345,
                  LINUX_REBOOT_CMD_RESTART, NULL) == -1 &&
              errno == EINVAL,
          "reboot bad magic2 EINVAL");
    errno = 0;
    CHECK(syscall(SYS_reboot, LINUX_REBOOT_MAGIC1, LINUX_REBOOT_MAGIC2,
                  LINUX_REBOOT_CMD_KEXEC, NULL) == -1 &&
              errno == EINVAL,
          "reboot KEXEC without image EINVAL");
    errno = 0;
    CHECK(syscall(SYS_reboot, LINUX_REBOOT_MAGIC1, LINUX_REBOOT_MAGIC2,
                  LINUX_REBOOT_CMD_SW_SUSPEND, NULL) == -1 &&
              errno == ENOSYS,
          "reboot suspend ENOSYS");
    errno = 0;
    CHECK(syscall(SYS_reboot, LINUX_REBOOT_MAGIC1, LINUX_REBOOT_MAGIC2,
                  LINUX_REBOOT_CMD_CAD_ON, NULL) == -1 &&
              errno == ENOSYS,
          "reboot CAD policy ENOSYS");
    errno = 0;
    CHECK(syscall(SYS_reboot, LINUX_REBOOT_MAGIC1, LINUX_REBOOT_MAGIC2,
                  0x12345678U, NULL) == -1 &&
              errno == EINVAL,
          "reboot unknown command EINVAL");

    pid_t p = fork();
    if (p == 0) {
        if (setuid(65534) != 0) _exit(8);
        errno = 0;
        int ok = syscall(SYS_reboot, LINUX_REBOOT_MAGIC1, LINUX_REBOOT_MAGIC2,
                         LINUX_REBOOT_CMD_POWER_OFF, NULL) == -1 &&
                 errno == EPERM;
        _exit(ok ? 0 : 9);
    }
    int st = 0;
    CHECK(p > 0 && waitpid(p, &st, 0) == p && WIFEXITED(st) &&
              WEXITSTATUS(st) == 0,
          "non-root reboot EPERM");
    puts("ADMIN-REBOOT-ERRNO-OK");
}

static int chroot_step_fail(int step) {
    printf("ADMIN-CHROOT-STEP %d errno=%d (%s)\n", step, errno,
           strerror(errno));
    return step;
}

static int child_chroot_sets_root(void) {
    if (syscall(SYS_chroot, "/tmp/adm-jail") != 0) return chroot_step_fail(1);
    if (chdir("/") != 0) return chroot_step_fail(2);
    char cwd[64];
    if (getcwd(cwd, sizeof(cwd)) == NULL || strcmp(cwd, "/") != 0)
        return chroot_step_fail(3);
    int fd = open("/marker", O_RDONLY);
    if (fd < 0) return chroot_step_fail(4);
    close(fd);
    errno = 0;
    if (open("/etc/passwd", O_RDONLY) >= 0 || errno != ENOENT)
        return chroot_step_fail(5);
    errno = 0;
    if (open("/../etc/passwd", O_RDONLY) >= 0 || errno != ENOENT)
        return chroot_step_fail(6);
    errno = 0;
    if (syscall(SYS_chroot, "/missing") != -1 || errno != ENOENT)
        return chroot_step_fail(7);
    /* chroot("/") names the current root, not the global one. */
    if (syscall(SYS_chroot, "/") != 0) return chroot_step_fail(8);
    if (open("/marker", O_RDONLY) < 0) return chroot_step_fail(9);
    pid_t g = fork();
    if (g == 0) {
        /* A grandchild inherits the chroot root. */
        char c[64];
        if (getcwd(c, sizeof(c)) == NULL || strcmp(c, "/") != 0)
            _exit(chroot_step_fail(10));
        int m = open("/marker", O_RDONLY);
        if (m < 0) _exit(chroot_step_fail(11));
        close(m);
        _exit(0);
    }
    int st = 0;
    if (g <= 0 || waitpid(g, &st, 0) != g || !WIFEXITED(st) ||
        WEXITSTATUS(st) != 0)
        return chroot_step_fail(12);
    return 0;
}

static void test_chroot(void) {
    mkdir("/tmp/adm-jail", 0755);
    int fd = open("/tmp/adm-jail/marker", O_CREAT | O_TRUNC | O_WRONLY, 0644);
    CHECK(fd >= 0, "create chroot marker");
    if (fd >= 0) {
        CHECK(write(fd, "x", 1) == 1, "write chroot marker");
        close(fd);
    }
    pid_t p = fork();
    if (p == 0) _exit(child_chroot_sets_root());
    int st = 0;
    pid_t wp = p > 0 ? waitpid(p, &st, 0) : -1;
    if (!(p > 0 && wp == p && WIFEXITED(st) && WEXITSTATUS(st) == 0)) {
        printf("ADMIN-CHROOT-CHILD status=%d exited=%d wait=%d\n",
               WIFEXITED(st) ? WEXITSTATUS(st) : -1, WIFEXITED(st), (int)wp);
    }
    CHECK(p > 0 && wp == p && WIFEXITED(st) && WEXITSTATUS(st) == 0,
          "chroot root, inheritance and lexical clamp");

    p = fork();
    if (p == 0) {
        if (setuid(65534) != 0) _exit(8);
        errno = 0;
        int ok = syscall(SYS_chroot, "/tmp") == -1 && errno == EPERM;
        _exit(ok ? 0 : 9);
    }
    CHECK(p > 0 && waitpid(p, &st, 0) == p && WIFEXITED(st) &&
              WEXITSTATUS(st) == 0,
          "non-root chroot EPERM");

    p = fork();
    if (p == 0) {
        errno = 0;
        int ok = syscall(SYS_chroot, "/tmp/no-such-jail") == -1 &&
                 errno == ENOENT;
        ok &= syscall(SYS_chroot, "/etc/passwd") == -1 && errno == ENOTDIR;
        _exit(ok ? 0 : 9);
    }
    CHECK(p > 0 && waitpid(p, &st, 0) == p && WIFEXITED(st) &&
              WEXITSTATUS(st) == 0,
          "chroot missing/not-a-directory errors");

    unlink("/tmp/adm-jail/marker");
    rmdir("/tmp/adm-jail");
    puts("ADMIN-CHROOT-OK");
}

static void test_ioprio(void) {
    long v = syscall(SYS_ioprio_get, 1, 0);
    CHECK(v >= 0, "ioprio_get self");
    long raw = v;
    CHECK(syscall(SYS_ioprio_set, 1, 0, IOPRIO_PRIO_VALUE(2, 4)) == 0,
          "ioprio_set BE 4");
    CHECK(syscall(SYS_ioprio_get, 1, 0) == IOPRIO_PRIO_VALUE(2, 4),
          "ioprio_get BE 4");
    CHECK(syscall(SYS_ioprio_set, 1, 0, 0) == 0, "ioprio_set NONE 0");
    CHECK(syscall(SYS_ioprio_get, 1, 0) == 0, "ioprio_get NONE 0");
    errno = 0;
    CHECK(syscall(SYS_ioprio_set, 1, 0, IOPRIO_PRIO_VALUE(0, 1)) == -1 &&
              errno == EINVAL,
          "ioprio NONE with level EINVAL");
    errno = 0;
    CHECK(syscall(SYS_ioprio_set, 1, 0, IOPRIO_PRIO_VALUE(4, 0)) == -1 &&
              errno == EINVAL,
          "ioprio bad class EINVAL");
    errno = 0;
    CHECK(syscall(SYS_ioprio_set, 1, 0, IOPRIO_PRIO_VALUE(1, 8)) == -1 &&
              errno == EINVAL,
          "ioprio level 8 EINVAL");
    errno = 0;
    CHECK(syscall(SYS_ioprio_set, 4, 0, 0) == -1 && errno == EINVAL,
          "ioprio bad which EINVAL");
    errno = 0;
    CHECK(syscall(SYS_ioprio_get, 1, 99999) == -1 && errno == ESRCH,
          "ioprio unknown pid ESRCH");
    CHECK(syscall(SYS_ioprio_set, 1, 0, IOPRIO_PRIO_VALUE(1, 0)) == 0,
          "root may set RT class");
    v = syscall(SYS_ioprio_get, 1, 0);
    CHECK(v == IOPRIO_PRIO_VALUE(1, 0), "RT class stored");
    CHECK(syscall(SYS_ioprio_set, 1, 0, 0) == 0, "restore NONE");
    long pgrp = syscall(SYS_ioprio_get, 2, 0);
    CHECK(pgrp >= 0 && (pgrp >> IOPRIO_CLASS_SHIFT) == 2,
          "PGRP effective class is BE for an unset task");
    long user = syscall(SYS_ioprio_get, 3, 0);
    CHECK(user >= 0, "USER ioprio query");

    /* Non-root may not set the RT class. */
    pid_t p = fork();
    if (p == 0) {
        if (setuid(65534) != 0) _exit(8);
        errno = 0;
        int ok = syscall(SYS_ioprio_set, 1, 0, IOPRIO_PRIO_VALUE(1, 0)) == -1 &&
                 errno == EPERM;
        ok &= syscall(SYS_ioprio_set, 1, 0, IOPRIO_PRIO_VALUE(2, 4)) == 0;
        _exit(ok ? 0 : 9);
    }
    int st = 0;
    CHECK(p > 0 && waitpid(p, &st, 0) == p && WIFEXITED(st) &&
              WEXITSTATUS(st) == 0,
          "ioprio RT privilege");
    (void)raw;
    puts("ADMIN-IOPRIO-OK");
}

static void expect_enosys(const char *name, long nr, long a, long b, long c,
                          long d, long e, long f) {
    errno = 0;
    long r = syscall(nr, a, b, c, d, e, f);
    if (r != -1 || errno != ENOSYS) {
        int saved = errno;
        printf("ADMIN-FAIL %s expected ENOSYS got=%ld errno=%d\n", name, r,
               saved);
        failures++;
    }
}

/* glibc 2.28 removed <ustat.h>; the x86_64 kernel ABI structure is 32 bytes
   with the 64-bit inode count at offset 8. */
struct ustat_local {
    int32_t f_tfree;
    int32_t pad;
    uint64_t f_tinode;
    char f_fname[6];
    char f_fpack[6];
};

static void test_admin_live(void) {
    struct stat st;
    struct ustat_local ub;
    memset(&ub, 0, sizeof(ub));
    CHECK(stat("/disk", &st) == 0, "stat /disk for ustat");
    errno = 0;
    CHECK(syscall(SYS_ustat, (unsigned)st.st_dev, &ub) == 0,
          "ustat live mounted device");
    CHECK(ub.f_tfree > 0, "ustat f_tfree comes from live statfs");
    errno = 0;
    CHECK(syscall(SYS_ustat, 0xdeadbeef, &ub) == -1 && errno == EINVAL,
          "ustat unknown device EINVAL");
    errno = 0;
    CHECK(syscall(SYS_ustat, (unsigned)st.st_dev, (void *)0) == -1 &&
              errno == EFAULT,
          "ustat null buffer EFAULT");

    /* BSD accounting: enable, account a child's exit, then disable. */
    unlink("/tmp/admin.acct");
    errno = 0;
    CHECK(syscall(SYS_acct, "/tmp/admin.acct") == 0, "acct enable");
    pid_t p = fork();
    if (p == 0) _exit(7);
    int ast = 0;
    CHECK(p > 0 && waitpid(p, &ast, 0) == p && WIFEXITED(ast) &&
              WEXITSTATUS(ast) == 7,
          "acct child exit");
    errno = 0;
    CHECK(syscall(SYS_acct, (char *)0) == 0, "acct disable");
    struct stat as;
    CHECK(stat("/tmp/admin.acct", &as) == 0 && as.st_size >= 64,
          "acct wrote a 64-byte process record");
    if (as.st_size >= 64) {
        unsigned char rec[64];
        int fd = open("/tmp/admin.acct", O_RDONLY);
        CHECK(fd >= 0 && read(fd, rec, sizeof(rec)) == 64,
              "acct record readable");
        if (fd >= 0) close(fd);
        CHECK(rec[1] == 3, "acct record version");
        CHECK(rec[32] == 7 && rec[33] == 0, "acct record exit code");
    }

    /* iopl is per-task; root may raise and drop it. */
    errno = 0;
    CHECK(syscall(SYS_iopl, 3) == 0, "iopl 3 as root");
    errno = 0;
    CHECK(syscall(SYS_iopl, 0) == 0, "iopl 0 as root");
    errno = 0;
    CHECK(syscall(SYS_iopl, 4) == -1 && errno == EINVAL, "iopl 4 EINVAL");

    /* ioperm must install a real TSS bitmap: outb to the POST port succeeds
       only when port 0x80 is permitted at CPL3. */
    errno = 0;
    CHECK(syscall(SYS_ioperm, 0x80, 1, 1) == 0, "ioperm enable port 0x80");
    __asm__ volatile("outb %%al, %%dx" ::"a"(0), "d"((unsigned short)0x80));
    errno = 0;
    CHECK(syscall(SYS_ioperm, 0x80, 1, 0) == 0, "ioperm disable port 0x80");

    /* pivot_root argument checks; the successful graft needs a private mount
       namespace and is exercised by the mount-namespace probe. */
    errno = 0;
    long pr = syscall(SYS_pivot_root, "/nonexistent-root", "/");
    CHECK(pr == -1 && (errno == ENOENT || errno == EINVAL),
          "pivot_root missing new_root ENOENT");

    /* An unprivileged process may not change any of this state. */
    p = fork();
    if (p == 0) {
        if (setuid(65534) != 0) _exit(8);
        int ok = syscall(SYS_ioperm, 0x80, 1, 1) == -1 && errno == EPERM;
        errno = 0;
        ok &= syscall(SYS_iopl, 3) == -1 && errno == EPERM;
        errno = 0;
        ok &= syscall(SYS_acct, "/tmp/admin.acct") == -1 && errno == EPERM;
        _exit(ok ? 0 : 9);
    }
    ast = 0;
    CHECK(p > 0 && waitpid(p, &ast, 0) == p && WIFEXITED(ast) &&
              WEXITSTATUS(ast) == 0,
          "ioperm/iopl/acct deny non-root");
    puts("ADMIN-LIVE-OK");
}

static void test_numa_mountapi(void) {
    /* The NUMA family and the mount-handle API are live.  These calls use
     * argument shapes that pin the single-node / no-move semantics without
     * needing a mapped page: zero-length mbind is a no-op, DEFAULT with no
     * mask succeeds, a null mode pointer is EINVAL, and a zero-length
     * home-node range is EINVAL. */
    CHECK(syscall(SYS_mbind, 0, 0, 0, 0, 0, 0) == 0, "mbind zero length");
    CHECK(syscall(SYS_set_mempolicy, 0, 0, 0) == 0,
          "set_mempolicy DEFAULT");
    errno = 0;
    CHECK(syscall(SYS_get_mempolicy, 0, 0, 0, 0, 0) == -1 && errno == EINVAL,
          "get_mempolicy null mode EINVAL");
    errno = 0;
    CHECK(syscall(SYS_migrate_pages, 0, 0, 0, 0) == -1 && errno == EINVAL,
          "migrate_pages maxnode 0 EINVAL");
    CHECK(syscall(SYS_move_pages, 0, 0, 0, 0, 0, 0) == 0,
          "move_pages zero count");
    errno = 0;
    CHECK(syscall(SYS_set_mempolicy_home_node, 0, 0, 0, 0) == -1 &&
              errno == EINVAL,
          "home_node zero length EINVAL");

    long fd = syscall(SYS_fspick, AT_FDCWD, "/", 0);
    CHECK(fd >= 0, "fspick /");
    if (fd >= 0)
        close((int)fd);
    fd = syscall(SYS_open_tree, AT_FDCWD, "/", 0);
    CHECK(fd >= 0, "open_tree /");
    if (fd >= 0)
        close((int)fd);
    errno = 0;
    CHECK(syscall(SYS_move_mount, AT_FDCWD, "/", AT_FDCWD, "/", 0x8) == -1 &&
              errno == EINVAL,
          "move_mount unknown flag EINVAL");
    errno = 0;
    CHECK(syscall(SYS_mount_setattr, AT_FDCWD, "/", 0, 0, 0) == -1 &&
              errno == EINVAL,
          "mount_setattr short size EINVAL");
    puts("ADMIN-NUMA-MOUNT-OK");
}

static void test_unsupported(void) {
    expect_enosys("uselib", SYS_uselib, 0, 0, 0, 0, 0, 0);
    expect_enosys("_sysctl", SYS__sysctl, 0, 0, 0, 0, 0, 0);
    /* sysfs(2), lookup_dcookie(2) and kexec are live now; this broad probe
       checks their ABI validation, while tests/linux/kexec_probe.c proves the
       real filesystem list, registry lookup and kernel handover. */
    CHECK(syscall(SYS_sysfs, 3, 0, 0) >= 1, "sysfs live maxindex");
    CHECK(syscall(SYS_kexec_load, 0x01000000UL, 0, 0, 0) == -1 &&
              errno == EINVAL,
          "kexec_load no segments EINVAL");
    CHECK(syscall(SYS_kexec_file_load, -1, -1, 0, 0, 0) == -1 &&
              errno == EBADF,
          "kexec_file_load bad fd EBADF");
    expect_enosys("swapon", SYS_swapon, 0, 0, 0, 0, 0, 0);
    expect_enosys("swapoff", SYS_swapoff, 0, 0, 0, 0, 0, 0);
    expect_enosys("init_module", SYS_init_module, 0, 0, 0, 0, 0, 0);
    expect_enosys("create_module", SYS_create_module, 0, 0, 0, 0, 0, 0);
    expect_enosys("get_kernel_syms", SYS_get_kernel_syms, 0, 0, 0, 0, 0, 0);
    expect_enosys("query_module", SYS_query_module, 0, 0, 0, 0, 0, 0);
    expect_enosys("delete_module", SYS_delete_module, 0, 0, 0, 0, 0, 0);
    expect_enosys("finit_module", SYS_finit_module, -1, 0, 0, 0, 0, 0);
    expect_enosys("nfsservctl", SYS_nfsservctl, 0, 0, 0, 0, 0, 0);
    expect_enosys("getpmsg", SYS_getpmsg, 0, 0, 0, 0, 0, 0);
    expect_enosys("putpmsg", SYS_putpmsg, 0, 0, 0, 0, 0, 0);
    expect_enosys("afs_syscall", SYS_afs_syscall, 0, 0, 0, 0, 0, 0);
    expect_enosys("tuxcall", SYS_tuxcall, 0, 0, 0, 0, 0, 0);
    expect_enosys("security", SYS_security, 0, 0, 0, 0, 0, 0);
    expect_enosys("vserver", SYS_vserver, 0, 0, 0, 0, 0, 0);
    /* The filesystem-context API is live but bounded: an unknown type is
       ENODEV, a bad flag EINVAL, CREATE without source EINVAL and fsmount
       before CREATE EBUSY. */
    errno = 0;
    CHECK(syscall(SYS_fsopen, "no-such-filesystem", 0) == -1 && errno == ENODEV,
          "fsopen unknown type ENODEV");
    errno = 0;
    CHECK(syscall(SYS_fsopen, "ffs2", 2) == -1 && errno == EINVAL,
          "fsopen bad flag EINVAL");
    long fsfd = syscall(SYS_fsopen, "ffs2", 0);
    CHECK(fsfd >= 0, "fsopen ffs2");
    if (fsfd >= 0) {
        errno = 0;
        CHECK(syscall(SYS_fsconfig, (int)fsfd, 6 /* CREATE */, 0, 0, 0) == -1 &&
                  errno == EINVAL,
              "fsconfig CREATE without source EINVAL");
        errno = 0;
        CHECK(syscall(SYS_fsmount, (int)fsfd, 0, 0) == -1 && errno == EBUSY,
              "fsmount before CREATE EBUSY");
        close((int)fsfd);
    }
    errno = 0;
    CHECK(syscall(SYS_fsconfig, -1, 6, 0, 0, 0) == -1 && errno == EINVAL,
          "fsconfig bad fd EINVAL");

    errno = 0;
    CHECK(syscall(SYS_vhangup) == -1 && errno == ENXIO,
          "vhangup without a controlling tty ENXIO");
    puts("ADMIN-UNSUPPORTED-OK");
}

static void test_mountinfo(void) {
    struct mnt_id_req_local req;
    uint64_t ids[16];
    memset(&req, 0, sizeof(req));
    req.size = sizeof(req);
    req.mnt_id = LSMT_ROOT;
    memset(ids, 0, sizeof(ids));
    long n = syscall(SYS_listmount, &req, ids, 16, 0);
    CHECK(n >= 1, "listmount root");
    if (n < 1) {
        puts("ADMIN-MOUNTINFO-DONE");
        return;
    }
    CHECK(ids[0] == 1, "root mount id is 1");
    int saw_disk = 0, saw_root = 0;
    for (long i = 0; i < n; i++) {
        static char buf[1024];
        memset(buf, 0, sizeof(buf));
        struct statmount_local *sm = (struct statmount_local *)buf;
        memset(&req, 0, sizeof(req));
        req.size = sizeof(req);
        req.mnt_id = ids[i];
        req.param = STATMOUNT_SB_BASIC | STATMOUNT_MNT_BASIC |
                    STATMOUNT_MNT_ROOT | STATMOUNT_MNT_POINT |
                    STATMOUNT_FS_TYPE;
        long r = syscall(SYS_statmount, &req, buf, sizeof(buf), 0);
        CHECK(r == 0, "statmount listed id");
        if (r != 0) continue;
        CHECK(sm->mnt_id == ids[i], "statmount id matches");
        CHECK(sm->size > 512 && sm->size <= sizeof(buf), "statmount size");
        CHECK(sm->mask == req.param, "statmount mask");
        CHECK(sm->mnt_parent_id >= 1, "statmount parent id");
        const char *type = buf + 512 + sm->fs_type;
        const char *root = buf + 512 + sm->mnt_root;
        const char *point = buf + 512 + sm->mnt_point;
        CHECK(strlen(type) > 0, "statmount fs type string");
        CHECK(strcmp(root, "/") == 0, "statmount mount root");
        CHECK(point[0] == '/', "statmount mount point");
        if (strcmp(point, "/") == 0 && strcmp(type, "memfs") == 0) {
            saw_root = 1;
            CHECK(sm->mnt_parent_id == sm->mnt_id, "root parent is itself");
            CHECK(sm->sb_magic == 0x01021994ULL, "memfs superblock magic");
            CHECK((sm->mnt_attr & 1) == 0, "root is writable");
        }
        if (strcmp(point, "/disk") == 0) {
            saw_disk = 1;
            CHECK(strcmp(type, "memfs") != 0, "disk fs type is not memfs");
        }
    }
    CHECK(saw_root, "statmount found the root mount");
    CHECK(saw_disk, "statmount found /disk");

    errno = 0;
    req.param = 0;
    req.mnt_id = 1;
    CHECK(syscall(SYS_statmount, &req, (void *)1, 1024, 0) == -1 &&
              errno == EFAULT,
          "statmount bad buffer EFAULT");
    static char small[600];
    memset(&req, 0, sizeof(req));
    req.size = sizeof(req);
    req.mnt_id = 1;
    req.param = STATMOUNT_MNT_POINT;
    errno = 0;
    CHECK(syscall(SYS_statmount, &req, small, 512, 0) == -1 &&
              errno == EOVERFLOW,
          "statmount small buffer EOVERFLOW");
    req.size = 8;
    errno = 0;
    CHECK(syscall(SYS_statmount, &req, small, sizeof(small), 0) == -1 &&
              errno == EINVAL,
          "statmount short request EINVAL");
    memset(&req, 0, sizeof(req));
    req.size = sizeof(req);
    req.mnt_id = 1;
    errno = 0;
    CHECK(syscall(SYS_statmount, &req, small, sizeof(small), 1) == -1 &&
              errno == EINVAL,
          "statmount flags EINVAL");
    memset(&req, 0, sizeof(req));
    req.size = sizeof(req);
    req.mnt_id = 9999;
    errno = 0;
    CHECK(syscall(SYS_statmount, &req, small, sizeof(small), 0) == -1 &&
              errno == ENOENT,
          "statmount unknown id ENOENT");

    memset(&req, 0, sizeof(req));
    req.size = sizeof(req);
    req.mnt_id = LSMT_ROOT;
    errno = 0;
    CHECK(syscall(SYS_listmount, &req, ids, 4, 1) == -1 && errno == EINVAL,
          "listmount flags EINVAL");
    memset(&req, 0, sizeof(req));
    req.size = sizeof(req);
    req.mnt_id = 9999;
    errno = 0;
    CHECK(syscall(SYS_listmount, &req, ids, 4, 0) == -1 && errno == ENOENT,
          "listmount unknown parent ENOENT");
    memset(&req, 0, sizeof(req));
    req.size = sizeof(req);
    req.mnt_id = LSMT_ROOT;
    long n2 = syscall(SYS_listmount, &req, ids, 16, 0);
    CHECK(n2 == n, "listmount is repeatable");
    memset(&req, 0, sizeof(req));
    req.size = sizeof(req);
    req.mnt_id = LSMT_ROOT;
    req.param = 1;
    long n3 = syscall(SYS_listmount, &req, ids, 16, 0);
    CHECK(n3 == n - 1, "listmount resumes after param");
    if (n3 > 0) CHECK(ids[0] > 1, "listmount resume id ordering");
    puts("ADMIN-MOUNTINFO-OK");
}

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    puts("ADMIN-PROBE start");
    test_itimer();
    test_times();
    test_clock();
    test_sched();
    test_syslog();
    test_quota();
    test_reboot();
    test_chroot();
    test_ioprio();
    test_admin_live();
    test_numa_mountapi();
    test_unsupported();
    test_mountinfo();
    if (failures != 0) {
        printf("ADMIN-FAILED failures=%d\n", failures);
        return 1;
    }
    puts("ADMIN-OK");
    return 0;
}
