// SPDX-License-Identifier: GPL-3.0-or-later
#include "arm_probe.h"
#define timer(clock,flags) call(85,clock,flags,0)
#define arm(fd,flags,next,old) four(86,fd,flags,next,old)
#define query(fd,out) call(87,fd,out,0)
#define consume(fd,p,n) call(63,fd,p,n)
#define sigfd(fd,p,flags) four(74,fd,p,8,flags)
#define block(p) four(135,0,p,0,8)
#define deliver(to,sig) call(129,to,sig,0)
#define pid() call(172,0,0,0)
#define bit(n) (1UL<<(n))
#define signo(n) bit((n)-1)
#define dupfd(fd) call(23,fd,0,0)
#define childpid() call(220,17,0,0)
#define pollset(p,n,d) six(73,p,n,d,0,8,0)
#define selectset(n,r,w,e,t,m) six(72,n,r,w,e,t,m)

struct spec { struct duration period, value; };
struct info {
    unsigned signo, error;
    int code;
    unsigned sender, uid, fd, timer, band, overrun, trap;
    int status, integer;
    word pointer, rest[9];
};
_Static_assert(sizeof(struct info)==128,"signalfd_siginfo");
static const struct spec off={0};
static const struct spec quick={{0,0},{0,4000000}};
static const struct spec slow={{0,0},{10,0}};

static int clocks(int id){
    int fd=timer(id,CE|NB);
    struct spec cur={{0,0},{7,8}},old;
    word ticks=0;
    check(fd>=0 && call(25,fd,1,0)==1 && (call(25,fd,3,0)&(NB|3))==(NB|2));
    check(query(fd,&cur)==0 && !cur.value.sec && !cur.value.sub);
    check(consume(fd,&ticks,8)==-11 && consume(fd,&ticks,7)==-22);
    check(arm(fd,0,&slow,&old)==0 && !old.value.sec && !old.value.sub);
    check(arm(fd,0,&off,&old)==0 && old.value.sec>0 && old.value.sec<=10);
    check(call(113,id,&cur.value,0)==0);
    cur.value.sub+=6000000;
    if(cur.value.sub>=1000000000){cur.value.sub-=1000000000;cur.value.sec++;}
    check(arm(fd,3,&cur,0)==0);
    struct pollfd p={fd,1,0};
    struct duration d={2,0};
    check(pollset(&p,1,&d)==1 && p.ready==1 && d.sec>=1);
    check(consume(fd,&ticks,16)==8 && ticks==1);
    check(consume(fd,&ticks,8)==-11 && query(fd,&cur)==0 && !cur.value.sec && !cur.value.sub);
    return 0;
}
static int periods(void){
    long fd=timer(1,NB),ep=call(20,0,0,0);
    struct spec spec={{0,1000000},{0,1000000}},old;
    struct event e={0x80000001,42};
    word count=0;
    check(!ctl(ep,1,fd,&e) && !arm(fd,0,&spec,0));
    check(wait(ep,&e,1,1500)==1 && e.data==42);
    check(!later() && wait(ep,&e,1,0)==0);
    check(!query(fd,&old) && old.period.sub==1000000 && old.value.sub<=1000000);
    check(consume(fd,&count,8)==8 && count>=5);
    check(wait(ep,&e,1,1500)==1);
    check(!arm(fd,0,&off,&old) && old.period.sub==1000000);
    check(wait(ep,&e,1,0)==0 && consume(fd,&count,8)==-11);
    return 0;
}
static int direct(void){
    long fd=timer(1,0),other=dupfd(fd);
    word count=0;
    check(fd>=0 && other>=0 && !arm(other,0,&quick,0));
    closefd(other);
    check(consume(fd,&count,8)==8 && count==1);
    struct spec spec={{0,0},{0,1}};
    check(!arm(fd,1,&spec,0));
    check(consume(fd,&count,8)==8 && count==1);
    return 0;
}
static int reschedule(int nested){
    long fd=timer(1,0),ep=call(20,0,0,0),top=call(20,0,0,0);
    struct event e={1,95};
    check(!arm(fd,0,&slow,0) && !ctl(ep,1,fd,&e) && !ctl(top,1,ep,&e));
    long child=childpid();
    if(!child){
        check(!later() && !arm(fd,0,&quick,0));
        return 0;
    }
    word n=0;
    if(nested)check(wait(top,&e,1,1000)==1 && wait(ep,&e,1,0)==1);
    check(consume(fd,&n,8)==8 && n==1 && reap(child));
    return 0;
}
static int competing(void){
    int a=timer(1,NB),b=timer(1,NB);
    struct pollfd f[]={{a,1,0},{b,1,0}};
    struct duration shortwait={0,2000000},longwait={2,0};
    check(!arm(a,0,&slow,0) && pollset(f,2,&shortwait)==0);
    check(!shortwait.sec && !shortwait.sub);
    check(!arm(b,0,&quick,0) && pollset(f,2,&longwait)==1);
    check(!f[0].ready && f[1].ready==1 && longwait.sec>=1);
    return 0;
}
static int timer_errors(void){
    long fd=timer(1,NB);
    struct spec s={{0,0},{0,1000000000}};
    word n=0;
    check(timer(2,0)==-22 && timer(1,1)==-22);
    check(arm(fd,0,&s,0)==-22 && arm(fd,4,&quick,0)==-22 && arm(-1,0,-1,0)==-14);
    check(arm(1,0,&quick,0)==-22 && query(-1,&s)==-9 && query(fd,-1)==-14);
    check(arm(fd,0,&slow,-1)==-14 && !query(fd,&s) && s.value.sec>0);
    check(arm(fd,0,&quick,0)==0 && !later() && consume(fd,-1,8)==-14);
    check(consume(fd,&n,8)==8 && n==1);
    check(!arm(fd,0,&quick,0) && !later() && consume(fd,0,8)==-14);
    check(consume(fd,&n,8)==-11);
    check(call(64,fd,&n,8)==-22);
    return 0;
}
static int restore_ticks(void){
    long fd=timer(1,NB);
    word n=0;
    check(call(29,fd,0x40085400,&n)==-22);
    check(call(29,fd,0x40085400,-1)==-14);
    n=123456789;
    check(!call(29,fd,0x40085400,&n));
    n=0;
    int alias=dupfd(fd);
    check(alias>=0 && consume(alias,&n,8)==8 && n==123456789);
    check(consume(fd,&n,8)==-11);
    int real=timer(0,NB);
    struct spec at={{2,0},{0,0}};
    check(real>=0 && !call(113,0,&at.value,0) && at.value.sec>9);
    at.value.sec-=9;
    check(!arm(real,1,&at,0));
    check(consume(real,&n,8)==8 && n==5);
    check(!query(real,&at) && !at.value.sec && at.value.sub>0);
    for(int mode=0;mode<4;mode++){
        check(!call(113,0,&at.value,0));
        at.value.sec-=9;
        check(!arm(real,1,&at,0));
        struct pollfd p={real,1,0};
        struct duration limit={1,0};
        check(pollset(&p,1,&limit)==1 && p.ready==1);
        if(mode==1)check(!query(real,&at));
        n=mode==2?~0UL:mode==3?~0UL-3:73;
        check(!call(29,real,0x40085400,&n));
        if(mode==3)check(consume(real,&n,8)==-11);
        else check(consume(real,&n,8)==8 && n==(mode==0?77:mode==1?73:3));
    }
    return 0;
}
static int signals(void){
    word set=signo(10)|signo(12);
    struct info records[3]={0};
    check(!block(&set));
    int fd=sigfd(-1,&set,CE|NB);
    check(fd>=0 && call(25,fd,1,0)==1 && (call(25,fd,3,0)&(NB|3))==(NB|2));
    check(consume(fd,records,127)==-22 && consume(fd,records,128)==-11);
    check(!deliver(pid(),12) && !deliver(pid(),10) && !deliver(pid(),10));
    check(consume(fd,records,sizeof records)==256);
    check(records[0].signo==10 && records[1].signo==12 && !records[0].code);
    check(records[0].sender==pid() && records[1].uid==call(174,0,0,0));
    check(consume(fd,records,128)==-11);
    check(!call(131,pid(),call(178,0,0,0),12));
    check(consume(fd,records,128)==128 && records[0].code==-6);
    return 0;
}
static int queued(void){
    word set=signo(40);
    struct info records[3];
    check(!block(&set));
    int fd=sigfd(-1,&set,NB);
    int raw[32]={40,0,-1,0,(int)pid(),(int)call(174,0,0,0),37,1};
    check(!call(138,pid(),40,raw));
    raw[6]++;
    check(!call(138,pid(),40,raw));
    check(consume(fd,records,sizeof records)==256);
    check(records[0].signo==40 && records[0].code==-1 && records[0].integer==37);
    check(records[1].pointer==0x100000026UL);
    return 0;
}
static int sigwait(int mode){
    word set=signo(10);
    struct info info;
    check(!block(&set));
    int fd=sigfd(-1,&set,0),ep=call(20,0,0,0);
    struct event e={1,7};
    check(!ctl(ep,1,fd,&e));
    long parent=pid(),child=childpid();
    if(!child){
        check(!later() && !deliver(parent,10));
        return 0;
    }
    if(mode==1)check(wait(ep,&e,1,1500)==1 && e.data==7);
    struct duration d={2,0};
    struct pollfd p={fd,1,0};
    if(mode==2)check(pollset(&p,1,&d)==1 && p.ready==1);
    word read=bit(fd);
    if(mode==3)check(selectset(fd+1,&read,0,0,&d,0)==1 && read==bit(fd));
    check(consume(fd,&info,128)==128 && info.sender==child && info.signo==10);
    check(reap(child) && wait(ep,&e,1,0)==0);
    return 0;
}
static int child_exit(void){
    word set=signo(17);
    struct info info;
    check(!block(&set));
    int fd=sigfd(-1,&set,0);
    long child=childpid();
    if(!child){
        check(!later());
        return 0;
    }
    check(consume(fd,&info,128)==128);
    check(info.signo==17 && info.sender==child && info.code==1 && info.status==0);
    check(reap(child));
    return 0;
}
static int reader(void){
    word set=signo(10)|signo(12),first=signo(10),second=signo(12);
    struct info info;
    check(!block(&set));
    int fd=sigfd(-1,&first,CE|NB),other=dupfd(fd);
    check(fd>=0 && other>=0 && !deliver(pid(),10));
    long child=childpid();
    if(!child){
        check(consume(fd,&info,128)==-11);
        check(!deliver(pid(),10) && consume(fd,&info,128)==128 && info.sender==pid());
        check(sigfd(other,&second,0)==other);
        return 0;
    }
    check(reap(child));
    check(consume(fd,&info,128)==-11 && !deliver(pid(),12));
    check(consume(fd,&info,128)==128 && info.signo==12);
    check(sigfd(other,&first,0)==other && consume(fd,&info,128)==128 && info.signo==10);
    check(call(25,fd,1,0)==1 && call(25,other,1,0)==0 && (call(25,other,3,0)&NB));
    return 0;
}
static int retarget(void){
    word set=signo(10)|signo(12),first=signo(10),second=signo(12);
    struct info info;
    check(!block(&set));
    int fd=sigfd(-1,&first,0);
    long parent=pid(),child=childpid();
    if(!child){
        check(!later() && sigfd(fd,&second,0)==fd);
        check(!later() && !deliver(parent,12));
        return 0;
    }
    struct duration d={2,0};
    struct pollfd p={fd,1,0};
    check(pollset(&p,1,&d)==1 && d.sec==1);
    check(consume(fd,&info,128)==128 && info.signo==12 && reap(child));
    return 0;
}
static int sig_errors(void){
    word set=signo(10);
    struct info info;
    check(!block(&set));
    check(sigfd(-1,&set,1)==-22 && four(74,-1,&set,4,0)==-22);
    check(sigfd(-1,-1,0)==-14 && sigfd(1,&set,0)==-22 && sigfd(-2,&set,0)==-9);
    int fd=sigfd(-1,&set,NB);
    check(!deliver(pid(),10) && consume(fd,-1,128)==-14);
    check(consume(fd,&info,128)==128 && info.signo==10);
    check(!deliver(pid(),10) && consume(fd,0,128)==-14);
    check(consume(fd,&info,128)==-11);
    check(call(64,fd,&info,128)==-22);
    return 0;
}
static int select_bits(void){
    int fd=call(19,1,0,0);
    word r=bit(fd),w=r,e=r;
    struct duration zero={0,0};
    check(selectset(fd+1,&r,&w,&e,&zero,0)==2 && r==bit(fd) && w==bit(fd) && !e);
    r=bit(56);
    check(selectset(57,&r,0,0,&zero,0)==-9);
    check(selectset(-1,0,0,0,0,0)==-22 && selectset(1,-1,0,0,0,0)==-14);
    check(selectset(0,-1,-1,-1,&zero,0)==0);
    r=bit(fd);
    check(selectset(fd,&r,0,0,&zero,0)==0 && !r);
    return 0;
}
static volatile int caught;
static void handler(int n){caught=n;}
static int mask_wait(void){
    word set=signo(10),empty=0,mask[]={(word)&empty,8},before=0;
    word action[]={(word)handler,0,0,0};
    struct duration time={1,0};
    check(!four(134,10,action,0,8) && !block(&set) && !deliver(pid(),10));
    check(selectset(0,0,0,0,&time,mask)==-4 && caught==10);
    check(!four(135,0,0,&before,8) && (before&set));
    mask[1]=4;
    check(selectset(0,0,0,0,&time,mask)==-22);
    return 0;
}
static int mixed(void){
    word set=signo(10),count;
    check(!block(&set));
    int ep=call(20,0,0,0),t=timer(1,NB),s=sigfd(-1,&set,NB);
    struct event a={0x80000001,1},b={0x80000001,2},e[2];
    check(!ctl(ep,1,t,&a) && !ctl(ep,1,s,&b) && !arm(t,0,&quick,0));
    check(wait(ep,e,2,1500)==1 && e[0].data==1);
    check(consume(t,&count,8)==8 && !deliver(pid(),10));
    check(wait(ep,e,2,0)==1 && e[0].data==2);
    check(wait(ep,e,2,0)==0);
    struct info info;
    check(consume(s,&info,128)==128 && !deliver(pid(),10));
    check(wait(ep,e,2,0)==1 && e[0].data==2);
    return 0;
}
extern int timerfd_create(int,int);
extern int timerfd_settime(int,int,const struct spec *,struct spec *);
extern int timerfd_gettime(int,struct spec *);
extern int signalfd(int,const void *,int);
extern int pselect(int,void *,void *,void *,const struct duration *,const void *);
extern long read(int,void *,word);
static int libc_wait(void){
    int fd=timerfd_create(1,0);
    word set[16]={signo(10)},fds[16]={bit(fd)},ticks;
    struct spec old;
    struct duration d={1,0};
    check(fd>=0 && !timerfd_settime(fd,0,&quick,&old));
    check(pselect(fd+1,fds,0,0,&d,0)==1 && fds[0]==bit(fd));
    check(read(fd,&ticks,8)==8 && ticks==1 && !timerfd_gettime(fd,&old));
    int s=signalfd(-1,set,0);
    struct info info;
    check(!block(set) && !deliver(pid(),10) && read(s,&info,128)==128 && info.signo==10);
    return 0;
}

static int ignored(void){
    word set=signo(10);
    word action[]={1,0,0,0};
    struct info info;
    check(!four(134,10,action,0,8) && !block(&set));
    long fd=sigfd(-1,&set,NB);
    check(!deliver(pid(),10) && consume(fd,&info,128)==128 && info.signo==10);
    return 0;
}
static int vectors(void){
    word set=signo(10),ticks=0;
    check(!block(&set));
    struct info info;
    struct vector a[]={{&ticks,3},{(char *)&ticks+3,5}};
    struct vector b[]={{&info,64},{(char *)&info+64,64}};
    long t=timer(1,NB),s=sigfd(-1,&set,NB);
    check(!arm(t,0,&quick,0) && !later());
    check(call(65,t,a,2)==8 && ticks==1);
    check(!deliver(pid(),10));
    check(call(65,s,b,2)==128 && info.signo==10);
    return 0;
}

static int interrupt_wait(int mode){
    word action[]={(word)handler,mode==2?0x10000000:0,0,0};
    check(!four(134,10,action,0,8));
    long t=timer(1,0),parent=pid(),child=childpid();
    if(!child){
        check(!later() && !deliver(parent,10));
        if(mode==2)check(!later() && !arm(t,0,&quick,0));
        return 0;
    }
    word ticks=0;
    if(!mode)check(selectset(0,0,0,0,0,0)==-4);
    else check(consume(t,&ticks,8)==(mode==2?8:-4));
    check(caught==10 && ticks==(mode==2) && reap(child));
    return 0;
}

static int select_hup(void){
    int p[2];
    check(!call(59,p,0,0));
    closefd(p[1]);
    struct duration d={0,5000000};
    word except=bit(p[0]),read=except;
    check(selectset(p[0]+1,0,0,&except,&d,0)==0 && !except && !d.sub);
    check(selectset(p[0]+1,&read,0,0,&d,0)==1 && read==bit(p[0]));
    return 0;
}

static int fd_ops(void){
    word set=signo(10),meta[16];
    int fds[]={timer(1,0),sigfd(-1,&set,0)};
    for(int k=0;k<2;k++){
        int fd=fds[k],nonblock=1;
        check(fd>=0 && !call(80,fd,meta,0) && (meta[2]&0170777)==0600);
        check(!call(29,fd,0x5421,&nonblock) && (call(25,fd,3,0)&NB));
        check(!call(25,fd,4,0) && !(call(25,fd,3,0)&NB));
        check(!call(29,fd,0x5451,0) && call(25,fd,1,0)==1);
        check(call(62,fd,0,0)==0);
        check(four(67,fd,meta,8,0)==-29);
    }
    return 0;
}

#define sigtake(set,info,delay) four(137,set,info,delay,8)

static int wait_errors(void){
    word set=signo(10);
    struct duration bad={-1,0};
    check(four(137,1,1,1,7)==-22 && sigtake(1,0,0)==-14);
    check(sigtake(&set,0,1)==-14 && sigtake(&set,0,&bad)==-22);
    bad=(struct duration){0,1000000000};
    check(sigtake(&set,0,&bad)==-22);
    check(!block(&set) && !deliver(pid(),10));
    check(sigtake(&set,1,&off.value)==-14);
    check(sigtake(&set,0,&off.value)==-11);
    return 0;
}

static int wait_queue(void){
    word set=signo(10)|signo(40),old=0;
    int raw[32]={40,0,-1,0,(int)pid(),(int)call(174,0,0,0),71,1};
    int info[32]={0};
    check(!block(&set));
    check(!call(138,pid(),40,raw));
    raw[6]++;
    check(!call(138,pid(),40,raw));
    check(!deliver(pid(),10) && !deliver(pid(),10));
    check(sigtake(&set,0,&off.value)==10);
    check(sigtake(&set,info,&off.value)==40);
    check(info[0]==40 && info[2]==-1 && info[4]==pid() && info[6]==71 && info[7]==1);
    check(sigtake(&set,info,0)==40 && info[6]==72);
    check(sigtake(&set,0,&off.value)==-11);
    check(!four(135,2,0,&old,8) && (old&set)==set);
    return 0;
}

static int wait_child(int mode){
    word set=signo(mode==0?17:12);
    int info[32]={0};
    word action[]={(word)handler,0x10000000,0,0};
    if(mode==2)check(!four(134,10,action,0,8));
    check(!block(&set));
    long parent=pid(),child=childpid();
    if(!child){
        check(!later());
        if(mode)check(!deliver(parent,mode==1?12:10));
        return 0;
    }
    check(child>0);
    long value=sigtake(&set,info,mode==1?0:&slow.value);
    if(mode==2)check(value==-4 && caught==10);
    else {
        check(value==(mode?12:17) && info[0]==value && info[4]==child);
        check(info[2]==(mode?0:1) && !info[6]);
    }
    check(reap(child));
    // A second timer must not inherit the interrupted wait's alarm.
    check(!later() && sigtake(&set,0,&quick.value)==-11);
    return 0;
}

static int wait_timeout(void){
    word set=signo(9)|signo(19);
    struct duration begin,end;
    check(!call(113,1,&begin,0) && sigtake(&set,0,&quick.value)==-11);
    check(!call(113,1,&end,0));
    check((end.sec-begin.sec)*1000000000+end.sub-begin.sub>=quick.value.sub);
    return 0;
}

extern int sigwaitinfo(const void *,void *);
extern int sigtimedwait(const void *,void *,const struct duration *);
static int wait_libc(void){
    word mask[16]={signo(12)};
    int info[32]={0};
    check(!block(mask) && !deliver(pid(),12));
    check(sigwaitinfo(mask,info)==12 && info[0]==12 && info[4]==pid());
    check(!deliver(pid(),12) && sigtimedwait(mask,0,&quick.value)==12);
    return 0;
}

static int suspend_pending(void){
    word mask=signo(10),empty=0,old=0;
    word action[]={(word)handler,0,0,0};
    check(!four(134,10,action,0,8) && !block(&mask) && !deliver(pid(),10));
    check(!caught && call(133,&empty,8,0)==-4 && caught==10);
    check(!four(135,2,0,&old,8) && (old&mask)==mask);
    return 0;
}

int main(int argc,char **argv){
    if(argc!=2)return 125;
    switch(argv[1][0]){
        case 'a':return clocks(0);
        case 'b':return clocks(1);
        case 'c':return clocks(7);
        case 'd':return periods();
        case 'e':return direct();
        case 'f':return reschedule(0);
        case 'g':return reschedule(1);
        case 'h':return competing();
        case 'i':return timer_errors();
        case 'j':return restore_ticks();
        case 'k':return signals();
        case 'l':return queued();
        case 'm':return sigwait(0);
        case 'n':return sigwait(1);
        case 'o':return sigwait(2);
        case 'p':return sigwait(3);
        case 'q':return child_exit();
        case 'r':return reader();
        case 's':return retarget();
        case 't':return sig_errors();
        case 'u':return select_bits();
        case 'v':return mask_wait();
        case 'w':return mixed();
        case 'x':return libc_wait();
        case 'y':return ignored();
        case 'z':return vectors();
        case 'A':return interrupt_wait(0);
        case 'B':return interrupt_wait(1);
        case 'C':return interrupt_wait(2);
        case 'D':return select_hup();
        case 'E':return fd_ops();
        case 'F':return wait_errors();
        case 'G':return wait_queue();
        case 'H':return wait_child(0);
        case 'I':return wait_child(1);
        case 'J':return wait_child(2);
        case 'K':return wait_timeout();
        case 'L':return suspend_pending();
        case 'M':return wait_libc();
        default:return 127;
    }
}
