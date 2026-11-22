/* Linux poll/select socket readiness probe.
 *
 * Connects to the QEMU slirp gateway, waits for POLLOUT, sends an HTTP
 * request, waits for POLLIN, then verifies select reports the same readable
 * descriptor before recv.
 */
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <netinet/in.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/select.h>
#include <sys/socket.h>
#include <unistd.h>

int main(int argc, char **argv) {
    if (argc != 3) {
        printf("usage: socketpoll <ip> <port>\n");
        return 2;
    }
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (fd < 0) {
        perror("socket");
        return 3;
    }
    struct sockaddr_in sa;
    memset(&sa, 0, sizeof(sa));
    sa.sin_family = AF_INET;
    sa.sin_port = htons((unsigned short)atoi(argv[2]));
    if (inet_pton(AF_INET, argv[1], &sa.sin_addr) != 1) {
        printf("bad address\n");
        return 4;
    }
    if (connect(fd, (struct sockaddr *)&sa, sizeof(sa)) != 0) {
        perror("connect");
        return 5;
    }

    struct pollfd pfd;
    pfd.fd = fd;
    pfd.events = POLLOUT;
    pfd.revents = 0;
    int r = poll(&pfd, 1, 2000);
    printf("POLLOUT r=%d revents=%x\n", r, pfd.revents);
    if (r != 1 || !(pfd.revents & POLLOUT)) {
        printf("SOCKPOLL-FAIL POLLOUT\n");
        return 6;
    }

    const char *req = "GET / HTTP/1.0\r\nHost: 10.0.2.2\r\nConnection: close\r\n\r\n";
    if (send(fd, req, strlen(req), 0) <= 0) {
        perror("send");
        return 7;
    }

    pfd.events = POLLIN;
    pfd.revents = 0;
    r = 0;
    for (int i = 0; i < 50; i++) {
        r = poll(&pfd, 1, 200);
        if (r == 1 && (pfd.revents & POLLIN)) {
            break;
        }
    }
    printf("POLLIN r=%d revents=%x\n", r, pfd.revents);
    if (!(pfd.revents & POLLIN)) {
        printf("SOCKPOLL-FAIL POLLIN\n");
        return 8;
    }

    fd_set rs;
    struct timeval tv = {1, 0};
    FD_ZERO(&rs);
    FD_SET(fd, &rs);
    r = select(fd + 1, &rs, NULL, NULL, &tv);
    printf("SELECT r=%d isset=%d\n", r, FD_ISSET(fd, &rs) ? 1 : 0);
    if (r != 1 || !FD_ISSET(fd, &rs)) {
        printf("SOCKPOLL-FAIL SELECT\n");
        return 9;
    }

    char buf[512];
    ssize_t n = recv(fd, buf, sizeof(buf), 0);
    if (n <= 0) {
        printf("SOCKPOLL-FAIL recv %ld\n", (long)n);
        return 10;
    }
    printf("SOCKPOLL-OK n=%ld\n", (long)n);
    close(fd);
    return 0;
}
