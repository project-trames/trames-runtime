// SPDX-License-Identifier: GPL-3.0-or-later
// One CPU, two intervals. Only the first call after the deadline should
// request fresh physical entropy. The monitor checks the return count.
#include "arm_probe.h"

int main(void) {
    word mask = 1;
    check(call(122, 0, sizeof mask, &mask) == 0);
    unsigned char first[32], next[32];
    check(call(278, first, sizeof first, 0) == sizeof first);
    struct duration interval = {61, 0};
    check(call(101, &interval, 0, 0) == 0);
    for (int i = 0; i < 8; i++) {
        check(call(278, next, sizeof next, 0) == sizeof next);
        unsigned diff = 0;
        for (int j = 0; j < 32; ++j) diff |= first[j] ^ next[j];
        check(diff);
    }
    return 0;
}
