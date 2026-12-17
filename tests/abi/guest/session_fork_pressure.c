// SPDX-License-Identifier: GPL-3.0-or-later
// A reserved mapping does not consume its length in metadata. Grow the
// resident set until a private child can no longer be constructed, then
// release the pages and retry in the original process. Run with 128 MiB.
#include "arm_probe.h"

static int parent_tid = -1, pidfd = -1;
static word args[11];

static long spawn(int modern) {
    if (!modern) return six(220, 17, 0, 0, 0, 0, 0);
    args[0] = 0x100000 | 0x1000; // CLONE_PARENT_SETTID | CLONE_PIDFD
    args[1] = (word)&pidfd;
    args[3] = (word)&parent_tid;
    args[4] = 17;
    return call(435, args, sizeof args, 0);
}

int main(void) {
    const long limit = 128L << 20;
    long base = six(222, 0, limit, 3, 0x22, -1, 0);
    check(base > 0);
    volatile unsigned char *p = (void *)base;
    long used = 0;
    for (;;) {
        long child = spawn(0);
        if (!child) {
            if (used) p[0] = 0;
            return 0;
        }
        if (child < 0) {
            check(child == -12 && used > 0);
            break;
        }
        check(reap(child));
        if (used) check(p[0] == 1);
        check(used < limit);
        long end = used + (4L << 20);
        for (; used < end; used += 4096) p[used] = (used / 4096) % 251 + 1;
    }
    for (int i = 0; i < 4; ++i) {
        long child = spawn(i & 1);
        if (!child) return 1;
        check(child == -12);
        check(parent_tid == -1 && pidfd == -1);
        check(call(260, -1, 0, 1) == -10); // no unreaped or runnable child
    }
    for (long n = 0; n < used; n += 4096) check(p[n] == (n / 4096) % 251 + 1);
    p[0] = 42;
    check(!call(215, base + 4096, limit - 4096, 0));
    for (int i = 0; i < 2; ++i) {
        long child = spawn(i);
        if (!child) {
            check(p[0] == 42);
            p[0] = 99;
            return 0;
        }
        check(reap(child) && p[0] == 42);
        if (i) {
            check(parent_tid == child && pidfd >= 0);
            closefd(pidfd);
        }
    }
    check(!call(215, base, 4096, 0));
    return 0;
}
