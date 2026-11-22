/* select/pselect6 probe over pipes and an invalid fd. */
#define _GNU_SOURCE
#include <errno.h>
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

    close(p[0]);
    close(p[1]);
    printf("SELECT-OK\n");
    return 0;
}
