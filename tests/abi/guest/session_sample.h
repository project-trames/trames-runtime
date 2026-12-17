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
struct sample_buffer {
    struct pc_sample *items;
    size_t count, capacity;
};
static struct {
    FILE *file;
    WHV_PARTITION_HANDLE vm;
    UINT32 count;
    HANDLE done, thread;
} sampler;

static DWORD WINAPI sample_session(void *unused) {
    (void)unused;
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
static int start_sampling(WHV_PARTITION_HANDLE vm, UINT32 count) {
    wchar_t *path = NULL;
    if (_wdupenv_s(&path, NULL, L"TRAMES_WHPX_SAMPLE_FILE") || !path) return 0;
    errno_t rc = _wfopen_s(&sampler.file, path, L"wbx");
    free(path);
    if (rc) return 0;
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
static HRESULT record_sample(struct sample_buffer *s, WHV_PARTITION_HANDLE vm,
                             UINT32 cpu, unsigned entries) {
    FILETIME stamp;
    GetSystemTimePreciseAsFileTime(&stamp);
    WHV_REGISTER_NAME names[] = {WHvX64RegisterRip, WHvRegisterInternalActivityState};
    WHV_REGISTER_VALUE values[2] = {0};
    HRESULT hr = WHvGetVirtualProcessorRegisters(vm, cpu, names, 2, values);
    if (FAILED(hr)) return hr;
    if (s->count == s->capacity) {
        if (s->capacity > SIZE_MAX / 2 / sizeof(*s->items)) return E_OUTOFMEMORY;
        size_t capacity = s->capacity ? 2 * s->capacity : 1024;
        void *p = realloc(s->items, capacity * sizeof(*s->items));
        if (!p) return E_OUTOFMEMORY;
        s->items = p;
        s->capacity = capacity;
    }
    struct pc_sample *item = &s->items[s->count++];
    item->us = ((((UINT64)stamp.dwHighDateTime << 32) | stamp.dwLowDateTime)
                - 116444736000000000ULL) / 10;
    // Retain kernel locations only. A zero denotes userspace or startup.
    item->pc = values[0].Reg64 >= 0xffffffff80000000ULL ? values[0].Reg64 : 0;
    item->activity = values[1].Reg64;
    item->entries = entries;
    return S_OK;
}
static void dump_samples(struct sample_buffer *s, UINT32 cpu) {
    for (size_t i = 0; i < s->count; ++i) {
        struct pc_sample *p = s->items + i;
        fprintf(sampler.file, "%llu,%u,%llx,%llu,%u\n",
                p->us, cpu, p->pc, p->activity, p->entries);
    }
    free(s->items);
}
