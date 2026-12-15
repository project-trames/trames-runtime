// SPDX-License-Identifier: GPL-3.0-or-later
// Native Linux and Hosted use their own offsets. Never infer CQ layout from SQ size.
#include "arm_probe.h"
#include "arm_packet.h"
#include "arm_ring_map.h"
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
static int readiness(int fd, int expected){
    struct duration zero={0,0};
    struct pollfd f={fd,0x145,0};
    return call(73,&f,1,&zero)==!!expected && f.ready==expected;
}
static int exercise(unsigned flags,unsigned requested,unsigned n,unsigned cq){
    struct params p={.flags=flags,.cq=127,.cpu=7,.wq=9};
    long fd=call(425,requested,&p,0);
    check(fd>=0 && p.sq==n && p.cq==cq && p.cpu==7 && p.wq==9 && (p.features&1));
    int maps=ring_mappings(fd,p.s.tail);
    if(maps)return maps;
    unsigned array=p.s.array_or_flags, cqes=p.c.dropped_or_cqes;
    check((array==0)==!!(flags&NO_ARRAY));
    unsigned sqe=flags&SQE128?128:64, cqe=flags&CQE32?32:16;
    word len=cqes+cq*cqe;
    if(array && array+n*4>len)len=array+n*4;
    long ring=six(222,0,len,3,1,fd,0), sqes=six(222,0,n*sqe,3,1,fd,0x10000000);
    check(ring>0 && sqes>0);
    check(get(p.s.mask)==n-1 && get(p.c.mask)==cq-1);
    check(readiness(fd,0x104));
    for(unsigned i=0;i<n;i++){
        unsigned slot=array?n-1-i:i;
        if(array)ptr(array)[i]=slot;
        *(word *)(sqes+slot*sqe+32)=i+1;
        if(sqe==128)*(word *)(sqes+slot*sqe+64)=0x5a;
        if(cqe==32)*(word *)(ring+cqes+i*cqe+16)=0xcd;
    }
    set(p.s.tail,n);
    check(readiness(fd,0));
    check(six(426,fd,n,n,1,0,0)==n);
    check(readiness(fd,0x145));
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
struct bufreg { word addr; unsigned count; unsigned short group, flags; word reserved[3]; };
struct buf { word addr; unsigned len; unsigned short id,tail; };
static int pools(void){
    struct params p={.flags=NO_ARRAY};
    long fd=call(425,8,&p,0);
    check(fd>=0);
    long ring=six(222,0,4096,3,1,fd,0), sqes=six(222,0,4096,3,1,fd,0x10000000);
    check(ring>0 && sqes>0);
    static struct buf user[256] __attribute__((aligned(4096)));
    static char data[8];
    int pair[2];
    check(!call(59,pair,0,0));
    struct bufreg reg={.count=2,.group=33};
    check(four(427,fd,22,&reg,1)==-14);
    reg.addr=(word)user+16;
    check(four(427,fd,22,&reg,1)==-22);
    for(unsigned kind=0;kind<2;kind++){
        reg.flags=kind|2;
        reg.addr=kind?0:(word)user;
        check(!four(427,fd,22,&reg,1));
        check(four(427,fd,22,&reg,1)==-17);
        word off=0x80000000u|((unsigned)reg.group<<16);
        long mapped=six(222,0,4096,3,1,fd,off);
        check(kind?mapped>0:mapped==-12);
        if(kind){
            check(six(222,0,4096,3,1,fd,off+(1ul<<32))==-12);
            long alias=six(222,0,8192,3,2,fd,off);
            check(alias>0);
            *(volatile unsigned *)mapped=12;
            check(*(volatile unsigned *)alias==12);
            *(volatile unsigned *)alias=33;
            check(*(volatile unsigned *)mapped==12);
            check(!call(215,alias,8192,0));
        }
        struct buf *b=kind?(struct buf *)mapped:user;
        check(!b->tail);
        b->addr=(word)data; b->len=5; b->id=65535;
        __atomic_store_n(&b->tail,1,__ATOMIC_RELEASE);
        check(call(64,pair[1],"abcde",5)==5);
        for(unsigned j=0;j<2;j++){
            unsigned i=2*kind+j;
            unsigned *sq=(unsigned *)(sqes+64*i);
            sq[0]=22|(32<<8);sq[1]=pair[0];sq[6]=j?0:2;sq[10]=reg.group;
            set(p.s.tail,i+1);
            check(six(426,fd,1,1,1,0,0)==1 && get(p.c.tail)==i+1);
            unsigned *cq=ptr(p.c.dropped_or_cqes+16*i);
            check(cq[2]==(j?3:2));
            check(cq[3]==(0xffff0001u|(j?0:16)));
            check(b->len==(j?0:3) && b->addr==(word)(data+2) && b->tail==1 && b->id==65535);
            unsigned status[10]={reg.group};
            check(!four(427,fd,26,status,1) && status[1]==j);
            set(p.c.head,i+1);
        }
        check(data[0]=='a' && data[4]=='e');
        reg.flags=0;
        check(!four(427,fd,23,&reg,1));
        check(four(427,fd,23,&reg,1)==-2);
        if(kind){
            reg.flags=1;
            check(!four(427,fd,22,&reg,1));
            long replacement=six(222,0,4096,3,1,fd,off);
            check(replacement>0 && !((struct buf *)replacement)->tail && b->tail==1);
            check(!call(215,replacement,4096,0) && !call(215,mapped,4096,0));
        }
    }
    const int expected[]={0,-75,0,65535};
    for(unsigned j=0;j<4;j++){
        unsigned i=j+4,*sq=(unsigned *)(sqes+64*i);
        sq[0]=j==3?32:31;sq[1]=j==1?1:65536;sq[10]=j==2?65535:300;
        if(j!=3){ *(word *)(sq+4)=(word)data; sq[6]=1; }
        set(p.s.tail,i+1);
        check(six(426,fd,1,1,1,0,0)==1 && get(p.c.tail)==i+1);
        check((int)ptr(p.c.dropped_or_cqes+16*i)[2]==expected[j]);
        set(p.c.head,i+1);
    }
    check(!call(215,sqes,4096,0) && !call(215,ring,4096,0));
    closefd(pair[0]);closefd(pair[1]);closefd(fd);
    return 0;
}
struct ringfd { unsigned slot,res; word fd; };
struct clonebuf { unsigned fd,flags,from,to,count,pad[3]; };
static int clones(void){
    struct params p={.flags=NO_ARRAY}, q={.flags=NO_ARRAY};
    long a=call(425,8,&p,0), fd=call(425,8,&q,0);
    check(a>=0 && fd>=0 && (p.features&(1<<13)));
    long ring=six(222,0,4096,3,1,fd,0), sqes=six(222,0,4096,3,1,fd,0x10000000);
    check(ring>0 && sqes>0);
    struct ringfd f[16];
    for(unsigned i=0;i<16;i++) f[i]=(struct ringfd){~0u,0,i?fd:a};
    check(four(427,fd,20,f,17)==-22);
    check(four(427,fd,20,f,16)==16);
    for(unsigned i=0;i<16;i++) check(f[i].slot==i);
    check(four(427,fd,20,f,1)==-16);
    f[0].slot=~0u;
    check(four(427,fd,20,f,1)==-16);
    check(six(426,16,0,0,16,0,0)==-22);
    const unsigned use=1u<<31;
    struct clonebuf b={.fd=a};
    check(four(427,fd,30,&b,1)==-6);
    check(four(427,fd,30,0,1)==-22);
    static char buf[8] __attribute__((aligned(4096)));
    struct vector v[3]={{buf,4},{0,0},{buf+4,4}};
    check(!four(427,0,use, v,3));
    b.from=1;
    check(four(427,fd,30,&b,1)==-22);
    b.count=3;
    check(four(427,fd,30,&b,1)==-75);
    b.count=4;
    check(four(427,fd,30,&b,1)==-22);
    b=(struct clonebuf){.fd=a,.count=3,.to=16382};
    check(four(427,fd,30,&b,1)==-22);
    b.to=~0u;
    check(four(427,fd,30,&b,1)==-75);
    b.to=16381;
    check(!four(427,fd,30,&b,1));
    b.fd=~0u;
    check(four(427,fd,30,&b,1)==-16);
    b.flags=2;
    check(four(427,fd,30,&b,1)==-9);
    closefd(a);
    int pair[2];
    check(!call(59,pair,0,0));
    check(six(426,pair[0],0,0,0,0,0)==-95);
    check(four(427,pair[0],8,&b,1)==-95);
    check(four(427,fd,~0u,0,0)==-22);
    b.fd=pair[0];
    check(four(427,fd,30,&b,1)==-95);
    closefd(fd);
    b=(struct clonebuf){.flags=3,.to=3,.count=3};
    check(!four(427,1,use|30,&b,1));
    check(!four(427,0,use|1,0,0));
    b=(struct clonebuf){.fd=1,.flags=3,.from=3,.to=4,.count=3};
    check(!four(427,1,use|30,&b,1));
    check(call(64,pair[1],"abcdefgh",8)==8);
    for(unsigned i=0;i<2;i++){
        unsigned *sq=(unsigned *)(sqes+64*i);
        sq[0]=4; sq[1]=pair[0]; *(word *)(sq+4)=(word)(buf+i*4);
        sq[6]=4;sq[10]=4+2*i;
        set(q.s.tail,i+1);
        check(six(426,1,1,1,17,0,0)==1);
        check(get(q.c.tail)==i+1 && ptr(q.c.dropped_or_cqes+16*i)[2]==4);
        set(q.c.head,i+1);
    }
    check(buf[0]=='a' && buf[7]=='h');
    check(!four(427,15,use|1,0,0));
    for(unsigned i=0;i<16;i++) f[i]=(struct ringfd){i,0,0};
    f[1].res=1;
    check(four(427,15,use|21,f,16)==1);
    check(six(426,0,0,0,16,0,0)==-9);
    f[1].res=0;
    check(four(427,15,use|21,f,16)==16);
    check(four(427,15,use|21,f,1)==-9);
    check(!call(215,ring,4096,0) && !call(215,sqes,4096,0));
    closefd(pair[0]); closefd(pair[1]);
    return 0;
}
struct dsqe {
    unsigned op,fd; word off,addr; unsigned len,flags; word user;
    unsigned pad,index; word extra[2];
};
_Static_assert(sizeof(struct dsqe)==64,"direct sqe");
struct direct_ring { struct params p; long fd,r,s; };
static int issue(struct direct_ring *d,struct dsqe item){
    long ring=d->r;
    unsigned i=get(d->p.s.tail);
    ((struct dsqe*)d->s)[i&7]=item;
    set(d->p.s.tail,i+1);
    if(six(426,d->fd,1,1,1,0,0)!=1 || get(d->p.c.tail)!=i+1)return -999;
    int result=ptr(d->p.c.dropped_or_cqes+16*(i&15))[2];
    set(d->p.c.head,i+1);
    return result;
}
#define submit(...) issue(&d,(struct dsqe){__VA_ARGS__})
#define exportfd(n,flags_) submit(.op=54|256,.fd=n,.flags=flags_)
#define release(n) submit(.op=19,.index=(n)+1)
static int direct_files(void){
    struct direct_ring d={.p.flags=NO_ARRAY};
    long fd=call(425,8,&d.p,0);
    check(fd>=0);
    d.fd=fd;
    d.r=six(222,0,4096,3,1,fd,0); d.s=six(222,0,4096,3,1,fd,0x10000000);
    check(d.r>0 && d.s>0);
    unsigned range[4]={2,3,0,0};
    check(four(427,fd,25,range,0)==-22);
    check(release(0)==-6);
    check(submit(.op=45,.fd=1,.off=1,.index=~0u)==-23);
    check(submit(.op=20,.off=~0u,.len=1,.addr=1)==-6);
    struct registration reg={.n=8,.flags=1};
    check(!four(427,fd,13,&reg,32));
    check(four(427,fd,25,range,1)==-22);
    range[0]=~0u;
    check(four(427,fd,25,range,0)==-75);
    range[0]=2;
    check(!four(427,fd,25,range,0));
    check(release(0)==-9);
    check(release(8)==-22);
    check(submit(.op=19,.fd=1,.index=1)==-22);
    check(submit(.op=54,.fd=0)==-9);
    check(exportfd(1,0)==-9);
    check(submit(.op=18,.fd=-100,.addr=(word)"/",.flags=CE,.index=2)==-22);
    check(submit(.op=45,.fd=1,.off=1|CE,.index=1)==-22);
    int e=call(19,5,0,0);
    check(e>=0);
    int fds[4]={e,e,e,e};
    check(submit(.op=20,.off=~0u,.addr=(word)fds,.len=4)==3);
    check(fds[0]==2 && fds[1]==3 && fds[2]==4 && fds[3]==e);
    check(submit(.op=20,.off=~0u,.addr=(word)fds+12,.len=1)==-23);
    check(!release(3));
    fds[0]=e; fds[1]=-1;
    check(submit(.op=20,.off=~0u,.addr=(word)fds,.len=2)==1 && fds[0]==3);
    check(exportfd(2,2)==-22);
    int a=exportfd(2,0),b=exportfd(3,1);
    check(a>=0 && b>=0 && call(25,a,1,0)==1 && call(25,b,1,0)==0);
    closefd(e);
    int changes[3]={-2,-1,-17};
    check(submit(.op=20,.off=2,.len=3,.addr=(word)changes)==2);
    check(release(3)==-9 && release(4)==-9);
    check(!release(2));
    word data=0;
    check(call(63,a,&data,8)==8 && data==5);
    closefd(a); closefd(b);
    word old[2],limit[2];
    check(!four(261,0,7,0,old));
    limit[0]=0; limit[1]=old[1];
    check(!four(261,0,7,limit,0));
    check(submit(.op=18,.fd=-100,.addr=(word)"/",.index=~0u)==2);
    check(submit(.op=45,.fd=1,.off=1,.index=~0u)==3);
    check(exportfd(2,0)==-24);
    word how[3]={0};
    check(!submit(.op=28,.fd=-100,.addr=(word)"/",.off=(word)how,.len=24,.index=8));
    check(!four(261,0,7,old,0));
    check(!release(7));
    check(!release(2) && !release(3));
    int pair[2]={-1,-1};
    check(submit(.op=62,.addr=(word)pair,.index=8)==-22);
    check(release(7)==-9);
    check(submit(.op=62,.addr=1,.index=1)==-14);
    check(release(0)==-9 && release(1)==-9);
    check(!submit(.op=62,.addr=(word)pair,.index=~0u,.flags=NB|0x10000));
    check(pair[0]>=2 && pair[0]<=4 && pair[1]>=2 && pair[1]<=4 && pair[0]!=pair[1]);
    a=exportfd(pair[0],0); b=exportfd(pair[1],1);
    check(a>=0 && b>=0);
    check(!release(pair[0]) && !release(pair[1]));
    check(call(25,a,3,0)==NB && call(25,b,3,0)==(NB|0x10001));
    check(call(64,b,"drop",4)==4 && call(64,b,"s",1)==1);
    check(call(63,a,&data,1)==1 && (char)data=='d');
    check(call(63,a,&data,4)==1 && (char)data=='s');
    closefd(a);closefd(b);
    check(!submit(.op=62,.addr=(word)pair,.flags=CE|0x10000));
    check(call(25,pair[0],3,0)==0 && call(25,pair[1],3,0)==0x10001);
    check(call(25,pair[0],1,0)==1 && call(25,pair[1],1,0)==1);
    closefd(pair[0]);closefd(pair[1]);
    const char name[]="\1\0\0trames-direct-uring";
    int listener=call(198,1,1,0),client=call(198,1,1,0);
    check(listener>=0 && client>=0);
    check(!call(200,listener,name,sizeof(name)) && !call(201,listener,4,0));
    check(!call(203,client,name,sizeof(name)));
    check(submit(.op=13,.fd=listener,.index=8,.flags=CE)==-22);
    check(submit(.op=13|(1<<16),.fd=listener,.index=8)==-22);
    check(!submit(.op=13,.fd=listener,.index=8));
    check(call(64,client,"A",1)==1);
    check(submit(.op=27|256,.fd=7,.addr=(word)&data,.len=1)==1 && (char)data=='A');
    check(!release(7));
    closefd(listener);closefd(client);
    // An earlier SQE in this chain creates the OFD. A later one imports
    // it and close must not invalidate the installed ordinary descriptor.
    {
        long ring=d.r;
        unsigned i=get(d.p.s.tail);
        struct dsqe *sq=(struct dsqe*)d.s;
        sq[i&7]=(struct dsqe){.op=18|(4<<8),.fd=-100,.addr=(word)"/",.index=8,.user=100};
        sq[(i+1)&7]=(struct dsqe){.op=54|(5<<8),.fd=7,.user=101};
        sq[(i+2)&7]=(struct dsqe){.op=19,.index=8,.user=102};
        set(d.p.s.tail,i+3);
        check(six(426,fd,3,3,1,0,0)==3 && get(d.p.c.tail)==i+3);
        for(unsigned j=0;j<3;j++){
            unsigned *item=ptr(d.p.c.dropped_or_cqes+16*((i+j)&15));
            check(item[0]==100+j && (j==1?(int)item[2]>=0:item[2]==0));
            if(j==1)a=item[2];
        }
        set(d.p.c.head,i+3);
        check(call(25,a,1,0)==1 && release(7)==-9);
        closefd(a);
    }
    check(!four(427,fd,3,0,0));
    check(!call(215,d.r,4096,0) && !call(215,d.s,4096,0));
    closefd(fd);
    return 0;
}
// The page slot becomes available only after the last byte is removed.
static int packet_splice(void) {
    int p[2],q[2];
    static char buf[4096];
    check(!call(59,p,NB|0x10000,0) && !call(59,q,NB,0));
    check(call(25,q[1],1031,4096)==4096 && call(64,q[1],buf,4096)==4096);
    check(call(64,p[1],"abc",3)==3 && call(64,p[1],"def",3)==3);
    check(call(63,q[0],buf,3)==3);
    check(six(76,p[0],0,q[1],0,6,2)==-11);
    check(call(63,q[0],buf,4096)==4093);
    check(four(77,p[0],q[1],6,2)==3);
    check(call(63,q[0],buf,1)==1 && buf[0]=='a' && call(63,q[0],buf,3)==-11);
    check(call(25,q[1],1031,8192)==8192);
    check(six(76,p[0],0,q[1],0,4,2)==4);
    check(call(63,q[0],buf,6)==3 && buf[2]=='c');
    check(call(63,q[0],buf,6)==1 && buf[0]=='d');
    check(call(63,p[0],buf,6)==2 && buf[0]=='e' && buf[1]=='f');
    closefd(p[0]);closefd(p[1]);closefd(q[0]);closefd(q[1]);
    return 0;
}
#include "arm_ring_pressure.h"
#include "arm_ring_registration.h"
#include "arm_ring_context.h"
#include "arm_ring_execution.h"
int main(void){
    int run=execution();
    if(run)return run;
    int context=ring_context();
    if(context)return context;
    int registration=registrations();
    if(registration)return registration;
    for(unsigned flags=0;flags<=128;flags+=128){
        int result=pressure(flags);
        if(result)return result;
    }
    int prc=packets();
    if(prc)return prc;
    prc=packet_splice();
    if(prc)return prc;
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
    if(rc)return rc;
    rc=resources();
    if(rc)return rc;
    rc=pools();
    if(rc)return rc;
    rc=clones();
    return rc?rc:direct_files();
}
