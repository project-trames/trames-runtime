// SPDX-License-Identifier: GPL-3.0-or-later
// One Linux binary per ISA for both deployments. For each case the child
// writes six little-endian words to stdout, after the timed section:
// pages, changed pages, fork to first child timestamp, read, write, reread (ns).
#include "arm_probe.h"

enum { PAGE = 4096 };
static word now(void) {
    struct duration t;
    if (call(113, 1, &t, 0)) return 0;
    return t.sec * 1000000000UL + t.sub;
}

static int measure(word pages, word stride) {
    long base = six(222, 0, pages * PAGE, 3, 0x22, -1, 0);
    check(base > 0);
    volatile unsigned char *p = (void *)base;
    for (word i = 0; i < pages; ++i) p[i * PAGE] = 1 + i % 251;
    word start = now();
    long child = six(220, 17, 0, 0, 0, 0, 0);
    check(child >= 0);
    if (!child) {
        word born = now();
        for (word i = 0; i < pages; ++i) check(p[i * PAGE] == 1 + i % 251);
        word read = now();
        for (word i = 0; i < pages; i += stride) p[i * PAGE] = 0;
        word wrote = now();
        for (word i = 0; i < pages; ++i)
            check(p[i * PAGE] == (i % stride ? 1 + i % 251 : 0));
        word end = now();
        check(start && born >= start && read >= born && wrote >= read && end >= wrote);
        word row[] = { pages, pages / stride, born - start, read - born, wrote - read, end - wrote };
        check(call(64, 1, row, sizeof(row)) == sizeof(row));
        return -1;
    }
    check(reap(child));
    for (word i = 0; i < pages; ++i) check(p[i * PAGE] == 1 + i % 251);
    for (word i = 0; i < pages; ++i) p[i * PAGE] = 254;
    for (word i = 0; i < pages; ++i) check(p[i * PAGE] == 254);
    check(!call(215, base, pages * PAGE, 0));
    return 0;
}

int main(void) {
    const word counts[] = {64, 512, 2048};
    for (unsigned i = 0; i < sizeof(counts) / sizeof(counts[0]); i++) {
        for (unsigned dense = 0; dense < 2; dense++) {
            int status = measure(counts[i], dense ? 1 : 64);
            if (status) return status < 0 ? 0 : status;
        }
    }
    return 0;
}
