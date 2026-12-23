// SPDX-License-Identifier: GPL-3.0-or-later
#include "arm_probe.h"
#include "session_spawn.h"
struct region { int ready, joined; word edits; char stack[16384-16]; };
static struct region r[2] __attribute__((aligned(16)));
static int stop;
static void fail(void) {call(94,202,0,0);__builtin_unreachable();}
__attribute__((used,noreturn))
void peer(word address) {
    struct region *u=(void*)address;
    long slot=six(222,0,4096,3,0x22,-1,0);
    if(slot<=0)fail();
    __atomic_store_n(&u->ready,1,__ATOMIC_RELEASE);
    call(98,&u->ready,129,1);
    word n=0;
    do {
        if(call(226,slot,4096,(n&1)?1:3))fail();
        ++n;
    } while(!__atomic_load_n(&stop,__ATOMIC_ACQUIRE));
    if(call(215,slot,4096,0))fail();
    __atomic_store_n(&u->edits,n,__ATOMIC_RELEASE);
    call(93,0,0,0);
    __builtin_unreachable();
}
struct slot{word bad,other;long example;};
static struct report {word n,edits;struct slot s[32];} seen;
static void observe(int i,long status){
    if(status==-14)seen.s[i].bad++;
    else if(status<0){seen.s[i].other++;seen.s[i].example=status;}
}
static int until(int *at,int value,int op) {
    while (__atomic_load_n(at,__ATOMIC_ACQUIRE)==value) {
        long rc=six(98,at,op,value,0,0,0);
        if (rc && rc!=-11 && rc!=-4)return 0;
    }
    return 1;
}
int main(int argc,char **argv){
    check(argc==2);
    long fd=four(56,-100,"control",2,0);
    check(fd>=0);
    unsigned n=argv[1][0]-'0';
    check(n<=2);
    int p[2];check(call(59,p,0x800,0)==0);
    check(call(64,p[1],"x",1)==1);
    long ep=call(20,0,0,0);
    struct event event={1,2};
    check(ep>=0&&four(21,ep,1,p[0],&event)==0);
    long aux=call(279,"transfer",0,0);check(aux>=0);
    long src=call(279,"readfrom",0,0);check(src>=0&&call(64,src,"x",1)==1);
    long sock=call(198,1,1,0);check(sock>=0);
    static unsigned char out[4096] __attribute__((aligned(4096)));
    static struct {short kind,whence;int pad;long start,length;int pid,pad2;}fl;
    static long z[2];
    int x=0;
    int *key=&x;
    for(unsigned j=0;j<n;++j){
       r[j].joined=1;
       check(spawn(0x210f00,&r[j]+1,0,0,&r[j].joined,(word)&r[j])>0);
       check(until(&r[j].ready,0,128));
    }
    for(unsigned i=0;i<2048;++i){
       observe(0,call(80,fd,out,0));
       observe(1,four(79,-100,"control",out,0));
       observe(2,four(78,-100,"/proc/self/exe",out,sizeof out));
       observe(3,call(17,out,sizeof out,0));
       observe(4,call(29,p[0],0x541b,out));
       fl.kind=1;
       observe(5,call(25,fd,5,&fl));
       observe(6,call(44,fd,out,0));
       observe(7,call(160,out,0,0));
       observe(8,call(113,1,out,0));
       observe(9,four(261,0,7,0,out));
       observe(10,call(168,out,out+8,0));
       observe(11,six(73,0,0,z,0,8,0));
       observe(12,four(21,ep,3,p[0],&event));
       observe(13,six(22,ep,out,1,0,0,8));
       long rc=six(98,key,128,1,0,0,0);
       observe(14,rc==-11?0:rc);
       observe(15,call(278,out,8,0));
       observe(16,four(67,fd,out,16,0));
       observe(17,six(291,fd,"",4096,0x7ff,out,0));
       long from=0,to=0;
       observe(18,six(285,src,&from,aux,&to,1,0));
       from=0;
       observe(19,four(71,aux,fd,&from,1));
       int nbytes=64;
       observe(20,call(204,sock,out,&nbytes));
       nbytes=4;
       observe(21,six(209,sock,1,3,out,&nbytes,0));
       observe(22,call(169,out,0,0));
       observe(23,call(100,0,out,out+32));
       observe(24,call(179,out,0,0));
       observe(25,six(134,10,0,out,8,0,0));
       observe(26,six(135,0,0,out,8,0,0));
       observe(27,call(132,0,out,0));
       observe(28,call(123,0,128,out));
       observe(29,call(165,0,out,0));
       observe(30,call(43,"control",out,0));
       observe(31,call(124,0,0,0));
       ++seen.n;
    }
    __atomic_store_n(&stop,1,__ATOMIC_RELEASE);
    for(unsigned j=0;j<n;++j) {
       check(until(&r[j].joined,1,0));
       seen.edits+=__atomic_load_n(&r[j].edits,__ATOMIC_ACQUIRE);
    }
    check(call(64,1,&seen,sizeof seen)==sizeof seen);
    closefd(fd);
    return 0;
}
