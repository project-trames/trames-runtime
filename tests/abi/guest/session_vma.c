// SPDX-License-Identifier: GPL-3.0-or-later
// Exercise private VMA changes against a second user of exactly the old
// translation. The peer makes no syscall between publishing and observing.
#include "arm_probe.h"
#include "session_spawn.h"

enum { REPLACE, HOLE, RESERVE, BREAK, MOVE, PAGE = 4096 };
static volatile struct {
    char tag[8];
    unsigned mode, peers, rounds;
} config = { {'M','M','r','e','u','s','e','!'}, REPLACE, 1, 128 };
static unsigned char stack[16384] __attribute__((aligned(16)));
static unsigned ready, complete;
static volatile word *page;

static word now(int id) {
    struct duration time = {};
    if (call(113, id, &time, 0)) return 0;
    return time.sec * 1000000000UL + time.sub;
}

static int observe(void) {
    for (unsigned i = 1; i <= config.rounds; ++i) {
        *page = i;
        __atomic_store_n(&ready, i, __ATOMIC_RELEASE);
        while (__atomic_load_n(&complete, __ATOMIC_ACQUIRE) != i) {}
        check(*page == (config.mode == MOVE ? i + 42 : 0));
    }
    return 0;
}

__attribute__((used, noreturn))
void peer(word i) {
    (void)i;
    call(93, observe(), 0, 0);
    __builtin_unreachable();
}

int main(void) {
    check(config.peers == 1 && config.rounds && config.mode <= MOVE);
    long initial = call(214, 0, 0, 0);
    check(initial > 0);
    long base = (initial + PAGE - 1) & -PAGE;
    if (config.mode == BREAK) {
        check(call(214, base + 2 * PAGE, 0, 0) == base + 2 * PAGE);
    } else {
        base = six(222, 0, 3 * PAGE, 3, 0x22, -1, 0);
        check(base > 0);
    }
    long at = base + PAGE;
    page = (void *)at;
    volatile word *adjacent = (void *)base;
    *adjacent = 123;
    long copy = 0;
    if (config.mode == MOVE) {
        copy = six(222, 0, PAGE, 0, 0x22, -1, 0);
        check(copy > 0 && copy != at);
        // Give the source its own mapping, as required by mremap.
        check(six(222, at, PAGE, 3, 0x32, -1, 0) == at);
    }
    long child = spawn(0x111, stack + sizeof stack, 0, 0, 0, 0);
    check(child > 0);
    word wall = now(1), cpu = now(3);
    for (unsigned i = 1; i <= config.rounds; ++i) {
        while (__atomic_load_n(&ready, __ATOMIC_ACQUIRE) != i) {}
        check(*page == i);
        if (config.mode == REPLACE) {
            check(six(222, at, PAGE, 3, 0x100022, -1, 0) == -17);
            check(*page == i);
            check(six(222, at, PAGE, 3, 0x32, -1, 0) == at);
        } else if (config.mode == HOLE) {
            check(!call(226, at, PAGE, 1));
            check(*page == i);
            check(!call(215, at, PAGE, 0));
            check(six(222, at, PAGE, 3, 0x100022, -1, 0) == at);
        } else if (config.mode == RESERVE) {
            check(six(222, at, PAGE, 0, 0x32, -1, 0) == at);
            check(!call(226, at, PAGE, 3));
        } else if (config.mode == BREAK) {
            check(call(214, base + 16, 0, 0) == base + 16);
            check(call(214, base + 2 * PAGE, 0, 0) == base + 2 * PAGE);
        } else {
            check(six(216, at, PAGE, PAGE, 3, copy, 0) == copy);
            volatile word *moved = (void *)copy;
            check(*moved == i);
            *moved += 42;
            check(six(216, copy, PAGE, PAGE, 3, at, 0) == at);
        }
        check(*adjacent == 123 && *page == (config.mode == MOVE ? i + 42 : 0));
        __atomic_store_n(&complete, i, __ATOMIC_RELEASE);
    }
    word result[] = {config.rounds, now(1) - wall, now(3) - cpu};
    check(reap(child));
    if (config.mode == BREAK) check(call(214, initial, 0, 0) == initial);
    else check(!call(215, base, 3 * PAGE, 0));
    check(call(64, 1, result, sizeof result) == sizeof result);
    return 0;
}
