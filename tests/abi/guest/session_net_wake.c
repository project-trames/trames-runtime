// SPDX-License-Identifier: GPL-3.0-or-later
#include "arm_probe.h"

// The product gateway answers this name locally. Each reply must precede
// the next request so a lost TX wake cannot hide behind a later packet.
static int gateway(long fd) {
    unsigned char server[16] = {2, 0, 0, 53, 10, 0, 0, 1};
    unsigned char query[] = {
        0, 0, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0,
        7, 'g','a','t','e','w','a','y', 6, 't','r','a','m','e','s', 0, 0, 1, 0, 1
    };
    unsigned char reply[512];
    for (int i = 0; i < 32; ++i) {
        query[1] = i;
        check(six(206, fd, query, sizeof query, 0, server, sizeof server) == sizeof query);
        long n = call(63, fd, reply, sizeof reply);
        check(n > (long)sizeof query && n <= (long)sizeof reply);
        check(!reply[0] && reply[1] == i && (reply[2] & 128) && !(reply[3] & 15));
        check(!reply[6] && reply[7] == 1);
        check(reply[n-4] == 10 && !reply[n-3] && !reply[n-2] && reply[n-1] == 1);
    }
    return 0;
}

int main(int argc, char **argv) {
    if (argc == 1) return 0;
    check(argc == 2);
    if (argv[1][0] == 'i') return 0;
    long fd = call(198, 2, 2, 0);
    check(fd >= 0);
    if (argv[1][0] == 'd') return gateway(fd);
    unsigned char address[16] = {2, 0, 0x40, 0x01};
    check(call(200, fd, address, sizeof address) == 0);
    check(call(64, 1, "!", 1) == 1);
    int count = argv[1][0] == 'b' ? 128 : 32;
    for (int i = 0; i < count; ++i) {
        unsigned char data[64];
        check(call(63, fd, data, sizeof data) == 32);
        for (int j = 0; j < 32; ++j) check(data[j] == i + j);
    }
    return 0;
}
