// SPDX-License-Identifier: GPL-3.0-or-later
// A real blocking listener inherited by a child. No device-specific guest ABI.
#include "arm_probe.h"
struct address { unsigned short family, port; unsigned char ip[12]; };
#define get(s,p,n) call(63,s,p,n)
#define put(s,p,n) call(64,s,p,n)
#define accept(s) call(202,s,0,0)
#define finish(s) call(210,s,1,0)

static int serve(int listener) {
    unsigned char byte;
    for (int round=0; round<4; ++round) {
        int clients[8];
        for (int i=0; i<8; ++i) {
            struct address addr;
            int n=sizeof(addr);
            int fd=call(202,listener,&addr,&n);
            check(fd>=0 && n==16 && addr.family==2 && addr.port && addr.ip[0]==127 && addr.ip[3]==1);
            clients[i]=fd;
        }
        for (int i=7; i>=0; --i) {
            int fd=clients[i];
            check(get(fd,&byte,1)==1 && !get(fd,&byte,1));
            check(put(fd,&byte,1)==1);
            closefd(fd);
        }
    }

    // Odd lengths cross both ring boundaries. Wait for a trailing byte
    // after local SHUT_WR to check that the read half is still live.
    static unsigned char block[32771];
    int fd=accept(listener);
    check(fd>=0 && !later());
    for (int i=0; i<160; ++i) {
        unsigned n=0;
        while (n<sizeof(block)) {
            long k=get(fd,block+n,sizeof(block)-n);
            check(k>0);
            n+=k;
        }
        for (unsigned j=0; j<n; ++j) check(block[j]==(unsigned char)(i+j));
    }
    for (int i=0; i<160; ++i) {
        for (unsigned j=0; j<sizeof(block); ++j) block[j]=(unsigned char)(i^j);
        unsigned n=0;
        while (n<sizeof(block)) {
            long k=put(fd,block+n,sizeof(block)-n);
            check(k>0);
            n+=k;
        }
    }
    check(!finish(fd) && get(fd,&byte,1)==1 && byte=='!' && !get(fd,&byte,1));
    closefd(fd);

    fd=accept(listener);
    check(fd>=0 && put(fd,"!",1)==1 && get(fd,&byte,1)==-104);
    closefd(fd);
    fd=accept(listener);
    int linger[]={1,0};
    check(fd>=0 && !six(208,fd,1,13,linger,8,0));
    closefd(fd);

    fd=accept(listener);
    check(fd>=0 && get(fd,&byte,1)==1 && byte=='?' && !get(fd,&byte,1));
    check(put(fd,".",1)==1);
    closefd(fd);
    return 0;
}
int main(void) {
    // A forwarded service can outlive the boot console page. Include a
    // vectored short write, then continue the same data on stderr.
    static unsigned char log[6000];
    for (unsigned i=0;i<sizeof(log);i++) log[i]=(unsigned char)i;
    struct vector parts[]={{log,3000},{log+3000,3000}};
    check(call(66,1,parts,2)==4092 && put(2,log+4092,sizeof(log)-4092)==1908);
    struct address addr={2,0x901f,{127,0,0,1}};
    int listener=call(198,2,1,6);
    check(listener>=0 && !call(200,listener,&addr,16) && !call(201,listener,9,0));
    long child=call(220,17,0,0);
    check(child>=0);
    if (!child) return serve(listener);
    closefd(listener);
    check(reap(child));
    return 0;
}
