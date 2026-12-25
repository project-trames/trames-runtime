// SPDX-License-Identifier: GPL-3.0-or-later
// Identical loads and stores on a native Linux VM and either Session ISA.
#include "arm_probe.h"

enum { P = 4096, COUNT = 577, SIZE = COUNT * P };
typedef volatile unsigned char *view;
struct msg {
    void *name;
    word size;
    struct vector *iov;
    word n;
    void *control;
    word capacity;
    unsigned flags;
};
struct rights { word len; int level, type, fd; };
#define resize(fd,n) call(46,fd,n,0)
#define punch(fd,off,len) four(47,fd,3,off,len)
#define seal(fd,bits) call(25,fd,1033,bits)

static int peers(int fd, view shared) {
    int pair[2];
    check(!four(199,1,1,0,pair));
    char byte = 's';
    struct vector io = { &byte, 1 };
    struct rights rights = { 20, 1, 1, fd };
    struct msg msg = { 0, 0, &io, 1, &rights, sizeof rights, 0 };
    long child = six(220,17,0,0,0,0,0);
    check(child >= 0);
    if (!child) {
        closefd(pair[0]);
        closefd(fd);
        rights.fd = -1;
        check(call(212,pair[1],&msg,0x40000000) == 1);
        check(rights.fd >= 0 && call(25,rights.fd,1,0) == 1);
        view other = (view)six(222,0,SIZE,3,1,rights.fd,0);
        check((long)other > 0);
        closefd(rights.fd);
        for (int i=1; i<COUNT; i+=2) {
            other[i*P] = 32;
            check(shared[i*P] == 32);
        }
        check(!call(227,other+P,3*P,4));
        closefd(pair[1]);
        return -1;
    }
    closefd(pair[1]);
    check(call(211,pair[0],&msg,0) == 1);
    for (int i=0; i<COUNT; i+=2) shared[i*P] = 31;
    check(reap(child));
    closefd(pair[0]);
    for (int i=0; i<COUNT; i++) check(shared[i*P] == 31+(i&1));
    return 0;
}

// Concurrent faults only touch the part that stays below EOF. Check the
// state after both operations, never which side won a racing store.
static int concurrent_discard(void) {
    enum { N = 64 * P, rounds = 24 };
    int go[2], ack[2];
    long fd = call(279,"discard-race",0,0);
    check(fd >= 0 && !resize(fd,N));
    check(!call(59,go,0,0) && !call(59,ack,0,0));
    long child = six(220,17,0,0,0,0,0);
    check(child >= 0);
    unsigned char byte = 0;
    if (!child) {
        closefd(go[1]);
        closefd(ack[0]);
        view q = (view)six(222,0,N,3,1,fd,0);
        check((long)q > 0);
        for (int r=1; r<=rounds; r++) {
            check(!call(233,q,16*P,4));
            check(call(63,go[0],&byte,1) == 1);
            for (int i=0; i<16; i++) q[i*P] = 77;
            check(call(64,ack[1],&byte,1) == 1);
            // Copy into two pages which were just removed, then check the
            // file write, an untouched regrown page, and the reverse alias.
            check(call(63,go[0],q+32*P-1,2) == 2);
            check(q[32*P-1] == r && q[32*P] == r+1);
            check(q[15*P] == r && !q[63*P]);
            q[63*P] = r+2;
            check(call(64,ack[1],&byte,1) == 1);
        }
        check(!call(215,q,N,0));
        closefd(go[0]);
        closefd(ack[1]);
        closefd(fd);
        return -1;
    }
    closefd(go[0]);
    closefd(ack[1]);
    for (int r=1; r<=rounds; r++) {
        unsigned char pair[2] = { r, r+1 };
        check(call(64,go[1],&byte,1) == 1);
        if (r&1) {
            check(!punch(fd,0,N));
        } else {
            check(!resize(fd,16*P) && !resize(fd,N));
        }
        check(call(63,ack[0],&byte,1) == 1);
        check(four(68,fd,pair,1,15*P) == 1);
        check(call(64,go[1],pair,2) == 2);
        check(call(63,ack[0],&byte,1) == 1);
        check(four(67,fd,pair,2,32*P-1) == 2 && pair[0] == r && pair[1] == r+1);
        check(four(67,fd,&byte,1,63*P) == 1 && byte == r+2);
    }
    check(reap(child));
    closefd(go[1]);
    closefd(ack[0]);
    closefd(fd);
    return 0;
}

// SHM_STAT and SHM_STAT_ANY enumerate namespace indices, while IPC_STAT
// takes the returned ID. A fresh namespace need not have a segment at 1.
static int stat_segment(void) {
    long id = call(194, 0, 2*P, 0600);
    check(id >= 0);
    word info[9], buf[14];
    long last = call(195, 0, 14, info);
    long index = 0;
    while (index <= last && call(195, index, 15, buf) != id) ++index;
    int valid = index <= last && call(195, index, 13, buf) == id &&
                buf[6] == 2*P && call(195, id, 2, buf) == 0 && buf[6] == 2*P;
    check(!call(195, id, 0, 0));
    check(valid);
    return 0;
}

int main(void) {
    int stat = stat_segment();
    if (stat) return stat;
    int race = concurrent_discard();
    if (race) return race < 0 ? 0 : race;
    long fd = call(279,"shared-ranges",2,0);
    check(fd >= 0 && !resize(fd,SIZE));
    view a = (view)six(222,0,SIZE,3,1,fd,0);
    view b = (view)six(222,0,SIZE-P,3,1,fd,P);
    view c = (view)six(222,0,SIZE,3,2,fd,0);
    check((long)a > 0 && (long)b > 0 && (long)c > 0);
    for (int i=0; i<COUNT; i++) a[i*P] = 5;
    for (int i=1; i<COUNT; i++) check(b[(i-1)*P] == 5);
    c[64*P] = 93;
    int result = peers(fd,a);
    if (result) return result < 0 ? 0 : result;
    check(c[64*P] == 93);
    // Both edges stay allocated. An existing private copy survives a punch.
    a[63*P+6]=74; a[63*P+7]=75; a[66*P+6]=76; a[66*P+7]=77;
    check(call(62,fd,37,0) == 37);
    check(!punch(fd,63*P+7,3*P));
    check(call(62,fd,0,1) == 37 && call(62,fd,0,2) == SIZE);
    check(a[63*P+6]==74 && a[63*P+7]==0 && b[65*P+6]==0 && b[65*P+7]==77);
    check(a[64*P]==0 && b[64*P]==0 && c[64*P]==93 && c[65*P]==0);
    b[63*P] = 17;
    check(a[64*P]==17 && c[64*P]==93);
    check(!call(233,c+64*P,P,4) && c[64*P]==17);
    check(!call(226,a+64*P,P,1) && !call(226,a+64*P,P,3));
    a[64*P]=72;
    check(b[63*P]==72);
    // Move a subrange across two file windows with nonzero file offset.
    view target = (view)six(222,0,19*P,0,0x22,-1,0);
    check((long)target > 0);
    check(six(216,b+55*P,19*P,19*P,3,target,0) == (long)target);
    check(target[8*P] == 72);
    target[9*P]=73;
    check(a[65*P]==73);
    c[65*P] = 45;
    check(!resize(fd,64*P+1) && !resize(fd,SIZE));
    check(target[8*P]==72 && target[9*P]==0 && c[65*P]==0);
    check(!call(215,target,19*P,0) && !call(215,b,SIZE-P,0));
    check(!seal(fd,6) && !punch(fd,0,2*SIZE));
    check(!a[0] && !a[64*P] && !a[SIZE-P]);
    check(seal(fd,8) == -16 && !seal(fd,16));
    a[64*P]=101;
    check(punch(fd,64*P,P) == -1 && a[64*P]==101);
    check(!call(215,a,SIZE,0) && !call(215,c,SIZE,0));
    check(!seal(fd,8) && punch(fd,0,P)==-1);
    closefd(fd);
    return 0;
}
