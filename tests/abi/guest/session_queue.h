// SPDX-License-Identifier: GPL-3.0-or-later
// Single device owner. Shared indices are naturally aligned 16-bit
// words. MSVC x64 uses aligned loads/stores and TSO, clang uses atomics.
#include "session_rings.h"
#ifdef _MSC_VER
#include <intrin.h>
static uint16_t net_load(uint16_t *p) {
    uint16_t v = *(volatile uint16_t *)p;
    _ReadWriteBarrier();
    return v;
}
static void net_store(uint16_t *p, uint16_t v) {
    _ReadWriteBarrier();
    *(volatile uint16_t *)p = v;
}
#define NET_FENCE() MemoryBarrier()
#else
#define net_load(p) __atomic_load_n((p), __ATOMIC_ACQUIRE)
#define net_store(p,v) __atomic_store_n((p), (v), __ATOMIC_RELEASE)
#define NET_FENCE() __atomic_thread_fence(__ATOMIC_SEQ_CST)
#endif

struct net_queue {
    struct net_layout ring;
    unsigned tx;
    uint16_t cursor;
    unsigned long long frames;
};
struct net_buffer {
    unsigned char *data;
    unsigned id, size;
};
static uint16_t *net_flags(struct net_queue *q) {
    return (uint16_t *)(q->ring.base + q->ring.used);
}
static struct net_queue net_queue_at(struct net_layout r, unsigned index) {
    r.base += index * r.span;
    r.dma += index * r.span;
    unsigned tx = index & 1;
    struct net_queue q = {r, tx, 0, 0};
    // Before the first vCPU runs there is no pending frame. Only TX
    // needs a doorbell, even if the device loop has not run yet.
    if (!tx) net_store(net_flags(&q), 1);
    return q;
}
// The TCP offer/ack and UDP offer follow used_event in the aligned tail.
// Neither legacy stream devices nor vhost ever offer gateway offload.
static inline uint16_t *net_gso_words(struct net_queue *tx) {
    struct net_layout *r = &tx->ring;
    size_t at = r->avail + 8 + 2 * r->count;
    if (!tx->tx || r->stride != NET_GSO_STRIDE || at + 6 > r->used) return NULL;
    return (uint16_t *)(r->base + at);
}
enum net_empty { NET_WAIT, NET_DROP };
static inline enum net_empty net_private_rx(const void *ram) {
    return net_private_v2(ram) ? NET_WAIT : NET_DROP;
}
static int net_next(struct net_queue *q, struct net_buffer *buf, enum net_empty empty) {
    const struct net_layout *r = &q->ring;
    uint16_t *avail = (uint16_t *)(r->base + r->avail);
    uint16_t end = net_load(avail + 1);
    if (end == q->cursor) {
        if (empty == NET_DROP) return 0;
        // Only a waiting consumer arms notifications. Pair with the guest's
        // avail.idx release + fence + used.flags check to avoid a lost kick.
        net_store(net_flags(q), 0);
        NET_FENCE();
        end = net_load(avail + 1);
        if (end == q->cursor) return 0;
        net_store(net_flags(q), 1);
    }
    if ((uint16_t)(end - q->cursor) > r->count) return -1;
    unsigned id = avail[2 + (q->cursor & (r->count - 1))];
    if (id >= r->count) return -1;
    // The ID selects a fixed, private slot. Never dereference a DMA
    // address or use a length reloaded after validation.
    uint64_t words[2];
    memcpy(words, r->base + 16 * id, sizeof words);
    unsigned size = (uint32_t)words[1];
    size_t offset = r->data + r->stride * id;
    if (words[0] != r->dma + offset ||
        (q->tx ? (words[1] >> 32) != 0 || size < NET_HEADER + 14 || size > r->stride
               : words[1] != (UINT64_C(2) << 32) + r->stride)) return -1;
    buf->data = r->base + offset;
    buf->size = size;
    buf->id = id;
    return 1;
}
static void net_complete(struct net_queue *q, unsigned id, unsigned bytes) {
    unsigned slot = q->cursor & (q->ring.count - 1);
    uint32_t entry[2] = {id, bytes};
    memcpy(q->ring.base + q->ring.used + 4 + 8 * slot, entry, sizeof entry);
    ++q->cursor;
    ++q->frames;
}
static void net_publish(struct net_queue *q) {
    net_store(net_flags(q) + 1, q->cursor);
}
