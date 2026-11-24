/* FerrumOS TCP bulk-transfer probe (Linux ABI, static glibc).
 *
 * Measures one download and one upload over a real TCP connection through the
 * guest kernel's inet socket path.  It is deliberately a *stream* test: the
 * receive side reads in 32 KiB chunks and the send side writes in 16 KiB
 * chunks so a narrow advertised window or a one-segment send queue shows up
 * as a throughput loss rather than being masked by a tiny transfer.
 *
 * Usage: tcpbench <ip> <port> <bytes>
 * Prints:
 *   TCPBENCH-DOWN bytes=<n> ms=<n> kibps=<n>
 *   TCPBENCH-UP   bytes=<n> ms=<n> kibps=<n>
 * KiB/s is bytes per millisecond (ms resolution comes from CLOCK_MONOTONIC).
 *   TCPBENCH OK
 * Exit 0 only when both directions moved exactly <bytes>.
 */
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>

#define RBUF 32768
#define WBUF 16384

static long now_ms(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) {
        return 0;
    }
    return (long)ts.tv_sec * 1000L + ts.tv_nsec / 1000000L;
}

static int dial(const char *ip, int port) {
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (fd < 0) {
        perror("socket");
        return -1;
    }
    struct sockaddr_in sa;
    memset(&sa, 0, sizeof(sa));
    sa.sin_family = AF_INET;
    sa.sin_port = htons((unsigned short)port);
    if (inet_pton(AF_INET, ip, &sa.sin_addr) != 1) {
        printf("TCPBENCH-FAIL bad address\n");
        close(fd);
        return -1;
    }
    if (connect(fd, (struct sockaddr *)&sa, sizeof(sa)) != 0) {
        perror("connect");
        close(fd);
        return -1;
    }
    int one = 1;
    setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &one, sizeof(one));
    return fd;
}

/* Skip a response header and return the bytes of body already buffered in
 * `buf` (moved to the front).  Returns -1 when no header terminator was seen. */
static long strip_header(char *buf, long len) {
    for (long i = 0; i + 3 < len; i++) {
        if (buf[i] == '\r' && buf[i + 1] == '\n' && buf[i + 2] == '\r' &&
            buf[i + 3] == '\n') {
            long off = i + 4;
            long body = len - off;
            memmove(buf, buf + off, (size_t)body);
            return body;
        }
    }
    return -1;
}

static int download(const char *ip, int port, long want) {
    int fd = dial(ip, port);
    if (fd < 0) {
        return 1;
    }
    char req[256];
    int n = snprintf(req, sizeof(req),
                     "GET /big?bytes=%ld HTTP/1.0\r\n"
                     "Host: %s:%d\r\nConnection: close\r\n\r\n",
                     want, ip, port);
    if (send(fd, req, (size_t)n, 0) != n) {
        perror("send");
        close(fd);
        return 1;
    }
    static char buf[RBUF];
    long total = 0;
    long body = 0;
    int header_done = 0;
    long t0 = now_ms();
    for (;;) {
        ssize_t r = recv(fd, buf, sizeof(buf), 0);
        if (r < 0) {
            perror("recv");
            close(fd);
            return 1;
        }
        if (r == 0) {
            break;
        }
        total += (long)r;
        if (!header_done) {
            long b = strip_header(buf, total < RBUF ? total : RBUF);
            if (b >= 0) {
                header_done = 1;
                body += b;
            }
            continue;
        }
        body += (long)r;
    }
    long ms = now_ms() - t0;
    close(fd);
    if (ms <= 0) {
        ms = 1;
    }
    /* bytes per millisecond == KiB per second (1 KiB ~= 1000 B per ms). */
    long kibps = body / ms;
    printf("TCPBENCH-DOWN bytes=%ld ms=%ld kibps=%ld total=%ld\n", body, ms,
           kibps, total);
    if (body != want) {
        printf("TCPBENCH-FAIL download short body=%ld want=%ld\n", body, want);
        return 1;
    }
    return 0;
}

static int upload(const char *ip, int port, long want) {
    int fd = dial(ip, port);
    if (fd < 0) {
        return 1;
    }
    char req[256];
    int n = snprintf(req, sizeof(req),
                     "POST /sink?bytes=%ld HTTP/1.0\r\n"
                     "Host: %s:%d\r\nContent-Length: %ld\r\n"
                     "Connection: close\r\n\r\n",
                     want, ip, port, want);
    if (send(fd, req, (size_t)n, 0) != n) {
        perror("send");
        close(fd);
        return 1;
    }
    static char buf[WBUF];
    memset(buf, 0x5a, sizeof(buf));
    long sent = 0;
    long t0 = now_ms();
    while (sent < want) {
        long chunk = want - sent;
        if (chunk > (long)sizeof(buf)) {
            chunk = (long)sizeof(buf);
        }
        ssize_t w = send(fd, buf, (size_t)chunk, 0);
        if (w <= 0) {
            perror("send-body");
            close(fd);
            return 1;
        }
        sent += (long)w;
    }
    /* Half-close so the server knows the body ended, then read its summary. */
    shutdown(fd, SHUT_WR);
    char resp[256];
    long got = 0;
    for (;;) {
        ssize_t r = recv(fd, resp + got, sizeof(resp) - 1 - (size_t)got, 0);
        if (r <= 0) {
            break;
        }
        got += (long)r;
        if (got >= (long)sizeof(resp) - 1) {
            break;
        }
    }
    long ms = now_ms() - t0;
    close(fd);
    resp[got > 0 ? got : 0] = 0;
    if (ms <= 0) {
        ms = 1;
    }
    long kibps = sent / ms;
    printf("TCPBENCH-UP bytes=%ld ms=%ld kibps=%ld\n", sent, ms, kibps);
    if (sent != want) {
        printf("TCPBENCH-FAIL upload short sent=%ld want=%ld\n", sent, want);
        return 1;
    }
    if (!strstr(resp, "SINK-OK")) {
        printf("TCPBENCH-FAIL sink reply=%s\n", resp);
        return 1;
    }
    return 0;
}

int main(int argc, char **argv) {
    if (argc != 4) {
        printf("usage: tcpbench <ip> <port> <bytes>\n");
        return 2;
    }
    long want = atol(argv[3]);
    if (want <= 0) {
        printf("TCPBENCH-FAIL bad size\n");
        return 2;
    }
    int port = atoi(argv[2]);
    if (download(argv[1], port, want) != 0) {
        return 3;
    }
    if (upload(argv[1], port, want) != 0) {
        return 4;
    }
    printf("TCPBENCH OK\n");
    return 0;
}
