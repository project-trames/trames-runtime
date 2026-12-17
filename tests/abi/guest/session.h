// SPDX-License-Identifier: GPL-3.0-or-later
// Immutable test image plus a finite RAM grant. No user pointers are taken
// from registers: the supervisor publishes checked physical output intervals.
#ifdef _WIN32
#include <bcrypt.h>
#include <fcntl.h>
#include <io.h>
#pragma comment(lib, "bcrypt.lib")
#else
#include <sys/random.h>
#endif

#include "session_memory.h"
#define DIRECT_LIMIT ((UINT64_C(1) << 47) - (UINT64_C(1) << 39))
static int replenish(void *ram, unsigned cpu) {
    unsigned char *page = (unsigned char *)ram + entropy_page(cpu);
#ifdef _WIN32
    return BCryptGenRandom(NULL, page, 4096, BCRYPT_USE_SYSTEM_PREFERRED_RNG) == 0;
#else
    size_t n = 0;
    while (n < 4096) {
        ssize_t size = getrandom(page + n, 4096 - n, 0);
        if (size < 0 && errno == EINTR) continue;
        if (size <= 0) return 0;
        n += (size_t)size;
    }
    return 1;
#endif
}
static int load_session(void *ram, FILE *image, size_t size) {
    if (!read_session(ram, image, size, UINT64_C(0xffff800000000000))) return 0;
#ifdef SESSION_WATCHDOG_MS
    ((uint64_t *)ram)[0x100000 / 8 + 80] = UINT64_C(0x5452414d49444c31);
#endif
    for (unsigned i = 0; i < session_cpus; ++i)
        if (!replenish(ram, i)) return 0;
    return 1;
}
static int session_stop(unsigned cpu, uint32_t result, const unsigned char *ram) {
    if (cpu ? result == (0x41500000u | cpu) : result <= 255) return 1;
    fprintf(stderr, "CPU %u stopped %#x %.3072s\n", cpu, result, ram + 0x100400);
    return 0;
}
static void session_epoch(void *ram) {
    uint64_t *words = (uint64_t *)ram;
    uint64_t *header = words + 0x100000 / 8;
    header[1] = words[0x11f040 / 8];
    header[11] = words[0x11f038 / 8];
    header[12] = words[0x11f028 / 8];
}
static int capture_session(void *ram, size_t size, uint32_t result, double seconds) {
    const unsigned char *p = (const unsigned char *)ram;
    const uint64_t *h = (const uint64_t *)(p + 0x100000);
    const uint64_t *report = h + 64;
    if (h[128]) fprintf(stderr, "diagnostic: %.3072s\n", (const char *)(h + 128));
    if (result > 255 || result != report[3]) return 1;
    if (!valid_output(h, size) || !report_cpus(p)) return 2;
    report_memory(h, size);
    printf("Session exit=%u faults=%llu preempt=%llu idle=%llu bytes=%llu ns=%.0f\n",
           result, (unsigned long long)report[0], (unsigned long long)report[1],
           (unsigned long long)report[2], (unsigned long long)(h[7]+h[9]), seconds*1e9);
    printf("CAPTURE %u %llu %llu\n", result, (unsigned long long)h[7], (unsigned long long)h[9]);
    for (int i = 7; i <= 9; i += 2) {
        if (fwrite(p+h[i+1], 1, h[i], stdout) != h[i]) return 2;
    }
    return fflush(stdout) != 0;
}

#ifdef SESSION_WATCHDOG_MS
// Diagnostic builds only. Read the cached topology, never a guest pointer.
// Samples describe the last decision on each CPU, not a concurrent queue
// snapshot. The raw start and deadline values use the guest counter epoch.
static void report_idle(const unsigned char *ram) {
    for (unsigned cpu = 0; cpu < session_cpus; ++cpu) {
        size_t base = session_cpus == 1 ? 0x100000 + 81 * 8 : cpu_top(cpu) + 8192 + 64;
        const volatile uint64_t *r = (const volatile uint64_t *)(ram + base);
        unsigned long long v[12];
        for (unsigned n = 0; n < 12; ++n) v[n] = r[n];
        if (!v[1]) continue;
        if (r[0] != v[0] || r[1] != v[1]) {
            fprintf(stderr, "IDLE cpu=%u changing\n", cpu);
            continue;
        }
        const char *kind = v[0] == 1 ? "executor" : v[0] == 2 ? "control" :
                           v[0] == 3 ? "resource" : v[0] == 4 ? "queue" : "returned";
        fprintf(stderr, "IDLE cpu=%u kind=%s seq=%llu start=%llu until=%llu entries=%llu "
                "kicks=%llu/%llu running=%#llx sleeping=%#llx ready=%llu contended=%#llx completing=%llu\n",
                cpu, kind, v[1], v[2], v[3], v[4], v[5], v[11], v[6], v[7], v[8], v[9], v[10]);
    }
}
#endif
