// SPDX-License-Identifier: GPL-3.0-or-later
// Move the only thread of an mm away from a populated TLB. Change the
// mapping on the other CPU, then migrate back and access the very same VA.
#include "arm_probe.h"
static volatile struct { char tag[8]; unsigned mode; } config =
    { {'M','M','r','e','t','i','r','e'}, 0 };
static int pin(word bit) {
    unsigned cpu = ~0u;
    return !call(122, 0, sizeof bit, &bit) && !call(168, &cpu, 0, 0)
           && cpu < 64 && (1UL << cpu) == bit;
}

int main(void) {
    static word mask[128];
    check(call(123, 0, sizeof mask, mask) > 0 && mask[0]);
    word first = mask[0] & -mask[0], rest = mask[0] ^ first;
    word second = rest ? (rest & -rest) : first;
    // A sparse range straddling the top-level boundary. Removing its last
    // leaves retires entire subordinate tables as well as data translations.
    enum { PAGE = 4096, SIZE = 2 * PAGE };
    long addr = (1L << 40) - PAGE;
    volatile word *a = (void *)addr, *b = (void *)(addr + PAGE);
    check(pin(second));
    check(six(222, addr, SIZE, 3, 0x32, -1, 0) == addr);
    *a = 11;
    *b = 13;
    check(pin(first));
    if (config.mode == 1) {
        check(!call(226, addr, SIZE, 1) && pin(second));
        *b = 17; // SIGSEGV on a formerly writable translation.
        return 101;
    }
    if (config.mode == 2 || config.mode == 3) {
        if (config.mode == 2) check(!call(215, addr, SIZE, 0));
        else check(!call(226, addr, SIZE, 0));
        check(pin(second));
        return *a == 11 ? 102 : 103; // SIGSEGV on the read.
    }
    if (config.mode == 4) {
        int pipe[2];
        check(!call(59, pipe, 0, 0));
        long pid = six(220, 17, 0, 0, 0, 0, 0);
        check(pid >= 0);
        char c = 0;
        if (!pid) {
            closefd(pipe[1]);
            check(call(63, pipe[0], &c, 1) == 1);
            check(*a == 11 && *b == 13);
            *a = 43;
            return 0;
        }
        closefd(pipe[0]);
        // Populate read-only translations on CPU B before A splits COW.
        check(pin(second) && *a == 11 && *b == 13 && pin(first));
        *a = 23;
        *b = 29;
        check(pin(second) && *a == 23 && *b == 29);
        check(call(64, pipe[1], &c, 1) == 1);
        closefd(pipe[1]);
        check(reap(pid) && *a == 23 && *b == 29);
    } else {
        for (unsigned i = 0; i < 64; ++i) {
            check(!call(215, addr, SIZE, 0));
            check(six(222, addr, SIZE, 3, 0x32, -1, 0) == addr);
            check(*a == 0 && *b == 0);
            *a = 31 + i;
            *b = 37 + i;
            check(pin(second) && *a == 31 + i && *b == 37 + i);
            *b = 41 + i;
            check(pin(first) && *b == 41 + i);
        }
    }
    check(!call(215, addr, SIZE, 0));
    return 0;
}
