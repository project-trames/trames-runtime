// SPDX-License-Identifier: GPL-3.0-or-later
// Keep every CLONE_VM owner alive at once. Both the rendezvous and final
// clear_child_tid completion run on the same Linux ABI on both architectures.
#include "arm_probe.h"
#include "session_spawn.h"

static volatile struct {
    char tag[8];
    unsigned peers;
} config = { {'M','M','o','w','n','e','r','s'}, 32 };

struct lane {
    int joined, ready;
    word sent, received;
    unsigned char stack[16384 - 24];
};
static int release;

static int wait_while(int *address, int value, int op) {
    while (__atomic_load_n(address, __ATOMIC_ACQUIRE) == value) {
        long rc = six(98, address, op, value, 0, 0, 0);
        if (rc && rc != -11 && rc != -4) return 0;
    }
    return 1;
}

__attribute__((used,noreturn))
void peer(word address) {
    struct lane *lane = (void *)address;
    word sent = __atomic_load_n(&lane->sent, __ATOMIC_ACQUIRE);
    __atomic_store_n(&lane->received, sent, __ATOMIC_RELEASE);
    __atomic_store_n(&lane->ready, 1, __ATOMIC_RELEASE);
    if (call(98, &lane->ready, 129, 1) < 0 || !wait_while(&release, 0, 128)) {
        call(94, 201, 0, 0);
        __builtin_unreachable();
    }
    __atomic_store_n(&lane->received, sent + 1, __ATOMIC_RELEASE);
    call(93, 0, 0, 0);
    __builtin_unreachable();
}

int main(void) {
    word n = config.peers;
    check(n && n <= 0x7fffffffUL);
    word length = n * sizeof(struct lane);
    long base = six(222, 0, length, 3, 0x22, -1, 0);
    check(base > 0);
    struct lane *lanes = (void *)base;
    for (word i = 0; i < n; ++i) {
        struct lane *lane = &lanes[i];
        lane->joined = 1;
        __atomic_store_n(&lane->sent, i + 1, __ATOMIC_RELEASE);
        check(spawn(0x210f00, lane + 1, 0, 0, &lane->joined, (word)lane) > 0);
    }
    word before = 0, after = 0;
    for (word i = 0; i < n; ++i) {
        check(wait_while(&lanes[i].ready, 0, 128));
        check(__atomic_load_n(&lanes[i].joined, __ATOMIC_ACQUIRE) == 1);
        before += __atomic_load_n(&lanes[i].received, __ATOMIC_ACQUIRE);
    }
    __atomic_store_n(&release, 1, __ATOMIC_RELEASE);
    check(call(98, &release, 129, n) >= 0);
    for (word i = 0; i < n; ++i) {
        check(wait_while(&lanes[i].joined, 1, 0));
        check(!__atomic_load_n(&lanes[i].joined, __ATOMIC_ACQUIRE));
        after += __atomic_load_n(&lanes[i].received, __ATOMIC_ACQUIRE);
    }
    check(!call(215, base, length, 0));
    const word result[] = {n, before, after};
    check(call(64, 1, result, sizeof result) == sizeof result);
    return 0;
}
