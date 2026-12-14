// SPDX-License-Identifier: GPL-3.0-or-later
// Two host threads for two physical execution slots. The device handles
// idle, kick, memory grants and termination. The host never selects tasks.
struct worker {
    unsigned index;
    pthread_t thread;
    unsigned sleeps, kicks, grants, returns, denied;
    uint64_t held;
    unsigned prior;
    bool frozen;
#ifdef __APPLE__
    hv_vcpu_t cpu;
    hv_vcpu_exit_t *stop;
#else
    int cpu;
    struct kvm_run *stop;
#endif
};
static struct worker cores[2];
static pthread_mutex_t gate = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t bell = PTHREAD_COND_INITIALIZER;
static bool token[2];
static unsigned online;
static atomic_bool done;
static uint32_t status;

#ifndef __APPLE__
static _Thread_local struct kvm_run *local_run;
static void stop_peer(int sig) {
    (void)sig;
    // Also cancel a KVM_RUN that races signal delivery.
    local_run->immediate_exit = 1;
}
#endif

enum { POOL_BASE = 2 << 20, RANGE = 64 * 4096, SLOTS = 8 };
_Static_assert(POOL_BASE + RANGE * SLOTS == TEXT_IPA, "loan pool overlaps EL1");
static unsigned char *base;
static void *loans[SLOTS];

// Serialized by the device lock, never by a Guest guard. Refuse stale
// replays, duplicate grants, unverifiable aliases and unowned returns.
static void exchange(struct worker *w, uint32_t data) {
    unsigned slot = data >> 1 & 7, grow = data & 1;
    unsigned seq = w->prior + w->grants + w->returns + w->denied + 1;
    if (!slot || (data >> 4) != seq || grow == !!loans[slot]) exit(2);
    uint32_t *reply = (uint32_t *)(base + 0xa100 + 512 * w->index);
    uint64_t *aliases = (uint64_t *)(base + 0xb000);
    for (unsigned i = slot * 64; i < (slot + 1) * 64; ++i)
        if (aliases[i]) exit(2);
    if (grow && refuse && slot == 2) {
        ++w->denied;
        *reply = 0;
        return;
    }
    // The second recall closes slot 2. Delay stage-2 retirement, not
    // the user mapping change, to distinguish this from a pinned frame.
    if (delay_return && !grow && slot == 2) usleep(10000);
    uint64_t ipa = POOL_BASE + RANGE * slot;
    if (grow) {
        loans[slot] = mmap(NULL, RANGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (loans[slot] == MAP_FAILED) exit(2);
        memset(loans[slot], 0x80 | (seq & 127), RANGE);
        ++w->grants;
    } else ++w->returns;
#ifdef __APPLE__
    if (grow) CHECK(hv_vm_map(loans[slot], ipa, RANGE, HV_MEMORY_READ | HV_MEMORY_WRITE | HV_MEMORY_EXEC));
    else CHECK(hv_vm_unmap(ipa, RANGE));
#else
    struct kvm_userspace_memory_region region = {
        .slot = slot, .guest_phys_addr = ipa, .memory_size = grow ? RANGE : 0,
        .userspace_addr = (uintptr_t)loans[slot],
    };
    CALL(provider, KVM_SET_USER_MEMORY_REGION, &region);
#endif
    if (!grow) {
        if (munmap(loans[slot], RANGE)) exit(2);
        loans[slot] = NULL;
    }
    if (revoke_grant && grow) {
        // Test only. Hold the first grant until the parent has revoked
        // write access. The handshake uses a dedicated resident user word.
        if (slot != 1 || seq != 1) exit(2);
        _Atomic uint32_t *phase = (_Atomic uint32_t *)(base + 0x1e0000);
        atomic_store_explicit(phase, 1, memory_order_release);
        uint64_t until = now() + 1000000000;
        while (atomic_load_explicit(phase, memory_order_acquire) != 2) {
            if (now() >= until) {
                fprintf(stderr, "peer failed to revoke during grant\n");
                exit(2);
            }
            usleep(100);
        }
    }
    *reply = data;
}

static void device(struct worker *w, uint64_t ipa, uint32_t data) {
    unsigned me = w->index, peer = 1 - me;
    if (ipa == ENDPOINT + 8 && data == 3) {
        if (w->held) exit(2);
        uint64_t start = now();
        usleep(3000);
        w->held = now() - start;
        return;
    }
    pthread_mutex_lock(&gate);
    if (atomic_load(&done)) {
        pthread_mutex_unlock(&gate);
        return;
    }
    if (save_path && ipa == ENDPOINT + 24 && data == 0x1840 + me) {
        w->frozen = true;
        pthread_cond_broadcast(&bell);
        while (!cores[peer].frozen && !atomic_load(&done))
            pthread_cond_wait(&bell, &gate);
    } else if (ipa == ENDPOINT) {
        status = data;
        atomic_store(&done, true);
        pthread_cond_broadcast(&bell);
#ifdef __APPLE__
        CHECK(hv_vcpus_exit(&cores[peer].cpu, 1));
#else
        if (pthread_kill(cores[peer].thread, SIGUSR1)) exit(2);
#endif
    } else if (elastic && ipa == ENDPOINT + 16) {
        exchange(w, data);
    } else if (ipa == ENDPOINT + 8 && data == 1) {
        ++w->sleeps;
        while (!token[me] && !atomic_load(&done)) pthread_cond_wait(&bell, &gate);
        token[me] = false;
    } else if (ipa == ENDPOINT + 8 && data == 2) {
        ++w->kicks;
        if (token[peer]) exit(2);
        token[peer] = true;
        pthread_cond_broadcast(&bell);
    } else {
        fprintf(stderr, "unexpected MMIO %#llx %#x\n", (unsigned long long)ipa, data);
        exit(2);
    }
    pthread_mutex_unlock(&gate);
}

#include "arm_pressure.h"
#include "arm_checkpoint.h"

static void *execute(void *arg) {
    struct worker *w = arg;
#ifdef __APPLE__
    CHECK(hv_vcpu_create(&w->cpu, &w->stop, NULL));
    affinity(w->cpu, w->index);
    CHECK(hv_vcpu_set_reg(w->cpu, HV_REG_PC, 0x10000));
    CHECK(hv_vcpu_set_reg(w->cpu, HV_REG_CPSR, 0x3c5));
    CHECK(hv_vcpu_set_reg(w->cpu, HV_REG_X0, w->index | (restoring ? 2 : 0)));
    if (restoring) CHECK(hv_vcpu_set_vtimer_offset(w->cpu, offset));
#else
    local_run = w->stop;
#endif
    pthread_mutex_lock(&gate);
    ++online;
    pthread_cond_broadcast(&bell);
    while (online < 2) pthread_cond_wait(&bell, &gate);
    pthread_mutex_unlock(&gate);
    while (!atomic_load(&done) && !w->frozen) {
#ifdef __APPLE__
        CHECK(hv_vcpu_run(w->cpu));
        if (atomic_load(&done)) break;
        uint64_t value, pc;
        CHECK(hv_vcpu_get_reg(w->cpu, HV_REG_X0, &value));
        CHECK(hv_vcpu_get_reg(w->cpu, HV_REG_PC, &pc));
        uint64_t esr = w->stop->exception.syndrome;
        if (w->stop->reason != HV_EXIT_REASON_EXCEPTION || (esr >> 26) != 0x24 ||
            (esr & 0x1df0040) != 0x1800040) {
            fprintf(stderr, "CPU %u reason=%u pc=%#llx esr=%#llx\n", w->index,
                    w->stop->reason, pc, esr);
            exit(2);
        }
        CHECK(hv_vcpu_set_reg(w->cpu, HV_REG_PC, pc + 4));
        device(w, w->stop->exception.physical_address, (uint32_t)value);
#else
        int result = ioctl(w->cpu, KVM_RUN, 0);
        if (atomic_load(&done)) break;
        checked(result, "KVM_RUN");
        if (w->stop->exit_reason != KVM_EXIT_MMIO || !w->stop->mmio.is_write ||
            w->stop->mmio.len != 4) {
            fprintf(stderr, "CPU %u reason=%u\n", w->index, w->stop->exit_reason);
            exit(2);
        }
        uint32_t value;
        memcpy(&value, w->stop->mmio.data, sizeof(value));
        device(w, w->stop->mmio.phys_addr, value);
#endif
    }
    // Do not destroy a vCPU while the last device call targets it.
    pthread_mutex_lock(&gate);
    pthread_mutex_unlock(&gate);
#ifdef __APPLE__
    CHECK(hv_vcpu_destroy(w->cpu));
#endif
    return NULL;
}

static uint32_t run_pair(unsigned char *ram, uint64_t *elapsed) {
    base = ram;
    size_t initial = elastic ? POOL_BASE + RANGE : RAM;
#ifdef __APPLE__
    sys_icache_invalidate(ram, RAM);
    CHECK(hv_vm_create(NULL));
    create_gic();
    CHECK(hv_vm_map(ram, 0, initial, HV_MEMORY_READ | HV_MEMORY_WRITE | HV_MEMORY_EXEC));
    if (elastic) CHECK(hv_vm_map(ram + TEXT_IPA, TEXT_IPA, TEXT_BYTES,
                                HV_MEMORY_READ | HV_MEMORY_EXEC));
#else
    struct sigaction action = { .sa_handler = stop_peer };
    sigemptyset(&action.sa_mask);
    if (sigaction(SIGUSR1, &action, NULL)) exit(2);
    __builtin___clear_cache((char *)ram, (char *)ram + RAM);
    int kvm = checked(open("/dev/kvm", O_RDWR | O_CLOEXEC), "open kvm");
    if (CALL(kvm, KVM_GET_API_VERSION, 0) != KVM_API_VERSION ||
        !CALL(kvm, KVM_CHECK_EXTENSION, KVM_CAP_IMMEDIATE_EXIT)) exit(2);
    int vm = CALL(kvm, KVM_CREATE_VM, 0);
    provider = vm;
    struct kvm_userspace_memory_region region = {
        .memory_size = initial, .userspace_addr = (uintptr_t)ram,
    };
    CALL(vm, KVM_SET_USER_MEMORY_REGION, &region);
    if (elastic) {
        struct kvm_userspace_memory_region text = {
            .slot = SLOTS, .guest_phys_addr = TEXT_IPA, .memory_size = TEXT_BYTES,
            .userspace_addr = (uintptr_t)(ram + TEXT_IPA),
        };
        CALL(vm, KVM_SET_USER_MEMORY_REGION, &text);
    }
    int size = CALL(kvm, KVM_GET_VCPU_MMAP_SIZE, 0);
    for (unsigned i = 0; i < 2; ++i) {
        int cpu = CALL(vm, KVM_CREATE_VCPU, i);
        struct kvm_vcpu_init init = {0};
        CALL(vm, KVM_ARM_PREFERRED_TARGET, &init);
        CALL(cpu, KVM_ARM_VCPU_INIT, &init);
        reg(cpu, KVM_REG_ARM_CORE_REG(regs.pc), 0x10000);
        reg(cpu, KVM_REG_ARM_CORE_REG(regs.pstate), 0x3c5);
        reg(cpu, KVM_REG_ARM_CORE_REG(regs.regs[0]), i | (restoring ? 2 : 0));
        cores[i].cpu = cpu;
        cores[i].stop = mmap(NULL, size, PROT_READ | PROT_WRITE, MAP_SHARED, cpu, 0);
        if (cores[i].stop == MAP_FAILED) exit(2);
    }
    create_gic(vm);
#endif
    if (restoring) load_checkpoint();
    uint64_t begin = now();
    for (unsigned i = 0; i < 2; ++i) {
        cores[i].index = i;
        if (pthread_create(&cores[i].thread, NULL, execute, &cores[i])) exit(2);
    }
    if (save_path) request_checkpoint();
    if (restoring && !damage) await_expiry();
    if (recall) drive_pressure();
    for (unsigned i = 0; i < 2; ++i) {
        if (pthread_join(cores[i].thread, NULL)) exit(2);
    }
    *elapsed = now() - begin;
    if (recall) pressure_result();
#ifdef __APPLE__
    CHECK(hv_vm_destroy());
#else
    for (unsigned i = 0; i < 2; ++i) {
        munmap(cores[i].stop, size);
        close(cores[i].cpu);
    }
    close(vm);
    close(kvm);
#endif
    for (unsigned i = 0; i < 2; ++i) {
        uint64_t *r = (uint64_t *)(ram + 0xa000 + 512 * i);
        size_t low = i ? 0x102000 : 0xf0000, top = low + 65536;
        while (low < top && ram[low] == 0xa5) ++low;
        if (cores[i].held || r[20]) {
            printf("HOLD %u %llu %llu %llu\n", i, (unsigned long long)cores[i].held,
                   (unsigned long long)r[20], (unsigned long long)r[21]);
        }
        printf("CPU %u %zu %u %u", i, top - low, cores[i].sleeps, cores[i].kicks);
        for (unsigned j = 4; j <= 18; ++j)
            printf(" %llu", (unsigned long long)r[j]);
        putchar('\n');
    }
    if (elastic) {
        unsigned live = 0;
        for (unsigned i = 1; i < SLOTS; ++i) {
            if (!loans[i]) continue;
            if (save_path) memcpy(ram + POOL_BASE + RANGE * i, loans[i], RANGE);
            live |= 1u << i;
            if (munmap(loans[i], RANGE)) exit(2);
        }
        if (save_path) save_checkpoint(live);
        printf("LOANS %u %u %u %u %u %u %u\n", live, cores[0].grants, cores[1].grants,
               cores[0].returns, cores[1].returns, cores[0].denied, cores[1].denied);
    }
    return status;
}
