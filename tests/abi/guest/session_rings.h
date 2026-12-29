// SPDX-License-Identifier: GPL-3.0-or-later
// Shared board layout for vhost and userspace devices. Call once after
// validating the boot prefix, before releasing any processor.
struct net_layout {
    unsigned char *base;
    uint64_t dma;
    size_t avail, used, data, span;
    unsigned count, stride;
};
enum { NET_STRIDE = 2048, NET_GSO_STRIDE = 65536, NET_HEADER = 10, NET_FRAME = NET_STRIDE - NET_HEADER,
       NET_MAX_PAIRS = 64 };

static int net_depth(unsigned n) {
    return n && n <= 32768 && !(n & (n - 1));
}
static size_t net_align(size_t n) { return (n + 4095) & ~(size_t)4095; }

// Both boards retain the two legacy registers. The second range is
// disjoint from the disk, console and display doorbells.
static inline int net_register_index(uint64_t address, uint64_t first, uint64_t extra, unsigned pairs) {
    if (!pairs || pairs > NET_MAX_PAIRS) return -1;
    if (address == first || address == first + 4) return (int)((address - first) / 4);
    if (address < extra || (address - extra) % 4 ||
        (address - extra) / 4 >= 2 * (pairs - 1)) return -1;
    return 2 + (int)((address - extra) / 4);
}

// This driver supports RX refill notifications even on a single pair.
// Older images require a single pair and may never issue a refill kick.
static inline int net_private_v2(const void *ram) {
    uint64_t tag;
    memcpy(&tag, (const unsigned char *)ram + 0x10fe8, sizeof tag);
    return tag == UINT64_C(0x54524d534d513031);
}
static inline int net_private_udp(const void *ram) {
    uint64_t tag;
    memcpy(&tag, (const unsigned char *)ram + 0x10fe0, sizeof tag);
    return net_private_v2(ram) && tag == UINT64_C(0x54524d5355443031);
}
static inline unsigned net_private_pairs(const void *ram) {
    const uint64_t *h = (const uint64_t *)((const unsigned char *)ram + 0x100000);
    if (!net_private_v2(ram) || h[2] < (512ull << 20) || h[16] < 2) return 1;
    // Each pair uses just over 4 MiB, up to one per 128 MiB of boot RAM.
    uint64_t pairs = h[2] >> 27;
    if (pairs > h[16]) pairs = h[16];
    if (pairs > NET_MAX_PAIRS) pairs = NET_MAX_PAIRS;
    return (unsigned)pairs;
}
static struct net_layout net_reserve_pairs(void *ram, unsigned count, unsigned stride, unsigned *pairs) {
    uint64_t *h = (uint64_t *)((unsigned char *)ram + 0x100000);
    if (h[19] || !net_depth(count) || (stride != NET_STRIDE && stride != NET_GSO_STRIDE)
        || !*pairs || *pairs > NET_MAX_PAIRS || (*pairs > 1 && stride != NET_GSO_STRIDE)) exit(2);
    struct net_layout r;
    r.count = count;
    r.stride = stride;
    r.avail = 16 * count;
    r.used = net_align(r.avail + 6 + 2 * count);
    r.data = net_align(r.used + 6 + 8 * count);
    r.span = net_align(r.data + (size_t)stride * count);
    size_t start, bytes;
    for (;;) {
        start = h[5];
        bytes = 2 * r.span * *pairs;
        if (start < LOW_RAM && bytes > LOW_RAM - start) start = LOW_RAM;
        if (h[2] >= 8192 && start <= h[2] - 8192 && bytes <= h[2] - 8192 - start) break;
        if (*pairs > 1) {
            --*pairs;
            continue;
        }
        fprintf(stderr, "insufficient memory for net queues\n");
        exit(2);
    }
    r.base = (unsigned char *)ram + start;
    r.dma = start < LOW_RAM ? start : start + HIGH_IPA - LOW_RAM;
    h[5] = start + bytes;
    h[19] = *pairs == 1 ? UINT64_C(0x54524d534e455431) : UINT64_C(0x54524d534e455432);
    h[20] = start;
    h[21] = count;
    h[22] = stride;
    return r;
}
static struct net_layout net_reserve_stride(void *ram, unsigned count, unsigned stride) {
    unsigned pairs = 1;
    return net_reserve_pairs(ram, count, stride, &pairs);
}
static struct net_layout net_reserve(void *ram, unsigned count) {
    return net_reserve_stride(ram, count, NET_STRIDE);
}
