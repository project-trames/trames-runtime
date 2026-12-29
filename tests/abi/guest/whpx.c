// SPDX-License-Identifier: GPL-3.0-or-later
// Build with cl /O2 whpx.c WinHvPlatform.lib. Run with an external timeout.
#define WIN32_LEAN_AND_MEAN
#ifdef SESSION_STREAM
#include <winsock2.h>
#endif
#include <windows.h>
#include <WinHvPlatform.h>
#include <stdio.h>
#include <stdlib.h>
#include "timing.h"

#define CHECK(expr) do { HRESULT hr = (expr); if (FAILED(hr)) { \
    fprintf(stderr, "%s failed: %#lx\n", #expr, (unsigned long)hr); return 2; \
} } while (0)

#include "extent.h"
typedef HRESULT (WINAPI *whv_advise_gpa_range_fn)(
    WHV_PARTITION_HANDLE, const WHV_MEMORY_RANGE_ENTRY *, UINT32,
    WHV_ADVISE_GPA_RANGE_CODE, const VOID *, UINT32);

static int prefault_whpx_range(WHV_PARTITION_HANDLE vm, UINT64 gpa, UINT64 len) {
    HMODULE mod = GetModuleHandleA("WinHvPlatform.dll");
    if (!mod) return 0;
    whv_advise_gpa_range_fn advise =
        (whv_advise_gpa_range_fn)GetProcAddress(mod, "WHvAdviseGpaRange");
    if (!advise) return 0;
    WHV_MEMORY_RANGE_ENTRY range = {0};
    range.GuestAddress = gpa;
    range.SizeInBytes = len;
    WHV_ADVISE_GPA_RANGE_POPULATE pop = {0};
    pop.Flags.Prefetch = 1;
    pop.AccessType = WHvMemoryAccessWrite;
    return SUCCEEDED(advise(vm, &range, 1, WHvAdviseGpaRangeCodePopulate, &pop, sizeof(pop)));
}

// Offsets in a grant are dense. Never issue advice into the device hole.
static int prepare_interval(WHV_PARTITION_HANDLE vm, UINT64 start, UINT64 end);
static void prepare_grant(WHV_PARTITION_HANDLE vm, uint64_t *h, UINT64 start, UINT64 loaded, UINT64 end);

#include "session.h"
#ifdef SESSION_STREAM
#include "session_stream.h"
#endif
#ifdef SESSION_SAMPLE
#include "session_sample.h"
#endif

#if defined(SESSION_GPU) && defined(SESSION_DESKTOP)
// These frames are pinned whole by the shared supervisor RAM broker. KMT
// supplies the source pointer in the monitor. No address from a guest
// command is ever interpreted as a host virtual address.
typedef int (*dxg_map_fn)(size_t, void *, size_t, unsigned);
extern int session_gpu_dxg(void *, dxg_map_fn);
static int dxg_map(size_t at, void *source, size_t length, unsigned mode) {
    size_t end = ram_bound();
    if (!length || !source || ((at | (uintptr_t)source | length) & 4095) ||
        at < ram_floor || at >= end || length > end - at ||
        (at < LOW_RAM && length > LOW_RAM - at)) return 0;
    UINT64 gpa = at < LOW_RAM ? at : at + HIGH_IPA - LOW_RAM;
    WHV_MAP_GPA_RANGE_FLAGS flags = WHvMapGpaRangeFlagRead;
    if (mode) flags |= WHvMapGpaRangeFlagWrite;
    if (mode == 2) flags |= WHvMapGpaRangeFlagExecute;
    HRESULT hr = WHvMapGpaRange(gpu_vm, source, gpa, length, flags);
    if (FAILED(hr)) fprintf(stderr, "WHPX DXG mapping mode=%u failed %#lx\n", mode, (unsigned long)hr);
    return SUCCEEDED(hr);
}
#endif

static int prepare_interval(WHV_PARTITION_HANDLE vm, UINT64 start, UINT64 end) {
    if (start < LOW_RAM && start < end) {
        UINT64 stop = end < LOW_RAM ? end : LOW_RAM;
        if (!prefault_whpx_range(vm, start, stop - start)) return 0;
        start = stop;
    }
    return start >= end || prefault_whpx_range(vm, HIGH_IPA + (start - LOW_RAM), end - start);
}

// The arena grows slabs and large objects from the low end, frames from
// the high end. Prepare both fronts once per physical donation. Never
// populate the untouched middle just because address space is reserved.
// Advice is optional and does not change the grant or zeroing contract.
static void prepare_grant(WHV_PARTITION_HANDLE vm, uint64_t *h, UINT64 start, UINT64 loaded, UINT64 end) {
    MEMORYSTATUSEX stats = {0};
    stats.dwLength = sizeof stats;
    UINT64 budget = 0;
    if (GlobalMemoryStatusEx(&stats)) {
        budget = stats.ullAvailPhys / 16;
        if (budget > (end - loaded) / 3) budget = (end - loaded) / 3;
    }
    const UINT64 block = 2ULL << 20;
    UINT64 low = (budget / 3) & ~(block - 1);
    UINT64 high = (budget - low) & ~(block - 1);
    // Publish the remaining whole blocks to the single donor before
    // returning from RAM_GROW. Unavailable advice leaves no capability.
    h[55] = 0;
    if (!prepare_interval(vm, start, loaded + low) ||
        !prepare_interval(vm, end - high, end)) return;
    h[56] = (loaded + low + block - 1) & ~(block - 1);
    h[57] = (end - high) & ~(block - 1);
    if (h[56] < h[57]) h[55] = RAM_PREPARE;
}

struct processor {
    WHV_PARTITION_HANDLE vm;
    UINT32 index;
    WHV_RUN_VP_EXIT_CONTEXT stop;
    HRESULT hr;
    unsigned entries;
    int pause;
    struct provider *provider;
#ifdef SESSION_SAMPLE
    struct sample_buffer samples;
#endif
};

static int create_cpu(WHV_PARTITION_HANDLE vm, UINT32 index, int avx) {
    CHECK(WHvCreateVirtualProcessor(vm, index, 0));
    const WHV_REGISTER_NAME names[] = {
        WHvX64RegisterCs, WHvX64RegisterSs, WHvX64RegisterDs, WHvX64RegisterEs,
        WHvX64RegisterFs, WHvX64RegisterGs,
        WHvX64RegisterCr0, WHvX64RegisterCr3, WHvX64RegisterCr4, WHvX64RegisterEfer,
        WHvX64RegisterRip, WHvX64RegisterRsp, WHvX64RegisterRflags, WHvX64RegisterRdi,
    };
    WHV_REGISTER_VALUE values[ARRAYSIZE(names)] = {0};
    for (unsigned i = 0; i < 6; ++i) {
        values[i].Segment.Limit = 0xffffffff;
        values[i].Segment.Selector = i ? 16 : 8;
        values[i].Segment.Attributes = i ? 0xc093 : 0xa09b;
    }
    values[6].Reg64 = 0x80010033;
    values[7].Reg64 = 0x1000;
    values[8].Reg64 = 0x620 | (avx ? 1u << 18 : 0);
    values[9].Reg64 = 0xd01;
    values[10].Reg64 = 0x10000;
    values[11].Reg64 = index ? 0xd0000 : 0x100000;
    values[12].Reg64 = 2;
    values[13].Reg64 = index;
    CHECK(WHvSetVirtualProcessorRegisters(vm, index, names, ARRAYSIZE(names), values));

    if (avx) {
        WHV_REGISTER_NAME name = WHvX64RegisterXCr0;
        WHV_REGISTER_VALUE xcr0 = {0};
        xcr0.Reg64 = 7;
        CHECK(WHvSetVirtualProcessorRegisters(vm, index, &name, 1, &xcr0));
    }
    if (index) {
        WHV_REGISTER_NAME state = WHvRegisterInternalActivityState;
        WHV_REGISTER_VALUE active = {0};
        CHECK(WHvSetVirtualProcessorRegisters(vm, index, &state, 1, &active));
    }
    return 0;
}

static HRESULT enter_processor(struct processor *p) {
    for (;;) {
        ++p->entries;
        HRESULT hr = WHvRunVirtualProcessor(p->vm, p->index, &p->stop, sizeof(p->stop));
#ifdef SESSION_SAMPLE
        if (SUCCEEDED(hr) && p->stop.ExitReason == WHvRunVpExitReasonCanceled && sampler.file) {
            hr = record_sample(&p->samples, p->vm, p->index, p->entries);
            if (SUCCEEDED(hr)) continue;
        }
#endif
        return hr;
    }
}

static DWORD WINAPI execute(void *arg) {
    struct processor *p = arg;
    p->hr = enter_processor(p);
    while (SUCCEEDED(p->hr) && p->stop.ExitReason == WHvRunVpExitReasonX64IoPortAccess) {
        const WHV_X64_IO_PORT_ACCESS_CONTEXT *io = &p->stop.IoPortAccess;
        int session = p->provider && p->provider->session;
        int length = p->stop.VpContext.InstructionLength;
        int screen = 0, bell = 0, gpu = 0;
#ifdef SESSION_GPU
        gpu = session && io->PortNumber == 0xfa;
#endif

#ifdef SESSION_CONSOLE
        screen = session && screen_port && io->PortNumber == 0xf9;
#endif
#ifdef SESSION_STREAM
        int queue = net_register(io->PortNumber, 0xe0, 0x1000);
        bell = queue >= 0;
#endif
#ifdef SESSION_DISK
        int disk = session && io->PortNumber == 0xf8;
        if (!disk)
#endif
        if (!(session && io->PortNumber == 0xfb) && !gpu && !screen && !bell && !p->pause && io->PortNumber != (session ? 0xf7 : 0xf6)) break;
        // The NIC uses OUT DX,EAX. All other devices use OUT imm8,EAX.
        if (!io->AccessInfo.IsWrite || io->AccessInfo.AccessSize != 4 ||
            io->AccessInfo.StringOp || io->AccessInfo.RepPrefix || length != (bell ? 1 : 2)) {
            p->hr = E_FAIL;
            return 1;
        }
#ifdef SESSION_SAMPLE
        struct service_sample *service = begin_service(&p->samples, p->index, p->entries, io->PortNumber);
#endif
#ifdef SESSION_STREAM
        if (bell) {
            net_doorbell((unsigned)queue);
        } else if (screen) {
            net_kick();
        } else
#endif
#ifdef SESSION_GPU
        if (gpu) {
            if (io->Rax != 1 || !gpu_submit(p->index)) { p->hr = E_FAIL; return 1; }
        } else
#endif
#ifdef SESSION_DISK
        if (disk) {
            if (io->Rax != 1 || !disk_submit(p->index)) { p->hr = E_FAIL; return 1; }
        } else
#endif
        if (session && io->PortNumber == 0xfb) {
            if (io->Rax != 1 || !ram_transfer(p->provider->ram, p->index)) { p->hr = E_FAIL; return 1; }
        } else if (p->pause ? io->PortNumber != 0xf5 || io->Rax != (0x4d355000u | p->index)
                     : session ? io->Rax != 1 || !replenish(p->provider->ram, p->index)
                     : !handle_extent(p->provider, (UINT32)io->Rax)) {
            p->hr = E_FAIL;
            return 1;
        }
#ifdef SESSION_SAMPLE
        if (service) {
            service->end = sample_time();
            if (p->samples.used == SAMPLE_BLOCK && !drain_services(&p->samples)) {
                p->hr = E_FAIL;
                return 1;
            }
        }
#endif
        if (p->pause) {
            Sleep(30);
            p->pause = 0;
        }
        WHV_REGISTER_NAME name = WHvX64RegisterRip;
        WHV_REGISTER_VALUE rip = {0};
        rip.Reg64 = p->stop.VpContext.Rip + (UINT64)length;
        p->hr = WHvSetVirtualProcessorRegisters(p->vm, p->index, &name, 1, &rip);
        if (FAILED(p->hr)) return 1;
        p->hr = enter_processor(p);
    }
    // A failed secondary may have left the boot CPU asleep. Report its
    // terminal diagnostic immediately instead of hiding it behind a timeout.
    if (p->index && p->provider && p->provider->session &&
        p->stop.ExitReason == WHvRunVpExitReasonX64IoPortAccess &&
        p->stop.IoPortAccess.PortNumber == 0xf4 &&
        !session_stop(p->index, (UINT32)p->stop.IoPortAccess.Rax, p->provider->ram))
        ExitProcess(1);
    return 0;
}

static UINT32 result_of(const struct processor *p) {
    const WHV_RUN_VP_EXIT_CONTEXT *stop = &p->stop;
    printf("WHvRunVirtualProcessor=%u reason=%u rip=%#llx\n", p->entries,
           (unsigned)stop->ExitReason, stop->VpContext.Rip);
    if (stop->ExitReason != WHvRunVpExitReasonX64IoPortAccess) return UINT32_MAX;
    WHV_X64_IO_PORT_ACCESS_CONTEXT io = stop->IoPortAccess;
    printf("port=%#x result=%#llx write=%u size=%u\n", (unsigned)io.PortNumber, io.Rax,
           (unsigned)io.AccessInfo.IsWrite, (unsigned)io.AccessInfo.AccessSize);
    if (io.PortNumber != 0xf4 || !io.AccessInfo.IsWrite || io.AccessInfo.AccessSize != 4)
        return UINT32_MAX;
    return (UINT32)io.Rax;
}

#ifdef SESSION_WATCHDOG_MS
// Diagnostic builds only. Capture sleeping and running lanes before the
// outer test timeout. Never synthesize a successful guest completion.
struct watchdog {
    WHV_PARTITION_HANDLE vm;
    UINT32 count;
    HANDLE done;
    DWORD milliseconds;
    const unsigned char *ram;
};
static DWORD WINAPI watch_session(void *arg) {
    struct watchdog *w = arg;
    if (WaitForSingleObject(w->done, w->milliseconds) == WAIT_OBJECT_0) return 0;
    const WHV_REGISTER_NAME regs[] = {
        WHvX64RegisterRip, WHvX64RegisterRsp, WHvX64RegisterRflags, WHvRegisterInternalActivityState,
    };
    for (UINT32 i = 0; i < w->count; ++i) WHvCancelRunVirtualProcessor(w->vm, i, 0);
    for (UINT32 i = 0; i < w->count; ++i) {
        WHV_REGISTER_VALUE values[ARRAYSIZE(regs)] = {0};
        HRESULT hr = WHvGetVirtualProcessorRegisters(w->vm, i, regs, ARRAYSIZE(regs), values);
        fprintf(stderr, "deadline cpu=%u hr=%#lx rip=%#llx rsp=%#llx flags=%#llx activity=%#llx\n",
                i, (unsigned long)hr, values[0].Reg64, values[1].Reg64, values[2].Reg64, values[3].Reg64);
    }
    report_idle(w->ram);
    fflush(stderr);
    ExitProcess(124);
}
#endif

#ifdef SESSION_PRODUCT
// The Windows CLI owns native paths. Keep the ELF image path wide and
// convert the private store path to the UTF-8 expected by the Rust device.
int wmain(int argc, wchar_t **wide) {
    if (argc != 5 || wcscmp(wide[2], L"--launch") || wcscmp(wide[3], L"--disk")) return 2;
    int n = WideCharToMultiByte(CP_UTF8, WC_ERR_INVALID_CHARS, wide[4], -1, NULL, 0, NULL, NULL);
    if (!n) return 2;
    char *path = malloc((size_t)n);
    if (!path || !WideCharToMultiByte(CP_UTF8, WC_ERR_INVALID_CHARS, wide[4], -1, path, n, NULL, NULL)) return 2;
    char *argv[] = {"", "", "--launch", "--disk", path};
#else
int main(int argc, char **argv) {
#endif
#ifdef SESSION_CONSOLE
    argc = screen_options(argc, argv);
    if (argc < 0) return 2;
#endif
#ifdef SESSION_DISK
    argc = disk_options(argc, argv);
#endif
#ifdef SESSION_STREAM
    argc = net_options(argc, argv);
    if (argc < 0) return 2;
#endif
    argc = avx_options(argc, argv);
    int session = (argc == 3 || argc == 4) && strcmp(argv[2], "--capture") == 0;
#ifdef SESSION_DISK
    if (disk_command) {
        if (_setmode(_fileno(stdin), _O_BINARY) == -1) return 2;
        session = 1;
    }
#endif
    unsigned seconds = argc == 4 ? session_seconds(argv[3]) : 0;
    if (argc == 4 && !seconds) return 2;
    if (!session && argc != 2) return 2;
    if (session && _setmode(_fileno(stdout), _O_BINARY) == -1) return 2;
    FILE *image = NULL;
#ifdef SESSION_PRODUCT
    if (_wfopen_s(&image, wide[1], L"rb")) return 2;
#else
    if (fopen_s(&image, argv[1], "rb")) return 2;
#endif
    size_t size = session ? session_size(image, DIRECT_LIMIT) : RAM;
    if (!size) return 2;
    void *ram = VirtualAlloc(NULL, session ? ram_capacity : size, MEM_RESERVE, PAGE_READWRITE);
    if (!ram || !VirtualAlloc(ram, size, MEM_COMMIT, PAGE_READWRITE)) return 2;
    if (!ram || (session ? !load_session(ram, image, size) :
        fread(ram, 1, RAM, image) != RAM || fgetc(image) != EOF || ferror(image))) return 2;
    fclose(image);

    UINT64 xsave_caps = 0;
    UINT32 capability_size = 0;
    int whpx_avx = 0;
    {
        HRESULT hr = WHvGetCapability(WHvCapabilityCodeProcessorXsaveFeatures, &xsave_caps,
                                      sizeof(xsave_caps), &capability_size);
        if (SUCCEEDED(hr) && capability_size == sizeof(xsave_caps) && (xsave_caps & 5) == 5) {
            whpx_avx = 1;
        }
    }
    int avx = session ? (session_kernel_avx(ram) && whpx_avx)
                      : (((const uint64_t *)ram)[0x11f010 / 8] == 1);
    if (!session && avx && !whpx_avx) {
        fputs("WHPX lacks AVX state\n", stderr);
        return 2;
    }
    WHV_PARTITION_HANDLE vm;
    UINT32 count = session ? session_cpus : (((UINT64 *)ram)[0x11f048 / 8] ? 2u : 1u);
    CHECK(WHvCreatePartition(&vm));
    CHECK(WHvSetPartitionProperty(vm, WHvPartitionPropertyCodeProcessorCount,
                                  &count, sizeof(count)));
    UINT64 x2apic_cap = 0;
    WHV_X64_LOCAL_APIC_EMULATION_MODE apic =
        session ? WHvX64LocalApicEmulationModeX2Apic : WHvX64LocalApicEmulationModeXApic;
    HRESULT apic_hr = WHvSetPartitionProperty(
        vm, WHvPartitionPropertyCodeLocalApicEmulationMode, &apic, sizeof(apic));
    if (session && SUCCEEDED(apic_hr)) {
        x2apic_cap = 2;
    } else {
        apic = WHvX64LocalApicEmulationModeXApic;
        CHECK(WHvSetPartitionProperty(vm, WHvPartitionPropertyCodeLocalApicEmulationMode,
                                      &apic, sizeof(apic)));
    }
    if (session) ((UINT64 *)ram)[0x100000 / 8 + 110] = (UINT64)avx | x2apic_cap;
    CHECK(WHvSetupPartition(vm));
    UINT64 interrupt_hz = 0;
    UINT32 bytes = 0;
    CHECK(WHvGetPartitionProperty(vm, WHvPartitionPropertyCodeInterruptClockFrequency,
                                  &interrupt_hz, sizeof(interrupt_hz), &bytes));
    if (bytes != sizeof(interrupt_hz) || !interrupt_hz) return 2;
    ((UINT64 *)ram)[0x11f028 / 8] = interrupt_hz;
    UINT64 tsc_hz = 0;
    CHECK(WHvGetPartitionProperty(vm, WHvPartitionPropertyCodeProcessorClockFrequency,
                                  &tsc_hz, sizeof(tsc_hz), &bytes));
    if (bytes != sizeof(tsc_hz) || !tsc_hz) return 2;
    ((UINT64 *)ram)[0x11f038 / 8] = tsc_hz;
    struct provider provider = {0};
    provider.vm = vm;
#ifdef SESSION_GPU
    gpu_vm = vm;
#endif

    provider.session = session;
    provider.ram = ram;
    size_t initial = session ? low_bytes(size) : initial_size(&provider, ram);
    if (!initial) return 2;
    CHECK(WHvMapGpaRange(vm, ram, 0, initial, WHvMapGpaRangeFlagRead |
                         WHvMapGpaRangeFlagWrite | WHvMapGpaRangeFlagExecute));
    if (session && size > initial) {
        CHECK(WHvMapGpaRange(vm, (unsigned char *)ram + initial, HIGH_IPA, size - initial,
                            WHvMapGpaRangeFlagRead | WHvMapGpaRangeFlagWrite | WHvMapGpaRangeFlagExecute));
    }
    if (session) {
        UINT64 loaded = ((const uint64_t *)((const unsigned char *)ram + 0x100000))[5];
        if (loaded > size) loaded = size;
        prepare_grant(vm, (uint64_t *)((unsigned char *)ram + 0x100000), 0, loaded, size);
    }
    struct processor *cpus = calloc(count, sizeof *cpus);
    HANDLE *peers = calloc(count, sizeof *peers);
    if (!cpus || !peers) return 2;
    for (UINT32 i = 0; i < count; ++i) {
        if (create_cpu(vm, i, avx)) return 2;
        if (!i || session) cpus[i].provider = &provider;
        cpus[i].vm = vm;
        cpus[i].index = i;
        cpus[i].pause = !session && ((UINT64 *)ram)[0x11f060 / 8] == i + 1;
    }
    set_epoch(ram);
    if (session) session_epoch(ram);
#ifdef SESSION_WATCHDOG_MS
    if (seconds > (INFINITE - 1) / 1000) return 2;
    struct watchdog watch = {vm, count, NULL, seconds ? seconds * 1000 : SESSION_WATCHDOG_MS, ram};
    HANDLE watcher = NULL;
    if (session) {
        watch.done = CreateEvent(NULL, TRUE, FALSE, NULL);
        if (!watch.done) return 2;
        watcher = CreateThread(NULL, 0, watch_session, &watch, 0, NULL);
        if (!watcher) return 2;
    }
#endif
#ifdef SESSION_STREAM
    if (stream_active()) {
        net_vm = vm;
        net_open(ram);
    }
#endif
#ifdef SESSION_SAMPLE
    if (session && !start_sampling(vm, count)) return 2;
#endif
    if (session) ram_enable(ram, size, (uintptr_t)vm);
#if defined(SESSION_GPU) && defined(SESSION_DESKTOP)
    if (session && gpu_device && !session_gpu_dxg(gpu_device, dxg_map)) return 2;
#endif
    struct stamp start = sample();
    for (UINT32 i = 1; i < count; ++i) {
        peers[i] = CreateThread(NULL, 0, execute, &cpus[i], 0, NULL);
        if (!peers[i]) return 2;
    }
    // Match the ARM monitor interval. Include Session startup and
    // execution, exclude host thread creation and diagnostic formatting.
    if (session) start = sample();
#ifdef SESSION_STREAM
    if (stream_active()) {
        peers[0] = CreateThread(NULL, 0, execute, &cpus[0], 0, NULL);
        if (!peers[0]) return 2;
        while (net_wait(peers[0])) net_service();
        CloseHandle(peers[0]);
    } else
#endif
    execute(&cpus[0]);
    struct stamp end = sample();
#ifdef SESSION_SAMPLE
    if (sampler.file && !stop_sampling()) return 2;
#endif
#ifdef SESSION_WATCHDOG_MS
    if (watcher) {
        SetEvent(watch.done);
        if (WaitForSingleObject(watcher, INFINITE) != WAIT_OBJECT_0) return 2;
        CloseHandle(watcher);
        CloseHandle(watch.done);
    }
#endif
    CHECK(cpus[0].hr);
    UINT32 result = result_of(&cpus[0]);
    if (session && !session_stop(0, result, ram)) return 1;
    for (UINT32 i = 1; i < count; ++i) {
        if (WaitForSingleObject(peers[i], 5000) != WAIT_OBJECT_0) return 2;
        CloseHandle(peers[i]);
        CHECK(cpus[i].hr);
        UINT32 code = result_of(&cpus[i]);
        if (session ? !session_stop(i, code, ram) : !report_smp(ram, code)) return 1;
    }
#ifdef SESSION_STREAM
    if (stream_active()) net_close();
#endif
#ifdef SESSION_SAMPLE
    for (UINT32 i = 0; i < count; i++)
        if (!dump_samples(&cpus[i].samples, i)) return 2;
    if (sampler.file && fclose(sampler.file)) return 2;
    if (sampler.services && fclose(sampler.services)) return 2;
#endif
    free(peers);
    free(cpus);
    if (!join_injection(&provider)) return 2;
#ifdef SESSION_GPU
    gpu_detach();
#endif
#ifdef SESSION_DISK
    disk_detach();
#endif
    if (!session) {
        end = sample();
        report(ram, start, end);
        report_extent(&provider);
    }
    if (session && ((const uint64_t *)((const unsigned char *)ram + 0x100000))[116] ==
                       UINT64_C(0x5452414d45585431)) {
        WHV_PARTITION_MEMORY_COUNTERS mc = {0};
        UINT32 mem_written = 0;
        if (SUCCEEDED(WHvGetPartitionCounters(
                vm, WHvPartitionCounterSetMemory, &mc, sizeof(mc), &mem_written))) {
            printf("WHPX_MEM mapped4k=%llu mapped2m=%llu mapped1g=%llu\n",
                   (unsigned long long)mc.Mapped4KPageCount,
                   (unsigned long long)mc.Mapped2MPageCount,
                   (unsigned long long)mc.Mapped1GPageCount);
        }
        for (UINT32 i = 0; i < count; ++i) {
            WHV_PROCESSOR_RUNTIME_COUNTERS rc = {0};
            WHV_PROCESSOR_ACTIVITY_COUNTERS ic = {0};
            WHV_PROCESSOR_APIC_COUNTERS ac = {0};
            UINT32 written = 0;
            if (SUCCEEDED(WHvGetVirtualProcessorCounters(
                    vm, i, WHvProcessorCounterSetRuntime, &rc, sizeof(rc), &written))) {
                printf("WHPX_RUNTIME cpu=%u total_ns=%llu hv_ns=%llu\n",
                       i,
                       (unsigned long long)rc.TotalRuntime100ns * 100ULL,
                       (unsigned long long)rc.HypervisorRuntime100ns * 100ULL);
            }
            if (SUCCEEDED(WHvGetVirtualProcessorCounters(
                    vm, i, WHvProcessorCounterSetIntercepts, &ic, sizeof(ic), &written))) {
                printf("WHPX_INTERCEPT cpu=%u msr=%llu io=%llu hlt=%llu cpuid=%llu "
                       "cr=%llu inv=%llu npf=%llu pending_irq=%llu other=%llu\n",
                       i,
                       (unsigned long long)ic.MsrAccesses.Count,
                       (unsigned long long)ic.IoInstructions.Count,
                       (unsigned long long)ic.HaltInstructions.Count,
                       (unsigned long long)ic.CpuidInstructions.Count,
                       (unsigned long long)ic.ControlRegisterAccesses.Count,
                       (unsigned long long)ic.PageInvalidations.Count,
                       (unsigned long long)ic.NestedPageFaultIntercepts.Count,
                       (unsigned long long)ic.PendingInterrupts.Count,
                       (unsigned long long)ic.OtherIntercepts.Count);
            }
            if (SUCCEEDED(WHvGetVirtualProcessorCounters(
                    vm, i, WHvProcessorCounterSetApic, &ac, sizeof(ac), &written))) {
                printf("WHPX_APIC cpu=%u mmio=%llu eoi=%llu tpr=%llu send_ipi=%llu "
                       "self_ipi=%llu\n",
                       i,
                       (unsigned long long)ac.MmioAccessCount,
                       (unsigned long long)ac.EoiAccessCount,
                       (unsigned long long)ac.TprAccessCount,
                       (unsigned long long)ac.SentIpiCount,
                       (unsigned long long)ac.SelfIpiCount);
            }
        }
    }
    for (UINT32 i = 0; i < count; ++i) {
        CHECK(WHvDeleteVirtualProcessor(vm, i));
    }
    CHECK(WHvDeletePartition(vm));
    int status = session ? capture_session(ram, ram_bound(), result, end.wall-start.wall) : 0;
    VirtualFree(ram, 0, MEM_RELEASE);
    if (session) return status;
    if ((result >> 8) == 0x4d3500) return (int)(result & 255);
    return result != 0x4d340001;
}
