#define _GNU_SOURCE
#include <errno.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>
static pid_t child;
static void on_alarm(int s){(void)s; if(child>0) { kill(-child,SIGKILL); kill(child,SIGKILL); } const char*m="RUNLIMIT2-TIMEOUT\n"; write(1,m,strlen(m)); _exit(124);}
static void msleep(int ms){struct timespec ts={ms/1000,(long)(ms%1000)*1000000L};nanosleep(&ts,0);}
int main(int argc,char**argv){
    if(argc<3){fprintf(stderr,"usage: runlimit2 SECONDS PROGRAM [ARG...]\n");return 2;}
    long sec=strtol(argv[1],0,10); if(sec<=0) sec=30;
    signal(SIGALRM,on_alarm); alarm((unsigned)sec);
    child=fork();
    if(child<0){perror("fork");return 1;}
    if(child==0){setpgid(0,0); execvp(argv[2],&argv[2]);perror("exec");_exit(127);}
    int st=0;
    for(;;){pid_t w=waitpid(child,&st,0); if(w==child)break; if(w<0&&errno!=EINTR){perror("waitpid");_exit(125);}}
    alarm(0);
    if(WIFEXITED(st)){printf("RUNLIMIT2-EXIT %d\n",WEXITSTATUS(st));return WEXITSTATUS(st);}
    if(WIFSIGNALED(st)){printf("RUNLIMIT2-SIGNAL %d\n",WTERMSIG(st));return 128+WTERMSIG(st);}
    return 1;
}
