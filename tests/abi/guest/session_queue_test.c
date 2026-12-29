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

static void check_registers(uint64_t first, uint64_t extra) {
    assert(net_register_index(first, first, extra, 0) == -1);
    assert(net_register_index(first, first, extra, NET_MAX_PAIRS + 1) == -1);
    for (unsigned pairs = 1; pairs <= NET_MAX_PAIRS; ++pairs) {
        for (unsigned i = 0; i < 2 * pairs; ++i) {
            uint64_t address = i < 2 ? first + 4 * i : extra + 4 * (i - 2);
            assert(net_register_index(address, first, extra, pairs) == (int)i);
            assert(net_register_index(address + 1, first, extra, pairs) == -1);
        }
        assert(net_register_index(first + 8, first, extra, pairs) == -1);
        assert(net_register_index(extra + 8 * (pairs - 1), first, extra, pairs) == -1);
        assert(net_register_index(UINT64_MAX - 3, first, extra, pairs) == -1);
    }
}

int main(void) {
    check_registers(UINT64_C(0xd0000100), UINT64_C(0xd0000200));
    check_registers(0xe0, 0x1000);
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
    net_store(offer + 2, 0x5544);
    check_queue(net_queue_at(r, 0));
    check_queue(tx);
    assert(net_load(offer) == 0x5453 && net_load(offer + 1) == 0x5347);
    assert(net_load(offer + 2) == 0x5544);
    memset(ram, 0, HIGH_IPA);
    h[2] = UINT64_C(1024) << 20;
    h[16] = 8;
    assert(net_private_pairs(ram) == 1 && net_private_rx(ram) == NET_DROP);
    uint64_t marker = UINT64_C(0x54524d534d513031);
    uint64_t udp = UINT64_C(0x54524d5355443031);
    memcpy(ram + 0x10fe0, &udp, sizeof udp);
    assert(!net_private_udp(ram));
    memcpy(ram + 0x10fe8, &marker, sizeof marker);
    assert(net_private_udp(ram));
    memset(ram + 0x10fe0, 0, sizeof udp);
    assert(!net_private_udp(ram));
    assert(net_private_pairs(ram) == 8 && net_private_rx(ram) == NET_WAIT);
    h[16] = 1;
    assert(net_private_pairs(ram) == 1 && net_private_rx(ram) == NET_WAIT);
    h[16] = 3;
    assert(net_private_pairs(ram) == 3);
    h[16] = 1000;
    h[2] = UINT64_C(512) << 20;
    assert(net_private_pairs(ram) == 4);
    --h[2];
    assert(net_private_pairs(ram) == 1 && net_private_rx(ram) == NET_WAIT);
    h[2] = UINT64_C(1) << 40;
    assert(net_private_pairs(ram) == NET_MAX_PAIRS);
    // A grant near the device hole is reduced to the number of whole
    // pairs that fit. Queue offsets and descriptor validation stay local.
    h[2] = HIGH_IPA;
    h[5] = LOW_RAM - 4096;
    unsigned pairs = 8;
    r = net_reserve_pairs(ram, 1, NET_GSO_STRIDE, &pairs);
    assert(pairs == (HIGH_IPA - LOW_RAM - 8192) / (2 * r.span) && pairs > 1);
    assert(h[19] == UINT64_C(0x54524d534e455432) && h[5] == LOW_RAM + 2 * pairs * r.span);
    for (unsigned i = 0; i < 2 * pairs; ++i) {
        struct net_queue q = net_queue_at(r, i);
        assert(q.ring.base == ram + LOW_RAM + i * r.span);
        assert(q.ring.dma == HIGH_IPA + i * r.span && q.tx == (i & 1));
        check_queue(q);
    }
    memset(ram, 0, HIGH_IPA);
    assert(net_private_rx(ram) == NET_DROP);
    memcpy(ram + 0x10fe8, &marker, sizeof marker);
    h[2] = HIGH_IPA;
    h[5] = HIGH_IPA - 2 * r.span - 8192;
    pairs = 8;
    r = net_reserve_pairs(ram, 1, NET_GSO_STRIDE, &pairs);
    assert(pairs == 1 && h[19] == UINT64_C(0x54524d534e455431));
    assert(net_private_rx(ram) == NET_WAIT);
    free(ram);
    puts("split queue geometry, descriptors, ownership and wrap passed");
    return 0;
}
