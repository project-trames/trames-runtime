// SPDX-License-Identifier: GPL-3.0-or-later
// Every pass touches the same leaves, including both sides of 2 MiB.
#include "arm_probe.h"
enum { PAGE = 4096, N = 513, SIZE = N * PAGE };
int main(int argc, char **argv) {
    check(argc == 2);
    int lifecycle = argv[1][0] == 'L';
    int passes = argv[1][1] - '0';
    long fd = call(279, "mm-alias", 1, 0);
    check(fd >= 0 && !call(46, fd, SIZE, 0));
    long a = six(222, 0, SIZE, 3, 1, fd, 0);
    long b = six(222, 0, SIZE - PAGE, 3, 1, fd, PAGE);
    long c = six(222, 0, SIZE, 3, 2, fd, 0);
    check(a > 0 && b > 0 && c > 0);
    volatile unsigned char *p = (void *)a, *q = (void *)b, *r = (void *)c;
    for (int pass = 0; pass < passes; ++pass) {
        if (pass && argv[1][0] == 'G') check(!call(46, fd, SIZE + pass * PAGE, 0));
        for (int n = 0; n < N; n++) {
            int i = (n * 101 + 512) % N;
            unsigned char v = (unsigned char)(1 + i % 241);
            p[i * PAGE] = v;
            if (i) {
                check(q[(i-1) * PAGE] == v);
                q[(i-1) * PAGE + 17] = v + 1;
                check(p[i * PAGE + 17] == v + 1);
            }
        }
    }
    if (argv[1][0] == 'T') {
        // No intervening fault may be needed for EOF withdrawal to
        // discover a moved or resized private copy.
        r[PAGE] = 83;
        r[SIZE-PAGE] = 87;
        long at = six(222,0,SIZE,3,0x22,-1,0);
        check(at > 0);
        check(six(216,c+PAGE,SIZE-PAGE,SIZE-PAGE,3,at,0) == at);
        check(!call(46,fd,SIZE-PAGE,0) && !call(46,fd,SIZE,0));
        check(*(volatile char *)at == 83);
        check(!*(volatile char *)(at+SIZE-2*PAGE));
        // Aliasing with old_size=0 keeps file offsets. Replace the
        // writer before msync, including the final nonaligned leaf.
        long d = six(216,a+PAGE,0,SIZE-PAGE,1,0,0);
        check(d > 0 && *(volatile unsigned char *)d == p[PAGE]);
        p[SIZE-PAGE] = 19;
        check(!call(226,a,SIZE,1));
        check(*(volatile unsigned char *)(d+SIZE-2*PAGE) == 19);
        *(volatile unsigned char *)(d+SIZE-2*PAGE) = 113;
        long next = call(279,"replacement",1,0);
        check(next >= 0 && !call(46,next,SIZE,0));
        check(six(222,d,SIZE-PAGE,3,0x11,next,PAGE) == d);
        check(!*(volatile unsigned char *)(d+SIZE-2*PAGE));
        *(volatile unsigned char *)(d+SIZE-2*PAGE) = 97;
        check(!call(215,d,SIZE-PAGE,0));
        unsigned char byte;
        check(four(67,fd,&byte,1,SIZE-PAGE) == 1 && byte == 113);
        check(four(67,next,&byte,1,SIZE-PAGE) == 1 && byte == 97);
        closefd(next);
        return 0;
    }
    if (!lifecycle) return 0;
    check(!call(227, a, SIZE, 4));
    unsigned char byte;
    check(four(67, fd, &byte, 1, SIZE - PAGE + 17) == 1 && byte == p[SIZE - PAGE + 17]);
    r[0] = 78;
    r[SIZE - PAGE] = 99;
    check(p[0] == 1 && p[SIZE - PAGE] != 99);
    long child = six(220, 17, 0, 0, 0, 0, 0);
    check(child >= 0);
    if (!child) {
        check(r[0] == 78 && r[SIZE - PAGE] == 99);
        r[0] = 77;
        q[0] = 76;
        return 0;
    }
    check(reap(child));
    check(r[0] == 78 && p[PAGE] == 76);
    check(!call(46, fd, SIZE - PAGE, 0));
    check(r[0] == 78 && p[PAGE] == 76);
    check(!call(46, fd, SIZE, 0));
    check(!r[SIZE - PAGE] && !p[SIZE - PAGE] && !q[SIZE - 2*PAGE]);
    p[SIZE - PAGE] = 91;
    check(!call(215, b, SIZE - PAGE, 0));
    check(!call(215, a, SIZE, 0));
    check(six(222, a, SIZE, 3, 0x32, -1, 0) == a);
    p[SIZE - PAGE] = 13;
    check(four(67, fd, &byte, 1, SIZE - PAGE) == 1 && byte == 91);
    closefd(fd);
    return 0;
}
