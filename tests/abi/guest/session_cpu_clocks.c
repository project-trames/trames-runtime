// SPDX-License-Identifier: GPL-3.0-or-later
// The second CPU must already be executing uninterrupted user code before
// the first arms a process CPU clock. Do not add a syscall to its busy loop.
#include "arm_probe.h"
#include "session_spawn.h"

static volatile struct {
    char tag[8];
    unsigned kind;
} config = { {'C','p','u','C','l','o','c','k'}, 0 };
enum { RELATIVE, ABSOLUTE, VIRTUAL, PROF, POSIX, LIMIT };
static unsigned char stack[16384] __attribute__((aligned(16)));
static int started, finished, joined = 1;

__attribute__((used,noreturn))
void peer(word mask) {
    if (call(122, 0, sizeof mask, &mask))
        call(94, __LINE__, 0, 0);
    __atomic_store_n(&started, 1, __ATOMIC_RELEASE);
    while (!__atomic_load_n(&finished, __ATOMIC_ACQUIRE)) {}
    call(93, 0, 0, 0);
    __builtin_unreachable();
}

static word cpu_ns(void) {
    struct duration t;
    if (call(113, 2, &t, 0))
        call(94, __LINE__, 0, 0);
    return (word)t.sec * 1000000000 + t.sub;
}

int main(void) {
    word allowed[16] = {};
    check(call(123, 0, sizeof allowed, allowed) > 0);
    word first = allowed[0] & -allowed[0];
    word rest = allowed[0] & ~first;
    word second = rest & -rest;
    check(first && second && !call(122, 0, sizeof first, &first));

    unsigned kind = config.kind;
    check(kind <= LIMIT);
    unsigned signal = kind == VIRTUAL ? 26 : kind == PROF ? 27 : kind == LIMIT ? 24 : 14;
    word mask = 1UL << (signal - 1);
    check(!four(135, 0, &mask, 0, sizeof mask));
    int timer = -1;
    if (kind == POSIX)
        check(!call(107, 2, 0, &timer));

    check(spawn(0x210f00, stack + sizeof stack, 0, 0, &joined, second) > 0);
    while (!__atomic_load_n(&started, __ATOMIC_ACQUIRE))
        check(!later());
    check(!later());
    word before = cpu_ns();
    word delay = 30000000;
    word target = before + delay;
    if (kind <= ABSOLUTE) {
        word n = kind == RELATIVE ? delay : target;
        struct duration duration = {n / 1000000000, n % 1000000000};
        check(!four(115, 2, kind == ABSOLUTE, &duration, 0));
    } else {
        struct duration spec[2] = {{0, 0}, {0, delay}};
        if (kind == POSIX) {
            check(!four(110, timer, 0, spec, 0));
        } else if (kind == LIMIT) {
            word limits[] = {before / 1000000000 + 1, ~0UL};
            target = limits[0] * 1000000000;
            check(!four(261, 0, 0, limits, 0));
        } else {
            spec[1].sub /= 1000;
            check(!call(103, kind == VIRTUAL ? 1 : 2, spec, 0));
        }
        check(four(137, &mask, 0, 0, sizeof mask) == signal);
        if (kind == POSIX)
            check(!call(111, timer, 0, 0));
    }
    word after = cpu_ns();
    __atomic_store_n(&finished, 1, __ATOMIC_RELEASE);
    while (__atomic_load_n(&joined, __ATOMIC_ACQUIRE)) {
        long rc = six(98, &joined, 0, 1, 0, 0, 0);
        check(rc == 0 || rc == -11 || rc == -4);
    }
    check(after >= target);
    word report[] = {kind, before, target, after};
    check(call(64, 1, report, sizeof report) == sizeof report);
    return 0;
}
