// SPDX-License-Identifier: GPL-3.0-or-later
// Keep multiple clients subscribed on both sides of the old 31-port wrap.
// One outstanding wl_display.sync per active client, no window required.
#include "arm_probe.h"
enum { clients = 64 };
static long sockets[clients];
static int send_sync(int i) {
    unsigned msg[] = {1, 12u << 16, 2};
    return call(64, sockets[i], msg, sizeof msg) == sizeof msg;
}
static int receive_sync(int i) {
    unsigned msg[6];
    for (word n = 0; n < sizeof msg;) {
        long got = call(63, sockets[i], (char *)msg + n, sizeof msg - n);
        if (got <= 0) return 0;
        n += got;
    }
    return msg[0] == 2 && msg[1] == (12u << 16) &&
           msg[3] == 1 && msg[4] == ((12u << 16) | 1) && msg[5] == 2;
}
int main(void) {
    static const char path[] = "\1\0/run/user/0/wayland-0";
    for (int i = 0; i < clients; ++i) {
        long fd = sockets[i] = call(198, 1, 1, 0);
        check(fd >= 0 && !call(203, fd, path, sizeof path));
    }
    for (int i = 0; i < clients; ++i) {
        check(send_sync(i) && receive_sync(i));
    }
    for (int i = 0; i < clients; ++i) check(send_sync(i));
    for (int i = clients; i > 0; --i) check(receive_sync(i - 1));
    for (int i = 0; i < clients; ++i) closefd(sockets[i]);
    return 0;
}
