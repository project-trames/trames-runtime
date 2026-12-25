// SPDX-License-Identifier: GPL-3.0-or-later
// Opt-in Windows diagnostic build only. A cancellation perturbs scheduling.
// Never mix these runs with the uninstrumented product timings.
#if defined(SESSION_WATCHDOG_MS)
#error Use the sampling monitor separately from the cancellation watchdog
#endif
#include <wchar.h>

struct pc_sample {
    UINT64 us, pc, activity;
    unsigned entries;
};
// Little-endian <QQIIHHI>. No paths, handles, addresses or payloads. The
// monitor owns the stream, with a separate staging buffer per vCPU.
struct service_sample {
    UINT64 begin, end;
    UINT32 cpu, entry;
    UINT16 port, action;
    UINT32 detail;
};
enum { SAMPLE_BLOCK = 512 };
struct sample_buffer {
    struct pc_sample items[SAMPLE_BLOCK];
    struct service_sample services[SAMPLE_BLOCK];
    size_t count, used;
};
static struct {
    FILE *file, *services;
    WHV_PARTITION_HANDLE vm;
    UINT32 count, delay_ms;
    HANDLE done, thread;
} sampler;

static DWORD WINAPI sample_session(void *unused) {
    (void)unused;
    // Diagnose a hang without perturbing the path leading up to it.
    if (sampler.delay_ms) {
        DWORD state = WaitForSingleObject(sampler.done, sampler.delay_ms);
        if (state != WAIT_TIMEOUT) return state != WAIT_OBJECT_0;
    }
    HANDLE timer = CreateWaitableTimerExW(NULL, NULL, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                                          TIMER_MODIFY_STATE | SYNCHRONIZE);
    if (!timer) return 1;
    HANDLE events[] = {sampler.done, timer};
    DWORD error = 0;
    for (unsigned round = 0;; ++round) {
        LARGE_INTEGER due;
        // Jitter the interval relative to the 250 us scheduling quantum.
        due.QuadPart = -(21000LL + 997LL * (round % 19));
        if (!SetWaitableTimer(timer, &due, 0, NULL, NULL, FALSE)) { error = 1; break; }
        DWORD ready = WaitForMultipleObjects(2, events, FALSE, INFINITE);
        if (ready == WAIT_OBJECT_0) break;
        if (ready != WAIT_OBJECT_0 + 1) { error = 1; break; }
        for (UINT32 i = 0; i < sampler.count; ++i) {
            if (FAILED(WHvCancelRunVirtualProcessor(sampler.vm, i, 0))) {
                error = 1;
                break;
            }
        }
        if (error) break;
    }
    CloseHandle(timer);
    return error;
}
static int sample_output(const wchar_t *name, FILE **file) {
    wchar_t *path = NULL;
    if (_wdupenv_s(&path, NULL, name)) return 0;
    if (!path) return 1;
    errno_t rc = _wfopen_s(file, path, L"wbx");
    free(path);
    return rc == 0;
}
static int start_sampling(WHV_PARTITION_HANDLE vm, UINT32 count) {
    if (!sample_output(L"TRAMES_WHPX_SAMPLE_FILE", &sampler.file) ||
        !sample_output(L"TRAMES_WHPX_SERVICE_FILE", &sampler.services)) return 0;
    // Service-only tracing issues no cancellations.
    if (!sampler.file) return sampler.services != NULL;
    wchar_t delay[16];
    DWORD len = GetEnvironmentVariableW(L"TRAMES_WHPX_SAMPLE_DELAY_MS", delay, 16);
    if (len) {
        wchar_t *end;
        if (len >= 16 || delay[0] < L'0' || delay[0] > L'9') return 0;
        sampler.delay_ms = wcstoul(delay, &end, 10);
        if (*end || sampler.delay_ms == INFINITE) return 0;
    }
    sampler.vm = vm;
    sampler.count = count;
    sampler.done = CreateEvent(NULL, TRUE, FALSE, NULL);
    if (!sampler.done) return 0;
    sampler.thread = CreateThread(NULL, 0, sample_session, NULL, 0, NULL);
    return sampler.thread != NULL;
}
static int stop_sampling(void) {
    DWORD code = 1;
    if (!SetEvent(sampler.done) || WaitForSingleObject(sampler.thread, INFINITE) != WAIT_OBJECT_0 ||
        !GetExitCodeThread(sampler.thread, &code)) return 0;
    CloseHandle(sampler.done);
    CloseHandle(sampler.thread);
    return code == 0;
}
static UINT64 sample_time(void) {
    FILETIME stamp;
    GetSystemTimePreciseAsFileTime(&stamp);
    return (((UINT64)stamp.dwHighDateTime << 32) | stamp.dwLowDateTime)
        - 116444736000000000ULL;
}
static int drain_services(struct sample_buffer *s) {
    if (!s->used) return 1;
    if (fwrite(s->services, sizeof s->services[0], s->used, sampler.services) != s->used ||
        fflush(sampler.services)) return 0;
    s->used = 0;
    return 1;
}
static struct service_sample *begin_service(struct sample_buffer *s, UINT32 cpu,
                                            UINT32 entry, UINT16 port) {
    if (!sampler.services) return NULL;
    struct service_sample *item = &s->services[s->used++];
    item->cpu = cpu;
    item->entry = entry;
    item->port = port;
    item->action = 0;
    item->detail = 0;
#ifdef SESSION_GPU
    if (port == 0xfa && gpu_device && cpu < session_cpus) {
        const unsigned char *window = gpu_windows + cpu * gpu_stride;
        UINT64 raw, operation;
        memcpy(&raw, window + 8, 8);
        memcpy(&operation, window + 4 * 8, 8);
        // Packet::transfer_dma tags the action's high bit on the wire.
        UINT64 action = raw & ~(UINT64_C(1) << 63);
        if (action <= 15) item->action = (UINT16)(action | ((raw >> 63) << 15));
        // Record the terminal operation for plan and batch requests too.
        // Never interpret a prefix payload or log an address.
        if ((action == 2 || (action >= 7 && action <= 10) ||
             (action >= 12 && action <= 15)) && operation <= UINT16_MAX)
            item->detail = (UINT32)operation;
    }
#endif
#ifdef SESSION_DISK
    if (port == 0xf8 && disk_device && cpu < session_cpus) {
        UINT64 op;
        memcpy(&op, disk_windows + cpu * disk_stride, 8);
        if (op <= 32) item->action = (UINT16)op;
    }
#endif
    item->begin = sample_time();
    return item;
}
static int dump_samples(struct sample_buffer *s, UINT32 cpu) {
    if (!drain_services(s)) return 0;
    if (!s->count) return 1;
    for (size_t i = 0; i < s->count; ++i) {
        struct pc_sample *p = s->items + i;
        if (fprintf(sampler.file, "%llu,%u,%llx,%llu,%u\n",
                    p->us, cpu, p->pc, p->activity, p->entries) < 0) return 0;
    }
    s->count = 0;
    return fflush(sampler.file) == 0;
}
static HRESULT record_sample(struct sample_buffer *s, WHV_PARTITION_HANDLE vm,
                             UINT32 cpu, unsigned entries) {
    UINT64 us = sample_time() / 10;
    WHV_REGISTER_NAME names[] = {WHvX64RegisterRip, WHvRegisterInternalActivityState};
    WHV_REGISTER_VALUE values[2] = {0};
    HRESULT hr = WHvGetVirtualProcessorRegisters(vm, cpu, names, 2, values);
    if (FAILED(hr)) return hr;
    struct pc_sample *item = &s->items[s->count++];
    item->us = us;
    // Retain kernel locations only. A zero denotes userspace or startup.
    item->pc = values[0].Reg64 >= 0xffffffff80000000ULL ? values[0].Reg64 : 0;
    item->activity = values[1].Reg64;
    item->entries = entries;
    return s->count < SAMPLE_BLOCK || dump_samples(s, cpu) ? S_OK : E_FAIL;
}
