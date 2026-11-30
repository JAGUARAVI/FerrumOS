/* Installed-package C gate: stdio, malloc, qsort, binary file I/O and libm.
 *
 * Compiled inside FerrumOS with the packaged Clang and the packaged glibc
 * sysroot, then run through the Linux ABI.  The program writes a file under
 * /disk/tc/out, reads it back, and prints one deterministic marker line.
 */
#include <math.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define RECORDS 64

struct rec {
    int id;
    double weight;
    char tag[16];
};

struct header {
    uint32_t magic;
    uint32_t count;
    uint64_t fnv;
    double norm;
};

static int by_weight(const void *a, const void *b)
{
    const struct rec *x = a;
    const struct rec *y = b;
    if (x->weight < y->weight)
        return -1;
    if (x->weight > y->weight)
        return 1;
    return x->id - y->id;
}

static uint64_t fnv1a(const unsigned char *p, size_t n)
{
    uint64_t h = 1469598103934665603ULL;
    for (size_t i = 0; i < n; i++) {
        h ^= p[i];
        h *= 1099511628211ULL;
    }
    return h;
}

int main(int argc, char **argv)
{
    const char *path = argc > 1 ? argv[1] : "/disk/tc/out/pkgc.bin";
    struct rec *recs = calloc(RECORDS, sizeof *recs);
    if (!recs)
        return 2;
    for (int i = 0; i < RECORDS; i++) {
        recs[i].id = i;
        recs[i].weight = sqrt((double)(i + 1)) * 3.0;
        snprintf(recs[i].tag, sizeof recs[i].tag, "r%03d", i);
    }
    qsort(recs, RECORDS, sizeof recs[0], by_weight);

    double norm = 0.0;
    for (int i = 0; i < RECORDS; i++)
        norm += sin(recs[i].weight) * sin(recs[i].weight);
    norm = sqrt(norm);

    const uint64_t fnv = fnv1a((const unsigned char *)recs,
                               sizeof recs[0] * RECORDS);
    struct header hdr = {0x4645524dU, RECORDS, fnv, norm};

    FILE *f = fopen(path, "wb");
    if (!f) {
        fprintf(stderr, "PKGC open failed\n");
        return 3;
    }
    size_t wrote = fwrite(&hdr, 1, sizeof hdr, f);
    wrote += fwrite(recs, 1, sizeof recs[0] * RECORDS, f);
    if (fclose(f) != 0 || wrote != sizeof hdr + sizeof recs[0] * RECORDS) {
        fprintf(stderr, "PKGC write failed\n");
        return 4;
    }

    struct header back;
    struct rec *again = calloc(RECORDS, sizeof *again);
    f = fopen(path, "rb");
    if (!f || !again) {
        fprintf(stderr, "PKGC reopen failed\n");
        return 5;
    }
    size_t got = fread(&back, 1, sizeof back, f);
    got += fread(again, 1, sizeof again[0] * RECORDS, f);
    fclose(f);

    const uint64_t fnv2 = fnv1a((const unsigned char *)again,
                                sizeof again[0] * RECORDS);
    const int ok = got == sizeof back + sizeof again[0] * RECORDS &&
                   back.magic == hdr.magic && back.count == RECORDS &&
                   back.fnv == fnv && fnv2 == fnv &&
                   back.norm > 5.0 && back.norm < 9.0 &&
                   strcmp(again[0].tag, recs[0].tag) == 0;

    printf("PKGC file=%s bytes=%zu fnv=%016llx norm=%.4f sorted=%s\n",
           path, got, (unsigned long long)fnv, back.norm,
           again[0].tag);
    printf("PKGC OK\n");
    free(again);
    free(recs);
    return ok ? 0 : 1;
}
