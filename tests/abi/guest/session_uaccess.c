// SPDX-License-Identifier: GPL-3.0-or-later
// The same freestanding ELF runs on Linux and both Session ABIs.
// All descriptors are in-memory. Failed copies must not consume pipe data
// or repeat a completed file prefix. No pointer outlives its mapping here.
#include "arm_probe.h"

enum { PAGE = 4096, RW = 3, PRIVATE = 0x22, FIXED = 0x10, BAD = -14 };

int main(void) {
    long mapping = six(222, 0, 4 * PAGE, RW, PRIVATE, -1, 0);
    check(mapping > 0);
    unsigned char *base = (void *)mapping, *edge = base + PAGE;
    unsigned char *next = base + 2 * PAGE;
    int fds[2] = {-1, -1};
    check(call(59, fds, NB, 0) == 0);

    // Each width starts on a new mapping. Fault on the user operand in
    // both directions, then try the same PC on a forbidden page. A failed
    // pipe read keeps the bytes available for a subsequent valid read.
    unsigned char *cold = next + PAGE;
    for (int width = 1; width <= 8; width *= 2) {
        check(six(222, cold, PAGE, RW, PRIVATE | FIXED, -1, 0) == (long)cold);
        check(call(64, fds[1], cold, width) == width);
        check(call(63, fds[0], base, width) == width);
        for (int i = 0; i < width; ++i) check(base[i] == 0);
        check(six(222, cold, PAGE, RW, PRIVATE | FIXED, -1, 0) == (long)cold);
        check(call(64, fds[1], "abcdefgh", width) == width);
        check(call(63, fds[0], cold, width) == width);
        for (int i = 0; i < width; ++i) check(cold[i] == 'a' + i);
        check(call(226, cold, PAGE, 0) == 0);
        check(call(64, fds[1], cold, width) == BAD);
        check(call(64, fds[1], "ABCDEFGH", width) == width);
        check(call(63, fds[0], cold, width) == BAD);
        check(call(63, fds[0], base, width) == width);
        for (int i = 0; i < width; ++i) check(base[i] == 'A' + i);
        check(call(226, cold, PAGE, RW) == 0);
    }

    // Cold store, misaligned copy, word-sized body and every byte tail.
    for (int tail = 0; tail < 8; ++tail) {
        int len = 17 + tail;
        unsigned char *p = edge - 9;
        check(call(64, fds[1], "0123456789abcdefghijklmn", len) == len);
        check(call(63, fds[0], p, len) == len);
        for (int i = 0; i < len; ++i) check(p[i] == "0123456789abcdefghijklmn"[i]);
        check(call(64, fds[1], p, len) == len);
        check(call(63, fds[0], next + 3, len) == len);
        for (int i = 0; i < len; ++i) check(next[3+i] == p[i]);
    }

    // Exercise pointer arguments with a kernel-owned output structure.
    check(call(226, edge, PAGE, 1) == 0);
    check(call(113, 1, edge - 7, 0) == BAD);
    check(call(160, edge, 0, 0) == BAD);
    check(call(64, fds[1], "keep", 4) == 4);
    check(call(63, fds[0], edge, 4) == BAD);
    check(call(226, edge, PAGE, RW) == 0);
    check(call(63, fds[0], edge, 4) == 4);
    check(edge[0] == 'k' && edge[3] == 'p');
    check(call(63, fds[0], edge, 1) == -11);
    check(call(113, 1, edge - 7, 0) == 0);
    check(call(160, next - 15, 0, 0) == 0);
    check(next[-15] == 'L');

    // Nested vector pointers cross a page. An invalid second vector
    // commits the first exactly once, with the corresponding file offset.
    long fd = call(279, "user-copy", 1, 0);
    check(fd >= 0);
    struct vector *v = (void *)(next + PAGE - 8);
    v[0] = (struct vector){base, 4};
    v[1] = (struct vector){edge, 4};
    base[0] = 'a'; base[1] = 'b'; base[2] = 'c'; base[3] = 'd';
    check(call(226, edge, PAGE, 0) == 0);
    check(call(64, fds[1], edge, 4) == BAD);
    check(call(63, fds[0], base + 32, 4) == -11);
    check(call(66, fd, v, 2) == 4);
    check(call(62, fd, 0, 1) == 4);
    check(call(64, fd, "efgh", 4) == 4);
    check(call(62, fd, 0, 0) == 0);
    base[0] = '?';
    check(call(65, fd, v, 2) == 4);
    check(base[0] == 'a' && base[3] == 'd');
    check(call(62, fd, 0, 1) == 4);
    check(call(215, edge, PAGE, 0) == 0);
    check(call(63, fd, edge, 4) == BAD);
    check(call(62, fd, 0, 1) == 4);
    check(six(222, edge, PAGE, RW, PRIVATE | FIXED, -1, 0) == (long)edge);
    check(call(63, fd, edge, 4) == 4);
    check(edge[0] == 'e' && edge[3] == 'h' && edge[4] == 0);
    // Linux still rejects an address above user space at count zero.
    // An unmapped address *inside* user space needs no page access.
    check(call(64, fds[1], (word)-1, 0) == BAD);
    check(call(64, fds[1], 0, 0) == 0);

    // A kernel store into a forked page must not change the parent.
    long child = six(220, 17, 0, 0, 0, 0, 0);
    if (child == 0) {
        check(four(67, fd, edge, 4, 0) == 4);
        check(edge[0] == 'a' && edge[3] == 'd');
        return 0;
    }
    check(reap(child));
    check(edge[0] == 'e' && edge[3] == 'h');
    // An unaligned span starts in a resident page. The next two pages
    // are untouched and the last has a sentinel. Exercise suffix recovery
    // and full-length copyout with every user alignment.
    for (int off = 1; off <= 8; ++off) {
        check(six(222, base, PAGE * 4, RW, PRIVATE | FIXED, -1, 0) == (long)base);
        int length = PAGE * 3 + 9 - off;
        base[off] = 'Q';
        base[3 * PAGE + 8] = 'Z';
        check(call(62, fd, 0, 0) == 0);
        check(call(64, fd, base + off, length) == length);
        check(six(222, base, PAGE * 4, RW, PRIVATE | FIXED, -1, 0) == (long)base);
        check(four(67, fd, base + off, length, 0) == length);
        check(base[off] == 'Q' && base[3 * PAGE + 8] == 'Z');
        for (int i = off + 1; i < PAGE * 3 + 8; ++i) check(base[i] == 0);
    }
    closefd(fd);
    closefd(fds[0]);
    closefd(fds[1]);
    check(call(215, base, 4 * PAGE, 0) == 0);
    return 0;
}
