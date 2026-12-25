// SPDX-License-Identifier: GPL-3.0-or-later
// Two dense passes, then two sparse passes through a fresh file. Run the
// same binary on Linux and Session. Report timings and actual file blocks.
#include "arm_probe.h"

#define SIZE (100L << 20)
#define WRITE(p, v) for (long j = 0; j < SIZE; j += stride) (p)[j] = (v)
#define READ(p, v) do { \
    long sum = 0; \
    for (long j = 0; j < SIZE; j += stride) sum += (p)[j]; \
    check(sum == (SIZE / stride) * (v)); \
} while (0)
#define TIME(code) do { \
    long start = now(); \
    check(start > 0); \
    code; \
    long end = now(); \
    check(end > start); \
    samples[n++] = end - start; \
} while (0)

static long now(void) {
    long ts[2];
    if (call(113, 1, ts, 0)) return -1;
    return ts[0] * 1000000000L + ts[1];
}
static long samples[4 * 13];
int main(void) {
    int n = 0;
    for (int i = 0; i < 4; ++i) {
        const long stride = i < 2 ? 4096 : 65536;
        volatile unsigned char *p = (void *)six(222, 0, SIZE, 3, 0x22, -1, 0);
        check((long)p > 0);
        TIME(WRITE(p, 1));
        TIME(WRITE(p, 2));
        TIME(check(!call(215, p, SIZE, 0)));

        long fd = call(279, "touch", 0, 0);
        check(fd >= 0 && !call(46, fd, SIZE, 0));
        volatile unsigned char *a = (void *)six(222, 0, SIZE, 3, 1, fd, 0);
        volatile unsigned char *b = (void *)six(222, 0, SIZE, 3, 1, fd, 0);
        volatile unsigned char *c = (void *)six(222, 0, SIZE, 3, 1, fd, 0);
        check((long)a > 0 && (long)b > 0 && (long)c > 0);
        TIME(WRITE(a, 3));
        TIME(WRITE(a, 4));
        TIME(WRITE(b, 5));
        TIME(WRITE(b, 6));
        READ(a, 6);
        TIME(READ(c, 6));
        TIME(READ(c, 6));
        TIME(WRITE(c, 7));
        READ(a, 7);
        TIME(check(!call(215, c, SIZE, 0)));
        check(!call(215, b, SIZE, 0));
        check(!call(215, a, SIZE, 0));
        // statx(AT_EMPTY_PATH, STATX_BLOCKS) after all mappings are gone.
        // Use the same 512-byte units across both Linux ABIs.
        word stats[32];
        check(!six(291, fd, "", 0x1000, 0x400, stats, 0) && (stats[0] & 0x400));
        TIME(closefd(fd));
        samples[n++] = stats[6];
    }
    check(n == sizeof(samples) / sizeof(*samples));
    check(call(64, 1, samples, sizeof(samples)) == sizeof(samples));
    return 0;
}
