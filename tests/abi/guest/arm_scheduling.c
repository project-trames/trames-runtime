// SPDX-License-Identifier: GPL-3.0-or-later
#include "arm_probe.h"
#define get(t,n,p) call(123,t,n,p)
#define set(t,n,p) call(122,t,n,p)
#define sched(t) call(120,t,0,0)
#define param(t,p) call(121,t,p,0)
#define attr(t,p,n) four(275,t,p,n,0)
#define install(t,p) call(274,t,p,0)
#define fork() six(220,17,0,0,0,0,0)
struct attr {
    unsigned size,policy;
    word flags;
    int nice;
    unsigned priority;
    word runtime,deadline,period;
};

static int affinity(void){
    word masks[16]={0};
    long tid=call(178,0,0,0);
    long n=get(0,sizeof masks,masks);
    check(n>=8 && n<=(long)sizeof masks && masks[0]);
    check(get(tid,sizeof masks,masks)==n);
    check(get(0,7,masks)==-22 && get(0,9,masks)==-22);
    check(get(0,sizeof masks,1)==-14 && get(0x7fffffff,sizeof masks,1)==-3);
    check(set(0,8,1)==-14 && set(0,0,masks)==-22);
    check(set(0,8,&(word){0})==-22);
    check(set(0x7fffffff,8,masks)==-3);
    word one=masks[0]&-masks[0];
    check(!set(tid,8,&one));
    unsigned cpu=~0u,node=~0u;
    check(!call(168,&cpu,&node,0) && cpu<64 && (1UL<<cpu)==one && node!=~0u);
    check(!call(168,0,0,0) && call(168,1,0,0)==-14 && call(168,0,1,0)==-14);
    check(!set(0,n,masks));
    return 0;
}

static int parameters(void){
    int p=99;
    check(sched(0)==0 && !param(0,&p) && !p);
    check(param(0,1)==-14 && param(0,0)==-22);
    check(call(118,0,&p,0)==0);
    check(call(119,0,3,&p)==0 && sched(0)==3);
    check(!call(119,0,7,&p) && sched(0)==7);
    check(!call(119,0,0,&p) && sched(0)==0);
    p=1;
    check(call(118,0,&p,0)==-22 && call(119,0,0,&p)==-22);
    check(call(119,0,7,&p)==-22 && call(118,0,1,0)==-14);
    for(int policy=0;policy<9;policy++){
        long expected=policy==4||policy==8?-22:0;
        int rt=policy==1||policy==2;
        check(call(125,policy,0,0)==(rt?99:expected));
        check(call(126,policy,0,0)==(rt?1:expected));
    }
    struct duration interval={-1,-1};
    check(!call(127,0,&interval,0) && interval.sec>=0 && interval.sub>=0);
    check(call(127,0,1,0)==-14 && sched(0x7fffffff)==-3);
    return 0;
}

static int attribute(void){
    struct attr a={.size=sizeof a,.policy=3,.nice=6};
    check(!install(0,&a) && sched(0)==3);
    struct attr out={0};
    check(!attr(0,&out,sizeof out) && out.size==sizeof out && out.policy==3 && out.nice==6);
    check(attr(0,&out,47)==-22 && four(275,0,&out,48,1)==-22);
    a.size=47;
    check(install(0,&a)==-7 && a.size>=48);
    a.size=sizeof a;
    a.flags=1UL<<63;
    check(install(0,&a)==-22 && sched(0)==3);
    return 0;
}

static int priorities(void){
    check(!call(140,0,0,10) && call(141,0,0,0)==10);
    check(call(141,3,0,0)==-22 && call(140,0,0x7fffffff,0)==-3);
    long io=(2<<13)|5;
    check(!call(30,1,0,io) && call(31,1,0,0)==io);
    check(call(31,0,0,0)==-22 && call(31,1,0x7fffffff,0)==-3);
    long id=fork();
    check(id>=0);
    if(!id){
        check(call(141,0,0,0)==10 && call(31,1,0,0)==io);
        check(!call(140,0,0,13) && call(141,0,0,0)==7);
        return 0;
    }
    check(reap(id) && call(141,0,0,0)==10);
    return 0;
}

static int group(void){
    int p=0;
    word mask[2]={0,77};
    check(get(0,sizeof mask,mask)==8 && mask[0] && mask[1]==77);
    word one=mask[0]&-mask[0];
    check(set(0,8,&one)==0);
    if(one<256)check(set(0,1,&one)==0);
    if(~mask[0])check(set(0,8,&(word){~mask[0]})==-22);
    check(!set(0,8,mask));
    check(call(119,0,1,&(int){10})==-95);
    struct duration before,boost,idle;
    check(!call(127,0,&before,0) && before.sub>0);
    // Linux may report the same fair scheduling interval for all three
    // policies. Check the policy and a valid interval independently.
    check(!call(119,0,5,&p) && sched(0)==5 && !call(127,0,&idle,0));
    check(!idle.sec && idle.sub>0 && idle.sub<1000000000);
    check(!call(119,0,0x40000003,&p));
    check(!call(140,1,0,-4) && call(141,2,0,0)==24);
    check(!call(127,0,&boost,0) && !boost.sec && boost.sub>0 && boost.sub<1000000000);
    long id=fork();
    check(id>=0);
    if(!id){
        check(sched(0)==3 && call(141,0,0,0)==20 && call(141,1,0,0)==24);
        check(!call(30,2,0,0x4003) && call(31,3,0,0)==0x4003);
        return 0;
    }
    check(!later() && reap(id) && sched(0)==0x40000003 && call(31,1,0,0)==0x4003);
    return 0;
}

int main(int argc,char **argv){
    check(argc==2);
    switch(argv[1][0]){
        case 'a':return affinity();
        case 'p':return parameters();
        case 's':return attribute();
        case 'n':return priorities();
        case 'g':return group();
    }
    return 1;
}
