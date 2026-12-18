// SPDX-License-Identifier: GPL-3.0-or-later
// Exercise append after checkpoint with an existing and a missing journal.
#include "arm_probe.h"

int main(int argc, char **argv) {
    unsigned char b = 0;
    long fd = four(56, -100, "/data", 0, 0);
    check(fd >= 0);
    check(four(67, fd, &b, 1, 0) == 1 && b == 'O');
    check(four(56, -100, "/moved", 0, 0) == -2);
    if (argc == 2 && argv[1][0] == 'w') {
        for (unsigned i = 0; i < 2; ++i) {
            check(!four(38, -100, "/data", -100, "/moved"));
            check(!call(82, fd, 0, 0));
            check(!four(38, -100, "/moved", -100, "/data"));
            check(!call(267, fd, 0, 0));
            // No new journal frame or manifest should follow an unchanged sync.
            check(!call(267, fd, 0, 0));
        }
    }
    closefd(fd);
    return 0;
}
