// SPDX-License-Identifier: GPL-3.0-or-later
// Same EL0 VAs in live, recycled, borrowed and truncated address spaces.
#include "arm_probe.h"
#define P 4096UL
#define fork() call(220,17,0,0)
#define pipe(p) check(!call(59,p,0,0))
#define put(fd) check(call(64,fd,"x",1)==1)
#define take(fd) do {char ch; check(call(63,fd,&ch,1)==1 && ch=='x');} while(0)
#define map(n) six(222,0,n,3,0x22,-1,0)
static volatile word cookie;
static volatile word *low,*high;
static int init(void){
    long x=map(64*P),y=map(64*1024*1024);
    check(x>0 && y>0);
    low=(void*)x; high=(void*)y;
    return 0;
}
static void fill(word v){
    cookie=v;
    for(word i=0;i<64;i++){
        low[i*512]=v+i;
        high[i*512]=v-i;
    }
}
static int valid(word v){
    if(cookie!=v)return 0;
    for(word i=0;i<64;i++)
        if(low[i*512]!=v+i || high[i*512]!=v-i)return 0;
    return 1;
}
static int switches(int turns){
    int a[2],b[2]; pipe(a);pipe(b);
    check(!init());
    fill(401);
    volatile word stack=401;
    long child=fork();
    check(child>=0);
    if(!child){
        closefd(a[1]);closefd(b[0]);
        check(valid(401) && stack==401);
        stack=977;
        fill(977);
        for(int i=0;i<turns;i++){
            take(a[0]);
            check(stack==977 && valid(stack));
            put(b[1]);
        }
        return 0;
    }
    closefd(a[0]);closefd(b[1]);
    for(int i=0;i<turns;i++){
        put(a[1]);
        take(b[0]);
        check(stack==401 && valid(stack));
    }
    check(reap(child) && valid(401));
    return 0;
}
static int recycle(void){
    check(!init());
    for(word round=0;round<6;round++){
        int gate[2];pipe(gate);
        enum { N = 15 };
        long kids[N];
        word v=500+round;
        fill(v);
        for(word i=0;i<N;i++){
            long child=fork();
            check(child>=0);
            if(!child){
                closefd(gate[1]);
                check(valid(v));
                volatile word stack=1000+round*N+i;
                fill(stack);
                take(gate[0]);
                check(stack==1000+round*N+i && valid(stack));
                check(!call(226,low,P,0));
                check(call(179,low,0,0)==-14);
                check(!call(226,low,P,3) && valid(stack));
                return 0;
            }
            kids[i]=child;
        }
        closefd(gate[0]);
        for(int i=0;i<N;i++){put(gate[1]);}
        closefd(gate[1]);
        for(int i=0;i<N;i++)check(reap(kids[i]));
        check(valid(v));
    }
    return 0;
}
static int truncated(int shared){
    long fd=shared?call(279,"truncate",0,0):four(56,-100,"tmp/shared",194,0600);
    check(fd>=0 && !call(46,fd,2*P,0));
    volatile char *p=(void*)six(222,0,2*P,3,shared?1:2,fd,0);
    check((long)p>0);
    p[P]=73;
    int a[2],b[2];pipe(a);pipe(b);
    long child=fork();
    check(child>=0);
    if(!child){
        closefd(a[1]);closefd(b[0]);
        check(p[P]==73);
        put(b[1]);
        take(a[0]);
        return p[P]==73 ? 2 : 3; // must get SIGBUS
    }
    closefd(a[0]);closefd(b[1]);
    take(b[0]);
    check(!call(46,fd,P,0));
    put(a[1]);
    int status=0;
    check(call(260,child,&status,0)==child && (status&127)==7);
    check(!call(46,fd,2*P,0) && !p[P]);
    return 0;
}
int main(int argc,char **argv){
    (void)later;
    check(argc==2);
    switch(argv[1][0]){
        case 'c': return switches(1);
        case 's': return switches(512);
        case 'r': return recycle();
        case 't': return truncated(1);
        case 'p': return truncated(0);
    }
    return 1;
}
