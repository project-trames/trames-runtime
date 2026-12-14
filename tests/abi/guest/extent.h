// SPDX-License-Identifier: GPL-3.0-or-later
// Trusted fixture only. Boot-owned memory slots. Never accept guest addresses.
#include <stdint.h>
#include <string.h>

enum { RAM = 4 << 20, EXTENT = 64 * 4096, MAX_SLOTS = 4 };

struct provider {
    unsigned char *ram;
    uint64_t mode;
    uint32_t sequence;
    unsigned grants, returns, base, slots, active, peak, first_return;
#ifdef _WIN32
    WHV_PARTITION_HANDLE vm;
#else
    int vm;
#endif
};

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
    if (!slots || slots > MAX_SLOTS || p->mode > 8 ||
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
    }
    uint64_t *pressure = (uint64_t *)(p->ram + 0xa288);
    if (sequence == 4 && p->mode >= 5 && p->mode <= 7) {
        unsigned keep = p->mode == 5 ? 4 : p->mode == 6 ? 2 : 0;
        unsigned us = p->mode == 7 ? 5000 : 1000000;
        *pressure = ((uint64_t)2 << 32) | ((uint64_t)us << 8) | keep;
    } else if (p->mode == 6 && sequence == 5) {
        // An older request must not relax the active two-slot target.
        *pressure = ((uint64_t)1 << 32) | 4;
    }
    *reply = request;
    return 1;
}

static void report_extent(const struct provider *p) {
    if (p->mode) printf("EXTENT %u %u %u\n", (unsigned)p->sequence, p->grants, p->returns);
    if (p->slots > 1) {
        const uint64_t *samples = (const uint64_t *)(p->ram + 0xa290);
        printf("PRESSURE %u %u %u %llu %llu\n", p->peak, p->active, p->first_return,
               (unsigned long long)samples[0], (unsigned long long)samples[1]);
    }
}
