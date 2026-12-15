// SPDX-License-Identifier: GPL-3.0-or-later
#include "arm_probe.h"
#define alloc(f,m,o,n) four(47,f,m,o,n)
#define create(p) four(56,-100,p,0xc2,0600)
#define mem() call(279,"reserve",2,0)
#define size(f,n) call(46,f,n,0)
#define seals(f,n) call(25,f,1033,n)
#define pos(f) call(62,f,0,1)
#define readat(f,n,o) four(67,f,buf,n,o)
#define blocks(f,n,b) (!call(80,f,st,0) && st[6]==(n) && st[8]==(b))
static word st[16];
static char buf[8192];

static int bytes(long f){
    check(f>=0 && call(64,f,"abc",3)==3);
    long alias=call(23,f,0,0);
    check(alias>=0 && !alloc(alias,1,3,8189) && pos(f)==3);
    check(readat(f,4,0)==3 && buf[2]=='c');
    check(!alloc(f,0,1,8191) && !alloc(f,0,1,1) && pos(alias)==3);
    check(readat(alias,sizeof buf,0)==8192 && buf[0]=='a' && buf[2]=='c');
    for(int i=3;i<8192;i++)check(!buf[i]);
    check(four(68,f,"Z",1,8191)==1 && !alloc(alias,1,0,8192));
    check(readat(f,1,8191)==1 && buf[0]=='Z' && pos(f)==3);
    return 0;
}
static int growth(void){
    long f=mem();
    check(f>=0 && !alloc(f,1,8192,1) && blocks(f,0,8));
    check(!alloc(f,1,8192,1) && blocks(f,0,8));
    check(!alloc(f,0,4095,2) && blocks(f,4097,24));
    check(!size(f,4097) && blocks(f,4097,16));
    check(!size(f,0) && blocks(f,0,0));
    return 0;
}
static int mappings(void){
    long f=mem();
    check(f>=0 && !alloc(f,1,4096,1));
    volatile char *p=(void *)six(222,0,12288,3,1,f,0);
    check((long)p>0 && !alloc(f,1,8192,1) && blocks(f,0,16));
    check(!alloc(f,0,0,8192) && blocks(f,8192,24));
    long child=six(220,17,0,0,0,0,0);
    if(!child){
        check(!alloc(f,0,0,8192));
        p[4097]='A';
        return 0;
    }
    check(!later() && reap(child) && p[4097]=='A');
    check(!alloc(f,0,4096,4) && readat(f,1,4097)==1 && buf[0]=='A');
    check(!size(f,12288) && blocks(f,12288,24) && !p[8192]);
    check(!size(f,0) && blocks(f,0,0));
    check(!alloc(f,1,0,12288) && blocks(f,0,24));
    check(four(68,f,"x",1,12287)==1 && blocks(f,12288,24));
    check(p[12287]=='x' && !p[4097]);
    check(!call(215,p,12288,0));
    return 0;
}
static int errors(void){
    long f=mem();
    int pair[2];
    check(f>=0 && !call(59,pair,0,0));
    check(alloc(-1,0,0,1)==-9 && alloc(pair[0],0,0,1)==-9 && alloc(pair[1],0,0,1)==-29);
    check(alloc(f,0,-1,1)==-22 && alloc(f,0,0,0)==-22 && alloc(f,0,1,-1)==-22);
    check(alloc(f,0,0x7fffffffffffffffUL,1)==-27);
    check(!alloc(f,1UL<<32,0,4096) && blocks(f,4096,8));
    for(int i=0;i<8;i++){
        check(!four(84,f,0,0,i) && !four(84,f,4095,8,i));
    }
    check(pos(f)==0 && blocks(f,4096,8));
    check(four(84,-1,0,0,0)==-9 && four(84,pair[0],0,8,2)==-29);
    check(four(84,f,-1,1,7)==-22 && four(84,f,1,-1,0)==-22);
    check(four(84,f,0x7fffffffffffffffUL,1,2)==-22);
    check(four(84,f,0,0,8)==-22 && !four(84,f,0,0,(1UL<<32)|2));
    check(!call(82,f,0,0) && !call(83,f,0,0));
    check(call(82,pair[1],0,0)==-22 && call(83,pair[0],0,0)==-22);
    return 0;
}
static int sealed(void){
    long f=mem();
    check(f>=0 && !size(f,4096) && !seals(f,4));
    check(!alloc(f,0,0,1) && alloc(f,0,4096,1)==-1);
    check(alloc(f,1,4096,1)==-1 && blocks(f,4096,8));
    check(!seals(f,8) && !alloc(f,1,0,1) && !alloc(f,0,0,1));
    check(call(64,f,"x",1)==-1);
    return 0;
}
static int quota(void){
    check(!six(40,"tmpfs","/tmp","tmpfs",0,"size=8192",0));
    long f=create("/tmp/file"),g=create("/tmp/other");
    check(f>=0 && g>=0 && call(64,f,"a",1)==1);
    check(alloc(f,0,0,12288)==-28 && blocks(f,1,8) && pos(f)==1);
    check(alloc(f,1,4096,8192)==-28 && blocks(f,1,8));
    check(!alloc(g,1,8192,1) && alloc(f,0,4096,1)==-28);
    check(!size(g,0) && !alloc(f,0,4096,1) && blocks(f,4097,16));
    check(alloc(f,3,0,4096)==-95 && readat(f,1,0)==1 && buf[0]=='a');
    check(!size(f,0) && !alloc(g,0,0,8192));
    return 0;
}
static int volume(void){
    long f=create("/tmp/disk");
    int result=bytes(f);
    if(result)return result;
    check(alloc(f,1,8192,1)==-28 && alloc(f,0,8192,1)==-28 && pos(f)==3);
    check(!call(82,f,0,0));
    return 0;
}
static int reopen(void){
    long f=call(56,-100,"/tmp/disk",0);
    check(f>=0 && alloc(f,0,0,1)==-9 && readat(f,8192,0)==8192);
    check(buf[2]=='c' && !buf[4096] && buf[8191]=='Z');
    check(!call(80,f,st,0) && st[6]==8192);
    return 0;
}
int main(int argc,char **argv){
    check(argc==2);
    switch(argv[1][0]){
        case 'b': return bytes(mem());
        case 'g': return growth();
        case 'm': return mappings();
        case 'e': return errors();
        case 's': return sealed();
        case 'q': return quota();
        case 'v': return volume();
        case 'r': return reopen();
    }
    return 240;
}
