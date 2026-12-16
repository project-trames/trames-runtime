// SPDX-License-Identifier: GPL-3.0-or-later
// The RAM file is a prefix, never a dump of the unused heap. Reserve the
// fourth GiB for devices. Both monitor buffers and supervisor VAs are dense.
#define LOW_RAM (UINT64_C(3) << 30)
#define HIGH_IPA (UINT64_C(4) << 30)
#define BOARD_LAYOUT UINT64_C(0x54524d534d454d32)
static size_t low_bytes(size_t ram) { return ram < LOW_RAM ? ram : LOW_RAM; }

static int valid_prefix(const uint64_t *h, size_t size) {
    if (h[6] != BOARD_LAYOUT) {
#ifdef ARM_RESIDENT
        if (h[6] != UINT64_C(0x54524d534d454d33)) return 0;
#else
        return 0;
#endif
    }
    return h[2] == size && size >= 0x200000 &&
           !(size & 4095) && !(h[5] & 4095) && h[5] <= size - 8192 &&
           h[3] >= 0x200000 && h[3] <= h[5] && h[4] <= h[5] - h[3];
}

static size_t session_size(FILE *image, uint64_t limit) {
    uint64_t h[7];
    if (!image || fseek(image, 0x100000, SEEK_SET) ||
        fread(h, 1, sizeof h, image) != sizeof h || fseek(image, 0, SEEK_SET) ||
        h[2] > limit || !valid_prefix(h, h[2])) return 0;
    return h[2];
}
static int read_session(void *ram, FILE *image, size_t size) {
    const uint64_t *h = (const uint64_t *)ram + 0x100000 / 8;
    size_t bytes = fread(ram, 1, 0x200000, image);
    if (bytes != 0x200000 || !valid_prefix(h, size)) return 0;
    size_t tail = h[5] - bytes;
    return fread((unsigned char *)ram + bytes, 1, tail, image) == tail &&
           fgetc(image) == EOF && !ferror(image);
}
static int valid_output(const uint64_t *h, size_t size) {
    for (unsigned i = 7; i <= 9; i += 2)
        if (h[i+1] > size || h[i] > size - h[i+1]) return 0;
    return 1;
}
static void report_memory(const uint64_t *h, size_t size) {
    printf("RAM bytes=%llu heap=%llu reserved=%llu peak=%llu\n",
           (unsigned long long)size, (unsigned long long)h[13],
           (unsigned long long)h[14], (unsigned long long)h[15]);
}
