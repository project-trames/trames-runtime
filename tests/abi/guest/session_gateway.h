// SPDX-License-Identifier: GPL-3.0-or-later
// The monitor observes native readiness. A vCPU handling a TX doorbell
// can service that pair concurrently with a turn on any other pair.
typedef int (*net_receive_fn)(uint16_t, const unsigned char *, const unsigned char *, size_t, const unsigned char *);
extern void *session_net_open(const void *device, uint16_t, void **);
extern void session_net_tcp_gso(void *);
extern void session_net_udp_gso(void *);
extern int session_net_send_parts(void *, const unsigned char *, size_t);
extern void session_net_poll_parts(void *, uint16_t, net_receive_fn);
extern int session_net_wait(const void *, intptr_t, intptr_t, intptr_t);
extern size_t session_net_finish(const void *);
extern void session_net_close(void *);
static void *net_owner;
static void net_invalid(const char *reason);
static void net_kick(void);
static void net_irq(void);

struct gateway_pair {
    struct net_queue rx, tx;
    int tcp_gso, udp_gso;
#ifdef _MSC_VER
    volatile long busy;
#else
    int busy;
#endif
#ifdef SESSION_NET_STATS
    unsigned long long gso_rx, gso_tx, gso_rx_bytes, gso_tx_bytes, direct, no_buffer;
    unsigned long long udp_rx, udp_tx, udp_rx_packets, udp_tx_packets;
#endif
};
static struct gateway_pair gateway[NET_MAX_PAIRS];
static void *net_engine[NET_MAX_PAIRS];
static unsigned net_first;
static enum net_empty gateway_rx_empty;

static void gateway_open(struct net_layout r, enum net_empty rx_empty, int udp) {
    gateway_rx_empty = rx_empty;
    net_owner = session_net_open(disk_device, (uint16_t)net_pairs, net_engine);
    if (!net_owner) net_invalid("gateway initialization");
    for (unsigned i = 0; i < net_pairs; ++i) {
        struct gateway_pair *pair = &gateway[i];
        pair->rx = net_queue_at(r, 2 * i);
        pair->tx = net_queue_at(r, 2 * i + 1);
        if (r.stride == NET_GSO_STRIDE) {
            uint16_t *words = net_gso_words(&pair->tx);
            if (!words) net_invalid("offload offer");
            // The boot image advertises UDP before any vCPU runs. Fix
            // the map once for all queues, even for fragment handoffs
            // that precede the first TX doorbell on the target pair.
            pair->udp_gso = udp;
            if (udp) session_net_udp_gso(net_engine[i]);
            net_store(words + 2, udp ? 0x5544 : 0);
            net_store(words + 1, 0);
            net_store(words, 0x5453);
        }
    }
}

#ifdef SESSION_NET_STATS
static unsigned gateway_datagrams(const unsigned char *header, size_t length) {
    unsigned start = header[2] | ((unsigned)header[3] << 8);
    unsigned size = header[4] | ((unsigned)header[5] << 8);
    return start < length && size ? (unsigned)((length - start + size - 1) / size) : 0;
}
#endif
static int gateway_receive(uint16_t index, const unsigned char *eth, const unsigned char *payload,
                            size_t size, const unsigned char *header) {
    // The pair index came from gateway_turn_pair and is echoed by Rust.
    struct gateway_pair *pair = &gateway[index];
    if (size > pair->rx.ring.stride - NET_HEADER - 14 ||
        (header && !(header[1] == 5 ? pair->udp_gso : pair->tcp_gso)))
        net_invalid("gateway packet");
    size_t length = 14 + size;
    struct net_buffer buf;
    int ready = net_next(&pair->rx, &buf, gateway_rx_empty);
    if (ready < 0) net_invalid("receive descriptor");
    // If the driver supports refill notifications, the monitor keeps
    // the suffix of one bounded turn after arming the RX doorbell.
    if (!ready) {
#ifdef SESSION_NET_STATS
        ++pair->no_buffer;
#endif
        return gateway_rx_empty == NET_DROP;
    }
#ifdef SESSION_NET_STATS
    if (header && header[1] == 5) {
        ++pair->udp_rx;
        pair->udp_rx_packets += gateway_datagrams(header, length);
    } else if (header) {
        ++pair->gso_rx;
        pair->gso_rx_bytes += length;
    }
#endif
    if (header) memcpy(buf.data, header, NET_HEADER);
    else memset(buf.data, 0, NET_HEADER);
    memcpy(buf.data + NET_HEADER, eth, 14);
    memcpy(buf.data + NET_HEADER + 14, payload, size);
    net_complete(&pair->rx, buf.id, NET_HEADER + (unsigned)length);
    return 1;
}

// The busy bit protects both device cursors, the negotiated flag and
// the unique Rust data handle. Never spin or wait for another CPU. A
// concurrent doorbell always reaches the monitor after the inline turn.
static int gateway_turn_pair(uint16_t index, int direct) {
    struct gateway_pair *pair = &gateway[index];
#ifdef _MSC_VER
    if (_InterlockedCompareExchange(&pair->busy, 1, 0)) return 0;
#else
    if (__atomic_exchange_n(&pair->busy, 1, __ATOMIC_ACQUIRE)) return 0;
#endif
    void *owner = net_engine[index];
    struct net_queue *tx = &pair->tx;
    if (gateway_rx_empty == NET_WAIT) net_store(net_flags(&pair->rx), 1);
    unsigned long long received = pair->rx.frames;
    uint16_t *words = net_gso_words(tx);
    if (words && !pair->tcp_gso && net_load(words + 1) == 0x5347) {
        session_net_tcp_gso(owner);
        pair->tcp_gso = 1;
    }
    net_store(net_flags(tx), 1);
    unsigned n = 0;
    for (; n < tx->ring.count; ++n) {
        struct net_buffer buf;
        int ready = net_next(tx, &buf, NET_WAIT);
        if (ready < 0) net_invalid("transmit descriptor");
        if (!ready) break;
        // The first avail.idx may have been published after the offer
        // check above. Its acquire now covers the matching guest ACK.
        if (words && !pair->tcp_gso && net_load(words + 1) == 0x5347) {
            session_net_tcp_gso(owner);
            pair->tcp_gso = 1;
        }
        // Take one immutable host snapshot, including the offload header.
        unsigned char copy[NET_GSO_STRIDE];
        memcpy(copy, buf.data, buf.size);
        if (!session_net_send_parts(owner, copy, buf.size))
            net_invalid("invalid or unnegotiated offload");
#ifdef SESSION_NET_STATS
        if (copy[1] == 5) {
            ++pair->udp_tx;
            pair->udp_tx_packets += gateway_datagrams(copy, buf.size - NET_HEADER);
        } else if (copy[1]) {
            ++pair->gso_tx;
            pair->gso_tx_bytes += buf.size - NET_HEADER;
        }
        if (direct) ++pair->direct;
#endif
        net_complete(tx, buf.id, 0);
    }
    session_net_poll_parts(owner, index, gateway_receive);
    if (n) net_publish(tx);
    int full = n == tx->ring.count;
    int rx = received != pair->rx.frames;
    if (rx) net_publish(&pair->rx);
#ifdef _MSC_VER
    _InterlockedExchange(&pair->busy, 0);
#else
    __atomic_store_n(&pair->busy, 0, __ATOMIC_RELEASE);
#endif
    if (full && !direct) net_kick();
    return n || rx;
}

// Keep a short doorbell asynchronous. A burst of four pending descriptors
// can amortize the native readiness check on the notifying vCPU. Only
// shared indices are sampled here. Recheck ownership and the actual
// descriptors in gateway_turn_pair even when this hint is stale.
static int gateway_assist(unsigned index) {
    const struct net_layout *r = &gateway[index].tx.ring;
    uint16_t avail = net_load((uint16_t *)(r->base + r->avail + 2));
    uint16_t used = net_load((uint16_t *)(r->base + r->used + 2));
    return (uint16_t)(avail - used) >= 4;
}

static int gateway_turn(void) {
    int changed = 0;
    for (unsigned n = 0; n < net_pairs; ++n)
        changed |= gateway_turn_pair((uint16_t)((net_first + n) % net_pairs), 0);
    net_first = (net_first + 1) % net_pairs;
    return changed;
}

static void gateway_close(void) {
    if (!net_owner) return;
    size_t remaining = session_net_finish(net_owner);
    if (remaining)
        fprintf(stderr, "Ethernet shutdown with %zu bytes still blocked on host sockets\n", remaining);
    for (unsigned i = 0; i < net_pairs; ++i) {
#ifdef SESSION_NET_STATS
        struct gateway_pair *p = &gateway[i];
        fprintf(stderr, "Ethernet pair=%u pairs=%u rx=%llu tx=%llu direct=%llu no_buffer=%llu refill=%d\n",
                i, net_pairs, p->rx.frames, p->tx.frames, p->direct, p->no_buffer, gateway_rx_empty == NET_WAIT);
        fprintf(stderr, "Ethernet gso=%d rx_batches=%llu tx_batches=%llu rx_bytes=%llu tx_bytes=%llu\n",
                p->tcp_gso, p->gso_rx, p->gso_tx, p->gso_rx_bytes, p->gso_tx_bytes);
        fprintf(stderr, "Ethernet uso=%d rx_batches=%llu tx_batches=%llu rx_datagrams=%llu tx_datagrams=%llu\n",
                p->udp_gso, p->udp_rx, p->udp_tx, p->udp_rx_packets, p->udp_tx_packets);
        net_rx.frames += p->rx.frames;
        net_tx.frames += p->tx.frames;
#endif
        session_net_close(net_engine[i]);
    }
    session_net_close(net_owner);
}
