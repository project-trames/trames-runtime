// SPDX-License-Identifier: GPL-3.0-or-later
// Each store below must reach one 4 KiB writer leaf at the next mm join.
// Verify the corresponding bytes through aliases, pread and a fork as well.
#include "arm_probe.h"

enum { PAGE = 4096, PAGES = 513, SIZE = PAGE * PAGES, ROUNDS = 16 };

static int join(long target) {
    return !call(226, target, PAGE, 1) && !call(226, target, PAGE, 3);
}

// Cycle through available CPUs, verifying each actual migration.
static word available[128], selected[128];
static unsigned cursor;
static int migrate(long size) {
    for (unsigned n = 0; n < size * 8; ++n) {
        unsigned cpu = cursor;
        cursor = (cursor + 1) % (size * 8);
        word bit = 1UL << (cpu % 64);
        if (!(available[cpu / 64] & bit)) continue;
        selected[cpu / 64] = bit;
        long rc = call(122, 0, size, selected);
        selected[cpu / 64] = 0;
        unsigned actual = ~0u;
        return !rc && !call(168, &actual, 0, 0) && actual == cpu;
    }
    return 0;
}

int main(void) {
    long size = call(123, 0, sizeof available, available);
    check(size > 0 && (word)size <= sizeof available && migrate(size));
    long fd = call(279, "session-writes", 1, 0);
    check(fd >= 0 && !call(46, fd, SIZE, 0));
    // Cross all three directory boundaries and use a second VA for page 0.
    const long start = (1L << 40) - PAGE;
    check(six(222, start, SIZE, 3, 0x11, fd, 0) == start);
    long other = six(222, 0, PAGE, 3, 1, fd, 0);
    // A private anonymous mprotect can complete without an mm join.
    // Use a separate file alias to force a real harvest between stores.
    long target = six(222, 0, PAGE, 3, 1, fd, 0);
    long region = six(222, 0, SIZE, 3, 0x22, -1, 0);
    check(other > 0 && target > 0 && region > 0);
    volatile unsigned char *private = (void *)region;
    private[0] = 73;
    private[PAGE] = 81;
    volatile unsigned char *bytes = (void *)start, *alias = (void *)other;
    check(!*alias && !*bytes);
    for (int i = 0; i < PAGES; ++i)
        bytes[i * PAGE] = i % 251 + 1;
    // Withdraw populated anonymous pages while the shared file journal
    // is dirty. Only the requested bytes may disappear. Reusing the VA
    // must give us a fresh zero page, including after CPU migration.
    check(!call(226, region, PAGE, 1) && private[0] == 73);
    check(!call(226, region, PAGE, 3));
    private[0] = 87;
    check(!call(233, region, PAGE, 4));
    check(!private[0] && private[PAGE] == 81);
    private[0] = 97;
    check(!call(215, region, PAGE, 0));
    check(six(222, region, PAGE, 3, 0x32, -1, 0) == region);
    check(migrate(size) && !private[0] && private[PAGE] == 81);
    check(!call(215, region, SIZE, 0));
    check(join(target));
    for (int i = 0; i < ROUNDS; ++i) {
        check(*alias == 1 && bytes[(PAGES - 1) * PAGE] == (PAGES - 1) % 251 + 1);
        check(join(target));
    }
    for (int i = 0; i < ROUNDS; ++i) {
        check(migrate(size));
        // Exercise the entire working set on every CPU. Read-only access
        // must not create new dirty candidates on transfer.
        for (int page = 1; page < PAGES; ++page)
            check(bytes[page * PAGE] == page % 251 + 1);
        *(i & 1 ? alias : bytes) = i + 2;
        check(join(target));
        unsigned char value = 0;
        check(four(67, fd, &value, 1, 0) == 1 && value == i + 2);
        check(*alias == value && *bytes == value);
    }
    check(!call(122, 0, size, available));
    long child = six(220, 17, 0, 0, 0, 0, 0);
    check(child >= 0);
    if (!child) {
        check(*alias == ROUNDS + 1);
        *alias = 129;
        check(join(target));
        return 0;
    }
    check(reap(child));
    check(*alias == 129 && *bytes == 129);
    check(!call(226, start, PAGE, 1) && !call(226, start, PAGE, 3));
    *bytes = 135;
    check(join(target) && *alias == 135);
    // Replace the original mapping, then shrink and regrow the file. No
    // dormant writable translation may survive either operation.
    check(six(222, start, SIZE, 3, 0x32, -1, 0) == start);
    check(!*bytes);
    *bytes = 211;
    check(join(target) && *alias == 135);
    check(!call(46, fd, 0, 0) && !call(46, fd, PAGE, 0));
    for (int i = 0; i < ROUNDS; ++i) {
        check(migrate(size) && !*alias && *bytes == 211);
    }
    *alias = 221;
    check(join(target));
    unsigned char value = 0;
    check(four(67, fd, &value, 1, 0) == 1 && value == 221 && *bytes == 211);
    check(!call(215, other, PAGE, 0) && !call(215, start, SIZE, 0));
    check(!call(215, target, PAGE, 0));
    closefd(fd);
    return 0;
}
