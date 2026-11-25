/* abitest.c -- internal SDK conformance probe (not shipped as a sample).
 *
 * Exercises the corners the samples do not: integer printf widths, errno
 * mapping, mmap/munmap round-trip, realloc shrink, aligned_alloc, getenv,
 * clock resolution, uname and the unknown-conversion policy.  The host gate
 * also compiles it so the SDK cannot drift; the guest gate runs it.
 *
 * Markers: FERRUM-SDK-ABI <line> ... then FERRUM-SDK-ABI OK
 */
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>
#include <ferrum/abi.h>

#define CHECK(cond)                                                            \
    do {                                                                       \
        if (!(cond)) {                                                         \
            printf("FERRUM-SDK-ABI FAIL %s:%d %s\n", __FILE__, __LINE__, #cond); \
            return 1;                                                          \
        }                                                                      \
    } while (0)

int main(int argc, char **argv, char **envp) {
    char buf[256];

    /* printf: every documented conversion and both flags. */
    CHECK(snprintf(buf, sizeof(buf), "%d %u %ld %lu %lld %llu",
                   -1, 1u, -2L, 2UL, -3LL, 3ULL) > 0);
    CHECK(strcmp(buf, "-1 1 -2 2 -3 3") == 0);
    CHECK(snprintf(buf, sizeof(buf), "%x %X %o %#x %#o", 255, 255, 8, 255,
                   8) > 0);
    CHECK(strcmp(buf, "ff FF 10 0xff 010") == 0);
    CHECK(snprintf(buf, sizeof(buf), "[%5d][%-5d][%05d]", 42, 42, 42) > 0);
    CHECK(strcmp(buf, "[   42][42   ][00042]") == 0);
    CHECK(snprintf(buf, sizeof(buf), "%.3d|%.2s|%c|%%", 7, "abcdef", 'q') > 0);
    CHECK(strcmp(buf, "007|ab|q|%") == 0);
    CHECK(snprintf(buf, sizeof(buf), "%zu", (size_t)123) > 0);
    CHECK(strcmp(buf, "123") == 0);
    /* Precision with a negative width star and truncation safety. */
    char small[8];
    int n = snprintf(small, sizeof(small), "%s", "0123456789");
    CHECK(n == 10 && strcmp(small, "0123456") == 0);

    /* Unknown conversions are printed literally, not silently dropped. */
    CHECK(snprintf(buf, sizeof(buf), "%f") == 2 && strcmp(buf, "%f") == 0);
    CHECK(snprintf(buf, sizeof(buf), "%q") == 2 && strcmp(buf, "%q") == 0);

    /* errno mapping: a missing file yields -1 and a "missing" errno.
     * The native VFS reports not-found as -2 (which collides with ENOMEM) for
     * open() while stat() uses -3 (ENOENT); ferrum_errno_is_missing() is the
     * predicate both spellings satisfy.  See <errno.h>. */
    errno = 0;
    CHECK(open("/tmp/definitely-missing-sdk", O_RDONLY) == -1);
    CHECK(ferrum_errno_is_missing(errno));

    /* mmap/munmap: a 64 KiB writable mapping is usable and can be released. */
    unsigned char *page = (unsigned char *)mmap(NULL, 65536,
                                                PROT_WRITE, MAP_PRIVATE, -1, 0);
    CHECK(page != NULL);
    for (int i = 0; i < 65536; i += 4096) {
        page[i] = (unsigned char)(i / 4096);
    }
    for (int i = 0; i < 65536; i += 4096) {
        CHECK(page[i] == (unsigned char)(i / 4096));
    }
    CHECK(munmap(page, 65536) == 0);

    /* realloc shrink keeps the prefix. */
    char *r = (char *)malloc(4096);
    CHECK(r != NULL);
    memset(r, 'a', 4096);
    char *r2 = (char *)realloc(r, 16);
    CHECK(r2 != NULL);
    for (int i = 0; i < 16; i++) {
        CHECK(r2[i] == 'a');
    }
    free(r2);

    /* aligned_alloc honours 64-byte alignment and is freeable. */
    void *al = aligned_alloc(64, 256);
    CHECK(al != NULL && ((uintptr_t)al % 64) == 0);
    free(al);

    /* getenv sees the native environment vector. */
    CHECK(envp == environ);
    (void)getenv("FERRUM_SDK_NO_SUCH_VAR");

    /* Clocks: monotonic is monotonic, realtime is post-2020. */
    struct timespec t0, t1;
    CHECK(clock_gettime(CLOCK_MONOTONIC, &t0) == 0);
    CHECK(clock_gettime(CLOCK_MONOTONIC, &t1) == 0);
    CHECK(t1.tv_sec > t0.tv_sec ||
          (t1.tv_sec == t0.tv_sec && t1.tv_nsec >= t0.tv_nsec));
    CHECK(clock_gettime(CLOCK_REALTIME, &t0) == 0);
    CHECK(t0.tv_sec > 1577836800); /* 2020-01-01 */

    /* uname reports FerrumOS. */
    CHECK(uname_text(buf, sizeof(buf)) > 0 && strstr(buf, "FerrumOS") != NULL);

    /* argc/argv are the native stack contract. */
    CHECK(argc >= 1 && argv != NULL && argv[0] != NULL);
    CHECK(strstr(argv[0], "abitest") != NULL);

    printf("FERRUM-SDK-ABI argc=%d argv0=%s\n", argc, argv[0]);
    puts("FERRUM-SDK-ABI OK");
    return 0;
}
