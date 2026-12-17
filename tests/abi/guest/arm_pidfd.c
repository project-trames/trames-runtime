// SPDX-License-Identifier: GPL-3.0-or-later
#include "arm_probe.h"

#define pid() call(172,0,0,0)
#define openpid(p,f) call(434,p,f,0)
#define get(f,d) call(438,f,d,0)
#define send(f,s) four(424,f,s,0,0)
#define flag(f) call(25,f,1,0)
#define status(f) call(25,f,3,0)
#define look(f,opts) six(95,3,f,info,opts,0,0)
#define gone 4
#define peek 0x1000000
#define thread 0x80
#define spawnfd 0x1000
static int info[32];
#ifdef __x86_64__
enum { stat_mode=3 };
#else
enum { stat_mode=2 };
#endif
static long ready(long fd, int immediate) {
    struct pollfd p={(int)fd,0x41,0};
    struct duration t={!immediate,0};
    long r=six(73,&p,1,&t,0,8,0);
    return r==1?p.ready:r;
}
static int errors(void){
    check(openpid(0,0)==-22 && openpid(-1,0)==-22 && openpid(pid(),CE)==-22);
    check(openpid(0x7fffffff,0)==-3);
    check(get(-1,0)==-9 && get(1,0)==-9 && call(438,-1,0,1)==-22);
    check(send(1,0)==-9 && four(424,-1,0,0,3)==-22 && four(424,1,0,1,0)==-9);
    check(look(1,gone)==-9 && look(1,0)==-22 && look(-1,gone)==-22);
    long f=openpid(pid(),0);
    check(f>=0 && send(f,65)==-22 && four(424,f,10,1,0)==-14);
    check(four(424,f,10,info,0)==-22);
    check(call(62,f,1,0)==-29 && call(63,f,info,1)==-22 && call(64,f,info,1)==-22);
    check(four(67,f,info,1,0)==-22 && look(f,gone)==-10 && get(f,-1)==-9);
    check(four(68,f,info,1,0)==-22);
    return 0;
}
static int attributes(void){
    long f=openpid(pid(),NB), t=openpid(pid(),thread);
    check(f>=0 && t>=0 && flag(f)==1 && status(f)==(2|NB) && status(t)==(2|thread));
    check(!send(f,0) && !send(t,0) && !ready(f,1));
    word a[18],b[18];
    check(!call(80,f,a,0) && !call(80,t,b,0) && a[0]==b[0] && a[1]==b[1] && (unsigned)a[stat_mode]==0700);
    check(!call(44,f,a,0) && a[0]==0x50494446);
    long d=get(f,t);
    check(d>=0 && flag(d)==1 && status(d)==status(t));
    check(!call(25,d,4,NB) && status(t)==(2|NB|thread) && status(f)==(2|NB));
    closefd(t);
    check(!send(d,0) && !four(424,d,0,0,1) && !four(424,d,0,0,2));
    return 0;
}
static int observe(int blocking){
    int gate[2];
    check(!call(59,gate,0,0));
    long c=call(220,17,0,0);
    if(!c){
        char x;
        closefd(gate[1]);
        check(call(63,gate[0],&x,1)==0);
        return 37;
    }
    check(c>0);
    closefd(gate[0]);
    long f=openpid(c,NB), second=openpid(c,0);
    check(f>=0 && second>=0 && !ready(f,1));
    check(look(f,gone)==-11);
    info[4]=-1;
    check(!look(f,gone|1) && !info[4]);
    long ep=call(20,0,0,0);
    struct event e={0x80000001,99};
    check(ep>=0 && !ctl(ep,1,f,&e) && !wait(ep,&e,1,0));
    closefd(gate[1]);
    if(blocking) check(!look(second,gone|peek));
    check(wait(ep,&e,1,1000)==1 && e.mask==1 && e.data==99 && !wait(ep,&e,1,0));
    check(ready(second,1)==0x41 && !look(f,gone|peek));
    check(info[0]==17 && info[2]==1 && info[4]==c && info[6]==37);
    long zombie=openpid(c,0);
    check(zombie>=0 && ready(zombie,1)==0x41 && !send(zombie,0) && get(f,1)==-3);
    check(!look(zombie,gone) && info[4]==c && info[6]==37);
    check(ready(second,1)==0x51 && wait(ep,&e,1,1000)==1 && e.mask==17);
    check(openpid(c,0)==-3 && send(f,0)==-3 && get(zombie,0)==-3 && look(f,gone)==-10);
    return 0;
}
static int remote(void){
    int request[2], reply[2];
    check(!call(59,request,0,0) && !call(59,reply,0,0));
    char b;
    long c=call(220,17,0,0);
    if(!c){
        closefd(request[1]);
        long f=call(56,-100,"sample",0);
        check(f>=0 && call(64,reply[1],&f,8)==8);
        check(call(63,request[0],&b,1)==1);
        check(call(62,f,0,1)==1 && (status(f)&NB));
        return 0;
    }
    closefd(reply[1]);
    long f=openpid(c,0), source;
    check(c>0 && f>=0 && call(63,reply[0],&source,8)==8);
    long copy=get(f,source);
    check(copy>=0 && flag(copy)==1 && call(63,copy,&b,1)==1 && b=='A');
    check(!call(25,copy,4,NB) && call(64,request[1],"x",1)==1 && reap(c));
    check(ready(f,1)==0x51 && call(63,copy,&b,1)==1 && b=='A');
    return 0;
}
static int birth(int modern){
    int fd=-1, parent=-1;
    word a[11]={spawnfd|0x100000,(word)&fd,0,(word)&parent,17};
    long c=modern?call(435,a,sizeof a,0):call(220,spawnfd|17,0,&fd);
    if(!c){
        check(fd==-1 && parent==-1 && flag(3)==-9);
        return 0;
    }
    check(c>0 && fd==3 && flag(fd)==1 && status(fd)==2);
    if(modern) check(parent==c);
    check(!look(fd,gone) && info[4]==c && !info[6] && ready(fd,1)==0x51);
    return 0;
}
static int reject(void){
    int f=-1;
    check(call(220,0x101011,0,&f)==-22);
    word a[12]={spawnfd|0x100000,(word)&f,0,(word)&f,17};
    check(call(435,a,88,0)==-22 && call(435,a,63,0)==-22);
    a[0]=spawnfd;
    a[11]=1;
    check(call(435,a,sizeof a,0)==-7);
    a[1]=1;
    check(call(435,a,88,0)==-14);
    for(int i=0;i<19;i++) check(call(220,spawnfd|17,0,1)==-14);
    check(f==-1 && call(260,-1,0,1)==-10 && openpid(pid(),0)==3);
    return 0;
}
static int recycle(void){
    long old=-1;
    for(int i=0;i<21;i++){
        int fd;
        long c=call(220,spawnfd|17,0,&fd);
        if(!c)return 0;
        check(c>0 && fd>=0);
        if(old>=0){
            check(send(old,0)==-3 && look(old,gone)==-10 && ready(old,1)==0x51);
            closefd(old);
        }
        check(reap(c) && ready(fd,1)==0x51);
        old=fd;
    }
    return 0;
}
static int signals(int group){
    int gate[2];
    check(!call(59,gate,0,0));
    long c=call(220,17,0,0);
    if(!c){
        char b;
        closefd(gate[1]);
        call(63,gate[0],&b,1);
        return 100;
    }
    long f=openpid(c,0);
    check(c>0 && f>=0);
    info[0]=10;
    check(four(424,f,10,info,0)==-1);
    if(group){
        check(four(424,f,0,0,4)==-3 && !call(154,c,c,0));
        check(!four(424,f,0,0,4));
    }
    check(!four(424,f,19,0,group?4:1));
    check(!look(f,2) && info[4]==c && info[2]==5 && info[6]==19 && !ready(f,1));
    check(!four(424,f,18,0,2));
    check(!look(f,8) && info[4]==c && info[2]==6 && info[6]==18);
    check(!send(f,15));
    check(!look(f,gone) && info[4]==c && info[2]==2 && info[6]==15);
    return 0;
}
static int queued(void){
    word mask=1<<9;
    check(!four(135,0,&mask,0,8));
    long inbox=four(74,-1,&mask,8,NB), f=openpid(pid(),0);
    check(inbox>=0 && f>=0);
    info[0]=10;
    info[2]=-1;
    info[4]=pid();
    info[6]=123;
    check(!four(424,f,10,info,0));
    check(call(63,inbox,info,128)==128 && info[0]==10 && info[2]==-1 && info[3]==pid() && info[11]==123);
    check(!send(f,10) && call(63,inbox,info,128)==128 && info[2]==0 && info[3]==pid());
    long t=openpid(pid(),thread);
    check(t>=0 && !send(t,10) && call(63,inbox,info,128)==128 && info[2]==-6);
    check(!four(424,f,10,0,1) && call(63,inbox,info,128)==128 && info[2]==-6);
    check(!four(424,t,10,0,2) && call(63,inbox,info,128)==128 && info[2]==0);
    return 0;
}
static char stack[16384] __attribute__((aligned(16)));
static int gate[2];
extern long spawn(word *args,long size);
#ifdef __x86_64__
asm(".global spawn\nspawn:\n mov $435,%eax\n syscall\n test %rax,%rax\n jnz 1f\n call peer\n ud2\n1: ret\n");
#else
asm(".global spawn\nspawn:\n mov x8,#435\n svc 0\n cbz x0,peer\n ret\n");
#endif
__attribute__((used,noreturn)) static void peer(void) {
    char b;
    if(call(63,gate[0],&b,1)!=1) call(94,220,0,0);
    call(93,0,0,0);
    __builtin_unreachable();
}
// pidfd_open on a non-leader without PIDFD_THREAD changed errno in 6.15.
static long missing_thread_flag(void){
    char fields[6][65];
    if(call(160,fields,0,0))return 0;
    const char *p=fields[2];
    unsigned major=0,minor=0;
    while(*p>='0' && *p<='9')major=major*10+(*p++-'0');
    if(*p++!='.')return 0;
    while(*p>='0' && *p<='9')minor=minor*10+(*p++-'0');
    return major>6 || (major==6 && minor>=15)?-2:-22;
}
static int worker(void){
    check(!call(59,gate,0,0));
    int f=-1;
    word a[11]={0x11f00,(word)&f,0,0,0,(word)stack,sizeof stack};
    long t=spawn(a,sizeof a);
    check(t>0 && f>=0 && flag(f)==1 && (status(f)&thread));
    long second=openpid(t,thread);
    long expected=missing_thread_flag();
    check(expected && openpid(t,0)==expected && second>=0 && get(second,0)>=0);
    check(!send(f,0) && !four(424,second,0,0,2) && !ready(f,1));
    check(call(64,gate[1],"x",1)==1 && (ready(second,0)&1));
    check(look(f,gone)==-10);
    return 0;
}
static int limit(void){
    word r[]={3,3};
    check(!call(164,7,r,0));
    int f=-1;
    check(openpid(pid(),0)==-24 && call(220,spawnfd|17,0,&f)==-24 && f==-1);
    check(call(260,-1,0,1)==-10);
    return 0;
}
static int permission(void){
    int gate[2];
    check(!call(59,gate,0,0));
    long c=call(220,17,0,0);
    if(!c){
        char b;
        return call(63,gate[0],&b,1)!=1;
    }
    long f=openpid(c,0);
    check(c>0 && f>=0 && !call(146,1001,0,0));
    check(send(f,0)==-1 && get(f,0)==-1 && openpid(c,0)>=0);
    check(call(64,gate[1],"x",1)==1 && reap(c));
    return 0;
}
static int field(const char *data,long len,const char *key,long expected){
    for(long i=0;i<len;i++){
        if(i && data[i-1]!='\n')continue;
        long j=0;
        while(key[j] && i+j<len && key[j]==data[i+j])j++;
        if(key[j])continue;
        long at=i+j,sign=1,value=0;
        if(at<len && data[at]=='-'){sign=-1;at++;}
        while(at<len && data[at]>='0' && data[at]<='9')value=10*value+(data[at++]-'0');
        return at<len && data[at]=='\n' && sign*value==expected;
    }
    return 0;
}
static int fdinfo(void){
    int fd=-1;
    long c=call(220,spawnfd|17,0,&fd);
    if(!c)return 0;
    check(c>0 && fd==3 && !look(fd,gone|peek));
    long d=call(56,-100,"/proc/self/fdinfo",0);
    long f=call(56,d,"3",0);
    char b[512];
    check(d>=0 && f>=0 && call(56,d,"03",0)==-2);
    check(call(61,d,b,sizeof b)>0);
    word a[18],z[18];
    check(!four(79,d,"3",a,0) && !call(80,f,z,0) && a[1]==z[1] && (unsigned)z[stat_mode]==0100444);
    check(!call(44,f,z,0) && z[0]==0x9fa0);
    struct vector v[]={{b,5},{b+5,sizeof b-5}};
    long n=call(65,f,v,2);
    check(field(b,n,"Pid:\t",c) && field(b,n,"NSpid:\t",c));
    check(reap(c) && !call(62,f,0,0));
    n=call(63,f,b,sizeof b);
    check(field(b,n,"Pid:\t",-1) && field(b,n,"NSpid:\t",-1));
    closefd(fd);
    check(call(56,d,"3",0)==-2 && openpid(pid(),0)==3);
    n=four(67,f,b,sizeof b,0);
    check(field(b,n,"Pid:\t",pid()));
    return 0;
}
static int autoreap(void){
    word action[4]={1,0,0,0};
    check(!four(134,17,action,0,8));
    int f=-1;
    long c=call(220,spawnfd|17,0,&f);
    if(!c)return 0;
    check(c>0 && f>=0 && (ready(f,0)&1));
    check(look(f,gone)==-10 && ready(f,1)==0x51 && send(f,0)==-3);
    return 0;
}
static int image(void){
    long f=openpid(pid(),0);
    check(f==3 && call(23,f,0,0)==4);
    const char *args[]={"/bin/probe","verify",0};
    call(221,args[0],args,0);
    return 202;
}
static int vforked(void){
    int f=-1;
    word a[11]={0x5100,(word)&f,0,0,17};
    long c=call(435,a,88,0);
    if(!c){
        call(93,0,0,0);
        __builtin_unreachable();
    }
    check(c>0 && f>=0 && !look(f,gone) && info[4]==c && info[6]==0);
    return 0;
}
static int cross(void){
    long f=openpid(pid(),0);
    word set=1<<9;
    check(!four(135,0,&set,0,8));
    long s=four(74,-1,&set,8,NB);
    int record[32]={10,0,-1,0,(int)pid(),0,557};
    long file=four(56,-100,"tmp/input",0xc2,0600);
    check(file>=0 && !call(46,file,16384,0));
    check(four(68,file,record,128,8192-8)==128);
    long base=six(222,0,16384,3,2,file,0);
    check(base>0 && f>=0 && s>=0);
    check(!four(424,f,10,base+8192-8,0));
    check(call(63,s,info,128)==128 && info[0]==10 && info[11]==557);
    return 0;
}
int main(int argc,char **argv){
    (void)later;
    check(argc==2);
    switch(argv[1][0]){
        case 'f':return fdinfo();
        case 'u':return autoreap();
        case 'h':return image();
        case 'v':check(flag(3)==-9 && !flag(4) && !send(4,0));return 0;
        case 'w':return vforked();
        case 'x':return cross();
        case 'e':return errors();
        case 'a':return attributes();
        case 'o':case 'b':return observe(argv[1][0]=='b');
        case 'r':return remote();
        case 'c':case 'm':return birth(argv[1][0]=='m');
        case 'i':return reject();
        case 'z':return recycle();
        case 's':case 'g':return signals(argv[1][0]=='g');
        case 'q':return queued();
        case 't':return worker();
        case 'l':return limit();
        case 'p':return permission();
    }
    return 230;
}
