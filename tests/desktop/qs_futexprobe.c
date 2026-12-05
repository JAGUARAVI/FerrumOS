/* qs_futexprobe: the futex operations Qt's thread pool / QSemaphore use,
 * including a relative-time wait and a bitset wait.
 */
#include <errno.h>
#include <linux/futex.h>
#include <stdio.h>
#include <string.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

static int futex(int *uaddr, int op, int val, const struct timespec *to,
                 int *uaddr2, int val3)
{
    return (int)syscall(SYS_futex, uaddr, op, val, to, uaddr2, val3);
}

int main(void)
{
    static int word;
    struct timespec to = {0, 50 * 1000 * 1000};

    printf("QS-FUTEX wait-relative\n");
    fflush(stdout);
    errno = 0;
    int rc = futex(&word, FUTEX_WAIT, word + 1, &to, NULL, 0);
    printf("QS-FUTEX wait rc=%d errno=%d (%s)\n", rc, errno, strerror(errno));
    fflush(stdout);

    printf("QS-FUTEX wait-bitset\n");
    fflush(stdout);
    errno = 0;
    rc = futex(&word, FUTEX_WAIT_BITSET, word + 1, &to, NULL, 1);
    printf("QS-FUTEX bitset rc=%d errno=%d (%s)\n", rc, errno, strerror(errno));
    fflush(stdout);

    printf("QS-FUTEX wake\n");
    fflush(stdout);
    errno = 0;
    rc = futex(&word, FUTEX_WAKE, 1, NULL, NULL, 0);
    printf("QS-FUTEX wake rc=%d errno=%d\n", rc, errno);
    fflush(stdout);

    printf("QS-FUTEX DONE\n");
    return 0;
}
