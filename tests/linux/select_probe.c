/* select/pselect6 + large poll probe over pipes and an invalid fd. */
#define _GNU_SOURCE
#include <errno.h>
#include <poll.h>
#include <stdio.h>
#include <string.h>
#include <sys/select.h>
#include <unistd.h>

int main(void) {
    int p[2];
    if (pipe(p) != 0) {
        perror("pipe");
        return 2;
    }
    fd_set r, w;
    struct timeval tv;

    FD_ZERO(&r);
    FD_SET(p[0], &r);
    tv.tv_sec = 0;
    tv.tv_usec = 0;
    int n = select(p[0] + 1, &r, NULL, NULL, &tv);
    if (n != 0) {
        printf("SELECT-FAIL empty n=%d\n", n);
        return 3;
    }

    if (write(p[1], "x", 1) != 1) return 4;
    FD_ZERO(&r);
    FD_SET(p[0], &r);
    tv.tv_sec = 0;
    tv.tv_usec = 0;
    n = select(p[0] + 1, &r, NULL, NULL, &tv);
    if (n != 1 || !FD_ISSET(p[0], &r)) {
        printf("SELECT-FAIL readable n=%d\n", n);
        return 5;
    }
    char c;
    if (read(p[0], &c, 1) != 1 || c != 'x') return 6;

    FD_ZERO(&w);
    FD_SET(p[1], &w);
    tv.tv_sec = 0;
    tv.tv_usec = 0;
    n = select(p[1] + 1, NULL, &w, NULL, &tv);
    if (n != 1 || !FD_ISSET(p[1], &w)) {
        printf("SELECT-FAIL writable n=%d\n", n);
        return 7;
    }

    struct timespec ts = {0, 0};
    FD_ZERO(&r);
    FD_SET(p[0], &r);
    n = pselect(p[0] + 1, &r, NULL, NULL, &ts, NULL);
    if (n != 0) {
        printf("PSELECT-FAIL empty n=%d\n", n);
        return 8;
    }
    if (write(p[1], "y", 1) != 1) return 9;
    FD_ZERO(&r);
    FD_SET(p[0], &r);
    ts.tv_sec = 0;
    ts.tv_nsec = 0;
    n = pselect(p[0] + 1, &r, NULL, NULL, &ts, NULL);
    if (n != 1 || !FD_ISSET(p[0], &r)) {
        printf("PSELECT-FAIL ready n=%d\n", n);
        return 10;
    }
    if (read(p[0], &c, 1) != 1 || c != 'y') return 11;

    FD_ZERO(&r);
    FD_SET(1000, &r);
    tv.tv_sec = 0;
    tv.tv_usec = 0;
    errno = 0;
    n = select(1001, &r, NULL, NULL, &tv);
    if (n != -1 || errno != EBADF) {
        printf("SELECT-FAIL badfd n=%d errno=%d\n", n, errno);
        return 12;
    }

    // `poll` must accept as many descriptors as RLIMIT_NOFILE allows.  The old
    // kernel rejected nfds > 1024 with EINVAL even though its own fd hard limit
    // was 65536; Linux has no fixed poll cap.  1100 duplicates of the read end
    // is a count a large event loop can legitimately hold.
    {
        enum { POLL_N = 1100 };
        static struct pollfd pfds[POLL_N];
        for (int i = 0; i < POLL_N; i++) {
            pfds[i].fd = p[0];
            pfds[i].events = POLLIN;
            pfds[i].revents = 0;
        }
        errno = 0;
        n = poll(pfds, POLL_N, 0);
        if (n < 0) {
            printf("POLL-BIG-FAIL n=%d errno=%d %s\n", n, errno, strerror(errno));
            return 13;
        }
        if (n != 0) {
            printf("POLL-BIG-FAIL expected 0 ready, got %d\n", n);
            return 14;
        }
        if (write(p[1], "z", 1) != 1) return 15;
        for (int i = 0; i < POLL_N; i++)
            pfds[i].revents = 0;
        n = poll(pfds, POLL_N, 0);
        if (n != POLL_N) {
            printf("POLL-BIG-FAIL expected %d ready, got %d\n", POLL_N, n);
            return 16;
        }
        if (read(p[0], &c, 1) != 1 || c != 'z') return 17;
        printf("POLL-BIG-OK %d descriptors\n", POLL_N);
    }

    close(p[0]);
    close(p[1]);
    printf("SELECT-OK\n");
    return 0;
}
