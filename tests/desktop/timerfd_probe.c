/*
 * timerfd_probe: check the Linux timerfd readiness rules Mutter's Clutter
 * frame clock relies on.
 *
 * Clutter's frame clock (clutter-frame-clock.c) creates a timerfd and uses
 * timerfd_settime() to arm/disarm it.  It never read()s the timerfd: Linux
 * resets the expiration count when the timer is re-armed or disarmed, so a
 * pending POLLIN from an earlier deadline must not survive the next
 * timerfd_settime().  FerrumOS's Linux ABI currently keeps the old
 * expiration count unless TFD_TIMER_CANCEL_ON_SET is set, which leaves
 * POLLIN stuck and makes the frame-clock GSource dispatch while IDLE.
 *
 * Build (the GNOME gate injects this binary into its scratch image):
 *   gcc -O2 -static -no-pie tests/desktop/timerfd_probe.c -o /tmp/timerfd-probe
 *
 * Exit 0 only when the kernel matches the three Linux behaviours below.
 * This probe is diagnostics; it is not part of the GNOME package.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <poll.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/timerfd.h>
#include <time.h>
#include <unistd.h>

static int mk_timer(void) {
  int fd = timerfd_create(CLOCK_MONOTONIC, TFD_NONBLOCK | TFD_CLOEXEC);
  if (fd < 0) {
    fprintf(stderr, "TFD-PROBE create failed: %s\n", strerror(errno));
  }
  return fd;
}

static int arm_relative(int fd, long ms) {
  struct itimerspec its;
  memset(&its, 0, sizeof(its));
  its.it_value.tv_sec = ms / 1000;
  its.it_value.tv_nsec = (ms % 1000) * 1000000L;
  return timerfd_settime(fd, 0, &its, NULL);
}

/* This is the form Mutter's frame_clock_source_prepare() uses:
 * TFD_TIMER_ABSTIME with an absolute CLOCK_MONOTONIC deadline. */
static int arm_absolute_in(int fd, long ms) {
  struct timespec now;
  struct itimerspec its;
  if (clock_gettime(CLOCK_MONOTONIC, &now) != 0) return -1;
  memset(&its, 0, sizeof(its));
  its.it_value.tv_sec = now.tv_sec + ms / 1000;
  its.it_value.tv_nsec = now.tv_nsec + (ms % 1000) * 1000000L;
  if (its.it_value.tv_nsec >= 1000000000L) {
    its.it_value.tv_sec++;
    its.it_value.tv_nsec -= 1000000000L;
  }
  return timerfd_settime(fd, TFD_TIMER_ABSTIME, &its, NULL);
}

static int disarm(int fd) {
  struct itimerspec its;
  memset(&its, 0, sizeof(its));
  return timerfd_settime(fd, 0, &its, NULL);
}

static int ready_now(int fd) {
  struct pollfd p;
  p.fd = fd;
  p.events = POLLIN;
  p.revents = 0;
  int r = poll(&p, 1, 0);
  if (r < 0) return -1;
  return (p.revents & POLLIN) ? 1 : 0;
}

int main(void) {
  int16_t failures = 0;
  int fd = mk_timer();
  if (fd < 0) return 2;

  /* 1. An expired deadline is readable. */
  if (arm_relative(fd, 20) != 0 || ready_now(fd) != 0) {
    /* The timer needs to expire; the non-blocking poll above is only a
     * pre-check.  Wait long enough for the PIT-based guest clock. */
  }
  usleep(120000);
  int expired = ready_now(fd);
  printf("TFD-PROBE expired ready=%d\n", expired);
  if (expired != 1) failures |= 1;

  /* 2. Re-arming with TFD_TIMER_ABSTIME must drop the old expiration.  This
   * is the exact sequence that leaves Mutter's frame clock stuck. */
  if (arm_absolute_in(fd, 1000) != 0) {
    printf("TFD-PROBE rearm settime failed: %s\n", strerror(errno));
    return 2;
  }
  int rearmed_ready = ready_now(fd);
  uint64_t count = 0;
  ssize_t rearmed_read = read(fd, &count, sizeof(count));
  printf("TFD-PROBE rearm-future ready=%d read=%zd count=%llu\n",
         rearmed_ready, rearmed_read, (unsigned long long)count);
  if (rearmed_ready != 0 || (rearmed_read < 0 && errno != EAGAIN)) {
    failures |= 2;
  }

  /* 3. Disarming must also drop the old expiration. */
  if (arm_relative(fd, 20) != 0) return 2;
  usleep(120000);
  int expired2 = ready_now(fd);
  if (disarm(fd) != 0) return 2;
  int disarmed_ready = ready_now(fd);
  count = 0;
  ssize_t disarmed_read = read(fd, &count, sizeof(count));
  printf("TFD-PROBE disarm ready-before=%d ready-after=%d read=%zd "
         "count=%llu\n", expired2, disarmed_ready, disarmed_read,
         (unsigned long long)count);
  if (expired2 != 1 || disarmed_ready != 0 ||
      (disarmed_read < 0 && errno != EAGAIN)) {
    failures |= 4;
  }

  /* 4. Reading the expired counter clears readiness (the baseline). */
  if (arm_relative(fd, 20) != 0) return 2;
  usleep(120000);
  int expired3 = ready_now(fd);
  count = 0;
  ssize_t drained = read(fd, &count, sizeof(count));
  int after_read = ready_now(fd);
  printf("TFD-PROBE read-drain ready-before=%d read=%zd count=%llu "
         "ready-after=%d\n", expired3, drained, (unsigned long long)count,
         after_read);
  if (expired3 != 1 || drained != 8 || after_read != 0) failures |= 8;

  close(fd);
  printf("TFD-PROBE RESULT=%s failures=%d\n",
         failures == 0 ? "PASS" : "FAIL", (int)failures);
  return failures == 0 ? 0 : 1;
}
