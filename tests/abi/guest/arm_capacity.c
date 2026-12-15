// SPDX-License-Identifier: GPL-3.0-or-later
// Exercise raw LP64 bitmaps beyond libc's FD_SETSIZE on Linux and Guest.
#include "arm_probe.h"
#define N 65536
#define LAST (N-1)
#define TOP (1UL<<63)
#define duplicate(fd,to) call(24,fd,to,0)
#define flag(fd) call(25,fd,1,0)
#define select(n,r,w,x,t) six(72,n,r,w,x,t,0)
#define range(first,last,flags) call(436,first,last,flags)
static word r[1025], w[1025], x[1025];
static struct duration zero;
static word limits[2];

static int bounds(void) {
    long fd=call(19,1,NB,0);
    check(fd==3 && call(25,fd,1030,LAST)==LAST && flag(LAST)==1);
    check(call(25,fd,0,N)==-22 && call(25,fd,1030,-1)==-22);
    check(call(25,fd,0,LAST)==-24 && duplicate(fd,N)==-9);
    check(duplicate(N,N)==-22 && duplicate(fd,65534)==65534);
    limits[0]=4;
    check(!call(164,7,limits,0) && call(23,LAST,0,0)==-24);
    check(call(25,LAST,0,4)==-22 && duplicate(fd,LAST)==-9);
    check(duplicate(LAST,LAST)==-22 && !flag(65534));
    r[1023]=w[1023]=TOP;
    check(select(N,r,w,0,&zero)==2 && r[1023]==TOP && w[1023]==TOP);
    struct pollfd poll={LAST,5,0};
    check(call(73,&poll,1,&zero)==1 && poll.ready==5);
    check(call(73,&poll,5,&zero)==-22);
    closefd(fd);
    check(call(23,LAST,0,0)==3 && !flag(3));
    return 0;
}
static int bitmap(void) {
    long fd=call(19,1,NB,0);
    int list[]={63,64,127,128,1023,32768,LAST};
    check(fd==3);
    for(unsigned i=0;i<sizeof list/sizeof *list;i++){
        int n=list[i];
        check(duplicate(fd,n)==n);
        r[n/64]|=1UL<<(n%64);
        w[n/64]=x[n/64]=r[n/64];
    }
    r[1024]=w[1024]=x[1024]=0x1234;
    check(select(N,r,w,x,&zero)==14);
    for(int i=0;i<1024;i++)check(r[i]==w[i] && !x[i]);
    check(r[1]==(TOP|1) && r[2]==1 && r[15]==TOP && r[512]==1 && r[1023]==TOP);
    check(r[1024]==0x1234 && w[1024]==0x1234 && x[1024]==0x1234);
    r[1]=~0UL;
    check(select(65,r,0,0,&zero)==2 && r[1]==1 && r[2]==1);
    r[1]=3;
    check(select(66,r,0,0,&zero)==-9 && r[1]==3);
    check(select(0,-1,-1,-1,&zero)==0 && select(-1,0,0,0,&zero)==-22);
    long base=six(222,0,8192,3,0x22,-1,0);
    check(base>0 && !call(226,base+4096,4096,0));
    check(select(65,base+4088,0,0,&zero)==-14);
    return 0;
}
static int array(void) {
    long fd=call(19,1,NB,0);
    check(fd==3 && duplicate(fd,LAST)==LAST);
    struct pollfd *p=(void *)six(222,0,N*8,3,0x22,-1,0);
    check((long)p>0);
    for(int i=0;i<N;i++)p[i]=(struct pollfd){i%2 ? LAST : -1,5,-1};
    p[64].fd=4096;
    check(call(73,p,N,&zero)==N/2+1 && call(73,p,N+1,&zero)==-22);
    for(int i=0;i<N;i++)check(p[i].ready==(i==64 ? 32 : i%2 ? 5 : 0));
    return 0;
}
static int wake(void) {
    int pipe[2];
    check(!call(59,pipe,0,0) && duplicate(pipe[0],LAST)==LAST);
    long pid=call(220,17,0,0);
    check(pid>=0);
    if(!pid) return later() || call(64,pipe[1],"a",1)!=1;
    struct duration t={2,0};
    r[1023]=TOP;
    check(select(N,r,0,0,&t)==1 && r[1023]==TOP && reap(pid));
    return 0;
}
static int dense(void) {
    check(call(19,1,NB,0)==3);
    for(int i=4;i<N;i++)check(call(23,3,0,0)==i);
    check(call(23,3,0,0)==-24 && call(19,0,0,0)==-24);
    for(int i=0;i<1024;i++)r[i]=~0UL;
    r[0]&=~7UL;
    check(select(N,r,0,0,&zero)==N-3 && r[1023]==~0UL);
    long pid=call(220,17,0,0);
    check(pid>=0);
    if(!pid) {
        check(!range(4,LAST,2) && flag(LAST)==-9 && call(23,3,0,0)==4);
        return 0;
    }
    check(reap(pid) && !flag(LAST));
    closefd(4096);
    int pipe[2];
    check(call(59,pipe,0,0)==-24 && call(23,3,0,0)==4096);
    check(!range(3,LAST,0) && call(23,1,0,0)==3);
    return 0;
}
static int watches(void) {
    enum { MANY=4096 };
    long ep=call(20,0,0,0);
    check(ep==3);
    struct event e={1|(1U<<30),0};
    for(int i=0;i<MANY;i++){
        long fd=call(19,1,NB,0);
        e.data=i;
        check(fd==4+i && !ctl(ep,1,fd,&e));
    }
    check(!ctl(ep,2,68,0) && ctl(ep,3,68,&e)==-2);
    e.data=64;
    check(!ctl(ep,1,68,&e) && ctl(ep,1,68,&e)==-17);
    struct event *out=(void *)six(222,0,16*MANY,3,0x22,-1,0);
    check((long)out>0 && wait(ep,out,MANY,0)==MANY);
    for(int i=0;i<MANY;i++){
        word id=out[i].data;
        check(id<MANY && out[i].mask==1 && !(r[id/64]&(1UL<<(id%64))));
        r[id/64]|=1UL<<(id%64);
    }
    check(!wait(ep,out,MANY,0));
    e.data=77;
    check(!ctl(ep,3,4099,&e) && wait(ep,out,1,0)==1 && out->data==77);
    check(duplicate(4,LAST)==LAST && !ctl(ep,1,LAST,&e));
    closefd(LAST);
    check(duplicate(5,LAST)==LAST);
    e.data=88;
    check(!ctl(ep,1,LAST,&e) && wait(ep,out,2,0)==2 && out[0].data+out[1].data==165);
    closefd(7);
    check(!wait(ep,out,MANY,0));
    check(!ctl(ep,3,LAST,&e) && wait(ep,out,1,0)==1 && out->data==88);
    return 0;
}
static int full(void) {
    long ep=call(20,0,0,0);
    check(ep==3);
    for(int i=4;i<N;i++) {
        long fd=call(19,1,NB,0);
        struct event event={1,i};
        check(fd==i && !ctl(ep,1,fd,&event));
    }
    struct event *out=(void *)six(222,0,16*N,3,0x22,-1,0);
    check((long)out>0 && wait(ep,out,N,0)==N-4);
    for(int i=0;i<N-4;i++) {
        word id=out[i].data;
        check(id>=4 && id<N && !(r[id/64]&(1UL<<(id%64))));
        r[id/64]|=1UL<<(id%64);
    }
    check(!range(4,LAST,0) && !wait(ep,out,N,0) && call(19,0,0,0)==4);
    return 0;
}
// Fill the kernel heap with live watch vectors and index nodes. A refused
// copy must leave the parent intact. Recover space and retry the same fork.
static int pressure(void) {
    for(int ep=3;ep<19;ep++)check(call(20,0,0,0)==ep);
    check(call(19,1,NB,0)==19);
    for(int i=20;i<N;i++)check(call(23,19,0,0)==i);
    struct event event={1,0};
    int exhausted=0;
    for(int ep=3;ep<19 && !exhausted;ep++){
        for(int i=19;i<N;i++){
            long err=ctl(ep,1,i,&event);
            if(err==-12){
                exhausted=1;
                break;
            }
            check(!err);
        }
    }
    check(exhausted && call(220,17,0,0)==-12 && !flag(LAST));
    check(!range(3,18,0) && !flag(19));
    long pid=call(220,17,0,0);
    check(pid>=0);
    if(!pid) return range(3,LAST,0)!=0;
    check(reap(pid) && !range(3,LAST,0));
    check(call(20,0,0,0)==3 && call(19,1,NB,0)==4 && !ctl(3,1,4,&event));
    check(wait(3,&event,1,0)==1);
    return 0;
}
static int mapped(void) {
    long fd=four(56,-100,"tmp/bitmap",0xc2,0600);
    check(fd>=0 && !call(46,fd,16384,0));
    check(four(68,fd,&(word){TOP},8,12280)==8);
    long base=six(222,0,16384,3,2,fd,0);
    long event=call(19,0,NB,0);
    check(base>0 && event>=0 && duplicate(event,LAST)==LAST);
    check(!select(N,base+4096,0,0,&zero) && !*(word *)(base+12280));
    return 0;
}
int main(int argc,char **argv,char **env) {
    check(argc==2 && !call(163,7,limits,0));
    char mode=argv[1][0];
    if(mode=='g'){
        check(limits[0]==1024 && limits[1]==1048576);
        limits[0]=limits[1];
        check(!call(164,7,limits,0));
        check(duplicate(1,1048575)==1048575 && duplicate(1,1048576)==-9);
        check(!range(1048575,1048575,0) && flag(1048575)==-9);
        limits[1]++;
        check(call(164,7,limits,0)==-1);
        return 0;
    }
    limits[0]=N;
    check(!call(164,7,limits,0));
    switch(mode){
        case 'b':return bounds();
        case 's':return bitmap();
        case 'a':return array();
        case 'w':return wake();
        case 'd':return dense();
        case 'e':return watches();
        case 'p':return pressure();
        case 'f':return full();
        case 'x':return mapped();
        case 'h':{
            check(duplicate(1,LAST)==LAST && duplicate(1,1024)==1024);
            check(!range(LAST,LAST,6));
            char *next[]={"/bin/probe","verify",0};
            call(221,next[0],next,env);
            return 227;
        }
        case 'v':check(flag(LAST)==-9 && !flag(1024));return 0;
    }
    return 228;
}
