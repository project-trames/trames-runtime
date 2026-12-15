// SPDX-License-Identifier: GPL-3.0-or-later
// Native Linux and Hosted use their own offsets. Never infer CQ layout from SQ size.
#include "arm_probe.h"
enum { CQSIZE=8, CLAMP=16, SQE128=1024, CQE32=2048, NO_ARRAY=65536 };
struct offsets { unsigned head,tail,mask,count,flags_or_overflow,dropped_or_cqes,array_or_flags,pad; word addr; };
struct params {
    unsigned sq,cq,flags,cpu,idle,features,wq,reserved[3];
    struct offsets s,c;
};
_Static_assert(sizeof(struct params)==120,"io_uring_params");
#define ptr(at) ((unsigned *)(ring+(at)))
#define get(at) __atomic_load_n(ptr(at),__ATOMIC_ACQUIRE)
#define set(at,v) __atomic_store_n(ptr(at),v,__ATOMIC_RELEASE)
static int exercise(unsigned flags,unsigned requested,unsigned n,unsigned cq){
    struct params p={.flags=flags,.cq=127,.cpu=7,.wq=9};
    long fd=call(425,requested,&p,0);
    check(fd>=0 && p.sq==n && p.cq==cq && p.cpu==7 && p.wq==9 && (p.features&1));
    unsigned array=p.s.array_or_flags, cqes=p.c.dropped_or_cqes;
    check((array==0)==!!(flags&NO_ARRAY));
    unsigned sqe=flags&SQE128?128:64, cqe=flags&CQE32?32:16;
    word len=cqes+cq*cqe;
    if(array && array+n*4>len)len=array+n*4;
    long ring=six(222,0,len,3,1,fd,0), sqes=six(222,0,n*sqe,3,1,fd,0x10000000);
    check(ring>0 && sqes>0);
    check(get(p.s.mask)==n-1 && get(p.c.mask)==cq-1);
    for(unsigned i=0;i<n;i++){
        unsigned slot=array?n-1-i:i;
        if(array)ptr(array)[i]=slot;
        *(word *)(sqes+slot*sqe+32)=i+1;
        if(sqe==128)*(word *)(sqes+slot*sqe+64)=0x5a;
        if(cqe==32)*(word *)(ring+cqes+i*cqe+16)=0xcd;
    }
    set(p.s.tail,n);
    check(six(426,fd,n,n,1,0,0)==n);
    check(get(p.s.head)==n && get(p.c.tail)==n);
    for(unsigned i=0;i<n;i++){
        word *item=(word *)(ring+cqes+i*cqe);
        check(item[0]==i+1 && !item[1]);
        if(cqe==32)check(!item[2] && !item[3]);
    }
    if(n==cq){
        set(p.s.tail,n+1);
        check(six(426,fd,1,0,0,0,0)==1);
        check(get(p.s.flags_or_overflow)&2);
        set(p.c.head,n);
        check(!six(426,fd,0,1,1,0,0));
        check(get(p.c.tail)==n+1 && *(word *)(ring+cqes)==1);
    }
    check(!call(215,sqes,n*sqe,0) && !call(215,ring,len,0));
    closefd(fd);
    return 0;
}
static int files(void){
    struct params p={0};
    long fd=call(425,1,&p,0);
    check(fd>=0);
    static int slots[4097];
    for(unsigned i=0;i<4097;i++)slots[i]=-1;
    word old[2],limit[2];
    check(!four(261,0,7,0,old) && old[1]>=4097);
    limit[0]=4097;
    limit[1]=old[1];
    check(!four(261,0,7,limit,0));
    check(four(427,fd,2,1,4098)==-24);
    check(!four(427,fd,2,slots,4097));
    limit[0]=8;
    check(!four(261,0,7,limit,0));
    // Lowering NOFILE must not shrink an existing table. Exercise its
    // last slot, including skip, replacement, numeric close and removal.
    int event=call(19,0,0,0);
    check(event>=0);
    int values[2]={-2,event};
    struct { unsigned offset,pad; int *fds; } update={4095,0,values};
    check(four(427,fd,6,&update,2)==2);
    closefd(event);
    values[1]=-1;
    check(four(427,fd,6,&update,2)==2);
    update.offset++;
    check(four(427,fd,6,&update,2)==-22);
    check(!four(427,fd,3,0,0));
    check(!four(261,0,7,old,0));
    closefd(fd);
    return 0;
}
struct registration {unsigned n,flags;word reserved,data,tags;};
struct update {unsigned offset,pad;word data,tags;unsigned n,reserved;};
_Static_assert(sizeof(struct update)==32 && sizeof(struct registration)==32,"resource ABI");
static int resources(void){
    struct params p={0};
    long fd=call(425,8,&p,0);
    check(fd>=0 && (p.features&(1<<10)));
    long ring=six(222,0,4096,3,1,fd,0);
    check(ring>0);
    unsigned cqes=p.c.dropped_or_cqes;
    int event=call(19,0,0,0);
    check(event>=0);
    int files[3]={event,event,-1};
    word tags[3]={200,201,202};
    struct registration rr={3,0,0,(word)files,(word)tags};
    check(four(427,fd,13,&rr,31)==-22);
    check(four(427,fd,13,&rr,32)==-22);
    check(!get(p.c.tail));
    rr.flags=1;
    check(four(427,fd,13,&rr,32)==-22);
    rr.tags=rr.data=0;
    check(!four(427,fd,13,&rr,32));
    check(four(427,fd,13,&rr,32)==-16);
    struct update up={~0u,0,(word)files,(word)tags,2,0};
    check(four(427,fd,14,&up,32)==-75);
    up.offset=1;
    check(four(427,fd,14,&up,32)==2);
    files[0]=-2;
    files[1]=0x7fffffff;
    check(four(427,fd,14,&up,32)==-22);
    up.tags=0;
    check(four(427,fd,14,&up,32)==1);
    check(!six(426,fd,0,0,1,0,0));
    check(get(p.c.tail)==1 && *(word *)(ring+cqes)==201);
    files[0]=fd;
    check(four(427,fd,14,&up,32)==-9);
    check(!four(427,fd,3,0,0));
    check(!six(426,fd,0,0,1,0,0));
    check(get(p.c.tail)==2 && *(word *)(ring+cqes+16)==200);
    check(four(427,fd,14,&up,32)==-6);
    closefd(event);
    rr.n=16385;
    check(four(427,fd,15,&rr,32)==-22);
    rr.n=16384;
    check(!four(427,fd,15,&rr,32));
    struct vector vec[2]={{&p,sizeof(p)},{0,0}};
    up=(struct update){16382,0,(word)vec,(word)tags,2,0};
    check(four(427,fd,16,&up,32)==1);
    up.n=1;
    vec[0].len=0;
    check(four(427,fd,16,&up,32)==-14);
    vec[0].at=0;
    check(four(427,fd,16,&up,32)==-22);
    up.tags=0;
    check(four(427,fd,16,&up,32)==1);
    check(!four(427,fd,1,0,0));
    check(!six(426,fd,0,0,1,0,0));
    check(get(p.c.tail)==3 && *(word *)(ring+cqes+32)==200);
    check(!four(427,fd,0,vec,2));
    check(!four(427,fd,1,0,0));
    check(!call(215,ring,4096,0));
    closefd(fd);
    return 0;
}
int main(void){
    struct params p={0};
    check(call(425,32769,&p,0)==-22);
    p.reserved[0]=1;
    check(call(425,1,&p,0)==-22);
    for(unsigned i=0;i<8;i++){
        unsigned flags=CQSIZE|((i&3)<<10)|(i&4?NO_ARRAY:0);
        int rc=exercise(flags,128,128,128);
        if(rc)return rc;
    }
    int rc=exercise(0,32768,32768,65536);
    if(rc)return rc;
    rc=exercise(CLAMP|NO_ARRAY,32769,32768,65536);
    if(rc)return rc;
    rc=files();
    return rc?rc:resources();
}
