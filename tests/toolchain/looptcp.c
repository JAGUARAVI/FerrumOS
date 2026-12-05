/* Loopback TCP checklist, run inside FerrumOS.
 *
 * The Python probe failed at connect() with ECONNREFUSED after listen() had
 * succeeded, so this isolates which socket option changes the kernel's
 * behaviour.  One case per marker; the first failing case prints FAIL-CASE.
 */
#include <arpa/inet.h>
#include <errno.h>
#include <netinet/in.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
#include <pthread.h>
#include <unistd.h>

static int make_server(int reuse, int backlog, struct sockaddr_in *out)
{
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (fd < 0)
        return -1;
    if (reuse) {
        int one = 1;
        setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one);
    }
    struct sockaddr_in a;
    memset(&a, 0, sizeof a);
    a.sin_family = AF_INET;
    a.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    a.sin_port = 0;
    if (bind(fd, (struct sockaddr *)&a, sizeof a) != 0) {
        close(fd);
        return -2;
    }
    if (listen(fd, backlog) != 0) {
        close(fd);
        return -3;
    }
    socklen_t len = sizeof a;
    if (getsockname(fd, (struct sockaddr *)&a, &len) != 0) {
        close(fd);
        return -4;
    }
    *out = a;
    return fd;
}

static int try_case(const char *name, int reuse, int backlog, int accept_it)
{
    struct sockaddr_in addr;
    int srv = make_server(reuse, backlog, &addr);
    if (srv < 0) {
        printf("LOOP-TCP %s FAIL-CASE server=%d errno=%d\n", name, srv, errno);
        return 0;
    }
    int cli = socket(AF_INET, SOCK_STREAM, 0);
    int rc = connect(cli, (struct sockaddr *)&addr, sizeof addr);
    int err = errno;
    int acc = -1;
    if (accept_it && rc == 0)
        acc = accept(srv, NULL, NULL);
    printf("LOOP-TCP %s connect=%d errno=%d accept=%d port=%d\n",
           name, rc, rc == 0 ? 0 : err, acc, ntohs(addr.sin_port));
    if (acc >= 0) {
        const char *msg = "loop";
        write(cli, msg, 4);
        char buf[8] = {0};
        read(acc, buf, sizeof buf);
        close(acc);
    }
    if (cli >= 0)
        close(cli);
    close(srv);
    return rc == 0 && acc >= 0;
}

/* Python's http.server pattern: accept in another thread while the client
 * sends its request.  A single-threaded loop reads the request only after
 * accept() returns, so the kernel must buffer those bytes. */
static void *serve_one(void *arg)
{
    int srv = (int)(long)arg;
    int acc = accept(srv, NULL, NULL);
    if (acc < 0) {
        printf("LOOP-TCP threaded accept=-1 errno=%d\n", errno);
        return (void *)-1L;
    }
    {
        struct sockaddr_in la, ra;
        socklen_t ll = sizeof la, rl = sizeof ra;
        getsockname(acc, (struct sockaddr *)&la, &ll);
        getpeername(acc, (struct sockaddr *)&ra, &rl);
        printf("LOOP-TCP threaded accepted fd=%d local=%d peer=%d\n",
               acc, ntohs(la.sin_port), ntohs(ra.sin_port));
    }
    char buf[256] = {0};
    ssize_t n = read(acc, buf, sizeof buf - 1);
    printf("LOOP-TCP threaded read req=%zd errno=%d\n", n, n == -1 ? errno : 0);
    const char *resp = "HTTP/1.0 200 OK\r\nContent-Length: 2\r\n\r\nok";
    if (n > 0)
        write(acc, resp, strlen(resp));
    close(acc);
    return (void *)(n > 0 ? (long)n : -2L);
}

static int threaded_case(void)
{
    struct sockaddr_in addr;
    int srv = make_server(1, 8, &addr);
    if (srv < 0)
        return 0;
    pthread_t th;
    if (pthread_create(&th, NULL, serve_one, (void *)(long)srv) != 0) {
        close(srv);
        return 0;
    }
    int cli = socket(AF_INET, SOCK_STREAM, 0);
    int ok = 0;
    if (connect(cli, (struct sockaddr *)&addr, sizeof addr) == 0) {
        const char *req = "GET /alpha HTTP/1.0\r\nHost: x\r\n\r\n";
        if (write(cli, req, strlen(req)) == (ssize_t)strlen(req)) {
            char resp[128] = {0};
            ssize_t n = read(cli, resp, sizeof resp - 1);
            ok = n > 0 && strstr(resp, "200 OK") != NULL;
            printf("LOOP-TCP threaded read=%zd resp=%.20s\n", n, resp);
        }
    }
    void *ret = NULL;
    pthread_join(th, &ret);
    close(cli);
    close(srv);
    return ok;
}

int main(void)
{
    int ok = 1;
    ok &= try_case("plain", 0, 16, 1);
    ok &= try_case("reuseaddr", 1, 16, 1);
    ok &= try_case("backlog0", 0, 0, 1);
    ok &= try_case("backlog1", 0, 1, 1);
    ok &= try_case("reuse-backlog1", 1, 1, 1);

    /* Sequential connections through one listener, as http.server does. */
    struct sockaddr_in addr;
    int srv = make_server(1, 5, &addr);
    int seq = 0;
    if (srv >= 0) {
        for (int i = 0; i < 3; i++) {
            int cli = socket(AF_INET, SOCK_STREAM, 0);
            if (connect(cli, (struct sockaddr *)&addr, sizeof addr) != 0)
                break;
            int acc = accept(srv, NULL, NULL);
            if (acc < 0)
                break;
            close(acc);
            close(cli);
            seq++;
        }
        close(srv);
    }
    printf("LOOP-TCP sequential=%d\n", seq);
    ok &= seq == 3;
    int thr = threaded_case();
    printf("LOOP-TCP threaded=%d\n", thr);
    ok &= thr == 1;

    printf("LOOP-TCP %s\n", ok ? "OK" : "FAIL");
    return ok ? 0 : 1;
}
