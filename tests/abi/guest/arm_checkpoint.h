// SPDX-License-Identifier: GPL-3.0-or-later
// Trusted, same-build snapshots for the two-CPU ARM fixture. Devices
// have drained before freeze and are recreated from the loan manifest.
#include <fcntl.h>
#define ARM_SAVED UINT64_C(0x3250414e534d5241)
#ifdef __APPLE__
static uint64_t offset;
#endif

static uint64_t *saved_cpu(unsigned index) {
    return (uint64_t *)(base + 0xa500 + index * 64);
}

static void request_checkpoint(void) {
    _Atomic uint32_t *phase = (_Atomic uint32_t *)(base + 0x1e0000);
    uint64_t until = now() + 2000000000;
    uint32_t state;
    while (!(state = atomic_load_explicit(phase, memory_order_acquire))) check_timeout(until);
    if (state != 1 && state != 3) exit(2);
    // The last two ranges each have one active page. Preserve both the
    // pending recall and its timer across creation of the new VM.
    command(1, 2, 500000, 1);
    unsigned count = 1;
    // State 3 enters a timed wait just after publication. A duplicate
    // recall acknowledged from idle proves CPU 0 has saved its frame.
    while (state == 3 && (sample(3) & 1)) {
        check_timeout(until);
        command(1, 2, 500000, ++count);
    }
    command(2, 0, 100000, count + 1);
    pulse(33);
    pulse(34);
}

// Detect accidental corruption in this trusted test image. This does
// not authenticate the source. Never accept an untrusted kernel here.
static uint64_t image_sum(void) {
    uint64_t hash = UINT64_C(14695981039346656037);
    for (unsigned i = 0; i < RAM; ++i)
        hash = (hash ^ base[i]) * UINT64_C(1099511628211);
    return hash;
}

static void save_checkpoint(unsigned live) {
    if (!cores[0].frozen || !cores[1].frozen || atomic_load(&done) || sample(2)) exit(2);
    uint64_t *header = (uint64_t *)(base + 0xa600);
    header[0] = ARM_SAVED;
    header[1] = live;
    header[2] = header[3] = 0;
    for (unsigned cpu = 0; cpu < 2; ++cpu) {
        uint64_t *r = saved_cpu(cpu);
        if (r[0] != 0x1840 + cpu || !r[2]) exit(2);
        if (header[2] < r[2]) header[2] = r[2];
        // The new VM must start on clean kernel stacks. This also
        // avoids keeping stale kernel stack data in the file.
        memset(base + (cpu ? 0x102000 : 0xf0000), 0xa5, 65536);
    }
    header[3] = image_sum();
    int fd = open(save_path, O_CREAT | O_EXCL | O_WRONLY, 0600);
    if (fd < 0) { perror("checkpoint"); exit(2); }
    FILE *out = fdopen(fd, "wb");
    if (!out || fwrite(base, 1, RAM, out) != RAM || fclose(out)) exit(2);
    printf("SAVED %u %llu %llu %llu %llu\n", live, (unsigned long long)saved_cpu(0)[1],
           (unsigned long long)saved_cpu(1)[1], (unsigned long long)header[2],
           (unsigned long long)sample(1));
    status = 0x1840;
}

static void load_checkpoint(void) {
    uint64_t *header = (uint64_t *)(base + 0xa600);
    if (header[0] != ARM_SAVED || header[1] & ~UINT64_C(0xfe) || !header[2]) exit(2);
    uint64_t expected_sum = header[3];
    header[3] = 0;
    if (image_sum() != expected_sum) {
        fprintf(stderr, "damaged ARM checkpoint\\n");
        exit(2);
    }
    for (unsigned cpu = 0; cpu < 2; ++cpu) {
        uint64_t *r = saved_cpu(cpu);
        if (r[0] != 0x1840 + cpu || !r[2] || r[2] > header[2]) exit(2);
        cores[cpu].prior = *(uint32_t *)(base + 0xa104 + cpu * 512);
        if (damage && r[1]) {
            if (r[3] < 0x20000 || r[3] >= 0xd0000 || r[3] % 8) exit(2);
            *(uint64_t *)(base + r[3]) ^= UINT64_C(1) << 60;
        }
    }
    uint64_t *aliases = (uint64_t *)(base + 0xb000);
    for (unsigned slot = 1; slot < SLOTS; ++slot) {
        bool active = (header[1] & (1u << slot)) != 0;
        uint64_t ipa = POOL_BASE + slot * RANGE;
        for (unsigned i = slot * 64; i < (slot + 1) * 64; ++i) {
            uint64_t expected = active ? (UINT64_C(3) << 53 | (POOL_BASE + i * 4096) | 0x703) : 0;
            if (aliases[i] != expected) exit(2);
        }
        if (!active) continue;
        loans[slot] = mmap(NULL, RANGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (loans[slot] == MAP_FAILED) exit(2);
        memcpy(loans[slot], base + ipa, RANGE);
        memset(base + ipa, 0xdd, RANGE);
#ifdef __APPLE__
        sys_icache_invalidate(loans[slot], RANGE);
        CHECK(hv_vm_map(loans[slot], ipa, RANGE, HV_MEMORY_READ | HV_MEMORY_WRITE | HV_MEMORY_EXEC));
#else
        struct kvm_userspace_memory_region region = {
            .slot = slot, .guest_phys_addr = ipa, .memory_size = RANGE,
            .userspace_addr = (uintptr_t)loans[slot],
        };
        CALL(provider, KVM_SET_USER_MEMORY_REGION, &region);
#endif
    }
    // Start both CPUs on one clock, excluding the offline interval.
#ifdef __APPLE__
    offset = mach_absolute_time() - header[2];
#else
    struct kvm_one_reg counter = {
        .id = KVM_REG_ARM_TIMER_CNT, .addr = (uintptr_t)&header[2],
    };
    CALL(cores[0].cpu, KVM_SET_ONE_REG, &counter);
#endif
    if (damage) *(uint32_t *)(base + 0x1e0000) = 2;
    header[0] = 0;
}

static void await_expiry(void) {
    uint64_t start = now();
    while (!sample(2)) check_timeout(start + 1000000000);
    printf("RESUMED %llu %llu\n", (unsigned long long)sample(2),
           (unsigned long long)(now() - start));
    atomic_store_explicit((_Atomic uint32_t *)(base + 0x1e0000), 2, memory_order_release);
}
