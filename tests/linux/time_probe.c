/* Wall-clock probe: CLOCK_REALTIME, gettimeofday, time and nanosleep.
 *
 * FerrumOS used to report uptime as CLOCK_REALTIME (1970 + boot seconds), so
 * glibc, Date and certificate validity could not work.  This probe runs under
 * the Linux ABI through the in-tree loader and asserts a plausible wall clock
 * plus a monotonic clock that stays distinct from the epoch.
 */
#include <stdio.h>
#include <time.h>
#include <sys/time.h>
#include <unistd.h>

static long long ns(const struct timespec *t) {
    return (long long)t->tv_sec * 1000000000LL + t->tv_nsec;
}

int main(void) {
    const long long floor = 1577836800LL; /* 2020-01-01T00:00:00Z */
    time_t t = time(NULL);
    struct timespec rt0, rt1, mono;
    struct timeval tv;

    if (clock_gettime(CLOCK_REALTIME, &rt0) != 0) {
        perror("clock_gettime(CLOCK_REALTIME)");
        return 2;
    }
    if (gettimeofday(&tv, NULL) != 0) {
        perror("gettimeofday");
        return 3;
    }
    if (clock_gettime(CLOCK_MONOTONIC, &mono) != 0) {
        perror("clock_gettime(CLOCK_MONOTONIC)");
        return 4;
    }
    if (usleep(250000) != 0) {
        perror("usleep");
        return 5;
    }
    if (clock_gettime(CLOCK_REALTIME, &rt1) != 0) {
        perror("clock_gettime(CLOCK_REALTIME) 2");
        return 6;
    }

    printf("TIME t=%lld realtime=%lld.%09ld gettimeofday=%lld.%06ld mono=%lld.%09ld delta_ns=%lld\n",
           (long long)t,
           (long long)rt0.tv_sec, rt0.tv_nsec,
           (long long)tv.tv_sec, (long)tv.tv_usec,
           (long long)mono.tv_sec, mono.tv_nsec,
           ns(&rt1) - ns(&rt0));

    if ((long long)t < floor) return 7;
    if ((long long)rt0.tv_sec < floor) return 8;
    if ((long long)tv.tv_sec < floor) return 9;
    if (ns(&mono) >= ns(&rt0)) return 10; /* monotonic is uptime, not epoch */
    if (ns(&rt1) <= ns(&rt0)) return 11;  /* usleep/nanosleep advanced */
    printf("TIME-OK\n");
    return 0;
}
