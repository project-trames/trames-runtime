// SPDX-License-Identifier: GPL-3.0-or-later
// Trusted AArch64 fixture. Normally one EL1 entry and one terminal MMIO.
// --pause additionally forces asynchronous stops without editing guest state.
#ifdef __linux__
#define _GNU_SOURCE
#endif
#include <errno.h>
#include <pthread.h>
#include <poll.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>
#include <stddef.h>
#include <stdlib.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>
#ifdef __APPLE__
#include <Hypervisor/Hypervisor.h>
#include <libkern/OSCacheControl.h>
#include <mach/mach_time.h>
#include <sys/random.h>
#else
#include <fcntl.h>
#include <linux/kvm.h>
#include <sys/ioctl.h>
#endif

enum { TEXT_IPA = 4 << 20, TEXT_VA = 260 << 20, TEXT_BYTES = 2 << 20,
#ifdef SESSION_BOOT
       RAM = TEXT_IPA + TEXT_BYTES, ENDPOINT = 0xd0000000u,
#else
       RAM = TEXT_IPA + TEXT_BYTES, ENDPOINT = 6 << 20,
#endif
       CAPACITY = 10 << 20, BLOCK_BYTES = 2 << 20 };
static size_t volume_bytes = CAPACITY, index_bytes;

// Optional diagnostics for a frozen PID 1. The single-vCPU launch leaves
// the report and console mapped until exit. Never treat a timeout as a
// successful execution or use stdio from the signal handler.
static _Atomic(unsigned char *) diagnostic;
_Static_assert(ATOMIC_POINTER_LOCK_FREE == 2, "signal handler requires lock-free loads");
static void timed_out(int sig) {
    unsigned char *ram = atomic_load_explicit(&diagnostic, memory_order_relaxed);
    if (ram) {
        ssize_t mask = write(STDERR_FILENO, ram + 0xa800, 64);
        ssize_t console = write(STDERR_FILENO, ram + 0x6000, 4096);
        if (mask != 64 || console != 4096) _exit(2);
    }
    _exit(128 + sig);
}

static uint64_t now(void) {
    struct timespec t;
    if (clock_gettime(CLOCK_MONOTONIC, &t)) exit(2);
    return t.tv_sec * UINT64_C(1000000000) + t.tv_nsec;
}

// Anonymous child frames and translation tables, outside the disk
// archive. Do not read this region from the launch bundle.
enum { CHILD_BASE = 400 << 20, CHILD_BYTES = 110 << 20,
       // Shared physical pool for frames and dynamically allocated address spaces.
       USER_BASE = UINT64_C(12) << 30, USER_BYTES = UINT64_C(16) << 28,
       // Anonymous sparse mappings. EL1 owns the ranges, translation
       // tables and resident frame allocation within this grant.
       SPARSE_BASE = UINT64_C(20) << 30, SPARSE_STRIDE = 512 << 20,
       SPARSE_DATA = 16 << 20, SPARSE_BYTES = UINT64_C(16) * SPARSE_STRIDE,
       INDEX_BASE = 1 << 30, VOLUME = SPARSE_BASE + SPARSE_BYTES, MAX_VOLUME = (UINT64_C(1) << 36) - VOLUME };
_Static_assert(RAM <= ENDPOINT && TEXT_VA + TEXT_BYTES <= CHILD_BASE &&
               CHILD_BASE + CHILD_BYTES <= INDEX_BASE &&
               INDEX_BASE + MAX_VOLUME / 512 * 4 <= (UINT64_C(2) << 30) &&
               (uint64_t)USER_BASE + USER_BYTES <= SPARSE_BASE &&
               (uint64_t)SPARSE_BASE + SPARSE_BYTES <= (UINT64_C(1) << 36),
               "overlapping Guest grants");
static bool writable_launch;
static size_t file_base, file_bytes;
// Reserve virtual backing only. Default to 1/8 of the private frame
// budget. Small grants fit below the sparse EL0 range, larger ones can
// use all free whole GiB regions following the read-only archive.
static bool file_grant(size_t volume) {
    const size_t gib = (size_t)1 << 30, mib = (size_t)1 << 20;
    file_bytes = (USER_BYTES + SPARSE_BYTES - 16 * SPARSE_DATA) / 8;
    const char *option = getenv("TRAMES_GUEST_FILE_MIB");
    if (option) {
        char *end;
        unsigned long value = strtoul(option, &end, 10);
        if (option[0] < '0' || option[0] > '9' || *end || !value ||
            value > MAX_VOLUME / mib || value % 2) return false;
        file_bytes = value * mib;
    }
    file_base = file_bytes <= 2 * gib ? 2 * gib : (VOLUME + volume + gib - 1) & ~(gib - 1);
    return file_bytes <= (UINT64_C(1) << 36) - file_base;
}
static size_t ram_size = RAM;
#ifndef __APPLE__
static int provider;
#endif
// The dynamic grants and their IPAs are 2 MiB multiples. Align the
// corresponding host addresses so KVM can use block mappings where Linux
// backs them with transparent huge pages. Never fault in the reservation
// eagerly. Leave the sparse grant headers and archive index at
// the host default granularity.
static unsigned char *allocate_ram(bool dynamic) {
    const int prot = PROT_READ | PROT_WRITE;
    int flags = MAP_PRIVATE | MAP_ANONYMOUS;
#if defined(__linux__) && defined(MAP_NORESERVE)
    // The dynamic fixture reserves the whole guest physical pool.
    // Commit backing only for touched pages, without changing host policy.
    if (dynamic) flags |= MAP_NORESERVE;
#endif
#if defined(__linux__) && defined(MADV_HUGEPAGE)
    if (dynamic) {
        const size_t dense = RAM + volume_bytes + CHILD_BYTES + USER_BYTES;
        unsigned char *base = mmap(NULL, ram_size + BLOCK_BYTES, prot, flags, -1, 0);
        if (base != MAP_FAILED) {
            size_t prefix = (-(uintptr_t)base) & (BLOCK_BYTES - 1);
            unsigned char *aligned = base + prefix;
            if (prefix && munmap(base, prefix)) exit(2);
            if (munmap(aligned + ram_size, BLOCK_BYTES - prefix)) exit(2);
            // A hint only. Hosts without THP keep the same valid mappings.
            (void)madvise(aligned, dense, MADV_HUGEPAGE);
            // EL1 allocates sparse data frames consecutively even for
            // scattered VAs. Leave the grant headers alone.
            for (size_t i = 0; i < SPARSE_BYTES; i += SPARSE_STRIDE)
                (void)madvise(aligned + dense + i + SPARSE_DATA,
                              SPARSE_STRIDE - SPARSE_DATA, MADV_HUGEPAGE);
            // Shared surfaces consume consecutive file frames from the
            // top of this grant, irrespective of their EL0 addresses.
            if (file_bytes)
                (void)madvise(aligned + ram_size - file_bytes, file_bytes, MADV_HUGEPAGE);
            return aligned;
        }
    }
#else
    (void)dynamic;
#endif
    return mmap(NULL, ram_size, prot, flags, -1, 0);
}

#ifdef SESSION_BOOT
static unsigned char *allocate_session_ram(size_t capacity) {
    const int prot = PROT_READ | PROT_WRITE;
    const int flags = MAP_PRIVATE | MAP_ANONYMOUS;
#if defined(__linux__) && defined(MADV_HUGEPAGE)
    if (capacity >= BLOCK_BYTES) {
        unsigned char *base = mmap(NULL, capacity + BLOCK_BYTES, prot, flags, -1, 0);
        if (base != MAP_FAILED) {
            size_t prefix = (-(uintptr_t)base) & (BLOCK_BYTES - 1);
            unsigned char *aligned = base + prefix;
            if (prefix && munmap(base, prefix)) exit(2);
            if (munmap(aligned + capacity, BLOCK_BYTES - prefix)) exit(2);
            (void)madvise(aligned, capacity, MADV_HUGEPAGE);
            return aligned;
        }
    }
#endif
    return mmap(NULL, capacity, prot, flags, -1, 0);
}
#endif

static void pulse(unsigned id);
#ifdef GUEST_STORE
enum { STORE_PORT = ENDPOINT + 16 };
extern void *store_open(const char *, uint64_t, unsigned char *);
typedef void (*store_signal)(uint64_t, int64_t, uint64_t, const unsigned char *, size_t, bool);
extern bool store_call(void *, const unsigned char *, store_signal, uint32_t);
extern void store_close(void *);
static void *store;
static _Atomic uint64_t *completion;
static unsigned char *response;
static uint64_t requests, service, delivered, early, metadata[3];
static bool delay_io, early_io, fail_reads, audit_reads;
// Limited to the explicit cold-read probe. Each record is a generation-
// tagged file handle and a byte offset, never a Guest memory address.
static uint64_t read_log[1024][2];
static size_t audited;

// Only the existing disk worker writes the response. The single vCPU
// may be executing a different task, or asleep with IRQs masked.
static void completed(uint64_t serial, int64_t result, uint64_t ns,
                      const unsigned char *bytes, size_t length, bool times) {
    // Copy while the worker owns the reply. Only this fixed supervisor
    // window can be written. Publish the serial after the bytes.
    // Negative control for demand faults. Directory replies use the
    // same completion path, so fail only data READ packets (opcode 12).
    if (fail_reads && length) {
        const unsigned char *ram = response - 0x13c000;
        uint64_t op;
        memcpy(&op, ram + 0x134000 + 24, sizeof(op));
        if (op == 12) { result = -5; length = 0; }
    }
    if (length) {
        if (length > 65536 || (times ? length != 48 : (int64_t)length != result)) abort();
        // Large xattr replies use the separate 64 KiB supervisor window.
        memcpy(length > 8192 ? response + (0x160000 - 0x13c000) : response, bytes, length);
    }
    service += ns;
    ++delivered;
    atomic_store_explicit(&completion[1], (uint64_t)result, memory_order_relaxed);
    atomic_store_explicit(&completion[0], serial, memory_order_release);
    pulse(35);
}
static void transfer(unsigned char *ram) {
    uint64_t op;
    memcpy(&op, ram + 0x134000 + 24, sizeof(op));
    if (audit_reads && op == 12) {
        if (audited == sizeof(read_log)/sizeof(read_log[0])) exit(2);
        memcpy(read_log[audited++], ram + 0x134000 + 32, sizeof(read_log[0]));
    }
    bool query = op >= 13 && op <= 15;
    if (query) ++metadata[op - 13];
    if (!store_call(store, ram, completed, delay_io && !query ? 60 : 0)) exit(2);
    ++requests;
    // Timing control only. The normal path immediately reenters.
    if (delay_io && !query) pulse(35); // inject a stale interrupt before the real reply
    if (early_io && !query) {
        usleep(20000);
        if (atomic_load_explicit(&completion[0], memory_order_acquire) == requests) ++early;
    }
}
static void drain(void) {
    if (store) {
        store_close(store);
        store = NULL;
        if (requests != delivered) exit(2);
    }
}
#endif

// Test-only timer. A missed pulse is harmless. The owner never waits for
// an acknowledgement from a guest that may already have terminated.
static bool inject, gic, elastic, refuse, revoke_grant;
static bool recall, recall_idle, retain, delay_return;
static const char *save_path;
static bool restoring, damage;
#ifdef SESSION_BOOT
#include "session_memory.h"
#ifdef SESSION_VHOST
#include "session_vhost.h"
#endif
enum { DIST = 0xc8000000u, REDIST = 0xca000000u };
#else
enum { DIST = 0x8000000, REDIST = 0xa000000 };
#endif
static pthread_t timer_thread;
static atomic_bool running;
static unsigned stops[2], pending;
#ifdef __APPLE__
static hv_vcpu_t target;
#else
static pthread_t target;
static void cancel_run(int signal_number) { (void)signal_number; }
#endif

static void *interrupt(void *unused) {
    (void)unused;
    for (unsigned i = 0; i < 128; ++i) {
        usleep(280 + 17 * (i % 11));
        if (!atomic_load(&running)) break;
#ifdef __APPLE__
        if (hv_vcpus_exit(&target, 1) != HV_SUCCESS) exit(2);
#else
        if (pthread_kill(target, SIGUSR1)) exit(2);
#endif
    }
    return NULL;
}

#include "arm_tty.h"
#include "arm_forward.h"
#ifdef SESSION_STREAM
#include "session_stream.h"
static bool net_mmio(uint64_t address) {
    int queue = net_register(address, ENDPOINT + 0x100, ENDPOINT + 0x200);
    if (queue < 0) return false;
    net_doorbell((unsigned)queue);
    return true;
}
#endif

#if defined(SESSION_CONSOLE) && defined(__linux__)
#include "session_console_kvm.h"
#endif
#ifdef SESSION_CONSOLE
static bool screen_mmio(uint64_t address) {
    if (!screen_port || address != ENDPOINT + 0x10c) return false;
#ifdef __APPLE__
    net_kick();
#else
    screen_kick();
#endif
    return true;
}
#endif
// Each CPU can refill its own page independently.
// The provider only replaces it while that vCPU is stopped.
static bool launch_device(unsigned char *ram, uint64_t address) {
#ifdef SESSION_BOOT
#ifdef SESSION_STREAM
    if (net_mmio(address)) return true;
#endif
#ifdef SESSION_CONSOLE
    if (screen_mmio(address)) return true;
#endif
#ifdef SESSION_DISK
    if (address == ENDPOINT + 0x108) return disk_submit(0);
#endif
#ifdef SESSION_GPU
    if (address == ENDPOINT + 0x110) return gpu_submit(0);
#endif
    if (address == ENDPOINT + 0x114) return ram_transfer(ram, 0);
    const size_t entropy = entropy_page(0);
#else
    const size_t entropy = 0x132000;
#endif
    if (address == ENDPOINT + 48) {
#ifndef SESSION_BOOT
        if (ram_size <= RAM) return false;
#endif
        for (int i = 0; i < 4096; i += 256)
            if (getentropy(ram + entropy + i, 256)) exit(2);
        return true;
    }
    if (listener >= 0 && address == ENDPOINT + 64) {
        uint32_t *used = (uint32_t *)(ram + 0x6000);
        if (*used != 4092) exit(2);
        browser_ready(ram);
        capture_log(ram, *used);
        *used = 0;
        return true;
    }
    if (listener >= 0 && address == FORWARD_BELL) {
        browser_ready(ram);
        notify_host();
        return true;
    }
    return tty && terminal(ram, address);
}

static void begin_interrupts(unsigned char *ram) {
    if (listener >= 0) {
        if (pipe(grant)) exit(2);
        nonblocking(grant[1]);
        if (pthread_create(&timer_thread, NULL, network, NULL)) exit(2);
        return;
    }
    if (tty) {
        if (pipe(grant) || pthread_create(&timer_thread, NULL, receive, ram)) exit(2);
        return;
    }
    if (!inject) return;
#ifndef __APPLE__
    struct sigaction action = { .sa_handler = cancel_run };
    sigemptyset(&action.sa_mask);
    if (sigaction(SIGUSR1, &action, NULL)) exit(2);
    target = pthread_self();
#endif
    atomic_store(&running, true);
    if (pthread_create(&timer_thread, NULL, interrupt, NULL)) exit(2);
}

static void end_interrupts(void) {
    if (tty || listener >= 0) {
        close(grant[1]);
        if (pthread_join(timer_thread, NULL)) exit(2);
        close(grant[0]);
        if (listener >= 0) {
            if (browser_control) printf("DISCONNECTED %llu\n", disconnected);
            printf("DRAINED %llu\n", retired_before_stop);
            printf("FORWARD %llu %llu %llu %llu %llu %llu %llu\n",
                   accepted, retired, inbound, outbound, bells, interrupts, blocked);
        }
        return;
    }
    if (!inject) return;
    atomic_store(&running, false);
    if (pthread_join(timer_thread, NULL)) exit(2);
    printf("PAUSES %u %u %u\n", stops[0], stops[1], pending);
}

static void paused(unsigned char *ram, uint64_t pc, uint64_t state) {
    // One stopped vCPU. Count actual execution levels, not requests sent.
    unsigned el = (state >> 2) & 3;
    if (el > 1 || (pc & 3) ||
        (el == 0 && (pc < 0x180000 || pc >= 0x190000)) ||
        (el == 1 && (pc < 0x10000 || pc >= 0x11000) &&
         (pc < TEXT_VA || pc >= TEXT_VA + TEXT_BYTES))) exit(2);
    ++stops[el];
    volatile uint64_t *report = (volatile uint64_t *)(ram + 0xa060);
    if (el && report[2] > report[3]) ++pending;
    // Exercise descheduling even if the driver would immediately reenter.
    usleep(120);
}

#ifdef __APPLE__
#define CHECK(expr) do { hv_return_t e = (expr); if (e != HV_SUCCESS) { \
    fprintf(stderr, "%s: %#x\n", #expr, e); exit(2); } } while (0)

static void create_gic(void) {
    if (!gic) return;
    if (__builtin_available(macOS 15.0, *)) {
        hv_gic_config_t config = hv_gic_config_create();
        if (!config) exit(2);
        CHECK(hv_gic_config_set_distributor_base(config, DIST));
        CHECK(hv_gic_config_set_redistributor_base(config, REDIST));
        CHECK(hv_gic_create(config));
        os_release(config);
        uint32_t irq;
        CHECK(hv_gic_get_intid(HV_GIC_INT_EL1_VIRTUAL_TIMER, &irq));
        if (irq != 27) exit(2);
    } else exit(2);
}

static void affinity(hv_vcpu_t cpu, unsigned index) {
#ifdef SESSION_BOOT
    index = (index / 16) * 256 + index % 16;
#endif
    if (gic) CHECK(hv_vcpu_set_sys_reg(cpu, HV_SYS_REG_MPIDR_EL1, 0x80000000u | index));
}

#ifdef SESSION_BOOT
#include "arm_session_smp.h"
#ifdef KVM_PRE_FAULT_MEMORY
static void prefault_kvm_range(int cpu_fd, uint64_t gpa, uint64_t len) {
    struct kvm_pre_fault_memory range = { .gpa = gpa, .size = len, .flags = 0 };
    while (range.size) {
        uint64_t before = range.size;
        int rc = ioctl(cpu_fd, KVM_PRE_FAULT_MEMORY, &range);
        if (rc < 0) {
            if (errno == EINTR || errno == EAGAIN) continue;
            break;
        }
        if (range.size >= before) break;
    }
}
#endif
#endif
static uint32_t run_primary(unsigned char *ram, uint64_t *elapsed) {
    hv_vcpu_t cpu;
    hv_vcpu_exit_t *stop;
    CHECK(hv_vcpu_create(&cpu, &stop, NULL));
    affinity(cpu, 0);
    CHECK(hv_vcpu_set_reg(cpu, HV_REG_PC, 0x10000));
    CHECK(hv_vcpu_set_reg(cpu, HV_REG_CPSR, 0x3c5));
    CHECK(hv_vcpu_set_reg(cpu, HV_REG_X0, 0));
#ifdef SESSION_BOOT
    ram_enable(ram, ram_size, 0);
    start_peers(ram, 0, 0);
#endif
    target = cpu;
    begin_interrupts(ram);
    uint64_t begin = now();
#ifdef SESSION_BOOT
    uint64_t returns = 0;
#endif
    for (;;) {
#ifdef SESSION_BOOT
        ++returns;
#endif
        CHECK(hv_vcpu_run(cpu));
        if (stop->reason == HV_EXIT_REASON_EXCEPTION &&
            (stop->exception.syndrome >> 26) == 0x24 &&
            // Doorbells use only the address. Require a valid 32-bit
            // write, without constraining the compiler's source register.
            (stop->exception.syndrome & 0x1c00040) == 0x1800040 &&
            launch_device(ram, stop->exception.physical_address)) {
            uint64_t address;
            CHECK(hv_vcpu_get_reg(cpu, HV_REG_PC, &address));
            CHECK(hv_vcpu_set_reg(cpu, HV_REG_PC, address + 4));
            continue;
        }
#ifdef GUEST_STORE
        if (store && stop->reason == HV_EXIT_REASON_EXCEPTION &&
            stop->exception.physical_address == STORE_PORT &&
            (stop->exception.syndrome >> 26) == 0x24 &&
            (stop->exception.syndrome & 0x1df0040) == 0x1800040) {
            uint64_t address;
            CHECK(hv_vcpu_get_reg(cpu, HV_REG_PC, &address));
            transfer(ram);
            CHECK(hv_vcpu_set_reg(cpu, HV_REG_PC, address + 4));
            continue;
        }
#endif
        if (!inject || stop->reason != HV_EXIT_REASON_CANCELED) break;
        uint64_t pc, state;
        CHECK(hv_vcpu_get_reg(cpu, HV_REG_PC, &pc));
        CHECK(hv_vcpu_get_reg(cpu, HV_REG_CPSR, &state));
        paused(ram, pc, state);
    }
    *elapsed = now() - begin;
    end_interrupts();
    uint64_t value, pc;
    CHECK(hv_vcpu_get_reg(cpu, HV_REG_X0, &value));
    CHECK(hv_vcpu_get_reg(cpu, HV_REG_PC, &pc));
    uint64_t syndrome = stop->exception.syndrome;
    printf("HVF reason=%u esr=%#llx ipa=%#llx pc=%#llx\n", stop->reason, syndrome,
           stop->exception.physical_address, pc);
    // EC=data abort, valid syndrome, four-byte store from W0.
    if (stop->reason != HV_EXIT_REASON_EXCEPTION || (syndrome >> 26) != 0x24 ||
        (syndrome & 0x1df0040) != 0x1800040 ||
        stop->exception.physical_address != ENDPOINT) exit(2);
#ifdef GUEST_STORE
    drain();
#endif
#ifdef SESSION_BOOT
    uint64_t exec_ns = 0, wfi_ns = 0;
    sample_hvf_vcpu(cpu, &exec_ns, &wfi_ns);
    join_peers(ram, (uint32_t)value, returns, exec_ns, wfi_ns);
#endif
    CHECK(hv_vcpu_destroy(cpu));
    return (uint32_t)value;
}
#ifdef SESSION_STREAM
struct primary_run {
    unsigned char *ram;
    uint64_t *elapsed;
    uint32_t result;
};
static void *serve_primary(void *arg) {
    struct primary_run *p = arg;
    p->result = run_primary(p->ram, p->elapsed);
    net_event(2);
    return NULL;
}
#endif
static uint32_t run(unsigned char *ram, uint64_t *elapsed) {
#ifdef SESSION_BOOT
    sys_icache_invalidate(ram, ((uint64_t *)(ram + 0x100000))[3]);
#else
    sys_icache_invalidate(ram, RAM);
#endif
    CHECK(hv_vm_create(NULL));
    create_gic();
#ifdef SESSION_BOOT
    size_t low = low_bytes(ram_size);
    CHECK(hv_vm_map(ram, 0, low, HV_MEMORY_READ | HV_MEMORY_WRITE | HV_MEMORY_EXEC));
    if (ram_size > low)
        CHECK(hv_vm_map(ram + low, HIGH_IPA, ram_size - low,
                        HV_MEMORY_READ | HV_MEMORY_WRITE | HV_MEMORY_EXEC));
#else
    CHECK(hv_vm_map(ram, 0, RAM, HV_MEMORY_READ | HV_MEMORY_WRITE | HV_MEMORY_EXEC));
    if (ram_size > RAM) {
        CHECK(hv_vm_map(ram + RAM, VOLUME, volume_bytes, HV_MEMORY_READ));
        CHECK(hv_vm_map(ram + RAM + volume_bytes, CHILD_BASE, CHILD_BYTES,
                        HV_MEMORY_READ | HV_MEMORY_WRITE | HV_MEMORY_EXEC));
        CHECK(hv_vm_map(ram + RAM + volume_bytes + CHILD_BYTES, USER_BASE, USER_BYTES,
                        HV_MEMORY_READ | HV_MEMORY_WRITE | HV_MEMORY_EXEC));
        CHECK(hv_vm_map(ram + RAM + volume_bytes + CHILD_BYTES + USER_BYTES,
                        SPARSE_BASE, SPARSE_BYTES, HV_MEMORY_READ | HV_MEMORY_WRITE | HV_MEMORY_EXEC));
        CHECK(hv_vm_map(ram + RAM + volume_bytes + CHILD_BYTES + USER_BYTES + SPARSE_BYTES,
                        INDEX_BASE, index_bytes, HV_MEMORY_READ | HV_MEMORY_WRITE));
        if (writable_launch) {
            CHECK(hv_vm_map(ram + ram_size - file_bytes, file_base, file_bytes,
                            HV_MEMORY_READ | HV_MEMORY_WRITE | HV_MEMORY_EXEC));
        }
    }
#endif
    uint32_t result;
#ifdef SESSION_STREAM
    if (stream_active()) {
        struct primary_run p = {ram, elapsed, 0};
        pthread_t primary;
        net_open(ram);
        if (pthread_create(&primary, NULL, serve_primary, &p)) exit(2);
        while (net_wait()) net_service();
        if (pthread_join(primary, NULL)) exit(2);
        net_close();
        result = p.result;
    } else
#endif
    result = run_primary(ram, elapsed);
#ifdef SESSION_GPU
    gpu_detach();
#endif
    CHECK(hv_vm_destroy());
    return result;
}
#else
static int checked(int result, const char *name) {
    if (result < 0) {
        perror(name);
        exit(2);
    }
    return result;
}
#define CALL(fd, op, argument) checked(ioctl(fd, op, argument), #op)
// Create after all vCPUs, before their first KVM_RUN. The in-kernel
// VGIC owns the virtual timer PPI; no userspace timer injection.
static void create_gic(int vm) {
    if (!gic) return;
    struct kvm_create_device device = { .type = KVM_DEV_TYPE_ARM_VGIC_V3 };
    CALL(vm, KVM_CREATE_DEVICE, &device);
    uint64_t base = DIST;
    struct kvm_device_attr attr = {
        .group = KVM_DEV_ARM_VGIC_GRP_ADDR,
        .attr = KVM_VGIC_V3_ADDR_TYPE_DIST, .addr = (uintptr_t)&base,
    };
    CALL(device.fd, KVM_SET_DEVICE_ATTR, &attr);
    base = REDIST;
    attr.attr = KVM_VGIC_V3_ADDR_TYPE_REDIST;
    CALL(device.fd, KVM_SET_DEVICE_ATTR, &attr);
    attr = (struct kvm_device_attr){
        .group = KVM_DEV_ARM_VGIC_GRP_CTRL, .attr = KVM_DEV_ARM_VGIC_CTRL_INIT,
    };
    CALL(device.fd, KVM_SET_DEVICE_ATTR, &attr);
    close(device.fd);
}

static void reg(int cpu, uint64_t offset, uint64_t value) {
    struct kvm_one_reg entry = {
        .id = KVM_REG_ARM64 | KVM_REG_SIZE_U64 | KVM_REG_ARM_CORE | offset,
        .addr = (uintptr_t)&value,
    };
    CALL(cpu, KVM_SET_ONE_REG, &entry);
}

static uint64_t read_core(int cpu, uint64_t offset) {
    uint64_t value;
    struct kvm_one_reg entry = {
        .id = KVM_REG_ARM64 | KVM_REG_SIZE_U64 | KVM_REG_ARM_CORE | offset,
        .addr = (uintptr_t)&value,
    };
    int result;
    do { result = ioctl(cpu, KVM_GET_ONE_REG, &entry); } while (result < 0 && errno == EINTR);
    checked(result, "KVM_GET_ONE_REG");
    return value;
}

#ifdef SESSION_BOOT
#include "arm_session_smp.h"
#ifdef KVM_PRE_FAULT_MEMORY
static void prefault_kvm_range(int cpu_fd, uint64_t gpa, uint64_t len) {
    struct kvm_pre_fault_memory range = { .gpa = gpa, .size = len, .flags = 0 };
    while (range.size) {
        uint64_t before = range.size;
        int rc = ioctl(cpu_fd, KVM_PRE_FAULT_MEMORY, &range);
        if (rc < 0) {
            if (errno == EINTR || errno == EAGAIN) continue;
            break;
        }
        if (range.size >= before) break;
    }
}
#endif
#endif
static uint32_t run(unsigned char *ram, uint64_t *elapsed) {
#ifdef SESSION_BOOT
    __builtin___clear_cache((char *)ram, (char *)ram + ((uint64_t *)(ram + 0x100000))[3]);
#else
    __builtin___clear_cache((char *)ram, (char *)ram + RAM);
#endif
    int kvm = checked(open("/dev/kvm", O_RDWR | O_CLOEXEC), "open kvm");
    if (CALL(kvm, KVM_GET_API_VERSION, 0) != KVM_API_VERSION) exit(2);
    int vm = CALL(kvm, KVM_CREATE_VM, 0);
#ifdef SESSION_BOOT
    size_t low = low_bytes(ram_size);
    struct kvm_userspace_memory_region region = {
        .memory_size = low, .userspace_addr = (uintptr_t)ram,
    };
    CALL(vm, KVM_SET_USER_MEMORY_REGION, &region);
    if (ram_size > low) {
        region.slot = 1;
        region.guest_phys_addr = HIGH_IPA;
        region.memory_size = ram_size - low;
        region.userspace_addr += low;
        CALL(vm, KVM_SET_USER_MEMORY_REGION, &region);
    }
#else
    struct kvm_userspace_memory_region region = {
        .memory_size = RAM, .userspace_addr = (uintptr_t)ram,
    };
    CALL(vm, KVM_SET_USER_MEMORY_REGION, &region);
    if (ram_size > RAM) {
        region = (struct kvm_userspace_memory_region){
            .slot = 1, .flags = KVM_MEM_READONLY, .guest_phys_addr = VOLUME,
            .memory_size = volume_bytes, .userspace_addr = (uintptr_t)(ram + RAM),
        };
        CALL(vm, KVM_SET_USER_MEMORY_REGION, &region);
        region = (struct kvm_userspace_memory_region){
            .slot = 2, .guest_phys_addr = CHILD_BASE, .memory_size = CHILD_BYTES,
            .userspace_addr = (uintptr_t)(ram + RAM + volume_bytes),
        };
        CALL(vm, KVM_SET_USER_MEMORY_REGION, &region);
        region = (struct kvm_userspace_memory_region){
            .slot = 3, .guest_phys_addr = USER_BASE, .memory_size = USER_BYTES,
            .userspace_addr = (uintptr_t)(ram + RAM + volume_bytes + CHILD_BYTES),
        };
        CALL(vm, KVM_SET_USER_MEMORY_REGION, &region);
        region = (struct kvm_userspace_memory_region){
            .slot = 6, .guest_phys_addr = SPARSE_BASE, .memory_size = SPARSE_BYTES,
            .userspace_addr = (uintptr_t)(ram + RAM + volume_bytes + CHILD_BYTES + USER_BYTES),
        };
        CALL(vm, KVM_SET_USER_MEMORY_REGION, &region);
        region = (struct kvm_userspace_memory_region){
            .slot = 7, .guest_phys_addr = INDEX_BASE, .memory_size = index_bytes,
            .userspace_addr = (uintptr_t)(ram + RAM + volume_bytes + CHILD_BYTES + USER_BYTES + SPARSE_BYTES),
        };
        CALL(vm, KVM_SET_USER_MEMORY_REGION, &region);
        if (writable_launch) {
            region = (struct kvm_userspace_memory_region){
                .slot = 5, .guest_phys_addr = file_base, .memory_size = file_bytes,
                .userspace_addr = (uintptr_t)(ram + ram_size - file_bytes),
            };
            CALL(vm, KVM_SET_USER_MEMORY_REGION, &region);
        }
    }
#endif
    int cpu = CALL(vm, KVM_CREATE_VCPU, 0);
    struct kvm_vcpu_init init = {0};
    CALL(vm, KVM_ARM_PREFERRED_TARGET, &init);
    CALL(cpu, KVM_ARM_VCPU_INIT, &init);
#ifdef SESSION_BOOT
    ram_enable(ram, ram_size, (uintptr_t)vm);
    start_peers(ram, vm, CALL(kvm, KVM_GET_VCPU_MMAP_SIZE, 0));
#ifdef KVM_PRE_FAULT_MEMORY
    if (ioctl(vm, KVM_CHECK_EXTENSION, KVM_CAP_PRE_FAULT_MEMORY) > 0) {
        uint64_t loaded = ((const uint64_t *)(ram + 0x100000))[5];
        uint64_t end = (loaded + BLOCK_BYTES - 1) & ~(uint64_t)(BLOCK_BYTES - 1);
        if (end > ram_size) end = ram_size;
        uint64_t low_end = end < low ? end : low;
        if (low_end) prefault_kvm_range(cpu, 0, low_end);
        if (end > low) prefault_kvm_range(cpu, HIGH_IPA, end - low);
    }
#endif
#endif
#ifdef SESSION_GPU
    gpu_vm = vm;
#endif
    create_gic(vm);
#ifdef SESSION_VHOST
    int net = net_start(vm, ram);
#endif
    provider = vm;
#ifdef SESSION_CONSOLE
    if (screen_port) screen_start(vm);
#endif
#ifdef SESSION_BOOT
    release_peers();
#endif
    reg(cpu, KVM_REG_ARM_CORE_REG(regs.pc), 0x10000);
    reg(cpu, KVM_REG_ARM_CORE_REG(regs.pstate), 0x3c5);
    reg(cpu, KVM_REG_ARM_CORE_REG(regs.regs[0]), 0);
    int size = CALL(kvm, KVM_GET_VCPU_MMAP_SIZE, 0);
    struct kvm_run *stop = mmap(NULL, size, PROT_READ | PROT_WRITE, MAP_SHARED, cpu, 0);
    if (stop == MAP_FAILED) exit(2);
    begin_interrupts(ram);
    uint64_t begin = now();
#ifdef SESSION_BOOT
    uint64_t returns = 0;
#endif
    for (;;) {
#ifdef SESSION_BOOT
        ++returns;
#endif
        int result = ioctl(cpu, KVM_RUN, 0);
        if (result == 0 && stop->exit_reason == KVM_EXIT_MMIO &&
            stop->mmio.is_write && stop->mmio.len == 4 &&
            launch_device(ram, stop->mmio.phys_addr)) continue;
#ifdef GUEST_STORE
        if (store && result == 0 && stop->exit_reason == KVM_EXIT_MMIO &&
            stop->mmio.phys_addr == STORE_PORT && stop->mmio.is_write && stop->mmio.len == 4) {
            transfer(ram);
            continue;
        }
#endif
        if (result >= 0) break;
        if (!inject || errno != EINTR || stop->exit_reason != KVM_EXIT_INTR) {
            checked(result, "KVM_RUN");
        }
        uint64_t pc = read_core(cpu, KVM_REG_ARM_CORE_REG(regs.pc));
        uint64_t state = read_core(cpu, KVM_REG_ARM_CORE_REG(regs.pstate));
        paused(ram, pc, state);
    }
    *elapsed = now() - begin;
    end_interrupts();
    printf("KVM reason=%u ipa=%#llx\n", stop->exit_reason, stop->mmio.phys_addr);
    if (stop->exit_reason != KVM_EXIT_MMIO || !stop->mmio.is_write ||
        stop->mmio.len != 4 || stop->mmio.phys_addr != ENDPOINT) exit(2);
    uint32_t value;
    memcpy(&value, stop->mmio.data, sizeof(value));
#ifdef GUEST_STORE
    drain();
#endif
#ifdef SESSION_BOOT
    join_peers(ram, value, returns, 0, 0);
#endif
#ifdef SESSION_VHOST
    net_stop(net);
#endif
#ifdef SESSION_CONSOLE
    if (screen_port) screen_stop();
#endif
    munmap(stop, size);
    close(cpu);
#ifdef SESSION_GPU
    gpu_detach();
#endif
    close(vm);
    close(kvm);
    return value;
}
#endif

#include "arm_smp.h"

// Keep a private snapshot for the lifetime of immutable Guest references.
// Skip holes in sparse archives so untouched pages stay demand-zero.
static bool snapshot(int fd, unsigned char *ram, off_t start, off_t end) {
    for (off_t pos = start; pos < end;) {
        off_t limit = end;
#if defined(SEEK_DATA) && defined(SEEK_HOLE)
        off_t data = lseek(fd, pos, SEEK_DATA);
        if (data < 0) {
            if (errno == ENXIO) break;
            if (errno != EINVAL && errno != ENOTSUP) return false;
        } else {
            if (data < pos) return false;
            if (data >= end) break;
            pos = data;
            off_t hole = lseek(fd, pos, SEEK_HOLE);
            if (hole <= pos) return false;
            if (hole < limit) limit = hole;
        }
#endif
        while (pos < limit) {
            size_t bytes = limit - pos > BLOCK_BYTES ? BLOCK_BYTES : (size_t)(limit - pos);
            ssize_t n = pread(fd, ram + pos, bytes, pos);
            if (n < 0 && errno == EINTR) continue;
            if (n <= 0) return false;
            pos += n;
        }
    }
    return true;
}

#ifdef SESSION_BOOT
// HVF/KVM monitor. Linux syscalls stay inside Session.
// The private entropy device also serves page refills after boot.
static int session_boot(const char *path, unsigned scenario, bool capture, unsigned seconds) {
    gic = true;
    FILE *image = fopen(path, "rb");
    ram_size = session_size(image, (UINT64_C(1) << 36) - (HIGH_IPA - LOW_RAM));
    if (!ram_size || ram_size % (size_t)getpagesize()) return 2;
    unsigned char *memory = allocate_session_ram(ram_capacity);
    if (memory == MAP_FAILED || !read_session(memory, image, ram_size, UINT64_C(0xffff000000000000))) return 2;
    fclose(image);
    uint64_t *header = (uint64_t *)(memory + 0x100000);
    struct timespec t;
    if (clock_gettime(CLOCK_REALTIME, &t)) return 2;
    if (scenario) {
        unsigned char *user = memory + header[3];
        size_t i = 0;
        for (; i + 12 <= header[4]; ++i)
            if (!memcmp(user + i, "M5armEL0", 8)) break;
        if (i + 12 > header[4]) return 2;
        memcpy(user + i + 8, &scenario, 4);
    }
    header[1] = t.tv_sec * UINT64_C(1000000000) + t.tv_nsec;
    if (!launch_device(memory, ENDPOINT + 48)) return 2;
    uint64_t elapsed;
    alarm(seconds);
    uint32_t code = run(memory, &elapsed);
#ifdef SESSION_DISK
    disk_detach();
#endif
    alarm(0);
    uint64_t *report = header + 64;
    report_memory(header, ram_bound());
    printf("Session exit=%u faults=%llu preempt=%llu idle=%llu bytes=%llu ns=%llu\n",
           code, (unsigned long long)report[0], (unsigned long long)report[1],
           (unsigned long long)report[2], (unsigned long long)header[7],
           (unsigned long long)elapsed);
    if (code >= 128 && memory[0x100400]) fprintf(stderr, "%.*s\n", 3072, memory + 0x100400);
    if (code == 0xbad2) {
        uint64_t off = report[0] - UINT64_C(0xffff000000000000);
        if (off < ram_size && report[1] <= ram_size - off && report[1] < 4096)
            fprintf(stderr, "panic at %.*s:%llu\n", (int)report[1], memory + off,
                    (unsigned long long)report[2]);
    }
    if (report[3] != code || code > 255) return 1;
    if (!valid_output(header, ram_bound())) return 2;
    if (capture) {
        printf("CAPTURE %u %llu %llu\n", code, (unsigned long long)header[7],
               (unsigned long long)header[9]);
        for (unsigned i = 7; i <= 9; i += 2)
            if (fwrite(memory + header[i+1], 1, header[i], stdout) != header[i]) return 2;
        return fflush(stdout) ? 2 : 0;
    }
    if (!report[0] || header[9]) return 1;
    if (scenario == 19) {
        if (report[1] < 2) return 1;
    } else if (scenario) return code == 139 && !header[7] ? 0 : 1;
    // No new translation fault per getpid in the 4096-call loop.
    return code == 37 && report[0] < 4096 && header[7] == 12 &&
           !memcmp(memory + header[8], "Trames init\n", 12) ? 0 : 1;
}
#endif

int main(int argc, char **argv) {
#ifdef SESSION_CONSOLE
    argc = screen_options(argc, argv);
    if (argc < 0) return 2;
#endif
#ifdef SESSION_DISK
    argc = disk_options(argc, argv);
#endif
#if defined(SESSION_VHOST) || defined(SESSION_STREAM)
    argc = net_options(argc, argv);
    if (argc < 0) return 2;
#endif
#ifdef SESSION_BOOT
#ifdef SESSION_DISK
    if (disk_command) return session_boot(argv[1], 0, true, 0);
#endif
    if (argc == 2) return session_boot(argv[1], 0, false, 20);
    if ((argc == 3 || argc == 4) && !strcmp(argv[2], "--capture")) {
        unsigned seconds = argc == 4 ? session_seconds(argv[3]) : 20;
        return seconds ? session_boot(argv[1], 0, true, seconds) : 2;
    }
    if (argc != 3) return 2;
    const char *cases[] = { [2]="none", [3]="unmapped", [4]="nx", [5]="ro",
                            [16]="kernel-read", [17]="kernel-write", [18]="kernel-exec",
                            [19]="preempt-fp" };
    for (unsigned i = 0; i < sizeof(cases)/sizeof(*cases); ++i)
        if (cases[i] && !strcmp(cases[i], argv[2])) return session_boot(argv[1], i, false, 20);
    return 2;
#endif
    tty = argc == 3 && !strcmp(argv[2], "--tty");
#ifdef GUEST_STORE
    if (argc == 7 && !strcmp(argv[2], "--forward-store")) authorized(argv[5], argv[6]);
    bool tty_store = argc == 5 && !strcmp(argv[2], "--tty-store");
    tty |= tty_store;
#endif
    if (tty) {
        output = dup(STDOUT_FILENO);
        if (output < 0 || dup2(STDERR_FILENO, STDOUT_FILENO) < 0) return 2;
    }
    bool launch = tty || (argc == 3 && !strcmp(argv[2], "--exec"));
#ifdef GUEST_STORE
    delay_io = argc == 5 && !strcmp(argv[2], "--store-delay");
    early_io = argc == 5 && !strcmp(argv[2], "--store-early");
    fail_reads = argc == 5 && !strcmp(argv[2], "--store-fail-read");
    audit_reads = argc == 5 && !strcmp(argv[2], "--store-audit");
    bool writable = listener >= 0 || tty_store || audit_reads || fail_reads || delay_io || early_io || (argc == 5 && !strcmp(argv[2], "--store"));
    launch |= writable;
    writable_launch = writable;
#endif
    bool save_idle = argc == 4 && !strcmp(argv[2], "--save-idle");
    if (save_idle || (argc == 4 && !strcmp(argv[2], "--save"))) save_path = argv[3];
    damage = argc == 3 && !strcmp(argv[2], "--damage");
    restoring = damage || (argc == 3 && !strcmp(argv[2], "--restore"));
    refuse = argc == 3 && !strcmp(argv[2], "--refuse");
    revoke_grant = argc == 3 && !strcmp(argv[2], "--revoke");
    delay_return = argc == 3 && !strcmp(argv[2], "--delay-return");
    recall_idle = delay_return || (argc == 3 && !strcmp(argv[2], "--recall-idle"));
    recall = recall_idle || (argc == 3 && !strcmp(argv[2], "--recall"));
    retain = save_path || restoring || recall || (argc == 3 && !strcmp(argv[2], "--retain"));
    elastic = retain || refuse || revoke_grant || (argc == 3 && !strcmp(argv[2], "--elastic"));
    bool pair = elastic || (argc == 3 && (!strcmp(argv[2], "--smp") || !strcmp(argv[2], "--smp-gic")));
    gic = launch || elastic || (argc == 3 && (!strcmp(argv[2], "--gic") || !strcmp(argv[2], "--smp-gic")));
    inject = argc == 3 && !strcmp(argv[2], "--pause");
    if (argc != 2 && !inject && !pair && !gic) return 2;
    // The service probe boots three Node processes and reads the full
    // workbench over a guest socket. Keep the default short watchdog.
    unsigned watchdog = 5;
#ifdef GUEST_STORE
    const char *service_test = getenv("TRAMES_GUEST_SERVICE_TEST");
    if (writable && !tty && service_test && !strcmp(service_test, "1")) watchdog = 30;
    // A browser starts extension, agent and terminal hosts in the same VM.
    browser_reset = listener >= 0 && service_test && !strcmp(service_test, "reconnect");
    bool slow_browser = listener >= 0 && service_test && !strcmp(service_test, "browser-diagnostic");
    browser_control = slow_browser || browser_reset || (listener >= 0 && service_test && !strcmp(service_test, "browser"));
    if (browser_control) watchdog = slow_browser ? 300 : 90;
#endif
    alarm(tty && isatty(STDIN_FILENO) && isatty(output) ? 300 : watchdog);
    FILE *file = fopen(argv[1], "rb");
    if (!file) return 2;
    if (launch) {
        // The file length, not the archive header, bounds the stage-2 grant.
        struct stat st;
        if (fstat(fileno(file), &st) || st.st_size < RAM + CAPACITY ||
            (uint64_t)st.st_size > RAM + MAX_VOLUME || st.st_size % BLOCK_BYTES) return 2;
        volume_bytes = (size_t)st.st_size - RAM;
        size_t index = volume_bytes / 512 * sizeof(uint32_t);
        index_bytes = (index + BLOCK_BYTES - 1) / BLOCK_BYTES * BLOCK_BYTES;
    }
    if (launch) ram_size = RAM + volume_bytes + CHILD_BYTES + USER_BYTES + SPARSE_BYTES + index_bytes;
    if (writable_launch) {
        if (!file_grant(volume_bytes)) return 2;
        ram_size += file_bytes;
    }
    size_t image_size = launch ? RAM + volume_bytes : RAM;
    unsigned char *ram = allocate_ram(launch);
    if (ram == MAP_FAILED) { perror("mmap guest RAM"); return 2; }
    int fd = fileno(file);
    struct stat after;
    if (!snapshot(fd, ram, 0, RAM)) return 2;
    if (launch && (*(uint64_t *)(ram + 0x11f0d8) != 0x41524348 ||
                   !snapshot(fd, ram, RAM, (off_t)image_size))) return 2;
    if (fstat(fd, &after) || after.st_size != (off_t)image_size) return 2;
    fclose(file);
    // An old boot image followed by a large volume can have a valid
    // total length but lacks the dedicated kernel text translation.
    if (*(uint64_t *)(ram + 0x3000 + TEXT_VA / BLOCK_BYTES * 8) != 0xc003) return 2;
    if (!restoring) *(uint64_t *)(ram + 0x11f048) = launch;
    if (launch) {
        *(uint64_t *)(ram + 0x11f098) = tty;
        *(uint64_t *)(ram + 0x11f0a0) = writable_launch;
        *(uint64_t *)(ram + 0x11f0a8) = file_base;
        *(uint64_t *)(ram + 0x11f0f0) = file_bytes;
        *(uint64_t *)(ram + 0x11f0b0) = CHILD_BASE + CHILD_BYTES;
        *(uint64_t *)(ram + 0x11f0b8) = volume_bytes;
        *(uint64_t *)(ram + 0x11f0c0) = SPARSE_BASE;
        *(uint64_t *)(ram + 0x11f0d8) = VOLUME;
        *(uint64_t *)(ram + 0x11f0e0) = INDEX_BASE;
        *(uint64_t *)(ram + 0x11f0e8) = index_bytes;
        stream_setup(ram);
        if (!tty && getenv("TRAMES_GUEST_TIMEOUT_REPORT")) {
            atomic_store_explicit(&diagnostic, ram, memory_order_relaxed);
            if (signal(SIGALRM, timed_out) == SIG_ERR) return 2;
        }
        if (tty && *(uint64_t *)(ram + 0x11f090)) return 2;
        memset(ram + 0x134000, 0, 0x170000 - 0x134000);
#ifdef GUEST_STORE
        if (writable) {
            completion = (_Atomic uint64_t *)(ram + 0x136100);
            response = ram + 0x13c000;
            store = store_open(argv[3], strtoull(argv[4], NULL, 10), ram);
            if (!store) return 2;
        }
#endif
        launch_device(ram, ENDPOINT + 48);
        if (getentropy(ram + 0x11f080, 16)) return 2;
    }
    if (elastic && !restoring) *(uint64_t *)(ram + 0x11f020) = 1;
    if (retain && !restoring) {
        *(uint64_t *)(ram + 0x11f028) = SLOTS - 1;
        *(uint64_t *)(ram + 0x11f030) = recall_idle || save_idle;
    }
    if (!restoring) {
        struct timespec wall;
        if (clock_gettime(CLOCK_REALTIME, &wall)) return 2;
        *(uint64_t *)(ram + 0x11f040) = wall.tv_sec * UINT64_C(1000000000) + wall.tv_nsec;
    }
    if (gic && !restoring) *(uint64_t *)(ram + 0x11f018) = pair ? 2 : 1;
    uint64_t ns;
    uint32_t result = pair ? run_pair(ram, &ns) : run(ram, &ns);
#ifdef GUEST_STORE
    if (writable) {
        uint64_t records[6];
        memcpy(records, ram + 0xa900, sizeof(records));
        printf("IO %llu %llu %llu %llu %llu %llu %llu\n", (unsigned long long)records[0],
               (unsigned long long)records[1], (unsigned long long)records[2],
               (unsigned long long)records[3], (unsigned long long)records[4],
               (unsigned long long)records[5], (unsigned long long)early);
        if (audit_reads) {
            printf("BLOCKS");
            for (size_t i = 0; i < audited; ++i)
                printf(" %llu,%llu", (unsigned long long)read_log[i][0], (unsigned long long)read_log[i][1]);
            putchar('\n');
        }
        printf("DIRECTORY %llu %llu %llu\n", (unsigned long long)metadata[0],
               (unsigned long long)metadata[1], (unsigned long long)metadata[2]);
        printf("STORE %llu %llu\n", (unsigned long long)requests, (unsigned long long)service);
    }
#endif
    if (gic) {
        for (unsigned cpu = 0; cpu < (pair ? 2u : 1u); ++cpu) {
            uint64_t *r = (uint64_t *)(ram + 0xa000 + 512 * cpu);
            if (r[36] || r[37]) printf("TIMERS %u %llu %llu\n", cpu,
                    (unsigned long long)r[36], (unsigned long long)r[37]);
            if (r[30]) printf("DEFERRED %u %llu %llu %llu\n", cpu, (unsigned long long)r[30],
                              (unsigned long long)r[31], (unsigned long long)r[32]);
            printf("IRQ %u", cpu);
            for (int n = 22; n < 30; ++n) printf(" %llu", (unsigned long long)r[n]);
            putchar('\n');
        }
    }
    uint64_t report[19];
    memcpy(report, ram + 0xa000, sizeof(report));
    if (pair) {
        uint64_t *peer = (uint64_t *)(ram + 0xa200);
        for (unsigned i = 4; i <= 18; ++i) {
            if (i >= 8 && i <= 10) continue;
            report[i] += peer[i];
        }
        if (peer[8]) memcpy(&report[8], &peer[8], 3 * sizeof(uint64_t));
    }
    size_t low = 0xf0000;
    while (low < 0x100000 && ram[low] == 0xa5) ++low;
    printf("RESULT %#x %llu %llu %zu %llu\n", result, (unsigned long long)report[4],
           (unsigned long long)report[5], 0x100000 - low, (unsigned long long)ns);
    printf("FAULT %#llx %#llx %#llx\n", (unsigned long long)report[8],
           (unsigned long long)report[9], (unsigned long long)report[10]);
    printf("TASKS %llu %llu %llu %llu %llu\n", (unsigned long long)report[12],
           (unsigned long long)report[13], (unsigned long long)report[14],
           (unsigned long long)report[15], (unsigned long long)report[16]);
    uint32_t n = *(uint32_t *)(ram + 0x6000);
    if (n > 4092 || report[0] != report[1]) return 2;
    if (listener >= 0) {
        capture_log(ram, n);
        printf("LOG %zu %zu\n", captured, discarded);
    }
    printf("OUTPUT ");
    if (listener >= 0) {
        for (size_t i = 0; i < captured; ++i) printf("%02x", service_log[i]);
    } else {
        for (uint32_t i = 0; i < n; ++i) printf("%02x", ram[0x6004 + i]);
    }
    putchar('\n');
    if (launch) {
        uint64_t *missing = (uint64_t *)(ram + 0xa800);
        uint64_t tasks[5];
        memcpy(tasks, ram + 0xaa00, sizeof(tasks));
        printf("PROCESS %llu %llu %llu %llu %llu\n", (unsigned long long)tasks[0],
               (unsigned long long)tasks[1], (unsigned long long)tasks[2],
               (unsigned long long)tasks[3], (unsigned long long)tasks[4]);
        if (result >= 0x4d350100 && result <= 0x4d350103) {
            uint32_t power[3];
            memcpy(power, ram + 0xab00, sizeof(power));
            if (!power[0] || power[1] > 1 || power[2] > 255 ||
                (power[2] && result != 0x4d350103)) return 2;
            printf("POWER %u %u ", power[0], power[1]);
            for (uint32_t i = 0; i < power[2]; ++i) printf("%02x", ram[0xab0c + i]);
            putchar('\n');
        }
        uint64_t fatal = *(uint64_t *)(ram + 0xaa28);
        if (fatal) printf("CHILD_FAULT %u %u\n", (uint32_t)(fatal >> 32), (uint32_t)fatal);
        printf("ENOSYS");
        for (unsigned i = 0; i < 512; ++i) {
            if (missing[i / 64] & (UINT64_C(1) << (i % 64))) printf(" %u", i);
        }
        putchar('\n');
    }
    // Leave diagnostic pages live through process exit if a watchdog
    // signal is already in flight on a provider thread.
    if (!atomic_load_explicit(&diagnostic, memory_order_relaxed)) munmap(ram, ram_size);
    return 0;
}
