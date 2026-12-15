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
// Keep the measurement loop on one text page so the probe itself
// cannot fault in another code page between VmRSS samples.
__attribute__((noinline, aligned(4096))) static int footprint(void){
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
#define adj "/proc/self/oom_score_adj"
#define score "/proc/self/oom_score"
#define rw(p) call(56,-100,p,2)

// Safe on native Linux too. Only increase this short-lived process's score.
static int common_score(void){
    int fd=rw(adj);
    check(fd>=0 && call(64,fd,"1001",4)==-22);
    check(call(64,fd,"  +0x3e8\n",9)==9);
    check(view(-100,adj) && eq(buf,"1000\n"));
    long child=fork();
    if(!child){
        check(view(-100,adj) && eq(buf,"1000\n"));
        check(view(-100,score) && num(buf)>666);
        return 0;
    }
    check(reap(child));
    return 0;
}
static int adjustment(void){
    long fd=call(56,-100,adj,2|0x200);
    int dir=open("/proc/1");
    check(fd>=0 && dir>=0 && listed(dir,"oom_score_adj"));
    check(view(dir,"oom_score_adj") && eq(buf,"0\n"));
    check(view(dir,"oom_score") && eq(buf,"0\n"));
    check(call(64,fd,"-1001",5)==-22 && call(64,fd,"1001",4)==-22);
    check(call(64,fd,"3x",2)==-22 && call(64,fd,-1,1)==-14);
    check(call(64,fd,"2147483648",10)==-34 && view(dir,"oom_score_adj") && eq(buf,"0\n"));
    check(call(64,fd,"  -0x10\n",8)==8 && view(dir,"oom_score_adj") && eq(buf,"-16\n"));
    check(call(64,fd,"+010        invalid",19)==12);
    check(four(67,fd,buf,2,0)==2 && buf[0]=='8' && buf[1]=='\n');
    check(call(64,fd,"-1000",5)==5);
    long child=fork();
    if(!child){
        check(view(-100,adj) && eq(buf,"-1000\n") && view(-100,score) && eq(buf,"0\n"));
        int own=rw(adj);
        check(own>=0 && call(64,own,"500",3)==3);
        check(view(-100,score) && num(buf)>666);
        // The inherited /proc/self fd still addresses the parent.
        check(call(64,fd,"120",3)==3 && view(-100,adj) && eq(buf,"500\n"));
        const char *args[]={"probe","exec-score",0};
        call(221,"/bin/probe",args,0);
        return 200;
    }
    check(reap(child) && view(dir,"oom_score_adj") && eq(buf,"120\n"));
    check(view(-100,score) && eq(buf,"0\n"));
    return 0;
}
static int privilege(void){
    int fd=rw(adj);
    check(fd>=0 && call(64,fd,"-50",3)==3);
    check(!call(146,1000,0,0));
    check(call(64,fd,"-51",3)==-13 && call(64,fd,"-10",3)==3);
    check(call(64,fd,"-50",3)==3 && view(-100,adj) && eq(buf,"-50\n"));
    check(rw(adj)==-13 && !call(167,4,1,0));
    check(!call(48,-100,adj,2));
    int own=rw("/proc/1/oom_score_adj");
    check(own>=0 && call(64,own,"1000",4)==4 && call(64,own,"-51",3)==-13);
    check(view(-100,adj) && eq(buf,"1000\n"));
    long child=fork();
    if(!child){
        int next=rw(adj);
        check(next>=0 && call(64,next,"-51",3)==-13 && call(64,next,"-50",3)==3);
        return 0;
    }
    check(reap(child) && view(-100,adj) && eq(buf,"1000\n"));
    return 0;
}
static int oom_mount(void){
    check(!six(40,"proc","/tmp","proc",1,0,0));
    check(rw("/tmp/self/oom_score_adj")==-30 && rw("/tmp/1/oom_score_adj")==-30);
    check(!six(40,0,"/tmp",0,32,0,0));
    int fd=rw("/tmp/self/oom_score_adj");
    check(fd>=0 && call(64,fd,"123",3)==3 && view(-100,adj) && eq(buf,"123\n"));
    check(call(39,"/tmp",0,0)==-16 && !call(39,"/tmp",2,0));
    check(call(64,fd,"456",3)==3 && view(-100,adj) && eq(buf,"456\n"));
    return 0;
}
static int zombie_score(void){
    int info[32];
    long child=fork();
    if(!child)return 0;
    check(child>0 && !six(95,1,child,info,4|0x1000000,0,0));
    char path[32]="/proc/";
    decimal(path+6,child);
    int dir=open(path);
    check(dir>=0 && view(dir,"oom_score") && eq(buf,"0\n"));
    int fd=call(56,dir,"oom_score_adj",2);
    check(fd>=0 && readfd(fd) && eq(buf,"0\n") && reap(child));
    check(call(63,fd,buf,1)==-3 && call(64,fd,"10",2)==-3);
    return 0;
}
int main(int argc,char **argv){
    check(argc==2);
    switch(argv[1][0]){
        case 'i':return identity();
        case 'l':return lifetime();
        case 'f':return footprint();
        case 'c':return common_score();
        case 'a':return adjustment();
        case 'e':check(view(-100,adj) && eq(buf,"500\n"));return 0;
        case 'p':return privilege();
        case 'o':return oom_mount();
        case 'z':return zombie_score();
        case 'm':return mounted();
    }
    return 200;
}
