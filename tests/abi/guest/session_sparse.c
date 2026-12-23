// SPDX-License-Identifier: GPL-3.0-or-later
// Keep the VMA count, virtual span and number of resident pages independent.
// This ELF runs unchanged on native Linux and the Session kernel.
#include "arm_probe.h"

enum { PAGE = 4096 };
static volatile struct {
    char tag[8];
    unsigned mappings, pages, touched, reserved;
} config = { {'V','M','A','s','c','a','l','e'}, 256, 256, 0, 0 };

// Mix untouched guards, resident pages, and one unmapped hole. A guard
// reports no residency. Protection alone must preserve existing contents.
static int guards(word at) {
    unsigned char state[5];
    word mid = at + 2 * PAGE;
    word to = at + 8 * PAGE;
    check(six(222, at, 5 * PAGE, 0, 0x100022, -1, 0) == (long)at);
    check(!call(226, mid, PAGE, 3));
    *(volatile word *)mid = 42;
    check(!call(226, at, 5 * PAGE, 0));
    check(!call(232, at, 5 * PAGE, state));
    for (word i = 0; i < 5; ++i) check((state[i] & 1) == (i == 2));
    check(!call(226, mid, PAGE, 1));
    check(*(volatile word *)mid == 42);
    check(!call(233, at, 5 * PAGE, 4)); // MADV_DONTNEED
    check(!call(232, at, 5 * PAGE, state));
    for (word i = 0; i < 5; ++i) check(!(state[i] & 1));
    check(*(volatile word *)mid == 0);
    check(six(216, at, PAGE, 2 * PAGE, 3, to, 0) == (long)to);
    check(call(232, at, 5 * PAGE, state) == -12);
    check(!call(226, to, 2 * PAGE, 3));
    check(*(volatile word *)(to + PAGE) == 0);
    check(!call(215, at, 10 * PAGE, 0));
    return 0;
}

int main(void) {
    word n = config.mappings, len = (word)config.pages * PAGE;
    word touched = config.touched;
    word start = 1UL << 34;
    check(n && len && touched <= n && n <= ((1UL << 46) - start) / (2 * len));
    word step = 2 * len;
    word reserved = config.reserved;
    if (reserved) {
        int error = guards(start);
        if (error) return error;
    }
    for (word i = 0; i < n; ++i) {
        word at = start + i * step;
        // MAP_FIXED_NOREPLACE makes gaps observable. A collision cannot
        // silently erase unrelated mappings on either kernel.
        check(six(222, at, len, reserved ? 0 : 3, 0x100022, -1, 0) == (long)at);
    }
    for (word i = 0; i < touched; ++i) {
        volatile word *last = (void *)(start + i * step + len - sizeof(word));
        if (reserved) check(!call(226, start + i * step + len - PAGE, PAGE, 3));
        check(*last == 0);
        *last = 1 + i;
    }
    check(six(222, start, len, 3, 0x100022, -1, 0) == -17);
    word sum = 0;
    for (word i = 0; i < touched; ++i) {
        volatile word *last = (void *)(start + i * step + len - sizeof(word));
        check(*last == i + 1);
        sum += *last;
    }
    // One munmap spans real mappings and all intervening holes.
    check(!call(215, start, (n - 1) * step + len, 0));
    check(six(222, start, len, 3, 0x100022, -1, 0) == (long)start);
    check(*(volatile word *)(start + len - sizeof(word)) == 0);
    check(!call(215, start, len, 0));
    word result[] = {n, len, touched, sum};
    check(call(64, 1, result, sizeof result) == sizeof result);
    return 0;
}
