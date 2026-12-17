// SPDX-License-Identifier: GPL-3.0-or-later
#include "probe_open_flags.h"
// Shared verbatim by the Guest pipe and Hosted io_uring probes.
static int packets(void) {
    enum { packet=PROBE_DIRECT, nb=0x800 };
    static char src[8193], out[8193];
    int p[2], n=-1;
    check(call(59,-1,4,0)==-22);
    check(call(59,p,packet|nb,0)==0);
    int r=p[0], w=p[1], alias=call(23,w,0,0);
    check(alias>=0 && call(25,r,3,0)==nb && call(25,w,3,0)==(packet|nb|1));
    check(call(25,r,1031,65537)==131072 && call(25,w,1032,0)==131072);
    check(call(25,w,1031,4097)==8192);
    struct vector v[]={{"ab",2},{"cd",2}};
    check(call(66,w,v,2)==4 && call(64,w,"XY",2)==2);
    check(call(64,w,"Z",1)==-11 && call(25,r,1031,1)==-16);
    struct duration now={0,0};
    struct pollfd pollw={w,4,0};
    check(call(73,&pollw,1,&now)==0 && !pollw.ready);
    check(call(63,r,-1,2)==-14 && call(63,r,out,0)==0);
    check(call(29,r,0x541b,&n)==0 && n==6);
    check(call(25,alias,4,nb)==0 && call(25,w,3,0)==(nb|1));
    struct vector to[]={{out,1},{out+1,2}};
    check(call(65,r,to,2)==3 && out[0]=='a' && out[1]=='b' && out[2]=='c');
    check(call(29,w,0x541b,&n)==0 && n==2);
    check(call(73,&pollw,1,&now)==1 && pollw.ready==4);
    check(call(64,w,"q",1)==1 && call(63,r,out,8)==2 && out[1]=='Y');
    check(call(25,w,4,nb|packet)==0 && call(25,alias,3,0)==(nb|packet|1));
    // A short prefix can still merge into an existing stream page.
    check(call(64,alias,"v",1)==1 && call(64,w,"x",1)==1);
    check(call(63,r,out,8)==3 && out[0]=='q' && out[1]=='v' && out[2]=='x');
    check(call(64,w,"",0)==0 && call(63,r,out,8)==-11);
    src[4096]='K';
    check(call(64,w,src,8193)==8192);
    check(call(63,r,out,8193)==4096 && call(63,r,out,1)==1 && out[0]=='K');
    check(call(63,r,out,1)==-11);
    check(call(25,w,4,nb)==0 && call(25,r,1031,1)==4096);
    check(call(64,w,"a",1)==1 && call(64,w,src,4097)==1);
    check(call(63,r,out,4096)==2 && call(64,w,src,4096)==4096);
    check(call(63,r,out,4095)==4095 && call(64,w,"u",1)==-11);
    check(call(63,r,out,1)==1 && call(64,w,"u",1)==1);
    closefd(r); closefd(alias); closefd(w);
    return 0;
}
