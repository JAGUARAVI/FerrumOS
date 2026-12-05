/* FerrumOS network A/B probe (Linux ABI, static glibc).
 *
 * One binary, three numbers, so a before/after comparison is one boot per
 * kernel and no host-side timing is mixed in:
 *
 *   NETAB-SMALL {"n":200,"mean_ms":X,"p95_ms":Y,"bytes":...}
 *   NETAB-DOWN  {"bytes":N,"ms":M,"kibps":K}
 *   NETAB-UP    {"bytes":N,"ms":M,"kibps":K}
 *
 * SMALL issues `n` sequential 256-byte-response GETs on fresh connections
 * (connection setup + request + first-byte latency, which is what an
 * application doing request/response sees).  DOWN reads a 2 MiB body; UP
 * POSTs 2 MiB.  Everything goes through the guest kernel's inet socket path.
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

static long now_ms(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0)
        return 0;
    return (long)ts.tv_sec * 1000L + ts.tv_nsec / 1000000L;
}

static int dial(const char *ip, int port) {
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (fd < 0)
        return -1;
    struct sockaddr_in sa;
    memset(&sa, 0, sizeof(sa));
    sa.sin_family = AF_INET;
    sa.sin_port = htons((unsigned short)port);
    if (inet_pton(AF_INET, ip, &sa.sin_addr) != 1) {
        close(fd);
        return -1;
    }
    if (connect(fd, (struct sockaddr *)&sa, sizeof(sa)) != 0) {
        close(fd);
        return -1;
    }
    int one = 1;
    setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &one, sizeof(one));
    return fd;
}

static int read_all(int fd, unsigned char *buf, long want) {
    long got = 0;
    while (got < want) {
        ssize_t r = read(fd, buf + got, want - got);
        if (r <= 0)
            return -1;
        got += r;
    }
    return 0;
}

static int cmp_long(const void *a, const void *b) {
    long x = *(const long *)a, y = *(const long *)b;
    return (x > y) - (x < y);
}

static int do_small(const char *ip, int port, int n) {
    long *lat = malloc(sizeof(long) * (size_t)n);
    if (!lat)
        return 1;
    unsigned char buf[512];
    long total = 0;
    int ok = 0;
    for (int i = 0; i < n; i++) {
        long t0 = now_ms();
        int fd = dial(ip, port);
        if (fd < 0)
            break;
        char req[128];
        int rl = snprintf(req, sizeof(req),
                          "GET /small HTTP/1.0\r\nHost: bench\r\nConnection: close\r\n\r\n");
        if (write(fd, req, (size_t)rl) != rl) {
            close(fd);
            break;
        }
        long got = 0;
        for (;;) {
            ssize_t r = read(fd, buf, sizeof(buf));
            if (r <= 0)
                break;
            got += r;
        }
        close(fd);
        if (got < 200)
            break;
        lat[ok] = now_ms() - t0;
        total += lat[ok];
        ok++;
    }
    if (ok == 0) {
        free(lat);
        return 1;
    }
    qsort(lat, (size_t)ok, sizeof(long), cmp_long);
    long mean = total / ok;
    long p95 = lat[(ok * 95) / 100];
    if (p95 == 0)
        p95 = 1;
    if (mean == 0)
        mean = 1;
    printf("NETAB-SMALL {\"n\":%d,\"bytes\":256,\"mean_ms\":%ld,\"p95_ms\":%ld}\n",
           ok, mean, p95);
    free(lat);
    return 0;
}

static int do_down(const char *ip, int port, long kib) {
    int fd = dial(ip, port);
    if (fd < 0)
        return 1;
    char req[128];
    int rl = snprintf(req, sizeof(req),
                      "GET /big?bytes=%ld HTTP/1.0\r\nHost: bench\r\nConnection: close\r\n\r\n",
                      kib * 1024);
    if (write(fd, req, (size_t)rl) != rl) {
        close(fd);
        return 1;
    }
    static unsigned char buf[32768];
    long body = 0;
    int in_body = 0;
    long t0 = now_ms();
    for (;;) {
        ssize_t r = read(fd, buf, sizeof(buf));
        if (r <= 0)
            break;
        if (!in_body) {
            /* Find the end of the HTTP header once. */
            for (ssize_t i = 0; i + 3 < r; i++) {
                if (buf[i] == '\r' && buf[i + 1] == '\n' && buf[i + 2] == '\r' &&
                    buf[i + 3] == '\n') {
                    body += r - (i + 4);
                    in_body = 1;
                    break;
                }
            }
        } else {
            body += r;
        }
    }
    long ms = now_ms() - t0;
    close(fd);
    if (ms <= 0)
        ms = 1;
    if (body < kib * 1024) {
        printf("NETAB-DOWN-FAIL bytes=%ld\n", body);
        return 1;
    }
    printf("NETAB-DOWN {\"bytes\":%ld,\"ms\":%ld,\"kibps\":%ld}\n", body, ms,
           (kib * 1024) / ms);
    return 0;
}

static int do_up(const char *ip, int port, long kib) {
    int fd = dial(ip, port);
    if (fd < 0)
        return 1;
    long bytes = kib * 1024;
    char hdr[160];
    int hl = snprintf(hdr, sizeof(hdr),
                      "POST /sink HTTP/1.0\r\nHost: bench\r\nContent-Length: %ld\r\n"
                      "Connection: close\r\n\r\n", bytes);
    static unsigned char chunk[16384];
    memset(chunk, 0xA5, sizeof(chunk));
    long t0 = now_ms();
    if (write(fd, hdr, (size_t)hl) != hl) {
        close(fd);
        return 1;
    }
    long sent = 0;
    while (sent < bytes) {
        long n = bytes - sent;
        if (n > (long)sizeof(chunk))
            n = (long)sizeof(chunk);
        ssize_t w = write(fd, chunk, (size_t)n);
        if (w <= 0)
            break;
        sent += w;
    }
    /* Drain the one-line response so the close is orderly. */
    static unsigned char buf[512];
    while (read(fd, buf, sizeof(buf)) > 0) {
    }
    long ms = now_ms() - t0;
    close(fd);
    if (ms <= 0)
        ms = 1;
    if (sent < bytes) {
        printf("NETAB-UP-FAIL bytes=%ld\n", sent);
        return 1;
    }
    printf("NETAB-UP {\"bytes\":%ld,\"ms\":%ld,\"kibps\":%ld}\n", sent, ms, bytes / ms);
    return 0;
}

int main(int argc, char **argv) {
    if (argc < 5) {
        fprintf(stderr, "usage: netab <ip> <port> <small_n> <large_kib>\n");
        return 2;
    }
    if (do_small(argv[1], atoi(argv[2]), atoi(argv[3])) != 0) {
        puts("NETAB-SMALL-FAIL");
        return 1;
    }
    if (do_down(argv[1], atoi(argv[2]), atol(argv[4])) != 0)
        return 1;
    if (do_up(argv[1], atoi(argv[2]), atol(argv[4])) != 0)
        return 1;
    puts("NETAB OK");
    return 0;
}
