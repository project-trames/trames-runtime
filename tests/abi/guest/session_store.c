// SPDX-License-Identifier: GPL-3.0-or-later
// Run from a fresh working directory, then again after each cold boot.
// Use the same image on native Linux and on either Session ABI.
#include "arm_probe.h"

int main(int argc, char **argv) {
    (void)argv;
    int create = argc == 1;
    long fd = four(56, -100, "check", create ? 0xc2 : 0, 0600);
    check(fd >= 0);
    if (create) {
        check(four(56, -100, "check", 0xc2, 0600) == -17);
        long dup = call(23, fd, 0, 0);
        check(dup >= 0);
        struct vector iov[] = {{"ab", 2}, {"cd", 2}};
        check(call(66, dup, iov, 2) == 4);
        check(four(68, fd, "X", 1, 1) == 1);
        // Unmapped low addresses must not alias the board's RAM or I/O.
        for (word p = 0x134000; p <= 0x140000; p += 0x4000) {
            check(call(64, fd, p, 1) == -14);
            check(four(67, fd, p, 1, 0) == -14);
        }
        check(call(62, fd, 0, 1) == 4);
        check(!call(46, dup, 3, 0));
        check(call(64, fd, "\n", 1) == 1);
        check(!call(82, dup, 0, 0));
        closefd(dup);
    }
    char bytes[8];
    check(four(67, fd, bytes, sizeof bytes, 0) == 5);
    for (unsigned i = 0; i < 5; ++i) check(bytes[i] == "aXc\0\n"[i]);
    closefd(fd);
    return 0;
}
