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

// Fault shared file pages while the anonymous working set is still
// resident. The child owns the only file reference. Its death must release
// both the shared pages and all of their accounting and mapping metadata.
static int shared_pressure(volatile long *progress) {
    const long size = 128L << 20;
    long fd = call(279, "pressure", 1, 0);
    check(fd >= 0 && !call(46, fd, size, 0));
    long file = six(222, 0, size, 3, 1, fd, 0);
    check(file > 0);
    closefd(fd);
    long base = six(222, 0, size / 2, 3, 0x22, -1, 0);
    check(base > 0);
    for (long offset = 0; offset < size / 2; offset += 4096)
        *(volatile unsigned char *)(base + offset) = 17;
    for (long offset = 0; offset < size; offset += 4096) {
        *(volatile unsigned char *)(file + offset) = 42;
        *progress = offset + 4096;
    }
    return 1;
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
    long shared = six(222, 0, 4096, 3, 0x21, -1, 0);
    check(shared > 0);
    volatile long *progress = (void *)shared;
    *progress = 0;
    child = six(220, 17, 0, 0, 0, 0, 0);
    check(child >= 0);
    if (!child)
        return shared_pressure(progress);
    status = 0;
    check(call(260, child, &status, 0) == child);
    check(status == 9);
    check(*progress > 0 && *progress < (128L << 20));
    check(!call(215, shared, 4096, 0));
    check(!touch(16L << 20));
    child = six(220, 17, 0, 0, 0, 0, 0);
    check(child >= 0);
    if (!child)
        return touch(8L << 20);
    check(reap(child));
    return 0;
}
