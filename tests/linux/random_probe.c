/* Linux getrandom/AT_RANDOM sanity probe.
 *
 * Checks that the kernel CSPRNG returns varying non-degenerate output, that
 * AT_RANDOM is real per-exec randomness (not the old 0x5a fill), and that a
 * forked child sees a different stream.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/auxv.h>
#include <sys/random.h>
#include <sys/wait.h>
#include <unistd.h>

static int fail(const char *what) {
    printf("RANDOM-FAIL %s errno=%d\n", what, errno);
    return 1;
}

static int all_same(const unsigned char *p, size_t n) {
    for (size_t i = 1; i < n; i++)
        if (p[i] != p[0]) return 0;
    return 1;
}

int main(void) {
    unsigned char a[64], b[64];
    if (getrandom(a, sizeof(a), 0) != (ssize_t)sizeof(a))
        return fail("getrandom-64");
    if (all_same(a, sizeof(a))) return fail("degenerate-64");
    int any = 0;
    for (size_t i = 0; i < sizeof(a); i++) any |= a[i];
    if (!any) return fail("zero-64");
    if (getrandom(b, sizeof(b), 0) != (ssize_t)sizeof(b))
        return fail("getrandom-64b");
    if (!memcmp(a, b, sizeof(a))) return fail("repeat-64");

    unsigned char *at = (unsigned char *)getauxval(AT_RANDOM);
    if (!at) return fail("at-random-missing");
    if (!memcmp(at, (unsigned char *)getauxval(AT_RANDOM), 16) == 0)
        return fail("at-random-unstable");
    int old_fill = 1;
    for (int i = 0; i < 16; i++)
        if (at[i] != 0x5a) old_fill = 0;
    if (old_fill) return fail("at-random-old-constant");

    /* 64 KiB: bit balance and all 256 byte values. */
    static unsigned char pool[65536];
    if (getrandom(pool, sizeof(pool), 0) != (ssize_t)sizeof(pool))
        return fail("getrandom-64k");
    unsigned long ones = 0;
    unsigned char seen[256] = {0};
    for (size_t i = 0; i < sizeof(pool); i++) {
        ones += __builtin_popcount(pool[i]);
        seen[pool[i]] = 1;
    }
    double ratio = (double)ones / (double)(sizeof(pool) * 8);
    if (ratio < 0.45 || ratio > 0.55) return fail("bit-balance");
    for (int i = 0; i < 256; i++)
        if (!seen[i]) return fail("byte-coverage");

    /* 1 MiB, chunked; accumulate an XOR fingerprint. */
    unsigned char chunk[4096];
    unsigned char fp[16] = {0};
    for (int i = 0; i < 256; i++) {
        if (getrandom(chunk, sizeof(chunk), 0) != (ssize_t)sizeof(chunk))
            return fail("getrandom-1m");
        for (size_t j = 0; j < sizeof(chunk); j++)
            fp[j % sizeof(fp)] ^= chunk[j];
    }
    if (!memcmp(fp, (unsigned char[16]){0}, sizeof(fp)))
        return fail("1m-degenerate");

    /* Forked child must draw different bytes from the global generator. */
    int p[2];
    if (pipe(p) != 0) return fail("pipe");
    pid_t child = fork();
    if (child < 0) return fail("fork");
    if (child == 0) {
        unsigned char c[32];
        close(p[0]);
        if (getrandom(c, sizeof(c), 0) != (ssize_t)sizeof(c)) _exit(2);
        ssize_t w = write(p[1], c, sizeof(c));
        _exit(w == (ssize_t)sizeof(c) ? 0 : 3);
    }
    close(p[1]);
    unsigned char parent[32], kid[32];
    if (getrandom(parent, sizeof(parent), 0) != (ssize_t)sizeof(parent))
        return fail("parent-random");
    ssize_t got = read(p[0], kid, sizeof(kid));
    close(p[0]);
    int st = 0;
    if (waitpid(child, &st, 0) != child) return fail("waitpid");
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 0) return fail("child-exit");
    if (got != (ssize_t)sizeof(kid)) return fail("child-read");
    if (!memcmp(parent, kid, sizeof(parent))) return fail("fork-repeat");

    puts("RANDOM-OK");
    return 0;
}
