/*
 * FerrumOS Linux-ABI POSIX timer probe.
 *
 * Exercises timer_create/settime/gettime/getoverrun/delete over the bounded
 * kernel timer table: one-shot and interval notification, TIMER_ABSTIME,
 * SIGEV_NONE, overrun accounting, invalid IDs/clocks/notify methods, bounded
 * IDs, no inheritance across fork and disassociation across execve.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#ifndef SYS_timer_create
#define SYS_timer_create 222
#define SYS_timer_settime 223
#define SYS_timer_gettime 224
#define SYS_timer_getoverrun 225
#define SYS_timer_delete 226
#endif
#ifndef SYS_gettimeofday
#define SYS_gettimeofday 96
#endif
#ifndef SYS_execve
#define SYS_execve 59
#endif
#ifndef SIGEV_SIGNAL
#define SIGEV_SIGNAL 0
#define SIGEV_NONE 1
#define SIGEV_THREAD 2
#endif
#ifndef TIMER_ABSTIME
#define TIMER_ABSTIME 1
#endif

/* x86_64 Linux struct sigevent: sigval(8) + signo(4) + notify(4) + 48 pad. */
struct sigevent_local {
    union {
        int sival_int;
        void *sival_ptr;
    } sigev_value;
    int sigev_signo;
    int sigev_notify;
    unsigned char _pad[48];
};

static int failures;
static volatile sig_atomic_t got;

static void fail(const char *what, long gotv) {
    int e = errno;
    printf("TIMER-FAIL %s got=%ld errno=%d (%s)\n",
           what, gotv, e, strerror(e));
    failures++;
}

#define CHECK(cond, what)                                                      \
    do {                                                                       \
        if (!(cond)) {                                                         \
            errno = 0;                                                         \
            fail(what, (long)(cond));                                          \
        }                                                                      \
    } while (0)

static void on_signal(int sig) {
    (void)sig;
    got++;
}

static void sleep_ms(long ms) {
    struct timespec ts;
    ts.tv_sec = ms / 1000;
    ts.tv_nsec = (ms % 1000) * 1000000L;
    nanosleep(&ts, NULL);
}

static int make_timer(clockid_t clock, int signo, int notify,
                      unsigned long long *id, int value) {
    struct sigevent_local sev;
    memset(&sev, 0, sizeof(sev));
    sev.sigev_value.sival_int = value;
    sev.sigev_signo = signo;
    sev.sigev_notify = notify;
    return (int)syscall(SYS_timer_create, clock, &sev, id);
}

static int set_timer(unsigned long long id, int flags, long ms_interval,
                     long ms_value) {
    struct itimerspec its;
    memset(&its, 0, sizeof(its));
    its.it_interval.tv_sec = ms_interval / 1000;
    its.it_interval.tv_nsec = (ms_interval % 1000) * 1000000L;
    its.it_value.tv_sec = ms_value / 1000;
    its.it_value.tv_nsec = (ms_value % 1000) * 1000000L;
    return (int)syscall(SYS_timer_settime, id, flags, &its, NULL);
}

static int get_timer(unsigned long long id, struct itimerspec *its) {
    return (int)syscall(SYS_timer_gettime, id, its);
}

static int del_timer(unsigned long long id) {
    return (int)syscall(SYS_timer_delete, id);
}

static void install_handler(void) {
    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = on_signal;
    sigemptyset(&sa.sa_mask);
    if (sigaction(SIGUSR1, &sa, NULL) != 0) {
        fail("sigaction SIGUSR1", -1);
    }
}

static void test_invalid(void) {
    unsigned long long id = 0;
    struct sigevent_local sev;
    memset(&sev, 0, sizeof(sev));
    sev.sigev_signo = SIGUSR1;
    sev.sigev_notify = SIGEV_SIGNAL;
    errno = 0;
    CHECK(syscall(SYS_timer_create, (clockid_t)-1, &sev, &id) == -1 &&
              errno == EINVAL,
          "invalid clockid rejected");
    errno = 0;
    CHECK(syscall(SYS_timer_create, CLOCK_MONOTONIC, 0, &id) == -1 &&
              errno == EFAULT,
          "NULL sigevent rejected");
    errno = 0;
    CHECK(make_timer(CLOCK_MONOTONIC, SIGUSR1, SIGEV_THREAD, &id, 1) == -1 &&
              errno == EOPNOTSUPP,
          "SIGEV_THREAD refused");
    errno = 0;
    CHECK(set_timer(0xdeadbeefull, 0, 0, 10) == -1 && errno == EINVAL,
          "settime invalid timer id");
    errno = 0;
    CHECK(get_timer(0xdeadbeefull, NULL) == -1 && errno == EINVAL,
          "gettime invalid timer id");
    errno = 0;
    CHECK(syscall(SYS_timer_getoverrun, 0xdeadbeefull) == -1 &&
              errno == EINVAL,
          "getoverrun invalid timer id");
    errno = 0;
    CHECK(del_timer(0xdeadbeefull) == -1 && errno == EINVAL,
          "delete invalid timer id");
    puts("TIMER-INVALID-OK");
}

static void test_one_shot(void) {
    unsigned long long id = 0;
    struct itimerspec its;
    CHECK(make_timer(CLOCK_MONOTONIC, SIGUSR1, SIGEV_SIGNAL, &id, 0x1234) == 0,
          "timer_create one-shot");
    memset(&its, 0xff, sizeof(its));
    CHECK(get_timer(id, &its) == 0, "timer_gettime disarmed");
    CHECK(its.it_value.tv_sec == 0 && its.it_value.tv_nsec == 0,
          "new timer has zero remaining time");
    CHECK(its.it_interval.tv_sec == 0 && its.it_interval.tv_nsec == 0,
          "new timer has zero interval");
    got = 0;
    CHECK(set_timer(id, 0, 0, 40) == 0, "settime one-shot 40ms");
    for (int i = 0; i < 80 && got == 0; i++) sleep_ms(5);
    CHECK(got >= 1, "one-shot SIGUSR1 delivered");
    CHECK(get_timer(id, &its) == 0 && its.it_value.tv_sec == 0 &&
              its.it_value.tv_nsec == 0,
          "one-shot disarms after expiry");
    long over = syscall(SYS_timer_getoverrun, id);
    CHECK(over >= 0, "getoverrun one-shot");
    CHECK(del_timer(id) == 0, "delete one-shot");
    puts("TIMER-ONE-SHOT-OK");
}

static void test_interval(void) {
    unsigned long long id = 0;
    struct itimerspec its;
    CHECK(make_timer(CLOCK_MONOTONIC, SIGUSR1, SIGEV_SIGNAL, &id, 2) == 0,
          "timer_create interval");
    got = 0;
    CHECK(set_timer(id, 0, 20, 20) == 0, "settime interval 20ms");
    for (int i = 0; i < 100 && got < 3; i++) sleep_ms(5);
    CHECK(got >= 3, "interval SIGUSR1 delivered repeatedly");
    CHECK(get_timer(id, &its) == 0, "gettime interval");
    CHECK(its.it_interval.tv_sec == 0 && its.it_interval.tv_nsec == 20000000L,
          "gettime reports 20ms interval");
    CHECK(its.it_value.tv_sec == 0 && its.it_value.tv_nsec <= 20000000L,
          "gettime remaining is within one interval");
    CHECK(del_timer(id) == 0, "delete interval");
    puts("TIMER-INTERVAL-OK");
}

static void test_absolute(void) {
    unsigned long long id = 0;
    struct timespec now;
    struct itimerspec its;
    CHECK(make_timer(CLOCK_MONOTONIC, SIGUSR1, SIGEV_SIGNAL, &id, 3) == 0,
          "timer_create absolute");
    CHECK(clock_gettime(CLOCK_MONOTONIC, &now) == 0, "clock_gettime");
    now.tv_nsec += 40 * 1000000L;
    if (now.tv_nsec >= 1000000000L) {
        now.tv_sec++;
        now.tv_nsec -= 1000000000L;
    }
    memset(&its, 0, sizeof(its));
    its.it_value = now;
    got = 0;
    CHECK(syscall(SYS_timer_settime, id, TIMER_ABSTIME, &its, NULL) == 0,
          "settime TIMER_ABSTIME");
    for (int i = 0; i < 80 && got == 0; i++) sleep_ms(5);
    CHECK(got >= 1, "absolute timer delivered");
    CHECK(del_timer(id) == 0, "delete absolute");
    puts("TIMER-ABSOLUTE-OK");
}

static void test_none(void) {
    unsigned long long id = 0;
    CHECK(make_timer(CLOCK_MONOTONIC, 0, SIGEV_NONE, &id, 4) == 0,
          "timer_create SIGEV_NONE");
    got = 0;
    CHECK(set_timer(id, 0, 20, 20) == 0, "SIGEV_NONE settime");
    sleep_ms(80);
    CHECK(got == 0, "SIGEV_NONE sends no signal");
    long over = syscall(SYS_timer_getoverrun, id);
    CHECK(over >= 0, "SIGEV_NONE overrun query");
    CHECK(del_timer(id) == 0, "delete SIGEV_NONE");
    puts("TIMER-NONE-OK");
}

static void test_overrun(void) {
    unsigned long long id = 0;
    sigset_t set, old;
    sigemptyset(&set);
    sigaddset(&set, SIGUSR1);
    CHECK(sigprocmask(SIG_BLOCK, &set, &old) == 0, "block SIGUSR1");
    CHECK(make_timer(CLOCK_MONOTONIC, SIGUSR1, SIGEV_SIGNAL, &id, 5) == 0,
          "timer_create overrun");
    got = 0;
    CHECK(set_timer(id, 0, 10, 10) == 0, "settime 10ms interval");
    sleep_ms(90);
    long over = syscall(SYS_timer_getoverrun, id);
    CHECK(over > 0, "interval expirations accumulate overrun while blocked");
    CHECK(del_timer(id) == 0, "delete overrun timer");
    CHECK(sigprocmask(SIG_SETMASK, &old, NULL) == 0, "unblock SIGUSR1");
    puts("TIMER-OVERRUN-OK");
}

static void test_fork_not_inherited(void) {
    unsigned long long id = 0;
    CHECK(make_timer(CLOCK_MONOTONIC, SIGUSR1, SIGEV_SIGNAL, &id, 6) == 0,
          "timer_create before fork");
    pid_t p = fork();
    if (p == 0) {
        errno = 0;
        _exit(get_timer(id, NULL) == -1 && errno == EINVAL ? 0 : 1);
    }
    CHECK(p > 0, "timer fork");
    if (p > 0) {
        int st = 0;
        CHECK(waitpid(p, &st, 0) == p && WIFEXITED(st) && WEXITSTATUS(st) == 0,
              "POSIX timers are not inherited by fork");
    }
    CHECK(del_timer(id) == 0, "delete before-fork timer");
    puts("TIMER-FORK-OK");
}

static void test_exec_clears(void) {
    unsigned long long id = 0;
    pid_t p = fork();
    if (p == 0) {
        if (make_timer(CLOCK_MONOTONIC, SIGUSR1, SIGEV_SIGNAL, &id, 7) != 0) {
            _exit(3);
        }
        char buf[32];
        snprintf(buf, sizeof(buf), "%llu", id);
        char *argv[] = { (char *)"timerprobe", (char *)"exec-helper", buf, NULL };
        char *envp[] = { NULL };
        syscall(SYS_execve, "/disk/bin/timerprobe", argv, envp);
        _exit(2);
    }
    CHECK(p > 0, "timer exec fork");
    if (p > 0) {
        int st = 0;
        CHECK(waitpid(p, &st, 0) == p && WIFEXITED(st) && WEXITSTATUS(st) == 0,
              "POSIX timer table is cleared by execve");
    }
    puts("TIMER-EXEC-OK");
}

static void test_bounded(void) {
    unsigned long long ids[64];
    int n = 0;
    for (; n < 64; n++) {
        errno = 0;
        int r = make_timer(CLOCK_MONOTONIC, SIGUSR1, SIGEV_SIGNAL, &ids[n], n);
        if (r != 0) {
            CHECK(errno == EAGAIN, "timer table exhaustion is EAGAIN");
            break;
        }
    }
    CHECK(n > 0, "at least one POSIX timer available");
    CHECK(n <= 64, "bounded timer IDs");
    for (int i = 0; i < n; i++) CHECK(del_timer(ids[i]) == 0, "delete bound timer");
    puts("TIMER-BOUNDED-OK");
}

int main(int argc, char **argv) {
    setvbuf(stdout, NULL, _IONBF, 0);
    if (argc > 2 && strcmp(argv[1], "exec-helper") == 0) {
        unsigned long long id = strtoull(argv[2], NULL, 10);
        errno = 0;
        if (get_timer(id, NULL) == -1 && errno == EINVAL) return 0;
        return 1;
    }
    install_handler();
    puts("TIMER-PROBE start");
    test_invalid();
    test_one_shot();
    test_interval();
    test_absolute();
    test_none();
    test_overrun();
    test_fork_not_inherited();
    test_exec_clears();
    test_bounded();
    if (failures != 0) {
        printf("TIMER-FAILED failures=%d\n", failures);
        return 1;
    }
    puts("TIMER-OK");
    return 0;
}
