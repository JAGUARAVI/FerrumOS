/* qs_randprobe: getrandom(2) with and without GRND_NONBLOCK, and /dev/urandom.
 * A blocking getrandom() with an unseeded kernel CSPRNG would hang any
 * library that seeds its RNG at startup.
 */
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/random.h>
#include <unistd.h>

int main(void)
{
    unsigned char buf[32];

    printf("QS-RAND getrandom NONBLOCK\n");
    fflush(stdout);
    ssize_t n = getrandom(buf, sizeof buf, GRND_NONBLOCK);
    printf("QS-RAND nonblock n=%ld errno=%d (%s)\n", (long)n, errno,
           strerror(errno));
    fflush(stdout);

    printf("QS-RAND getrandom blocking\n");
    fflush(stdout);
    errno = 0;
    n = getrandom(buf, sizeof buf, 0);
    printf("QS-RAND blocking n=%ld errno=%d (%s)\n", (long)n, errno,
           strerror(errno));
    fflush(stdout);

    int fd = open("/dev/urandom", O_RDONLY);
    printf("QS-RAND urandom fd=%d\n", fd);
    fflush(stdout);
    if (fd >= 0) {
        n = read(fd, buf, sizeof buf);
        printf("QS-RAND urandom read n=%ld\n", (long)n);
        close(fd);
    }
    printf("QS-RAND DONE\n");
    return 0;
}
