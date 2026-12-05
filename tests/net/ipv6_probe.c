/* FerrumOS AF_INET6 probe (static glibc, Linux ABI).
 *
 * `loopback` exercises the Linux socket ABI over ::1:
 *   - socket(AF_INET6) / SO_DOMAIN / SO_TYPE / IPV6_V6ONLY
 *   - bind/getsockname with sockaddr_in6 (28 bytes), wildcard bind
 *   - TCP listen/accept/connect/send/recv/getpeername across fork
 *   - UDP bind/sendto/recvfrom with source address and port
 *   - honest failures: non-local bind is EADDRNOTAVAIL, non-local connect and
 *     a v4-mapped destination is attempted as IPv4 when IPV6_V6ONLY=0
 *
 * Every check prints one IPV6-PROBE-OK or IPV6-PROBE-FAIL line.  The final
 * line is IPV6-GUEST-OK failures=0 or IPV6-GUEST-FAIL failures=N.
 */
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <netinet/in.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

#define TCP_PORT 9270
#define UDP_PORT 9271
#define WILD_PORT 9272

static int fails;

static void ok(const char *what) {
    printf("IPV6-PROBE-OK %s\n", what);
    fflush(stdout);
}

static void bad(const char *what, int err) {
    printf("IPV6-PROBE-FAIL %s errno=%d (%s)\n", what, err, strerror(err));
    fflush(stdout);
    fails++;
}

static void check(int cond, const char *what) {
    if (cond) {
        ok(what);
    } else {
        bad(what, errno);
    }
}

static int send_all(int fd, const void *buf, size_t len) {
    const char *p = (const char *)buf;
    size_t off = 0;
    while (off < len) {
        ssize_t n = send(fd, p + off, len - off, 0);
        if (n <= 0) {
            return -1;
        }
        off += (size_t)n;
    }
    return 0;
}

static void fill_addr(struct sockaddr_in6 *sa, const char *text, unsigned port) {
    memset(sa, 0, sizeof(*sa));
    sa->sin6_family = AF_INET6;
    sa->sin6_port = htons((unsigned short)port);
    if (inet_pton(AF_INET6, text, &sa->sin6_addr) != 1) {
        printf("IPV6-PROBE-FAIL inet_pton %s\n", text);
        fails++;
    }
}

static int tcp_server(int listener, pid_t parent) {
    int rc = 0;
    struct sockaddr_in6 peer;
    socklen_t pl = sizeof(peer);
    int c = accept(listener, (struct sockaddr *)&peer, &pl);
    if (c < 0) {
        printf("IPV6-CHILD-FAIL accept errno=%d (%s)\n", errno, strerror(errno));
        return 2;
    }
    if (pl != sizeof(struct sockaddr_in6) || peer.sin6_family != AF_INET6 ||
        !IN6_IS_ADDR_LOOPBACK(&peer.sin6_addr) || ntohs(peer.sin6_port) == 0) {
        printf("IPV6-CHILD-FAIL accept-peer family=%d len=%u\n",
               peer.sin6_family, (unsigned)pl);
        rc++;
    }
    char buf[64];
    ssize_t n = recv(c, buf, sizeof(buf) - 1, 0);
    if (n != 8 || memcmp(buf, "v6-hello", 8) != 0) {
        printf("IPV6-CHILD-FAIL recv n=%zd errno=%d\n", n, errno);
        rc++;
    } else if (send_all(c, "v6-pong", 7) != 0) {
        printf("IPV6-CHILD-FAIL send errno=%d\n", errno);
        rc++;
    }
    close(c);
    (void)parent;
    return rc ? 2 : 0;
}

static int test_tcp(void) {
    int s = socket(AF_INET6, SOCK_STREAM, 0);
    errno = 0;
    check(s >= 0, "tcp6-socket");
    if (s < 0) {
        return -1;
    }

    int domain = -1, type = -1, v6only = -1;
    socklen_t dl = sizeof(domain), tl = sizeof(type), vl = sizeof(v6only);
    errno = 0;
    check(getsockopt(s, SOL_SOCKET, SO_DOMAIN, &domain, &dl) == 0 &&
              domain == AF_INET6,
          "tcp6-so-domain-af-inet6");
    errno = 0;
    check(getsockopt(s, SOL_SOCKET, SO_TYPE, &type, &tl) == 0 &&
              type == SOCK_STREAM,
          "tcp6-so-type-stream");
    /* Linux defaults IPV6_V6ONLY to 0 and allows both values.  This stack now
     * implements v4-mapped destinations when it is clear, so the default and
     * both setsockopt outcomes must match Linux rather than the old
     * v6-only-only stub. */
    errno = 0;
    check(getsockopt(s, IPPROTO_IPV6, IPV6_V6ONLY, &v6only, &vl) == 0 &&
              v6only == 0,
          "tcp6-ipv6-v6only-default-0");
    int one = 1, zero = 0;
    errno = 0;
    check(setsockopt(s, IPPROTO_IPV6, IPV6_V6ONLY, &one, sizeof(one)) == 0,
          "tcp6-set-v6only-1");
    errno = 0;
    check(setsockopt(s, IPPROTO_IPV6, IPV6_V6ONLY, &zero, sizeof(zero)) == 0,
          "tcp6-set-v6only-0");
    errno = 0;
    check(getsockopt(s, IPPROTO_IPV6, IPV6_V6ONLY, &v6only, &vl) == 0 &&
              v6only == 0,
          "tcp6-v6only-reads-back-0");

    struct sockaddr_in6 sa;
    fill_addr(&sa, "::1", TCP_PORT);
    errno = 0;
    check(bind(s, (struct sockaddr *)&sa, sizeof(sa)) == 0, "tcp6-bind-::1");

    struct sockaddr_in6 got;
    socklen_t gl = sizeof(got);
    errno = 0;
    check(getsockname(s, (struct sockaddr *)&got, &gl) == 0 &&
              gl == sizeof(got) && got.sin6_family == AF_INET6 &&
              ntohs(got.sin6_port) == TCP_PORT &&
              IN6_IS_ADDR_LOOPBACK(&got.sin6_addr) && got.sin6_scope_id == 0,
          "tcp6-getsockname");

    errno = 0;
    check(listen(s, 4) == 0, "tcp6-listen");

    pid_t pid = fork();
    if (pid < 0) {
        bad("tcp6-fork", errno);
        return -1;
    }
    if (pid == 0) {
        int rc = tcp_server(s, getppid());
        close(s);
        _exit(rc);
    }

    int c = socket(AF_INET6, SOCK_STREAM, 0);
    struct sockaddr_in6 dst;
    fill_addr(&dst, "::1", TCP_PORT);
    errno = 0;
    check(c >= 0 && connect(c, (struct sockaddr *)&dst, sizeof(dst)) == 0,
          "tcp6-connect");
    if (c >= 0) {
        struct sockaddr_in6 peer;
        socklen_t pl = sizeof(peer);
        errno = 0;
        check(getpeername(c, (struct sockaddr *)&peer, &pl) == 0 &&
                  peer.sin6_family == AF_INET6 &&
                  ntohs(peer.sin6_port) == TCP_PORT &&
                  IN6_IS_ADDR_LOOPBACK(&peer.sin6_addr),
              "tcp6-getpeername");
        errno = 0;
        check(send_all(c, "v6-hello", 8) == 0, "tcp6-send");
        char buf[64];
        ssize_t n = recv(c, buf, sizeof(buf) - 1, 0);
        errno = 0;
        check(n == 7 && memcmp(buf, "v6-pong", 7) == 0, "tcp6-recv");
        close(c);
    }

    int st = 0;
    if (waitpid(pid, &st, 0) < 0) {
        bad("tcp6-waitpid", errno);
    } else {
        check(WIFEXITED(st) && WEXITSTATUS(st) == 0, "tcp6-child-exit");
    }
    close(s);

    /* Wildcard :: bind is legal and reports the unspecified address. */
    int w = socket(AF_INET6, SOCK_STREAM, 0);
    struct sockaddr_in6 any;
    fill_addr(&any, "::", WILD_PORT);
    errno = 0;
    check(w >= 0 && bind(w, (struct sockaddr *)&any, sizeof(any)) == 0,
          "tcp6-bind-wildcard");
    if (w >= 0) {
        socklen_t wl = sizeof(got);
        errno = 0;
        check(getsockname(w, (struct sockaddr *)&got, &wl) == 0 &&
                  IN6_IS_ADDR_UNSPECIFIED(&got.sin6_addr) &&
                  ntohs(got.sin6_port) == WILD_PORT,
              "tcp6-wildcard-getsockname");
        close(w);
    }
    return 0;
}

static int test_udp(void) {
    int srv = socket(AF_INET6, SOCK_DGRAM, 0);
    int cli = socket(AF_INET6, SOCK_DGRAM, 0);
    struct sockaddr_in6 sa;
    fill_addr(&sa, "::1", UDP_PORT);
    errno = 0;
    check(srv >= 0 && cli >= 0 &&
              bind(srv, (struct sockaddr *)&sa, sizeof(sa)) == 0,
          "udp6-bind-server");

    struct sockaddr_in6 ca;
    fill_addr(&ca, "::1", 0);
    errno = 0;
    check(cli >= 0 && bind(cli, (struct sockaddr *)&ca, sizeof(ca)) == 0,
          "udp6-bind-client-ephemeral");
    struct sockaddr_in6 cgot;
    socklen_t cgl = sizeof(cgot);
    unsigned short cport = 0;
    if (cli >= 0) {
        errno = 0;
        check(getsockname(cli, (struct sockaddr *)&cgot, &cgl) == 0 &&
                  ntohs(cgot.sin6_port) != 0 &&
                  IN6_IS_ADDR_LOOPBACK(&cgot.sin6_addr),
              "udp6-client-getsockname");
        cport = ntohs(cgot.sin6_port);
    }

    errno = 0;
    check(cli >= 0 &&
              sendto(cli, "u6hello", 7, 0,
                     (struct sockaddr *)&sa, sizeof(sa)) == 7,
          "udp6-sendto");

    char buf[128];
    struct sockaddr_in6 from;
    socklen_t fl = sizeof(from);
    ssize_t n = srv >= 0
        ? recvfrom(srv, buf, sizeof(buf) - 1, 0,
                   (struct sockaddr *)&from, &fl)
        : -1;
    errno = 0;
    check(n == 7 && memcmp(buf, "u6hello", 7) == 0 &&
              fl == sizeof(from) && from.sin6_family == AF_INET6 &&
              IN6_IS_ADDR_LOOPBACK(&from.sin6_addr) &&
              ntohs(from.sin6_port) == cport,
          "udp6-recvfrom-source");

    if (n == 7) {
        errno = 0;
        check(sendto(srv, "u6reply", 7, 0,
                     (struct sockaddr *)&from, fl) == 7,
              "udp6-server-reply");
    } else {
        bad("udp6-server-reply", errno);
    }
    struct sockaddr_in6 rfrom;
    socklen_t rl = sizeof(rfrom);
    struct pollfd pfd = { .fd = cli, .events = POLLIN };
    errno = 0;
    check(cli >= 0 && poll(&pfd, 1, 1000) == 1 && (pfd.revents & POLLIN) != 0,
          "udp6-poll-readable");
    n = cli >= 0
        ? recvfrom(cli, buf, sizeof(buf) - 1, 0,
                   (struct sockaddr *)&rfrom, &rl)
        : -1;
    errno = 0;
    check(n == 7 && memcmp(buf, "u6reply", 7) == 0 &&
              ntohs(rfrom.sin6_port) == UDP_PORT &&
              IN6_IS_ADDR_LOOPBACK(&rfrom.sin6_addr),
          "udp6-recv-reply-source");

    if (srv >= 0) {
        close(srv);
    }
    if (cli >= 0) {
        close(cli);
    }
    return 0;
}

static int test_failures(void) {
    struct sockaddr_in6 sa;
    int s = socket(AF_INET6, SOCK_STREAM, 0);
    fill_addr(&sa, "2001:db8::1", 9300);
    errno = 0;
    check(s >= 0 && bind(s, (struct sockaddr *)&sa, sizeof(sa)) != 0 &&
              errno == EADDRNOTAVAIL,
          "bind-nonlocal-eaddrnotavail");
    if (s >= 0) {
        close(s);
    }

    s = socket(AF_INET6, SOCK_STREAM, 0);
    fill_addr(&sa, "2001:db8::1", 9300);
    errno = 0;
    /* With SLAAC + a default router the destination is routable, so the
     * honest failure is a timeout/RST from the path rather than ENETUNREACH.
     * Without a router (or with no global address) it is ENETUNREACH. */
    int cr = s >= 0 ? connect(s, (struct sockaddr *)&sa, sizeof(sa)) : -1;
    int ce = errno;
    check(cr != 0 && (ce == ENETUNREACH || ce == ETIMEDOUT ||
                      ce == ECONNREFUSED),
          "connect-nonlocal-enetunreach");
    if (s >= 0) {
        close(s);
    }

    /* A v4-mapped destination is accepted with IPV6_V6ONLY=0 (the default):
     * the connection is attempted as real IPv4, so a loopback port with no
     * listener is ECONNREFUSED rather than the old blanket ENETUNREACH. */
    s = socket(AF_INET6, SOCK_STREAM, 0);
    fill_addr(&sa, "::ffff:127.0.0.1", 9300);
    errno = 0;
    check(s >= 0 && connect(s, (struct sockaddr *)&sa, sizeof(sa)) != 0 &&
              errno == ECONNREFUSED,
          "connect-mapped-v4-loopback-refused");
    if (s >= 0) {
        close(s);
    }

    /* A short sockaddr must be rejected, not read out of bounds. */
    s = socket(AF_INET6, SOCK_STREAM, 0);
    fill_addr(&sa, "::1", 9301);
    errno = 0;
    check(s >= 0 && bind(s, (struct sockaddr *)&sa, 16) != 0 &&
              errno == EINVAL,
          "bind-short-sockaddr-einval");
    if (s >= 0) {
        close(s);
    }
    return 0;
}

/* External IPv6 TCP: connect to a host listener address supplied by the test
 * harness.  The address is outside the QEMU/slirp fec0::/64 prefix, so this
 * path necessarily leaves the guest through NDP -> router -> slirp's host
 * socket.  A successful echo proves the whole chain, not a loopback shortcut. */
static int test_external(const char *text, const char *port_text) {
    char *end = NULL;
    unsigned long port = strtoul(port_text, &end, 10);
    if (end == NULL || *end != '\0' || port == 0 || port > 65535) {
        printf("IPV6-PROBE-FAIL external-port\n");
        fails++;
        return -1;
    }
    struct sockaddr_in6 dst;
    fill_addr(&dst, text, (unsigned)port);
    int s = socket(AF_INET6, SOCK_STREAM, 0);
    errno = 0;
    check(s >= 0, "external-tcp6-socket");
    if (s < 0) {
        return -1;
    }
    errno = 0;
    check(connect(s, (struct sockaddr *)&dst, sizeof(dst)) == 0,
          "external-tcp6-connect");
    if (errno != 0) {
        close(s);
        return -1;
    }

    struct sockaddr_in6 local;
    socklen_t ll = sizeof(local);
    errno = 0;
    check(getsockname(s, (struct sockaddr *)&local, &ll) == 0 &&
              local.sin6_family == AF_INET6 && ntohs(local.sin6_port) != 0 &&
              !IN6_IS_ADDR_LOOPBACK(&local.sin6_addr) &&
              !IN6_IS_ADDR_UNSPECIFIED(&local.sin6_addr),
          "external-tcp6-getsockname-global");
    char lbuf[64];
    inet_ntop(AF_INET6, &local.sin6_addr, lbuf, sizeof(lbuf));
    printf("IPV6-PROBE-INFO external-source=%s\n", lbuf);

    errno = 0;
    check(send_all(s, "v6-ext-hello", 12) == 0, "external-tcp6-send");
    char buf[64];
    ssize_t n = recv(s, buf, sizeof(buf) - 1, 0);
    errno = 0;
    check(n == 9 && memcmp(buf, "v6-ext-ok", 9) == 0, "external-tcp6-recv");
    close(s);
    return 0;
}

int main(int argc, char **argv) {
    setvbuf(stdout, NULL, _IONBF, 0);
    if (argc == 2 && strcmp(argv[1], "loopback") == 0) {
        test_tcp();
        test_udp();
        test_failures();
        if (fails == 0) {
            printf("IPV6-GUEST-OK failures=0\n");
            return 0;
        }
        printf("IPV6-GUEST-FAIL failures=%d\n", fails);
        return 1;
    }
    if (argc == 4 && strcmp(argv[1], "external") == 0) {
        test_external(argv[2], argv[3]);
        if (fails == 0) {
            printf("IPV6-EXTERNAL-OK failures=0\n");
            return 0;
        }
        printf("IPV6-EXTERNAL-FAIL failures=%d\n", fails);
        return 1;
    }
    printf("usage: %s loopback | external <ipv6-address> <port>\n", argv[0]);
    return 2;
}
