// SPDX-License-Identifier: GPL-3.0-or-later
// Trusted fixture only. One boot-owned slot. Never accept guest addresses.
#include <stdint.h>
#include <string.h>

enum { RAM = 4 << 20, EXTENT = 64 * 4096, LOAN = RAM - EXTENT };

struct provider {
    unsigned char *ram;
    uint64_t mode;
    uint32_t sequence;
    unsigned grants, returns;
#ifdef _WIN32
    WHV_PARTITION_HANDLE vm;
#else
    int vm;
#endif
};

static int resize_slot(struct provider *p, int grow) {
    void *tail = p->ram + LOAN;
#ifdef _WIN32
    if (grow) {
        if (!VirtualAlloc(tail, EXTENT, MEM_COMMIT, PAGE_READWRITE)) return 0;
        memset(tail, 0xa5, EXTENT);
        return SUCCEEDED(WHvMapGpaRange(p->vm, tail, LOAN, EXTENT,
            WHvMapGpaRangeFlagRead | WHvMapGpaRangeFlagWrite | WHvMapGpaRangeFlagExecute));
    }
    return SUCCEEDED(WHvUnmapGpaRange(p->vm, LOAN, EXTENT)) &&
        VirtualFree(tail, EXTENT, MEM_DECOMMIT);
#else
    if (grow) {
        if (mprotect(tail, EXTENT, PROT_READ | PROT_WRITE)) return 0;
        memset(tail, 0xa5, EXTENT);
    }
    struct kvm_userspace_memory_region region = {
        .slot = 1, .guest_phys_addr = LOAN, .memory_size = grow ? EXTENT : 0,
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
    if (p->mode > 4 || ((uint64_t *)ram)[0x11f060 / 8]) return 0;
#ifdef _WIN32
    if (!VirtualFree(p->ram + LOAN, EXTENT, MEM_DECOMMIT)) return 0;
#else
    if (mprotect(p->ram + LOAN, EXTENT, PROT_NONE) ||
        madvise(p->ram + LOAN, EXTENT, MADV_DONTNEED)) return 0;
#endif
    return LOAN;
}

static int handle_extent(struct provider *p, uint32_t sequence) {
    if (!p || !p->mode || sequence != p->sequence + 1 || !sequence) return 0;
    p->sequence = sequence;
    uint32_t *reply = (uint32_t *)(p->ram + 0xa280);
    if (p->mode == 4 && sequence >= 3) {
        // Replay the successful grant from before the first return.
        if (sequence != 3) return 0;
        *reply = 1;
        return 1;
    }
    if (p->mode == 2 || p->mode == 3) {
        // Reject the first request explicitly or leave a stale completion.
        if (sequence != 1) return 0;
        *reply = p->mode == 2 ? UINT32_MAX : 0;
        return 1;
    }
    int grow = (int)(sequence & 1);
    if (!grow) {
        // Independent test oracle, never a production scan. Also check
        // inaccessible leaves, since PROT_NONE retains a physical owner.
        const uint64_t *user = (const uint64_t *)(p->ram + 0x7000);
        const uint64_t *alias = (const uint64_t *)(p->ram + 0xb000);
        for (unsigned i = 0; i < 512; ++i) {
            if ((user[i] & 0x3ff000) >= LOAN || (alias[i] & 0x3ff000) >= LOAN) return 0;
        }
    }
    if (!resize_slot(p, grow)) return 0;
    if (grow) ++p->grants;
    else ++p->returns;
    *reply = sequence;
    return 1;
}

static void report_extent(const struct provider *p) {
    if (p->mode) printf("EXTENT %u %u %u\n", (unsigned)p->sequence, p->grants, p->returns);
}
