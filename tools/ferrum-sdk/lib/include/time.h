/* FerrumOS SDK time.h: monotonic/realtime clocks from SYS_CLOCK_GETTIME.
 *
 * Only the monotonic and realtime clocks exist (clock ids 0 and 1).  There is
 * no `localtime`, no timezone database and no `strftime`; `gmtime`-style
 * calendar conversion is intentionally absent from M1.
 */
#ifndef FERRUM_TIME_H
#define FERRUM_TIME_H

#include <stdint.h>
#include <ferrum/abi.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef int64_t time_t;
typedef int64_t clock_t;

#define CLOCK_REALTIME  FERRUM_CLOCK_REALTIME
#define CLOCK_MONOTONIC FERRUM_CLOCK_MONOTONIC

#define CLOCKS_PER_SEC 1000000L

struct timespec {
    time_t tv_sec;
    long tv_nsec;
};

/* Returns 0 or -1 with errno set.  Both clocks have nanosecond resolution
 * derived from the kernel's vDSO/TSC anchor. */
int clock_gettime(int clockid, struct timespec *ts);

/* Wall-clock seconds since the Unix epoch (native clock 0). */
time_t time(time_t *out);

/* Milliseconds of monotonic uptime (native SYS_UPTIME). */
uint64_t ferrum_uptime_ms(void);

/* Sleep helpers mirroring <unistd.h>. */
unsigned ferrum_sleep_ms(unsigned ms);

#ifdef __cplusplus
}
#endif

#endif /* FERRUM_TIME_H */
