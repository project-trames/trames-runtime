// SPDX-License-Identifier: GPL-3.0-or-later
#include "arm_probe.h"
static long a[128], n;
#define log(x) a[n++]=(long)(x)
static unsigned char data[4096];
int main(int argc, char **argv) {
    (void)argc; (void)argv;
    long src=call(279,"from",0,0), dst=call(279,"dest",0,0);
    check(src>=0 && dst>=0);
    int p[2];
    check(call(59,p,0x800,0)==0);
    long *ro=(void *)six(222,0,4096,3,0x22,-1,0),x=0;
    check((long)ro>0);
    *ro=1;
    check(call(226,ro,4096,1)==0);
    check(call(64,src,"abcdef",6)==6);
    check(call(62,src,0,0)==0);
    log(four(71,-1,-1,1,1));
    log(four(71,-1,-1,ro,1));
    log(four(71,-1,-1,&x,1));
    log(four(71,dst,src,ro,1));
    log(call(62,dst,0,1));log(four(67,dst,data,1,0));log(data[0]);
    log(four(71,dst,src,ro,0));
    log(four(71,dst,p[0],1,1));
    log(four(71,dst,p[0],&x,1));
    log(four(71,p[1],src,ro,1));log(call(63,p[0],data,1));log(data[0]);
    log(six(285,-1,1,-1,1,1,1));
    log(six(285,src,1,dst,1,1,1));
    log(six(285,src,1,dst,0,1,0));
    log(six(285,src,1,-1,0,1,0));
    log(six(285,src,1,dst,0,0,0));
    log(six(285,src,ro,dst,&x,1,0));log(x);
    log(six(285,src,&x,dst,ro,1,0));log(x);
    log(six(285,src,ro,dst,ro,0,0));
    log(six(285,src,ro,dst,0,1,0));log(call(62,dst,0,1));
    log(six(285,src,0,dst,ro,1,0));log(call(62,src,0,1));
    log(six(285,src,0,dst,0,1,0x100000000UL));
    log(six(285,p[0],1,dst,0,1,0));
    log(six(285,p[0],&x,dst,0,1,0));
    log(six(76,-1,1,-1,1,0,-1));
    log(six(76,-1,1,-1,1,1,0));
    log(six(76,src,1,dst,1,1,0));
    log(six(76,src,1,p[1],1,1,0));
    log(six(76,src,ro,p[1],0,1,0));log(call(63,p[0],data,1));log(data[0]);
    log(call(64,p[1],"x",1));log(six(76,p[0],0,dst,ro,1,0));
    log(call(63,p[0],data,1));log(four(67,dst,data,1,1));log(data[0]);
    log(six(76,p[0],0,dst,ro,1,2));
    log(six(76,src,1,dst,0,1,0));
    log(six(76,src,&x,dst,0,1,0));
    log(six(76,src,&x,p[1],0,1,0x100000000UL));log(x);
    log(call(62,src,0,1));log(call(62,dst,0,1));
    check(call(64,1,a,n*8)==n*8);return 0;
}
