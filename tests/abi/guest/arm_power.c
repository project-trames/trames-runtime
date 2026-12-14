// SPDX-License-Identifier: GPL-3.0-or-later
// Guest-only. Never execute this probe natively.
#include "arm_probe.h"

#define FIRST 0xfee1dead
#define SECOND 0x28121969
#define HALT 0xcdef0123
#define OFF 0x4321fedc
#define START 0x01234567
#define START2 0xa1b2c3d4
#define CAD 0x89abcdef
#define power(cmd,arg) four(142,FIRST,SECOND,cmd,arg)
#define create(p) four(56,-100,p,66,0600)
#define open(p) call(56,-100,p,0)

static int policy(void) {
    check(four(142,0,SECOND,OFF,-1)==-22);
    check(four(142,FIRST,0,START2,-1)==-22);
    check(power(123,-1)==-22);
    check(power(0x45584543,-1)==-95 && power(0xd000fce2,-1)==-95);
    check(power(START2,0)==-14 && power(START2,-1)==-14);
    long p=six(222,0,8192,3,0x22,-1,0);
    check(p>0 && !call(226,p+4096,4096,0));
    char *end=(char *)(p+4096);
    end[-1]='x';
    check(power(START2,end-1)==-14);
    check(!power(0,-1) && !power(0,0));
    check(!four(142,0xaaaa000000000000UL|FIRST,0xbbbb000005121996UL,0x100000000UL|CAD,-1));
    long pid=call(220,17,0,0);
    if (!pid) {
        unsigned header[]={0x20080522,0}, data[6];
        check(!call(90,header,data,0));
        data[0]&=~(1u<<22);
        check(!call(91,header,data,0));
        check(four(142,0,0,0,0)==-1 && power(0,-1)==-1);
        check(power(START2,-1)==-1 && power(OFF,0)==-1);
        return 0;
    }
    check(reap(pid));
    return 0;
}

// Reuse exactly the same boot image. Only the volume survives a restart.
static int restart(int extended) {
    long fd=open("tmp/boot");
    if (fd>=0) {
        char value;
        check(fd==3 && call(63,fd,&value,1)==1 && value=='1');
        closefd(fd);
        power(OFF,0); // fresh boot restores default CAD
        return 1;
    }
    check(fd==-2 && !power(0,0));
    fd=create("tmp/boot");
    check(fd==3 && call(64,fd,"1",1)==1);
    check(call(279,"volatile",0,0)==4);
    if (extended) power(START2,"recovery");
    else power(START,-1);
    return 1;
}

int main(int argc,char **argv) {
    char uts[6][65];
    check(argc==2 && call(172,0,0,0)==1 && !call(160,uts,0,0));
    const char release[]="6.0.0-trames";
    for (unsigned i=0;i<sizeof(release);i++) check(uts[2][i]==release[i]);
    switch (argv[1][0]) {
    case 'p':return policy();
    case 'h':
        check(!four(142,FIRST,0x16041998,0,-1));
        check(!four(142,FIRST,0x20112000,CAD,-1));
        power(HALT,-1);
        break;
    case 'o': {
        check(call(279,"held",0,0)>=0);
        long child=call(220,17,0,0);
        if (!child) {
            check(!later() && !power(0,0));
            power(OFF,-1);
        } else {
            // The shutdown must release both processes, including this waiter.
            call(260,child,0,0);
        }
        break;
    }
    case 'r':case 'e':return restart(argv[1][0]=='e');
    case 'l':case 'n': {
        long p=six(222,0,8192,3,0x22,-1,0);
        check(p>0 && !call(226,p+4096,4096,0));
        char *s=(char *)(p+4096-255);
        for (int i=0;i<255;i++) s[i]='x';
        if (argv[1][0]=='n') s[254]=0;
        power(START2,argv[1][0]=='n'?s+254:s);
        break;
    }
    case 'i': {
        long fd=create("tmp/pending");
        check(fd>=0);
        long child=call(220,17,0,0);
        if (!child) {
            check(!later());
            power(OFF,0);
        } else {
            check(child>0);
            call(64,fd,"A",1);
        }
        break;
    }
    case 'v': {
        long fd=open("tmp/pending");
        char data[2];
        check(fd>=0 && call(63,fd,data,2)==1 && data[0]=='A');
        closefd(fd);
        return 0;
    }
    case 'w': {
        long fd=create("tmp/cold");
        check(fd>=0 && four(68,fd,"payload",8,8188)==8);
        closefd(fd);
        return 0;
    }
    case 'c':case 'd': {
        long fd=open("tmp/cold");
        long p=six(222,0,12288,1,2,fd,0);
        check(fd>=0 && p>0);
        if (argv[1][0]=='d') {
            check(!call(146,1000,0,0));
            check(power(START2,p+8188)==-1);
            return 0;
        }
        power(START2,p+8188);
        break;
    }
    }
    return 1;
}
