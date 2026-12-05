/* qs_threadprobe: glibc pthread create/join + a mutex and condvar under the
 * Linux ABI, the primitive QQmlEngine's type-loader thread needs.
 */
#include <pthread.h>
#include <stdio.h>

static pthread_mutex_t mu = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t cv = PTHREAD_COND_INITIALIZER;
static int ready;

static void *worker(void *arg)
{
    (void)arg;
    pthread_mutex_lock(&mu);
    ready = 1;
    pthread_cond_signal(&cv);
    pthread_mutex_unlock(&mu);
    return (void *)42;
}

int main(void)
{
    pthread_t t;
    printf("QS-THREAD create\n");
    fflush(stdout);
    int rc = pthread_create(&t, NULL, worker, NULL);
    printf("QS-THREAD create rc=%d\n", rc);
    fflush(stdout);

    pthread_mutex_lock(&mu);
    while (!ready)
        pthread_cond_wait(&cv, &mu);
    pthread_mutex_unlock(&mu);

    void *ret = NULL;
    rc = pthread_join(t, &ret);
    printf("QS-THREAD join rc=%d ret=%ld\n", rc, (long)ret);
    printf("QS-THREAD DONE\n");
    return 0;
}
