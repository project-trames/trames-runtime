// SPDX-License-Identifier: GPL-3.0-or-later
#include "arm_probe.h"
#include "session_spawn.h"

static int ready, stop, joined = 1;
static char stack[16384] __attribute__((aligned(16)));
__attribute__((used, noreturn))
void peer(word page) {
    unsigned n = 0;
    do {
        if (call(226, page, 4096, (n & 1) ? 3 : 1)) {
            call(94, 201, 0, 0);
            __builtin_unreachable();
        }
        if (++n == 1) {
            __atomic_store_n(&ready, 1, __ATOMIC_RELEASE);
            call(98, &ready, 129, 1);
        }
    } while (!__atomic_load_n(&stop, __ATOMIC_ACQUIRE));
    call(93, 0, 0, 0);
    __builtin_unreachable();
}

static int changed(int *address, int value, int op) {
    while (__atomic_load_n(address, __ATOMIC_ACQUIRE) == value) {
        long r = six(98, address, op, value, 0, 0, 0);
        if (r && r != -11 && r != -4) return 0;
    }
    return 1;
}
