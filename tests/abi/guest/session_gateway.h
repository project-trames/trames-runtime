// SPDX-License-Identifier: GPL-3.0-or-later
// The existing monitor loop services native egress directly. No extra forwarding thread or per-packet VM control protocol.
typedef void (*net_receive_fn)(const unsigned char *, const unsigned char *, size_t, const unsigned char *);
extern void *session_net_open(const void *device);
extern void session_net_tcp_gso(void *);
extern int session_net_send_parts(void *, const unsigned char *, size_t, net_receive_fn);
extern void session_net_poll_parts(void *, net_receive_fn);
extern int session_net_wait(const void *, intptr_t, intptr_t, intptr_t);
extern void session_net_close(void *);
static void *net_owner;
static int net_tcp_gso;
#ifdef SESSION_NET_STATS
static unsigned long long net_gso_rx, net_gso_tx, net_gso_rx_bytes, net_gso_tx_bytes;
#endif
static void net_invalid(const char *reason);
static void net_kick(void);

static void gateway_receive(const unsigned char *eth, const unsigned char *payload,
                            size_t size, const unsigned char *header) {
    if (size > net_rx.ring.stride - NET_HEADER - 14 || (header && !net_tcp_gso))
        net_invalid("gateway packet");
    size_t length = 14 + size;
    struct net_buffer buf;
    int ready = net_next(&net_rx, &buf, NET_DROP);
    if (ready < 0) net_invalid("receive descriptor");
    // No receive buffers posted. Drop at the device rather than allowing
    // an idle guest to grow a host-side queue without bound.
    if (!ready) return;
#ifdef SESSION_NET_STATS
    if (header) {
        ++net_gso_rx;
        net_gso_rx_bytes += length;
    }
#endif
    if (header) memcpy(buf.data, header, NET_HEADER);
    else memset(buf.data, 0, NET_HEADER);
    memcpy(buf.data + NET_HEADER, eth, 14);
    memcpy(buf.data + NET_HEADER + 14, payload, size);
    net_complete(&net_rx, buf.id, NET_HEADER + (unsigned)length);
}

// Both directions publish once per batch. Only TX waits for descriptors.
// RX retains no pending frame, so it stays suppressed for the whole grant.
// Bound each turn by the ring depth to service CPU exit and console events.
static int gateway_turn(void) {
    unsigned long long received = net_rx.frames;
    uint16_t *words = net_gso_words(&net_tx);
    if (words && !net_tcp_gso && net_load(words + 1) == 0x5347) {
        session_net_tcp_gso(net_owner);
        net_tcp_gso = 1;
    }
    net_store(net_flags(&net_tx), 1);
    unsigned n = 0;
    for (; n < net_tx.ring.count; ++n) {
        struct net_buffer buf;
        int ready = net_next(&net_tx, &buf, NET_WAIT);
        if (ready < 0) net_invalid("transmit descriptor");
        if (!ready) break;
        // Snapshot the header and its payload together before validation.
        // The negotiated stride and net_next bound this host-only buffer.
        unsigned char copy[NET_GSO_STRIDE];
        memcpy(copy, buf.data, buf.size);
        if (!session_net_send_parts(net_owner, copy, buf.size, gateway_receive))
            net_invalid("invalid or unnegotiated offload");
#ifdef SESSION_NET_STATS
        if (copy[1]) {
            ++net_gso_tx;
            net_gso_tx_bytes += buf.size - NET_HEADER;
        }
#endif
        net_complete(&net_tx, buf.id, 0);
    }
    session_net_poll_parts(net_owner, gateway_receive);
    if (n) net_publish(&net_tx);
    if (n == net_tx.ring.count) net_kick();
    if (received != net_rx.frames) net_publish(&net_rx);
    return n || received != net_rx.frames;
}
