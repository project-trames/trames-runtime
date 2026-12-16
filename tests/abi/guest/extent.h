// SPDX-License-Identifier: GPL-3.0-or-later
// Trusted fixture only. Boot-owned memory slots. Never accept guest addresses.
#include <stdint.h>
#include <string.h>

enum { RAM = 4 << 20, EXTENT = 64 * 4096, MAX_SLOTS = 4 };

struct provider {
    unsigned char *ram;
    int session;
    uint64_t mode;
    uint32_t sequence;
    double sent, returned;
    unsigned grants, returns, base, slots, active, peak, first_return;
#ifdef _WIN32
    WHV_PARTITION_HANDLE vm;
    HANDLE injection;
#else
    int vm;
    pthread_t injection;
#endif
};

static void publish_pressure(struct provider *p, uint64_t word) {
#ifdef _WIN32
    InterlockedExchange64((volatile LONG64 *)(p->ram + 0xa288), (LONG64)word);
#else
    __atomic_store_n((uint64_t *)(p->ram + 0xa288), word, __ATOMIC_RELAXED);
#endif
}

// Test-only one-shot source of external memory pressure. It never handles
// requests or owns the slot table. The worker joins it before VM teardown.
#ifdef _WIN32
static DWORD WINAPI inject_pressure(void *argument) {
    struct provider *p = argument;
    Sleep(25);
    p->sent = now_seconds();
    publish_pressure(p, ((uint64_t)3 << 32) | ((uint64_t)1000000 << 8));
    if (p->mode >= 11) return 0; // negative control: no interrupt
    WHV_INTERRUPT_CONTROL irq = {0}; // fixed, physical, edge, CPU 0
    irq.Vector = 66;
    return FAILED(WHvRequestInterrupt(p->vm, &irq, sizeof(irq))) ? 1 : 0;
}
#else
static void *inject_pressure(void *argument) {
    struct provider *p = argument;
    if (usleep(25000)) return argument;
    p->sent = now_seconds();
    publish_pressure(p, ((uint64_t)3 << 32) | ((uint64_t)1000000 << 8));
    if (p->mode >= 11) return NULL;
    struct kvm_msi msi = {.address_lo = 0xfee00000, .data = 66};
    return ioctl(p->vm, KVM_SIGNAL_MSI, &msi) > 0 ? NULL : argument;
}
#endif

static int join_injection(struct provider *p) {
    if (p->mode < 9 || p->grants < 4) return 1;
#ifdef _WIN32
    DWORD status = 1;
    if (WaitForSingleObject(p->injection, 5000) != WAIT_OBJECT_0 ||
        !GetExitCodeThread(p->injection, &status)) return 0;
    CloseHandle(p->injection);
    return status == 0;
#else
    void *status = NULL;
    return !pthread_join(p->injection, &status) && !status;
#endif
}

static int resize_slot(struct provider *p, unsigned slot, int grow) {
    unsigned gpa = p->base + slot * EXTENT;
    void *tail = p->ram + gpa;
#ifdef _WIN32
    if (grow) {
        if (!VirtualAlloc(tail, EXTENT, MEM_COMMIT, PAGE_READWRITE)) return 0;
        memset(tail, 0xa5, EXTENT);
        return SUCCEEDED(WHvMapGpaRange(p->vm, tail, gpa, EXTENT,
            WHvMapGpaRangeFlagRead | WHvMapGpaRangeFlagWrite | WHvMapGpaRangeFlagExecute));
    }
    return SUCCEEDED(WHvUnmapGpaRange(p->vm, gpa, EXTENT)) &&
        VirtualFree(tail, EXTENT, MEM_DECOMMIT);
#else
    if (grow) {
        if (mprotect(tail, EXTENT, PROT_READ | PROT_WRITE)) return 0;
        memset(tail, 0xa5, EXTENT);
    }
    struct kvm_userspace_memory_region region = {
        .slot = 1 + slot, .guest_phys_addr = gpa, .memory_size = grow ? EXTENT : 0,
        .userspace_addr = (uintptr_t)tail,
    };
    if (ioctl(p->vm, KVM_SET_USER_MEMORY_REGION, &region)) return 0;
    return grow || (!mprotect(tail, EXTENT, PROT_NONE) && !madvise(tail, EXTENT, MADV_DONTNEED));
#endif
}

static unsigned initial_size(struct provider *p, void *ram) {
    p->ram = (unsigned char *)ram;
    p->mode = ((uint64_t *)ram)[0x11f068 / 8];
    if (!p->mode) return RAM;
    uint64_t slots = ((uint64_t *)ram)[0x11f070 / 8];
    if (!slots || slots > MAX_SLOTS || p->mode > 12 ||
        ((uint64_t *)ram)[0x11f060 / 8]) return 0;
    p->slots = (unsigned)slots;
    unsigned bytes = p->slots * EXTENT;
    p->base = RAM - bytes;
#ifdef _WIN32
    if (!VirtualFree(p->ram + p->base, bytes, MEM_DECOMMIT)) return 0;
#else
    if (mprotect(p->ram + p->base, bytes, PROT_NONE) ||
        madvise(p->ram + p->base, bytes, MADV_DONTNEED)) return 0;
#endif
    return p->base;
}

static int handle_extent(struct provider *p, uint32_t request) {
    uint32_t sequence = request >> 4;
    unsigned slot = (request >> 1) & 7;
    int grow = (int)(request & 1);
    if (!p || !p->mode || slot >= p->slots || sequence != p->sequence + 1 ||
        (!!(p->active & (1u << slot))) == grow) return 0;
    p->sequence = sequence;
    uint32_t *reply = (uint32_t *)(p->ram + 0xa280);
    if (p->mode == 4 && sequence >= 3) {
        // Replay the successful grant from before the first return.
        if (sequence != 3) return 0;
        *reply = 0x11;
        return 1;
    }
    if (p->mode == 2 || p->mode == 3 || (p->mode == 8 && grow && sequence >= 3)) {
        if (sequence != (p->mode == 8 ? 3u : 1u)) return 0;
        *reply = p->mode == 3 ? 0 : UINT32_MAX;
        return 1;
    }
    if (!grow) {
        unsigned base = p->base + slot * EXTENT;
        // Independent test oracle, never a production scan. Also check
        // inaccessible leaves, since PROT_NONE retains a physical owner.
        const uint64_t *user = (const uint64_t *)(p->ram + 0x7000);
        const uint64_t *alias = (const uint64_t *)(p->ram + 0xb000);
        for (unsigned i = 0; i < 512; ++i) {
            uint64_t frame = user[i] & 0x3ff000;
            uint64_t direct = alias[i] & 0x3ff000;
            if ((frame >= base && frame < base + EXTENT) ||
                (direct >= base && direct < base + EXTENT)) return 0;
        }
    }
    if (!resize_slot(p, slot, grow)) return 0;
    if (grow) {
        ++p->grants;
        p->active |= 1u << slot;
        unsigned count = p->grants - p->returns;
        if (count > p->peak) p->peak = count;
    } else {
        if (!p->returns) p->first_return = slot;
        ++p->returns;
        p->active &= ~(1u << slot);
        if (!p->active && p->mode >= 9) p->returned = now_seconds();
    }
    if (sequence == 4 && p->mode >= 5 && p->mode != 8) {
        unsigned keep = p->mode == 6 ? 2 : p->mode == 7 ? 0 : 4;
        unsigned us = p->mode == 7 ? 5000 : 1000000;
        publish_pressure(p, ((uint64_t)2 << 32) | ((uint64_t)us << 8) | keep);
        if (p->mode >= 9) {
#ifdef _WIN32
            p->injection = CreateThread(NULL, 0, inject_pressure, p, 0, NULL);
            if (!p->injection) return 0;
#else
            if (pthread_create(&p->injection, NULL, inject_pressure, p)) return 0;
#endif
        }
    } else if (p->mode == 6 && sequence == 5) {
        // An older request must not relax the active two-slot target.
        publish_pressure(p, ((uint64_t)1 << 32) | 4);
    }
    *reply = request;
    return 1;
}

static void report_extent(const struct provider *p) {
    if (p->mode) printf("EXTENT %u %u %u\n", (unsigned)p->sequence, p->grants, p->returns);
    if (p->slots > 1) {
        const uint64_t *samples = (const uint64_t *)(p->ram + 0xa290);
        if (p->mode >= 9) {
            printf("RECALL %llu %.0f\n", (unsigned long long)samples[2],
                   (p->returned - p->sent) * 1e9);
        }
        printf("PRESSURE %u %u %u %llu %llu\n", p->peak, p->active, p->first_return,
               (unsigned long long)samples[0], (unsigned long long)samples[1]);
    }
}
