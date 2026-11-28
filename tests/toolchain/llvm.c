/* LLVM IR gate: clang -emit-llvm -> opt -> llc -> link -> run. */
#include <stdio.h>

static int fib(int n)
{
    return n < 2 ? n : fib(n - 1) + fib(n - 2);
}

int main(void)
{
    int sum = 0;
    for (int i = 0; i < 20; i++)
        sum += fib(i);
    printf("LLVM-OK fib20=%d sum0..19=%d\n", fib(20), sum);
    return (fib(20) == 6765 && sum == 10945) ? 0 : 1;
}
