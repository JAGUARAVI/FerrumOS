/*
 * FerrumOS Linux-ABI file-descriptor table probe.
 *
 * Proves the shared, refcounted 1024-descriptor default table:
 *   200 simultaneous opens, dup/dup2/dup3, F_DUPFD/F_DUPFD_CLOEXEC,
 *   F_GETFD/F_SETFD/F_GETFL/F_SETFL, close_range(CLOEXEC and close),
 *   RLIMIT_NOFILE get/set, EMFILE at the soft limit, and two pthreads that
 *   share and close descriptors through CLONE_FILES.
 *
 * The final loop is a small syscall/descriptor microbenchmark (getpid,
 * open+close, dup+close).  Output is line-oriented so tests/linux/abi_test.py
 * can assert on it without parsing a TAP stream.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/resource.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

#ifndef SYS_close_range
#define SYS_close_range 436
#endif

#define PATH "/etc/motd"
#define NOPEN 200

static int failures;

static void check(int cond, const char *what) {
    if (!cond) {
        printf("FD-FAIL %s errno=%d\n", what, errno);
        failures++;
    }
}

static uint64_t now_ns(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0)
        return 0;
    return (uint64_t)ts.tv_sec * 1000000000ull + (uint64_t)ts.tv_nsec;
}

static pthread_mutex_t mu = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t cv = PTHREAD_COND_INITIALIZER;
static int shared_fd = -1;
static int phase;

static void *thread_main(void *arg) {
    (void)arg;
    pthread_mutex_lock(&mu);
    shared_fd = open(PATH, O_RDONLY);
    phase = 1;
    pthread_cond_broadcast(&cv);
    while (phase < 2)
        pthread_cond_wait(&cv, &mu);
    /* The table is shared (CLONE_FILES): this close must remove the fd for
     * the main thread too. */
    close(shared_fd);
    phase = 3;
    pthread_cond_broadcast(&cv);
    pthread_mutex_unlock(&mu);
    return NULL;
}

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    printf("FD-TABLE start pid=%d\n", (int)getpid());

    /* --- 200 simultaneous descriptors --------------------------------- */
    int fds[NOPEN];
    int opened = 0;
    for (int i = 0; i < NOPEN; i++) {
        fds[i] = open(PATH, O_RDONLY);
        if (fds[i] < 0) {
            printf("FD-OPEN-FAIL i=%d errno=%d\n", i, errno);
            break;
        }
        opened++;
    }
    check(opened == NOPEN, "open 200 descriptors");
    printf("FD-OPEN-OK %d first=%d last=%d\n", opened, fds[0], fds[opened - 1]);

    char ch = 0;
    check(read(fds[0], &ch, 1) == 1, "read opened file");
    check(lseek(fds[0], 0, SEEK_SET) == 0, "lseek opened file");

    /* dash/BusyBox duplicate their script fd to 10; that used to be the whole
     * reason for the 16-entry array.  Prove it now works in a 1024-fd table. */
    check(dup2(fds[0], 10) == 10, "dup2 script fd to 10");
    check(lseek(10, 0, SEEK_SET) == 0, "lseek fd 10");
    check(read(10, &ch, 1) == 1, "read fd 10");
    check(close(10) == 0, "close fd 10");
    printf("FD-FD10-OK\n");

    int ocl = open(PATH, O_RDONLY | O_CLOEXEC);
    check(ocl >= 3, "open O_CLOEXEC");
    check(fcntl(ocl, F_GETFD) == FD_CLOEXEC, "open O_CLOEXEC sets FD_CLOEXEC");
    check(close(ocl) == 0, "close O_CLOEXEC fd");
    printf("FD-OPEN-CLOEXEC-OK\n");

    /* --- dup / dup2 / dup3 / fcntl ------------------------------------ */
    int d0 = dup(fds[0]);
    check(d0 >= 3, "dup");
    check(fcntl(d0, F_GETFD) == 0, "F_GETFD fresh dup");
    check(fcntl(d0, F_SETFD, FD_CLOEXEC) == 0, "F_SETFD CLOEXEC");
    check(fcntl(d0, F_GETFD) == FD_CLOEXEC, "F_GETFD CLOEXEC");

    int d2 = dup2(fds[1], 500);
    check(d2 == 500, "dup2 explicit target");
    check(fcntl(500, F_GETFL) >= 0, "F_GETFL file");

    int d3 = fcntl(fds[2], F_DUPFD, 600);
    check(d3 >= 600, "F_DUPFD minimum");
    int d4 = fcntl(fds[2], F_DUPFD_CLOEXEC, 700);
    check(d4 >= 700, "F_DUPFD_CLOEXEC minimum");
    check(fcntl(d4, F_GETFD) == FD_CLOEXEC, "F_DUPFD_CLOEXEC flag");

    int d5 = dup3(fds[0], 800, O_CLOEXEC);
    check(d5 == 800, "dup3 target");
    check(fcntl(800, F_GETFD) == FD_CLOEXEC, "dup3 CLOEXEC");
    check(dup3(fds[0], fds[0], O_CLOEXEC) == -1 && errno == EINVAL,
          "dup3 same fd EINVAL");
    check(dup2(d0, d0) == d0, "dup2 same fd");
    check(fcntl(d0, F_GETFD) == FD_CLOEXEC, "dup2 same fd preserves CLOEXEC");

    int so = dup(1);
    check(so >= 3, "dup stdout console");
    check(fcntl(so, F_GETFL) >= 0, "dup stdout F_GETFL");
    check(close(so) == 0, "close dup stdout");

    check(fcntl(fds[0], F_SETFL, O_NONBLOCK | O_APPEND) == 0, "F_SETFL");
    int fl = fcntl(fds[0], F_GETFL);
    check(fl >= 0 && (fl & O_NONBLOCK) != 0 && (fl & O_APPEND) != 0,
          "F_GETFL status flags");
    check((fcntl(d0, F_GETFL) & O_NONBLOCK) != 0,
          "status flags shared through dup");
    check(fcntl(fds[0], F_SETFL, 0) == 0, "F_SETFL clear");
    printf("FD-DUP-OK d0=%d d2=%d d3=%d d4=%d d5=%d\n", d0, d2, d3, d4, d5);

    /* close_range over the low block, including every duplicate above. */
    long cr = syscall(SYS_close_range, 3u, 1000u, 0u);
    check(cr == 0, "close_range");
    errno = 0;
    check(fcntl(3, F_GETFD) == -1 && errno == EBADF, "close_range closed fd 3");
    errno = 0;
    check(fcntl(800, F_GETFD) == -1 && errno == EBADF, "close_range closed fd 800");
    printf("FD-CLOSE-RANGE-OK\n");

    /* close_range(CLOSE_RANGE_CLOEXEC) marks rather than closes. */
    int c0 = open(PATH, O_RDONLY);
    int c1 = open(PATH, O_RDONLY);
    check(c0 >= 3 && c1 >= 3, "open for CLOEXEC range");
    cr = syscall(SYS_close_range, (unsigned)c0, (unsigned)c1, 4u);
    check(cr == 0, "close_range CLOEXEC");
    check(fcntl(c0, F_GETFD) == FD_CLOEXEC, "close_range set CLOEXEC");
    check(close(c0) == 0 && close(c1) == 0, "close after CLOEXEC range");
    printf("FD-CLOEXEC-RANGE-OK\n");

    /* --- RLIMIT_NOFILE and EMFILE ------------------------------------- */
    struct rlimit rl;
    check(getrlimit(RLIMIT_NOFILE, &rl) == 0, "getrlimit NOFILE");
    check(rl.rlim_cur == 1024 && rl.rlim_max == 65536,
          "default NOFILE limits 1024/65536");

    struct rlimit low;
    low.rlim_cur = 64;
    low.rlim_max = 65536;
    check(setrlimit(RLIMIT_NOFILE, &low) == 0, "setrlimit NOFILE 64");
    check(getrlimit(RLIMIT_NOFILE, &rl) == 0 && rl.rlim_cur == 64,
          "getrlimit reads 64");

    int n = 0;
    for (;;) {
        int fd = open(PATH, O_RDONLY);
        if (fd < 0)
            break;
        n++;
        if (n > 1000)
            break;
    }
    check(n > 0 && n < 200, "soft limit reached");
    check(errno == EMFILE, "open at limit returns EMFILE");
    printf("FD-EMFILE-OK opened=%d errno=%d\n", n, errno);

    syscall(SYS_close_range, 3u, 1023u, 0u);
    struct rlimit restore;
    restore.rlim_cur = 1024;
    restore.rlim_max = 65536;
    check(setrlimit(RLIMIT_NOFILE, &restore) == 0, "restore NOFILE");
    check(getrlimit(RLIMIT_NOFILE, &rl) == 0 && rl.rlim_cur == 1024,
          "restored NOFILE 1024");
    printf("FD-RLIMIT-OK soft=%llu hard=%llu\n",
           (unsigned long long)rl.rlim_cur, (unsigned long long)rl.rlim_max);

    /* --- CLONE_FILES: two pthreads share one table -------------------- */
    pthread_t th;
    check(pthread_create(&th, NULL, thread_main, NULL) == 0, "pthread_create");
    pthread_mutex_lock(&mu);
    while (phase < 1)
        pthread_cond_wait(&cv, &mu);
    int tfd = shared_fd;
    pthread_mutex_unlock(&mu);

    check(tfd >= 3, "thread fd visible in main");
    check(fcntl(tfd, F_GETFL) >= 0, "shared fd usable from main");
    check(read(tfd, &ch, 1) == 1, "shared fd read from main");

    pthread_mutex_lock(&mu);
    phase = 2;
    pthread_cond_broadcast(&cv);
    while (phase < 3)
        pthread_cond_wait(&cv, &mu);
    pthread_mutex_unlock(&mu);
    check(pthread_join(th, NULL) == 0, "pthread_join");
    errno = 0;
    check(fcntl(tfd, F_GETFD) == -1 && errno == EBADF,
          "thread close removed shared fd");
    printf("FD-THREAD-OK fd=%d\n", tfd);

    /* --- microbenchmark: no allocation on the dup/close hot path ------ */
    const int iters = 2000;
    volatile pid_t sink = 0;
    uint64_t t0 = now_ns();
    for (int i = 0; i < iters; i++)
        sink ^= getpid();
    uint64_t t1 = now_ns();
    for (int i = 0; i < iters; i++) {
        int fd = open(PATH, O_RDONLY);
        if (fd >= 0)
            close(fd);
    }
    uint64_t t2 = now_ns();
    for (int i = 0; i < iters; i++) {
        int fd = open(PATH, O_RDONLY);
        if (fd >= 0) {
            int dd = dup(fd);
            if (dd >= 0)
                close(dd);
            close(fd);
        }
    }
    uint64_t t3 = now_ns();
    (void)sink;
    printf("FD-BENCH getpid=%llu openclose=%llu dupclose=%llu ns/op\n",
           (unsigned long long)((t1 - t0) / iters),
           (unsigned long long)((t2 - t1) / iters),
           (unsigned long long)((t3 - t2) / iters));

    if (failures) {
        printf("FD-TABLE-FAIL %d\n", failures);
        return 1;
    }
    printf("FD-TABLE-OK\n");
    return 0;
}
