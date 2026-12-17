// SPDX-License-Identifier: GPL-3.0-or-later
#include "probe_open_flags.h"
struct registration {unsigned n,flags;word reserved,data,tags;};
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
    check(submit(.op=19,.fd=fd)==-9);
    a=submit(.op=45,.fd=1,.off=1|NB|CE);
    check(a>=0 && call(25,a,1,0)==1 && (call(25,a,3,0)&NB));
    check(!submit(.op=19,.fd=a) && submit(.op=19,.fd=a)==-9);
    e=call(19,9,0,0);
    check(e>=0);
    // Copying a new slot into a read-only page must undo just that slot.
    long page=six(222,0,8192,3,0x22,-1,0);
    check(page>0);
    int *edge=(int*)(page+4092);
    edge[0]=edge[1]=e;
    check(!call(226,page+4096,4096,1));
    check(submit(.op=20,.off=~0u,.len=2,.addr=(word)edge)==1);
    check(edge[0]>=2 && edge[0]<=4 && edge[1]==e);
    for(int j=2;j<=4;j++)check(release(j)==(j==edge[0]?0:-9));
    check(submit(.op=62,.index=1,.addr=(word)edge)==-14);
    check(release(0)==-9 && release(1)==-9);
    check(!call(215,page,8192,0));
    // A fixed source produced by an earlier SQE must resolve at issue.
    {
        long ring=d.r;
        unsigned i=get(d.p.s.tail);
        struct dsqe *sq=(struct dsqe*)d.s;
        sq[i&7]=(struct dsqe){.op=20|(4<<8),.off=7,.addr=(word)&e,.len=1,.user=51};
        sq[(i+1)&7]=(struct dsqe){.op=54|(5<<8),.fd=7,.user=52};
        sq[(i+2)&7]=(struct dsqe){.op=19,.index=8,.user=53};
        set(d.p.s.tail,i+3);
        check(six(426,fd,3,3,1,0,0)==3 && get(d.p.c.tail)==i+3);
        for(unsigned j=0;j<3;j++){
            unsigned *item=ptr(d.p.c.dropped_or_cqes+16*((i+j)&15));
            check(item[0]==51+j && (j==1?(int)item[2]>=0:item[2]==(j==0)));
            if(j==1)a=item[2];
        }
        set(d.p.c.head,i+3);
        check(release(7)==-9 && call(63,a,&data,8)==8 && data==9);
        closefd(a);
    }
    closefd(e);
    int pair[2]={-1,-1};
    word old[2],limit[2];
    check(!four(261,0,7,0,old));
    limit[0]=0; limit[1]=old[1];
    check(!four(261,0,7,limit,0));
    check(submit(.op=62,.addr=(word)pair)==-24);
    check(submit(.op=62,.addr=1)==-24);
    check(submit(.op=62,.addr=1,.flags=1)==-22);
    check(!submit(.op=62,.addr=(word)pair,.index=1));
    check(!release(0) && !release(1));
    check(!four(427,fd,25,range,0));
    check(submit(.op=18,.fd=-100,.addr=(word)"/",.index=~0u)==2);
    check(submit(.op=45,.fd=1,.off=1,.index=~0u)==3);
    check(exportfd(2,0)==-24);
    word how[3]={0};
    check(!submit(.op=28,.fd=-100,.addr=(word)"/",.off=(word)how,.len=24,.index=8));
    check(!four(261,0,7,old,0));
    check(!release(7));
    check(!release(2) && !release(3));
    check(submit(.op=62,.addr=(word)pair,.index=8)==-22);
    check(release(7)==-9);
    check(submit(.op=62,.addr=1,.index=1)==-14);
    check(release(0)==-9 && release(1)==-9);
    check(!submit(.op=62,.addr=(word)pair,.index=~0u,.flags=NB|PROBE_DIRECT));
    check(pair[0]>=2 && pair[0]<=4 && pair[1]>=2 && pair[1]<=4 && pair[0]!=pair[1]);
    a=exportfd(pair[0],0); b=exportfd(pair[1],1);
    check(a>=0 && b>=0);
    check(!release(pair[0]) && !release(pair[1]));
    check(call(25,a,3,0)==NB && call(25,b,3,0)==(NB|PROBE_DIRECT|1));
    check(call(64,b,"drop",4)==4 && call(64,b,"s",1)==1);
    check(call(63,a,&data,1)==1 && (char)data=='d');
    check(call(63,a,&data,4)==1 && (char)data=='s');
    closefd(a);closefd(b);
    a=call(19,0,0,0);
    check(a>=0);
    closefd(a);
    check(submit(.op=62,.addr=1)==-14);
    check(!submit(.op=62,.addr=(word)pair,.flags=CE|PROBE_DIRECT));
    check(pair[0]==a);
    check(call(25,pair[0],3,0)==0 && call(25,pair[1],3,0)==(PROBE_DIRECT|1));
    check(call(25,pair[0],1,0)==1 && call(25,pair[1],1,0)==1);
    closefd(pair[0]);closefd(pair[1]);
    word sx[32]={0},ext[4]={0};
    a=submit(.op=18,.fd=-1,.addr=(word)"/",.flags=CE|PROBE_DIRECTORY);
    check(a>=0 && call(25,a,1,0)==1);
    check(!submit(.op=21,.fd=a,.addr=(word)".",.off=(word)sx,.len=0x7ff));
    check((sx[3]>>32&0xf000)==0x4000 && sx[4]);
    word ino=sx[4];
    sx[4]=0;
    check(!submit(.op=21,.fd=a,.addr=(word)"",.off=(word)sx,.flags=0x1000,.len=0x7ff));
    check(sx[4]==ino);
    check(submit(.op=21,.fd=a,.addr=(word)".",.off=1,.len=0x7ff)==-14);
    check(submit(.op=21,.fd=a,.addr=(word)".",.off=(word)sx,.len=0x80000000)==-22);
    check(submit(.op=28,.fd=a,.addr=(word)".",.off=(word)ext,.len=23)==-22);
    ext[3]=1;
    check(submit(.op=28,.fd=a,.addr=(word)".",.off=(word)ext,.len=32)==-7);
    ext[3]=0;
    ext[2]=8;
    check(submit(.op=28,.fd=a,.addr=(word)"../",.off=(word)ext,.len=24)==-18);
    ext[2]=16;
    b=submit(.op=28,.fd=a,.addr=(word)"/..",.off=(word)ext,.len=32);
    check(b>=0);
    closefd(a);closefd(b);
    {
        const char name[]="\1\0\0trames-direct-uring";
        int listener=call(198,1,1,0),client=call(198,1,1,0);
        check(listener>=0 && client>=0);
        check(submit(.op=56,.fd=listener,.addr=1,.off=sizeof(name))==-14);
        check(!submit(.op=56,.fd=listener,.addr=(word)name,.off=sizeof(name)));
        check(!submit(.op=57,.fd=listener,.len=4));
        check(!submit(.op=16,.fd=client,.addr=(word)name,.off=sizeof(name)));
        check(submit(.op=13,.fd=listener,.index=8,.flags=CE)==-22);
        check(submit(.op=13|(1<<16),.fd=listener,.index=8)==-22);
        check(!four(261,0,7,limit,0));
        check(submit(.op=13,.fd=listener)==-24);
        check(!submit(.op=13,.fd=listener,.index=8));
        check(!four(261,0,7,old,0));
        check(submit(.op=27|256,.fd=7,.addr=(word)&data,.len=1,.flags=64)==-11);
        check(submit(.op=26,.fd=client,.addr=(word)"A",.len=1)==1);
        check(submit(.op=27|256,.fd=7,.addr=(word)&data,.len=1)==1 && (char)data=='A');
        check(!submit(.op=34|256,.fd=7,.len=1));
        check(!submit(.op=27,.fd=client,.addr=(word)&data,.len=1));
        check(!release(7));
        closefd(client);
        const char local[]="\1\0\0trames-ring-peer";
        check(!submit(.op=45,.fd=1,.off=1,.index=7));
        check(!submit(.op=56|256,.fd=6,.addr=(word)local,.off=sizeof(local)));
        check(!submit(.op=16|256,.fd=6,.addr=(word)name,.off=sizeof(name)));
        unsigned size=4;
        unsigned char addr[5]={0,0,0,0,99};
        int accepted=submit(.op=13,.fd=listener,.flags=NB|CE,.addr=(word)addr,.off=(word)&size);
        check(accepted>=0 && size==sizeof(local) && addr[0]==1 && addr[3]=='t' && addr[4]==99);
        check(call(25,accepted,1,0)==1 && (call(25,accepted,3,0)&NB));
        check(submit(.op=26|256,.fd=6,.addr=(word)"bc",.len=2)==2);
        check(submit(.op=27,.fd=accepted,.addr=(word)&data,.len=2,.flags=2)==2);
        check(call(63,accepted,&data,2)==2 && (data&65535)==0x6362);
        check(!release(6));
        closefd(accepted);closefd(listener);
    }
    {
        // Bind loopback port zero. Connect must finish on the original
        // socket even when its open-file status includes O_NONBLOCK.
        unsigned char ip[16]={2,0,0,0,127,0,0,1};
        unsigned size=sizeof(ip);
        int listener=call(198,2,1,0),client=call(198,2,1|NB,0);
        check(listener>=0 && client>=0);
        check(!submit(.op=56,.fd=listener,.addr=(word)ip,.off=sizeof(ip)));
        check(!submit(.op=57,.fd=listener,.len=4));
        check(!call(204,listener,ip,&size) && size==16 && (ip[2]|ip[3]));
        check(!submit(.op=16,.fd=client,.addr=(word)ip,.off=sizeof(ip)));
        int server=submit(.op=13,.fd=listener,.addr=(word)ip,.off=(word)&size);
        check(server>=0 && size==16 && ip[4]==127 && ip[7]==1);
        check(submit(.op=26,.fd=client,.addr=(word)"tcp",.len=3,.flags=0x4000)==3);
        check(submit(.op=27,.fd=server,.addr=(word)&data,.len=3,.flags=256)==3);
        check((data&0xffffff)==0x706374);
        check(!submit(.op=34,.fd=client,.len=1));
        check(!submit(.op=27,.fd=server,.addr=(word)&data,.len=1));
        closefd(server);closefd(client);closefd(listener);
    }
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
#undef submit
#undef exportfd
#undef release
