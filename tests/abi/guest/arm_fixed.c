// SPDX-License-Identifier: GPL-3.0-or-later
// Link with --image-base=0x400000 and a dynamic interpreter, without PIE.
#include "arm_probe.h"

static volatile unsigned char initialized[12288] __attribute__((aligned(4096))) =
    {[0]=11, [8192]=42, [12287]=79};
static volatile unsigned char bss[16384] __attribute__((aligned(4096)));

int main(int argc,char **argv){
    check(argc==2 && (word)main>=0x400000 && (word)main<0x600000);
    if(argv[1][0]=='g'){
        // These EL1-only VAs must never become valid user buffers.
        const word protected[]={260,272,400,412,512,640,672,704,896,1024,2048,3072};
        for(unsigned i=0;i<sizeof(protected)/sizeof(word);i++){
            word at=protected[i]<<20;
            check(call(179,at,0,0)==-14);
            check(six(222,at,4096,3,0x32,-1,0)==-12);
        }
        return 0;
    }
    check(initialized[0]==11 && !bss[0]);
    initialized[0]=7;
    bss[0]=9;
    long child=six(220,17,0,0,0,0,0);
    check(child>=0);
    if(!child){
        check(initialized[0]==7 && initialized[8192]==42 && initialized[12287]==79);
        check(bss[0]==9 && !bss[16383]);
        bss[16383]=10;
        initialized[8192]=8;
        return 0;
    }
    check(reap(child) && initialized[8192]==42 && !bss[16383]);
    check(!call(233,initialized,4096,4) && initialized[0]==11);
    check(!call(233,bss,4096,4) && !bss[0]);
    // Old EL1 aliases for the terminal, archive, heap and GIC.
    const word low[]={6,8,20,128,160,192};
    for(unsigned i=0;i<sizeof(low)/sizeof(word);i++){
        word at=low[i]<<20;
        check(six(222,at,4096,3,0x100022,-1,0)==(long)at);
        *(volatile word *)at=i;
        check(*(volatile word *)at==i && !call(215,at,4096,0));
    }
    return later()!=0;
}
