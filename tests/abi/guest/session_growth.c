// SPDX-License-Identifier: GPL-3.0-or-later
// Real Linux first touches, no probe-specific kernel operation.
#include "arm_probe.h"

static word total(void) {
    word info[14] = {0};
    if (call(179, info, 0, 0) || (unsigned)info[13] != 1) return 0;
    return info[4];
}
int main(void) {
    const word size = 208UL << 20;
    const word initial = total();
    check(initial && initial <= (128UL << 20));
    long base = six(222, 0, size, 3, 0x22, -1, 0);
    check(base > 0 && total() == initial);
    volatile unsigned char *data = (void *)base;
    for (word i = 0; i < size; i += 4096)
        data[i] = 1 + (i / 4096) % 251;
    word after = total();
    check(after > size && after <= (288UL << 20));
    for (word i = 0; i < size; i += 4096)
        check(data[i] == 1 + (i / 4096) % 251);
    check(call(215, base, size, 0) == 0);
    check(total() == after);
    return 0;
}
