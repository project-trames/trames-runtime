// SPDX-License-Identifier: GPL-3.0-or-later
// Race /proc memory report admission with retirement of tasks sharing one mm.
#include "arm_probe.h"

enum { TASKS = 64, STACK = 16384, ROUNDS = 8 };
static int gate[2];
static char tokens[TASKS];

__attribute__((noinline, noreturn)) static void retire(void) {
    char byte;
    long n = call(63, gate[0], &byte, 1);
    call(93, n != 1, 0, 0);
    __builtin_unreachable();
}

static int report(void) {
    long fd = four(56, -100, "/proc/self/smaps_rollup", 0, 0);
    check(fd >= 0);
    char buf[4096];
    long n = call(63, fd, buf, sizeof buf);
    closefd(fd);
    for (long i = 0; i + 4 <= n; ++i)
        if (buf[i] == 'R' && buf[i+1] == 's' && buf[i+2] == 's' && buf[i+3] == ':')
            return 0;
    check(0);
}

int main(void) {
    long stacks = six(222, 0, TASKS * STACK, 3, 0x22, -1, 0);
    check(stacks > 0);
    check(!call(59, gate, 0, 0));
    for (int pass = 0; pass < ROUNDS; ++pass) {
        long pids[TASKS];
        for (int i = 0; i < TASKS; ++i) {
            long pid = six(220, 0x111, stacks + (i + 1) * STACK, 0, 0, 0, 0);
            if (!pid) retire();
            check(pid > 0);
            pids[i] = pid;
        }
        check(!report());
        for (int i = 0; i < TASKS; i += 8) {
            check(call(64, gate[1], tokens, 8) == 8);
            check(!report());
        }
        for (int i = 0; i < TASKS; ++i) check(reap(pids[i]));
        check(!report());
    }
    closefd(gate[0]);
    closefd(gate[1]);
    check(!call(215, stacks, TASKS * STACK, 0));
    return 0;
}
