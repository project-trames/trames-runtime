// SPDX-License-Identifier: GPL-3.0-or-later
#include "arm_probe.h"

#define bit(s) (1UL<<((s)-1))
#define get(i,t) call(102,i,t,0)
#define set(i,t,o) call(103,i,t,o)
#define parent(s) call(167,1,s,0)
#define query(p) call(167,2,p,0)
#define fork() call(220,17,0,0)
#define block(m) four(135,0,&(m),0,8)
struct timer {long sec,us,left,sub;};
static int active(struct timer t){return t.left||t.sub;}
static int take(int sig,int timeout){
    word mask=bit(sig);
    struct duration d={timeout,0};
    int info[32]={0};
    return four(137,&mask,info,&d,8)==sig && info[0]==sig;
}
static int errors(void){
    struct timer t={0,0,1,0},old;
    check(get(3,&old)==-22 && set(-1,&t,0)==-22);
    check(get(0,0)==-14 && set(0,1,0)==-14);
    for(int i=0;i<3;i++){
        t=(struct timer){0,999999,3,0};
        check(set(i,&t,1)==-14 && !get(i,&old) && active(old) && old.us==999999);
        t.us=1000000;
        check(set(i,&t,0)==-22);
        t.us=0;t.left=-1;
        check(set(i,&t,0)==-22 && !get(i,&old) && active(old));
        t=(struct timer){0,1,1,0};
        check(!set(i,&t,&t) && t.us==999999 && active(t));
        check(!set(i,0,&old) && old.us==1 && active(old));
        check(!get(i,&old) && !active(old));
    }
    return 0;
}
static int real(void){
    word mask=bit(14);
    struct timer t={0,7000,0,5000},old;
    check(!block(mask) && !set(0,&t,&old) && !active(old));
    for(int i=0;i<3;i++)check(take(14,1));
    check(!set(0,0,&old) && old.us==7000);
    while(take(14,0)){}
    check(!later() && !take(14,0));
    t.us=0;
    check(!set(0,&t,0) && take(14,1) && !get(0,&old) && !active(old));
    return 0;
}
static int cpu(int i){
    int sig=25+i;
    word mask=bit(sig);
    struct timer t={0,7000,0,30000},old;
    check(!block(mask) && !set(i,&t,0));
    for(int n=0;n<5;n++)check(!later());
    check(!get(i,&old) && active(old) && !take(sig,0));
    for(int j=0;j<2;j++){
        int seen=0;
        for(int n=0;n<10000 && !seen;n++){
            for(volatile int x=0;x<50000;x++){}
            seen=take(sig,0);
        }
        check(seen);
    }
    check(!set(i,0,&old) && old.us==7000);
    return 0;
}
// No intervening syscall or runnable sibling can drive a software poll.
static int preempt(void){
    for(int i=0;i<3;i++){
        long child=fork();
        if(!child){
            struct timer t={0,0,0,12000};
            check(!set(i,&t,0));
            for(word n=0;n<300000000;n++)asm volatile("nop");
            return 211;
        }
        int status=-1;
        check(child>0 && call(260,child,&status,0)==child);
        check(status==(i?25+i:14));
    }
    return 0;
}
// ITIMER_REAL is the only wake source during an indefinite signal wait.
static int idle(void){
    word mask=bit(14);
    struct timer t={0,0,0,5000};
    check(!block(mask) && !set(0,&t,0));
    check(four(137,&mask,0,0,8)==14);
    return 0;
}
static int reset(void){
    struct timer t={0,10000,10,0},old;
    int sig=-1;
    check(!parent(64) && parent(65)==-22 && query(0)==-14 && !query(&sig) && sig==64);
    for(int i=0;i<3;i++)check(!set(i,&t,0));
    long child=fork();
    if(!child){
        for(int i=0;i<3;i++)check(!get(i,&old) && !active(old) && !old.us);
        check(!query(&sig) && !sig);
        return 0;
    }
    check(reap(child) && !query(&sig) && sig==64);
    for(int i=0;i<3;i++)check(!set(i,0,&old) && active(old));
    check(!parent(0) && !query(&sig) && !sig);
    return 0;
}
static int privilege(void){
    int sig=-1;
    check(!parent(15) && !call(146,65534,65534,65534) && !query(&sig) && !sig);
    return 0;
}
static int image(int after){
    struct timer t={0,1234,10,0},old;
    int sig=-1;
    if(after){
        check(!query(&sig) && sig==12);
        for(int i=0;i<3;i++)check(!get(i,&old) && active(old) && old.us==1234);
        return 0;
    }
    check(!parent(12));
    for(int i=0;i<3;i++)check(!set(i,&t,0));
    char *argv[]={"/bin/probe","after",0};
    call(221,argv[0],argv,0);
    return 249;
}
static char stack[16384] __attribute__((aligned(16)));
static long child,creator;
static int pipes[2],joined;
extern long spawn(word,void *,word,word,int *);
asm(".global spawn\nspawn:\n mov x8,#220\n svc 0\n cbnz x0,1f\n b peer\n1: ret\n");
__attribute__((used,noreturn)) static void peer(void){
    int s=-1;
    struct timer t;
    if(query(&s) || s || get(0,&t) || !active(t))call(94,221,0,0);
    creator=call(172,0,0,0);
    child=fork();
    if(!child){
        word mask=bit(12);
        int info[32]={0};
        struct duration d={2,0};
        if(block(mask) || parent(12) || call(64,pipes[1],"x",1)!=1)call(94,222,0,0);
        if(four(137,&mask,info,&d,8)!=12 || info[4]!=creator || call(173,0,0,0)!=creator)call(94,223,0,0);
    } else if(child<0 || call(63,pipes[0],&s,1)!=1)call(94,224,0,0);
    call(93,0,0,0);
    __builtin_unreachable();
}
static int owner(void){
    struct timer t={0,0,10,0};
    joined=1;
    check(!parent(10) && !set(0,&t,0) && !call(59,pipes,0,0));
    check(spawn(0x210f00,stack+sizeof stack,0,0,&joined)>0);
    for(int i=0;i<150 && __atomic_load_n(&joined,__ATOMIC_ACQUIRE);i++)later();
    check(!joined && reap(child));
    return 0;
}
int main(int argc,char **argv){
    if(argc!=2)return 250;
    switch(argv[1][0]){
        case 'e':return errors();
        case 'r':return real();
        case 'v':return cpu(1);
        case 'p':return cpu(2);
        case 'b':return preempt();
        case 'w':return idle();
        case 'f':return reset();
        case 'o':return owner();
        case 's':return privilege();
        case 'i':return image(0);
        case 'a':return image(1);
    }
    return 251;
}
