// SPDX-License-Identifier: GPL-3.0-or-later
// A second CPU fills both translations before each movement. Use isolated
// high addresses so removing both leaves may also release their parent.
#include "arm_probe.h"
#include "session_spawn.h"

enum { SIBLINGS, DISTANT, HOLE, TAIL, EXPAND, PAGE = 4096 };
static volatile struct {
    char tag[8];
    unsigned mode, peers, rounds;
} config = { {'M','M','m','o','v','e','!','!'}, SIBLINGS, 1, 64 };
static unsigned char stack[16384] __attribute__((aligned(16)));
static unsigned ready, complete, consumed;
static long source, target, child, reinstall;
static word now(int id) {
    struct duration t = {};
    if (call(113, id, &t, 0)) return 0;
    return t.sec * 1000000000UL + t.sub;
}

static long install(long at, long length) {
    return six(222, at, length, 3, 0x100022, -1, 0);
}

static int observe(void) {
    volatile word *a = (void *)source, *b = (void *)target;
    for (unsigned i = 1; i <= config.rounds; i++) {
        *a = i;
        *b = i + 17;
        __atomic_store_n(&ready, i, __ATOMIC_RELEASE);
        while (__atomic_load_n(&complete, __ATOMIC_ACQUIRE) != i) {}
        if (config.mode == HOLE) {
            check(*a == i && *b == (reinstall == -17 ? i + 17 : 0));
        } else {
            check(*a == 0 && *b == i + 42);
        }
        __atomic_store_n(&consumed, i, __ATOMIC_RELEASE);
    }
    return 0;
}

__attribute__((used, noreturn))
void peer(word i) {
    (void)i;
    call(93, observe(), 0, 0);
    __builtin_unreachable();
}

static int exercise(void) {
    check(config.peers == 1 && config.rounds && config.mode <= EXPAND);
    source = (1L << 40) + PAGE;
    target = config.mode == DISTANT ? (1L << 41) + PAGE : source + 4 * PAGE;
    long len = config.mode == TAIL ? 2 * PAGE : PAGE;
    check(install(source, len) == source && install(target, PAGE) == target);
    long simple = 0;
    if (config.mode == HOLE) {
        // Linux 6.17 extended equal-size movement to sparse intervals.
        // Record this independently from the resizing failure below.
        volatile word *a = (void *)source, *b = (void *)target;
        *a = 31;
        *b = 33;
        simple = six(216, source, 2 * PAGE, 2 * PAGE, 3, target, 0);
        if (simple == target) {
            check(*b == 31 && install(source, PAGE) == source && *a == 0);
        } else {
            check(simple == -14 && *a == 31 && install(target, PAGE) == target && *b == 0);
        }
        check(install(target + PAGE, PAGE) == target + PAGE);
        check(!call(215, target + PAGE, PAGE, 0));
    }
    child = spawn(0x111, stack + sizeof stack, 0, 0, 0, 0);
    check(child > 0);
    volatile word *a = (void *)source, *b = (void *)target;
    word wall = now(1), cpu = now(3);
    for (unsigned i = 1; i <= config.rounds; ++i) {
        while (__atomic_load_n(&ready, __ATOMIC_ACQUIRE) != i) {}
        check(*a == i && *b == i + 17);
        if (config.mode == HOLE) {
            // A resize across a hole must fail. The destination is
            // discarded on Linux 6.12 but can survive on newer kernels.
            check(six(216, source, 2 * PAGE, 3 * PAGE, 3, target, 0) == -14);
            long at = install(target, PAGE);
            check(at == target || at == -17);
            check(i == 1 || at == reinstall);
            reinstall = at;
            check(*a == i && *b == (reinstall == -17 ? i + 17 : 0));
        } else {
            if (config.mode == TAIL) a[PAGE / sizeof(word)] = 55;
            long size = config.mode == EXPAND ? 2 * PAGE : PAGE;
            check(six(216, source, len, size, 3, target, 0) == target);
            check(*b == i);
            if (config.mode == EXPAND) {
                check(b[PAGE / sizeof(word)] == 0);
                b[PAGE / sizeof(word)] = 77;
                check(six(216, target, size, PAGE, 0, 0, 0) == target);
            }
            *b += 42;
            check(install(source, len) == source && *a == 0);
            if (config.mode == TAIL) check(a[PAGE / sizeof(word)] == 0);
        }
        __atomic_store_n(&complete, i, __ATOMIC_RELEASE);
        while (__atomic_load_n(&consumed, __ATOMIC_ACQUIRE) != i) {}
    }
    word result[] = {config.rounds, now(1) - wall, now(3) - cpu, simple, reinstall};
    int ok = reap(child);
    child = 0;
    check(ok);
    check(!call(215, source, len, 0) && !call(215, target, PAGE, 0));
    check(call(64, 1, result, sizeof result) == sizeof result);
    return 0;
}

int main(void) {
    int rc = exercise();
    if (rc && child > 0) {
        call(129, child, 9, 0);
        reap(child);
    }
    return rc;
}
