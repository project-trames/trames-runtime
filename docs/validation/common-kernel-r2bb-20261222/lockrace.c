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
struct flock {short kind,whence; int pad; long start,len; int pid,pad2;};
static struct report {word n,edits,err[10],other[10];} seen;
static void tally(int pos,long ret,long expected){
   if (ret==-14)++seen.err[pos];
   else if(ret!=expected)seen.other[pos]=(word)(ret?ret:1);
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
    struct flock fl={.kind=1,.start=120,.len=1};
    unsigned char st[256]={0};
    char x='0';
    for(unsigned j=0;j<n;++j){
       r[j].joined=1;
       check(spawn(0x210f00,&r[j]+1,0,0,&r[j].joined,(word)&r[j])>0);
       check(until(&r[j].ready,0,128));
    }
    for(unsigned i=0;i<4096;++i) {
       fl.kind=1;
       long res=call(25,fd,5,&fl);
       tally(0,res,0); if(!res && fl.kind!=2)seen.other[0]=2;
       fl.kind=1;
       tally(1,call(25,fd,6,&fl),0);
       fl.kind=2;
       tally(2,call(25,fd,6,&fl),0);
       fl.kind=0;
       tally(3,call(25,fd,7,&fl),0);
       fl.kind=2;
       tally(4,call(25,fd,7,&fl),0);
       tally(5,call(80,fd,st,0),0);
       tally(6,four(67,fd,&x,1,0),1);
       tally(7,four(68,fd,&x,1,0),1);
       if (call(25,fd,3,0)<0)seen.other[8]=2;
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
