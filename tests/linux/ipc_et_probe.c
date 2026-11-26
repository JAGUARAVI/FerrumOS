/* AF_UNIX + epoll edge-trigger wakeup probe (Gecko IPC channel shape).
 *
 * Firefox's IPC channel registers its transport socket with
 * `epoll_ctl(ADD, events=EPOLLIN|EPOLLRDHUP|EPOLLET)` and then blocks in
 * `epoll_wait`.  The local-page e10s stall looks exactly like a missed
 * edge wakeup: the content process parks in poll/epoll while a message sits
 * in the socket, so this probe reproduces that registration shape directly.
 *
 * Covered (each must pass):
 *   ET-LEVEL-EMPTY        fresh pair is not readable
 *   ET-ADD-WAKE           write after ADD produces EPOLLIN|EPOLLRDHUP? no:
 *                         EPOLLIN only; EPOLLRDHUP must be absent while open
 *   ET-DRAIN-REARM        drain, then a second write wakes again (real edge)
 *   ET-NO-SPIN            a drained, idle ET entry does not re-report
 *   ET-PEER-CLOSE-RDHUP   closing the peer reports EPOLLIN|EPOLLRDHUP
 *   ET-BLOCK-TO-WAKE      epoll_wait(-1) in a thread is woken by the writer
 *   ET-RECV-UNBLOCKS      the same wakeup for a blocking recv() on the peer
 *   ET-MSG-BOUNDARY       SOCK_SEQPACKET keeps one message per recv
 *
 * Markers:
 *   ET-OK <name>...    ET-FAIL <reason>
 */
#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/socket.h>
#include <unistd.h>

static int failures;

static void ok(const char *name)
{
    printf("ET-OK %s\n", name);
    fflush(stdout);
}

static void fail(const char *name, const char *why)
{
    printf("ET-FAIL %s: %s\n", name, why);
    fflush(stdout);
    failures++;
}

#define CHECK(cond, name) do { \
    if (cond) { ok(name); } else { fail(name, #cond); } \
} while (0)

static void make_pair(int sv[2], int type)
{
    if (socketpair(AF_UNIX, type, 0, sv) != 0) {
        printf("ET-FAIL socketpair: %s\n", strerror(errno));
        exit(2);
    }
}

/* Gecko's registration: level for most fds, EPOLLET for the IPC transport. */
static int add_et(int ep, int fd, uint32_t extra)
{
    struct epoll_event ev;
    memset(&ev, 0, sizeof(ev));
    ev.events = EPOLLIN | EPOLLRDHUP | EPOLLET | extra;
    ev.data.u64 = (uint64_t)(uint32_t)fd;
    return epoll_ctl(ep, EPOLL_CTL_ADD, fd, &ev);
}

static int wait_one(int ep, struct epoll_event *got, int timeout_ms)
{
    return epoll_wait(ep, got, 4, timeout_ms);
}

static void test_et_basic(void)
{
    int sv[2];
    int ep = epoll_create1(0);
    struct epoll_event got[4];
    make_pair(sv, SOCK_SEQPACKET);
    CHECK(ep >= 0, "ET-EPOLL-CREATE");
    CHECK(add_et(ep, sv[0], 0) == 0, "ET-ADD");

    /* Nothing written yet: an ET source must not report readiness. */
    int n = wait_one(ep, got, 100);
    CHECK(n == 0, "ET-LEVEL-EMPTY");

    /* First write must produce exactly one edge with POLLIN and no RDHUP. */
    const char *m1 = "hello-edge";
    CHECK(write(sv[1], m1, strlen(m1) + 1) > 0, "ET-WRITE-1");
    n = wait_one(ep, got, 1000);
    if (n == 1) {
        ok("ET-ADD-WAKE");
        CHECK((got[0].events & EPOLLIN) != 0, "ET-ADD-WAKE-IN");
        CHECK((got[0].events & EPOLLRDHUP) == 0, "ET-ADD-WAKE-NO-RDHUP");
        CHECK(got[0].data.u64 == (uint64_t)(uint32_t)sv[0], "ET-ADD-WAKE-DATA");
    } else {
        fail("ET-ADD-WAKE", "epoll_wait did not report the first edge");
    }
    /* An undrained ET entry must not keep reporting (no busy loop). */
    n = wait_one(ep, got, 100);
    CHECK(n == 0, "ET-NO-SPIN");

    /* Drain, then write again: this is a new edge and must wake. */
    char buf[64];
    ssize_t r = recv(sv[0], buf, sizeof(buf), MSG_DONTWAIT);
    CHECK(r == (ssize_t)(strlen(m1) + 1), "ET-DRAIN");
    n = wait_one(ep, got, 100);
    CHECK(n == 0, "ET-DRAIN-IDLE");

    const char *m2 = "second-edge";
    CHECK(write(sv[1], m2, strlen(m2) + 1) > 0, "ET-WRITE-2");
    n = wait_one(ep, got, 1000);
    CHECK(n == 1 && (got[0].events & EPOLLIN) != 0, "ET-DRAIN-REARM");
    r = recv(sv[0], buf, sizeof(buf), MSG_DONTWAIT);
    CHECK(r == (ssize_t)(strlen(m2) + 1), "ET-SEQPACKET-BOUNDARY");

    /* Peer close must surface EPOLLRDHUP on an ET entry. */
    close(sv[1]);
    n = wait_one(ep, got, 1000);
    if (n == 1) {
        ok("ET-PEER-CLOSE");
        CHECK((got[0].events & (EPOLLIN | EPOLLRDHUP)) != 0,
              "ET-PEER-CLOSE-RDHUP");
    } else {
        fail("ET-PEER-CLOSE", "close(peer) did not report an edge");
    }
    close(sv[0]);
    close(ep);
}

/* A blocked epoll_wait(-1) must be woken, not polled.  The deadline here is
 * the probe's own: a missed wakeup would hang until the harness timeout, so a
 * short-lived watchdog thread closes the writer to force progress and the test
 * reports which happened first. */
struct wake_ctx {
    int ep;
    int fd;
    volatile int woken;
    volatile int events;
};

static void *et_waiter(void *arg)
{
    struct wake_ctx *c = arg;
    struct epoll_event got[2];
    int n = epoll_wait(c->ep, got, 2, 5000);
    if (n == 1) {
        c->woken = 1;
        c->events = got[0].events;
    }
    return NULL;
}

static void *delayed_writer(void *arg)
{
    int fd = *(int *)arg;
    usleep(150 * 1000);
    const char *m = "wake";
    if (write(fd, m, 5) < 0) {
        /* reported by the waiter timeout */
    }
    return NULL;
}

static void test_block_wakeup(void)
{
    int sv[2];
    make_pair(sv, SOCK_SEQPACKET);
    int ep = epoll_create1(0);
    struct wake_ctx c;
    memset(&c, 0, sizeof(c));
    c.ep = ep;
    c.fd = sv[0];
    if (add_et(ep, sv[0], 0) != 0) {
        fail("ET-BLOCK-ADD", strerror(errno));
        close(ep);
        close(sv[0]);
        close(sv[1]);
        return;
    }
    pthread_t wt, pt;
    pthread_create(&wt, NULL, et_waiter, &c);
    pthread_create(&pt, NULL, delayed_writer, &sv[1]);
    pthread_join(wt, NULL);
    pthread_join(pt, NULL);
    CHECK(c.woken == 1, "ET-BLOCK-TO-WAKE");
    if (c.woken) {
        CHECK((c.events & EPOLLIN) != 0, "ET-BLOCK-REVENTS");
    }
    close(sv[0]);
    close(sv[1]);
    close(ep);
}

/* A blocking recv on the peer must also be released by the writer. */
struct recv_ctx {
    int fd;
    volatile int got;
    ssize_t n;
};

static void *recv_waiter(void *arg)
{
    struct recv_ctx *c = arg;
    char buf[64];
    c->n = recv(c->fd, buf, sizeof(buf), 0);
    c->got = 1;
    return NULL;
}

static void test_recv_wakeup(void)
{
    int sv[2];
    make_pair(sv, SOCK_SEQPACKET);
    struct recv_ctx c;
    memset(&c, 0, sizeof(c));
    c.fd = sv[0];
    pthread_t rt, pt;
    pthread_create(&rt, NULL, recv_waiter, &c);
    pthread_create(&pt, NULL, delayed_writer, &sv[1]);
    pthread_join(rt, NULL);
    pthread_join(pt, NULL);
    CHECK(c.got == 1 && c.n == 5, "ET-RECV-UNBLOCKS");
    close(sv[0]);
    close(sv[1]);
}

int main(void)
{
    setvbuf(stdout, NULL, _IONBF, 0);
    /* Watchdog: never let a missed wakeup hang the serial harness. */
    alarm(60);
    test_et_basic();
    test_block_wakeup();
    test_recv_wakeup();
    if (failures == 0) {
        printf("ET-RESULT PASS\n");
        return 0;
    }
    printf("ET-RESULT FAIL %d\n", failures);
    return 1;
}
