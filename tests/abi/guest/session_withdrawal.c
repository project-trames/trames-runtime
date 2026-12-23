// SPDX-License-Identifier: GPL-3.0-or-later
// No syscall between the final old write and checking the new translations.
// CLONE_VM without CLONE_THREAD permits the parent to observe signal deaths.
#include "arm_probe.h"
#include "session_spawn.h"

enum { DISCARD, PROTECT, NONE, UNMAP, OVERLAP, MAX_PEERS = 3 };
enum { BLOCK = 1 << 21, SIZE = 3 * BLOCK, PAGE = 4096 };
static volatile struct {
    char tag[8];
    unsigned mode, peers, rounds;
} config = { {'M','M','a','c','t','i','v','e'}, DISCARD, 1, 128 };
static unsigned char stacks[MAX_PEERS][16384] __attribute__((aligned(16)));
static unsigned cpus[1 + MAX_PEERS];
static unsigned ready[MAX_PEERS], released, applying, applied;
static volatile word *low, *high;
static long base;

static int pin(unsigned i) {
    unsigned cpu = ~0u;
    static word masks[1 + MAX_PEERS][128];
    word *mask = masks[i];
    mask[cpus[i] / 64] = 1UL << (cpus[i] % 64);
    return !call(122, 0, sizeof masks[i], mask) && !call(168, &cpu, 0, 0) && cpu == cpus[i];
}

static void await_turn(unsigned *value, unsigned n) {
    while (__atomic_load_n(value, __ATOMIC_ACQUIRE) != n) {}
}

static void publish(unsigned *value, unsigned n) {
    __atomic_store_n(value, n, __ATOMIC_RELEASE);
}

static int child(word i) {
    check(pin(i + 1));
    for (unsigned n = 1; n <= config.rounds; ++n) {
        // Each peer has its own word in both otherwise empty leaf tables.
        low[i] = n;
        high[i] = n + 42;
        publish(&ready[i], n);
        if (config.mode == OVERLAP && i == 0) {
            await_turn(&applying, n);
            check(!call(233, base, SIZE - PAGE, 4));
            publish(&applied, n);
        }
        await_turn(&released, n);
        if (config.mode == PROTECT) {
            check(low[i] == n);
            high[i] = 17; // Must signal.
            return 201;
        }
        if (config.mode == NONE || config.mode == UNMAP)
            return low[i] == n ? 202 : 203; // Must signal.
        check(!low[i] && !high[i]);
    }
    return 0;
}

__attribute__((used, noreturn))
void peer(word i) {
    call(93, child(i), 0, 0);
    __builtin_unreachable();
}

static word now(int id) {
    struct duration t = {};
    if (call(113, id, &t, 0)) return 0;
    return t.sec * 1000000000UL + t.sub;
}

int main(void) {
    static word mask[128];
    check(config.rounds && config.peers && config.peers <= MAX_PEERS && config.mode <= OVERLAP);
    check(call(123, 0, sizeof mask, mask) > 0);
    for (unsigned i = 0, j = 0; i <= config.peers; ++i) {
        while (j < sizeof mask / sizeof *mask && !mask[j]) ++j;
        check(j < sizeof mask / sizeof *mask);
        cpus[i] = 64 * j + __builtin_ctzl(mask[j]);
        mask[j] &= mask[j] - 1;
    }
    check(pin(0));
    base = six(222, 0, SIZE, 3, 0x22, -1, 0);
    check(base > 0);
    low = (void *)(base + PAGE);
    high = (void *)(base + SIZE - 2 * PAGE);
    long children[MAX_PEERS];
    for (unsigned i = 0; i < config.peers; ++i) {
        children[i] = spawn(0x111, stacks[i] + sizeof stacks[i], 0, 0, 0, i);
        check(children[i] > 0);
    }
    word wall = now(1), cpu = now(3);
    for (unsigned n = 1; n <= config.rounds; ++n) {
        for (unsigned i = 0; i < config.peers; ++i) {
            await_turn(&ready[i], n);
            check(low[i] == n && high[i] == n + 42);
        }
        if (config.mode == DISCARD || config.mode == OVERLAP) {
            if (config.mode == OVERLAP) publish(&applying, n);
            check(!call(233, base + PAGE, SIZE - PAGE, 4));
            if (config.mode == OVERLAP) await_turn(&applied, n);
            for (unsigned i = 0; i < config.peers; ++i)
                check(!low[i] && !high[i]);
        } else if (config.mode == UNMAP) {
            check(!call(215, base, SIZE, 0));
        } else {
            check(!call(226, base, SIZE, config.mode == PROTECT));
        }
        publish(&released, n);
    }
    word result[] = {config.rounds, now(1) - wall, now(3) - cpu};
    for (unsigned i = 0; i < config.peers; ++i) {
        int status = -1;
        check(call(260, children[i], &status, 0) == children[i]);
        if (config.mode == DISCARD || config.mode == OVERLAP) check(status == 0);
        else check((status & 127) == 11);
    }
    if (config.mode != UNMAP) check(!call(215, base, SIZE, 0));
    check(call(64, 1, result, sizeof result) == sizeof result);
    return 0;
}
