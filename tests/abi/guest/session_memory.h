// SPDX-License-Identifier: GPL-3.0-or-later
// The RAM file is a prefix, never a dump of the unused heap. Reserve the
// fourth GiB for devices. Both monitor buffers and supervisor VAs are dense.
#define LOW_RAM (UINT64_C(3) << 30)
#define HIGH_IPA (UINT64_C(4) << 30)
#define BOARD_LAYOUT UINT64_C(0x54524d534d454d32)
#if defined(__x86_64__) || defined(_M_X64)
#define SESSION_AVX_MAGIC UINT64_C(0x5452414d41565831)
static int avx_disabled = 0;
static int avx_options(int argc, char **argv) {
    int out = 1;
    for (int i = 1; i < argc; ++i) {
        if (strcmp(argv[i], "--no-avx") == 0) {
            avx_disabled = 1;
        } else {
            argv[out++] = argv[i];
        }
    }
    argv[out] = NULL;
    return out;
}
static int session_kernel_avx(const void *ram) {
    uint64_t magic = 0;
    memcpy(&magic, (const unsigned char *)ram + 0x10ff0, sizeof magic);
    return !avx_disabled && magic == SESSION_AVX_MAGIC;
}
#endif
// --capture [seconds]. Preserve each standalone monitor's default,
// but let a supervising runner provide the actual workload deadline.
// A zero return rejects empty, signed, fractional and overflowing inputs.
static unsigned session_seconds(const char *s) {
    unsigned seconds = 0;
    for (; *s; ++s) {
        if (*s < '0' || *s > '9') return 0;
        unsigned digit = (unsigned)(*s - '0');
        if (seconds > (UINT32_MAX - digit) / 10) return 0;
        seconds = seconds * 10 + digit;
    }
    return seconds;
}

static size_t low_bytes(size_t ram) { return ram < LOW_RAM ? ram : LOW_RAM; }

static int valid_prefix(const uint64_t *h, size_t size) {
    if (h[6] != BOARD_LAYOUT && h[6] != UINT64_C(0x54524d534d454d33)) return 0;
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
// Cache the topology once before executing the trusted kernel. Later
// writes to the report page cannot redirect a host refill or CPU report.
static unsigned session_cpus = 1;
#ifdef SESSION_GPU
#include "session_gpu.h"
#endif
static size_t stack_base, stack_stride;
static size_t cpu_top(unsigned cpu) { return stack_base + cpu * stack_stride; }
static size_t entropy_page(unsigned cpu) { return session_cpus == 1 ? 0x101000 : cpu_top(cpu) + 4096; }
// The mapping stays valid even when a host cannot discard physical pages.
// Cache bounds after the last device reservation, before starting any CPU.
// A release transfers only dead payload bytes. Future references fault backing
// in normally under the same second-stage grant, with no userspace remap.
static size_t ram_floor, ram_ceiling;
static void ram_enable(void *memory, size_t size) {
    uint64_t *h = (uint64_t *)((unsigned char *)memory + 0x100000);
    ram_floor = h[5];
    ram_ceiling = size;
    h[41] = UINT64_C(0x5452414d52414d31);
    // Absolute requested and accepted loan bytes in h[46] and h[47].
    // h[46]'s low 21 alignment bits identify a fresh pressure request.
    // Only the pre-mapped aperture can be offered back to the same VM.
    h[48] = UINT64_C(0x5452414d52414d32);
}
static int ram_release(void *memory, unsigned cpu) {
    unsigned char *base = (unsigned char *)memory;
    if (cpu >= session_cpus || !ram_ceiling) return 0;
    uint64_t range[2];
    memcpy(range, base + entropy_page(cpu) + 64, sizeof range);
    uint64_t at = range[0], length = range[1];
    if (at < ram_floor || at >= ram_ceiling || !length ||
        length > ram_ceiling - at || ((at | length) & 0x1fffff)) return 0;
    // Acknowledgement means the backend accepted this advice. In
    // particular MEM_RESET / MADV_FREE do not promise immediate eviction.
    uint64_t accepted;
#ifdef _WIN32
    accepted = VirtualAlloc(base + at, (SIZE_T)length, MEM_RESET, PAGE_READWRITE) != NULL;
#elif defined(__APPLE__)
    accepted = madvise(base + at, length, MADV_FREE) == 0;
#else
    accepted = madvise(base + at, length, MADV_DONTNEED) == 0;
#endif
    memcpy(base + entropy_page(cpu) + 80, &accepted, sizeof accepted);
    return 1;
}
static int report_cpus(const unsigned char *ram) {
    const uint64_t *s = (const uint64_t *)(ram + 0x100000) + 72;
    if (s[0] == UINT64_C(0x5452414d53434831))
        printf("SCHEDULE renew=%llu cap=%llu user_ipi=%llu user_device=%llu\n",
               (unsigned long long)s[1], (unsigned long long)s[2],
               (unsigned long long)s[3], (unsigned long long)s[4]);
    if (session_cpus == 1) return 1;
    for (unsigned i = 0; i < session_cpus; ++i) {
        const uint64_t *r = (const uint64_t *)(ram + cpu_top(i) + 8192);
        if (r[0] != i) return 0;
        printf("CPU %u entries=%llu faults=%llu preempt=%llu idle=%llu\n", i,
               (unsigned long long)r[1], (unsigned long long)r[2],
               (unsigned long long)r[3], (unsigned long long)r[4]);
        if (r[40] == UINT64_C(0x5452414d484f4631)) {
            static const char *const phases[] = {
                "mismatch", "inline", "running", "retiring", "returned",
                "locked", "selecting", "unlocking", "published"
            };
            printf("HANDOFF %u", i);
            for (unsigned j = 0; j < sizeof(phases) / sizeof(phases[0]); ++j)
                printf(" %s=%llu", phases[j], (unsigned long long)r[41+j]);
            printf("\n");
        }
        if (r[20] == UINT64_C(0x5452414d49445031)) {
            static const char *const fields[] = {
                "hz", "executor", "control", "resource", "queue", "executor_ticks",
                "control_ticks", "resource_ticks", "queue_ticks", "ready", "polls",
                "poll_ticks", "ipi", "merged"
            };
            printf("IDLE %u", i);
            for (unsigned j = 0; j < sizeof(fields) / sizeof(fields[0]); ++j)
                printf(" %s=%llu", fields[j], (unsigned long long)r[21+j]);
            printf("\n");
        }
    }
    return 1;
}
#ifdef SESSION_DISK
#include "session_disk.h"
#endif
#ifdef SESSION_CONSOLE
#include "session_console.h"
#endif
static int read_session(void *ram, FILE *image, size_t size, uint64_t direct) {
    const uint64_t *h = (const uint64_t *)ram + 0x100000 / 8;
    size_t bytes = fread(ram, 1, 0x200000, image);
    if (bytes != 0x200000 || !valid_prefix(h, size)) return 0;
    // Devices and CPU extensions are granted by the monitor only, never by a packed image.
    for (unsigned i = 19; i <= 36; ++i) if (h[i]) return 0;
    if (h[41] || h[42] || h[43] || h[44] || h[45] || h[46] || h[47] || h[48] || h[49] || h[110]) return 0;
    // Word 18 transfers the launch pages to the kernel after import.
    if (h[18] > 1 || (h[18] && (h[3] & 4095))) return 0;
    uint64_t linked;
    memcpy(&linked, (unsigned char *)ram + 0x10ff8, sizeof linked);
    if (h[6] == BOARD_LAYOUT) {
        // Original single-CPU images left both count fields zero.
        if (linked > 1 || h[16] != linked) return 0;
    } else {
        stack_base = h[0] - direct;
        stack_stride = h[17];
        if (h[16] < 2 || h[16] != linked || h[16] > UINT32_MAX ||
            stack_stride != (2u << 20) + 4 * 4096 || stack_base < (4u << 20) ||
            stack_base > h[3] || (stack_base & 4095) ||
            h[3] - stack_base != (h[16] - 1) * stack_stride + 3 * 4096) return 0;
        session_cpus = (unsigned)linked;
    }
    size_t tail = h[5] - bytes;
    if (fread((unsigned char *)ram + bytes, 1, tail, image) != tail ||
        fgetc(image) != EOF || ferror(image)) return 0;
#ifdef SESSION_DISK
    if (!disk_attach(ram)) return 0;
#endif
#ifdef SESSION_GPU
    if (!gpu_attach(ram)) return 0;
#endif
#ifdef SESSION_CONSOLE
    return screen_reserve(ram);
#else
    return 1;
#endif
}
static int valid_output(const uint64_t *h, size_t size) {
    for (unsigned i = 7; i <= 9; i += 2)
        if (h[i+1] > size || h[i] > size - h[i+1]) return 0;
    return 1;
}
static void report_memory(const uint64_t *h, size_t size) {
#ifdef SESSION_DISK_STATS
    if (h[46])
        printf("RAM_GRANT requested=%llu accepted=%llu\n",
               (unsigned long long)(h[46] & ~UINT64_C(0x1fffff)), (unsigned long long)h[47]);
#endif
    if (h[100] == UINT64_C(0x5452414d57525431)) {
        printf("WRITES candidates=%llu marked=%llu\n",
               (unsigned long long)h[101], (unsigned long long)h[102]);
        printf("MAPPINGS edits=%llu kicks=%llu\n",
               (unsigned long long)h[103], (unsigned long long)h[104]);
        printf("COW local_splits=%llu\n", (unsigned long long)h[105]);
    }
    if (h[100] == UINT64_C(0x5452414d57525431) && h[106])
        printf("ROOTS installs=%llu returns=%llu\n",
               (unsigned long long)h[106], (unsigned long long)h[107]);
    if (h[100] == UINT64_C(0x5452414d57525431))
        printf("MM concurrent=%llu\n", (unsigned long long)h[111]);
    if (h[112] == UINT64_C(0x5452414d53544b31))
        printf("TASK_STACK bytes=%llu written=%llu released=%llu\n",
               (unsigned long long)h[113], (unsigned long long)h[114], (unsigned long long)h[115]);
    if (h[112] == UINT64_C(0x5452414d44494f31))
        printf("DISK_PHASE startup=%llu running=%llu shutdown=%llu\n",
               (unsigned long long)h[113], (unsigned long long)h[114], (unsigned long long)h[115]);
    if (h[112] == UINT64_C(0x5452414d50554231)) {
        printf("PUBLICATION explicit=%llu\n", (unsigned long long)h[113]);
        printf("ADMISSION indexes=%llu drains=%llu resumes=%llu\n",
               (unsigned long long)h[114], (unsigned long long)h[115], (unsigned long long)h[77]);
        printf("UACCESS from_user=%llu to_user=%llu\n",
               (unsigned long long)h[78], (unsigned long long)h[79]);
    }
    if (h[116] == UINT64_C(0x5452414d544c4231))
        printf("TLB first=%llu switches=%llu revoked=%llu hits=%llu detach=%llu "
               "asid=%llu aliases=%llu retired=%llu freed=%llu words=%llu epochs=%llu\n",
               (unsigned long long)h[117], (unsigned long long)h[118],
               (unsigned long long)h[119], (unsigned long long)h[120],
               (unsigned long long)h[121], (unsigned long long)h[122],
               (unsigned long long)h[123], (unsigned long long)h[124],
               (unsigned long long)h[125], (unsigned long long)h[126],
               (unsigned long long)h[127]);
    if (h[116] == UINT64_C(0x5452414d45585431))
        printf("EXITS timer_write=%llu timer_cancel=%llu timer_fire=%llu timer_stale=%llu "
               "ipi_wake=%llu ipi_map=%llu ipi_recv=%llu idle_ns=%llu eoi=%llu msr_rd=%llu msr_wr=%llu\n",
               (unsigned long long)h[117], (unsigned long long)h[118],
               (unsigned long long)h[119], (unsigned long long)h[120],
               (unsigned long long)h[121], (unsigned long long)h[122],
               (unsigned long long)h[123], (unsigned long long)h[124],
               (unsigned long long)h[125], (unsigned long long)h[126],
               (unsigned long long)h[127]);
    if (h[97] || h[99])
        printf("KMAP mapped=%llu unmapped=%llu tables=%llu\n",
               (unsigned long long)h[97], (unsigned long long)h[98], (unsigned long long)h[99]);
    if (h[31]) printf("INIT systemd ready=%u\n", h[31] == 2 ? 1u : 0u);
    printf("RAM bytes=%llu heap=%llu reserved=%llu peak=%llu\n",
           (unsigned long long)size, (unsigned long long)h[13],
           (unsigned long long)h[14], (unsigned long long)h[15]);
}
