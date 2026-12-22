// SPDX-License-Identifier: GPL-3.0-or-later
// Check error order, actual transferred bytes and both open-file positions.
#include "session_mprotect.h"

struct __attribute__((packed)) position { long value; };

int main(void) {
    long input = call(279, "src", 0, 0), output = call(279, "dst", 0, 0);
    int pipe[2];
    check(input >= 0 && output >= 0 && !call(59, pipe, 0x800, 0));
    check(call(64, input, "abcdef", 6) == 6 && !call(62, input, 0, 0));
    long pages = six(222, 0, 3 * 4096, 3, 0x22, -1, 0);
    check(pages > 0);
    long *ro = (void *)pages, offset = 0;
    *ro = 1;
    check(!call(226, pages, 4096, 1));
    char byte;
    check(four(71, -1, -1, 1, 1) == -14);
    check(four(71, -1, -1, ro, 1) == -14);
    check(four(71, -1, -1, &offset, 1) == -9);
    check(four(71, output, input, ro, 1) == -14);
    check(call(62, output, 0, 1) == 1);
    check(four(67, output, &byte, 1, 0) == 1 && byte == 'b');
    check(four(71, output, input, ro, 0) == -14);
    check(four(71, output, pipe[0], 1, 1) == -14);
    check(four(71, output, pipe[0], &offset, 1) == -29);
    check(four(71, pipe[1], input, ro, 1) == -14);
    check(call(63, pipe[0], &byte, 1) == 1 && byte == 'b');

    check(six(285, -1, 1, -1, 1, 1, 1) == -9);
    check(six(285, input, 1, output, 1, 1, 1) == -14);
    check(six(285, input, 1, -1, 0, 1, 0) == -9);
    check(six(285, input, 1, output, 0, 0, 0) == -14);
    check(six(285, input, ro, output, &offset, 1, 0) == -14 && offset == 1);
    check(six(285, input, &offset, output, ro, 1, 0) == -14 && offset == 2);
    check(!six(285, input, ro, output, ro, 0, 0));
    check(six(285, input, ro, output, 0, 1, 0) == -14 && call(62, output, 0, 1) == 2);
    check(six(285, input, 0, output, ro, 1, 0) == -14 && call(62, input, 0, 1) == 1);
    check(six(285, input, 0, output, 0, 1, 1UL << 32) == 1);
    check(six(285, pipe[0], 1, output, 0, 1, 0) == -14);
    check(six(285, pipe[0], &offset, output, 0, 1, 0) == -22);

    check(!six(76, -1, 1, -1, 1, 0, -1));
    check(six(76, -1, 1, -1, 1, 1, 0) == -9);
    check(six(76, input, 1, output, 1, 1, 0) == -14);
    check(six(76, input, 1, pipe[1], 1, 1, 0) == -29);
    check(six(76, input, ro, pipe[1], 0, 1, 0) == -14);
    check(call(63, pipe[0], &byte, 1) == 1 && byte == 'b');
    check(call(64, pipe[1], "x", 1) == 1);
    check(six(76, pipe[0], 0, output, ro, 1, 0) == -14);
    check(call(63, pipe[0], &byte, 1) == -11);
    check(four(67, output, &byte, 1, 1) == 1 && byte == 'x');
    check(six(76, pipe[0], 0, output, ro, 1, 2) == -11);
    check(six(76, input, &offset, output, 0, 1, 0) == -22);
    check(six(76, input, &offset, pipe[1], 0, 1, 1UL << 32) == 1 && offset == 3);
    check(call(63, pipe[0], &byte, 1) == 1 && byte == 'c');
    check(!call(226, pages, 4096, 3));

    check(spawn(0x210f00, stack + sizeof stack, 0, 0, &joined, pages + 8192) > 0);
    check(changed(&ready, 0, 128));
    struct position *cross = (void *)(pages + 4092), local;
    for (unsigned i = 0; i < 2048; ++i) {
        struct position *pos = i & 1 ? cross : &local;
        pos->value = 0;
        offset = 0;
        check(six(285, input, pos, output, &offset, 1, 0) == 1);
        check(pos->value == 1 && offset == 1);
        check(four(71, pipe[1], input, pos, 1) == 1 && pos->value == 2);
        check(six(76, pipe[0], 0, output, pos, 1, 0) == 1 && pos->value == 3);
        check(six(76, input, pos, pipe[1], 0, 1, 0) == 1 && pos->value == 4);
        check(call(63, pipe[0], &byte, 1) == 1 && byte == 'd');
    }
    __atomic_store_n(&stop, 1, __ATOMIC_RELEASE);
    check(changed(&joined, 1, 0));
    check(call(62, input, 0, 1) == 2 && call(62, output, 0, 1) == 3);
    check(!call(215, pages, 3 * 4096, 0));
    closefd(input);
    closefd(output);
    closefd(pipe[0]);
    closefd(pipe[1]);
    return 0;
}
