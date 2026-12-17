// SPDX-License-Identifier: GPL-3.0-or-later
// Run with the 128 MiB Session grant. The initial virtual reservation fits
// independently of the grant. Only first touches consume physical pages.
#include "arm_probe.h"

static int touch(long size) {
    long base = six(222, 0, size, 3, 0x22, -1, 0);
    check(base > 0);
    volatile unsigned char *bytes = (void *)base;
    for (long offset = 0; offset < size; offset += 4096)
        bytes[offset] = (offset >> 12) % 251 + 1;
    for (long offset = 0; offset < size; offset += 4096)
        check(bytes[offset] == (offset >> 12) % 251 + 1);
    check(!call(215, base, size, 0));
    return 0;
}

int main(void) {
    long child = six(220, 17, 0, 0, 0, 0, 0);
    check(child >= 0);
    if (!child)
        return touch(160L << 20);
    int status = 0;
    check(call(260, child, &status, 0) == child);
    check(status == 9);
    check(!touch(16L << 20));
    child = six(220, 17, 0, 0, 0, 0, 0);
    check(child >= 0);
    if (!child)
        return touch(8L << 20);
    check(reap(child));
    return 0;
}
