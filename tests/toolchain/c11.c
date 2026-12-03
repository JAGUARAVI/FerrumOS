/* ISO C11 gate compiled inside FerrumOS by both GCC 13.3.0 and Clang 18.1.3.
 *
 * It exercises the C11 language surface a normal program can rely on:
 * _Static_assert, _Generic, _Alignas/_Alignof, stdatomic.h and the optional
 * C11 threads library (glibc implements it over pthreads).  The program is
 * deliberately freestanding of any compiler-specific extension.
 */
#include <stdatomic.h>
#include <stddef.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <threads.h>

_Static_assert(sizeof(int) == 4, "FerrumOS targets an ILP32-int x86_64 ABI");

struct pair {
    int left;
    int right;
};

#define type_name(x) _Generic((x), \
    int: "int", \
    unsigned: "unsigned", \
    double: "double", \
    char *: "char*", \
    default: "other")

struct aligned {
    _Alignas(64) char data[64];
};

static atomic_int counter;

static int worker(void *arg)
{
    const int n = *(const int *)arg;
    for (int i = 0; i < n; i++)
        atomic_fetch_add_explicit(&counter, 1, memory_order_relaxed);
    return 0;
}

int main(void)
{
    struct aligned a;
    struct pair p = { .right = 22, .left = 20 };
    const size_t alignment = _Alignof(struct aligned);
    a.data[0] = 1;

    atomic_init(&counter, 0);
    const int per_thread = 1000;
    thrd_t threads[4];
    int started = 0;
    for (int i = 0; i < 4; i++) {
        if (thrd_create(&threads[i], worker, (void *)&per_thread) != thrd_success)
            return 2;
        started++;
    }
    for (int i = 0; i < started; i++)
        thrd_join(threads[i], NULL);

    int generic = 0;
    if (strcmp(type_name(1), "int") == 0 &&
        strcmp(type_name(1u), "unsigned") == 0 &&
        strcmp(type_name(1.0), "double") == 0)
        generic = 1;

    /* A 64-bit integer divide forces compiler-rt/libgcc only if the target
     * cannot inline it; either way the result is checked. */
    unsigned long long big = 0x123456789abcdefULL;
    unsigned long long quotient = big / 0x100000001ULL;
    const int ok = generic && atomic_load(&counter) == 4000 &&
                   alignment >= 64 && p.left + p.right == 42 &&
                   quotient == 0x1234567ULL &&
                   atomic_is_lock_free(&counter);

    printf("C11 generic=%d align=%zu atomic=%d threads=%d quotient=%llx\n",
           generic, alignment, atomic_load(&counter), started, quotient);
    printf("C11 %s\n", ok ? "OK" : "FAIL");
    return ok ? 0 : 1;
}
