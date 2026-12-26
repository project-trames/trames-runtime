// SPDX-License-Identifier: GPL-3.0-or-later
// Standalone test of the monitor's private-data packet aggregation.
#include <assert.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

enum { PAGE_LANE = 8192 };
static void *disk_device;
static unsigned calls, failure;
static void session_disk_submit(void *device, void *base, size_t size) {
    uint64_t *p = base;
    assert(device == disk_device && p[0] == 29 && p[6] == 17);
    assert(p[11] + 128 == size);
    ++calls;
    p[12] = failure == 1 ? 5 : 0;
    p[13] = p[11] - (failure == 2);
    for (size_t i = 0; i < p[11]; ++i)
        ((unsigned char *)base)[128 + i] = (unsigned char)(1 + i / 4096);
}
#include "session_disk_lanes.h"

static unsigned char lanes[17 * PAGE_LANE];
static void init(void) {
    memset(lanes, 0, sizeof lanes);
    for (unsigned i = 0; i < 17; ++i) {
        uint64_t head[16] = {29, 0, i * 4096, 0, 0, 4, 17, 0, 0, 0, 0, 4096, 5};
        memcpy(lanes + i * PAGE_LANE, head, sizeof head);
    }
    calls = failure = 0;
}
int main(void) {
    assert(!disk_write_window(0, 1, 0, 1));
    assert(!disk_write_window(UINT64_MAX, 9, 0, 1));
    assert(!disk_write_window(DISK_RANGE_BYTES + 1, 9, 0, 1));
    assert(!disk_write_window(DISK_RANGE_BYTES, 8, 0, 1));
    assert(!disk_write_window(DISK_RANGE_BYTES, 9, 0, 257));
    assert(disk_write_window(DISK_RANGE_BYTES, 9, 0, 513) == DISK_RANGE_BYTES + 128);
    assert(disk_write_window(DISK_RANGE_BYTES, 9, 55, UINT64_C(1) << 55) == DISK_RANGE_BYTES + 128);
    assert(!disk_write_window(DISK_RANGE_BYTES, 9, 56, UINT64_C(1) << 56));
    assert(disk_write_window(PAGE_LANE - 128, 1, 63, UINT64_MAX) == PAGE_LANE);
    assert(!disk_write_window(PAGE_LANE - 127, 2, 63, UINT64_MAX));
    init();
    assert(!disk_read_run(lanes, 1, 3));
    assert(!disk_read_run(lanes, 3, 5));
    assert(!calls);
    for (unsigned word = 0; word < 12; ++word) {
        init();
        lanes[PAGE_LANE + word * 8] ^= 1;
        assert(!disk_read_run(lanes, 2, 3) && !calls);
    }
    for (unsigned i = 1; i <= 2; ++i) {
        init();
        failure = i;
        unsigned char copy[2 * PAGE_LANE];
        memcpy(copy, lanes, sizeof copy);
        assert(!disk_read_run(lanes, 2, 3));
        assert(calls == 1 && !memcmp(lanes, copy, sizeof copy));
    }
    init();
    uint64_t offset = UINT64_MAX - 4096;
    memcpy(lanes + 16, &offset, sizeof offset);
    offset += 4096;
    memcpy(lanes + PAGE_LANE + 16, &offset, sizeof offset);
    assert(!disk_read_run(lanes, 2, 3) && !calls);
    init();
    uint64_t tail = 93;
    memcpy(lanes + PAGE_LANE + 88, &tail, sizeof tail);
    assert(disk_read_run(lanes, 3, 7) == 2 && calls == 1);
    assert(lanes[PAGE_LANE + 128 + 92] == 2 && lanes[PAGE_LANE + 128 + 93] == 0);
    assert(lanes[2 * PAGE_LANE + 128] == 0);
    init();
    assert(disk_read_run(lanes, 17, UINT64_MAX) == 16 && calls == 1);
    for (unsigned i = 0; i < 16; ++i) {
        uint64_t reply[4];
        memcpy(reply, lanes + i * PAGE_LANE + 96, sizeof reply);
        assert(!reply[0] && reply[1] == 4096 && !reply[2] && !reply[3]);
        assert(lanes[i * PAGE_LANE + 128 + 4095] == i + 1);
    }
    assert(!lanes[16 * PAGE_LANE + 128]);
    return 0;
}
