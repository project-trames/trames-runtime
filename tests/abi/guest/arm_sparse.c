// SPDX-License-Identifier: GPL-3.0-or-later
// Exercise a larger VA span than the resident-frame budget in one boot.
#include "arm_probe.h"

#define G (1UL<<30)
#define M (1UL<<20)
#define P 4096UL
#define map(at,len,prot,extra) six(222,at,len,prot,0x4022|(extra),-1,0)
#define unmap(at,len) call(215,at,len,0)
#define protect(at,len,prot) call(226,at,len,prot)
#define discard(at,len) call(233,at,len,4)
#define byte(at) (*(volatile unsigned char *)(at))
#define fork() six(220,17,0,0,0,0,0)

static int range(void){
    long p=map(0,3*G,0,0);
    check(p>0 && (word)p>=4*G);
    long x=p+G-P;
    check(call(179,x,0,0)==-14);
    check(!protect(x,3*P,3));
    check(!byte(x) && !byte(x+P) && !byte(x+2*P));
    byte(x)=37; byte(x+P)=41; byte(x+2*P)=43;
    check(!protect(x,P,0) && call(179,x,0,0)==-14);
    check(!protect(x,P,1) && byte(x)==37 && call(179,x,0,0)==-14);
    check(!discard(x+P,P) && !byte(x+P) && byte(x+2*P)==43);
    check(map(x,P,3,0x100000)==-17 && byte(x)==37);
    check(map(x,P,3,0x10)==x && !byte(x));
    check(!unmap(x+P,P));
    check(protect(x,3*P,3)==-12);
    check(map(x+P,P,3,0x100000)==(long)(x+P) && !byte(x+P));
    check(!call(179,x+P-8,0,0));
    check(!unmap(p,3*G));
    check(call(179,x,0,0)==-14);
    return 0;
}

static int inherit(void){
    long p=map(0,2*G,3,0);
    check(p>0 && !byte(p) && !byte(p+G));
    byte(p)=3; byte(p+G)=4;
    check(!protect(p+G,P,0));
    long id=fork();
    check(id>=0);
    if(!id){
        check(!protect(p+G,P,3) && byte(p+G)==4 && byte(p)==3);
        byte(p)=7; byte(p+G)=9;
        check(!unmap(p,2*G));
        return 0;
    }
    check(!later() && reap(id) && !protect(p+G,P,3));
    check(byte(p)==3 && byte(p+G)==4);
    check(!unmap(p,2*G));
    id=fork();
    check(id>=0);
    if(!id){
        check(map(p,P,3,0x100000)==p && !byte(p));
        return 0;
    }
    check(reap(id));
    return 0;
}

// Protect and restore inherited frames, including a hidden one. EL1
// copyout and EL0 stores must both split even after a second generation.
static int split(void){
    int fds[2];
    check(!call(59,fds,0,0));
    long low=map(0,4*P,3,0),high=map(0,128*M,3,0);
    check(low>0&&high>0);
    long bases[2]={low,high};
    for(int k=0;k<2;k++){
        long at=bases[k];
        for(int j=0;j<4;j++)byte(at+j*P)=17+j;
        check(!protect(at,2*P,0));
    }
    long child=fork();
    check(child>=0);
    if(!child){
        for(int k=0;k<2;k++){
            long at=bases[k];
            check(!protect(at,4*P,3)&&byte(at)==17);
            byte(at)=52;
            check(call(64,fds[1],"a",1)==1&&call(63,fds[0],at+P,1)==1);
            check(byte(at+P)=='a'&&!discard(at+2*P,P)&&!byte(at+2*P));
        }
        long next=fork();
        check(next>=0);
        for(int k=0;k<2;k++){
            long at=bases[k];
            if(!next){
                check(byte(at)==52&&byte(at+P)=='a'&&byte(at+3*P)==20);
                byte(at)=63; byte(at+3*P)=79;
                check(map(at+P,P,3,0x10)==(long)(at+P)&&!byte(at+P));
            }
        }
        if(!next)return 0;
        check(reap(next));
        for(int k=0;k<2;k++){
            long at=bases[k];
            check(byte(at)==52&&byte(at+P)=='a'&&!byte(at+2*P)&&byte(at+3*P)==20);
        }
        return 0;
    }
    check(reap(child));
    for(int k=0;k<2;k++){
        long at=bases[k];
        check(!protect(at,4*P,3));
        for(int j=0;j<4;j++)check(byte(at+j*P)==17+j);
        byte(at+3*P)=25;
    }
    return 0;
}
static int cycle(void){
    long p=map(0,2*G,3,0);
    check(p>0);
    for(word i=0;i<2*G;i+=2*M) {
        check(!byte(p+i));
        byte(p+i)=i/(2*M)+1;
    }
    for(word i=0;i<2*G;i+=2*M)check(byte(p+i)==(unsigned char)(i/(2*M)+1));
    check(!discard(p,2*G));
    for(word i=0;i<2*G;i+=2*M)check(!byte(p+i));
    check(!unmap(p,2*G));
    return 0;
}

// Cross the old bank ceiling and verify accounting, discard and reuse.
static int resident(void){
    static word info[32];
    // An untouched 512 GiB slot makes the exact table charge predictable.
    const word base=4UL<<40,tables=(1+1+128)*P;
    long p=map(base,256*M,3,0x100000);
    check(p==(long)base && !call(179,info,0,0));
    word before=info[5];
    for(word i=0;i<256*M;i+=P) byte(p+i)=(i/P)%251+1;
    check(!call(179,info,0,0) && info[5]+256*M+tables==before);
    for(word i=0;i<256*M;i+=P) check(byte(p+i)==(i/P)%251+1);
    check(!discard(p,256*M));
    check(!call(179,info,0,0) && info[5]==before);
    for(word i=0;i<256*M;i+=M) check(!byte(p+i));
    byte(p+255*M)=77;
    check(byte(p+255*M)==77 && !unmap(p,256*M));
    check(!call(179,info,0,0) && info[5]==before);
    return 0;
}

static int usage(void){
    static word info[32];
    check(!call(179,info,0,0));
    word before=info[5];
    // A read from each GiB shares the zero page but creates one L1,
    // four L2 and four L3 tables. Writes charge four additional frames.
    const word base=4UL<<40,tables=(1+4+4)*P;
    long p=map(base,4*G,0,0x100000);
    check(p==(long)base && !protect(p,4*G,3));
    check(!call(179,info,0,0) && info[5]==before);
    for(int i=0;i<4;i++)check(!byte(p+i*G));
    check(!call(179,info,0,0) && info[5]+tables==before);
    for(int i=0;i<4;i++)byte(p+i*G)=11;
    check(!call(179,info,0,0) && info[5]+tables+4*P==before);
    check(!protect(p,4*G,0) && !call(179,info,0,0) && info[5]+tables+4*P==before);
    check(!unmap(p,4*G) && !call(179,info,0,0) && info[5]==before);
    p=map(0,8*G+P,0,0);
    check(p>0 && !unmap(p,8*G+P));
    check(map(0,1UL<<48,0,0)==-12);
    check(map(12*G-P,2*P,3,0x10)==-12 && map(3*G,P,3,0x10)==-12);
    return 0;
}

// This instance has its own sysctl namespace. Never write the native host.
static int fragments(void) {
    const char *name="/proc/sys/vm/max_map_count";
    long control=call(56,-100,name,2);
    check(control>=0);
    char value[32];
    long n=call(63,control,value,sizeof value);
    check(n>0 && n<32);
    long p=map(0,512*M,0,0);
    check(p>0);
    long low=map(0,4*P,3,0);
    check(low>0 && (word)low<4*G);
    byte(low+P)=33;
    check(!call(62,control,0,0) && call(64,control,"1",1)==1);
    check(protect(low+P,P,0)==-12 && byte(low+P)==33);
    check(!unmap(low,4*P));
    check(protect(p+P,P,3)==-12 && call(179,p+P,0,0)==-14);
    check(!call(62,control,0,0) && call(64,control,value,n)==n);
    closefd(control);
    for(word i=1;i<=65537;i+=2) check(!protect(p+i*P,P,3));
    byte(p+65537*P)=97;
    long id=fork();
    check(id>=0);
    if(!id){
        check(!protect(p,512*M,3) && byte(p+65537*P)==97);
        byte(p+65537*P)=91;
        return 0;
    }
    check(reap(id) && byte(p+65537*P)==97 && call(179,p,0,0)==-14);
    check(!unmap(p,512*M));
    return 0;
}
int main(int argc,char **argv,char **env){
    check(argc==2);
    switch(argv[1][0]){
        case 'f':return fragments();
        case 'r':return range();
        case 'i':return inherit();
        case 's':return split();
        case 'c':return cycle();
        case 'u':return usage();
        case 'b':return resident();
        case 'e':{
            check(map(6*G,2*G,3,0x100000)==6*G);
            byte(6*G)=1;
            char *next[]={"/bin/probe","verify",0};
            call(221,next[0],next,env);
            return 200;
        }
        case 'v':{
            check(map(6*G,2*G,3,0x100000)==6*G && !byte(6*G));
            return 0;
        }
    }
    return 1;
}
