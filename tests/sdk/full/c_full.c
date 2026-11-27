#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <math.h>
#include <ctype.h>
#include <errno.h>
#include <fcntl.h>
#include <unistd.h>
#include <sys/stat.h>
#include <dirent.h>
static int cmpi(const void *a, const void *b){ return *(const int*)a - *(const int*)b; }
static int cmpstr(const void *a, const void *b){ return strcmp(*(const char *const *)a, *(const char *const *)b); }
int main(void){
  printf("== ISO C ==\n");
  char *p = malloc(100); strcpy(p, "musl");
  printf("1 string=[%s] len=%zu malloc=%s\n", p, strlen(p), p?"ok":"null");
  int a[6]={5,3,1,4,2,0}; qsort(a,6,sizeof(int),cmpi);
  printf("2 qsort=%d%d%d%d%d%d\n",a[0],a[1],a[2],a[3],a[4],a[5]);
  printf("3 float=%f dbl=%.6f exp=%e\n", 3.25f, sqrt(2.0), 1234.5678);
  printf("4 ints=%d %u %x %o %ld %llu\n",-42,42u,255,8,1234567890L,1234567890123ULL);
  printf("5 pad=[%8.3f][%-6d][%05d][%+d][%#x]\n",3.14159,42,42,42,255);
  printf("6 str=[%10s][%-10s][%.3s]\n","hi","hi","hello");
  printf("7 ptr=%p\n",(void*)p);
  char buf[64]; snprintf(buf,sizeof buf,"%s-%d-%c","fmt",7,'z');
  printf("8 snprintf=%s\n",buf);
  printf("9 memcmp=%d strcmp=%d strstr=%s\n",memcmp("ab","ac",2),strcmp("a","b"),strstr("hello world","world"));
  printf("10 atoi=%d strtol=%ld\n",atoi("-1234"),strtol("0x1f",0,16));
  printf("11 ctype=%d%d%d\n",isalpha('a')?1:0,isdigit('7')?1:0,isspace(' ')?1:0);
  printf("12 strtod=%.3f\n", strtod("2.5e3",0));
  printf("13 abs=%d %ld %lld\n",abs(-5),labs(-6L),llabs(-7LL));
  printf("14 div=%d/%d\n", div(17,5).quot, div(17,5).rem);
  const char *keys[] = {"1","2","3","4","5"}, *key = "4";
  printf("15 bsearch=%s\n", bsearch(&key, keys, 5, sizeof keys[0], cmpstr) ? "found" : "no");
  printf("== POSIX ==\n");
  int fd = open("/tmp/muslfile", O_CREAT|O_TRUNC|O_RDWR, 0644);
  printf("16 open=%d\n", fd);
  if(fd>=0){ write(fd,"abcdef",6); lseek(fd,0,SEEK_SET); char r[8]={0}; ssize_t n=read(fd,r,6);
    printf("17 read=%zd [%s]\n",n,r); close(fd); }
  struct stat st;
  printf("18 stat=%d size=%lld mode=%o\n", stat("/tmp/muslfile",&st),(long long)st.st_size,(unsigned)st.st_mode);
  mkdir("/tmp/musldir",0755);
  DIR *d = opendir("/tmp");
  int seen=0; struct dirent *e;
  if(d){ while((e=readdir(d))){ if(!strcmp(e->d_name,"muslfile")) seen=1; } closedir(d); }
  printf("19 readdir=%s\n", seen?"found":"missing");
  unlink("/tmp/muslfile"); rmdir("/tmp/musldir");
  printf("20 errno=%s\n", strerror(ENOENT));
  printf("21 getcwd=%s\n", getcwd(buf,sizeof buf));
  printf("MUSL-FULL OK\n");
  return 0;
}
