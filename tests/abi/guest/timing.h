// SPDX-License-Identifier: GPL-3.0-or-later
// Scale guest TSC samples by the host's wall time and TSC over the same
// vCPU run. Record both spans so a clock mismatch is visible to the reader.
#include <stdint.h>
#ifdef _WIN32
#include <intrin.h>
static double now_seconds(void) {
    LARGE_INTEGER now, hz;
    QueryPerformanceFrequency(&hz);
    QueryPerformanceCounter(&now);
    return (double)now.QuadPart / (double)hz.QuadPart;
}
#else
#include <time.h>
#include <x86intrin.h>
static double now_seconds(void) {
    struct timespec now;
    clock_gettime(CLOCK_MONOTONIC_RAW, &now);
    return (double)now.tv_sec + (double)now.tv_nsec / 1e9;
}
#endif

static void set_epoch(void *ram) {
#ifdef _WIN32
    FILETIME ft;
    GetSystemTimePreciseAsFileTime(&ft);
    uint64_t ticks = ((uint64_t)ft.dwHighDateTime << 32) | ft.dwLowDateTime;
    uint64_t ns = (ticks - 116444736000000000ULL) * 100;
#else
    struct timespec wall;
    clock_gettime(CLOCK_REALTIME, &wall);
    uint64_t ns = (uint64_t)wall.tv_sec * 1000000000 + wall.tv_nsec;
#endif
    ((uint64_t *)ram)[0x11f040 / 8] = ns;
}

struct stamp {
    double wall;
    uint64_t tsc;
};

static struct stamp sample(void) {
    struct stamp s;
    s.wall = now_seconds();
    _mm_lfence();
    s.tsc = __rdtsc();
    _mm_lfence();
    return s;
}

static void report(void *ram, struct stamp start, struct stamp end) {
    if (((const uint64_t *)ram)[0x11f008 / 8] == 1) {
        const unsigned char *console = (const unsigned char *)ram + 0x6000;
        uint32_t n = *(const uint32_t *)console;
        if (n > 4092) { puts("invalid console length"); return; }
        const uint64_t *heap = (const uint64_t *)ram + 0xa000 / 8;
        printf("HEAP %llu %llu %llu\n", (unsigned long long)heap[0],
               (unsigned long long)heap[1], (unsigned long long)heap[2]);
        const uint64_t *futex = (const uint64_t *)ram + 0xa220 / 8;
        printf("FUTEX %llu %llu %llu %llu %llu %llu\n", (unsigned long long)futex[0],
               (unsigned long long)futex[1], (unsigned long long)futex[2],
               (unsigned long long)futex[3], (unsigned long long)futex[4],
               (unsigned long long)futex[5]);
        if (((const uint64_t *)ram)[0x11f060 / 8]) {
            const uint64_t *wait = (const uint64_t *)ram + 0xa250 / 8;
            printf("CONTENDED %llu %llu %llu %llu\n", (unsigned long long)wait[0],
                   (unsigned long long)wait[1], (unsigned long long)wait[2],
                   (unsigned long long)wait[3]);
        }
        const uint64_t *timer = (const uint64_t *)ram + 0xa020 / 8;
        printf("TIMER %llu %llu %llu\n",
               (unsigned long long)((const uint64_t *)ram)[0x11f028 / 8],
               (unsigned long long)timer[0], (unsigned long long)timer[1]);
        printf("IDLE %llu %llu\n", (unsigned long long)timer[2],
               (unsigned long long)((const uint64_t *)ram)[0x11f038 / 8]);
        printf("CLOCK %.0f %llu\n", (end.wall - start.wall) * 1e9,
               (unsigned long long)(end.tsc - start.tsc));
        if (((const uint64_t *)ram)[0x11f020 / 8] == 1) {
            const uint64_t *prep = (const uint64_t *)ram + 0x9000 / 8;
            printf("PREPARE %llu %llu\n", (unsigned long long)prep[0],
                   (unsigned long long)prep[1]);
        }
        printf("OUTPUT ");
        for (uint32_t i = 0; i < n; ++i) printf("%02x", (unsigned)console[4+i]);
        putchar('\n');
        return;
    }
    const uint64_t *ticks = (const uint64_t *)((char *)ram + 0x190000);
    const unsigned char *stack = (const unsigned char *)ram + 0xf0000;
    unsigned untouched = 0;
    while (untouched < 65536 && stack[untouched] == 0xa5) ++untouched;
    printf("INTERRUPTED rip=%#llx stack_written=%u\n",
           (unsigned long long)ticks[511], 65536 - untouched);
    printf("SPAN %.0f %llu %llu\n", (end.wall - start.wall) * 1e9,
           (unsigned long long)(end.tsc - start.tsc),
           (unsigned long long)(ticks[1] - ticks[0]));
    for (int i = 0; i < 101; ++i) {
        printf("ROW %llu %llu %llu\n", (unsigned long long)ticks[2 + 3*i],
               (unsigned long long)ticks[3 + 3*i], (unsigned long long)ticks[4 + 3*i]);
    }
}

static int report_smp(void *ram, uint32_t peer_result) {
    const uint64_t *rows = (const uint64_t *)ram + 0xa100 / 8;
    for (unsigned i = 0; i < 2; ++i) {
        const uint64_t *r = rows + i * 6;
        printf("CPU %u", i);
        for (unsigned j = 0; j < 6; ++j) printf(" %llu", (unsigned long long)r[j]);
        putchar('\n');
    }
    const uint32_t *tasks = (const uint32_t *)ram + 0xa1a0 / 4;
    printf("REMOTE %u %u %u %u\n", tasks[0], tasks[1], tasks[2], tasks[3]);
    const uint32_t *balance = (const uint32_t *)ram + 0xa270 / 4;
    printf("BALANCE %u %u %u\n", balance[0], balance[1], balance[2]);
    const uint64_t *shared = (const uint64_t *)ram + 0xa1c0 / 8;
    printf("SHARED %llu %llu %llu %llu\n", (unsigned long long)shared[0],
           (unsigned long long)shared[1], (unsigned long long)shared[2],
           (unsigned long long)shared[3]);
    printf("RETRY %llu %llu\n", (unsigned long long)shared[4],
           (unsigned long long)shared[5]);
    const uint64_t *tlb = (const uint64_t *)ram + 0xa180 / 8;
    printf("TLB %llu %llu %llu\n", (unsigned long long)tlb[0],
           (unsigned long long)tlb[1], (unsigned long long)tlb[2]);
    return peer_result == 0x4d350100 && rows[0] == 0x100000 &&
           rows[6] == 0xd0000 && rows[1] != rows[7] &&
           rows[2] == ((uint64_t *)ram)[0x11f048 / 8] && rows[2] == rows[8];
}
