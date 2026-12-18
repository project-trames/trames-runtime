// SPDX-License-Identifier: GPL-3.0-or-later
#include "arm_probe.h"

static int receive(int total) {
    unsigned char buf[1024];
    for (int count = 0; count < total;) {
        long n = call(63, 0, buf, sizeof(buf));
        check(n > 0 && n <= total - count);
        for (int i = 0; i < n; i++) check(buf[i] == 'a' + (count + i) % 26);
        count += n;
    }
    return 0;
}

static int resized(unsigned rows) {
    for (int i = 0; i < 500; i++) {
        unsigned short size[4];
        check(call(29, 0, 0x5413, size) == 0);
        if (size[0] == rows && size[1] == 96) return 0;
        long pause[2] = {0, 10000000};
        call(101, pause, 0, 0);
    }
    return 1;
}

int main(int argc, char **argv) {
    unsigned int termios[16];
    check(argc == 2);
    check(call(29, 0, 0x5401, termios) == 0);
    termios[3] &= ~(2u | 8u); // ICANON, ECHO
    check(call(29, 0, 0x5402, termios) == 0);
    // Exactly one outbound notification. The monitor waits for it before
    // sending any input, so an unneeded capacity kick cannot hide behind it.
    check(call(64, 1, "!", 1) == 1);
    switch (argv[1][0]) {
        case 'n': break;
        case 'i': return receive(32);
        case 'r': return resized(24 + 32);
        case 'b': return receive(65536);
        case 'e': return resized(24 + 2048);
        case 'm': check(!receive(65536)); return resized(24 + 2048);
        default: check(0);
    }
    return 0;
}
