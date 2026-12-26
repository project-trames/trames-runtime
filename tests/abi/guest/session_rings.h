// SPDX-License-Identifier: GPL-3.0-or-later
// Shared board layout for vhost and userspace devices. Call once after
// validating the boot prefix, before releasing any processor.
struct net_layout {
    unsigned char *base;
    uint64_t dma;
    size_t avail, used, data, span;
    unsigned count, stride;
};
enum { NET_STRIDE = 2048, NET_GSO_STRIDE = 65536, NET_HEADER = 10, NET_FRAME = NET_STRIDE - NET_HEADER };

static int net_depth(unsigned n) {
    return n && n <= 32768 && !(n & (n - 1));
}
static size_t net_align(size_t n) { return (n + 4095) & ~(size_t)4095; }

static struct net_layout net_reserve_stride(void *ram, unsigned count, unsigned stride) {
    uint64_t *h = (uint64_t *)((unsigned char *)ram + 0x100000);
    if (h[19] || !net_depth(count) || (stride != NET_STRIDE && stride != NET_GSO_STRIDE)) exit(2);
    struct net_layout r;
    r.count = count;
    r.stride = stride;
    r.avail = 16 * count;
    r.used = net_align(r.avail + 6 + 2 * count);
    r.data = net_align(r.used + 6 + 8 * count);
    r.span = net_align(r.data + (size_t)stride * count);
    size_t start = h[5];
    if (start < LOW_RAM && 2 * r.span > LOW_RAM - start) start = LOW_RAM;
    if (start > h[2] - 8192 || 2 * r.span > h[2] - 8192 - start) {
        fprintf(stderr, "insufficient memory for net queues\n");
        exit(2);
    }
    r.base = (unsigned char *)ram + start;
    r.dma = start < LOW_RAM ? start : start + HIGH_IPA - LOW_RAM;
    h[5] = start + 2 * r.span;
    h[19] = UINT64_C(0x54524d534e455431);
    h[20] = start;
    h[21] = count;
    h[22] = stride;
    return r;
}
static struct net_layout net_reserve(void *ram, unsigned count) {
    return net_reserve_stride(ram, count, NET_STRIDE);
}
