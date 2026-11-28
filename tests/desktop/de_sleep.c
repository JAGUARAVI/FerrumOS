#include <stdlib.h>
#include <time.h>
int main(int argc, char **argv) {
    long ms = argc > 1 ? atol(argv[1]) : 1000;
    if (ms < 0) ms = 0;
    struct timespec start, now;
    if (clock_gettime(CLOCK_MONOTONIC, &start) != 0)
        return 1;
    for (;;) {
        if (clock_gettime(CLOCK_MONOTONIC, &now) != 0)
            return 1;
        long elapsed = (now.tv_sec - start.tv_sec) * 1000L +
                       (now.tv_nsec - start.tv_nsec) / 1000000L;
        if (elapsed >= ms)
            break;
    }
    return 0;
}
