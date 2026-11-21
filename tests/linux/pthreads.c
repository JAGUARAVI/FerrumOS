/*
 * Static glibc pthread smoke test for the FerrumOS Linux ABI.
 *
 * Four threads atomically increment one counter 10000 times each, then join.
 * A pthread mutex/condvar gate also exercises futex wait/wake and
 * broadcast before the increments start.  Expected output:
 *
 *   THREADS-GATE 4
 *   THREADS-OK 40000
 *   CONDVAR-OK 4
 */
#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <stdio.h>
#include <stdatomic.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

#define NTHREADS 4
#define ITERS 10000

static _Atomic int counter;
static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
/* Separate condvars: main is the only waiter on `arrived_cv`, workers are
 * the only waiters on `gate_cv`.  One shared condvar would let a worker's
 * signal wake another worker instead of main. */
static pthread_cond_t arrived_cv = PTHREAD_COND_INITIALIZER;
static pthread_cond_t gate_cv = PTHREAD_COND_INITIALIZER;
static int arrived;
static int gate_open;
static int tids[NTHREADS];
static int tls_bad;
/* Per-thread TLS: the scheduler must restore each thread's FS base across the
 * condvar context switches, or these values are clobbered. */
static __thread int tls_slot;

static void *worker(void *arg)
{
    int id = (int)(long)arg;

    tls_slot = id + 1;
    pthread_mutex_lock(&lock);
    tids[id] = (int)syscall(SYS_gettid);
    arrived++;
    pthread_cond_signal(&arrived_cv);
    while (!gate_open)
        pthread_cond_wait(&gate_cv, &lock);
    pthread_mutex_unlock(&lock);

    /* We were switched out inside cond_wait; TLS must still be ours. */
    if (tls_slot != id + 1)
        __atomic_store_n(&tls_bad, 1, __ATOMIC_SEQ_CST);

    for (int i = 0; i < ITERS; i++)
        __atomic_fetch_add(&counter, 1, __ATOMIC_SEQ_CST);
    return (void *)0x1234;
}

int main(void)
{
    pthread_t th[NTHREADS];
    pthread_attr_t attr;
    int created = 0;

    pthread_attr_init(&attr);
    /* The low 4..16 MiB Linux window must also hold thread stacks. */
    pthread_attr_setstacksize(&attr, 128 * 1024);

    for (int i = 0; i < NTHREADS; i++) {
        int rc = pthread_create(&th[i], &attr, worker, (void *)(long)i);
        if (rc != 0) {
            printf("THREADS-CREATE-FAIL %d %d\n", i, rc);
            return 1;
        }
        created++;
    }

    pthread_mutex_lock(&lock);
    while (arrived < NTHREADS)
        pthread_cond_wait(&arrived_cv, &lock);
    gate_open = 1;
    pthread_cond_broadcast(&gate_cv);
    pthread_mutex_unlock(&lock);
    printf("THREADS-GATE %d\n", arrived);

    /* Distinct TIDs, and none may equal the thread-group pid. */
    pid_t pid = getpid();
    for (int i = 0; i < NTHREADS; i++) {
        if (tids[i] == 0 || tids[i] == pid) {
            printf("TID-FAIL %d %d %d\n", i, tids[i], pid);
            return 1;
        }
        for (int j = 0; j < i; j++) {
            if (tids[i] == tids[j]) {
                printf("TID-DUP %d %d\n", i, tids[i]);
                return 1;
            }
        }
    }
    printf("TID-OK pid=%d tids=%d,%d,%d,%d\n",
           pid, tids[0], tids[1], tids[2], tids[3]);

    for (int i = 0; i < created; i++) {
        void *ret = 0;
        int rc = pthread_join(th[i], &ret);
        if (rc != 0) {
            printf("THREADS-JOIN-FAIL %d %d\n", i, rc);
            return 1;
        }
        if (ret != (void *)0x1234) {
            printf("THREADS-RET-FAIL %d %p\n", i, ret);
            return 1;
        }
    }

    int total = __atomic_load_n(&counter, __ATOMIC_SEQ_CST);
    printf("THREADS-OK %d\n", total);
    if (total != NTHREADS * ITERS)
        return 1;
    if (__atomic_load_n(&tls_bad, __ATOMIC_SEQ_CST))
        return 1;
    printf("TLS-OK\n");
    printf("CONDVAR-OK %d\n", arrived);

    /* Absolute-time futex wait with no signaller must time out, not hang. */
    struct timespec ts;
    clock_gettime(CLOCK_REALTIME, &ts);
    ts.tv_nsec += 50 * 1000 * 1000;
    if (ts.tv_nsec >= 1000000000) {
        ts.tv_sec += 1;
        ts.tv_nsec -= 1000000000;
    }
    pthread_mutex_lock(&lock);
    int rc = pthread_cond_timedwait(&arrived_cv, &lock, &ts);
    pthread_mutex_unlock(&lock);
    if (rc != ETIMEDOUT) {
        printf("TIMEDWAIT-FAIL %d\n", rc);
        return 1;
    }
    printf("TIMEDWAIT-OK\n");
    return 0;
}
