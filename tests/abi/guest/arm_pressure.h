// SPDX-License-Identifier: GPL-3.0-or-later
// The test driver injects real edge-triggered SPI 32 from the main
// thread. Only the fixture uses the user word for controlled timing.
static uint64_t partial, in_flight, recall_elapsed;

static _Atomic uint64_t *mailbox(unsigned i) {
    return (_Atomic uint64_t *)(base + 0xa400 + i * 8);
}

static uint64_t sample(unsigned i) {
    return atomic_load_explicit(mailbox(i), memory_order_acquire);
}

static void check_timeout(uint64_t until) {
    if (atomic_load(&done) || now() >= until) {
        fprintf(stderr, "recall timeout status=%#x current=%#llx missed=%#llx delivery=%#llx\n",
                atomic_load(&done) ? status : 0, (unsigned long long)sample(1),
                (unsigned long long)sample(2), (unsigned long long)sample(3));
        exit(2);
    }
    usleep(100);
}

static void pulse(unsigned id) {
#ifdef __APPLE__
    if (__builtin_available(macOS 15.0, *)) {
        CHECK(hv_gic_set_spi(id, true));
        CHECK(hv_gic_set_spi(id, false));
    } else exit(2);
#else
    struct kvm_irq_level irq = {
        .irq = (KVM_ARM_IRQ_TYPE_SPI << KVM_ARM_IRQ_TYPE_SHIFT) | id, .level = 1,
    };
    CALL(provider, KVM_IRQ_LINE, &irq);
    irq.level = 0;
    CALL(provider, KVM_IRQ_LINE, &irq);
#endif
}

static void command(unsigned serial, unsigned keep, unsigned us, unsigned count) {
    uint64_t word = (uint64_t)serial << 32 | (uint64_t)us << 8 | keep;
    atomic_store_explicit(mailbox(0), word, memory_order_release);
    pulse(32);
    uint64_t until = now() + 1000000000;
    while (sample(3) >> 32 < count) check_timeout(until);
}

static void drive_pressure(void) {
    _Atomic uint32_t *phase = (_Atomic uint32_t *)(base + 0x1e0000);
    uint64_t until = now() + 2000000000;
    while (atomic_load_explicit(phase, memory_order_acquire) != 1) check_timeout(until);
    command(1, 3, 500000, 1);
    partial = sample(1);
    if (sample(2)) exit(2);
    command(2, 2, delay_return ? 5000 : 500000, 2);
    in_flight = sample(2);
    if (in_flight != (delay_return ? ((UINT64_C(2) << 32) | 0x04860002) : 0) ||
        sample(1) != ((UINT64_C(2) << 32) | 0x820002)) {
        fprintf(stderr, "bad return record current=%#llx missed=%#llx\n",
                (unsigned long long)sample(1), (unsigned long long)in_flight);
        exit(2);
    }
    uint64_t start = now();
    command(3, 0, 5000, 3);
    command(1, 7, 0, 4);       // stale
    command(3, 7, 2000000, 5); // duplicate must not extend the deadline
    command(4, 8, 0, 6);       // outside the available range
    while (sample(2) >> 32 != 3) check_timeout(start + 1000000000);
    recall_elapsed = now() - start;
    atomic_store_explicit(phase, 2, memory_order_release);
}

static void pressure_result(void) {
    printf("INFLIGHT %llu\n", (unsigned long long)in_flight);
    printf("PRESSURE %llu %llu %llu %llu %llu %llu\n", (unsigned long long)partial,
           (unsigned long long)sample(1), (unsigned long long)sample(2),
           (unsigned long long)sample(3), (unsigned long long)recall_elapsed, (unsigned long long)sample(4));
}
