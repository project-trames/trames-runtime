// SPDX-License-Identifier: GPL-3.0-or-later
// Standalone split-ring checks, no hypervisor or network required.
#include <assert.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

// Exercise the device hole with a small allocation.
#define LOW_RAM (3u << 20)
#define HIGH_IPA (4u << 20)
#include "session_queue.h"

static void check_queue(struct net_queue q) {
    struct net_layout r = q.ring;
    uint16_t *avail = (uint16_t *)(r.base + r.avail);
    uint16_t *used = net_flags(&q);
    uint32_t *entries = (uint32_t *)(used + 2);
    uint64_t *desc = (uint64_t *)r.base;
    struct net_buffer b;
    assert(net_load(used) == !q.tx);
    if (!q.tx) {
        assert(net_next(&q, &b, NET_DROP) == 0 && net_load(used) == 1);
    }
    net_store(used, 1);
    assert(net_next(&q, &b, NET_WAIT) == 0 && !net_load(used));
    avail[1] = (uint16_t)(r.count + 1);
    assert(net_next(&q, &b, NET_WAIT) < 0);
    avail[1] = 1;
    avail[2] = (uint16_t)r.count;
    assert(net_next(&q, &b, NET_WAIT) < 0);
    avail[2] = 0;
    uint64_t flags = q.tx ? 24 : (UINT64_C(2) << 32) + r.stride;
    desc[1] = flags;
    desc[0] = r.dma;
    assert(net_next(&q, &b, NET_WAIT) < 0);
    desc[0] = r.dma + r.data;
    desc[1] = flags - 1;
    assert(net_next(&q, &b, NET_WAIT) < 0);
    desc[1] = r.stride + 1;
    assert(net_next(&q, &b, NET_WAIT) < 0);
    desc[1] = flags | (UINT64_C(1) << 32);
    assert(net_next(&q, &b, NET_WAIT) < 0);
    assert(q.cursor == 0 && used[1] == 0);
    for (unsigned i = 0; i < 131073; ++i) {
        unsigned slot = i % r.count, id = r.count - 1 - slot;
        unsigned len = q.tx ? 0 : 1510;
        size_t pos = r.data + id * r.stride;
        desc[2 * id] = r.dma + pos;
        desc[2 * id + 1] = flags;
        avail[2 + slot] = (uint16_t)id;
        net_store(avail + 1, (uint16_t)(i + 1));
        net_store(used, 1);
        enum net_empty empty = q.tx || (i & 1) ? NET_WAIT : NET_DROP;
        assert(net_next(&q, &b, empty) == 1);
        assert(b.data == r.base + pos && b.id == id && b.size == (uint32_t)flags);
        net_complete(&q, id, len);
        assert(net_load(used + 1) == (uint16_t)i);
        net_publish(&q);
        assert(net_load(used + 1) == (uint16_t)(i + 1));
        assert(entries[2 * slot] == id && entries[2 * slot + 1] == len);
        assert(net_next(&q, &b, empty) == 0);
        assert(net_load(used) == (empty == NET_DROP));
    }
}

int main(void) {
    assert(!net_depth(0) && !net_depth(3) && !net_depth(65536));
    assert(net_depth(1) && net_depth(32768));
    unsigned char *ram = calloc(1, HIGH_IPA);
    assert(ram);
    uint64_t *h = (uint64_t *)(ram + 0x100000);
    h[2] = HIGH_IPA;
    h[5] = LOW_RAM - 4096;
    struct net_layout r = net_reserve(ram, 32);
    assert(r.dma == HIGH_IPA && r.base == ram + LOW_RAM && h[20] == LOW_RAM);
    assert(h[5] == LOW_RAM + 2 * r.span && h[21] == 32 && h[22] == NET_STRIDE);
    check_queue(net_queue_at(r, 0));
    check_queue(net_queue_at(r, 1));
    struct net_queue tx = net_queue_at(r, 1);
    assert(!net_gso_words(&tx));
    memset(ram, 0, HIGH_IPA);
    h[2] = HIGH_IPA;
    h[5] = LOW_RAM;
    r = net_reserve_stride(ram, 4, NET_GSO_STRIDE);
    assert(h[22] == NET_GSO_STRIDE);
    tx = net_queue_at(r, 1);
    uint16_t *offer = net_gso_words(&tx);
    assert(offer && !net_load(offer + 1));
    net_store(offer, 0x5453);
    net_store(offer + 1, 0x5347);
    check_queue(net_queue_at(r, 0));
    check_queue(tx);
    assert(net_load(offer) == 0x5453 && net_load(offer + 1) == 0x5347);
    free(ram);
    puts("split queue geometry, descriptors, ownership and wrap passed");
    return 0;
}
