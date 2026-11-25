#include <stdio.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
int main(void){
  int bad=0;
  for (size_t a = 16; a <= 4096; a *= 2) {
    for (size_t n = 1; n <= 5000; n = n*3 + 1) {
      unsigned char *p = aligned_alloc(a, n);
      if (!p || ((uintptr_t)p % a)) { printf("aligned fail a=%zu n=%zu p=%p\n", a,n,(void*)p); return 1; }
      memset(p, 0x5a, n);
      free(p);
    }
  }
  /* large shrink/grow */
  char *p = malloc(200000);
  memset(p,'x',200000);
  p = realloc(p, 5);
  if (p[0]!='x') bad=1;
  p = realloc(p, 400000);
  if (p[0]!='x') bad=1;
  free(p);
  /* small free-list reuse */
  void *q[300];
  for (int i=0;i<300;i++){q[i]=malloc(48);memset(q[i],(unsigned char)i,48);}
  for (int i=0;i<300;i++){ if (((unsigned char*)q[i])[47]!=(unsigned char)i) bad=1; free(q[i]); }
  puts(bad?"ALLOC FAIL":"ALLOC OK");
  return bad;
}
