// SPDX-License-Identifier: GPL-3.0-or-later
// A -> B -> A over one Linux futex. Run the same ELF natively or under
// Session. No monitor service is involved in a turn or a user clock read.
#include "arm_probe.h"
#include "session_spawn.h"

// Keep the first two values compatible with saved MMswitch configurations.
enum {
    LOCAL, FORK, MAPPED_PRIVATE, MAPPED_SHARED, CLONE_SAME_MM, CLONE_NEW_MM,
    ANON_PRIVATE, ANON_SHARED
};
static volatile struct {
    char tag[8];
    unsigned rounds, other_cpu, mode, pages;
} config = { {'M','M','s','w','i','t','c','h'}, 256, 0, 0, 0 };

static unsigned char stack[16384] __attribute__((aligned(16)));
static int joined = 1;
static word first, second;
struct state {
    int turn;
    word elapsed, cpu[2], waits[2], wakes[2];
};
static struct state local, *s;
static int op;

static void require(int ok, int line) {
    if (!ok) {
        call(94, line, 0, 0);
        __builtin_unreachable();
    }
}
#define must(ok) require((ok), __LINE__)
static word clock_ns(int id) {
    struct duration t;
    must(!call(113, id, &t, 0));
    return t.sec * 1000000000UL + t.sub;
}
static void pin(word bit) {
    must(!call(122, 0, sizeof bit, &bit));
    word cpu = ~0UL;
    must(!call(168, &cpu, 0, 0));
    must((unsigned)cpu < 64 && (1UL << (unsigned)cpu) == bit);
}
static void wait_for(int expected, int lane) {
    for (;;) {
        int current = __atomic_load_n(&s->turn, __ATOMIC_ACQUIRE);
        if (current == expected) return;
        must(current == expected-1);
        long rc = six(98, &s->turn, op, current, 0, 0, 0);
        must(rc == 0 || rc == -11 || rc == -4);
        s->waits[lane] += rc == 0;
    }
}
static void give(int next, int lane) {
    __atomic_store_n(&s->turn, next, __ATOMIC_RELEASE);
    long n = call(98, &s->turn, op + 1, 1);
    must(n == 0 || n == 1);
    s->wakes[lane] += n;
}
__attribute__((used,noreturn))
void peer(word unused) {
    (void)unused;
    pin(config.other_cpu ? second : first);
    give(1, 1);
    word before = clock_ns(3);
    for (unsigned i = 1; i <= config.rounds; ++i) {
        wait_for(2 * i, 1);
        give(2 * i + 1, 1);
    }
    s->cpu[1] = clock_ns(3) - before;
    call(93, 0, 0, 0);
    __builtin_unreachable();
}

int main(void) {
    word allowed[16] = {};
    check(call(123, 0, sizeof allowed, allowed) > 0);
    first = allowed[0] & -allowed[0];
    word rest = allowed[0] & ~first;
    second = rest & -rest;
    check(first && (!config.other_cpu || second));
    pin(first);
    // Footprint is independent of the number of turns. Dirty the optional
    // shared working set before the timed section and verify it afterward.
    word size = config.pages * 4096UL;
    volatile unsigned char *set = 0;
    if (size) {
        long p = six(222, 0, size, 3, 0x21, -1, 0);
        check(p > 0);
        set = (void *)p;
        for (unsigned i = 0; i < config.pages; i++) set[i * 4096UL] = i + 1;
    }
    // Vary the storage and key independently. Then keep the shared word,
    // kernel futex operation, child stack and exit signal identical across
    // the two process controls. Only CLONE_VM differs between those two.
    unsigned mode = config.mode;
    check(mode <= ANON_SHARED);
    op = (mode == LOCAL || mode == MAPPED_PRIVATE || mode == ANON_PRIVATE) ? 128 : 0;
    if (mode == LOCAL) {
        s = &local;
    } else {
        // Same size and placement request, MAP_PRIVATE vs MAP_SHARED.
        word flags = (mode == ANON_PRIVATE || mode == ANON_SHARED) ? 0x22 : 0x21;
        long p = six(222, 0, 4096, 3, flags, -1, 0);
        check(p > 0);
        s = (void *)p;
    }
    long pid;
    if (mode == FORK) {
        pid = six(220, 17, 0, 0, 0, 0, 0);
        if (!pid) peer(0);
    } else if (mode == CLONE_SAME_MM || mode == CLONE_NEW_MM) {
        word flags = 17 | (mode == CLONE_SAME_MM ? 0x100 : 0);
        pid = spawn(flags, stack + sizeof stack, 0, 0, 0, 0);
    } else {
        pid = spawn(0x210f00, stack + sizeof stack, 0, 0, &joined, 0);
    }
    check(pid > 0);
    wait_for(1, 0);
    word before = clock_ns(3);
    word start = clock_ns(1);
    for (unsigned i = 1; i <= config.rounds; ++i) {
        give(2 * i, 0);
        wait_for(2 * i + 1, 0);
    }
    s->elapsed = clock_ns(1) - start;
    s->cpu[0] = clock_ns(3) - before;
    if (mode == FORK || mode == CLONE_SAME_MM || mode == CLONE_NEW_MM) {
        check(reap(pid));
    } else {
        while (__atomic_load_n(&joined, __ATOMIC_ACQUIRE)) {
            long rc = six(98, &joined, 0, 1, 0, 0, 0);
            check(rc == 0 || rc == -11 || rc == -4);
        }
    }
    check(s->elapsed > 0 && s->turn == (int)(2 * config.rounds + 1));
    for (unsigned i = 0; i < config.pages; i++)
        check(set[i * 4096UL] == (unsigned char)(i + 1));
    const word report[] = {
        2 * config.rounds, s->elapsed, s->cpu[0], s->cpu[1],
        s->waits[0], s->waits[1], s->wakes[0], s->wakes[1],
    };
    check(call(64, 1, report, sizeof report) == sizeof report);
    return 0;
}
