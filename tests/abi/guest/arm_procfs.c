// SPDX-License-Identifier: GPL-3.0-or-later
#include "arm_probe.h"
#define at(d,p) call(56,d,p,0)
#define open(p) at(-100,p)
#define fork() six(220,17,0,0,0,0,0)
#define setname(n) call(167,15,n,0)
static char buf[8192];
static int eq(const char *a,const char *b){
    while(*a && *a==*b){a++;b++;}
    return *a==*b;
}
static char *find(const char *s){
    for(char *p=buf;*p;p++){
        const char *k=s;
        char *q=p;
        while(*k&&*q==*k){q++;k++;}
        if(!*k)return q;
    }
    return 0;
}
static char *decimal(char *p,long n){
    if(n>=10)p=decimal(p,n/10);
    *p++='0'+n%10;
    *p=0;
    return p;
}
static long num(char *p){
    if(!p||*p<'0'||*p>'9')return -1;
    long n=0;
    while(*p>='0'&&*p<='9')n=n*10+*p++-'0';
    return n;
}
static int readfd(long fd){
    long n=call(63,fd,buf,sizeof(buf)-1);
    if(n<=0)return 0;
    buf[n]=0;
    return 1;
}
static int view(long dir,const char *file){
    long fd=at(dir,file);
    return fd>=0 && readfd(fd) && !call(57,fd,0,0);
}
static int listed(long dir,const char *name){
    char b[256];
    for(;;){
        long n=call(61,dir,b,sizeof b);
        if(n<=0)return 0;
        for(int off=0;off<n;){
            unsigned len=(unsigned char)b[off+16]+256*(unsigned char)b[off+17];
            if(len<20||off+len>n)return 0;
            if(eq(b+off+19,name))return 1;
            off+=len;
        }
    }
}
static int identity(void){
    long me=call(172,0,0,0),pp=call(173,0,0,0);
    char path[32]="/proc/";
    decimal(path+6,me);
    long dir=open(path);
    check(dir>=0 && listed(dir,"status"));
    check(!setname("lower)\n\\x"));
    check(view(dir,"comm") && eq(buf,"lower)\n\\x\n"));
    check(view(dir,"status") && find("Name:\tlower)\\n\\\\x\n"));
    check(num(find("\nPid:\t"))==me && num(find("\nTgid:\t"))==me);
    check(num(find("\nPPid:\t"))==pp && num(find("\nThreads:\t"))==1);
    check(num(find("\nUid:\t"))==call(174,0,0,0) && num(find("\nGid:\t"))==call(176,0,0,0));
    check(view(dir,"stat") && num(buf)==me);
    char *p=find(" (lower)\n\\x) R ");
    check(p && num(p)==pp);
    int fields=4;
    while(*p){if(*p==' ')fields++;p++;}
    check(fields==52);
    check(view(-100,"/proc/self/status") && num(find("\nPid:\t"))==me);
    check(view(-100,"/proc/self/stat") && num(buf)==me);
    check(view(-100,"/proc/self/comm") && eq(buf,"lower)\n\\x\n"));
    check(open("/proc/01")==-2 && open("/proc/0")==-2 && open("/proc/2147483648")==-2);
    closefd(dir);
    return 0;
}
static int lifetime(void){
    int pipe[2],ready[2],info[32];
    long me=call(172,0,0,0);
    check(!setname("parent") && !call(59,pipe,0,0) && !call(59,ready,0,0));
    long inherited=open("/proc/self/comm");
    long child=fork();
    check(child>=0 && inherited>=0);
    if(!child){
        check(!setname("live child") && readfd(inherited) && eq(buf,"parent\n"));
        check(call(64,ready[1],"x",1)==1);
        check(call(63,pipe[0],buf,1)==1 && !setname("gone"));
        return 0;
    }
    check(call(63,ready[0],buf,1)==1 && !later());
    char path[32]="/proc/";
    decimal(path+6,child);
    long root=open("/proc"),dir=open(path);
    check(root>=0 && dir>=0 && listed(root,path+6));
    check(view(dir,"comm")&&eq(buf,"live child\n"));
    check(view(dir,"status") && num(find("\nPPid:\t"))==me && num(find("\nPid:\t"))==child);
    check(view(dir,"cgroup"));
    long pinned=at(dir,"stat");
    check(pinned>=0 && call(64,pipe[1],"x",1)==1);
    check(!six(95,1,child,info,4|0x1000000,0,0));
    check(view(dir,"status") && find("\nState:\tZ (zombie)") && num(find("\nPPid:\t"))==me);
    check(view(dir,"stat") && num(find(" (gone) Z "))==me);
    check(reap(child) && open(path)==-2);
    for(int i=0;i<16;i++){
        long next=fork();
        if(!next)return 0;
        check(next>0);
        check(at(dir,"comm")==-3);
        check(call(63,pinned,buf,sizeof buf)==-3);
        check(reap(next));
    }
    closefd(dir);closefd(root);closefd(pinned);closefd(inherited);
    return 0;
}
static int footprint(void){
    check(view(-100,"/proc/self/status"));
    long total=num(find("\nVmSize:\t")),rss=num(find("\nVmRSS:\t"));
    check(total>=rss && rss>0);
    long size=64L<<20;
    long p=six(222,0,size,3,0x22,-1,0);
    check(p>0 && view(-100,"/proc/self/status"));
    check(num(find("\nVmSize:\t"))==total+size/1024);
    long reserved=num(find("\nVmRSS:\t"));
    for(int i=0;i<64;i++)*(volatile char *)(p+i*4096)=1;
    check(view(-100,"/proc/self/status") && num(find("\nVmRSS:\t"))==reserved+256);
    check(!call(226,p,size,0));
    check(view(-100,"/proc/self/status") && num(find("\nVmRSS:\t"))==reserved+256);
    check(!call(215,p,size,0) && view(-100,"/proc/self/status"));
    check(num(find("\nVmSize:\t"))==total && num(find("\nVmRSS:\t"))==reserved);
    return 0;
}
static int mounted(void){
    check(call(172,0,0,0)==1 && !setname("init-view"));
    check(!six(40,"proc","/tmp","proc",0,0,0));
    long dir=open("/tmp/1"),fd=open("/tmp/1/status");
    check(dir>=0 && fd>=0 && listed(dir,"comm"));
    check(view(dir,"comm") && eq(buf,"init-view\n"));
    check(view(dir,"cgroup") && eq(buf,"0::/\n"));
    check(!call(49,"/tmp/1",0,0) && call(17,buf,sizeof buf,0)>0 && eq(buf,"/tmp/1"));
    check(!call(49,"..",0,0) && call(17,buf,sizeof buf,0)>0 && eq(buf,"/tmp"));
    check(!call(49,"/",0,0) && call(39,"/tmp",0,0)==-16);
    check(!call(39,"/tmp",2,0) && open("/tmp/1/status")==-2);
    check(readfd(fd) && num(find("\nPid:\t"))==1);
    check(view(dir,"stat") && num(buf)==1);
    closefd(fd);closefd(dir);
    return 0;
}
int main(int argc,char **argv){
    check(argc==2);
    switch(argv[1][0]){
        case 'i':return identity();
        case 'l':return lifetime();
        case 'f':return footprint();
        case 'm':return mounted();
    }
    return 200;
}
