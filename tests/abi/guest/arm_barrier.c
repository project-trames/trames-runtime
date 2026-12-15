// SPDX-License-Identifier: GPL-3.0-or-later
// One binary for native ARM64 Linux and the single-CPU dynamic Guest.
#include "arm_probe.h"

enum { QUERY=0, GLOBAL=1, FAST=2, REG_GLOBAL=4, PRIVATE=8, REG_PRIVATE=16,
       SYNC=32, REG_SYNC=64, RSEQ=128, REG_RSEQ=256, GET=512, ALL=1023 };
#define mb(cmd) call(283,cmd,0,0)
#define targeted(cpu) call(283,RSEQ,1,cpu)

static int invalid(void){
    check(mb(QUERY)==ALL && !mb(GET));
    for(int cmd=0;cmd<=1024;cmd++){
        if(cmd && ((cmd&(cmd-1)) || cmd>GET))check(mb(cmd)==-22);
        check(call(283,cmd,2,0)==-22);
        if(cmd!=RSEQ)check(call(283,cmd,1,0)==-22);
    }
    check(mb(-1)==-22 && mb(PRIVATE)==-1 && mb(SYNC)==-1 && mb(RSEQ)==-1);
    check(targeted(0x7fffffff)==-1 && !mb(GLOBAL) && !mb(FAST));
    check(call(283,1UL<<32,1UL<<32,-1)==ALL && !mb(GET));
    return 0;
}
static int registrations(void){
    const int commands[]={REG_GLOBAL,REG_PRIVATE,REG_SYNC,REG_RSEQ};
    for(unsigned bits=0;bits<16;bits++){
        long p=call(220,17,0,0);
        check(p>=0);
        if(p){
            check(reap(p) && !mb(GET));
            continue;
        }
        int expected=0;
        for(int i=0;i<4;i++)if(bits&(1<<i)){
            int reg=commands[i];
            check(!mb(reg) && !mb(reg));
            expected|=reg;
        }
        if(bits&12) expected|=REG_PRIVATE;
        check(mb(GET)==expected && !mb(FAST) && mb(QUERY)==ALL);
        check(mb(PRIVATE)==((bits&2)?0:-1) && mb(SYNC)==((bits&4)?0:-1));
        long rc=(bits&8)?0:-1;
        check(mb(RSEQ)==rc && targeted(-2)==rc && targeted(0)==rc && targeted(0x7fffffff)==rc);
        check(mb(GET)==expected);
        return 0;
    }
    return 0;
}
static int inheritance(void){
    check(!mb(REG_SYNC) && !mb(REG_GLOBAL));
    long p=call(220,17,0,0);
    check(p>=0);
    if(!p){
        check(mb(GET)==84 && !mb(SYNC) && mb(PRIVATE)==-1 && mb(RSEQ)==-1);
        check(!mb(REG_PRIVATE) && !mb(REG_RSEQ) && !mb(PRIVATE) && mb(GET)==340);
        return 0;
    }
    check(reap(p) && mb(GET)==84 && mb(PRIVATE)==-1 && mb(RSEQ)==-1);
    return 0;
}
static int borrow(void){
    check(!mb(REG_PRIVATE));
    long p=call(220,0x4111,0,0);
    if(!p){
        long failed=mb(GET)!=REG_PRIVATE || mb(PRIVATE) || mb(REG_RSEQ);
        call(93,failed,0,0);
        __builtin_unreachable();
    }
    check(reap(p) && mb(GET)==272 && !mb(RSEQ));
    return 0;
}
static int replace(char *self){
    char *args[]={self,"zero",0};
    check(!mb(REG_GLOBAL) && !mb(REG_PRIVATE) && !mb(REG_SYNC) && !mb(REG_RSEQ));
    check(call(221,"/missing-barrier-program",args,0)==-2 && mb(GET)==340);
    call(221,self,args,0);
    return 202;
}

static char stack[32768] __attribute__((aligned(16)));
static word area[4] __attribute__((aligned(32))), desc[4] __attribute__((aligned(32)));
static int done, ready, stop, pipes[4], result;
extern long spawn(word,void *,word,word,int *,word);
extern int section(word *,word *,int *,int *);
extern char start_cs[],end_cs[],abort_cs[];
asm(".global spawn\nspawn:\n mov x8,#220\n svc 0\n cbnz x0,1f\n mov x0,x5\n b peer\n1: ret\n"
    ".global section\nsection:\n str x1,[x0,#8]\n"
    "start_cs:\n mov w4,#1\n stlr w4,[x2]\n2: ldar w4,[x3]\n cbz w4,2b\n"
    "end_cs:\n str xzr,[x0,#8]\n mov w0,#0\n ret\n"
    ".inst 0xd428bc00\nabort_cs:\n mov w0,#1\n ret\n");

static int critical(void){
    desc[1]=(word)start_cs;
    desc[2]=(word)end_cs-(word)start_cs;
    desc[3]=(word)abort_cs;
    check(!four(293,area,32,0,0xd428bc00));
    check(section(area,desc,&ready,&stop)==1 && !area[1]);
    check(!four(293,area,32,1,0xd428bc00));
    return 0;
}
static int shared(void){
    char c;
    check(mb(GET)==REG_GLOBAL && !mb(REG_SYNC) && !mb(REG_RSEQ));
    check(call(64,pipes[1],"a",1)==1);
    check(call(63,pipes[2],&c,1)==1 && mb(GET)==340);
    check(!mb(PRIVATE) && !mb(SYNC) && !targeted(0));
    return 0;
}
__attribute__((used,noreturn)) static void peer(int mode){
    result=mode?critical():shared();
    // Also notify if preempted before publishing ready inside the section.
    __atomic_store_n(&ready,1,__ATOMIC_RELEASE);
    call(93,0,0,0);
    __builtin_unreachable();
}
static int threads(int mode){
    done=1;
    if(mode)check(!mb(REG_RSEQ));
    else check(!call(59,pipes,0,0) && !call(59,pipes+2,0,0) && !mb(REG_GLOBAL));
    check(spawn(0x210f00,stack+sizeof stack,0,0,&done,mode)>0);
    if(mode){
        while(!__atomic_load_n(&ready,__ATOMIC_ACQUIRE))check(!later());
        check(!mb(RSEQ));
        __atomic_store_n(&stop,1,__ATOMIC_RELEASE);
    }else{
        char c;
        check(call(63,pipes[0],&c,1)==1 && mb(GET)==340 && mb(PRIVATE)==-1);
        check(!mb(REG_PRIVATE) && !mb(PRIVATE) && !mb(SYNC) && !mb(FAST));
        check(call(64,pipes[3],"a",1)==1);
    }
    while(__atomic_load_n(&done,__ATOMIC_ACQUIRE))check(!later());
    check(!result);
    return 0;
}
int main(int argc,char **argv){
    check(argc==2 && !mb(GET));
    switch(argv[1][0]){
        case 'i':return invalid();
        case 'm':return registrations();
        case 'f':return inheritance();
        case 'v':return borrow();
        case 'e':return replace(argv[0]);
        case 'z':return mb(PRIVATE)!=-1 || mb(RSEQ)!=-1 || mb(SYNC)!=-1;
        case 't':return threads(0);
        case 'r':return threads(1);
    }
    return 1;
}
