// SPDX-License-Identifier: GPL-3.0-or-later
// Run on native Linux and on either Session architecture. Only the monitor
// measures scheduling. The user program cannot observe private timer tokens.
#include "arm_probe.h"

static int pin(void) {
    static word allowed[128];
    long size = call(123, 0, sizeof allowed, allowed);
    if (size <= 0 || (word)size > sizeof allowed) return 0;
    for (unsigned i = 0; i < sizeof allowed / sizeof *allowed; ++i) {
        if (!allowed[i]) continue;
        allowed[i] &= -allowed[i];
        return !call(122, 0, (i + 1) * sizeof *allowed, allowed);
    }
    return 0;
}

static word monotonic_ns(void) {
    struct duration now;
    if (call(113, 1, &now, 0)) return 0;
    return now.sec * 1000000000UL + now.sub;
}

int main(void) {
    check(pin());
    // One continuous userspace burst without a scheduling syscall.
    word n = 1;
    for (unsigned i = 0; i != 64000000; ++i) {
        n = 3 * n + 1;
        asm volatile("" : "+r"(n));
    }
    check(n == 0x733c576853ede001UL);
    long mapping = six(222, 0, 4096, 3, 0x21, -1, 0);
    check(mapping > 0);
    enum { rounds = 64 };
    struct {
        unsigned phase;
        word elapsed[rounds];
    } *shared = (void *)mapping;
    unsigned *phase = &shared->phase;
    long child = six(220, 17, 0, 0, 0, 0, 0);
    check(child >= 0);
    // Neither participant can use a spare CPU. The runner bounds the
    // experiment, so a lost timer or a starved peer is a test failure.
    for (unsigned i = 0; i < rounds; ++i) {
        unsigned turn = 2 * i + (child == 0);
        while (__atomic_load_n(phase, __ATOMIC_ACQUIRE) != turn) {}
        if (!child) {
            struct duration delay = {0, 2000000};
            word start = monotonic_ns();
            check(start);
            check(!call(101, &delay, 0, 0));
            word end = monotonic_ns();
            check(end >= start && end - start >= (word)delay.sub);
            shared->elapsed[i] = end - start;
        }
        __atomic_store_n(phase, turn + 1, __ATOMIC_RELEASE);
    }
    if (!child) return 0;
    while (__atomic_load_n(phase, __ATOMIC_ACQUIRE) != 2 * rounds) {}
    check(reap(child));
    word size = sizeof shared->elapsed;
    check(call(64, 1, shared->elapsed, size) == (long)size);
    check(!call(215, mapping, 4096, 0));
    return 0;
}
