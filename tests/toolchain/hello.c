/* In-guest Clang C gate: structs, qsort, function pointers, malloc, stdio. */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

struct item {
    const char *name;
    int value;
};

static int by_value(const void *a, const void *b)
{
    const struct item *x = a;
    const struct item *y = b;
    if (x->value != y->value)
        return x->value - y->value;
    return strcmp(x->name, y->name);
}

static int apply(int (*fn)(int), int v)
{
    return fn(v);
}

static int triple(int v) { return v * 3; }

int main(int argc, char **argv)
{
    struct item xs[] = {
        {"gamma", 3}, {"alpha", 1}, {"beta", 2}, {"delta", 4},
    };
    const int n = (int)(sizeof xs / sizeof xs[0]);
    qsort(xs, (size_t)n, sizeof xs[0], by_value);

    char *buf = malloc(64);
    if (!buf)
        return 1;
    snprintf(buf, 64, "%s-%s", xs[0].name, xs[n - 1].name);

    int sum = 0;
    for (int i = 0; i < n; i++)
        sum += xs[i].value;

    printf("C-OK argc=%d first=%s last=%s sum=%d buf=%s fn=%d\n",
           argc, xs[0].name, xs[n - 1].name, sum, buf, apply(triple, 14));
    const int ok = (sum == 10 && strcmp(buf, "alpha-delta") == 0 &&
                    apply(triple, 14) == 42);
    // LLVM models `free` as not writing the freed memory, so at -O2 it can
    // sink the `strcmp(buf, ...)` above past the release.  glibc's free then
    // writes the tcache pointer into the chunk and the comparison reads that
    // instead of "alpha-delta"; the same binary returned 0 on one boot and 1
    // on the next.  The memory clobber keeps the comparison before the free.
    __asm__ __volatile__("" ::: "memory");
    free(buf);
    return ok ? 0 : 1;
}
