// SPDX-License-Identifier: GPL-3.0-or-later
// Identical Linux and Guest PIE. The private boot profile starts with UID 0.
#include "arm_probe.h"
#define pr(option, arg) call(167, option, arg, 0)

static int query(void) {
    unsigned r,e,s;
    check(call(148,&r,&e,&s)==0 && r==call(174,0,0,0) && e==call(175,0,0,0));
    check(call(150,&r,&e,&s)==0 && r==call(176,0,0,0) && e==call(177,0,0,0));
    check(call(150,&r,-1,&s)==-14 && call(148,0,&r,&s)==-14);
    check(call(158,-1,0,0)==-22 && call(158,0,-1,0)>=0);
    check(call(143,-1,-1,0)==0 && call(145,-1,-1,0)==0);
    check(call(147,-1,-1,-1)==0 && call(149,-1,-1,-1)==0);
    check(call(151,-1,0,0)==call(175,0,0,0) && call(152,-1,0,0)==call(177,0,0,0));
    struct duration t;
    int clocks[]={0,1,7};
    for (int index=0;index<3;index++) {
        int i=clocks[index];
        check(call(114,i,0,0)==0 && call(114,i,&t,0)==0);
        check(t.sec==0 && t.sub>0 && t.sub<1000000000);
    }
    check(call(114,999,0,0)==-22 && call(114,1,-1,0)==-14);
    return 0;
}

static int capabilities(void) {
    unsigned header[2]={0,0}, data[6]={0};
    check(call(90,header,0,0)==0 && header[0]==0x20080522);
    check(call(90,header,data,0)==0 && call(91,header,data,0)==0);
    check(call(90,header,-1,0)==-14 && call(91,header,0,0)==-14);
    header[1]=-1u;
    check(call(90,header,data,0)==-22);
    header[1]=99999999;
    check(call(90,header,data,0)==-3 && call(91,header,data,0)==-1);
    header[1]=call(178,0,0,0);
    header[0]=0x19980330;
    data[3]=123;
    check(call(90,header,data,0)==0 && data[3]==123);
    header[0]=0x20071026;
    check(call(90,header,data,0)==0 && data[3]!=123);
    header[0]=1;
    check(call(91,header,data,0)==-22 && header[0]==0x20080522);
    check(pr(4,2)==-22 && pr(4,1)==0 && pr(3,0)==1);
    long pid=call(220,17,0,0);
    check(pid>=0);
    if (!pid) {
        header[1]=call(173,0,0,0);
        check(call(90,header,data,0)==0);
        check(pr(4,0)==0 && pr(3,0)==0);
        check(pr(38,0)==-22 && pr(38,1)==0 && pr(39,0)==1);
        return 0;
    }
    check(reap(pid) && pr(3,0)==1);
    return 0;
}

static int groups(void) {
    static unsigned bulk[4096];
    for (int i=0;i<4096;i++) bulk[i]=4096-i;
    check(call(159,4096,bulk,0)==0);
    check(call(159,4097,bulk,0)==-12);
    check(call(158,4096,bulk,0)==4096 && bulk[0]==1 && bulk[4095]==4096);
    unsigned ids[]={32,21,32}, out[4]={0};
    check(call(159,3,ids,0)==0 && call(158,0,0,0)==3);
    check(call(158,2,out,0)==-22 && call(158,4,out,0)==3);
    check(out[0]==21 && out[1]==32 && out[2]==32 && out[3]==0);
    ids[1]=-1;
    check(call(159,2,ids,0)==-22 && call(159,1,0,0)==-14);
    check(call(159,65537,0,0)==-22 && call(159,65536,0,0)==-12);
    check(call(158,3,out,0)==3 && out[0]==21);
    check(call(159,0,0,0)==0 && call(158,0,0,0)==0);
    check(call(152,42,0,0)==0 && call(152,0,0,0)==42);
    check(call(151,43,0,0)==0 && call(151,0,0,0)==43);
    check(call(149,1,2,3)==0 && call(150,out,out+1,out+2)==0);
    check(out[0]==1 && out[1]==2 && out[2]==3);
    check(call(143,0,0,0)==0 && call(144,44,0,0)==0);
    check(call(147,0,23,0)==0 && pr(3,0)==0);
    check(call(145,-1,0,0)==0 && call(146,45,0,0)==0);
    check(call(148,out,out+1,out+2)==0 && out[0]==45 && out[1]==45 && out[2]==45);
    check(call(147,0,0,0)==-1 && call(149,0,0,0)==-1 && call(159,0,0,0)==-1);
    check(call(151,0,0,0)==45 && call(151,-1,0,0)==45);
    return 0;
}

static int restrict_caps(void) {
    unsigned header[]={0x20080522,0}, data[6];
    check(pr(23,7)==1 && pr(24,7)==0 && pr(23,7)==0);
    check(pr(23,99)==-22 && pr(27,0)==0 && pr(28,0)==0);
    check(call(90,header,data,0)==0);
    data[1]&=~(1u<<7);
    check(call(91,header,data,0)==-1);
    data[0]&=~(1u<<7);
    check(call(91,header,data,0)==0 && call(146,53,0,0)==-1);
    data[1]|=1u<<7;
    check(call(91,header,data,0)==-1);
    check(call(90,header,data,0)==0 && !(data[1]&(1u<<7)));
    check(four(167,47,2,7,0)==-1 && four(167,47,1,7,0)==0);
    return 0;
}

static int replace(char **env) {
    char *cmd[]={"/bin/probe","verify",0};
    check(pr(8,1)==0 && pr(7,0)==1 && pr(4,0)==0);
    check(call(221,"/bin/missing",cmd,env)==-2 && pr(7,0)==1 && pr(3,0)==0);
    check(call(147,0,51,0)==0 && call(151,0,0,0)==51);
    call(221,cmd[0],cmd,env);
    return 211;
}

static int verify(char **env) {
    unsigned r,e,s;
    check(call(148,&r,&e,&s)==0 && r==0 && e==51 && s==51);
    check(call(151,-1,0,0)==51 && pr(7,0)==0 && pr(3,0)==0);
    while (*env) env++;
    word *aux=(word *)(env+1);
    int matches=0;
    for (;aux[0];aux+=2) {
        if(aux[0]==12 && aux[1]==51) matches++;
        if(aux[0]==23 && aux[1]==1) matches++;
    }
    check(matches==2);
    return 0;
}

static char stack[16384] __attribute__((aligned(16)));
static volatile int joined=1;
extern long thread(word flags, void *top);
asm(".global thread\nthread:\n mov x8,#220\n svc 0\n cbz x0,peer\n ret\n");
__attribute__((used,noreturn)) static void peer(void) {
    if (call(96,&joined,0,0)<0 || pr(4,0)!=0 || pr(38,1)!=0 || pr(39,0)!=1)
        call(94,212,0,0);
    call(93,0,0,0);
    __builtin_unreachable();
}

static int sharing(void) {
    long initial=pr(39,0);
    check(pr(4,1)==0 && thread(0x10f00,stack+sizeof stack)>0);
    for (int i=0;i<100 && joined;i++) check(!later());
    check(!joined && pr(3,0)==0 && pr(39,0)==initial);
    return 0;
}

static int inspection(void) {
    check(call(146,50,0,0)==0 && pr(4,1)==0);
    int p[2],q[2];
    check(call(59,p,0,0)==0 && call(59,q,0,0)==0);
    long child=call(220,17,0,0);
    check(child>=0);
    char flag=0;
    if (!child) {
        closefd(p[0]);
        closefd(q[1]);
        for (int state=1;state>=0;state--) {
            check(pr(4,state)==0 && call(64,p[1],&flag,1)==1);
            check(call(63,q[0],&flag,1)==1);
        }
        return 0;
    }
    closefd(p[1]);
    closefd(q[0]);
    word head,len;
    for (int state=1;state>=0;state--) {
        check(call(63,p[0],&flag,1)==1);
        check(call(100,child,&head,&len)==(state ? 0 : -1));
        check(call(64,q[1],&flag,1)==1);
    }
    check(reap(child));
    return 0;
}

int main(int argc,char **argv,char **env) {
    check(argc==2);
    switch(argv[1][0]) {
        case 's': return sharing();
        case 'i': return inspection();
        case 'q': return query();
        case 'c': return capabilities();
        case 'g': return groups();
        case 'r': return restrict_caps();
        case 'e': return replace(env);
        case 'v': return verify(env);
    }
    return 201;
}
