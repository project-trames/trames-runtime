// SPDX-License-Identifier: GPL-3.0-or-later
// One host thread per secondary processor. The hardware GIC handles all
// scheduling interrupts, including idle wake and shutdown. No host work
// queue, task selection, register copying or per-syscall notifications.
struct peer {
    unsigned index;
    uint64_t returns;
    uint64_t exec_ns;
    uint64_t wfi_ns;
    unsigned char *ram;
    pthread_t thread;
#ifndef __APPLE__
    int cpu, size;
    struct kvm_run *stop;
#endif
};
#ifdef __APPLE__
static uint64_t mach_ticks_to_ns(uint64_t ticks) {
    mach_timebase_info_data_t tb = {0};
    mach_timebase_info(&tb);
    return tb.denom ? (uint64_t)((__uint128_t)ticks * tb.numer / tb.denom) : ticks;
}
static void sample_hvf_vcpu(hv_vcpu_t cpu, uint64_t *exec_ns, uint64_t *wfi_ns) {
    uint64_t ticks = 0;
    *exec_ns = 0;
    *wfi_ns = 0;
    if (hv_vcpu_get_exec_time(cpu, &ticks) == HV_SUCCESS)
        *exec_ns = mach_ticks_to_ns(ticks);
    if (__builtin_available(macOS 27.0, *)) {
        ticks = 0;
        if (hv_vcpu_get_wait_for_interrupt_time(cpu, &ticks) == HV_SUCCESS)
            *wfi_ns = mach_ticks_to_ns(ticks);
    }
}
#endif
static struct peer *peers;
static pthread_mutex_t startup = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t ready = PTHREAD_COND_INITIALIZER;
static unsigned created;
static bool released;

static void release_peers(void) {
    if (session_cpus == 1) return;
    pthread_mutex_lock(&startup);
    while (created != session_cpus - 1) pthread_cond_wait(&ready, &startup);
    released = true;
    pthread_cond_broadcast(&ready);
    pthread_mutex_unlock(&startup);
}

static void refill(struct peer *p) {
    unsigned char *page = p->ram + entropy_page(p->index);
    for (int i = 0; i < 4096; i += 256)
        if (getentropy(page + i, 256)) exit(2);
}
static void *serve_peer(void *arg) {
    struct peer *p = arg;
#ifdef __APPLE__
    hv_vcpu_t cpu;
    hv_vcpu_exit_t *stop;
    CHECK(hv_vcpu_create(&cpu, &stop, NULL));
    affinity(cpu, p->index);
    CHECK(hv_vcpu_set_reg(cpu, HV_REG_PC, 0x10000));
    CHECK(hv_vcpu_set_reg(cpu, HV_REG_CPSR, 0x3c5));
    CHECK(hv_vcpu_set_reg(cpu, HV_REG_X0, p->index));
#endif
    refill(p);
    pthread_mutex_lock(&startup);
    ++created;
    pthread_cond_broadcast(&ready);
    while (!released) pthread_cond_wait(&ready, &startup);
    pthread_mutex_unlock(&startup);
    for (;;) {
        uint64_t address;
        ++p->returns;
#ifdef __APPLE__
        CHECK(hv_vcpu_run(cpu));
        uint64_t esr = stop->exception.syndrome;
        if (stop->reason != HV_EXIT_REASON_EXCEPTION || (esr >> 26) != 0x24 ||
            (esr & 0x1c00040) != 0x1800040) {
            fprintf(stderr, "CPU %u reason=%u esr=%#llx\n", p->index, stop->reason, esr);
            exit(2);
        }
        address = stop->exception.physical_address;
#else
        int result;
        do { result = ioctl(p->cpu, KVM_RUN, 0); } while (result < 0 && errno == EINTR);
        checked(result, "KVM_RUN");
        if (p->stop->exit_reason != KVM_EXIT_MMIO || !p->stop->mmio.is_write ||
            p->stop->mmio.len != 4) exit(2);
        address = p->stop->mmio.phys_addr;
#endif
        if (address == ENDPOINT + 8) break;
        if (address == ENDPOINT + 48) {
            refill(p);
        } else if (address == ENDPOINT + 0x114) {
            if (!ram_transfer(p->ram, p->index)) exit(2);
        }
#ifdef SESSION_GPU
        else if (address == ENDPOINT + 0x110) {
            if (!gpu_submit(p->index)) exit(2);
        }
#endif
#ifdef SESSION_DISK
        else if (address == ENDPOINT + 0x108) {
            if (!disk_submit(p->index)) exit(2);
        }
#endif
#ifdef SESSION_CONSOLE
        else if (screen_mmio(address)) {}
#endif
#ifdef SESSION_STREAM
        else if (!net_mmio(address))
#else
        else
#endif
        {
            fprintf(stderr, "CPU %u failed at %#llx %.*s\n", p->index,
                    (unsigned long long)address, 3072, p->ram + 0x100400);
            exit(2);
        }
#ifdef __APPLE__
        uint64_t pc;
        CHECK(hv_vcpu_get_reg(cpu, HV_REG_PC, &pc));
        CHECK(hv_vcpu_set_reg(cpu, HV_REG_PC, pc + 4));
#endif
    }
#ifdef __APPLE__
    sample_hvf_vcpu(cpu, &p->exec_ns, &p->wfi_ns);
    CHECK(hv_vcpu_destroy(cpu));
#endif
    return NULL;
}
static void start_peers(unsigned char *ram, int vm, int size) {
    if (session_cpus == 1) return;
    peers = calloc(session_cpus - 1, sizeof(*peers));
    if (!peers) exit(2);
    for (unsigned i = 1; i < session_cpus; ++i) {
        struct peer *p = &peers[i - 1];
        p->index = i;
        p->ram = ram;
#ifdef __APPLE__
        (void)vm;
        (void)size;
#else
        p->size = size;
        p->cpu = CALL(vm, KVM_CREATE_VCPU, i);
        struct kvm_vcpu_init init = {0};
        CALL(vm, KVM_ARM_PREFERRED_TARGET, &init);
        CALL(p->cpu, KVM_ARM_VCPU_INIT, &init);
        reg(p->cpu, KVM_REG_ARM_CORE_REG(regs.pc), 0x10000);
        reg(p->cpu, KVM_REG_ARM_CORE_REG(regs.pstate), 0x3c5);
        reg(p->cpu, KVM_REG_ARM_CORE_REG(regs.regs[0]), i);
        p->stop = mmap(NULL, size, PROT_READ | PROT_WRITE, MAP_SHARED, p->cpu, 0);
        if (p->stop == MAP_FAILED) exit(2);
#endif
        if (pthread_create(&p->thread, NULL, serve_peer, p)) exit(2);
    }
#ifdef __APPLE__
    release_peers();
#endif
}
static void join_peers(unsigned char *ram, uint32_t code, uint64_t returns,
                       uint64_t exec_ns, uint64_t wfi_ns) {
    // Count successful monitor returns, including one terminal doorbell per
    // CPU. This deliberately does not claim to count hidden EL2 transitions.
    const uint64_t *header = (const uint64_t *)(ram + 0x100000);
    const bool probe = header[100] == UINT64_C(0x5452414d57525431);
    const bool exit_probe = header[116] == UINT64_C(0x5452414d45585431);
    if (probe) printf("MONITOR cpu=0 returns=%llu\n", (unsigned long long)returns);
    if (exit_probe) printf("HVF_EXEC cpu=0 exec_ns=%llu wfi_ns=%llu\n",
                           (unsigned long long)exec_ns, (unsigned long long)wfi_ns);
    if (session_cpus == 1) { (void)report_cpus(ram); return; }
    if (code > 255) {
        if (code == 0xbad1) {
            const uint64_t *trap = (const uint64_t *)(ram + 0x100200);
            fprintf(stderr, "EL1 exception esr=%#llx pc=%#llx far=%#llx\n",
                    (unsigned long long)trap[0], (unsigned long long)trap[1],
                    (unsigned long long)trap[2]);
        }
        fprintf(stderr, "CPU0 failed %#x %.*s\n", code, 3072, ram + 0x100400);
        exit(2);
    }
    for (unsigned i = 1; i < session_cpus; ++i) {
        struct peer *p = &peers[i - 1];
        if (pthread_join(p->thread, NULL)) exit(2);
        if (probe) printf("MONITOR cpu=%u returns=%llu\n", i, (unsigned long long)p->returns);
        if (exit_probe) printf("HVF_EXEC cpu=%u exec_ns=%llu wfi_ns=%llu\n", i,
                               (unsigned long long)p->exec_ns, (unsigned long long)p->wfi_ns);
#ifndef __APPLE__
        munmap(p->stop, p->size);
        close(p->cpu);
#endif
    }
    free(peers);
    if (!report_cpus(ram)) exit(2);
}
