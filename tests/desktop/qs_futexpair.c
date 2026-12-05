/* qs_futexpair: a real block/wake pair, main thread waiting and a child
 * thread waking, which is the shape Qt::BlockingQueuedConnection uses.
 *
 * qs_futexprobe only tested timeouts and a wake with no sleeper.  A lost
 * wake between "value checked" and "task published as sleeping" leaves the
 * waiter asleep forever, which is exactly the observed stall.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <linux/futex.h>
#include <pthread.h>
#include <stdio.h>
#include <string.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

static int futex(int *uaddr, int op, int val, const struct timespec *to)
{
    return (int)syscall(SYS_futex, uaddr, op, val, to, NULL, 0);
}

static volatile int word;
static volatile int child_ready;

static void *child(void *arg)
{
    (void)arg;
    struct timespec ts = {0, 200 * 1000 * 1000};
    nanosleep(&ts, NULL);
    printf("QS-FPAIR child waking word=%d\n", word);
    fflush(stdout);
    word = 1;
    int n = futex((int *)&word, FUTEX_WAKE, 1, NULL);
    printf("QS-FPAIR wake n=%d\n", n);
    fflush(stdout);
    child_ready = 1;
    return NULL;
}

int main(void)
{
    pthread_t t;
    pthread_create(&t, NULL, child, NULL);

    printf("QS-FPAIR main waiting\n");
    fflush(stdout);
    /* The value is 0 here; the child sets it to 1 before waking.  A correct
     * futex returns EAGAIN if the value changed before the sleep, and Qt's
     * loop re-checks the counter.  Here the value only changes after 200 ms,
     * so this call must actually park. */
    int rc = futex((int *)&word, FUTEX_WAIT, 0, NULL);
    printf("QS-FPAIR wait rc=%d errno=%d (%s)\n", rc, errno, strerror(errno));
    fflush(stdout);

    pthread_join(t, NULL);
    printf("QS-FPAIR DONE\n");
    return 0;
}
