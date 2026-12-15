// SPDX-License-Identifier: GPL-3.0-or-later
#include "arm_probe.h"

#define pid() call(172,0,0,0)
#define tid() call(178,0,0,0)
#define fork() call(220,17,0,0)
#define signal(p,s) call(129,p,s,0)
#define waitfor(p,st,opt) four(260,p,st,opt,0)
#define NOTHREAD 0x20000000
static char stack[128][16384] __attribute__((aligned(16)));
static int joined[128], gate, pipes[2], ready, events;
static long parent, child, result;
enum { FUTEX, PIPE, SURVIVE, WAIT, BIRTH, VFORK, FINISH, MANY, SIGWAIT };
extern long spawn(word,void *,word,word,int *,word);
asm(".global spawn\nspawn:\n mov x8,#220\n svc 0\n cbnz x0,1f\n mov x0,x5\n b peer\n1: ret\n");

static long start(int index, int mode) {
    joined[index]=1;
    return spawn(0x210f00,stack[index]+sizeof stack[index],0,0,&joined[index],mode);
}
static int join(int index) {
    for (int i=0;i<150;i++) {
        if (!__atomic_load_n(&joined[index],__ATOMIC_ACQUIRE)) return 1;
        later();
    }
    return 0;
}
static void die(int status) __attribute__((noreturn));
static void die(int status) {
    call(94,status,0,0);
    __builtin_unreachable();
}
__attribute__((used,noreturn)) static void peer(int mode) {
    if (tid()==pid() || call(131,pid(),tid(),0)) die(201);
    switch(mode) {
    case SIGWAIT: {
        word set=1UL<<11;
        int info[32]={0};
        struct duration limit={1,0};
        if (call(64,pipes[1],"x",1)!=1) die(213);
        result=four(137,&set,info,&limit,8);
        if (result!=12 || info[0]!=12 || info[4]!=parent) die(214);
        break;
    }
    case MANY: {
        __atomic_fetch_add(&ready,1,__ATOMIC_RELEASE);
        if (call(63,pipes[0],&(char){0},1)!=1) die(210);
        word count=0;
        if (call(63,events,&count,8)!=8 || count!=1) die(211);
        while (!__atomic_load_n(&gate,__ATOMIC_ACQUIRE)) {
            long rv=call(98,&gate,128,0);
            if (rv && rv!=-11) die(212);
        }
        break;
    }
    case FUTEX:
        call(98,&gate,128,0);
        die(202);
    case PIPE:
        if (call(63,pipes[0],&(char){0},1)!=1) die(203);
        break;
    case SURVIVE:
        if (later() || pid()!=child || call(173,0,0,0)!=parent || signal(child,0)) die(204);
        if (start(1,FINISH)<0 || !join(1)) die(205);
        break;
    case WAIT:
        if (waitfor(child,0,NOTHREAD|1)!=-10) die(206);
        result=waitfor(child,0,0);
        break;
    case BIRTH:
        child=fork();
        if (!child) die(call(173,0,0,0)!=parent);
        break;
    case VFORK: {
        long p=call(220,0x4111,0,0);
        if (!p) {
            gate=71;
            call(93,0,0,0);
            __builtin_unreachable();
        }
        if (gate!=71 || !reap(p)) die(207);
        break;
    }
    }
    call(93,mode==SURVIVE ? 42 : 0,0,0);
    __builtin_unreachable();
}

static int signal_recipient(void) {
    word mask=1UL<<11,pending=0;
    char byte;
    check(!four(135,0,&mask,0,8) && !call(59,pipes,0,0));
    check(start(0,SIGWAIT)>0 && call(63,pipes[0],&byte,1)==1);
    // Both members block SIGUSR2. Only the nonleader is waiting for it.
    check(!later() && !signal(parent,12) && join(0) && result==12);
    check(!call(136,&pending,8,0) && !(pending&mask));
    return 0;
}

static int capacity(void) {
    check(!call(59,pipes,0,0));
    for (int i=0;i<19;i++) check(start(i,FUTEX)>0);
    check(start(19,PIPE)>0 && !later());
    check(call(64,pipes[1],"x",1)==1 && join(19));
    for (int i=0;i<6;i++) {
        long p=fork();
        check(p>=0);
        if (!p) {
            check(pid()==tid() && call(173,0,0,0)==parent);
            long t=start(20,FUTEX);
            check(t>0 && call(131,parent,t,0)==-3 && !call(131,pid(),t,0));
            check(start(21,PIPE)>0 && !later());
            die(0);
        }
        check(reap(p) && waitfor(p,0,1)==-10);
    }
    return 0;
}
static int survivor(void) {
    long p=fork();
    check(p>=0);
    if (!p) {
        child=pid();
        check(start(0,SURVIVE)>0);
        call(93,37,0,0);
        __builtin_unreachable();
    }
    int status=0;
    check(waitfor(p,&status,0)==p && status==(42<<8));
    return 0;
}
static int ownership(void) {
    check(start(0,BIRTH)>0 && join(0) && child>0);
    int st=-1;
    check(waitfor(child,&st,NOTHREAD)==child && !st);
    child=fork();
    check(child>=0);
    if (!child) die(0);
    check(start(0,WAIT)>0 && join(0) && result==child);
    check(waitfor(child,0,0)==-10);
    return 0;
}
static int contest(void) {
    child=fork();
    check(child>=0);
    if (!child) {
        later();
        later();
        die(0);
    }
    check(start(0,WAIT)>0);
    long local=waitfor(child,0,0);
    check(join(0));
    check((local==child && result==-10) || (local==-10 && result==child));
    return 0;
}
static int stop(void) {
    long p=fork();
    check(p>=0);
    if (!p) {
        check(start(0,FUTEX)>0 && !later());
        check(!signal(pid(),19));
        call(98,&gate,128,0);
        die(208);
    }
    int st=-1;
    long fd=call(434,p,0,0);
    check(fd>=0 && waitfor(p,&st,2)==p && st==0x137f);
    check(!four(424,fd,18,0,0));
    check(waitfor(p,&st,8)==p && st==0xffff);
    check(!four(424,fd,9,0,0));
    check(waitfor(p,&st,0)==p && st==9 && four(424,fd,0,0,0)==-3);
    closefd(fd);
    return 0;
}
// Keep slots 1..127 live across the pipe and eventfd wakeups. An
// additional task is refused only in the fixed-size Guest profile.
static int many(int guest){
    char bytes[127]={0};
    check(!call(59,pipes,0,0));
    events=call(19,0,1,0);
    check(events>=0);
    for(int wave=0;wave<2;wave++){
        ready=0;
        gate=0;
        for(int i=0;i<127;i++)check(start(i,MANY)>0);
        if(guest)check(start(127,FINISH)==-11);
        while(__atomic_load_n(&ready,__ATOMIC_ACQUIRE)!=127)check(!later());
        check(!later() && call(64,pipes[1],bytes,127)==127);
        check(!later() && call(64,events,&(word){127},8)==8);
        check(!later());
        __atomic_store_n(&gate,1,__ATOMIC_RELEASE);
        check(call(98,&gate,129,127)>=0);
        for(int i=0;i<127;i++)check(join(i));
    }
    return 0;
}
int main(int argc,char **argv) {
    check(argc==2);
    parent=pid();
    switch(argv[1][0]) {
    case 'r': return signal_recipient();
    case 'm': return many(argv[1][4]=='-');
    case 'c': return capacity();
    case 'l': return survivor();
    case 'o': return ownership();
    case 'w': return contest();
    case 's': return stop();
    case 'v': check(start(0,VFORK)>0 && join(0) && gate==71); return 0;
    }
    return 1;
}
