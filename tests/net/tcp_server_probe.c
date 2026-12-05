/* FerrumOS AF_INET server-socket probe (static glibc, Linux ABI).
 *
 * Modes:
 *   server <port> <connections>
 *       Bind 0.0.0.0:<port>, listen(8), and answer HTTP/1.1 requests until
 *       <connections> TCP connections have been served.  Used by the QEMU
 *       slirp hostfwd test so the host can connect to the guest server.
 *
 *   loopback
 *       Guest-internal end-to-end test: creates two TCP listeners on
 *       different ports and a bound UDP socket, then forks.  The child acts
 *       as the server process (accept/recv/sendto); the parent acts as the
 *       client process (connect/send/recvfrom).  Covers bind conflicts,
 *       EADDRINUSE, SO_ACCEPTCONN, accept4 CLOEXEC/NONBLOCK, EAGAIN, poll
 *       readiness, multiple listeners, ephemeral port skipping, shutdown and
 *       listener close teardown.
 */
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/select.h>
#include <sys/socket.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

#define TCP1_PORT 9090
#define TCP2_PORT 9092
#define UDP_PORT  9091
#define TCPCLOSE_PORT 9093

#ifndef SO_REUSEPORT
#define SO_REUSEPORT 15
#endif

#define BODY_OK  "FERRUM-TCP-OK\n"
#define BODY_404 "FERRUM-404\n"

static int fails;

static void ok(const char *what) {
    printf("TCP-PROBE-OK %s\n", what);
    fflush(stdout);
}

static void bad(const char *what, int err) {
    printf("TCP-PROBE-FAIL %s errno=%d (%s)\n", what, err, strerror(err));
    fflush(stdout);
    fails++;
}

static void check(int cond, const char *what) {
    if (!cond) {
        bad(what, errno);
    } else {
        ok(what);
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

static int set_nonblock(int fd, int on) {
    int fl = fcntl(fd, F_GETFL, 0);
    if (fl < 0) {
        return -1;
    }
    if (on) {
        fl |= O_NONBLOCK;
    } else {
        fl &= ~O_NONBLOCK;
    }
    return fcntl(fd, F_SETFL, fl);
}

/* Read until the end of the HTTP header block.  Returns header bytes, 0 on
 * clean EOF before any byte, -1 on timeout, -2 on error. */
static int read_headers(int fd, char *buf, size_t cap, int timeout_ms) {
    size_t used = 0;
    while (used + 1 < cap) {
        struct pollfd pfd = { .fd = fd, .events = POLLIN };
        int pr = poll(&pfd, 1, timeout_ms);
        if (pr == 0) {
            return used == 0 ? -1 : -1;
        }
        if (pr < 0) {
            if (errno == EINTR) {
                continue;
            }
            return -2;
        }
        ssize_t n = recv(fd, buf + used, cap - 1 - used, 0);
        if (n == 0) {
            return (int)used;
        }
        if (n < 0) {
            if (errno == EINTR) {
                continue;
            }
            return -2;
        }
        used += (size_t)n;
        buf[used] = 0;
        if (strstr(buf, "\r\n\r\n") != NULL) {
            return (int)used;
        }
    }
    return (int)used;
}

static int header_connection_close(const char *buf, int *http11) {
    const char *line = strstr(buf, "\r\n");
    *http11 = line && strstr(buf, "HTTP/1.1") != NULL;
    /* Compare header names case-insensitively enough for curl/python. */
    for (const char *p = buf; (p = strstr(p, "\r\n")) != NULL; p += 2) {
        const char *h = p + 2;
        if (strncasecmp(h, "Connection:", 11) == 0) {
            h += 11;
            while (*h == ' ') {
                h++;
            }
            if (strncasecmp(h, "close", 5) == 0) {
                return 1;
            }
            if (strncasecmp(h, "keep-alive", 10) == 0) {
                return 0;
            }
        }
    }
    return !*http11;
}

static int serve_http_conn(int fd, int id) {
    char req[2048];
    int served = 0;
    for (int iter = 0; iter < 8; iter++) {
        int n = read_headers(fd, req, sizeof(req), 30000);
        if (n <= 0) {
            break;
        }
        char method[16] = {0}, path[512] = {0}, ver[16] = {0};
        if (sscanf(req, "%15s %511s %15s", method, path, ver) != 3) {
            break;
        }
        int http11 = 0;
        int close_after = header_connection_close(req, &http11);
        int missing = strcmp(path, "/") != 0;
        const char *body = missing ? BODY_404 : BODY_OK;
        const char *status = missing ? "404 Not Found" : "200 OK";
        char resp[512];
        int rlen = snprintf(resp, sizeof(resp),
                            "HTTP/1.1 %s\r\n"
                            "Content-Length: %u\r\n"
                            "Content-Type: text/plain\r\n"
                            "Connection: %s\r\n"
                            "\r\n"
                            "%s",
                            status, (unsigned)strlen(body),
                            close_after ? "close" : "keep-alive", body);
        if (rlen < 0 || (size_t)rlen >= sizeof(resp)) {
            break;
        }
        printf("TCPD-REQ %d %s %s %s\n", id, method, path,
               close_after ? "close" : "keep-alive");
        fflush(stdout);
        if (send_all(fd, resp, (size_t)rlen) != 0) {
            break;
        }
        served++;
        if (close_after) {
            break;
        }
    }
    return served;
}

static int http_server(int port, int want_conns) {
    int s = socket(AF_INET, SOCK_STREAM, 0);
    if (s < 0) {
        printf("TCPD-FAIL socket errno=%d\n", errno);
        return 1;
    }
    int one = 1;
    if (setsockopt(s, SOL_SOCKET, SO_REUSEADDR, &one, sizeof(one)) != 0) {
        printf("TCPD-FAIL setsockopt REUSEADDR errno=%d\n", errno);
        return 1;
    }
#ifndef SO_REUSEPORT
#define SO_REUSEPORT 15
#endif
    (void)setsockopt(s, SOL_SOCKET, SO_REUSEPORT, &one, sizeof(one));

    struct sockaddr_in sa;
    memset(&sa, 0, sizeof(sa));
    sa.sin_family = AF_INET;
    sa.sin_addr.s_addr = htonl(INADDR_ANY);
    sa.sin_port = htons((unsigned short)port);
    if (bind(s, (struct sockaddr *)&sa, sizeof(sa)) != 0) {
        printf("TCPD-FAIL bind errno=%d\n", errno);
        return 1;
    }
    struct sockaddr_in got;
    socklen_t gl = sizeof(got);
    if (getsockname(s, (struct sockaddr *)&got, &gl) != 0 ||
        ntohs(got.sin_port) != port) {
        printf("TCPD-FAIL getsockname errno=%d\n", errno);
        return 1;
    }
    if (listen(s, 8) != 0) {
        printf("TCPD-FAIL listen errno=%d\n", errno);
        return 1;
    }
    int acc = 0;
    socklen_t al = sizeof(acc);
    if (getsockopt(s, SOL_SOCKET, SO_ACCEPTCONN, &acc, &al) != 0 || acc != 1) {
        printf("TCPD-FAIL SO_ACCEPTCONN=%d errno=%d\n", acc, errno);
        return 1;
    }
#ifdef TCP_NODELAY
    int nd = 1;
    (void)setsockopt(s, IPPROTO_TCP, TCP_NODELAY, &nd, sizeof(nd));
#endif
    printf("TCPD-READY port=%d listeners=%d\n", port, want_conns);
    fflush(stdout);

    int served = 0;
    for (int i = 0; i < want_conns; i++) {
        struct sockaddr_in peer;
        socklen_t pl = sizeof(peer);
        int c = accept(s, (struct sockaddr *)&peer, &pl);
        if (c < 0) {
            if (errno == EINTR) {
                i--;
                continue;
            }
            printf("TCPD-FAIL accept %d errno=%d (%s)\n", i, errno, strerror(errno));
            break;
        }
        char ip[32];
        inet_ntop(AF_INET, &peer.sin_addr, ip, sizeof(ip));
        printf("TCPD-CONN %d %s:%u\n", i, ip, (unsigned)ntohs(peer.sin_port));
        fflush(stdout);
        served += serve_http_conn(c, i);
        close(c);
    }
    close(s);
    printf("TCPD-DONE conns=%d requests=%d\n", want_conns, served);
    fflush(stdout);
    return 0;
}

static int udp_echo_once(int fd, int expect_len) {
    char buf[256];
    struct sockaddr_in from;
    socklen_t fl = sizeof(from);
    int n = (int)recvfrom(fd, buf, sizeof(buf) - 1, 0,
                          (struct sockaddr *)&from, &fl);
    if (n != expect_len || memcmp(buf, "uhello", 6) != 0) {
        printf("TCP-PROBE-FAIL udp recv n=%d errno=%d\n", n, errno);
        return -1;
    }
    buf[n] = 0;
    char back[64];
    int blen = snprintf(back, sizeof(back), "uecho:%s", buf);
    if (sendto(fd, back, (size_t)blen, 0,
               (struct sockaddr *)&from, fl) != blen) {
        printf("TCP-PROBE-FAIL udp sendto errno=%d\n", errno);
        return -1;
    }
    return 0;
}

static int child_server(int l1, int l2, int u) {
    int rc = 0;
    for (int i = 0; i < 3; i++) {
        struct sockaddr_in peer;
        socklen_t pl = sizeof(peer);
        int c = accept(l1, (struct sockaddr *)&peer, &pl);
        if (c < 0) {
            printf("TCP-CHILD-FAIL accept %d errno=%d\n", i, errno);
            return 2;
        }
        if (ntohs(peer.sin_port) == 0) {
            rc++;
        }
        char msg[64];
        int n = (int)recv(c, msg, sizeof(msg) - 1, 0);
        if (n <= 0) {
            printf("TCP-CHILD-FAIL recv %d n=%d errno=%d\n", i, n, errno);
            rc++;
        } else {
            msg[n] = 0;
            char reply[64];
            int rl = snprintf(reply, sizeof(reply), "pong:%s", msg);
            if (send_all(c, reply, (size_t)rl) != 0) {
                printf("TCP-CHILD-FAIL send %d errno=%d\n", i, errno);
                rc++;
            }
        }
        close(c);
    }
    /* Second listener on a different port. */
    struct sockaddr_in peer2;
    socklen_t p2l = sizeof(peer2);
    int c2 = accept(l2, (struct sockaddr *)&peer2, &p2l);
    if (c2 < 0) {
        printf("TCP-CHILD-FAIL accept2 errno=%d\n", errno);
        rc++;
    } else {
        char msg[32];
        int n = (int)recv(c2, msg, sizeof(msg) - 1, 0);
        if (n <= 0) {
            printf("TCP-CHILD-FAIL recv2 n=%d errno=%d\n", n, errno);
            rc++;
        } else {
            msg[n] = 0;
            char reply[32];
            int rl = snprintf(reply, sizeof(reply), "two:%s", msg);
            if (send_all(c2, reply, (size_t)rl) != 0) {
                printf("TCP-CHILD-FAIL send2 errno=%d\n", errno);
                rc++;
            }
        }
        close(c2);
    }
    if (udp_echo_once(u, 6) != 0) {
        rc++;
    }
    printf("TCP-CHILD-OK rc=%d\n", rc);
    fflush(stdout);
    return rc ? 2 : 0;
}

static int connect_to(int port) {
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (fd < 0) {
        return -1;
    }
    struct sockaddr_in sa;
    memset(&sa, 0, sizeof(sa));
    sa.sin_family = AF_INET;
    sa.sin_port = htons((unsigned short)port);
    sa.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    if (connect(fd, (struct sockaddr *)&sa, sizeof(sa)) != 0) {
        int e = errno;
        close(fd);
        errno = e;
        return -1;
    }
    return fd;
}

static int loopback_test(void) {
    int l1 = -1, l2 = -1, u = -1;
    int client0 = -1, child0 = -1;
    int br;
    char buf[256];

    l1 = socket(AF_INET, SOCK_STREAM, 0);
    check(l1 >= 0, "tcp1-socket");

    struct sockaddr_in sa;
    memset(&sa, 0, sizeof(sa));
    sa.sin_family = AF_INET;
    sa.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    sa.sin_port = htons(TCP1_PORT);
    errno = 0;
    check(bind(l1, (struct sockaddr *)&sa, sizeof(sa)) == 0, "tcp1-bind");

    struct sockaddr_in got;
    socklen_t gl = sizeof(got);
    errno = 0;
    check(getsockname(l1, (struct sockaddr *)&got, &gl) == 0 &&
              ntohs(got.sin_port) == TCP1_PORT &&
              got.sin_addr.s_addr == htonl(INADDR_LOOPBACK),
          "tcp1-getsockname");

    errno = 0;
    check(listen(l1, 8) == 0, "tcp1-listen");
    int acc = 0;
    socklen_t al = sizeof(acc);
    errno = 0;
    check(getsockopt(l1, SOL_SOCKET, SO_ACCEPTCONN, &acc, &al) == 0 && acc == 1,
          "tcp1-acceptconn");

    /* SO_REUSEADDR / SO_REUSEPORT are stored; unknown options are rejected
     * with ENOPROTOOPT rather than silently accepted. */
    int os = socket(AF_INET, SOCK_STREAM, 0);
    int one = 1, oval = 0;
    socklen_t ol = sizeof(oval);
    errno = 0;
    check(os >= 0 &&
              setsockopt(os, SOL_SOCKET, SO_REUSEADDR, &one, sizeof(one)) == 0 &&
              getsockopt(os, SOL_SOCKET, SO_REUSEADDR, &oval, &ol) == 0 &&
              oval == 1,
          "so-reuseaddr");
    oval = 0;
    ol = sizeof(oval);
    errno = 0;
    check(setsockopt(os, SOL_SOCKET, SO_REUSEPORT, &one, sizeof(one)) == 0 &&
              getsockopt(os, SOL_SOCKET, SO_REUSEPORT, &oval, &ol) == 0 &&
              oval == 1,
          "so-reuseport");
    close(os);
    int uo = socket(AF_INET, SOCK_STREAM, 0);
    int dummy = 0;
    socklen_t dl = sizeof(dummy);
    errno = 0;
    int uor = setsockopt(uo, SOL_SOCKET, 0x7777, &one, sizeof(one));
    check(uor != 0 && errno == ENOPROTOOPT, "unsupported-setsockopt-enoprotoopt");
    errno = 0;
    int ugr = getsockopt(uo, SOL_SOCKET, 0x7777, &dummy, &dl);
    check(ugr != 0 && errno == ENOPROTOOPT, "unsupported-getsockopt-enoprotoopt");
    close(uo);

    /* SO_REUSEPORT: Linux lets a second socket join the same port group, so
     * the second bind must succeed.  A plain bind without REUSEPORT is still
     * EADDRINUSE (checked further down). */
    int rp1 = socket(AF_INET, SOCK_STREAM, 0);
    int rp2 = socket(AF_INET, SOCK_STREAM, 0);
    memset(&sa, 0, sizeof(sa));
    sa.sin_family = AF_INET;
    sa.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    sa.sin_port = htons(9100);
    errno = 0;
    check(rp1 >= 0 && rp2 >= 0 &&
              setsockopt(rp1, SOL_SOCKET, SO_REUSEPORT, &one, sizeof(one)) == 0 &&
              setsockopt(rp2, SOL_SOCKET, SO_REUSEPORT, &one, sizeof(one)) == 0 &&
              bind(rp1, (struct sockaddr *)&sa, sizeof(sa)) == 0,
          "reuseport-bind-first");
    errno = 0;
    br = bind(rp2, (struct sockaddr *)&sa, sizeof(sa));
    check(br == 0, "reuseport-second-bind");
    close(rp1);
    close(rp2);

    /* Multiple listeners on different ports must coexist. */
    l2 = socket(AF_INET, SOCK_STREAM, 0);
    memset(&sa, 0, sizeof(sa));
    sa.sin_family = AF_INET;
    sa.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    sa.sin_port = htons(TCP2_PORT);
    errno = 0;
    check(l2 >= 0 && bind(l2, (struct sockaddr *)&sa, sizeof(sa)) == 0 &&
              listen(l2, 4) == 0,
          "tcp2-listen");

    /* A second bind of the same TCP port must fail with EADDRINUSE. */
    int dup = socket(AF_INET, SOCK_STREAM, 0);
    memset(&sa, 0, sizeof(sa));
    sa.sin_family = AF_INET;
    sa.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    sa.sin_port = htons(TCP1_PORT);
    errno = 0;
    br = bind(dup, (struct sockaddr *)&sa, sizeof(sa));
    check(br != 0 && errno == EADDRINUSE, "bind-conflict-eaddrinuse");
    close(dup);

    /* UDP can share a port number with TCP (different protocol space). */
    int u_shared = socket(AF_INET, SOCK_DGRAM, 0);
    memset(&sa, 0, sizeof(sa));
    sa.sin_family = AF_INET;
    sa.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    sa.sin_port = htons(TCP1_PORT);
    errno = 0;
    check(u_shared >= 0 && bind(u_shared, (struct sockaddr *)&sa, sizeof(sa)) == 0,
          "udp-tcp-same-port");
    close(u_shared);

    u = socket(AF_INET, SOCK_DGRAM, 0);
    memset(&sa, 0, sizeof(sa));
    sa.sin_family = AF_INET;
    sa.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    sa.sin_port = htons(UDP_PORT);
    errno = 0;
    check(u >= 0 && bind(u, (struct sockaddr *)&sa, sizeof(sa)) == 0,
          "udp-bind");
    gl = sizeof(got);
    errno = 0;
    check(getsockname(u, (struct sockaddr *)&got, &gl) == 0 &&
              ntohs(got.sin_port) == UDP_PORT,
          "udp-getsockname");

    /* Duplicate UDP bind on the same port/protocol. */
    int udup = socket(AF_INET, SOCK_DGRAM, 0);
    memset(&sa, 0, sizeof(sa));
    sa.sin_family = AF_INET;
    sa.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    sa.sin_port = htons(UDP_PORT);
    errno = 0;
    br = bind(udup, (struct sockaddr *)&sa, sizeof(sa));
    check(br != 0 && errno == EADDRINUSE, "udp-bind-conflict");
    close(udup);

    /* UDP recvfrom with no data must be EAGAIN when nonblocking. */
    errno = 0;
    check(set_nonblock(u, 1) == 0, "udp-set-nonblock");
    char tmp[8];
    errno = 0;
    ssize_t un = recvfrom(u, tmp, sizeof(tmp), 0, NULL, NULL);
    check(un < 0 && errno == EAGAIN, "udp-eagain");
    set_nonblock(u, 0);

    /* Nonblocking accept on an empty listener must be EAGAIN. */
    errno = 0;
    check(set_nonblock(l1, 1) == 0, "listen-set-nonblock");
    errno = 0;
    int ea = accept(l1, NULL, NULL);
    check(ea < 0 && errno == EAGAIN, "accept-eagain");
    set_nonblock(l1, 0);

    /* Connect one client; the loopback handshake completes synchronously and
     * the child is queued.  Listener readiness must be visible to poll and
     * select before accept. */
    client0 = connect_to(TCP1_PORT);
    check(client0 >= 0, "client0-connect");

    struct pollfd pfd = { .fd = l1, .events = POLLIN };
    errno = 0;
    check(poll(&pfd, 1, 0) == 1 && (pfd.revents & POLLIN) != 0,
          "listener-poll-readable");
    fd_set rs;
    struct timeval tv = {0, 0};
    FD_ZERO(&rs);
    FD_SET(l1, &rs);
    errno = 0;
    check(select(l1 + 1, &rs, NULL, NULL, &tv) == 1 && FD_ISSET(l1, &rs),
          "listener-select-readable");

    struct sockaddr_in peer;
    socklen_t pl = sizeof(peer);
    int cflags = SOCK_NONBLOCK | SOCK_CLOEXEC;
    errno = 0;
    child0 = accept4(l1, (struct sockaddr *)&peer, &pl, cflags);
    check(child0 >= 0, "accept4");
    if (child0 >= 0) {
        int fl = fcntl(child0, F_GETFL, 0);
        int fdfl = fcntl(child0, F_GETFD, 0);
        check((fl & O_NONBLOCK) != 0 && (fdfl & FD_CLOEXEC) != 0,
              "accept4-nonblock-cloexec");
        acc = 1;
        al = sizeof(acc);
        errno = 0;
        check(getsockopt(child0, SOL_SOCKET, SO_ACCEPTCONN, &acc, &al) == 0 &&
                  acc == 0,
              "child-not-listening");
        gl = sizeof(got);
        errno = 0;
        check(getsockname(child0, (struct sockaddr *)&got, &gl) == 0 &&
                  ntohs(got.sin_port) == TCP1_PORT &&
                  got.sin_addr.s_addr == htonl(INADDR_LOOPBACK),
              "child-getsockname");
        gl = sizeof(got);
        errno = 0;
        check(getpeername(child0, (struct sockaddr *)&got, &gl) == 0 &&
                  ntohs(got.sin_port) != TCP1_PORT,
              "child-getpeername");
    }
    if (client0 >= 0 && child0 >= 0) {
        gl = sizeof(got);
        errno = 0;
        check(getsockname(client0, (struct sockaddr *)&got, &gl) == 0 &&
                  got.sin_addr.s_addr == htonl(INADDR_LOOPBACK) &&
                  ntohs(got.sin_port) != TCP1_PORT &&
                  ntohs(got.sin_port) != TCP2_PORT &&
                  ntohs(got.sin_port) != UDP_PORT,
              "client-getsockname-ephemeral-skips-bound");
        errno = 0;
        check(send_all(client0, "pre\n", 4) == 0, "pre-send");
        struct pollfd cp = { .fd = child0, .events = POLLIN };
        struct pollfd wp = { .fd = client0, .events = POLLOUT };
        errno = 0;
        check(poll(&cp, 1, 1000) == 1 && (cp.revents & POLLIN) != 0,
              "child-poll-readable");
        check(poll(&wp, 1, 1000) == 1 && (wp.revents & POLLOUT) != 0,
              "client-poll-writable");
        int n = (int)recv(child0, buf, sizeof(buf) - 1, 0);
        errno = 0;
        check(n == 4 && memcmp(buf, "pre\n", 4) == 0, "pre-server-recv");
        errno = 0;
        check(send_all(child0, "resp\n", 5) == 0, "pre-server-send");
        errno = 0;
        check(shutdown(child0, SHUT_WR) == 0, "shutdown-write");
        n = (int)recv(client0, buf, sizeof(buf) - 1, 0);
        check(n == 5 && memcmp(buf, "resp\n", 5) == 0, "pre-client-recv");
        n = (int)recv(client0, buf, sizeof(buf) - 1, 0);
        check(n == 0, "shutdown-eof");
    }
    if (child0 >= 0) {
        close(child0);
    }
    if (client0 >= 0) {
        close(client0);
    }

    /* Fork: child is the server process, parent is the client process. */
    pid_t pid = fork();
    if (pid < 0) {
        bad("fork", errno);
        return 1;
    }
    if (pid == 0) {
        int cr = child_server(l1, l2, u);
        close(l1);
        close(l2);
        close(u);
        _exit(cr);
    }

    int clients[3];
    for (int i = 0; i < 3; i++) {
        clients[i] = connect_to(TCP1_PORT);
        check(clients[i] >= 0, "multi-connect");
        if (clients[i] >= 0) {
            char msg[32];
            int ml = snprintf(msg, sizeof(msg), "c%d", i);
            if (send_all(clients[i], msg, (size_t)ml) != 0) {
                bad("multi-send", errno);
            }
        }
    }
    for (int i = 0; i < 3; i++) {
        if (clients[i] < 0) {
            continue;
        }
        int n = (int)recv(clients[i], buf, sizeof(buf) - 1, 0);
        char want[32];
        int wl = snprintf(want, sizeof(want), "pong:c%d", i);
        check(n == wl && memcmp(buf, want, (size_t)wl) == 0,
              "multi-recv-echo");
        close(clients[i]);
    }

    int c2 = connect_to(TCP2_PORT);
    errno = 0;
    check(c2 >= 0, "tcp2-connect");
    if (c2 >= 0) {
        errno = 0;
        check(send_all(c2, "x", 1) == 0, "tcp2-send");
        int n = (int)recv(c2, buf, sizeof(buf) - 1, 0);
        check(n == 5 && memcmp(buf, "two:x", 5) == 0, "tcp2-recv");
        close(c2);
    }

    /* UDP bound client -> bound server -> echoed reply with source address. */
    int uc = socket(AF_INET, SOCK_DGRAM, 0);
    struct sockaddr_in csa;
    memset(&csa, 0, sizeof(csa));
    csa.sin_family = AF_INET;
    csa.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    csa.sin_port = 0;
    errno = 0;
    check(uc >= 0 && bind(uc, (struct sockaddr *)&csa, sizeof(csa)) == 0,
          "udp-client-bind");
    struct sockaddr_in cgot;
    socklen_t cgl = sizeof(cgot);
    getsockname(uc, (struct sockaddr *)&cgot, &cgl);

    struct sockaddr_in dsa;
    memset(&dsa, 0, sizeof(dsa));
    dsa.sin_family = AF_INET;
    dsa.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    dsa.sin_port = htons(UDP_PORT);
    errno = 0;
    check(sendto(uc, "uhello", 6, 0, (struct sockaddr *)&dsa, sizeof(dsa)) == 6,
          "udp-client-sendto");
    struct sockaddr_in from;
    socklen_t fl = sizeof(from);
    int n = (int)recvfrom(uc, buf, sizeof(buf) - 1, 0,
                          (struct sockaddr *)&from, &fl);
    check(n == 12 && memcmp(buf, "uecho:uhello", 12) == 0,
          "udp-client-recv-echo");
    check(ntohs(from.sin_port) == UDP_PORT &&
              from.sin_addr.s_addr == htonl(INADDR_LOOPBACK),
          "udp-recvfrom-source");
    close(uc);

    int st = 0;
    if (waitpid(pid, &st, 0) < 0) {
        bad("waitpid", errno);
    } else {
        check(WIFEXITED(st) && WEXITSTATUS(st) == 0, "child-process-exit");
    }

    /* Closing an un-accepted listener resets its queued child. */
    int l3 = socket(AF_INET, SOCK_STREAM, 0);
    memset(&sa, 0, sizeof(sa));
    sa.sin_family = AF_INET;
    sa.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    sa.sin_port = htons(TCPCLOSE_PORT);
    errno = 0;
    check(l3 >= 0 && bind(l3, (struct sockaddr *)&sa, sizeof(sa)) == 0 &&
              listen(l3, 2) == 0,
          "close-listener-setup");
    int c3 = connect_to(TCPCLOSE_PORT);
    check(c3 >= 0, "close-listener-connect");
    close(l3);
    if (c3 >= 0) {
        struct pollfd rp = { .fd = c3, .events = POLLIN };
        int pr = poll(&rp, 1, 3000);
        n = pr > 0 ? (int)recv(c3, buf, sizeof(buf), 0) : -1;
        check(pr > 0 && n <= 0, "listener-close-resets-queued-child");
        close(c3);
    }

    close(l1);
    close(l2);
    close(u);

    if (fails == 0) {
        printf("TCP-GUEST-OK failures=0\n");
    } else {
        printf("TCP-GUEST-FAIL failures=%d\n", fails);
    }
    fflush(stdout);
    return fails ? 1 : 0;
}

int main(int argc, char **argv) {
    setvbuf(stdout, NULL, _IONBF, 0);
    if (argc == 4 && strcmp(argv[1], "server") == 0) {
        return http_server(atoi(argv[2]), atoi(argv[3]));
    }
    if (argc == 2 && strcmp(argv[1], "loopback") == 0) {
        return loopback_test();
    }
    printf("usage: %s server <port> <connections> | loopback\n", argv[0]);
    return 2;
}
