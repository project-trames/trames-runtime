// SPDX-License-Identifier: GPL-3.0-or-later
#include "arm_probe.h"

#define pid() call(172,0,0,0)
#define tid() call(178,0,0,0)
#define fork() call(220,17,0,0)
#define signal(p,s) call(129,p,s,0)
#define waitfor(p,st,opt) four(260,p,st,opt,0)
#define NOTHREAD 0x20000000
#ifndef WORKERS
#define WORKERS 288
#endif
_Static_assert(WORKERS>=192,"context wave needs 192 worker stacks");
static char stack[WORKERS+2][16384] __attribute__((aligned(16)));
static int joined[WORKERS+2], gate, pipes[2], ready, registered, events;
static long parent, child, result;
enum { FUTEX, PIPE, SURVIVE, WAIT, BIRTH, VFORK, FINISH, MANY, SIGWAIT, PRIVATE };
extern long spawn(word,void *,word,word,int *,word);
#ifdef __x86_64__
// Linux clone on amd64 takes child_tid before TLS. Enter peer on the child's new stack.
asm(".global spawn\nspawn:\n mov %r8,%r10\n mov %rcx,%r8\n mov $56,%eax\n syscall\n"
    "test %rax,%rax\n jnz 1f\n mov %r9,%rdi\n call peer\n ud2\n1: ret\n");
#else
asm(".global spawn\nspawn:\n mov x8,#220\n svc 0\n cbnz x0,1f\n mov x0,x5\n b peer\n1: ret\n");
#endif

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
    case PRIVATE: {
        // This task gets private files_struct and fs_struct objects.
        // The parent's last writer remains the only source of POLLHUP.
        if(call(97,0x600,0,0) || call(57,pipes[1],0,0) ||
           call(166,077,0,0)!=022)die(215);
        struct pollfd p={pipes[0],1,0};
        struct duration limit={3,0};
        __atomic_fetch_add(&ready,1,__ATOMIC_RELEASE);
        if(six(73,&p,1,&limit,0,8,0)!=1 || !(p.ready&16))die(216);
        if(call(166,022,0,0)!=077 || call(25,pipes[1],1,0)!=-9)die(217);
        break;
    }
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
        __atomic_fetch_add(&registered,1,__ATOMIC_RELEASE);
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
// Force several independent bitmap words, a wrapped runnable queue,
// multiple futex wake batches and reuse of the entire high range.
static int set_threads(long policy,unsigned n){
    char digits[16];
    int first=sizeof digits;
    do{digits[--first]='0'+n%10;n/=10;}while(n);
    long len=sizeof digits-first;
    return four(68,policy,digits+first,len,0)==len;
}
static int many(int guest){
    static char bytes[WORKERS];
    check(!call(59,pipes,0,0));
    events=call(19,0,1,0);
    check(events>=0);
    long policy=-1;
    if(guest){
        policy=call(56,-100,"/proc/sys/kernel/threads-max",2);
        check(policy>=0 && set_threads(policy,WORKERS+1));
    }
    for(int wave=0;wave<2;wave++){
        ready=registered=gate=0;
        for(int i=0;i<WORKERS;i++)check(start(i,MANY)>0);
        while(__atomic_load_n(&ready,__ATOMIC_ACQUIRE)!=WORKERS)check(!later());
        if(guest){
            check(start(WORKERS,FINISH)==-11);
            check(set_threads(policy,WORKERS+3));
        }
        check(start(WORKERS,BIRTH)>0 && join(WORKERS) && reap(child));
        if(guest)check(set_threads(policy,WORKERS+1));
        check(call(64,pipes[1],bytes,WORKERS)==WORKERS);
        check(!later() && call(64,events,&(word){WORKERS},8)==8);
        while(__atomic_load_n(&registered,__ATOMIC_ACQUIRE)!=WORKERS)check(!later());
        check(!later());
        __atomic_store_n(&gate,1,__ATOMIC_RELEASE);
        long n=call(98,&gate,129,WORKERS);
        check(n>=0 && (!guest || n==WORKERS));
        for(int i=0;i<WORKERS;i++)check(join(i));
    }
    return 0;
}
static int contexts(void){
    call(166,022,0,0);
    for(int wave=0;wave<2;wave++){
        ready=0;
        check(!call(59,pipes,0,0));
        for(int i=0;i<192;i++)check(start(i,PRIVATE)>0);
        while(__atomic_load_n(&ready,__ATOMIC_ACQUIRE)!=192)check(!later());
        check(call(166,022,0,0)==022 && !call(57,pipes[1],0,0));
        for(int i=0;i<192;i++)check(join(i));
        closefd(pipes[0]);
    }
    return 0;
}
static int terminate_many(void){
    check(!call(59,pipes,0,0));
    long p=fork();
    check(p>=0);
    if(!p){
        events=call(19,0,1,0);
        check(events>=0);
        for(int i=0;i<192;i++)check(start(i,MANY)>0);
        while(__atomic_load_n(&ready,__ATOMIC_ACQUIRE)!=192)check(!later());
        // Leave all 192 peers in interruptible waits at group exit.
        check(!later());
        die(47);
    }
    int status;
    check(waitfor(p,&status,0)==p && status==(47<<8));
    closefd(pipes[0]);
    closefd(pipes[1]);
    return contexts();
}
static int nproc(void){
    word values[2]={2,2};
    check(!call(164,6,values,0) && !call(146,1000,0,0));
    check(!call(59,pipes,0,0) && start(0,PIPE)>0);
    check(start(1,FINISH)==-11 && fork()==-11);
    check(call(64,pipes[1],"x",1)==1 && join(0));
    long p=fork();
    if(!p)die(fork()!=-11);
    check(reap(p) && start(1,FINISH)>0 && join(1));
    return 0;
}
// Two generations, each larger than the set of hardware ASIDs. Keep
// every child alive after writing the same dense and high sparse VAs.
static volatile word cookie;
static int spaces(int guest){
    enum { N=270 };
    long ids[N];
    char bytes[N];
    volatile word *sparse=(void *)six(222,1UL<<38,4096,3,0x100022,-1,0);
    check((word)sparse==(1UL<<38));
    cookie=9;
    *sparse=17;
    if(guest){
        long policy=call(56,-100,"/proc/sys/kernel/threads-max",2);
        check(policy>=0 && set_threads(policy,N+1));
        closefd(policy);
    }
    for(int wave=0;wave<2;wave++){
        int seen[2];
        check(!call(59,pipes,0,0) && !call(59,seen,0,0));
        for(int i=0;i<N;i++){
            long p=fork();
            check(p>=0);
            if(!p){
                // EOF releases all peers if the parent fails early.
                closefd(pipes[1]);
                closefd(seen[0]);
                word value=pid()+wave*65536;
                char token=1;
                if(cookie!=9 || *sparse!=17)die(198);
                cookie=value;
                *sparse=~value;
                struct duration timer[2]={{0,0},{60,0}};
                if(call(103,0,timer,0) || call(64,seen[1],&token,1)!=1 ||
                   call(57,seen[1],0,0) ||
                   call(63,pipes[0],&token,1)!=1 || call(102,0,timer,0) ||
                   !timer[1].sec || cookie!=value || *sparse!=~value)die(199);
                die(0);
            }
            ids[i]=p;
        }
        closefd(pipes[0]);
        closefd(seen[1]);
        for(long at=0;at<N;){
            long n=call(63,seen[0],bytes+at,N-at);
            check(n>0);
            at+=n;
        }
        closefd(seen[0]);
        if(guest)check(fork()==-11);
        check(cookie==9 && *sparse==17 && call(64,pipes[1],bytes,N)==N);
        closefd(pipes[1]);
        for(int i=N-1;i>=0;i--)check(reap(ids[i]));
    }
    return 0;
}
// Optional Guest-only physical exhaustion test. Avoid a PID array and
// wait for EOF after the parent's last writer closes. Each child drops
// its own writer before sleeping, even if the parent has already failed.
static int exhaust(char action){
    check(pid()==1);
    int previous=0;
    for(int wave=0;wave<2;wave++){
        int gate[2],count=0;
        check(!call(59,gate,0,0));
        for(;;){
            long p=fork();
            if(p<0){
                check(p==-12 && count>270);
                break;
            }
            if(!p){
                char c;
                closefd(gate[1]);
                die(call(63,gate[0],&c,1)!=0);
            }
            count++;
        }
        // PID 1 can close the session while every child still owns a CPU
        // image and a pipe wait. No parent copyout or reaping frees RAM first.
        if(action=='q')die(0);
        if(action=='w'){
            // Exercise stack COW and kernel copyout before freeing a child.
            volatile long info[14];
            info[5]=-1;
            check(!call(179,info,0,0));
            check(info[5]>=0 && info[5]<=info[4]);
            check((unsigned short)info[10]==(unsigned short)(count+1));
            int fd=-1,ptid=-1;
            word args[11]={0x101000,(word)&fd,0,(word)&ptid,17};
            for(int i=0;i<3;i++){
                long child=call(435,args,sizeof args,0);
                if(!child)die(1);
                check(child==-12 && fd==-1 && ptid==-1);
            }
        }
        closefd(gate[0]);
        closefd(gate[1]);
        for(int i=0;i<count;i++){
            int status=-1;
            check(waitfor(-1,&status,0)>0 && !status);
        }
        long exhausted=waitfor(-1,0,1);
        if(exhausted!=-10 || (wave && previous!=count)){
            // Keep the original strict check, including counts on error.
            long details[]={previous,count,exhausted};
            call(64,2,details,sizeof details);
            return 218;
        }
        previous=count;
        if(action=='w'){
            long info[14];
            check(!call(179,info,0,0) && (unsigned short)info[10]==1);
            int fd=-1,ptid=-1;
            word args[11]={0x101000,(word)&fd,0,(word)&ptid,17};
            long retry=call(435,args,sizeof args,0);
            if(!retry)die(0);
            check(reap(retry) && ptid==retry && fd==gate[0]);
            closefd(fd);
            return 0;
        }
    }
    return 0;
}
static int zombies(void){
    long ids[160];
    for(int i=0;i<160;i++){
        long p=fork();
        if(!p)die(0);
        check(p>0);
        ids[i]=p;
        // Observe the exit but keep its wait record and numeric identity.
        int info[32]={0};
        check(!six(95,1,p,info,4|0x1000000,0,0) && info[4]==p);
    }
    for(int i=159;i>=0;i--)check(reap(ids[i]));
    return 0;
}
int main(int argc,char **argv) {
    check(argc==2);
    parent=pid();
    switch(argv[1][0]) {
    case 'a':return spaces(argv[1][4]=='-');
    case 'x':return exhaust(argv[1][1]);
    case 'z':return zombies();
    case 'g':return terminate_many();
    case 'n':return nproc();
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
