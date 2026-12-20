// SPDX-License-Identifier: GPL-3.0-or-later
// Keep the VMA count, virtual span and number of resident pages independent.
// This ELF runs unchanged on native Linux and the Session kernel.
#include "arm_probe.h"

enum { PAGE = 4096 };
static volatile struct {
    char tag[8];
    unsigned mappings, pages, touched;
} config = { {'V','M','A','s','c','a','l','e'}, 256, 256, 0 };

int main(void) {
    word n = config.mappings, len = (word)config.pages * PAGE;
    word touched = config.touched;
    word start = 1UL << 34;
    check(n && len && touched <= n && n <= ((1UL << 46) - start) / (2 * len));
    word step = 2 * len;
    for (word i = 0; i < n; ++i) {
        word at = start + i * step;
        // MAP_FIXED_NOREPLACE makes gaps observable. A collision cannot
        // silently erase unrelated mappings on either kernel.
        check(six(222, at, len, 3, 0x100022, -1, 0) == (long)at);
    }
    for (word i = 0; i < touched; ++i) {
        volatile word *last = (void *)(start + i * step + len - sizeof(word));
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
