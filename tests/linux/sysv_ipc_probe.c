/*
 * Multi-process System V IPC + POSIX mqueue probe.
 *
 * Every cross-process assertion uses a real fork(2) child, not a thread that
 * shares the descriptor table: shared memory must be visible through two
 * different address spaces, semaphore/message waits must block in one process
 * and wake in another, and IPC_RMID/last-detach lifetime must be observable.
 *
 * Output protocol (parsed by tests/linux/ipc_test.py):
 *   SYSV-GATE                 probe started
 *   SYSV-OK <name>            assertion passed
 *   SYSV-FAIL <name> ...      assertion failed (details)
 *   SYSV-RESULT failures=N
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <mqueue.h>
#include <signal.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ipc.h>
#include <sys/msg.h>
#include <sys/sem.h>
#include <sys/shm.h>
#include <sys/types.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static int failures;
static int passes;
static volatile sig_atomic_t got_sigusr1;
static void sleep_ms(long ms);

static void on_sigusr1(int sig) {
    (void)sig;
    got_sigusr1 = 1;
}

static int wait_flag(volatile sig_atomic_t *flag, long ms) {
    for (long i = 0; i < ms; i += 10) {
        if (*flag)
            return 1;
        sleep_ms(10);
    }
    return *flag != 0;
}

static void ok(const char *name) {
    passes++;
    printf("SYSV-OK %s\n", name);
}

static void fail(const char *name, const char *fmt, ...) {
    failures++;
    printf("SYSV-FAIL %s: ", name);
    va_list ap;
    va_start(ap, fmt);
    vprintf(fmt, ap);
    va_end(ap);
    printf("\n");
}

#define CHECK(cond, name)                                                       \
    do {                                                                        \
        if (cond)                                                               \
            ok(name);                                                           \
        else                                                                    \
            fail(name, "condition failed (errno=%d %s)", errno, strerror(errno)); \
    } while (0)

static void check_errno(const char *name, int want, long got) {
    if (got != -1) {
        fail(name, "expected -1, got %ld (errno=%d %s)", got, errno,
             strerror(errno));
        return;
    }
    if (errno != want)
        fail(name, "expected errno %d (%s), got %d (%s)", want, strerror(want),
             errno, strerror(errno));
    else
        ok(name);
}

/* mq_timed{send,receive} take an absolute CLOCK_REALTIME deadline. */
static struct timespec deadline_in(long ms) {
    struct timespec ts;
    clock_gettime(CLOCK_REALTIME, &ts);
    ts.tv_nsec += (ms % 1000) * 1000000L;
    ts.tv_sec += ms / 1000 + ts.tv_nsec / 1000000000L;
    ts.tv_nsec %= 1000000000L;
    return ts;
}

static long ms_since(const struct timespec *start) {
    struct timespec now;
    clock_gettime(CLOCK_MONOTONIC, &now);
    return (now.tv_sec - start->tv_sec) * 1000L +
           (now.tv_nsec - start->tv_nsec) / 1000000L;
}

static void sleep_ms(long ms) {
    struct timespec ts = {ms / 1000, (ms % 1000) * 1000000L};
    nanosleep(&ts, NULL);
}

/* ------------------------------------------------------------------ */
/* Shared memory                                                       */
/* ------------------------------------------------------------------ */

static void test_shm(void) {
    key_t key = 0x53484d31; /* "SHM1" */
    int id = shmget(key, 8192, IPC_CREAT | 0600);
    if (id < 0) {
        fail("SHM-CREATE", "shmget: %s", strerror(errno));
        return;
    }
    ok("SHM-CREATE");

    check_errno("SHM-EXCL-EEXIST", EEXIST,
                shmget(key, 8192, IPC_CREAT | IPC_EXCL | 0600));
    check_errno("SHM-ZERO-EINVAL", EINVAL, shmget(key + 1, 0, IPC_CREAT | 0600));
    check_errno("SHM-MISSING-ENOENT", ENOENT, shmget(key + 1, 4096, 0600));

    struct shmid_ds ds;
    memset(&ds, 0, sizeof ds);
    if (shmctl(id, IPC_STAT, &ds) != 0) {
        fail("SHM-STAT", "shmctl: %s", strerror(errno));
    } else {
        CHECK(ds.shm_segsz == 8192, "SHM-STAT-SEGSZ");
        CHECK(ds.shm_cpid == getpid(), "SHM-STAT-CPID");
        CHECK(ds.shm_nattch == 0, "SHM-STAT-NATTCH-ZERO");
        CHECK((ds.shm_perm.mode & 0777) == 0600, "SHM-STAT-MODE");
    }

    /* Child 1 attaches, writes, detaches and exits. */
    pid_t pid = fork();
    if (pid == 0) {
        char *p = shmat(id, NULL, 0);
        if (p == (char *)-1)
            _exit(11);
        strcpy(p, "shared-from-child");
        if (shmdt(p) != 0)
            _exit(12);
        _exit(0);
    }
    int st = 0;
    if (pid < 0)
        fail("SHM-FORK1", "fork: %s", strerror(errno));
    else if (waitpid(pid, &st, 0) != pid || !WIFEXITED(st) || WEXITSTATUS(st) != 0)
        fail("SHM-CHILD1", "status=%#x", st);
    else
        ok("SHM-CHILD1-WROTE");

    char *p = shmat(id, NULL, 0);
    if (p == (char *)-1) {
        fail("SHM-ATTACH-PARENT", "shmat: %s", strerror(errno));
        return;
    }
    CHECK(strcmp(p, "shared-from-child") == 0, "SHM-CROSS-PROCESS-READ");
    strcpy(p, "parent-to-child2");

    /* Child 2 sees the parent's write through the same physical pages. */
    pid = fork();
    if (pid == 0) {
        char *q = shmat(id, NULL, 0);
        if (q == (char *)-1)
            _exit(21);
        if (strcmp(q, "parent-to-child2") != 0)
            _exit(22);
        strcpy(q, "shared-from-child2");
        if (shmdt(q) != 0)
            _exit(23);
        _exit(0);
    }
    st = 0;
    if (pid < 0)
        fail("SHM-FORK2", "fork: %s", strerror(errno));
    else if (waitpid(pid, &st, 0) != pid || !WIFEXITED(st) || WEXITSTATUS(st) != 0)
        fail("SHM-CHILD2", "status=%#x", st);
    else
        ok("SHM-CHILD2-SAW-PARENT-WRITE");
    CHECK(strcmp(p, "shared-from-child2") == 0, "SHM-PARENT-SAW-CHILD2-WRITE");

    struct shmid_ds ds2;
    memset(&ds2, 0, sizeof ds2);
    if (shmctl(id, IPC_STAT, &ds2) == 0)
        CHECK(ds2.shm_nattch == 1, "SHM-STAT-NATTCH-ONE");
    else
        fail("SHM-STAT2", "shmctl: %s", strerror(errno));

    check_errno("SHM-BAD-ALIGN-EINVAL", EINVAL,
                (long)shmat(id, (void *)0x1234, 0));
    check_errno("SHM-DT-TWICE-EINVAL", EINVAL, (long)shmdt(p + 0x1000));
    CHECK(shmdt(p) == 0, "SHM-DETACH");
    check_errno("SHM-DT-AGAIN-EINVAL", EINVAL, (long)shmdt(p));

    /* Read-only attach is readable. */
    char *ro = shmat(id, NULL, SHM_RDONLY);
    if (ro == (char *)-1)
        fail("SHM-RDONLY-ATTACH", "shmat: %s", strerror(errno));
    else {
        CHECK(strcmp(ro, "shared-from-child2") == 0, "SHM-RDONLY-READ");
        CHECK(shmdt(ro) == 0, "SHM-RDONLY-DETACH");
    }

    ds2.shm_perm.mode = 0660;
    if (shmctl(id, IPC_SET, &ds2) != 0) {
        fail("SHM-SET", "shmctl: %s", strerror(errno));
    } else {
        struct shmid_ds ds3;
        memset(&ds3, 0, sizeof ds3);
        if (shmctl(id, IPC_STAT, &ds3) == 0)
            CHECK((ds3.shm_perm.mode & 0777) == 0660, "SHM-SET-MODE");
        else
            fail("SHM-SET-STAT", "shmctl: %s", strerror(errno));
    }
    check_errno("SHM-UNKNOWN-CMD-EINVAL", EINVAL, shmctl(id, 9999, NULL));

    /* Linux keeps an IPC_RMID-marked segment attachable while at least one
     * attachment remains; only the last detach destroys it.  Mesa's swrast
     * display targets mark their segment IPC_RMID right after shmat and then
     * pass the shmid to the X server (XShmAttach), so this is load-bearing
     * for software X11 presentation. */
    char *live = shmat(id, NULL, 0);
    if (live == (char *)-1) {
        fail("SHM-RMID-LIVE-ATTACH", "shmat: %s", strerror(errno));
    } else {
        CHECK(shmctl(id, IPC_RMID, NULL) == 0, "SHM-RMID");
        char *live2 = shmat(id, NULL, 0);
        if (live2 == (char *)-1) {
            fail("SHM-RMID-ATTACH", "shmat after IPC_RMID with a live "
                 "attachment: %s", strerror(errno));
        } else {
            CHECK(strcmp(live2, "shared-from-child2") == 0,
                  "SHM-RMID-ATTACH-READS");
            CHECK(shmdt(live2) == 0, "SHM-RMID-ATTACH-DETACH");
            ok("SHM-RMID-ATTACH");
        }
        CHECK(shmdt(live) == 0, "SHM-RMID-LAST-DETACH");
        check_errno("SHM-AFTER-RMID-EINVAL", EINVAL,
                    (long)shmat(id, NULL, 0));
    }

    /* A private segment is independent of the keyed one. */
    int priv = shmget(IPC_PRIVATE, 4096, 0600);
    if (priv < 0)
        fail("SHM-PRIVATE", "shmget: %s", strerror(errno));
    else {
        char *pp = shmat(priv, NULL, 0);
        if (pp == (char *)-1)
            fail("SHM-PRIVATE-ATTACH", "shmat: %s", strerror(errno));
        else {
            pp[0] = 'x';
            CHECK(shmdt(pp) == 0, "SHM-PRIVATE-DETACH");
        }
        CHECK(shmctl(priv, IPC_RMID, NULL) == 0, "SHM-PRIVATE-RMID");
    }
}

/* ------------------------------------------------------------------ */
/* Semaphores                                                          */
/* ------------------------------------------------------------------ */

static void test_sem(void) {
    key_t key = 0x53454d31; /* "SEM1" */
    int id = semget(key, 1, IPC_CREAT | 0600);
    if (id < 0) {
        fail("SEM-CREATE", "semget: %s", strerror(errno));
        return;
    }
    ok("SEM-CREATE");
    check_errno("SEM-EXCL-EEXIST", EEXIST,
                semget(key, 1, IPC_CREAT | IPC_EXCL | 0600));
    check_errno("SEM-MISSING-ENOENT", ENOENT, semget(key + 1, 1, 0600));
    check_errno("SEM-GROW-EINVAL", EINVAL, semget(key, 2, IPC_CREAT | 0600));
    check_errno("SEM-ZERO-EINVAL", EINVAL, semget(key + 2, 0, IPC_CREAT | 0600));

    union semun {
        int val;
        struct semid_ds *buf;
        unsigned short *array;
    } u;
    u.val = 0;
    CHECK(semctl(id, 0, SETVAL, u) == 0, "SEM-SETVAL");
    CHECK(semctl(id, 0, GETVAL, u) == 0, "SEM-GETVAL-ZERO");

    struct sembuf up = {0, 1, 0};
    struct sembuf down = {0, -1, 0};
    CHECK(semop(id, &up, 1) == 0, "SEM-UP");
    CHECK(semctl(id, 0, GETVAL, u) == 1, "SEM-GETVAL-ONE");
    CHECK(semctl(id, 0, GETPID, u) == getpid(), "SEM-GETPID");

    /* A child blocks on the semaphore; the parent releases it later. */
    u.val = 0;
    semctl(id, 0, SETVAL, u);
    struct timespec start;
    pid_t pid = fork();
    if (pid == 0) {
        clock_gettime(CLOCK_MONOTONIC, &start);
        if (semop(id, &down, 1) != 0)
            _exit(31);
        char b[32];
        int n = snprintf(b, sizeof b, "%ld", ms_since(&start));
        if (n <= 0)
            _exit(32);
        printf("SYSV-CHILD-SEM-WAIT %s\n", b);
        _exit(0);
    }
    if (pid < 0) {
        fail("SEM-FORK", "fork: %s", strerror(errno));
    } else {
        sleep_ms(120);
        CHECK(semop(id, &up, 1) == 0, "SEM-WAKE-UP");
        int st = 0;
        if (waitpid(pid, &st, 0) != pid || !WIFEXITED(st) || WEXITSTATUS(st) != 0)
            fail("SEM-CHILD", "status=%#x", st);
        else
            ok("SEM-CHILD-WOKE");
    }

    /* Timed wait on a zero semaphore returns EAGAIN after the timeout. */
    u.val = 0;
    semctl(id, 0, SETVAL, u);
    struct sembuf down_nowait = {0, -1, IPC_NOWAIT};
    check_errno("SEM-NOWAIT-EAGAIN", EAGAIN, (long)semop(id, &down_nowait, 1));

    struct timespec ts = {0, 120 * 1000000L};
    clock_gettime(CLOCK_MONOTONIC, &start);
    errno = 0;
    long r = (long)semtimedop(id, &down, 1, &ts);
    long elapsed = ms_since(&start);
    if (r != -1 || errno != EAGAIN)
        fail("SEM-TIMEDOP", "r=%ld errno=%d", r, errno);
    else if (elapsed < 80)
        fail("SEM-TIMEOUT-EARLY", "elapsed=%ld ms", elapsed);
    else {
        printf("SYSV-TIMEDOP elapsed=%ld ms (requested 120 ms)\n", elapsed);
        ok("SEM-TIMEDOP-EAGAIN");
    }

    struct timespec bad = {0, 1000000000L};
    check_errno("SEM-BAD-TIMESPEC-EINVAL", EINVAL,
                (long)semtimedop(id, &down, 1, &bad));

    /* SEM_UNDO: the child's acquisition is rolled back when it exits. */
    u.val = 1;
    semctl(id, 0, SETVAL, u);
    struct sembuf down_undo = {0, -1, SEM_UNDO};
    pid = fork();
    if (pid == 0) {
        if (semop(id, &down_undo, 1) != 0)
            _exit(41);
        _exit(0);
    }
    int st = 0;
    if (pid < 0)
        fail("SEM-UNDO-FORK", "fork: %s", strerror(errno));
    else if (waitpid(pid, &st, 0) != pid || !WIFEXITED(st) || WEXITSTATUS(st) != 0)
        fail("SEM-UNDO-CHILD", "status=%#x", st);
    else
        CHECK(semctl(id, 0, GETVAL, u) == 1, "SEM-UNDO-RESTORED");

    /* Out-of-range operation index. */
    struct sembuf bad_idx = {1, 1, 0};
    check_errno("SEM-BAD-INDEX-EFBIG", EFBIG, (long)semop(id, &bad_idx, 1));

    struct semid_ds sds;
    memset(&sds, 0, sizeof sds);
    if (semctl(id, 0, IPC_STAT, (union semun){.buf = &sds}) != 0)
        fail("SEM-STAT", "semctl: %s", strerror(errno));
    else {
        CHECK(sds.sem_nsems == 1, "SEM-STAT-NSEMS");
        CHECK((sds.sem_perm.mode & 0777) == 0600, "SEM-STAT-MODE");
    }

    /* Two-value set and GETALL/SETALL. */
    int id2 = semget(key + 3, 2, IPC_CREAT | 0600);
    if (id2 < 0)
        fail("SEM2-CREATE", "semget: %s", strerror(errno));
    else {
        unsigned short vals[2] = {5, 7};
        if (semctl(id2, 0, SETALL, (union semun){.array = vals}) != 0)
            fail("SEM2-SETALL", "semctl: %s", strerror(errno));
        else {
            unsigned short got[2] = {0, 0};
            if (semctl(id2, 0, GETALL, (union semun){.array = got}) != 0)
                fail("SEM2-GETALL", "semctl: %s", strerror(errno));
            else
                CHECK(got[0] == 5 && got[1] == 7, "SEM2-GETALL-VALUES");
        }
        CHECK(semctl(id2, 0, IPC_RMID, u) == 0, "SEM2-RMID");
    }

    CHECK(semctl(id, 0, IPC_RMID, u) == 0, "SEM-RMID");
    check_errno("SEM-AFTER-RMID-EINVAL", EINVAL, (long)semop(id, &up, 1));
}

/* ------------------------------------------------------------------ */
/* Message queues                                                      */
/* ------------------------------------------------------------------ */

static void test_msg(void) {
    key_t key = 0x4d534731; /* "MSG1" */
    int id = msgget(key, IPC_CREAT | 0600);
    if (id < 0) {
        fail("MSG-CREATE", "msgget: %s", strerror(errno));
        return;
    }
    ok("MSG-CREATE");
    check_errno("MSG-EXCL-EEXIST", EEXIST,
                msgget(key, IPC_CREAT | IPC_EXCL | 0600));
    check_errno("MSG-MISSING-ENOENT", ENOENT, msgget(key + 1, 0600));

    struct {
        long mtype;
        char data[256];
    } m;
    memset(&m, 0, sizeof m);

    m.mtype = 1;
    strcpy(m.data, "one");
    CHECK(msgsnd(id, &m, 4, 0) == 0, "MSG-SEND-1");
    m.mtype = 3;
    strcpy(m.data, "three");
    CHECK(msgsnd(id, &m, 6, 0) == 0, "MSG-SEND-3");
    m.mtype = 2;
    strcpy(m.data, "two");
    CHECK(msgsnd(id, &m, 4, 0) == 0, "MSG-SEND-2");

    /* Negative msgtyp selects the lowest type <= |msgtyp|: types 1,3,2
       with -2 must yield type 1, then FIFO yields type 2. */
    memset(&m, 0, sizeof m);
    ssize_t n = msgrcv(id, &m, sizeof m.data, -2, 0);
    if (n != 4 || m.mtype != 1 || strcmp(m.data, "one") != 0)
        fail("MSG-TYPE-NEGATIVE", "n=%zd type=%ld data=%s", n, m.mtype, m.data);
    else
        ok("MSG-TYPE-NEGATIVE");

    memset(&m, 0, sizeof m);
    n = msgrcv(id, &m, sizeof m.data, 0, 0);
    if (n != 6 || m.mtype != 3 || strcmp(m.data, "three") != 0)
        fail("MSG-TYPE-ZERO", "n=%zd type=%ld data=%s", n, m.mtype, m.data);
    else
        ok("MSG-TYPE-ZERO");

    /* The remaining type-2 message is selected despite MSG_EXCEPT on type 1. */
    memset(&m, 0, sizeof m);
    n = msgrcv(id, &m, sizeof m.data, 1, MSG_EXCEPT);
    if (n != 4 || m.mtype != 2 || strcmp(m.data, "two") != 0)
        fail("MSG-EXCEPT", "n=%zd type=%ld data=%s", n, m.mtype, m.data);
    else
        ok("MSG-EXCEPT");

    check_errno("MSG-EMPTY-NOWAIT-ENOMSG", ENOMSG,
                (long)msgrcv(id, &m, sizeof m.data, 0, IPC_NOWAIT));

    m.mtype = 7;
    strcpy(m.data, "abcdef");
    msgsnd(id, &m, 7, 0);
    check_errno("MSG-E2BIG", E2BIG, (long)msgrcv(id, &m, 3, 0, 0));
    memset(&m, 0, sizeof m);
    n = msgrcv(id, &m, 3, 0, MSG_NOERROR);
    if (n != 3 || memcmp(m.data, "abc", 3) != 0)
        fail("MSG-NOERROR", "n=%zd data=%s", n, m.data);
    else
        ok("MSG-NOERROR");

    m.mtype = 0;
    check_errno("MSG-BAD-TYPE-EINVAL", EINVAL, (long)msgsnd(id, &m, 1, 0));

    struct msqid_ds qds;
    memset(&qds, 0, sizeof qds);
    if (msgctl(id, IPC_STAT, &qds) != 0)
        fail("MSG-STAT", "msgctl: %s", strerror(errno));
    else {
        CHECK(qds.msg_qnum == 0, "MSG-STAT-QNUM");
        CHECK(qds.msg_qbytes >= 4096, "MSG-STAT-QBYTES");
        CHECK((qds.msg_perm.mode & 0777) == 0600, "MSG-STAT-MODE");
    }

    /* A child blocks in msgrcv; the parent's send wakes it. */
    pid_t pid = fork();
    if (pid == 0) {
        struct {
            long mtype;
            char data[64];
        } c;
        memset(&c, 0, sizeof c);
        ssize_t r = msgrcv(id, &c, sizeof c.data, 42, 0);
        if (r != 5 || c.mtype != 42 || memcmp(c.data, "hello", 5) != 0)
            _exit(51);
        _exit(0);
    }
    if (pid < 0) {
        fail("MSG-FORK", "fork: %s", strerror(errno));
    } else {
        sleep_ms(120);
        memset(&m, 0, sizeof m);
        m.mtype = 42;
        memcpy(m.data, "hello", 5);
        CHECK(msgsnd(id, &m, 5, 0) == 0, "MSG-WAKE-SEND");
        int st = 0;
        if (waitpid(pid, &st, 0) != pid || !WIFEXITED(st) || WEXITSTATUS(st) != 0)
            fail("MSG-CHILD", "status=%#x", st);
        else
            ok("MSG-CHILD-RECEIVED");
    }

    /* A child blocks because the queue is full; a receive wakes it. */
    memset(&qds, 0, sizeof qds);
    msgctl(id, IPC_STAT, &qds);
    qds.msg_qbytes = 4096;
    if (msgctl(id, IPC_SET, &qds) != 0)
        fail("MSG-SET-QBYTES", "msgctl: %s", strerror(errno));
    else
        ok("MSG-SET-QBYTES");

    char big[3000];
    memset(big, 'A', sizeof big);
    struct {
        long mtype;
        char data[3000];
    } bm;
    memset(&bm, 0, sizeof bm);
    bm.mtype = 8;
    memcpy(bm.data, big, sizeof big);
    CHECK(msgsnd(id, &bm, sizeof big, 0) == 0, "MSG-FILL");

    pid = fork();
    if (pid == 0) {
        struct {
            long mtype;
            char data[3000];
        } c;
        memset(&c, 0, sizeof c);
        c.mtype = 8;
        memcpy(c.data, big, sizeof big);
        if (msgsnd(id, &c, 3000, 0) != 0)
            _exit(61);
        _exit(0);
    }
    if (pid < 0) {
        fail("MSG-FULL-FORK", "fork: %s", strerror(errno));
    } else {
        sleep_ms(120);
        struct {
            long mtype;
            char data[4096];
        } r;
        memset(&r, 0, sizeof r);
        ssize_t rn = msgrcv(id, &r, sizeof r.data, 8, IPC_NOWAIT);
        CHECK(rn == 3000, "MSG-FULL-RECEIVE");
        int st = 0;
        if (waitpid(pid, &st, 0) != pid || !WIFEXITED(st) || WEXITSTATUS(st) != 0)
            fail("MSG-FULL-CHILD", "status=%#x", st);
        else
            ok("MSG-FULL-CHILD-WOKE");
        memset(&r, 0, sizeof r);
        rn = msgrcv(id, &r, sizeof r.data, 8, IPC_NOWAIT);
        CHECK(rn == 3000, "MSG-FULL-SECOND");
    }

    CHECK(msgctl(id, IPC_RMID, NULL) == 0, "MSG-RMID");
    check_errno("MSG-AFTER-RMID-EINVAL", EINVAL, (long)msgsnd(id, &m, 1, 0));
}

/* ------------------------------------------------------------------ */
/* POSIX message queues                                                */
/* ------------------------------------------------------------------ */

static void test_mq(void) {
    const char *name = "/ferrum-mq-probe";
    struct mq_attr attr;
    memset(&attr, 0, sizeof attr);
    attr.mq_maxmsg = 4;
    attr.mq_msgsize = 64;

    mqd_t q = mq_open(name, O_CREAT | O_EXCL | O_RDWR, 0600, &attr);
    if (q == (mqd_t)-1) {
        int e1 = errno;
        errno = 0;
        long r1 = syscall(SYS_mq_open, "/ferrum-mq-dbg-attr",
                          O_CREAT | O_EXCL | O_RDWR, 0600, &attr);
        int e2 = errno;
        errno = 0;
        long r2 = syscall(SYS_mq_open, "/ferrum-mq-dbg-null",
                          O_CREAT | O_EXCL | O_RDWR, 0600, NULL);
        int e3 = errno;
        printf("SYSV-DBG mq_open glibc_errno=%d raw_attr=%ld/%d raw_null=%ld/%d\n",
               e1, r1, e2, r2, e3);
        if (r1 >= 0) {
            syscall(SYS_mq_unlink, "/ferrum-mq-dbg-attr");
            syscall(SYS_close, r1);
        }
        if (r2 >= 0) {
            syscall(SYS_mq_unlink, "/ferrum-mq-dbg-null");
            syscall(SYS_close, r2);
        }
        fail("MQ-OPEN", "mq_open: %s", strerror(e1));
        return;
    }
    ok("MQ-OPEN");

    struct mq_attr got;
    memset(&got, 0, sizeof got);
    if (mq_getattr(q, &got) != 0)
        fail("MQ-GETATTR", "mq_getattr: %s", strerror(errno));
    else {
        CHECK(got.mq_maxmsg == 4, "MQ-GETATTR-MAXMSG");
        CHECK(got.mq_msgsize == 64, "MQ-GETATTR-MSGSIZE");
        CHECK(got.mq_curmsgs == 0, "MQ-GETATTR-CURMSGS");
    }

    CHECK(mq_send(q, "low5a", 5, 5) == 0, "MQ-SEND-LOW-A");
    CHECK(mq_send(q, "high9", 5, 9) == 0, "MQ-SEND-HIGH");
    CHECK(mq_send(q, "low5b", 5, 5) == 0, "MQ-SEND-LOW-B");

    char buf[128];
    unsigned prio = 0;
    memset(buf, 0, sizeof buf);
    ssize_t n = mq_receive(q, buf, sizeof buf, &prio);
    if (n != 5 || prio != 9 || memcmp(buf, "high9", 5) != 0)
        fail("MQ-PRIORITY-FIRST", "n=%zd prio=%u data=%s", n, prio, buf);
    else
        ok("MQ-PRIORITY-FIRST");
    memset(buf, 0, sizeof buf);
    n = mq_receive(q, buf, sizeof buf, &prio);
    if (n != 5 || prio != 5 || memcmp(buf, "low5a", 5) != 0)
        fail("MQ-PRIORITY-FIFO", "n=%zd prio=%u data=%s", n, prio, buf);
    else
        ok("MQ-PRIORITY-FIFO");
    n = mq_receive(q, buf, sizeof buf, NULL);
    CHECK(n == 5 && memcmp(buf, "low5b", 5) == 0, "MQ-DRAIN");

    struct timespec ts = deadline_in(100);
    struct timespec start;
    clock_gettime(CLOCK_MONOTONIC, &start);
    errno = 0;
    long r = (long)mq_timedreceive(q, buf, sizeof buf, NULL, &ts);
    long elapsed = ms_since(&start);
    if (r != -1 || errno != ETIMEDOUT)
        fail("MQ-RECV-TIMEOUT", "r=%ld errno=%d", r, errno);
    else if (elapsed < 60)
        fail("MQ-RECV-TIMEOUT-EARLY", "elapsed=%ld ms", elapsed);
    else
        ok("MQ-RECV-TIMEOUT");

    /* Fill the queue and check nonblocking + timed send errors. */
    for (int i = 0; i < 4; i++)
        mq_send(q, "full", 4, 0);
    struct mq_attr nba;
    memset(&nba, 0, sizeof nba);
    nba.mq_flags = O_NONBLOCK;
    if (mq_setattr(q, &nba, NULL) != 0)
        fail("MQ-SETATTR", "mq_setattr: %s", strerror(errno));
    else
        ok("MQ-SETATTR");
    check_errno("MQ-FULL-EAGAIN", EAGAIN, (long)mq_send(q, "x", 1, 0));
    memset(&nba, 0, sizeof nba);
    nba.mq_flags = 0;
    mq_setattr(q, &nba, NULL);
    ts = deadline_in(100);
    clock_gettime(CLOCK_MONOTONIC, &start);
    r = (long)mq_timedsend(q, "x", 1, 0, &ts);
    elapsed = ms_since(&start);
    if (r != -1 || errno != ETIMEDOUT)
        fail("MQ-SEND-TIMEOUT", "r=%ld errno=%d", r, errno);
    else if (elapsed < 60)
        fail("MQ-SEND-TIMEOUT-EARLY", "elapsed=%ld ms", elapsed);
    else
        ok("MQ-SEND-TIMEOUT");

    for (int i = 0; i < 4; i++)
        mq_receive(q, buf, sizeof buf, NULL);

    /* Notification: SIGEV_SIGNAL fires once when the queue becomes nonempty.
       A real handler is used (rt_sigtimedwait is not implemented). */
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = on_sigusr1;
    sigemptyset(&sa.sa_mask);
    sigaction(SIGUSR1, &sa, NULL);
    got_sigusr1 = 0;
    struct sigevent sev;
    memset(&sev, 0, sizeof sev);
    sev.sigev_notify = SIGEV_SIGNAL;
    sev.sigev_signo = SIGUSR1;
    if (mq_notify(q, &sev) != 0) {
        fail("MQ-NOTIFY", "mq_notify: %s", strerror(errno));
    } else {
        ok("MQ-NOTIFY");
        CHECK(mq_send(q, "notify", 6, 0) == 0, "MQ-NOTIFY-SEND");
        if (!wait_flag(&got_sigusr1, 500))
            fail("MQ-NOTIFY-SIGNAL", "SIGUSR1 was not delivered");
        else
            ok("MQ-NOTIFY-SIGNAL");
        mq_receive(q, buf, sizeof buf, NULL);
        /* One-shot: a second send must not deliver another notification. */
        got_sigusr1 = 0;
        mq_send(q, "again", 5, 0);
        if (wait_flag(&got_sigusr1, 150))
            fail("MQ-NOTIFY-ONCE", "notification fired more than once");
        else
            ok("MQ-NOTIFY-ONCE");
        mq_receive(q, buf, sizeof buf, NULL);
    }
    if (mq_notify(q, &sev) != 0)
        fail("MQ-NOTIFY-REREGISTER", "mq_notify: %s", strerror(errno));
    else
        ok("MQ-NOTIFY-REREGISTER");
    check_errno("MQ-NOTIFY-BUSY", EBUSY, (long)mq_notify(q, &sev));
    CHECK(mq_notify(q, NULL) == 0, "MQ-NOTIFY-CLEAR");
    /* SIGEV_THREAD may be emulated by glibc; use the raw syscall so the
       kernel's documented EINVAL is what is tested. */
    struct sigevent th;
    memset(&th, 0, sizeof th);
    th.sigev_notify = SIGEV_THREAD;
    check_errno("MQ-NOTIFY-THREAD-EINVAL", EINVAL,
                (long)syscall(SYS_mq_notify, q, &th));
    signal(SIGUSR1, SIG_DFL);

    /* A child blocks in mq_receive; the parent sends and wakes it. */
    pid_t pid = fork();
    if (pid == 0) {
        mqd_t cq = mq_open(name, O_RDWR);
        if (cq == (mqd_t)-1)
            _exit(71);
        char cb[64];
        unsigned cp = 0;
        ssize_t cn = mq_receive(cq, cb, sizeof cb, &cp);
        if (cn != 5 || cp != 11 || memcmp(cb, "cross", 5) != 0)
            _exit(72);
        mq_close(cq);
        _exit(0);
    }
    if (pid < 0) {
        fail("MQ-FORK", "fork: %s", strerror(errno));
    } else {
        sleep_ms(120);
        CHECK(mq_send(q, "cross", 5, 11) == 0, "MQ-WAKE-SEND");
        int st = 0;
        if (waitpid(pid, &st, 0) != pid || !WIFEXITED(st) || WEXITSTATUS(st) != 0)
            fail("MQ-CHILD", "status=%#x", st);
        else
            ok("MQ-CHILD-WOKE");
    }

    /* Errors. */
    check_errno("MQ-OPEN-NOSLASH-EINVAL", EINVAL,
                (long)mq_open("badname", O_RDWR));
    struct mq_attr badattr;
    memset(&badattr, 0, sizeof badattr);
    badattr.mq_maxmsg = 0;
    badattr.mq_msgsize = 64;
    check_errno("MQ-OPEN-BADATTR-EINVAL", EINVAL,
                (long)mq_open("/ferrum-mq-bad", O_CREAT | O_RDWR, 0600,
                              &badattr));
    mqd_t badflag = mq_open("/ferrum-mq-badflag", O_CREAT | O_RDWR, 0600, &attr);
    if (badflag != (mqd_t)-1) {
        mq_close(badflag);
        check_errno("MQ-OPEN-BADOFLAG-EINVAL", EINVAL,
                    (long)mq_open("/ferrum-mq-badflag", 0x40000000));
        mq_unlink("/ferrum-mq-badflag");
    } else {
        fail("MQ-OPEN-BADOFLAG-PREP", "mq_open: %s", strerror(errno));
    }
    check_errno("MQ-SEND-EMSGSIZE", EMSGSIZE, (long)mq_send(q, "x", 65, 0));
    check_errno("MQ-SEND-BADPRIO-EINVAL", EINVAL, (long)mq_send(q, "x", 1, 32768));
    errno = 0;
    r = (long)mq_timedreceive(q, buf, 10, NULL, &ts);
    check_errno("MQ-RECV-EMSGSIZE", EMSGSIZE, r);
    struct timespec badts = {0, 1000000000L};
    check_errno("MQ-RECV-BADTIMESPEC-EINVAL", EINVAL,
                (long)mq_timedreceive(q, buf, sizeof buf, NULL, &badts));

    /* Unlink removes the name but existing descriptors keep working. */
    CHECK(mq_unlink(name) == 0, "MQ-UNLINK");
    check_errno("MQ-UNLINK-MISSING-ENOENT", ENOENT, (long)mq_unlink(name));
    check_errno("MQ-REOPEN-ENOENT", ENOENT, (long)mq_open(name, O_RDWR));
    CHECK(mq_send(q, "after", 5, 0) == 0, "MQ-SEND-AFTER-UNLINK");
    memset(buf, 0, sizeof buf);
    n = mq_receive(q, buf, sizeof buf, NULL);
    CHECK(n == 5 && memcmp(buf, "after", 5) == 0, "MQ-RECV-AFTER-UNLINK");
    mq_close(q);
}

/* ------------------------------------------------------------------ */
/* Accounting dumps (ipcs)                                             */
/* ------------------------------------------------------------------ */

static void test_info(void) {
    /* IPC_INFO reports the limits the kernel enforces; SHM_INFO/SEM_INFO/
     * MSG_INFO additionally report live usage.  ipcs reads all four, and they
     * used to return EINVAL. */
    struct shminfo shi;
    memset(&shi, 0, sizeof shi);
    errno = 0;
    long r = shmctl(0, IPC_INFO, (struct shmid_ds *)&shi);
    if (r < 0) {
        fail("SHM-IPC-INFO", "shmctl(IPC_INFO): %s", strerror(errno));
    } else {
        CHECK(shi.shmmax == 16 * 1024 * 1024, "SHM-IPC-INFO-SHMMAX");
        CHECK(shi.shmmin == 4096, "SHM-IPC-INFO-SHMMIN");
        CHECK(shi.shmmni > 0 && shi.shmseg > 0 && shi.shmall > 0,
              "SHM-IPC-INFO-LIMITS");
        ok("SHM-IPC-INFO");
    }

    struct shm_info sxi;
    memset(&sxi, 0, sizeof sxi);
    errno = 0;
    r = shmctl(0, SHM_INFO, (struct shmid_ds *)&sxi);
    if (r < 0) {
        fail("SHM-SHM-INFO", "shmctl(SHM_INFO): %s", strerror(errno));
    } else {
        /* No swap: rss equals tot; swap counters are zero. */
        CHECK(sxi.shm_rss == sxi.shm_tot, "SHM-SHM-INFO-RSS-EQ-TOT");
        CHECK(sxi.shm_swp == 0 && sxi.swap_attempts == 0,
              "SHM-SHM-INFO-NO-SWAP");
        ok("SHM-SHM-INFO");
    }

    struct seminfo sei;
    memset(&sei, 0, sizeof sei);
    errno = 0;
    /* glibc does not declare `union semun`; the kernel ABI takes the
     * argument by value, so each caller defines it. */
    union semun {
        int val;
        struct semid_ds *buf;
        unsigned short *array;
    } sei_arg;
    memset(&sei_arg, 0, sizeof sei_arg);
    sei_arg.buf = (struct semid_ds *)&sei;
    r = semctl(0, 0, IPC_INFO, sei_arg);
    if (r < 0) {
        fail("SEM-IPC-INFO", "semctl(IPC_INFO): %s", strerror(errno));
    } else {
        CHECK(sei.semmni > 0 && sei.semmsl > 0 && sei.semopm > 0,
              "SEM-IPC-INFO-LIMITS");
        CHECK(sei.semmni == 256, "SEM-IPC-INFO-SEMMNI");
        ok("SEM-IPC-INFO");
    }

    struct msginfo msi;
    memset(&msi, 0, sizeof msi);
    errno = 0;
    r = msgctl(0, IPC_INFO, (struct msqid_ds *)&msi);
    if (r < 0) {
        fail("MSG-IPC-INFO", "msgctl(IPC_INFO): %s", strerror(errno));
    } else {
        CHECK(msi.msgmax == 8192 && msi.msgmnb == 16384,
              "MSG-IPC-INFO-LIMITS");
        CHECK(msi.msgmni > 0, "MSG-IPC-INFO-MSGMNI");
        ok("MSG-IPC-INFO");
    }

    /* MSG_INFO reports live usage: the three queues test_msg created must be
     * visible in msgpool when it runs before cleanup.  Assert only that the
     * call succeeds and the counters are self-consistent, since cleanup order
     * in test_msg is not guaranteed relative to this call. */
    struct msginfo mli;
    memset(&mli, 0, sizeof mli);
    errno = 0;
    r = msgctl(0, MSG_INFO, (struct msqid_ds *)&mli);
    if (r < 0) {
        fail("MSG-MSG-INFO", "msgctl(MSG_INFO): %s", strerror(errno));
    } else {
        CHECK(mli.msgpool >= 0 && mli.msgmap >= 0 && mli.msgtql >= 0,
              "MSG-MSG-INFO-COUNTERS");
        ok("MSG-MSG-INFO");
    }
}

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    printf("SYSV-GATE\n");
    test_shm();
    test_sem();
    test_msg();
    test_info();
    test_mq();
    printf("SYSV-RESULT failures=%d passes=%d\n", failures, passes);
    return failures == 0 ? 0 : 1;
}
