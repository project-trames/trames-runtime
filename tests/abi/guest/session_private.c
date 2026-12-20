// SPDX-License-Identifier: GPL-3.0-or-later
// A change in VMA permissions or location must preserve the original
// private page identity until an actual write, discard or unmap.
#include "arm_probe.h"

static int exercise(int move) {
    enum { PAGE = 4096, SIZE = 1 << 26 };
    const word old = 1UL << 32, target = 1UL << 34;
    volatile unsigned char *p = (void *)old;
    check(six(222, old, SIZE, 3, 0x32, -1, 0) == (long)old);
    p[0] = 17;
    p[PAGE] = 18;
    p[2 * PAGE] = 19;
    int gate[2];
    check(!call(59, gate, 0, 0));
    long child = six(220, 17, 0, 0, 0, 0, 0);
    check(child >= 0);
    char token = 0;
    if (!child) {
        closefd(gate[1]);
        check(call(63, gate[0], &token, 1) == 1);
        closefd(gate[0]);
        check(p[0] == 17 && p[PAGE] == 18 && p[2 * PAGE] == 19);
        p[2 * PAGE] = 37;
        call(93, 0, 0, 0);
        __builtin_unreachable();
    }
    closefd(gate[0]);
    if (move) {
        check(six(216, old, SIZE, SIZE, 3, target, 0) == (long)target);
        check(six(222, old, SIZE, 3, 0x32, -1, 0) == (long)old);
        check(!p[0] && !p[PAGE]);
        p[0] = 31;
        p = (void *)target;
        check(!call(233, p + PAGE, PAGE, 4));
        check(!p[PAGE]);
    }
    check(!call(226, p, PAGE, 1));
    check(p[0] == 17);
    check(!call(226, p, PAGE, 3));
    p[0] = 29;
    p[PAGE] = 41;
    check(call(64, gate[1], &token, 1) == 1);
    closefd(gate[1]);
    check(reap(child));
    check(p[0] == 29 && p[PAGE] == 41 && p[2 * PAGE] == 19);
    if (move) {
        check(*(volatile unsigned char *)old == 31);
        check(!call(215, old, SIZE, 0));
    }
    check(!call(215, p, SIZE, 0));
    return 0;
}

int main(void) {
    int first = exercise(0);
    return first ? first : exercise(1);
}
