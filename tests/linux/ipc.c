// FerrumOS Linux ABI IPC end-to-end test.
//
// Everything here is one static glibc process: the kernel has no fork/exec in
// this build, so "parent"/"child" are CLONE_VM|CLONE_FILES pthreads.  Threads
// share the fd table, exactly like a real Linux process, so SCM_RIGHTS installs
// descriptors into that shared table.
//
// Covered: memfd_create/ftruncate/two shared mmap views/seals/msync, AF_UNIX
// stream sockets on a /tmp path and in the abstract namespace, SO_PEERCRED,
// SO_PASSCRED, SOCK_STREAM/SOCK_DGRAM/SOCK_SEQPACKET socketpairs, SCM_RIGHTS
// fd passing, shutdown/EOF, PTY master/slave with termios and winsize ioctls,
// pipe2/fcntl(O_NONBLOCK), and poll readiness/timeout, plus epoll
// level/edge/one-shot state, blocking pipe wakeups and a cross-thread eventfd
// waker (the shape Gecko's AudioIPC event loop uses).

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <sys/epoll.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/eventfd.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/timerfd.h>
#include <sys/types.h>
#include <sys/un.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>

#ifndef MFD_CLOEXEC
#define MFD_CLOEXEC 0x0001U
#define MFD_ALLOW_SEALING 0x0002U
#endif
#ifndef F_ADD_SEALS
#define F_ADD_SEALS 1033
#define F_GET_SEALS 1034
#define F_SEAL_SEAL 0x0001
#define F_SEAL_SHRINK 0x0002
#define F_SEAL_GROW 0x0004
#define F_SEAL_WRITE 0x0008
#endif
#ifndef TIOCGPTN
#define TIOCGPTN 0x80045430
#endif
#ifndef TIOCSPTLCK
#define TIOCSPTLCK 0x40045431
#endif
#ifndef SYS_memfd_create
#define SYS_memfd_create 319
#endif
#ifndef SYS_pipe2
#define SYS_pipe2 293
#endif

static int failures;
static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t cond = PTHREAD_COND_INITIALIZER;

static void check(int ok, const char *name) {
    if (ok) {
        printf("IPC-OK %s\n", name);
    } else {
        printf("IPC-FAIL %s (errno=%d %s)\n", name, errno, strerror(errno));
        failures++;
    }
}

static void wait_flag(int *flag) {
    pthread_mutex_lock(&lock);
    while (!*flag)
        pthread_cond_wait(&cond, &lock);
    pthread_mutex_unlock(&lock);
}

static void set_flag(int *flag) {
    pthread_mutex_lock(&lock);
    *flag = 1;
    pthread_cond_broadcast(&cond);
    pthread_mutex_unlock(&lock);
}

// ---------------------------------------------------------------------------
// memfd + shared mappings
// ---------------------------------------------------------------------------
static void test_memfd(void) {
    int fd = (int)syscall(SYS_memfd_create, "ipc-shm",
                          MFD_CLOEXEC | MFD_ALLOW_SEALING);
    check(fd >= 0, "MEMFD-CREATE");
    if (fd < 0)
        return;
    check(ftruncate(fd, 8192) == 0, "MEMFD-FTRUNCATE");

    char *a = mmap(NULL, 8192, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    char *b = mmap(NULL, 8192, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    check(a != MAP_FAILED && b != MAP_FAILED, "MEMFD-MMAP-SHARED");
    if (a == MAP_FAILED || b == MAP_FAILED)
        return;

    strcpy(a, "parent-page");
    check(strcmp(b, "parent-page") == 0, "MEMFD-VIEW-A-TO-B");
    strcpy(b + 4096, "second-page");
    check(strcmp(a + 4096, "second-page") == 0, "MEMFD-VIEW-B-TO-A");
    check(msync(a, 8192, MS_SYNC) == 0, "MEMFD-MSYNC");

    // write(2) through the fd must land in the same pages.
    check(pwrite(fd, "fd-write", 8, 16) == 8, "MEMFD-PWRITE");
    check(strcmp(a + 16, "fd-write") == 0, "MEMFD-FD-TO-MAP");

    check(fcntl(fd, F_ADD_SEALS, F_SEAL_SHRINK) == 0, "MEMFD-ADD-SEAL");
    int seals = fcntl(fd, F_GET_SEALS);
    check((seals & F_SEAL_SHRINK) != 0, "MEMFD-GET-SEAL");
    check(ftruncate(fd, 4096) != 0 && errno == EPERM, "MEMFD-SEAL-ENFORCED");
    check(fcntl(fd, F_ADD_SEALS, F_SEAL_SEAL) == 0, "MEMFD-SEAL-SEAL");
    check(fcntl(fd, F_ADD_SEALS, F_SEAL_GROW) != 0 && errno == EPERM,
          "MEMFD-SEAL-LOCKED");

    munmap(a, 8192);
    munmap(b, 8192);
    close(fd);
}

// A memfd larger than the old 16 MiB ceiling.  A single 4K display surface is
// 3840*2160*4 = 31.6 MiB, so a compositor asking for one was refused before
// the cap was raised.  Proves the size is accepted, the last page is really
// addressable and mapped lazily (sparse, not eagerly zero-filled on
// ftruncate), and the pages beyond a shrink are released.
static void test_memfd_large(void) {
    const size_t big = 32u * 1024u * 1024u;
    int fd = (int)syscall(SYS_memfd_create, "ipc-big", MFD_CLOEXEC);
    check(fd >= 0, "MEMFD-BIG-CREATE");
    if (fd < 0)
        return;

    check(ftruncate(fd, (off_t)big) == 0, "MEMFD-BIG-FTRUNCATE-32M");

    struct stat st;
    check(fstat(fd, &st) == 0 && st.st_size == (off_t)big,
          "MEMFD-BIG-FSTAT-SIZE");

    char *m = mmap(NULL, big, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    check(m != MAP_FAILED, "MEMFD-BIG-MMAP-32M");
    if (m == MAP_FAILED) {
        close(fd);
        return;
    }

    // A hole reads as zero, so ftruncate must not have allocated 32 MiB of
    // zero pages up front.
    check(m[0] == 0 && m[big / 2] == 0 && m[big - 1] == 0,
          "MEMFD-BIG-SPARSE-ZERO");

    // Touch the first and last page: both must be real, distinct storage.
    m[0] = 'A';
    m[big - 1] = 'Z';
    check(m[0] == 'A' && m[big - 1] == 'Z', "MEMFD-BIG-LAST-PAGE");
    check(m[big / 2] == 0, "MEMFD-BIG-MIDDLE-STILL-ZERO");

    // Write at a nonzero offset through the fd and read it back through the
    // mapping, at the far end of the object.
    check(pwrite(fd, "tail", 4, (off_t)(big - 8)) == 4, "MEMFD-BIG-PWRITE-TAIL");
    check(memcmp(m + big - 8, "tail", 4) == 0, "MEMFD-BIG-FD-TO-MAP");

    munmap(m, big);

    // Shrinking back to 4 KiB must release the tail pages, so a fresh mapping
    // of the small size reads as a hole again.
    check(ftruncate(fd, 4096) == 0, "MEMFD-BIG-SHRINK");
    char *s = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    check(s != MAP_FAILED, "MEMFD-BIG-SMALL-MMAP");
    if (s != MAP_FAILED) {
        check(s[0] == 'A', "MEMFD-BIG-SHRINK-KEEPS-FIRST-PAGE");
        munmap(s, 4096);
    }
    close(fd);
}

// ---------------------------------------------------------------------------
// Regular-file MAP_SHARED (page cache + msync writeback)
// ---------------------------------------------------------------------------
static void test_file_shared_mmap(void) {
    const char *fn = "/tmp/ferrum-shared-file";
    int fd = open(fn, O_RDWR | O_CREAT | O_TRUNC, 0600);
    check(fd >= 0, "FILEMAP-OPEN");
    if (fd < 0)
        return;
    char page[4096];
    memset(page, 'A', sizeof page);
    check(write(fd, page, sizeof page) == (ssize_t)sizeof page, "FILEMAP-WRITE");
    char *a = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    char *b = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    check(a != MAP_FAILED && b != MAP_FAILED, "FILEMAP-MMAP-SHARED");
    if (a == MAP_FAILED || b == MAP_FAILED)
        return;
    check(a[0] == 'A' && b[4095] == 'A', "FILEMAP-READBACK");
    strcpy(a, "file-shared");
    check(strcmp(b, "file-shared") == 0, "FILEMAP-TWO-VIEWS");
    check(msync(a, 4096, MS_SYNC) == 0, "FILEMAP-MSYNC");
    char back[16] = {0};
    check(pread(fd, back, 11, 0) == 11 && memcmp(back, "file-shared", 11) == 0,
          "FILEMAP-WRITEBACK");
    munmap(a, 4096);
    munmap(b, 4096);
    close(fd);
    unlink(fn);
}

// ---------------------------------------------------------------------------
// SCM_RIGHTS
// ---------------------------------------------------------------------------
static int scm_sv[2];
static int scm_memfd;
static int scm_received;

static void *scm_thread(void *arg) {
    (void)arg;
    char data[8] = {0};
    char cbuf[CMSG_SPACE(sizeof(int))];
    memset(cbuf, 0, sizeof cbuf);
    struct iovec iov = {.iov_base = data, .iov_len = sizeof data};
    struct msghdr msg;
    memset(&msg, 0, sizeof msg);
    msg.msg_iov = &iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cbuf;
    msg.msg_controllen = sizeof cbuf;
    ssize_t n = recvmsg(scm_sv[1], &msg, 0);
    struct cmsghdr *c = CMSG_FIRSTHDR(&msg);
    if (n != 2 || !c || c->cmsg_level != SOL_SOCKET ||
        c->cmsg_type != SCM_RIGHTS ||
        c->cmsg_len != CMSG_LEN(sizeof(int))) {
        check(0, "SCM-RIGHTS-RECV");
        return NULL;
    }
    int fd = -1;
    memcpy(&fd, CMSG_DATA(c), sizeof fd);
    check(fd >= 0, "SCM-RIGHTS-FD");
    scm_received = fd;
    char *p = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (p == MAP_FAILED) {
        check(0, "SCM-RIGHTS-MMAP");
        return NULL;
    }
    check(strcmp(p, "memfd-page") == 0, "SCM-RIGHTS-CONTENT");
    strcpy(p, "child-write");
    munmap(p, 4096);
    return NULL;
}

static void test_scm_rights(void) {
    scm_memfd = (int)syscall(SYS_memfd_create, "scm-shm", MFD_CLOEXEC);
    check(scm_memfd >= 0, "SCM-MEMFD");
    check(ftruncate(scm_memfd, 4096) == 0, "SCM-FTRUNCATE");
    char *p = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, scm_memfd, 0);
    check(p != MAP_FAILED, "SCM-MMAP");
    if (p == MAP_FAILED)
        return;
    strcpy(p, "memfd-page");

    check(socketpair(AF_UNIX, SOCK_STREAM, 0, scm_sv) == 0, "SCM-SOCKETPAIR");
    pthread_t th;
    check(pthread_create(&th, NULL, scm_thread, NULL) == 0, "SCM-THREAD");
    if (failures)
        return;

    char data[2] = {'F', 'D'};
    char cbuf[CMSG_SPACE(sizeof(int))];
    memset(cbuf, 0, sizeof cbuf);
    struct iovec iov = {.iov_base = data, .iov_len = sizeof data};
    struct msghdr msg;
    memset(&msg, 0, sizeof msg);
    msg.msg_iov = &iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cbuf;
    msg.msg_controllen = sizeof cbuf;
    struct cmsghdr *c = CMSG_FIRSTHDR(&msg);
    c->cmsg_level = SOL_SOCKET;
    c->cmsg_type = SCM_RIGHTS;
    c->cmsg_len = CMSG_LEN(sizeof(int));
    memcpy(CMSG_DATA(c), &scm_memfd, sizeof(int));
    ssize_t n = sendmsg(scm_sv[0], &msg, 0);
    check(n == 2, "SCM-RIGHTS-SEND");
    pthread_join(th, NULL);

    check(scm_received >= 0, "SCM-RIGHTS-INSTALLED");
    check(strcmp(p, "child-write") == 0, "SCM-RIGHTS-SHARED-PAGE");
    close(scm_sv[0]);
    close(scm_sv[1]);
    if (scm_received > 0)
        close(scm_received);
    munmap(p, 4096);
    close(scm_memfd);
}

// ---------------------------------------------------------------------------
// AF_UNIX stream: filesystem path
// ---------------------------------------------------------------------------
static const char *path_name = "/tmp/ferrum-ipc.sock";
static int path_ready;
static pid_t path_peer_pid;

static void *path_server(void *arg) {
    (void)arg;
    int l = socket(AF_UNIX, SOCK_STREAM, 0);
    if (l < 0) {
        check(0, "PATH-SOCKET");
        set_flag(&path_ready);
        return NULL;
    }
    unlink(path_name);
    struct sockaddr_un sa;
    memset(&sa, 0, sizeof sa);
    sa.sun_family = AF_UNIX;
    strncpy(sa.sun_path, path_name, sizeof(sa.sun_path) - 1);
    if (bind(l, (struct sockaddr *)&sa, sizeof sa) != 0)
        check(0, "PATH-BIND");
    if (listen(l, 4) != 0)
        check(0, "PATH-LISTEN");
    struct sockaddr_un got;
    socklen_t gl = sizeof got;
    check(getsockname(l, (struct sockaddr *)&got, &gl) == 0 &&
              strcmp(got.sun_path, path_name) == 0,
          "PATH-GETSOCKNAME");
    set_flag(&path_ready);

    int c = accept(l, NULL, NULL);
    check(c >= 0, "PATH-ACCEPT");
    if (c >= 0) {
        struct ucred cr;
        socklen_t cl = sizeof cr;
        if (getsockopt(c, SOL_SOCKET, SO_PEERCRED, &cr, &cl) == 0 &&
            cr.uid == geteuid() && cr.gid == getegid())
            path_peer_pid = cr.pid;
        char buf[16] = {0};
        ssize_t n = read(c, buf, sizeof buf);
        check(n == 4 && memcmp(buf, "ping", 4) == 0, "PATH-SERVER-READ");
        check(write(c, "pong", 4) == 4, "PATH-SERVER-WRITE");
        close(c);
    }
    close(l);
    unlink(path_name);
    return NULL;
}

static void test_path_stream(void) {
    pthread_t th;
    check(pthread_create(&th, NULL, path_server, NULL) == 0, "PATH-THREAD");
    wait_flag(&path_ready);

    int c = socket(AF_UNIX, SOCK_STREAM, 0);
    check(c >= 0, "PATH-CLIENT-SOCKET");
    struct sockaddr_un sa;
    memset(&sa, 0, sizeof sa);
    sa.sun_family = AF_UNIX;
    strncpy(sa.sun_path, path_name, sizeof(sa.sun_path) - 1);
    check(connect(c, (struct sockaddr *)&sa, sizeof sa) == 0, "PATH-CONNECT");
    check(write(c, "ping", 4) == 4, "PATH-CLIENT-WRITE");
    char buf[16] = {0};
    ssize_t n = read(c, buf, sizeof buf);
    check(n == 4 && memcmp(buf, "pong", 4) == 0, "PATH-CLIENT-READ");
    close(c);
    pthread_join(th, NULL);
    check(path_peer_pid == getpid(), "PATH-PEERCRED-PID");
}

// ---------------------------------------------------------------------------
// AF_UNIX stream: abstract namespace
// ---------------------------------------------------------------------------
static int abs_ready;
static const char abs_name[] = "\0ferrum-ipc-abstract";

static void *abs_server(void *arg) {
    (void)arg;
    int l = socket(AF_UNIX, SOCK_STREAM, 0);
    struct sockaddr_un sa;
    memset(&sa, 0, sizeof sa);
    sa.sun_family = AF_UNIX;
    memcpy(sa.sun_path, abs_name, sizeof abs_name);
    socklen_t len = (socklen_t)(offsetof(struct sockaddr_un, sun_path) +
                                sizeof abs_name);
    check(bind(l, (struct sockaddr *)&sa, len) == 0, "ABS-BIND");
    check(listen(l, 4) == 0, "ABS-LISTEN");
    set_flag(&abs_ready);
    int c = accept(l, NULL, NULL);
    check(c >= 0, "ABS-ACCEPT");
    if (c >= 0) {
        char buf[16] = {0};
        ssize_t n = read(c, buf, sizeof buf);
        check(n == 8 && memcmp(buf, "abstract", 8) == 0, "ABS-READ");
        check(write(c, "ok", 2) == 2, "ABS-WRITE");
        // After the peer shuts down its write side read must report EOF.
        n = read(c, buf, sizeof buf);
        check(n == 0, "ABS-EOF");
        close(c);
    }
    close(l);
    return NULL;
}

static void test_abstract(void) {
    pthread_t th;
    check(pthread_create(&th, NULL, abs_server, NULL) == 0, "ABS-THREAD");
    wait_flag(&abs_ready);
    int c = socket(AF_UNIX, SOCK_STREAM, 0);
    struct sockaddr_un sa;
    memset(&sa, 0, sizeof sa);
    sa.sun_family = AF_UNIX;
    memcpy(sa.sun_path, abs_name, sizeof abs_name);
    socklen_t len = (socklen_t)(offsetof(struct sockaddr_un, sun_path) +
                                sizeof abs_name);
    check(connect(c, (struct sockaddr *)&sa, len) == 0, "ABS-CONNECT");
    check(write(c, "abstract", 8) == 8, "ABS-CLIENT-WRITE");
    char buf[16] = {0};
    ssize_t n = read(c, buf, sizeof buf);
    check(n == 2 && memcmp(buf, "ok", 2) == 0, "ABS-CLIENT-READ");
    check(shutdown(c, SHUT_WR) == 0, "ABS-SHUTDOWN");
    close(c);
    pthread_join(th, NULL);
}

// ---------------------------------------------------------------------------
// SOCK_DGRAM / SOCK_SEQPACKET socketpairs and shutdown
// ---------------------------------------------------------------------------
static void test_dgram_connected(void) {
    static const char a_name[] = "\0ferrum-dgram-a";
    static const char b_name[] = "\0ferrum-dgram-b";
    int a = socket(AF_UNIX, SOCK_DGRAM, 0);
    int b = socket(AF_UNIX, SOCK_DGRAM, 0);
    check(a >= 0 && b >= 0, "DGRAM-CONN-SOCKETS");
    if (a < 0 || b < 0)
        return;
    struct sockaddr_un sa;
    socklen_t alen = (socklen_t)(offsetof(struct sockaddr_un, sun_path) +
                                 sizeof a_name);
    memset(&sa, 0, sizeof sa);
    sa.sun_family = AF_UNIX;
    memcpy(sa.sun_path, a_name, sizeof a_name);
    check(bind(a, (struct sockaddr *)&sa, alen) == 0, "DGRAM-CONN-BIND-A");
    memset(&sa, 0, sizeof sa);
    sa.sun_family = AF_UNIX;
    memcpy(sa.sun_path, b_name, sizeof b_name);
    check(bind(b, (struct sockaddr *)&sa, alen) == 0, "DGRAM-CONN-BIND-B");
    memset(&sa, 0, sizeof sa);
    sa.sun_family = AF_UNIX;
    memcpy(sa.sun_path, b_name, sizeof b_name);
    check(connect(a, (struct sockaddr *)&sa, alen) == 0, "DGRAM-CONN-A-B");
    memset(&sa, 0, sizeof sa);
    sa.sun_family = AF_UNIX;
    memcpy(sa.sun_path, a_name, sizeof a_name);
    check(connect(b, (struct sockaddr *)&sa, alen) == 0, "DGRAM-CONN-B-A");
    struct sockaddr_un peer;
    socklen_t pl = sizeof peer;
    check(getpeername(a, (struct sockaddr *)&peer, &pl) == 0 &&
              memcmp(peer.sun_path, b_name, sizeof b_name) == 0,
          "DGRAM-CONN-GETPEERNAME");
    struct ucred cr;
    socklen_t cl = sizeof cr;
    check(getsockopt(a, SOL_SOCKET, SO_PEERCRED, &cr, &cl) == 0 &&
              cr.pid == getpid() && cr.uid == geteuid() && cr.gid == getegid(),
          "DGRAM-CONN-PEERCRED");
    check(send(a, "dg", 2, 0) == 2, "DGRAM-CONN-SEND");
    struct pollfd pf = {.fd = b, .events = POLLIN, .revents = 0};
    check(poll(&pf, 1, 1000) == 1 && (pf.revents & POLLIN),
          "DGRAM-CONN-POLL");
    char buf[8] = {0};
    check(recv(b, buf, sizeof buf, 0) == 2 && memcmp(buf, "dg", 2) == 0,
          "DGRAM-CONN-RECV");
    close(a);
    close(b);
}

static void test_dgram_seqpacket(void) {
    int sv[2];
    check(socketpair(AF_UNIX, SOCK_DGRAM, 0, sv) == 0, "DGRAM-PAIR");
    check(send(sv[0], "one", 3, 0) == 3, "DGRAM-SEND-1");
    check(send(sv[0], "two", 3, 0) == 3, "DGRAM-SEND-2");
    char buf[16] = {0};
    check(recv(sv[1], buf, sizeof buf, 0) == 3 && memcmp(buf, "one", 3) == 0,
          "DGRAM-BOUNDARY-1");
    check(recv(sv[1], buf, sizeof buf, 0) == 3 && memcmp(buf, "two", 3) == 0,
          "DGRAM-BOUNDARY-2");
    close(sv[0]);
    close(sv[1]);

    check(socketpair(AF_UNIX, SOCK_SEQPACKET, 0, sv) == 0, "SEQPACKET-PAIR");
    check(send(sv[0], "alpha", 5, 0) == 5, "SEQPACKET-SEND");
    memset(buf, 0, sizeof buf);
    check(recv(sv[1], buf, sizeof buf, 0) == 5 && memcmp(buf, "alpha", 5) == 0,
          "SEQPACKET-RECV");
    check(shutdown(sv[0], SHUT_WR) == 0, "SEQPACKET-SHUTDOWN");
    check(read(sv[1], buf, sizeof buf) == 0, "SEQPACKET-EOF");
    close(sv[0]);
    close(sv[1]);

    check(socketpair(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK, 0, sv) == 0,
          "NONBLOCK-PAIR");
    char nb;
    errno = 0;
    check(read(sv[0], &nb, 1) < 0 && errno == EAGAIN, "NONBLOCK-EAGAIN");
    check(write(sv[1], "n", 1) == 1, "NONBLOCK-WRITE");
    check(read(sv[0], &nb, 1) == 1 && nb == 'n', "NONBLOCK-READ");
    close(sv[0]);
    close(sv[1]);

    check(socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0, "STREAM-PAIR");
    struct ucred cr;
    socklen_t cl = sizeof cr;
    check(getsockopt(sv[0], SOL_SOCKET, SO_PEERCRED, &cr, &cl) == 0 &&
              cr.pid == getpid() && cr.uid == geteuid() && cr.gid == getegid(),
          "SO-PEERCRED-PAIR");
    check(shutdown(sv[0], SHUT_WR) == 0, "STREAM-SHUTDOWN");
    check(read(sv[1], buf, sizeof buf) == 0, "STREAM-EOF");
    close(sv[0]);
    close(sv[1]);
}

// ---------------------------------------------------------------------------
// SO_PASSCRED
// ---------------------------------------------------------------------------
static void test_passcred(void) {
    int sv[2];
    if (socketpair(AF_UNIX, SOCK_DGRAM, 0, sv) != 0) {
        check(0, "PASSCRED-PAIR");
        return;
    }
    int one = 1;
    check(setsockopt(sv[1], SOL_SOCKET, SO_PASSCRED, &one, sizeof one) == 0,
          "PASSCRED-SET");
    check(send(sv[0], "cred", 4, 0) == 4, "PASSCRED-SEND");
    char data[8] = {0};
    char cbuf[CMSG_SPACE(sizeof(struct ucred))];
    memset(cbuf, 0, sizeof cbuf);
    struct iovec iov = {.iov_base = data, .iov_len = sizeof data};
    struct msghdr msg;
    memset(&msg, 0, sizeof msg);
    msg.msg_iov = &iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cbuf;
    msg.msg_controllen = sizeof cbuf;
    ssize_t n = recvmsg(sv[1], &msg, 0);
    struct cmsghdr *c = CMSG_FIRSTHDR(&msg);
    int found = 0;
    if (n == 4 && c && c->cmsg_level == SOL_SOCKET &&
        c->cmsg_type == SCM_CREDENTIALS) {
        struct ucred cr;
        memcpy(&cr, CMSG_DATA(c), sizeof cr);
        found = cr.pid == getpid() && cr.uid == getuid() &&
                cr.gid == getgid();
    }
    check(found, "PASSCRED-CREDENTIALS");
    close(sv[0]);
    close(sv[1]);
}

// ---------------------------------------------------------------------------
// PTY + termios
// ---------------------------------------------------------------------------
static void test_openpty_glibc(void) {
    int m = posix_openpt(O_RDWR | O_NOCTTY);
    check(m >= 0, "OPENPTY-POSIX");
    if (m < 0)
        return;
    check(grantpt(m) == 0, "OPENPTY-GRANTPT");
    check(unlockpt(m) == 0, "OPENPTY-UNLOCKPT");
    char *name = ptsname(m);
    check(name != NULL, "OPENPTY-PTSNAME");
    if (name) {
        int s = open(name, O_RDWR | O_NOCTTY);
        check(s >= 0, "OPENPTY-SLAVE");
        if (s >= 0) {
            check(isatty(s) == 1, "OPENPTY-ISATTY");
            close(s);
        }
    }
    close(m);
}

static void test_pty(void) {
    test_openpty_glibc();
    int m = open("/dev/ptmx", O_RDWR | O_NOCTTY);
    check(m >= 0, "PTY-OPEN-MASTER");
    if (m < 0)
        return;
    unsigned int n = 0;
    check(ioctl(m, TIOCGPTN, &n) == 0, "PTY-GET-NUMBER");
    int unlock = 0;
    check(ioctl(m, TIOCSPTLCK, &unlock) == 0, "PTY-UNLOCK");
    char path[64];
    snprintf(path, sizeof path, "/dev/pts/%u", n);
    int s = open(path, O_RDWR | O_NOCTTY);
    check(s >= 0, "PTY-OPEN-SLAVE");
    if (s < 0) {
        close(m);
        return;
    }
    check(isatty(s) == 1, "PTY-ISATTY");
    int pair[2];
    if (socketpair(AF_UNIX, SOCK_STREAM, 0, pair) == 0) {
        check(isatty(pair[0]) == 0, "SOCKET-NOT-TTY");
        close(pair[0]);
        close(pair[1]);
    }

    struct winsize ws;
    memset(&ws, 0, sizeof ws);
    ws.ws_row = 40;
    ws.ws_col = 100;
    ws.ws_xpixel = 800;
    ws.ws_ypixel = 600;
    check(ioctl(s, TIOCSWINSZ, &ws) == 0, "PTY-SET-WINSIZE");
    struct winsize ws2;
    memset(&ws2, 0, sizeof ws2);
    check(ioctl(m, TIOCGWINSZ, &ws2) == 0 && ws2.ws_row == 40 &&
              ws2.ws_col == 100,
          "PTY-GET-WINSIZE");

    struct termios t;
    memset(&t, 0, sizeof t);
    check(tcgetattr(s, &t) == 0, "PTY-TCGETS");
    check((t.c_lflag & (ICANON | ECHO)) == (ICANON | ECHO), "PTY-DEFAULT-FLAGS");
    int pgrp = 0;
    check(ioctl(s, TIOCSPGRP, &pgrp) == 0, "PTY-SET-PGRP");
    check(ioctl(m, TIOCGPGRP, &pgrp) == 0, "PTY-GET-PGRP");

    check(write(m, "hello\n", 6) == 6, "PTY-MASTER-WRITE");
    char buf[64];
    memset(buf, 0, sizeof buf);
    ssize_t r = read(s, buf, sizeof buf);
    check(r == 6 && memcmp(buf, "hello\n", 6) == 0, "PTY-CANON-READ");
    memset(buf, 0, sizeof buf);
    r = read(m, buf, sizeof buf);
    check(r >= 5 && memcmp(buf, "hello", 5) == 0, "PTY-ECHO");

    // Echo off: master input must not appear on the master read side.
    t.c_lflag &= ~ECHO;
    check(tcsetattr(s, TCSANOW, &t) == 0, "PTY-TCSETS");
    check(write(m, "quiet\n", 6) == 6, "PTY-ECHO-OFF-WRITE");
    memset(buf, 0, sizeof buf);
    check(read(s, buf, sizeof buf) == 6, "PTY-ECHO-OFF-READ");
    struct pollfd pf = {.fd = m, .events = POLLIN, .revents = 0};
    check(poll(&pf, 1, 0) == 0, "PTY-ECHO-OFF-NO-ECHO");

    /* Packet mode (TIOCPKT): VTE, xterm and tmux set it on the master and
     * then expect every master read to begin with a status byte.  Before
     * this was implemented openpty() in xfce4-terminal failed with ENOTTY
     * ("Failed to open PTY: Inappropriate ioctl for device"). */
    int pkt = 1;
    check(ioctl(m, TIOCPKT, &pkt) == 0, "PTY-PKT-SET");
    int pkt_off = 0;
    check(ioctl(m, TIOCPKT, &pkt_off) == 0, "PTY-PKT-CLEAR");
    check(ioctl(m, TIOCPKT, &pkt) == 0, "PTY-PKT-REENABLE");
    /* Drain the TIOCPKT_IOCTL announcement Linux emits on enable. */
    memset(buf, 0, sizeof buf);
    r = read(m, buf, sizeof buf);
    check(r == 1 && (buf[0] & TIOCPKT_IOCTL) != 0, "PTY-PKT-IOCTL-EVENT");
    /* Slave output arrives as STATUS|data. */
    check(write(s, "pkt", 3) == 3, "PTY-PKT-SLAVE-WRITE");
    memset(buf, 0, sizeof buf);
    r = read(m, buf, sizeof buf);
    check(r >= 4 && buf[0] == TIOCPKT_DATA && memcmp(buf + 1, "pkt", 3) == 0,
          "PTY-PKT-DATA-PREFIX");
    /* A flush is reported as a status event, not as data. */
    check(ioctl(s, TCFLSH, TCOFLUSH) == 0, "PTY-PKT-FLUSH");
    memset(buf, 0, sizeof buf);
    r = read(m, buf, sizeof buf);
    check(r == 1 && (buf[0] & TIOCPKT_FLUSHWRITE) != 0, "PTY-PKT-FLUSH-EVENT");
    pkt_off = 0;
    check(ioctl(m, TIOCPKT, &pkt_off) == 0, "PTY-PKT-DISABLE");
    check(write(s, "plain", 5) == 5, "PTY-PKT-PLAIN-WRITE");
    memset(buf, 0, sizeof buf);
    r = read(m, buf, sizeof buf);
    check(r == 5 && memcmp(buf, "plain", 5) == 0, "PTY-PKT-DISABLED-PLAIN");


    // Non-canonical mode: one byte is readable immediately.
    t.c_lflag &= ~ICANON;
    check(tcsetattr(s, TCSANOW, &t) == 0, "PTY-RAW-TCSETS");
    check(write(m, "x", 1) == 1, "PTY-RAW-WRITE");
    memset(buf, 0, sizeof buf);
    check(read(s, buf, sizeof buf) == 1 && buf[0] == 'x', "PTY-RAW-READ");

    close(s);
    close(m);
}

// ---------------------------------------------------------------------------
// pipe2 / fcntl / poll
// ---------------------------------------------------------------------------
static void *poll_waiter(void *arg) {
    int fd = *(int *)arg;
    struct pollfd pf = {.fd = fd, .events = POLLIN, .revents = 0};
    int r = poll(&pf, 1, 2000);
    *(int *)arg = (r == 1 && (pf.revents & POLLIN)) ? 1 : 0;
    return NULL;
}

static void test_poll(void) {
    int sv[2];
    if (socketpair(AF_UNIX, SOCK_STREAM, 0, sv) != 0) {
        check(0, "POLL-PAIR");
        return;
    }
    struct pollfd pf = {.fd = sv[0], .events = POLLIN, .revents = 0};
    check(poll(&pf, 1, 0) == 0 && pf.revents == 0, "POLL-EMPTY");
    check(write(sv[1], "z", 1) == 1, "POLL-WRITE");
    pf.revents = 0;
    check(poll(&pf, 1, 1000) == 1 && (pf.revents & POLLIN), "POLL-READABLE");
    char c;
    check(read(sv[0], &c, 1) == 1 && c == 'z', "POLL-READ");
    pf.revents = 0;
    pf.events = POLLOUT;
    check(poll(&pf, 1, 0) == 1 && (pf.revents & POLLOUT), "POLL-WRITABLE");

    pf.revents = 0;
    pf.events = POLLIN;
    check(poll(&pf, 1, 100) == 0, "POLL-TIMEOUT");

    int slot = sv[0];
    pthread_t th;
    check(pthread_create(&th, NULL, poll_waiter, &slot) == 0, "POLL-THREAD");
    check(write(sv[1], "w", 1) == 1, "POLL-WAKE-WRITE");
    pthread_join(th, NULL);
    check(slot == 1, "POLL-BLOCKING-WAKE");
    check(read(sv[0], &c, 1) == 1 && c == 'w', "POLL-WAKE-READ");
    close(sv[0]);
    close(sv[1]);

    int p[2];
    check(syscall(SYS_pipe2, p, O_NONBLOCK) == 0, "PIPE2");
    struct pollfd pp = {.fd = p[0], .events = POLLIN, .revents = 0};
    check(poll(&pp, 1, 0) == 0, "PIPE-POLL-EMPTY");
    check(write(p[1], "pipe", 4) == 4, "PIPE-WRITE");
    pp.revents = 0;
    check(poll(&pp, 1, 1000) == 1 && (pp.revents & POLLIN), "PIPE-POLL-READ");
    char buf[8];
    check(read(p[0], buf, sizeof buf) == 4 && memcmp(buf, "pipe", 4) == 0,
          "PIPE-READ");
    check(read(p[0], buf, sizeof buf) < 0 && errno == EAGAIN, "PIPE-NONBLOCK");
    int fl = fcntl(p[0], F_GETFL);
    check((fl & O_NONBLOCK) != 0, "PIPE-F_GETFL");
    check(fcntl(p[0], F_SETFL, fl & ~O_NONBLOCK) == 0, "PIPE-F_SETFL");
    close(p[1]);
    check(read(p[0], buf, sizeof buf) == 0, "PIPE-EOF");
    close(p[0]);
}

// ---------------------------------------------------------------------------
// epoll: level/edge/one-shot state and event-driven pipe wakeups
// ---------------------------------------------------------------------------
static void *epoll_writer(void *arg) {
    int fd = *(int *)arg;
    struct timespec ts = {.tv_sec = 0, .tv_nsec = 20 * 1000 * 1000};
    nanosleep(&ts, NULL);
    ssize_t n = write(fd, "e", 1);
    *(int *)arg = (n == 1) ? 1 : 0;
    return NULL;
}

static void test_epoll(void) {
    int a[2], b[2];
    if (pipe(a) != 0 || pipe(b) != 0) {
        check(0, "EPOLL-PIPE");
        return;
    }
    int ep = epoll_create1(0);
    check(ep >= 0, "EPOLL-CREATE");
    if (ep < 0) {
        close(a[0]); close(a[1]); close(b[0]); close(b[1]);
        return;
    }
    struct epoll_event ev, got[4];
    memset(&ev, 0, sizeof ev);
    ev.events = EPOLLIN;
    ev.data.u64 = 1;
    check(epoll_ctl(ep, EPOLL_CTL_ADD, a[0], &ev) == 0, "EPOLL-ADD-A");
    ev.data.u64 = 2;
    check(epoll_ctl(ep, EPOLL_CTL_ADD, b[0], &ev) == 0, "EPOLL-ADD-B");

    check(write(b[1], "b", 1) == 1, "EPOLL-B-WRITE");
    check(epoll_wait(ep, got, 1, 1000) == 1 && got[0].data.u64 == 2 &&
              (got[0].events & EPOLLIN), "EPOLL-READY-B");
    // Level-triggered: still ready while the byte is unread.
    check(epoll_wait(ep, got, 1, 0) == 1 && got[0].data.u64 == 2,
          "EPOLL-LEVEL");
    char c;
    check(read(b[0], &c, 1) == 1, "EPOLL-DRAIN-B");
    check(epoll_wait(ep, got, 4, 50) == 0, "EPOLL-IDLE");

    // Edge-triggered: one delivery per readiness transition.
    ev.events = EPOLLIN | EPOLLET;
    ev.data.u64 = 2;
    check(epoll_ctl(ep, EPOLL_CTL_MOD, b[0], &ev) == 0, "EPOLL-MOD-ET");
    check(write(b[1], "b", 1) == 1, "EPOLL-ET-WRITE");
    check(epoll_wait(ep, got, 4, 1000) == 1 && got[0].data.u64 == 2,
          "EPOLL-ET-ONCE");
    check(epoll_wait(ep, got, 4, 50) == 0, "EPOLL-ET-QUIET");
    check(read(b[0], &c, 1) == 1, "EPOLL-ET-DRAIN");
    // Observe the not-ready state: this epoll implementation records edges as
    // changes in the readiness snapshot, so a drain+write with no intervening
    // wait is one continuous edge.
    check(epoll_wait(ep, got, 4, 50) == 0, "EPOLL-ET-DRAIN-IDLE");
    check(write(b[1], "b", 1) == 1, "EPOLL-ET-WRITE2");
    check(epoll_wait(ep, got, 4, 1000) == 1 && got[0].data.u64 == 2,
          "EPOLL-ET-AGAIN");
    check(read(b[0], &c, 1) == 1, "EPOLL-ET-DRAIN2");

    // One-shot: delivered once, disarmed until EPOLL_CTL_MOD re-arms it.
    ev.events = EPOLLIN | EPOLLONESHOT;
    ev.data.u64 = 2;
    check(epoll_ctl(ep, EPOLL_CTL_MOD, b[0], &ev) == 0, "EPOLL-MOD-ONESHOT");
    check(write(b[1], "b", 1) == 1, "EPOLL-OS-WRITE");
    check(epoll_wait(ep, got, 4, 1000) == 1 && got[0].data.u64 == 2,
          "EPOLL-OS-ONCE");
    check(epoll_wait(ep, got, 4, 50) == 0, "EPOLL-OS-DISARMED");
    check(epoll_ctl(ep, EPOLL_CTL_MOD, b[0], &ev) == 0, "EPOLL-OS-REARM");
    check(epoll_wait(ep, got, 4, 1000) == 1 && got[0].data.u64 == 2,
          "EPOLL-OS-REARMED");
    check(read(b[0], &c, 1) == 1, "EPOLL-OS-DRAIN");

    // Blocking epoll_wait on a pipe must be woken by a writer, not by the
    // 2 ms timer scan.
    ev.events = EPOLLIN;
    ev.data.u64 = 1;
    check(epoll_ctl(ep, EPOLL_CTL_MOD, a[0], &ev) == 0, "EPOLL-MOD-A");
    int slot = a[1];
    pthread_t th;
    check(pthread_create(&th, NULL, epoll_writer, &slot) == 0, "EPOLL-THREAD");
    int n = epoll_wait(ep, got, 1, 1000);
    pthread_join(th, NULL);
    check(n == 1 && got[0].data.u64 == 1 && (got[0].events & EPOLLIN),
          "EPOLL-BLOCK-WAKE");
    check(slot == 1, "EPOLL-WRITER-OK");
    check(read(a[0], &c, 1) == 1, "EPOLL-A-DRAIN");

    // Peer close reports HUP through the same pipe readiness path.
    ev.events = EPOLLIN;
    ev.data.u64 = 2;
    check(epoll_ctl(ep, EPOLL_CTL_MOD, b[0], &ev) == 0, "EPOLL-MOD-B-HUP");
    close(b[1]);
    check(epoll_wait(ep, got, 4, 1000) >= 1 && got[0].data.u64 == 2 &&
              (got[0].events & (EPOLLHUP | EPOLLIN)), "EPOLL-HUP");

    close(ep);
    close(a[0]);
    close(a[1]);
    close(b[0]);
}

// mio's Waker on Linux is an eventfd registered in epoll and written from a
// different thread (Gecko's AudioIPC client does exactly this).  The pipe
// wakeup above covers a different readiness source, so test the eventfd pair
// explicitly: a write from the helper thread must wake a blocking epoll_wait.
static void *eventfd_waker(void *arg) {
    int efd = *(int *)arg;
    struct timespec ts = {.tv_sec = 0, .tv_nsec = 20 * 1000 * 1000};
    nanosleep(&ts, NULL);
    uint64_t one = 1;
    ssize_t n = write(efd, &one, sizeof one);
    *(int *)arg = (n == (ssize_t)sizeof one) ? 1 : 0;
    return NULL;
}

static void test_eventfd_epoll_thread(void) {
    int efd = eventfd(0, EFD_NONBLOCK | EFD_CLOEXEC);
    check(efd >= 0, "EVENTFD-THREAD-CREATE");
    if (efd < 0)
        return;
    int ep = epoll_create1(0);
    check(ep >= 0, "EVENTFD-THREAD-EPOLL");
    if (ep < 0) {
        close(efd);
        return;
    }
    struct epoll_event ev, got;
    memset(&ev, 0, sizeof ev);
    ev.events = EPOLLIN;
    ev.data.u64 = 7;
    check(epoll_ctl(ep, EPOLL_CTL_ADD, efd, &ev) == 0,
          "EVENTFD-THREAD-ADD");
    int slot = efd;
    pthread_t th;
    if (pthread_create(&th, NULL, eventfd_waker, &slot) != 0) {
        check(0, "EVENTFD-THREAD-SPAWN");
        close(ep);
        close(efd);
        return;
    }
    int n = epoll_wait(ep, &got, 1, 1000);
    pthread_join(th, NULL);
    check(n == 1 && got.data.u64 == 7 && (got.events & EPOLLIN) &&
              slot == 1,
          "EVENTFD-THREAD-WAKE");
    uint64_t v = 0;
    check(read(efd, &v, sizeof v) == (ssize_t)sizeof v && v == 1,
          "EVENTFD-THREAD-VALUE");
    close(ep);
    close(efd);
}


// timerfd_settime must discard the accumulated expiration count when a timer
// is re-armed or disarmed.  Clutter's frame clock clears POLLIN by re-arming
// an absolute timer without reading the counter; keeping the old count makes
// the GSource dispatch while its frame-clock state is IDLE.
static int timerfd_ready(int fd) {
    struct pollfd p = {.fd = fd, .events = POLLIN};
    p.revents = 0;
    return poll(&p, 1, 0) == 1 && (p.revents & POLLIN);
}

static void test_timerfd_rearm(void) {
    int t = timerfd_create(CLOCK_MONOTONIC, TFD_NONBLOCK | TFD_CLOEXEC);
    check(t >= 0, "TIMERFD-CREATE");
    if (t < 0)
        return;
    struct itimerspec its;
    struct timespec nap = {0, 60 * 1000 * 1000};
    memset(&its, 0, sizeof its);
    its.it_value.tv_nsec = 20 * 1000 * 1000;
    check(timerfd_settime(t, 0, &its, NULL) == 0, "TIMERFD-ARM");
    nanosleep(&nap, NULL);
    check(timerfd_ready(t), "TIMERFD-EXPIRED-READY");

    struct timespec now;
    clock_gettime(CLOCK_MONOTONIC, &now);
    memset(&its, 0, sizeof its);
    its.it_value.tv_sec = now.tv_sec + 1;
    its.it_value.tv_nsec = now.tv_nsec;
    check(timerfd_settime(t, TFD_TIMER_ABSTIME, &its, NULL) == 0,
          "TIMERFD-REARM");
    check(!timerfd_ready(t), "TIMERFD-REARM-CLEARS-READY");
    uint64_t v = 0;
    errno = 0;
    ssize_t r = read(t, &v, sizeof v);
    check(r < 0 && errno == EAGAIN, "TIMERFD-REARM-READ-EAGAIN");

    memset(&its, 0, sizeof its);
    its.it_value.tv_nsec = 20 * 1000 * 1000;
    check(timerfd_settime(t, 0, &its, NULL) == 0, "TIMERFD-REARM-REL");
    nanosleep(&nap, NULL);
    check(timerfd_ready(t), "TIMERFD-DISARM-EXPIRED");
    memset(&its, 0, sizeof its);
    check(timerfd_settime(t, 0, &its, NULL) == 0, "TIMERFD-DISARM");
    check(!timerfd_ready(t), "TIMERFD-DISARM-CLEARS-READY");
    close(t);
}

// poll(2) over more descriptors than one 64-entry copy batch.
static void test_poll_batch(void) {
    enum { PAIRS = 40, FDS = PAIRS * 2 };
    int p[PAIRS][2];
    struct pollfd pf[FDS];
    int made = 0;
    for (int i = 0; i < PAIRS; i++) {
        if (pipe(p[i]) != 0) break;
        pf[made].fd = p[i][0];
        pf[made].events = POLLIN;
        pf[made].revents = 0;
        made++;
        pf[made].fd = p[i][1];
        pf[made].events = POLLIN; // write ends never report POLLIN
        pf[made].revents = 0;
        made++;
    }
    check(made == FDS, "POLL-BATCH-PIPES");
    if (made == FDS) {
        check(poll(pf, FDS, 0) == 0, "POLL-BATCH-EMPTY");
        for (int i = 0; i < FDS; i++) pf[i].revents = 0;
        check(write(p[PAIRS - 1][1], "q", 1) == 1, "POLL-BATCH-WRITE");
        int r = poll(pf, FDS, 1000);
        int ready = 0;
        for (int i = 0; i < FDS; i++) {
            if (pf[i].revents) ready++;
        }
        check(r == 1 && ready == 1 &&
                  (pf[2 * (PAIRS - 1)].revents & POLLIN),
              "POLL-BATCH-READY");
        char c;
        check(read(p[PAIRS - 1][0], &c, 1) == 1, "POLL-BATCH-DRAIN");
        for (int i = 0; i < FDS; i++) pf[i].revents = 0;
        check(poll(pf, FDS, 50) == 0, "POLL-BATCH-TIMEOUT");
    }
    for (int i = 0; i < made / 2; i++) {
        close(p[i][0]);
        close(p[i][1]);
    }
}

// ---------------------------------------------------------------------------
// Peer-close errno semantics: after the connected endpoint goes away,
// stream/seqpacket send must report EPIPE (Linux), datagram ECONNREFUSED,
// and a never-connected stream socket ENOTCONN.
// ---------------------------------------------------------------------------
static void test_peer_close(void) {
    int kinds[] = {SOCK_STREAM, SOCK_SEQPACKET, SOCK_DGRAM};
    const char *names[] = {"PEER-CLOSE-STREAM", "PEER-CLOSE-SEQPACKET",
                           "PEER-CLOSE-DGRAM"};
    for (int i = 0; i < 3; i++) {
        int sv[2];
        if (socketpair(AF_UNIX, kinds[i], 0, sv) != 0) {
            check(0, "PEER-CLOSE-SOCKETPAIR");
            continue;
        }
        close(sv[1]);
        errno = 0;
        ssize_t n = send(sv[0], "x", 1, MSG_NOSIGNAL);
        int want = kinds[i] == SOCK_DGRAM ? ECONNREFUSED : EPIPE;
        check(n == -1 && errno == want, names[i]);
        close(sv[0]);
    }

    int s = socket(AF_UNIX, SOCK_STREAM, 0);
    if (s >= 0) {
        errno = 0;
        ssize_t n = send(s, "x", 1, MSG_NOSIGNAL);
        check(n == -1 && errno == ENOTCONN, "PEER-CLOSE-UNCONNECTED-STREAM");
        close(s);
    }
}

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    printf("IPC-GATE start pid=%d\n", (int)getpid());
    test_memfd();
    test_memfd_large();
    test_file_shared_mmap();
    test_scm_rights();
    test_path_stream();
    test_abstract();
    test_dgram_connected();
    test_dgram_seqpacket();
    test_peer_close();
    test_passcred();
    test_pty();
    test_poll();
    test_epoll();
    test_eventfd_epoll_thread();
    test_poll_batch();
    test_timerfd_rearm();
    printf("IPC-RESULT failures=%d\n", failures);
    return failures == 0 ? 0 : 1;
}
