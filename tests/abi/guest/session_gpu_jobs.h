// SPDX-License-Identifier: GPL-3.0-or-later
// Controlled pending replies for session_gpu_jobs.c. The single probe
// thread owns one job at a time. No native Vulkan device is required.
#ifndef _WIN32
#include <time.h>
#endif
static uint64_t job_ms(void) {
#ifdef _WIN32
    LARGE_INTEGER tick, freq;
    if (!QueryPerformanceCounter(&tick) || !QueryPerformanceFrequency(&freq)) exit(2);
    return (uint64_t)tick.QuadPart * 1000 / (uint64_t)freq.QuadPart;
#else
    struct timespec t;
    if (clock_gettime(CLOCK_MONOTONIC, &t)) exit(2);
    return (uint64_t)t.tv_sec * 1000 + (uint64_t)t.tv_nsec / 1000000;
#endif
}
static int job_probe(uint64_t *p) {
    static uint64_t until;
    if (p[1] == 2 && p[4] == 2 && p[5] == 0x12345678) {
        fprintf(stderr, "TEST begin token=%llu\n", (unsigned long long)p[3]);
        until = job_ms() + 45;
        p[3] = 0x12345678;
        p[24] = 2;
        p[25] = 0;
        p[26] = 50000000;
        // Inject a legacy hint for another context with the same bit.
        gpu_irq((uint32_t)((p[2] + 64) % 64));
        return 1;
    }
    if (p[1] == 3 && p[3] == 0x12345678) {
        int early = job_ms() < until;
        fprintf(stderr, "TEST early=%d\n", early);
        p[24] = early ? 2 : 1;
        p[25] = 0;
        p[26] = 50000000;
        return 1;
    }
    return 0;
}
