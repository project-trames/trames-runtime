// SPDX-License-Identifier: GPL-3.0-or-later
// A ready word transfers ownership of its lanes to the device loop.
enum { DISK_HEADER_WORDS = 16, DISK_PAGE_BYTES = 4096, DISK_RANGE_BYTES = 64 * 1024 };

// Writes own one header and one contiguous byte range. Only the first
// lane has a ready/completion bit. No range may consume a neighbour's
// request, extend into another bitmap word or exceed the physical grant.
static size_t disk_write_window(uint64_t len, size_t available, unsigned bit, uint64_t bits) {
    if (!len || len > DISK_RANGE_BYTES) return 0;
    size_t bytes = DISK_HEADER_WORDS * sizeof(uint64_t) + (size_t)len;
    size_t lanes = (bytes + PAGE_LANE - 1) / PAGE_LANE;
    if (lanes > available || lanes > 64 - bit) return 0;
    uint64_t mask = (UINT64_C(1) << lanes) - 1;
    return ((bits >> bit) & mask) == 1 ? bytes : 0;
}

// Adjacent private READ_ONCE packets can share one lookup and host read.
// Keep the original per-page owners, errors and completion bitmap unchanged.
static unsigned disk_read_run(unsigned char *first, size_t available, uint64_t ready) {
    if (available < 2 || (ready & 3) != 3) return 0;
    // Request = op, handle, args[3], key[3], target[3]. Only the file offset
    // may vary. Restrict merging to ordinary private data, never exports.
    uint64_t head[DISK_HEADER_WORDS];
    memcpy(head, first, sizeof head);
    if (head[0] != 29 || head[1] || head[3] || head[4] || head[5] != 4 ||
        head[7] || head[8] || head[9] || head[10] || head[11] != DISK_PAGE_BYTES) return 0;
    size_t bytes = DISK_PAGE_BYTES;
    unsigned n = 1;
    for (; n < DISK_RANGE_BYTES / DISK_PAGE_BYTES && n < available && (ready & (UINT64_C(1) << n)); ++n) {
        uint64_t next[12];
        memcpy(next, first + n * PAGE_LANE, sizeof next);
        if (head[2] > UINT64_MAX - bytes || next[2] != head[2] + bytes ||
            !next[11] || next[11] > DISK_PAGE_BYTES) break;
        next[2] = head[2];
        if (memcmp(head, next, 11 * sizeof(uint64_t))) break;
        bytes += (size_t)next[11];
        if (next[11] < DISK_PAGE_BYTES) {
            ++n;
            break;
        }
    }
    if (n == 1 || head[2] > UINT64_MAX - (bytes - 1)) return 0;
    // The Rust device receives an initialized mutable byte slice.
    uint64_t *packet = calloc(1, sizeof head + bytes);
    if (!packet) return 0;
    memcpy(packet, head, sizeof head);
    packet[11] = bytes;
    session_disk_submit(disk_device, packet, sizeof head + bytes);
    // A short read or error on a neighbour says nothing about the demand
    // page. Resolve each original request independently in this case.
    if (packet[12] || packet[13] != bytes) {
        free(packet);
        return 0;
    }
    const unsigned char *src = (const unsigned char *)(packet + DISK_HEADER_WORDS);
    for (unsigned i = 0; i < n; ++i) {
        size_t count = bytes < DISK_PAGE_BYTES ? bytes : DISK_PAGE_BYTES;
        unsigned char *dst = first + i * PAGE_LANE;
        uint64_t reply[4] = {0, count, 0, 0};
        memcpy(dst + sizeof head, src, count);
        memcpy(dst + 12 * sizeof(uint64_t), reply, sizeof reply);
        src += count;
        bytes -= count;
    }
    free(packet);
    return n;
}
