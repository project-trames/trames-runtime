// SPDX-License-Identifier: GPL-3.0-or-later
// Monitor-only grant. Keep the window locations outside guest-writable
// memory and select the calling CPU from monitor state, never from an exit.
#include <stdbool.h>
extern uint64_t session_disk_version(void);
extern void *session_disk_open(const char *path, bool initialize);
extern void session_disk_submit(void *device, void *base, size_t size);
extern void session_disk_close(void *device);
static const char *disk_path;
static bool disk_create;
static void *disk_device;
static unsigned char *disk_windows;
// One full 64 KiB VFS transfer plus the packet header, rounded to
// board pages. Keep the original stride when RAM is tight.
static size_t disk_stride;
#if defined(SESSION_STREAM) || defined(SESSION_CONSOLE)
// A second, independently owned lane remains valid after vCPU return.
// Only the existing external event loop services it. One outstanding
// read per lane, no polling thread and no guest-selected host addresses.
enum { PAGE_LANE = 8192 };
static unsigned char *disk_pages;
static uint64_t *disk_header;
static void (*disk_bell)(void);
static uint64_t disk_pending;
#ifdef SESSION_DISK_STATS
static uint64_t page_completions, page_errors;
#endif
static void disk_enable_reads(void (*kick)(void)) {
    if (!disk_pages) return;
    disk_bell = kick;
    disk_header[44] = UINT64_C(0x54524d5350475231);
}
static void disk_post(uint64_t *word, uint64_t bit) {
#ifdef _WIN32
    InterlockedOr64((volatile LONG64 *)word, (LONG64)bit);
#else
    __atomic_fetch_or(word, bit, __ATOMIC_RELEASE);
#endif
}
static int disk_service(void) {
    if (!disk_bell) return 0;
#ifdef _WIN32
    uint64_t bits = (uint64_t)InterlockedExchange64((volatile LONG64 *)&disk_pending, 0);
#else
    uint64_t bits = __atomic_exchange_n(&disk_pending, 0, __ATOMIC_ACQUIRE);
#endif
    if (!bits) return 0;
    for (unsigned cpu = 0; cpu < session_cpus; ++cpu) {
        if (!(bits & (UINT64_C(1) << cpu))) continue;
        unsigned char *window = disk_pages + cpu * PAGE_LANE;
        uint64_t op, len;
        memcpy(&op, window, 8);
        memcpy(&len, window + 11 * 8, 8);
        if (op != 29 || !len || len > 4096) exit(2);
        session_disk_submit(disk_device, window, PAGE_LANE);
#ifdef SESSION_DISK_STATS
        uint64_t error;
        memcpy(&error, window + 12 * 8, 8);
        ++page_completions;
        page_errors += error != 0;
#endif
    }
    // Never access these windows after publication until resubmitted.
    disk_post(disk_header + 43, bits);
    return 1;
}
#endif

#ifdef SESSION_DISK_TRACE
// Optional POSIX diagnostic. launchd may terminate the monitor without a
// detach, so use a new shared file and publish complete records per lane.
// The trace path is supplied by the test builder, never by the workload.
#include <fcntl.h>
#include <sys/mman.h>
#include <time.h>
#include <unistd.h>
enum { DISK_RECORDS = 262144 };
struct disk_record { uint64_t begin, end, op, requested; };
struct disk_lane {
    uint64_t used, dropped;
    struct disk_record events[DISK_RECORDS];
};
static struct disk_lane *disk_trace;
static uint64_t disk_time(void) {
    struct timespec t;
    if (clock_gettime(CLOCK_MONOTONIC, &t)) exit(2);
    return (uint64_t)t.tv_sec * 1000000000 + t.tv_nsec;
}
static int trace_open(void) {
    size_t size = session_cpus * sizeof *disk_trace;
    int fd = open(SESSION_DISK_TRACE, O_RDWR | O_CREAT | O_EXCL, 0600);
    if (fd < 0) return 0;
    if (ftruncate(fd, size)) { close(fd); return 0; }
    disk_trace = mmap(NULL, size, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    close(fd);
    return disk_trace != MAP_FAILED;
}
#endif

#ifdef SESSION_DISK_STATS
// Monitor-only breakdown, one writer per lane. Bucket zero covers unknown
// opcodes. Neither request validation nor device service depends on it.
enum { DISK_OPS = 33 };
struct disk_sample { uint64_t calls, requested, errors; };
static struct disk_sample (*disk_stats)[DISK_OPS];
#endif

// A product launch uses an immutable, empty Session image. Its private
// input arrives on an anonymous pipe, never in a process argument or a file.
// Append it in already mapped heap pages before attaching any devices.
static int disk_command;
#ifdef SESSION_STREAM
static int net_outbound;
#endif
#ifdef SESSION_CONSOLE
static int screen_grant(void);
#endif
static int disk_launch(void *ram, uint64_t *h) {
    uint64_t request[3]; // linked CPUs, RAM grant, input size
    if (!disk_command) return 1;
    if (!disk_path || disk_create || h[4] || h[18] != 1 ||
        fread(request, sizeof request, 1, stdin) != 1 ||
        request[0] != session_cpus || request[1] != h[2] ||
        request[2] < 8 || request[2] > h[2] - 8192 - h[5]) return 0;
    unsigned char *payload = (unsigned char *)ram + h[5];
    if (fread(payload, 1, request[2], stdin) != request[2] ||
        (memcmp(payload, "TRAMESD3", 8) && memcmp(payload, "TRAMESD4", 8) &&
         memcmp(payload, "TRAMESD5", 8))) return 0;
    int tag = fgetc(stdin);
    if (payload[7] != '3' && tag != 'T') return 0;
#ifdef SESSION_CONSOLE
    if (tag == 'T') {
        if (!screen_grant()) return 0;
        tag = fgetc(stdin);
    }
#endif
#ifdef SESSION_STREAM
    // Only the private control pipe grants an outbound gateway. The launch
    // payload (including argv, environment and stdin) cannot select it.
    if (tag == 'N') {
        net_outbound = 1;
        tag = fgetc(stdin);
    }
#endif
    if (tag != EOF || ferror(stdin)) return 0;
    h[3] = h[5];
    h[4] = request[2];
    h[5] += (request[2] + 4095) & ~UINT64_C(4095);
    return 1;
}

static int disk_options(int argc, char **argv) {
    if (argc == 5 && !strcmp(argv[2], "--launch") && !strcmp(argv[3], "--disk")) {
        disk_command = 1;
        disk_path = argv[4];
        if (!*disk_path) exit(2);
        return 3;
    }
    if (argc < 6 || strcmp(argv[2], "--capture")) return argc;
    disk_create = !strcmp(argv[argc - 2], "--init-disk");
    if (!disk_create && strcmp(argv[argc - 2], "--disk")) return argc;
    disk_path = argv[argc - 1];
    if (!*disk_path) exit(2);
    return argc - 2;
}
static int disk_attach(void *ram) {
    if (!disk_path) return 1;
    uint64_t *h = (uint64_t *)ram + 0x100000 / 8;
    if (!disk_launch(ram, h)) return 0;
    if (!session_cpus || h[2] < 8192 || h[5] > h[2] - 8192) return 0;
    uint64_t room = (h[2] - 8192 - h[5]) / session_cpus;
    if (room < 65536) return 0;
    disk_stride = room >= 65536 + 4096 ? 65536 + 4096 : 65536;
#ifdef SESSION_DISK_TRACE
    if (!trace_open()) return 0;
#endif
#ifdef SESSION_DISK_STATS
    disk_stats = calloc(session_cpus, sizeof *disk_stats);
    if (!disk_stats) return 0;
#endif
    disk_device = session_disk_open(disk_path, disk_create);
    if (!disk_device) return 0;
    disk_windows = (unsigned char *)ram + h[5];
    h[23] = session_disk_version();
    h[24] = h[5];
    h[25] = disk_stride;
    h[26] = disk_create;
    h[5] += (uint64_t)session_cpus * disk_stride;
#if defined(SESSION_STREAM) || defined(SESSION_CONSOLE)
    if (session_cpus <= 64 && room >= disk_stride + PAGE_LANE) {
        disk_header = h;
        h[42] = h[5];
        disk_pages = (unsigned char *)ram + h[5];
        h[5] += (uint64_t)session_cpus * PAGE_LANE;
    }
#endif
    return 1;
}
static int disk_submit(unsigned cpu) {
    if (!disk_device || cpu >= session_cpus) return 0;
    unsigned char *window = disk_windows + (size_t)cpu * disk_stride;
#if defined(SESSION_STREAM) || defined(SESSION_CONSOLE)
    if (disk_bell) {
        uint64_t opcode;
        memcpy(&opcode, window, sizeof opcode);
        if (!opcode) {
            disk_post(&disk_pending, UINT64_C(1) << cpu);
            disk_bell();
            return 1;
        }
    }
#endif
#if defined(SESSION_DISK_STATS) || defined(SESSION_DISK_TRACE)
    // Fixed little-endian Packet layout in storage/provider/device.rs.
    uint64_t op, bytes;
    memcpy(&op, window, sizeof op);
    memcpy(&bytes, window + 11 * 8, sizeof bytes);
#endif
#ifdef SESSION_DISK_STATS
    uint64_t error;
    struct disk_sample *bucket = &disk_stats[cpu][op < DISK_OPS ? op : 0];
    bucket->calls++;
    bucket->requested += bytes;
#endif
#ifdef SESSION_DISK_TRACE
    uint64_t begin = disk_time();
#endif
    session_disk_submit(disk_device, window, disk_stride);
#ifdef SESSION_DISK_TRACE
    uint64_t end = disk_time();
    struct disk_lane *lane = &disk_trace[cpu];
    if (lane->used < DISK_RECORDS) {
        lane->events[lane->used] = (struct disk_record){begin, end, op, bytes};
        lane->used++;
    } else {
        lane->dropped++;
    }
#endif
#ifdef SESSION_DISK_STATS
    memcpy(&error, window + 12 * 8, sizeof error);
    bucket->errors += error != 0;
#endif
    return 1;
}
static void disk_detach(void) {
    if (disk_device) session_disk_close(disk_device);
    disk_device = NULL;
#ifdef SESSION_DISK_TRACE
    if (disk_trace && disk_trace != MAP_FAILED) munmap(disk_trace, session_cpus * sizeof *disk_trace);
    disk_trace = NULL;
#endif
#ifdef SESSION_DISK_STATS
    if (!disk_stats) return;
#if defined(SESSION_STREAM) || defined(SESSION_CONSOLE)
    printf("DISK_PAGES completed=%llu errors=%llu\n", (unsigned long long)page_completions,
           (unsigned long long)page_errors);
#endif
    for (unsigned op = 0; op < DISK_OPS; ++op) {
        unsigned long long calls = 0, bytes = 0, errors = 0;
        for (unsigned i = 0; i < session_cpus; ++i) {
            calls += disk_stats[i][op].calls;
            bytes += disk_stats[i][op].requested;
            errors += disk_stats[i][op].errors;
        }
        if (calls) printf("DISK op=%u calls=%llu requested=%llu errors=%llu\n",
                          op, calls, bytes, errors);
    }
    free(disk_stats);
    disk_stats = NULL;
#endif
}
