// SPDX-License-Identifier: GPL-3.0-or-later
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/select.h>
#include <sys/signalfd.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <unistd.h>
static void fail(const char *expr,int line) {
    fprintf(stderr,"line %d: %s errno=%d\n",line,expr,errno);exit(1);
}
#define CHECK(x) do { if(!(x)) fail(#x,__LINE__); } while(0)
#define S(n,a,b,c,d,e,f) syscall(n,(unsigned long)(a),(unsigned long)(b),(unsigned long)(c),(unsigned long)(d),(unsigned long)(e),(unsigned long)(f))
#define ERR(x,e) do { CHECK((x)==-1); CHECK(errno==(e)); } while(0)
static volatile sig_atomic_t handled;
static void handler(int sig) { handled=sig; }
int main(int argc,char **argv) {
    int guest=argc>1 && !strcmp(argv[1],"guest");
    if(guest)CHECK(mkdir("/tmp",0777)==0 || errno==EEXIST);
    char dir[128]; snprintf(dir,sizeof dir,"%s/legacy-%d",guest?"/tmp":"/dev/shm",getpid());
    CHECK(mkdir(dir,0700)==0);CHECK(chdir(dir)==0);
    int fd=open("abcde",O_CREAT|O_RDWR,0600);CHECK(fd>=0);
    int64_t sec[2]={123,456}; struct stat st;
    CHECK(S(132,"abcde",sec,-1,-1,-1,-1)==0);CHECK(fstat(fd,&st)==0);
    CHECK(st.st_atim.tv_sec==123 && st.st_atim.tv_nsec==0 && st.st_mtim.tv_sec==456);
    struct timeval tv[2]={{789,123456},{987,999999}};
    CHECK(S(235,"abcde",tv,-1,-1,-1,-1)==0);CHECK(fstat(fd,&st)==0);
    CHECK(st.st_atim.tv_nsec==123456000 && st.st_mtim.tv_nsec==999999000);
    tv[0].tv_usec=-1;ERR(S(261,fd,0,tv,-1,-1,-1),EINVAL);tv[0].tv_usec=1;
    CHECK(S(261,fd,0,tv,-1,-1,-1)==0);CHECK(fstat(fd,&st)==0);CHECK(st.st_atim.tv_nsec==1000);
    CHECK(S(132,"abcde",0,0,0,0,0)==0);ERR(S(235,0,0,0,0,0,0),EFAULT);
    int d=open(".",O_RDONLY|O_DIRECTORY);CHECK(d>=0);
    unsigned char bytes[512];long n=S(78,d,bytes,sizeof bytes,-1,-1,-1);CHECK(n>0);
    int found=0;for(long i=0;i<n;) {uint16_t size;memcpy(&size,bytes+i+16,2);CHECK(size>=24 && size%8==0 && i+size<=n);
        if(!strcmp((char*)bytes+i+18,"abcde")){CHECK(bytes[i+size-1]==8);found++;}i+=size;}
    CHECK(found==1);CHECK(lseek(d,0,SEEK_SET)==0);
    char *page=mmap(0,8192,PROT_READ|PROT_WRITE,MAP_PRIVATE|MAP_ANONYMOUS,-1,0);CHECK(page!=MAP_FAILED);
    CHECK(mprotect(page+4096,4096,PROT_NONE)==0);
    CHECK(S(78,d,page+4096-24,512,0,0,0)==24);
    CHECK(S(78,d,bytes,24,0,0,0)==24);CHECK(!strcmp((char*)bytes+18,".."));
    CHECK(munmap(page,8192)==0);close(d);
    int event=S(284,7,-1,-1,-1,-1,-1);CHECK(event>=0);CHECK(fcntl(event,F_GETFD)==0);
    uint64_t value;CHECK(read(event,&value,8)==8 && value==7);close(event);
    sigset_t mask;sigemptyset(&mask);sigaddset(&mask,SIGUSR1);CHECK(sigprocmask(SIG_BLOCK,&mask,0)==0);
    uint64_t bits=1ull<<(SIGUSR1-1);int signal=S(282,-1,&bits,8,-1,-1,-1);CHECK(signal>=0);
    CHECK(fcntl(signal,F_GETFD)==0);CHECK(kill(getpid(),SIGUSR1)==0);
    struct signalfd_siginfo info;CHECK(read(signal,&info,sizeof info)==sizeof info && info.ssi_signo==SIGUSR1);
    close(signal);CHECK(sigprocmask(SIG_UNBLOCK,&mask,0)==0);
    int pipefd[2];CHECK(pipe(pipefd)==0);CHECK(write(pipefd[1],"x",1)==1);
    fd_set set;FD_ZERO(&set);FD_SET(pipefd[0],&set);struct timeval timeout={-1,1250000};
    CHECK(S(23,pipefd[0]+1,&set,0,0,&timeout,-1)==1);CHECK(FD_ISSET(pipefd[0],&set));
    CHECK(timeout.tv_sec==0 && timeout.tv_usec>=0 && timeout.tv_usec<=250000);
    timeout=(struct timeval){0,-1};ERR(S(23,0,0,0,0,&timeout,0),EINVAL);
    struct sigaction action={0};action.sa_handler=handler;action.sa_flags=SA_RESTART;sigemptyset(&action.sa_mask);CHECK(sigaction(SIGALRM,&action,0)==0);
    struct itimerval alarm={{0,0},{0,20000}};CHECK(setitimer(ITIMER_REAL,&alarm,0)==0);
    ERR(S(34,-1,-1,-1,-1,-1,-1),EINTR);CHECK(handled==SIGALRM);
    handled=0;CHECK(setitimer(ITIMER_REAL,&alarm,0)==0);timeout=(struct timeval){1,500000};
    ERR(S(23,0,0,0,0,&timeout,-1),EINTR);CHECK(handled==SIGALRM);
    CHECK(timeout.tv_sec<=1 && timeout.tv_usec>=0 && timeout.tv_usec<1000000);
    close(pipefd[0]);close(pipefd[1]);close(fd);CHECK(unlink("abcde")==0);CHECK(chdir("/")==0);CHECK(rmdir(dir)==0);
    puts("legacy-syscalls: 8/8 entries exercised");return 0;
}
