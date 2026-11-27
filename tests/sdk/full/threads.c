#include <stdio.h>
#include <pthread.h>

static volatile int counter = 0;
static pthread_mutex_t mu = PTHREAD_MUTEX_INITIALIZER;
static void *worker(void *arg){
  long id = (long)arg;
  for (int i=0;i<1000;i++){
    pthread_mutex_lock(&mu);
    counter++;
    pthread_mutex_unlock(&mu);
  }
  printf("  worker %ld done\n", id);
  return (void*)(id*10);
}
int main(){
  pthread_t t[4]; void *ret;
  for (long i=0;i<4;i++){
    int r = pthread_create(&t[i], 0, worker, (void*)i);
    if (r) { printf("create failed %d\n", r); return 1; }
  }
  for (int i=0;i<4;i++){ pthread_join(t[i], &ret); printf("  join %d -> %ld\n", i, (long)ret); }
  printf("counter=%d\n", counter);
  printf("THREADS OK\n");
  return 0;
}
