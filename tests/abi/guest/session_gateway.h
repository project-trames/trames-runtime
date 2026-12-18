// SPDX-License-Identifier: GPL-3.0-or-later
// The existing monitor loop services native egress directly. No listening
// address, extra forwarding thread or per-packet VM control protocol.
typedef void (*net_receive_fn)(const unsigned char *, size_t);
extern void *session_net_open(void);
extern void session_net_send(void *, const unsigned char *, size_t, net_receive_fn);
extern void session_net_poll(void *, net_receive_fn);
extern int session_net_wait(const void *, intptr_t, intptr_t, intptr_t);
extern void session_net_close(void *);
static void *net_owner;
static void net_invalid(const char *reason);
static void net_kick(void);

static void gateway_receive(const unsigned char *data, size_t length) {
    if (length < 14 || length > NET_FRAME) net_invalid("gateway packet");
    struct net_buffer buf;
    int ready = net_next(&net_rx, &buf, NET_DROP);
    if (ready < 0) net_invalid("receive descriptor");
    // No receive buffers posted. Drop at the device rather than allowing
    // an idle guest to grow a host-side queue without bound.
    if (!ready) return;
    memset(buf.data, 0, NET_HEADER);
    memcpy(buf.data + NET_HEADER, data, length);
    net_complete(&net_rx, buf.id, NET_HEADER + (unsigned)length);
}

// Both directions publish once per batch. Only TX waits for descriptors.
// RX retains no pending frame, so it stays suppressed for the whole grant.
// Bound each turn by the ring depth to service CPU exit and console events.
static int gateway_turn(void) {
    unsigned long long received = net_rx.frames;
    net_store(net_flags(&net_tx), 1);
    unsigned n = 0;
    for (; n < net_tx.ring.count; ++n) {
        struct net_buffer buf;
        int ready = net_next(&net_tx, &buf, NET_WAIT);
        if (ready < 0) net_invalid("transmit descriptor");
        if (!ready) break;
        if (buf.data[0] || buf.data[1]) net_invalid("unnegotiated offload");
        unsigned char copy[NET_FRAME];
        unsigned len = buf.size - NET_HEADER;
        memcpy(copy, buf.data + NET_HEADER, len);
        session_net_send(net_owner, copy, len, gateway_receive);
        net_complete(&net_tx, buf.id, 0);
    }
    session_net_poll(net_owner, gateway_receive);
    if (n) net_publish(&net_tx);
    if (n == net_tx.ring.count) net_kick();
    if (received != net_rx.frames) net_publish(&net_rx);
    return n || received != net_rx.frames;
}
