// SPDX-License-Identifier: GPL-3.0-or-later
#include "arm_probe.h"

int main(int argc, char **argv) {
    unsigned char b[256];
    // Populate the read cache and close the description before each trial.
    long fd = four(56, -100, "/data", 0, 0);
    check(fd >= 0);
    check(four(67, fd, b, 1, 0) == 1 && b[0] == 'O');
    closefd(fd);
    // Also read once during installation. The first access may have to
    // persist atime. Neither side of the comparison should pay that cost.
    if (argc < 2) return 0;
    char mode = argv[1][0];
    int repeats = argc == 3 ? 128 : 1;
    for (int i = 0; i < repeats; i++) {
        long h = four(56, -100, "/data", mode == 'w' ? 2 : 0, 0);
        check(h >= 0);
        if (mode == 's') check(call(80, h, b, 0) == 0);
        if (mode == 'r' || mode == 'w') check(four(67, h, b, 1, 0) == 1 && b[0] == 'O');
        if (mode == 'e') check(four(67, h, b, 1, 4096) == 0);
        if (mode == 'm') {
            long addr = six(222, 0, 4096, 1, 2, h, 0);
            check(addr > 0 && *(volatile unsigned char *)addr == 'O');
            check(call(215, addr, 4096, 0) == 0);
        }
        closefd(h);
    }
    return 0;
}
