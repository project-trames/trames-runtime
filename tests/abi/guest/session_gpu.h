// SPDX-License-Identifier: GPL-3.0-or-later
// Optional monitor endpoint. The monitor fixes each lane before starting
// any vCPU, never deriving a host address from a submitted packet.
extern uint64_t session_gpu_version(void);
extern void *session_gpu_open(size_t, void (*)(uint32_t));
extern uint64_t session_gpu_display(void *, void *, size_t);
extern void session_gpu_events(void *, void *);
extern void session_gpu_ring(void *, void *);
extern void session_gpu_extend(void *, size_t);
extern uint64_t session_gpu_memory(void *, void *, size_t, size_t);
extern void *session_gpu_lane(void);
extern void session_gpu_free(void *);
extern void session_gpu_submit(void *, void *, void *, size_t);
extern void session_gpu_close(void *);
extern void session_gpu_enable_queue(void *, void (*)(void));
extern void session_gpu_service(void *);

static void *gpu_device, **gpu_lanes;
static unsigned char *gpu_windows;
static size_t gpu_stride;
#ifdef _WIN32
static WHV_PARTITION_HANDLE gpu_vm;
#elif !defined(__APPLE__)
static int gpu_vm;
#endif
static uint64_t *gpu_ready;
static void gpu_irq(uint32_t slot) {
    // Legacy hints (0..63) and token event groups (64..127) share a physical
    // IRQ through summary bitmaps; WakeRing (128) coalesces via its own state.
    if (slot < 128) {
        uint64_t *summary = gpu_ready + (slot >= 64 ? 3 : 0);
        uint64_t bit = UINT64_C(1) << (slot & 63);
        // A nonempty bitmap already has an interrupt in flight. A racing
        // exchange to zero makes this publication responsible for the next one.
#ifdef _WIN32
        if (InterlockedOr64((volatile LONG64 *)summary, (LONG64)bit)) return;
#else
        if (__atomic_fetch_or(summary, bit, __ATOMIC_RELEASE)) return;
#endif
    }
#ifdef _WIN32
    WHV_INTERRUPT_CONTROL irq = {0};
    irq.Type = WHvX64InterruptTypeFixed;
    irq.Vector = 66;
    if (FAILED(WHvRequestInterrupt(gpu_vm, &irq, sizeof irq))) exit(2);
#elif defined(__APPLE__)
    if (__builtin_available(macOS 15.0, *)) {
        if (hv_gic_set_spi(32, true) != HV_SUCCESS) exit(2);
    } else exit(2);
#elif defined(__aarch64__)
    struct kvm_irq_level line = {
        .irq = (KVM_ARM_IRQ_TYPE_SPI << KVM_ARM_IRQ_TYPE_SHIFT) | 32, .level = 1,
    };
    if (ioctl(gpu_vm, KVM_IRQ_LINE, &line) < 0) exit(2);
    line.level = 0;
    if (ioctl(gpu_vm, KVM_IRQ_LINE, &line) < 0) exit(2);
#else
    struct kvm_msi msi = {.address_lo = 0xfee00000, .data = 66};
    if (ioctl(gpu_vm, KVM_SIGNAL_MSI, &msi) < 0) exit(2);
#endif
}
static int gpu_attach(void *ram) {
#ifdef _WIN32
    char enabled[2];
    if (GetEnvironmentVariableA("TRAMES_SESSION_GPU", enabled, 2) != 1 || enabled[0] != '1') return 1;
#else
    const char *enabled = getenv("TRAMES_SESSION_GPU");
    if (!enabled || strcmp(enabled, "1")) return 1;
#endif
    uint64_t *h = (uint64_t *)ram + 0x100000 / 8;
    uint64_t limit = h[2] - 8192 < LOW_RAM ? h[2] - 8192 : LOW_RAM;
    if (limit <= h[5] || !session_cpus) return 0;
    // Fit one 64 KiB ICD tape where possible. Even a one-page window
    // supports larger requests through ordered, acknowledged fragments.
    gpu_stride = (size_t)((limit - h[5]) / session_cpus / 64) & ~(size_t)4095;
    if (gpu_stride > 65536 + 4096) gpu_stride = 65536 + 4096;
    if (gpu_stride < 4096) return 0;
    gpu_lanes = calloc(session_cpus, sizeof(*gpu_lanes));
    if (!gpu_lanes) return 0;
    for (unsigned i = 0; i < session_cpus; ++i) gpu_lanes[i] = session_gpu_lane();
    gpu_ready = h + 35;
    gpu_device = session_gpu_open(h[2], gpu_irq);
    if (!gpu_device) return 0;
    // The graphics command device alone grants no display access.
#ifdef _WIN32
    int display = GetEnvironmentVariableA("TRAMES_SESSION_DISPLAY", enabled, 2) == 1 && enabled[0] == '1';
#else
    const char *setting = getenv("TRAMES_SESSION_DISPLAY");
    int display = setting && !strcmp(setting, "1");
#endif
    // Reserve event page (4 KiB), per-CPU windows, and shared WakeRing (8 KiB).
    if (limit - h[5] < 12288 + (uint64_t)session_cpus * gpu_stride) return 0;
    // One shared event page, including for compute without a display.
    // Keep word 37 exclusive to display for older Guest images.
    h[39] = h[5];
    h[5] += 4096;
    session_gpu_events(gpu_device, (unsigned char *)ram + h[39]);
    gpu_windows = (unsigned char *)ram + h[5];
    h[32] = session_gpu_version();
    h[33] = h[5];
    h[34] = gpu_stride;
    h[5] += session_cpus * gpu_stride;
    h[40] = h[5];
    h[5] += 8192;
    session_gpu_ring(gpu_device, (unsigned char *)ram + h[40]);
    if (!session_gpu_memory(gpu_device, ram, (size_t)h[2], (size_t)h[5])) return 0;
    if (display) {
        h[37] = h[39];
        h[36] = session_gpu_display(gpu_device, ram, (size_t)h[2]);
        if (!h[36]) return 0;
    }
    return 1;
}
#ifdef SESSION_GPU_JOB_PROBE
#include "session_gpu_jobs.h"
#endif
static int gpu_submit(unsigned cpu) {
    if (!gpu_device || cpu >= session_cpus) return 0;
#ifdef SESSION_GPU_JOB_PROBE
    if (job_probe((uint64_t *)(gpu_windows + cpu * gpu_stride))) return 1;
#endif
    session_gpu_submit(gpu_device, gpu_lanes[cpu], gpu_windows + cpu * gpu_stride, gpu_stride);
    return 1;
}
static void gpu_detach(void) {
    if (!gpu_device) return;
    for (unsigned i = 0; i < session_cpus; ++i) session_gpu_free(gpu_lanes[i]);
    free(gpu_lanes);
    session_gpu_close(gpu_device);
    gpu_device = NULL;
}
