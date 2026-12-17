// SPDX-License-Identifier: GPL-3.0-or-later
// Exercise public Linux syscalls. The parent passes real rings to a child.
#include "arm_ring_check.h"
#include "arm_ring_map.h"
#include "arm_ring_abi.h"
#include "arm_ring_enter.h"
#include "arm_ring_transfer.h"
#include "arm_ring_file.h"
#include "arm_ring_direct.h"
#include "arm_ring_socket.h"
#define map(at,len,flags,fd,off) six(222,at,len,3,flags,fd,off)
#define unmap(at,len) call(215,at,len,0)
#define read32(at) __atomic_load_n((unsigned *)(at),__ATOMIC_ACQUIRE)
#define write32(at,v) __atomic_store_n((unsigned *)(at),v,__ATOMIC_RELEASE)
#define page(n) (((n)+4095UL)&~4095UL)
static int ready(int fd,int mask){
    struct duration zero={0};
    struct pollfd f={fd,0x145,0};
    return call(73,&f,1,&zero)==!!mask && f.ready==mask;
}
static int inspect(int fd){
    static char buf[16384];
    static const char name[]="anon_inode:[io_uring]";
    word stat[32];
#ifdef __x86_64__
    const int mode=3;
#else
    const int mode=2;
#endif
    check(!call(80,fd,stat,0) && (unsigned)stat[mode]==0600);
    check(!call(44,fd,stat,0) && stat[0]==0x09041934);
    check(call(62,fd,0,0)==-29 && call(63,fd,stat,4)==-22 && call(64,fd,stat,4)==-22);
    check(four(78,-100,"/proc/self/fd/3",buf,128)==sizeof(name)-1);
    for(unsigned j=0;j<sizeof(name)-1;j++)check(buf[j]==name[j]);
    int maps=call(56,-100,"/proc/self/maps",0);
    check(maps>=0);
    long n=call(63,maps,buf,sizeof buf);
    check(n>0);
    closefd(maps);
    int hits=0;
    for(long off=0;off+(long)sizeof(name)-1<=n;off++){
        unsigned j=0;
        while(j<sizeof(name)-1 && buf[off+j]==name[j])j++;
        if(j==sizeof(name)-1)hits++;
    }
    check(hits==6); // four queue views plus two descriptor aliases
    return 0;
}
static struct params layouts[9];
static int exercise(unsigned i) {
    int fd=3+i;
    unsigned n=i==8?32768:256, flags=i==8?3:i, cq=2*n;
    word sqe=flags&1?128:64, cqe=flags&2?32:16;
    struct params *layout=&layouts[i];
    check(layout->sq==n && layout->cq==cq);
    word first=layout->c.dropped_or_cqes;
    word last=first+cqe*cq, array=layout->s.array_or_flags;
    if(array && array+n*4>last)last=array+n*4;
    word len=page(last), data=n*sqe;
    check(call(25,fd,1,0)==1 && call(25,fd,3,0)==2);
    int maps=ring_mappings(fd,layout->s.tail);
    if(maps)return maps;
    // Long reservations exercise sparse placement. Only the inserted
    // prefix is accessible and the excess must never alias the next region.
    const word large=32UL<<20;
    long a=map(0,len+4096,1,fd,0);
    long b=map(0,large,1,fd,0x8000000);
    long x=map(0,data+4096,1,fd,0x10000000);
    long y=map(0,large,1,fd,0x10000000);
    check(a>0 && x>0 && b>0 && y>0 && a!=b && x!=y);
    if(i==0){
        int rc=inspect(fd);
        if(rc)return rc;
    }
    check(call(226,a,4096,5)==-13 && call(226,b,4096,5)==-13);
    long priv=map(0,large,2,fd,0);
    check(priv>0);
    write32(priv+layout->s.tail,101);
    check(read32(a+layout->s.tail)==0 && read32(priv+layout->s.tail)==101);
    check(!unmap(priv,large));
    int p[2];
    check(!call(59,p,0,0));
    check(call(64,p[1],a+len,4)==-14 && call(64,p[1],b+len,4)==-14);
    check(call(64,p[1],x+data,4)==-14 && call(64,p[1],y+data,4)==-14);
    // Fill and wrap the real CQ. The final write consumes a real pipe
    // description. A failed read wraps to slot zero with EBADF.
    if(array)for(unsigned j=0;j<n;j++)write32(a+array+4*j,j);
    write32(a+layout->s.tail,n);
    check(six(426,fd,n,n,1,0,0)==n && read32(b+layout->c.tail)==n);
    write32(a+layout->c.head,n);
    char bytes[42]={0};
    struct ring_op *op=(void*)(x+data-sqe);
    *op=(struct ring_op){.op=23,.fd=p[1],.addr=(word)bytes,.len=42,.data=0xace0+i};
    write32(a+layout->s.tail,cq);
    check(six(426,fd,n,n,1,0,0)==n && read32(a+layout->c.tail)==cq);
    check(call(63,p[0],bytes,42)==42);
    closefd(p[0]);closefd(p[1]);
    *(struct ring_op*)x=(struct ring_op){.op=22,.fd=-1,.len=1,.addr=(word)bytes,.data=7};
    write32(b+layout->s.tail,cq+1);
    check(six(426,fd,1,n+1,1,0,0)==1);
    check(read32(a+layout->s.count)==n && read32(b+layout->c.mask)==cq-1 && read32(a+layout->c.tail)==cq+1);
    word *end=(word *)(b+first+(cq-1)*cqe);
    check(end[0]==0xace0+i && end[1]==42);
    check(read32(a+first)==7 && (int)read32(a+first+8)==-9);
    if(cqe==32)check(!end[2] && !end[3]);
    check(read32(y+data-sqe+32)==0xace0+i);
    check(ready(fd,0x145));
    write32(b+layout->c.head,cq+1);
    check(read32(a+layout->c.head)==cq+1 && ready(fd,0x104));
    write32(a+layout->s.tail,cq+1+n);
    check(ready(fd,0));
    int ep=call(20,0,0,0);
    struct event e={.mask=5,.data=123};
    check(ep>=0 && !ctl(ep,1,fd,&e) && !wait(ep,&e,1,0));
    // A userspace tail store alone does not notify epoll. Drain the SQ
    // through the syscall so the kernel can publish the transition.
    *op=(struct ring_op){0};
    *(struct ring_op*)x=(struct ring_op){0};
    check(six(426,fd,n,n,1,0,0)==n);
    check(wait(ep,&e,1,1000)==1 && e.mask==5 && e.data==123);
    write32(b+layout->c.head,cq+1+n);
    closefd(ep);
    long duplicate=call(23,fd,0,0);
    check(duplicate>=0);
    closefd(fd);
    check(ready(duplicate,0x104));
    closefd(duplicate);
    // Fork with two views of every page. Both missing and resident
    // translations must still refer to the inherited physical pages.
    long pid=call(220,17,0,0);
    if(!pid){
        write32(y+8192,0x9876);
        write32(x+data-4,0x1234);
        write32(a+4096,0x5678);
        check(!unmap(y,data) && !unmap(a,len));
        return -1;
    }
    check(reap(pid));
    check(read32(x+8192)==0x9876 && read32(y+data-4)==0x1234 && read32(b+4096)==0x5678);
    check(!call(233,b+4096,4096,4) && !call(233,x,4096,4));
    check(read32(x+8192)==0x9876 && read32(a+4096)==0x5678);
    check(!call(59,p,0,0));
    check(call(64,p[1],b+4096,4)==-14 && call(64,p[1],x,4)==-14);
    closefd(p[0]);closefd(p[1]);
    if(i==8){
        pid=call(220,17,0,0);
        if(!pid)return read32(b+4096)?3:4;
        int status=0;
        check(pid>0 && call(260,pid,&status,0)==pid && (status&127)==7);
    }
    check(!call(226,b,4096,0) && !call(226,b,4096,3) && read32(b+layout->s.count)==n);
    check(!unmap(y+4096,4096));
    check(map(x+4096,4096,0x32,-1,0)==x+4096);
    write32(x+4096,1);
    check(read32(y+8192)==0x9876 && read32(x+8192)==0x9876);
    check(!unmap(a,len+4096) && !unmap(b,large) && !unmap(x,data+4096) && !unmap(y,large));
    return 0;
}
// A full backlog parks connect on the listener, not on the client.
// Subsequent WAITALL receives span two sends on different scheduler turns.
static int socket_wait(void){
    const char name[]="\1\0\0ring-backlog";
    int listener=call(198,1,1,0),first=call(198,1,1,0),second=call(198,1,1,0);
    check(listener>=0 && first>=0 && second>=0);
    check(!call(200,listener,name,sizeof name) && !call(201,listener,0,0));
    check(!call(203,first,name,sizeof name));
    long pid=call(220,17,0,0);
    if(!pid){
        closefd(second);
        check(!later());
        int a=call(202,listener,0,0);
        check(a>=0);
        closefd(a);
        int b=call(202,listener,0,0);
        check(b>=0 && call(64,b,"ab",2)==2);
        check(!later() && call(64,b,"cd",2)==2);
        closefd(b);
        int third=call(198,1,1,0);
        check(third>=0 && !later() && !call(203,third,name,sizeof name));
        check(call(64,third,"ok",2)==2);
        return -1;
    }
    check(pid>0);
    struct direct_ring d={.p.flags=NO_ARRAY};
    d.fd=call(425,8,&d.p,0);
    d.r=map(0,4096,1,d.fd,0);
    d.s=map(0,4096,1,d.fd,0x10000000);
    check(d.fd>=0 && d.r>0 && d.s>0);
    check(!issue(&d,(struct dsqe){.op=16,.fd=second,.addr=(word)name,.off=sizeof name}));
    word out=0;
    check(issue(&d,(struct dsqe){.op=27,.fd=second,.len=4,.addr=(word)&out,.flags=256})==4);
    check(out==0x64636261);
    int third=issue(&d,(struct dsqe){.op=13,.fd=listener});
    check(third>=0 && call(63,third,&out,2)==2 && (out&65535)==0x6b6f && reap(pid));
    closefd(first);closefd(second);closefd(third);closefd(listener);
    check(!unmap(d.r,4096) && !unmap(d.s,4096));
    closefd(d.fd);
    return 0;
}
// One task parks in GETEVENTS. A different address space wakes it through
// the pipe, without any second enter by the producer or an actor thread.
static int pipe_wait(void){
    int pair[2];
    check(!call(59,pair,0,0));
    long pid=call(220,17,0,0);
    if(!pid){
        word value=0x12345678;
        check(!later() && call(64,pair[1],&value,8)==8);
        return -1;
    }
    closefd(pair[1]);
    struct params p={.flags=NO_ARRAY};
    int fd=call(425,4,&p,0);
    long ring=map(0,4096,1,fd,0);
    struct ring_op *sq=(void *)map(0,4096,1,fd,0x10000000);
    struct ring_result *cq=(void *)(ring+p.c.dropped_or_cqes);
    check(pid>0 && fd>=0 && ring>0 && (long)sq>0);
    word out=0;
    sq[0]=(struct ring_op){.op=22,.fd=pair[0],.addr=(word)&out,.len=8,.data=51};
    set(p.s.tail,1);
    check(six(426,fd,1,1,1,0,0)==1 && get(p.s.head)==1 && get(p.c.tail)==1);
    check(cq[0].data==51 && cq[0].res==8 && out==0x12345678 && reap(pid));
    closefd(pair[0]);closefd(fd);
    check(!unmap(ring,4096) && !unmap(sq,4096));
    return 0;
}
// Two independent boots share a store. The second has no cached data.
static int storage(int writing) {
    static unsigned char data[12345];
    struct params p={.flags=NO_ARRAY};
    int fd=call(425,8,&p,0);
    int file=four(56,-100,"/tmp/ring",writing?0x1042:0,0600);
    long ring=map(0,4096,1,fd,0);
    struct ring_op *sq=(void *)map(0,4096,1,fd,0x10000000);
    struct ring_result *cq=(void *)(ring+p.c.dropped_or_cqes);
    check(file>=0 && fd>=0 && ring>0 && (long)sq>0);
    if(writing)for(unsigned i=0;i<sizeof(data);i++)data[i]=(unsigned char)(i*17+5);
    struct vector parts[]={{data,4093},{data+4093,sizeof(data)-4093}};
    sq[0]=(struct ring_op){.op=(writing?2:1)|(4<<8),.fd=file,.off=-1,.addr=(word)parts,.len=2,.data=1};
    // Check every linked completion and the final shared offset.
    unsigned count=1;
    if(writing){
        check(!four(427,fd,2,&file,1));
        sq[count++]=(struct ring_op){.op=17|(5<<8),.off=16384,.addr=4096,.len=1,.data=2};
        sq[count++]=(struct ring_op){.op=17|(5<<8),.off=16384,.addr=4096,.data=3};
        sq[count++]=(struct ring_op){.op=55|(5<<8),.off=sizeof(data),.data=4};
        sq[count++]=(struct ring_op){.op=8|(5<<8),.flags=7,.len=sizeof(data),.data=5};
        sq[count++]=(struct ring_op){.op=3|(5<<8),.flags=1,.data=6};
    }
    sq[count]=(struct ring_op){.data=count+1};
    ++count;
    set(p.s.tail,count);
    check(six(426,fd,count,count,1,0,0)==count && get(p.c.tail)==count);
    check(cq[0].data==1 && cq[0].res==sizeof(data));
    unsigned first=1;
    int unsupported=0;
    if(writing && cq[1].res==-95){
        // A filesystem may reject KEEP_SIZE. Require the ordinary syscall
        // to agree, verify linked cancellation and retry only the cancelled
        // tail. Report the missing capability even if all later I/O works.
        check(cq[1].data==2 && four(47,file,1,16384,4096)==-95);
        check(call(62,file,0,2)==sizeof(data));
        for(unsigned i=2;i<count;i++)check(cq[i].data==i+1 && cq[i].res==-125);
        set(p.c.head,count);
        for(unsigned i=2;i<count;i++)sq[(count+i-2)&7]=sq[i];
        set(p.s.tail,count+5);
        check(six(426,fd,5,5,1,0,0)==5 && get(p.c.tail)==count+5);
        first=count;
        count+=5;
        unsupported=95;
    }
    for(unsigned i=first;i<count;i++){
        unsigned tag=unsupported?i-first+3:i+1;
        check(cq[i].data==tag && !cq[i].res);
    }
    check(call(62,file,0,1)==sizeof(data) && call(62,file,0,2)==sizeof(data));
    if(writing){
        // An overflowing allocation
        // must not let its linked truncate discard the previous payload.
        set(p.c.head,count);
        sq[count&7]=(struct ring_op){.op=17|(5<<8),.off=0x7fffffffffffffffUL,.addr=1,.data=8};
        sq[(count+1)&7]=(struct ring_op){.op=55|(1<<8),.off=0,.data=9};
        set(p.s.tail,count+2);
        check(six(426,fd,2,2,1,0,0)==2 && get(p.c.tail)==count+2);
        check(cq[count].data==8 && cq[count].res==-27);
        check(cq[count+1].data==9 && cq[count+1].res==-125);
        check(call(62,file,0,2)==sizeof(data));
        check(!four(427,fd,3,0,0));
    }
    for(unsigned i=0;i<sizeof(data);i++)check(data[i]==(unsigned char)(i*17+5));
    closefd(file);closefd(fd);
    return unsupported;
}
// A fresh boot faults both halves of each pipe output into a private
// file mapping. Neither pair may be created twice across storage waits.
static int cold_pairs(void){
    int file=call(56,-100,"/tmp/ring",0);
    struct direct_ring d={.p.flags=NO_ARRAY};
    d.fd=call(425,8,&d.p,0);
    check(file>=0 && d.fd>=0);
    d.r=map(0,4096,1,d.fd,0);
    d.s=map(0,4096,1,d.fd,0x10000000);
    long base=map(0,16384,2,file,0);
    check(d.r>0 && d.s>0 && base>0);
    struct registration reg={.n=2,.flags=1};
    check(!four(427,d.fd,13,&reg,32));
    for(unsigned i=0;i<2;i++){
        int *out=(int*)(base+4092+i*8192);
        check(!issue(&d,(struct dsqe){.op=62,.addr=(word)out,.index=i?~0u:0}));
        int a=out[0],b=out[1];
        if(i){
            check(a==0 && b==1);
            a=issue(&d,(struct dsqe){.op=54|256,.fd=0});
            b=issue(&d,(struct dsqe){.op=54|256,.fd=1});
        }
        check(a>=0 && b==a+1);
        word x=42,y=0;
        check(call(64,b,&x,8)==8 && call(63,a,&y,8)==8 && y==x);
        closefd(a);closefd(b);
    }
    check(!four(427,d.fd,3,0,0));
    check(!unmap(d.r,4096) && !unmap(d.s,4096) && !unmap(base,16384));
    closefd(d.fd);closefd(file);
    return 0;
}
// Cold path operands and statx output span distinct backing blocks.
// A duplicate creation returns EEXIST. Check contents before and after truncate.
static int paths(int writing){
    struct direct_ring d={.p.flags=NO_ARRAY};
    d.fd=call(425,8,&d.p,0);
    check(d.fd>=0);
    d.r=map(0,4096,1,d.fd,0);
    d.s=map(0,4096,1,d.fd,0x10000000);
    check(d.r>0 && d.s>0);
    int dir=call(56,-100,"/tmp",0x200000|PROBE_DIRECTORY);
    check(dir>=0);
    struct registration reg={.n=4,.flags=1};
    check(!four(427,d.fd,13,&reg,32));
    word h[3]={0xc2,0600,8};
    if(writing){
        int f=issue(&d,(struct dsqe){.op=28,.fd=dir,.addr=(word)"args",.off=(word)h,.len=24});
        check(f>=0);
        static unsigned char spec[16384];
        h[0]=0;h[1]=0;
        for(unsigned i=0;i<24;i++)spec[4090+i]=((unsigned char*)h)[i];
        for(unsigned i=0;i<6;i++)spec[8190+i]="entry"[i];
        check(call(64,f,spec,sizeof spec)==sizeof spec);
        closefd(f);
        check(!issue(&d,(struct dsqe){.op=18,.fd=dir,.addr=(word)"entry",.flags=0xc2,.len=0600,.index=1}));
        check(issue(&d,(struct dsqe){.op=23|256,.fd=0,.addr=(word)"data",.len=4})==4);
        check(!four(33,dir,"fifo",0010666,0));
        // A blocking reader must leave room for the next independent SQE.
        long ring=d.r;
        unsigned i=get(d.p.s.tail);
        struct dsqe *sq=(struct dsqe*)d.s;
        sq[i&7]=(struct dsqe){.op=18,.fd=dir,.addr=(word)"fifo",.index=2,.user=11};
        sq[(i+1)&7]=(struct dsqe){.op=18,.fd=dir,.addr=(word)"fifo",.flags=NB|1,.user=12};
        set(d.p.s.tail,i+2);
        check(six(426,d.fd,2,2,1,0,0)==2 && get(d.p.c.tail)==i+2);
        unsigned *w=ptr(d.p.c.dropped_or_cqes+16*(i&15));
        unsigned *r=ptr(d.p.c.dropped_or_cqes+16*((i+1)&15));
        check(w[0]==12 && (int)w[2]>=0 && r[0]==11 && !r[2]);
        int writer=w[2];
        set(d.p.c.head,i+2);
        check(call(64,writer,"z",1)==1);
        char out;
        check(issue(&d,(struct dsqe){.op=22|256,.fd=1,.addr=(word)&out,.len=1})==1 && out=='z');
        closefd(writer);
    }else{
        h[0]=h[1]=0;h[2]=32;
        check(four(437,dir,"entry",h,24)==-11);
        int f=call(56,dir,"args",0);
        check(f>=0);
        long area=map(0,16384,2,f,0);
        check(area>0);
        check(!issue(&d,(struct dsqe){.op=28,.fd=dir,.addr=area+8190,.off=area+4090,.len=24,.index=1}));
        word *sx=(word*)(area+12288-128);
        check(!issue(&d,(struct dsqe){.op=21,.fd=dir,.addr=(word)"entry",.off=(word)sx,.len=0x7ff}));
        check(sx[5]==4);
        check(!issue(&d,(struct dsqe){.op=18,.fd=dir,.addr=(word)"entry",.flags=0x202,.index=1}));
        check(!issue(&d,(struct dsqe){.op=21,.fd=dir,.addr=(word)"entry",.off=(word)sx,.len=0x7ff}));
        check(!sx[5]);
        check(!unmap(area,16384));
        closefd(f);
    }
    check(!four(427,d.fd,3,0,0));
    check(!unmap(d.r,4096) && !unmap(d.s,4096));
    closefd(dir);closefd(d.fd);
    return 0;
}
// Cold sockaddr input, socklen_t and output occupy independent page pairs.
// Only one peer is queued, so replaying dequeue cannot satisfy this accept.
static int cold_socket(char phase){
    const char path[]="\1\0/tmp/ring-socket";
    const char peer[]="\1\0\0ring-client";
    static unsigned char bytes[24576];
    if(phase=='n'){
        int file=four(56,-100,"/tmp/ring-address",0xc2,0600);
        check(file>=0);
        for(unsigned i=0;i<sizeof(path);i++)bytes[4094+i]=path[i];
        bytes[12286]=64;
        check(call(64,file,bytes,sizeof bytes)==sizeof bytes);
        closefd(file);
        return 0;
    }
    struct direct_ring d={.p.flags=NO_ARRAY};
    d.fd=call(425,8,&d.p,0);
    check(d.fd>=0);
    d.r=map(0,4096,1,d.fd,0);
    d.s=map(0,4096,1,d.fd,0x10000000);
    int file=call(56,-100,"/tmp/ring-address",0);
    check(file>=0);
    long area=map(0,sizeof bytes,2,file,0);
    check(d.r>0 && d.s>0 && area>0);
    int listener=call(198,1,1,0),client=call(198,1,1,0);
    check(listener>=0 && client>=0);
    struct dsqe bind={.op=56,.fd=listener,.addr=area+4094,.off=sizeof path};
    struct dsqe connect={.op=16,.fd=client,.addr=(word)path,.off=sizeof path};
    unsigned char *size=(void*)(area+12286),*out=(void*)(area+20478);
    if(phase=='s'){
        check(!issue(&d,bind));
        check(!issue(&d,(struct dsqe){.op=57,.fd=listener,.len=1}));
        check(!issue(&d,(struct dsqe){.op=56,.fd=client,.addr=(word)peer,.off=sizeof peer}));
        check(!issue(&d,connect));
        int child=issue(&d,(struct dsqe){.op=13,.fd=listener,.addr=(word)out,.off=(word)size});
        check(child>=0 && size[0]==sizeof peer && !size[1] && !size[2] && !size[3]);
        for(unsigned i=0;i<sizeof(peer);i++)check(out[i]==(unsigned char)peer[i]);
        check(issue(&d,(struct dsqe){.op=26,.fd=child,.addr=(word)"sent",.len=4})==4);
        check(issue(&d,(struct dsqe){.op=27,.fd=client,.addr=(word)out,.len=4})==4);
        check(out[0]=='s' && out[3]=='t');
        closefd(child);
    }else{
        check(issue(&d,connect)==-111);
        check(issue(&d,bind)==-98);
        check(size[0]==64 && !out[0] && !out[3]);
    }
    closefd(listener);closefd(client);
    check(!unmap(area,sizeof bytes) && !unmap(d.r,4096) && !unmap(d.s,4096));
    closefd(file);closefd(d.fd);
    return 0;
}
// Straddle four separate 8 KiB boundaries in a cold file mapping.
// Keep their virtual addresses stable across the two boots.
static int cold_enter(int writing){
    enum {block=8192,length=8*block,params_at=block-56,arg_at=3*block-8,
          timer_at=5*block-8,mask_at=7*block-4};
    const word base=1UL<<38;
    static unsigned char bytes[length] __attribute__((aligned(8)));
    int file=four(56,-100,"/tmp/ring-enter",writing?0xc2:0,0600);
    check(file>=0);
    if(writing){
        struct params p={.flags=NO_ARRAY};
        struct enter_arg a={.mask=base+mask_at,.size=8,.timeout=base+timer_at};
        struct duration ts={0,1000000};
        for(unsigned i=0;i<8;i++)bytes[i*block+512]=i+1;
        for(unsigned i=0;i<sizeof p;i++)bytes[params_at+i]=((unsigned char*)&p)[i];
        for(unsigned i=0;i<sizeof a;i++)bytes[arg_at+i]=((unsigned char*)&a)[i];
        for(unsigned i=0;i<sizeof ts;i++)bytes[timer_at+i]=((unsigned char*)&ts)[i];
        bytes[mask_at+1]=2;
        check(call(64,file,bytes,length)==length);
        closefd(file);
        return 0;
    }
    check(map(base,length,0x100002,file,0)==(long)base);
    closefd(file);
    struct params *p=(void*)(base+params_at);
    int fd=call(425,4,p,0);
    check(fd>=0 && p->sq==4 && p->cq==8);
    long ring=map(0,4096,1,fd,0);
    struct ring_op *sq=(void*)map(0,4096,1,fd,0x10000000);
    check(ring>0 && (long)sq>0);
    sq[0]=(struct ring_op){.data=0x290};
    set(p->s.tail,1);
    word before=0,after=0;
    check(!four(135,0,0,&before,8));
    check(six(426,fd,1,2,9,base+arg_at,24)==1);
    check(get(p->s.head)==1 && get(p->c.tail)==1);
    struct ring_result *cq=(void*)(ring+p->c.dropped_or_cqes);
    check(cq->data==0x290 && !cq->res);
    set(p->c.head,1);
    check(six(426,fd,0,1,9,base+arg_at,24)==-62);
    check(!four(135,0,0,&after,8) && after==before);
    check(!unmap(base,length) && !unmap(ring,4096) && !unmap(sq,4096));
    closefd(fd);
    return 0;
}
// A classic pool stores user addresses. Its ring can be shared across
// fork, while the payload must be copied in the submitting address space.
static int inherited_pool(void){
    struct direct_ring d={.p.flags=NO_ARRAY};
    d.fd=call(425,8,&d.p,0);
    d.r=map(0,4096,1,d.fd,0);
    d.s=map(0,4096,1,d.fd,0x10000000);
    int pair[2];
    check(d.fd>=0 && d.r>0 && d.s>0 && !call(59,pair,0,0));
    volatile char a='a',b='b';
    check(!issue(&d,(struct dsqe){.op=31,.fd=1,.addr=(word)&a,.len=1,.off=4,.pad=5}));
    check(call(64,pair[1],"xy",2)==2);
    long pid=call(220,17,0,0);
    if(!pid){
        check(!issue(&d,(struct dsqe){.op=31,.fd=1,.addr=(word)&b,.len=1,.off=5,.pad=5}));
        check(issue(&d,(struct dsqe){.op=22|(32<<8),.fd=pair[0],.len=1,.pad=5})==1);
        check(a=='x' && b=='b');
        call(93,0,0,0);
    }
    check(reap(pid) && a=='a' && b=='b');
    check(issue(&d,(struct dsqe){.op=22|(32<<8),.fd=pair[0],.len=1,.pad=5})==1);
    check(a=='a' && b=='y');
    closefd(pair[0]);closefd(pair[1]);closefd(d.fd);
    check(!unmap(d.r,4096) && !unmap(d.s,4096));
    return 0;
}

// Separate boots with the same private disk. A successful KEEP_SIZE must
// outlive the final open description. Neither the gap nor its reserved tail
// may become readable before the corresponding EOF is published.
static int reservation(char phase){
    const word base=2UL<<20, amount=1UL<<20;
    int fd=four(56,-100,"/tmp/extents",phase=='h'?0xc2:2,0600);
    word stat[32];
    char data[12]={0};
    check(fd>=0);
    if(phase=='h'){
        check(call(64,fd,"prefix",6)==6);
        check(!four(47,fd,1,base,amount));
        check(call(62,fd,0,1)==6 && call(62,fd,0,2)==6);
        check(!four(67,fd,data,1,base));
    }else if(phase=='g'){
        check(call(62,fd,0,2)==6);
        check(four(67,fd,data,sizeof data,0)==6 && data[0]=='p' && data[5]=='x');
        check(!call(80,fd,stat,0) && stat[8]*512>=amount);
        check(call(64,fd,"!",1)==1);
        check(!call(46,fd,base+123,0));
        check(four(67,fd,data,12,base+121)==2 && !data[0] && !data[1]);
    }else if(phase=='t'){
        check(call(62,fd,0,2)==base+123);
        check(four(67,fd,data,12,0)==12 && data[6]=='!' && !data[7]);
        check(!call(80,fd,stat,0) && stat[8]*512>=amount);
        check(!call(46,fd,3,0));
    }else{
        check(call(62,fd,0,2)==3);
        check(!call(80,fd,stat,0) && stat[8]*512<amount);
        check(!four(47,fd,0,base,amount));
        check(call(62,fd,0,1)==3 && call(62,fd,0,2)==base+amount);
        check(four(67,fd,data,12,0)==12 && data[2]=='e' && !data[3] && !data[6]);
        check(!call(80,fd,stat,0) && stat[8]*512>=amount);
    }
    closefd(fd);
    return 0;
}

int main(int argc,char **argv){
    if(argc>1){
        switch(argv[1][0]){
            case 'h': case 'g': case 't': case 'f': return reservation(argv[1][0]);
            case 'a': return cold_enter(1);
            case 'e': return cold_enter(0);
            case 'n': case 's': case 'v': return cold_socket(argv[1][0]);
            case 'w': return storage(1);
            case 'r': return storage(0);
            case 'p': return cold_pairs();
            case 'c': return paths(1);
            case 'o': return paths(0);
            default: return 253;
        }
    }
    int rc=inherited_pool();
    if(rc)return rc;
    rc=enter_tests();
    if(rc)return rc;
    rc=pipe_wait();
    if(rc)return rc<0?0:rc;
    rc=socket_wait();
    if(rc)return rc<0?0:rc;
    rc=direct_files();
    if(rc)return rc;
    rc=socket_shots();
    if(rc)return rc;
    rc=ring_file();
    if(rc)return rc;
    rc=ring_transfer();
    if(rc)return rc;
    // The internal queue is not a regular file write.
    word saved[2];
    check(!four(261,0,1,0,saved));
    word reduced[2]={1,saved[1]};
    check(!four(261,0,1,reduced,0));
    // Do not fabricate CQ state, descriptors or mappings in the kernel.
    // Verify failed publication refunds the number before each setup.
    for(unsigned i=0;i<9;i++){
        unsigned flags=i==8?3:i;
        layouts[i].flags=((flags&3)<<10)|(flags&4?NO_ARRAY:0);
        check(call(425,1,1,0)==-14);
        check(call(425,i==8?32768:256,&layouts[i],0)==3+i);
    }
    check(!four(261,0,1,saved,0));
    struct {word addr; unsigned count; unsigned short group,flags; word reserved[3];}
        reg={.count=32768,.group=11,.flags=3};
    check(!four(427,11,22,&reg,1));
    int ev=call(19,0,NB,0);
    check(ev==12 && !four(427,11,4,&ev,1));
    long child=call(220,17,0,0);
    if(child){
        check(child>0);
        for(int fd=3;fd<=12;fd++)closefd(fd);
        check(reap(child));
        return 0;
    }
    // The registered mmap group has 32768 entries. Its two aliases and
    // the descriptor contents remain live after closing the original fd.
    long group=map(0,524288,1,11,0x800b0000);
    long alias=map(0,524288,1,11,0x800b0000);
    check(group>0 && alias>0 && map(0,4096,1,11,0x800b0000)==-14);
    // Consume eight bytes of a 64-byte incremental provided buffer.
    char bytes[64]={0};
    *(word*)group=(word)bytes;
    write32(group+8,64);
    write32(group+12,0x10007);
    struct params *l=&layouts[8];
    word len=page(l->c.dropped_or_cqes+l->cq*32), data=l->sq*128;
    long ring=map(0,len,1,11,0), sq=map(0,data,1,11,0x10000000);
    int ends[2];
    check(ring>0 && sq>0 && !call(59,ends,0,0));
    check(call(64,ends[1],"provided",8)==8);
    *(struct dsqe*)sq=(struct dsqe){.op=22|(32<<8),.fd=ends[0],.len=8,.pad=11};
    set(l->s.tail,1);
    check(six(426,11,1,1,1,0,0)==1);
    unsigned *cq=ptr(l->c.dropped_or_cqes);
    check(cq[2]==8 && cq[3]==0x70011 && bytes[0]=='p' && bytes[7]=='d');
    check(*(word*)group==(word)(bytes+8) && read32(group+8)==56);
    word signals=0;
    check(call(63,ev,&signals,8)==8 && signals==1);
    check(!four(427,11,5,0,0));
    closefd(ev);closefd(ends[0]);closefd(ends[1]);
    check(!unmap(ring,len) && !unmap(sq,data));
    check(read32(alias+12)==0x10007);
    closefd(11);
    layouts[8]=(struct params){.flags=SQE128|CQE32};
    check(call(425,32768,&layouts[8],0)==11);
    write32(group+524288-8,0x67);
    check(read32(alias+524288-8)==0x67);
    for(unsigned i=0;i<9;i++){
        int rc=exercise(i);
        if(rc)return rc<0?0:rc;
    }
    check(read32(alias+524288-8)==0x67);
    check(!unmap(group,524288) && !unmap(alias,524288));
    return 0;
}
