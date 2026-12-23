// SPDX-License-Identifier: GPL-3.0-or-later
// The same syscall-only image runs on Linux and the two Session ABIs.
// No wall-clock delays. Each assertion is after a kernel return or a
// release/acquire handoff from the thread that changed the eligible CPUs.
#include "arm_probe.h"
#include "session_spawn.h"

enum { rounds = 48, private = 128 };
struct mask { word bits[16]; };
static unsigned char stack[16384] __attribute__((aligned(16)));
static int joined = 1, ready, command, sleeping, moved;
static unsigned cpus[4], count;

static void require(int ok, int line) {
    if (!ok) {
        call(94, line, 0, 0);
        __builtin_unreachable();
    }
}
#define must(ok) require((ok), __LINE__)

static void pin(long tid, unsigned cpu) {
    struct mask selected = {0};
    selected.bits[cpu / 64] = 1ul << (cpu % 64);
    must(!call(122, tid, sizeof selected, &selected));
}

static void verify_cpu(unsigned expected) {
    unsigned actual = ~0u;
    struct mask allowed = {0};
    must(!call(168, &actual, 0, 0));
    must(actual == expected);
    must(call(123, 0, sizeof allowed, &allowed) > 0);
    for (unsigned i = 0; i < sizeof allowed / sizeof(word); ++i) {
        word bit = i == expected / 64 ? 1ul << (expected % 64) : 0;
        must(allowed.bits[i] == bit);
    }
}

static unsigned destination(int step) {
    if (step % 3 == 2) return cpus[1];
    unsigned index = step / 3 % (count - 1);
    return cpus[index ? index + 1 : 0];
}

__attribute__((used,noreturn))
void peer(word unused) {
    (void)unused;
    for (int i = 1; i <= rounds; ++i) {
        // Start on a different CPU for remote interruption, and on
        // the parent's CPU for the runnable-queue handoff.
        unsigned from = cpus[i % 3 == 2 ? 0 : 1];
        pin(0, from);
        verify_cpu(from);
        __atomic_store_n(&ready, i, __ATOMIC_RELEASE);
        must(call(98, &ready, private | 1, 1) >= 0);
        if (i % 3 == 1) {
            // The parent must actually find and requeue this waiter.
            must(!call(98, &sleeping, private, 0));
        }
        while (__atomic_load_n(&command, __ATOMIC_ACQUIRE) != i) {
            if (i % 3 == 2) must(!call(124, 0, 0, 0));
        }
        verify_cpu(destination(i));
    }
    call(93, 0, 0, 0);
    __builtin_unreachable();
}

int main(void) {
    struct mask allowed = {0};
    long size = call(123, 0, sizeof allowed, &allowed);
    check(size > 0 && (word)size <= sizeof allowed);
    for (unsigned i = 0; i < 8 * size; ++i) {
        if (!((allowed.bits[i / 64] >> (i % 64)) & 1)) continue;
        // Include the last eligible CPU on wide systems, even when all
        // low CPUs are also available. Exercise both remote and local moves.
        if (count < 4) cpus[count++] = i;
        else cpus[3] = i;
    }
    check(count >= 2);
    if (cpus[count - 1] >= 64) {
        word low;
        check(call(123, 0, sizeof low, &low) == -22);
        pin(0, cpus[count - 1]);
        verify_cpu(cpus[count - 1]);
    }
    pin(0, cpus[0]);
    verify_cpu(cpus[0]);
    long tid = spawn(0x210f00, stack + sizeof stack, 0, 0, &joined, 0);
    check(tid > 0);
    for (int i = 1; i <= rounds; ++i) {
        while (__atomic_load_n(&ready, __ATOMIC_ACQUIRE) != i) {
            long rc = call(98, &ready, private, i - 1);
            check(rc == 0 || rc == -11 || rc == -4);
        }
        if (i % 3 == 1) {
            long rc;
            do {
                rc = six(98, &sleeping, private | 4, 0, 1, &moved, 0);
                if (!rc) check(!call(124, 0, 0, 0));
            } while (!rc);
            check(rc == 1);
        }
        pin(tid, destination(i));
        __atomic_store_n(&command, i, __ATOMIC_RELEASE);
        if (i % 3 == 1) check(call(98, &moved, private | 1, 1) == 1);
        verify_cpu(cpus[0]);
    }
    while (__atomic_load_n(&joined, __ATOMIC_ACQUIRE)) {
        long rc = call(98, &joined, 0, 1);
        check(rc == 0 || rc == -11 || rc == -4);
    }
    return 0;
}
