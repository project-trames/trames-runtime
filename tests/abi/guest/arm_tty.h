// SPDX-License-Identifier: GPL-3.0-or-later
// In --tty the test interrupt source waits on stdin instead of a timer.
// One input grant at a time. Closing the grant pipe cancels either wait.
static bool tty;
static int output, grant[2];
static void *receive(void *context) {
    unsigned char *page = (unsigned char *)context + 0x122000;
    unsigned char request;
    while (read(grant[0], &request, 1) == 1) {
        struct pollfd events[] = {{grant[0], POLLIN, 0}, {STDIN_FILENO, POLLIN, 0}};
        int result;
        do { result = poll(events, 2, -1); } while (result < 0 && errno == EINTR);
        if (result < 0) exit(2);
        if (events[0].revents) break;
        ssize_t n;
        do { n = read(STDIN_FILENO, page + 4, 128); } while (n < 0 && errno == EINTR);
        if (n < 0) exit(2);
        atomic_store_explicit((_Atomic uint32_t *)page, (uint32_t)n, memory_order_release);
        pulse(36);
        if (!n) break;
    }
    return NULL;
}

static bool terminal(unsigned char *ram, uint64_t port) {
    if (port == ENDPOINT + 40) {
        if (write(grant[1], "r", 1) != 1) exit(2);
        return true;
    }
    if (port != ENDPOINT + 32) return false;
    uint32_t count = *(uint32_t *)(ram + 0x6000);
    if (count > 4092) exit(2);
    for (uint32_t sent = 0; sent < count;) {
        ssize_t n = write(output, ram + 0x6004 + sent, count - sent);
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0) exit(2);
        sent += (uint32_t)n;
    }
    return true;
}
