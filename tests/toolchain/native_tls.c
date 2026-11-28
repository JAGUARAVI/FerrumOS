/* Native-ABI static-TLS gate, compiled inside FerrumOS by ferrum-cc.
 *
 * Exercises the SDK PT_TLS contract that the musl runtime relies on:
 * an initialised .tdata variable, a zero-initialised .tbss variable, and a
 * per-thread copy for four pthreads.  The main thread's values must not
 * change when the workers write theirs, which is only true if the linker
 * emitted PT_TLS and musl built a real per-thread block.
 */
#include <pthread.h>
#include <stdio.h>

_Thread_local int tls_main = 1234;
static _Thread_local int tls_zero;
static _Thread_local char tls_buf[32];

struct result {
    long id;
    int seen;
    int zero;
};

static void *worker(void *arg)
{
    struct result *r = arg;
    r->seen = tls_main;
    r->zero = tls_zero;
    tls_main = (int)(100 + r->id);
    tls_zero = (int)r->id + 1;
    tls_buf[0] = (char)('a' + r->id);
    tls_buf[1] = 0;
    return 0;
}

int main(void)
{
    pthread_t t[4];
    struct result res[4];
    for (long i = 0; i < 4; i++) {
        res[i].id = i;
        res[i].seen = -1;
        res[i].zero = -1;
        if (pthread_create(&t[i], 0, worker, &res[i]) != 0)
            return 2;
    }
    for (int i = 0; i < 4; i++)
        pthread_join(t[i], 0);

    int ok = tls_main == 1234 && tls_zero == 0 && tls_buf[0] == 0;
    for (int i = 0; i < 4; i++) {
        if (res[i].seen != 1234 || res[i].zero != 0)
            ok = 0;
        printf("NATIVE-TLS worker=%ld before=%d zero=%d\n", res[i].id,
               res[i].seen, res[i].zero);
    }
    printf("NATIVE-TLS main=%d zero=%d buf0=%d\n", tls_main, tls_zero,
           (int)tls_buf[0]);
    puts(ok ? "NATIVE-TLS OK" : "NATIVE-TLS FAIL");
    return ok ? 0 : 1;
}
