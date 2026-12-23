// SPDX-License-Identifier: GPL-3.0-or-later
// Keep the code, data and filesystem identical across fault-count pairs.
#include "arm_probe.h"

static int number(char *s) {
    return 100 * (s[0] - '0') + 10 * (s[1] - '0') + s[2] - '0';
}

int main(int argc, char **argv) {
    check(argc == 2);
    char *s = argv[1];
    int count = number(s), pages = number(s + 3);
    check(count > 0 && pages >= count);
    long fd = four(56, -100, "/data", 0, 0);
    long control = four(56, -100, "/control", 0, 0);
    check(fd >= 0 && control >= 0);
    int prot = s[6] == 'X' ? 5 : 1;
    long base = six(222, 0, pages * 4096, prot, s[9] == 'S' ? 1 : 2, fd, 0);
    check(base > 0);
    closefd(fd);
    volatile unsigned char *p = (void *)base;
    for (int pass = 0; pass < s[7] - '0'; ++pass) {
        if (pass && s[8] == 'F') check(six(222, 0, 4096, 1, 2, control, 0) > 0);
        if (pass && s[8] == 'A') check(six(222, 0, 4096, 1, 0x22, -1, 0) > 0);
        if (pass && s[8] == 'G') check(call(172, 0, 0, 0) > 0);
        for (int i = 0; i < count; ++i) {
            int n = s[10] == 'R' ? pages - 1 - i : i;
            check(p[n * 4096] == (unsigned char)(n + 1));
        }
    }
    return 0;
}
