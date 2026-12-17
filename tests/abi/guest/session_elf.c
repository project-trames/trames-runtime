// SPDX-License-Identifier: GPL-3.0-or-later
// Load a real inode, including complete file pages in both PT_LOADs,
// a partial last page and BSS. Re-exec must discard the child's COW data.
#include "arm_probe.h"

enum { PAGE = 4096, LAST = 17 * PAGE };
static const volatile unsigned char code_data[LAST + 1] = {
    [PAGE] = 37, [LAST] = 71,
};
static volatile unsigned char data[LAST + 1] = {
    [PAGE] = 52, [LAST] = 93,
};
static volatile unsigned char bss[LAST + 1];

int main(int argc, char **argv) {
    check(argc == 1 || argc == 2);
    check(code_data[PAGE] == 37 && code_data[LAST] == 71);
    check(data[PAGE] == 52 && data[LAST] == 93);
    check(!bss[0] && !bss[LAST]);
    check(four(56, -100, argv[0], 1, 0) == -26);
    if (argc == 2) return 0;
    data[PAGE] = 11;
    bss[LAST] = 29;
    long child = six(220, 17, 0, 0, 0, 0, 0);
    check(child >= 0);
    if (!child) {
        check(data[PAGE] == 11 && bss[LAST] == 29);
        data[PAGE] = 13;
        data[LAST] = 41;
        bss[0] = 17;
        char *args[] = {argv[0], "again", 0};
        call(221, argv[0], args, 0);
        return 1;
    }
    check(reap(child));
    check(data[PAGE] == 11 && data[LAST] == 93);
    check(!bss[0] && bss[LAST] == 29);
    return 0;
}
