// SPDX-License-Identifier: GPL-3.0-or-later
// Run the same mapping checks with native, Hosted and inherited Guest rings.
static int ring_mappings(int fd, word tail){
    check(six(222,5UL<<30,4096,3,1,fd,0)==-22);
    check(six(222,0,4096,3,1,fd,0x20000000)==-12);
    check(six(222,0,4096,3,1,fd,0x10000000)==-14);
    check(six(222,0,4096,5,1,fd,0)==-1);
    long a=six(222,0,4096,3,1,fd,0);
    long b=six(222,0,4096,3,2,fd,4096);
    long c=six(222,0,4096,3,1,fd,0x8000000);
    check(a>0 && b>0 && c>0);
    volatile unsigned *pa=(volatile unsigned *)(a+tail);
    volatile unsigned *pb=(volatile unsigned *)(b+tail);
    volatile unsigned *pc=(volatile unsigned *)(c+tail);
    unsigned original=*pa;
    *pa=7;
    check(*pb==7 && *pc==7);
    *pb=8;
    *pa=original;
    check(*pc==original && *pb==8);
    check(!call(233,b,4096,4) && !call(233,c,4096,4));
    int pipe[2];
    check(!call(59,pipe,0,0));
    check(call(64,pipe[1],pb,4)==-14 && call(64,pipe[1],pc,4)==-14);
    check(call(64,pipe[1],pa,4)==4);
    closefd(pipe[0]);closefd(pipe[1]);
    check(!call(215,a,4096,0) && !call(215,b,4096,0) && !call(215,c,4096,0));
    return 0;
}
