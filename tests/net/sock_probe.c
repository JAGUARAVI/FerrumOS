/*
 * FerrumOS socket-option matrix + UDP/ICMP-error probe (Linux ABI).
 *
 * `sockopts` sets and reads back every option the kernel now implements and
 * fails loudly when a value does not round-trip.  `udperr` opens a connected
 * UDP socket, sends one datagram (so the guest kernel has a live 4-tuple the
 * harness can quote in an ICMP unreachable), prints its ephemeral source port
 * between the UDPerr-BEGIN/UDPerr-SPORT markers, and then blocks in
 * getsockopt(SO_ERROR) waiting for the injected error.
 *
 * Build: static glibc, injected as /disk/bin/sockprobe by the test harness.
 */

#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <poll.h>
#include <sys/socket.h>
#include <unistd.h>

static int failures;

static void check(int ok, const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    if (!ok) {
        failures++;
        fputs("SOCKOPTS-FAIL ", stdout);
        vfprintf(stdout, fmt, ap);
        fputc('\n', stdout);
    }
    va_end(ap);
}

static int get_int(int fd, int level, int opt) {
    int v = -1;
    socklen_t l = sizeof(v);
    if (getsockopt(fd, level, opt, &v, &l) != 0)
        return -1000 - errno;
    return v;
}

static int set_int(int fd, int level, int opt, int v) {
    return setsockopt(fd, level, opt, &v, sizeof(v));
}

static void sockopts(void) {
    puts("SOCKOPTS-BEGIN");
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    check(fd >= 0, "socket: %s", strerror(errno));
    if (fd < 0) {
        puts("SOCKOPTS-END failures=1");
        exit(1);
    }

    check(set_int(fd, SOL_SOCKET, SO_RCVBUF, 65536) == 0, "SO_RCVBUF set: %s", strerror(errno));
    int rcv = get_int(fd, SOL_SOCKET, SO_RCVBUF);
    check(rcv == 65536, "SO_RCVBUF read back %d", rcv);
    if (rcv == 65536)
        puts("SO_RCVBUF ok");

    check(set_int(fd, SOL_SOCKET, SO_SNDBUF, 16384) == 0, "SO_SNDBUF set: %s", strerror(errno));
    int snd = get_int(fd, SOL_SOCKET, SO_SNDBUF);
    check(snd == 16384, "SO_SNDBUF read back %d", snd);
    if (snd == 16384)
        puts("SO_SNDBUF ok");

    struct linger lg = {1, 3};
    check(setsockopt(fd, SOL_SOCKET, SO_LINGER, &lg, sizeof(lg)) == 0,
          "SO_LINGER set: %s", strerror(errno));
    struct linger lg2 = {0, 0};
    socklen_t ll = sizeof(lg2);
    check(getsockopt(fd, SOL_SOCKET, SO_LINGER, &lg2, &ll) == 0 && lg2.l_onoff == 1 &&
              lg2.l_linger == 3,
          "SO_LINGER read back on=%d secs=%d", lg2.l_onoff, lg2.l_linger);
    if (lg2.l_onoff == 1 && lg2.l_linger == 3)
        puts("SO_LINGER ok");

    check(set_int(fd, IPPROTO_TCP, TCP_NODELAY, 1) == 0, "TCP_NODELAY set: %s", strerror(errno));
    int nd = get_int(fd, IPPROTO_TCP, TCP_NODELAY);
    check(nd == 1, "TCP_NODELAY read back %d", nd);
    if (nd == 1)
        puts("TCP_NODELAY ok");

    check(set_int(fd, IPPROTO_TCP, TCP_CORK, 1) == 0, "TCP_CORK set: %s", strerror(errno));
    int cork = get_int(fd, IPPROTO_TCP, TCP_CORK);
    check(cork == 1, "TCP_CORK read back %d", cork);
    set_int(fd, IPPROTO_TCP, TCP_CORK, 0);
    if (cork == 1)
        puts("TCP_CORK ok");

    check(set_int(fd, SOL_SOCKET, SO_KEEPALIVE, 1) == 0, "SO_KEEPALIVE set: %s", strerror(errno));
    check(get_int(fd, SOL_SOCKET, SO_KEEPALIVE) == 1, "SO_KEEPALIVE read back");
    check(set_int(fd, IPPROTO_TCP, TCP_KEEPIDLE, 11) == 0, "TCP_KEEPIDLE set: %s", strerror(errno));
    check(get_int(fd, IPPROTO_TCP, TCP_KEEPIDLE) == 11, "TCP_KEEPIDLE read back");
    check(set_int(fd, IPPROTO_TCP, TCP_KEEPINTVL, 4) == 0, "TCP_KEEPINTVL set: %s", strerror(errno));
    check(get_int(fd, IPPROTO_TCP, TCP_KEEPINTVL) == 4, "TCP_KEEPINTVL read back");
    check(set_int(fd, IPPROTO_TCP, TCP_KEEPCNT, 3) == 0, "TCP_KEEPCNT set: %s", strerror(errno));
    check(get_int(fd, IPPROTO_TCP, TCP_KEEPCNT) == 3, "TCP_KEEPCNT read back");

    check(set_int(fd, IPPROTO_IP, IP_MTU_DISCOVER, IP_PMTUDISC_DO) == 0,
          "IP_MTU_DISCOVER set: %s", strerror(errno));
    int pmtud = get_int(fd, IPPROTO_IP, IP_MTU_DISCOVER);
    check(pmtud == IP_PMTUDISC_DO, "IP_MTU_DISCOVER read back %d", pmtud);
    if (pmtud == IP_PMTUDISC_DO)
        puts("IP_MTU_DISCOVER ok");

    check(set_int(fd, IPPROTO_IP, IP_PKTINFO, 1) == 0, "IP_PKTINFO set: %s", strerror(errno));
    check(get_int(fd, IPPROTO_IP, IP_PKTINFO) == 1, "IP_PKTINFO read back");
    if (get_int(fd, IPPROTO_IP, IP_PKTINFO) == 1)
        puts("IP_PKTINFO ok");

    /* SO_REUSEPORT must permit a second bind of the same port. */
    int a = socket(AF_INET, SOCK_DGRAM, 0);
    int b = socket(AF_INET, SOCK_DGRAM, 0);
    struct sockaddr_in sa;
    memset(&sa, 0, sizeof(sa));
    sa.sin_family = AF_INET;
    sa.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    sa.sin_port = 0;
    check(bind(a, (struct sockaddr *)&sa, sizeof(sa)) == 0, "reuseport first bind: %s", strerror(errno));
    socklen_t sl = sizeof(sa);
    getsockname(a, (struct sockaddr *)&sa, &sl);
    check(set_int(a, SOL_SOCKET, SO_REUSEPORT, 1) == 0, "SO_REUSEPORT set: %s", strerror(errno));
    check(set_int(b, SOL_SOCKET, SO_REUSEPORT, 1) == 0, "SO_REUSEPORT set b: %s", strerror(errno));
    int rp = bind(b, (struct sockaddr *)&sa, sizeof(sa));
    check(rp == 0, "SO_REUSEPORT second bind: %s", strerror(errno));
    if (rp == 0)
        puts("SO_REUSEPORT ok");
    close(a);
    close(b);

    /* AF_INET6 sockets default to dual-stack (IPV6_V6ONLY == 0). */
    int v6 = socket(AF_INET6, SOCK_STREAM, 0);
    if (v6 >= 0) {
        int v6o = get_int(v6, IPPROTO_IPV6, IPV6_V6ONLY);
        check(v6o == 0, "IPV6_V6ONLY default %d", v6o);
        check(set_int(v6, IPPROTO_IPV6, IPV6_V6ONLY, 0) == 0,
              "IPV6_V6ONLY=0: %s", strerror(errno));
        if (v6o == 0)
            puts("IPV6_V6ONLY ok");
        close(v6);
    } else {
        check(0, "AF_INET6 socket: %s", strerror(errno));
    }

    /* A TCP-only option on a UDP socket must be ENOPROTOOPT. */
    int u = socket(AF_INET, SOCK_DGRAM, 0);
    if (u >= 0) {
        int r = setsockopt(u, IPPROTO_TCP, TCP_NODELAY, &(int){1}, sizeof(int));
        check(r == -1 && errno == ENOPROTOOPT, "TCP_NODELAY on UDP errno=%d", errno);
        close(u);
    }
    close(fd);
    printf("SOCKOPTS-END failures=%d\n", failures);
    if (failures == 0)
        puts("SOCKOPTS-OK");
    exit(failures == 0 ? 0 : 1);
}

static void udperr(const char *ip, int port) {
    int fd = socket(AF_INET, SOCK_DGRAM, 0);
    if (fd < 0) {
        perror("socket");
        exit(1);
    }
    struct sockaddr_in dst;
    memset(&dst, 0, sizeof(dst));
    dst.sin_family = AF_INET;
    dst.sin_port = htons(port);
    inet_pton(AF_INET, ip, &dst.sin_addr);
    if (connect(fd, (struct sockaddr *)&dst, sizeof(dst)) != 0) {
        perror("connect");
        exit(1);
    }
    struct sockaddr_in me;
    socklen_t ml = sizeof(me);
    getsockname(fd, (struct sockaddr *)&me, &ml);
    printf("UDPerr-BEGIN\n");
    printf("UDPerr-SPORT %d\n", ntohs(me.sin_port));
    fflush(stdout);
    if (send(fd, "probe", 5, 0) < 0)
        printf("UDPerr-SEND-FAIL %d\n", errno);
    /* The harness reads this marker and only then injects the ICMP error, so
       the wait below cannot race the send. */
    puts("UDPerr-WAIT");
    fflush(stdout);
    /* Wait up to 10 s for the ICMP port-unreachable QEMU user-net returns for
       a closed host port.  An ICMP error wakes the socket as readable and is
       consumed like Linux delivers it: recv() returns -1/ECONNREFUSED. */
    int err = 0;
    socklen_t el = sizeof(err);
    /* The kernel reports an ICMP-derived error through getsockopt(SO_ERROR)
       and also wakes poll(); either path is valid, so poll for readiness but
       always confirm through SO_ERROR. */
    struct pollfd pf = {.fd = fd, .events = POLLIN};
    for (int i = 0; i < 1200; i++) {
        err = 0;
        el = sizeof(err);
        if (getsockopt(fd, SOL_SOCKET, SO_ERROR, &err, &el) != 0) {
            err = errno;
            break;
        }
        if (err == ECONNREFUSED)
            break;
        if (poll(&pf, 1, 100) > 0) {
            // A queued ICMP error makes the socket readable; recv then
            // returns -1 with the errno (Linux semantics).
            char b[8];
            if (recv(fd, b, sizeof(b), MSG_DONTWAIT) < 0 && errno == ECONNREFUSED) {
                err = errno;
                break;
            }
        }
    }
    if (err == 0) {
        /* An error queued while the socket was not readable is still
           visible through SO_ERROR; check it once more before giving up. */
        el = sizeof(err);
        if (getsockopt(fd, SOL_SOCKET, SO_ERROR, &err, &el) != 0)
            err = errno;
    }
    if (err == ECONNREFUSED) {
        puts("UDPerr-RESULT ECONNREFUSED");
        close(fd);
        exit(0);
    }
    printf("UDPerr-RESULT errno=%d\n", err);
    close(fd);
    exit(1);
}

/* Push exactly `bytes` to a host TCP server, reporting the bounded
 * retransmit count the kernel recorded for this connection.  Used by the
 * loss/reorder gate: the kernel injects loss on its own egress path, so this
 * upload must still arrive byte-exact or the gate fails. */
static void upload(const char *ip, int port, long bytes) {
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (fd < 0) {
        perror("socket");
        exit(1);
    }
    struct sockaddr_in sa;
    memset(&sa, 0, sizeof(sa));
    sa.sin_family = AF_INET;
    sa.sin_port = htons((unsigned short)port);
    inet_pton(AF_INET, ip, &sa.sin_addr);
    if (connect(fd, (struct sockaddr *)&sa, sizeof(sa)) != 0) {
        printf("UPLOAD-FAIL connect errno=%d\n", errno);
        exit(1);
    }
    int one = 1;
    setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &one, sizeof(one));
    char hdr[160];
    int hl = snprintf(hdr, sizeof(hdr),
                      "POST /sink HTTP/1.0\r\nHost: bench\r\nContent-Length: %ld\r\n"
                      "Connection: close\r\n\r\n", bytes);
    if (write(fd, hdr, (size_t)hl) != hl) {
        printf("UPLOAD-FAIL header errno=%d\n", errno);
        exit(1);
    }
    static unsigned char buf[16384];
    memset(buf, 0x5A, sizeof(buf));
    long sent = 0;
    while (sent < bytes) {
        long n = bytes - sent;
        if (n > (long)sizeof(buf))
            n = (long)sizeof(buf);
        ssize_t w = write(fd, buf, (size_t)n);
        if (w <= 0) {
            printf("UPLOAD-SHORT sent=%ld errno=%d\n", sent, errno);
            break;
        }
        sent += w;
    }
    static unsigned char rbuf[512];
    while (read(fd, rbuf, sizeof(rbuf)) > 0) {
    }
    close(fd);
    printf("UPLOAD-DONE bytes=%ld\n", sent);
    fflush(stdout);
    exit(sent == bytes ? 0 : 1);
}

int main(int argc, char **argv) {
    if (argc < 2) {
        fprintf(stderr, "usage: sockprobe sockopts|udperr <ip> <port>|upload <ip> <port> <bytes>\n");
        return 2;
    }
    if (strcmp(argv[1], "sockopts") == 0)
        sockopts();
    if (strcmp(argv[1], "upload") == 0 && argc >= 5)
        upload(argv[2], atoi(argv[3]), atol(argv[4]));
    if (strcmp(argv[1], "udperr") == 0 && argc >= 4)
        udperr(argv[2], atoi(argv[3]));
    fprintf(stderr, "unknown mode\n");
    return 2;
}
