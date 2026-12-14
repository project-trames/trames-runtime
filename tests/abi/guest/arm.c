// SPDX-License-Identifier: GPL-3.0-or-later
// Trusted AArch64 fixture. One EL1 entry and a terminal 32-bit MMIO store.
#include <stdint.h>
#include <stddef.h>
#include <stdlib.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <time.h>
#include <unistd.h>
#ifdef __APPLE__
#include <Hypervisor/Hypervisor.h>
#include <libkern/OSCacheControl.h>
#else
#include <fcntl.h>
#include <linux/kvm.h>
#include <sys/ioctl.h>
#endif

enum { RAM = 4 << 20, ENDPOINT = 6 << 20 };

static uint64_t now(void) {
    struct timespec t;
    if (clock_gettime(CLOCK_MONOTONIC, &t)) exit(2);
    return t.tv_sec * UINT64_C(1000000000) + t.tv_nsec;
}

#ifdef __APPLE__
#define CHECK(expr) do { hv_return_t e = (expr); if (e != HV_SUCCESS) { \
    fprintf(stderr, "%s: %#x\n", #expr, e); exit(2); } } while (0)

static uint32_t run(unsigned char *ram, uint64_t *elapsed) {
    sys_icache_invalidate(ram, RAM);
    CHECK(hv_vm_create(NULL));
    CHECK(hv_vm_map(ram, 0, RAM, HV_MEMORY_READ | HV_MEMORY_WRITE | HV_MEMORY_EXEC));
    hv_vcpu_t cpu;
    hv_vcpu_exit_t *stop;
    CHECK(hv_vcpu_create(&cpu, &stop, NULL));
    CHECK(hv_vcpu_set_reg(cpu, HV_REG_PC, 0x10000));
    CHECK(hv_vcpu_set_reg(cpu, HV_REG_CPSR, 0x3c5));
    uint64_t begin = now();
    CHECK(hv_vcpu_run(cpu));
    *elapsed = now() - begin;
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
    CHECK(hv_vcpu_destroy(cpu));
    CHECK(hv_vm_destroy());
    return (uint32_t)value;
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
static void reg(int cpu, uint64_t offset, uint64_t value) {
    struct kvm_one_reg entry = {
        .id = KVM_REG_ARM64 | KVM_REG_SIZE_U64 | KVM_REG_ARM_CORE | offset,
        .addr = (uintptr_t)&value,
    };
    CALL(cpu, KVM_SET_ONE_REG, &entry);
}

static uint32_t run(unsigned char *ram, uint64_t *elapsed) {
    __builtin___clear_cache((char *)ram, (char *)ram + RAM);
    int kvm = checked(open("/dev/kvm", O_RDWR | O_CLOEXEC), "open kvm");
    if (CALL(kvm, KVM_GET_API_VERSION, 0) != KVM_API_VERSION) exit(2);
    int vm = CALL(kvm, KVM_CREATE_VM, 0);
    struct kvm_userspace_memory_region region = {
        .memory_size = RAM, .userspace_addr = (uintptr_t)ram,
    };
    CALL(vm, KVM_SET_USER_MEMORY_REGION, &region);
    int cpu = CALL(vm, KVM_CREATE_VCPU, 0);
    struct kvm_vcpu_init init = {0};
    CALL(vm, KVM_ARM_PREFERRED_TARGET, &init);
    CALL(cpu, KVM_ARM_VCPU_INIT, &init);
    reg(cpu, KVM_REG_ARM_CORE_REG(regs.pc), 0x10000);
    reg(cpu, KVM_REG_ARM_CORE_REG(regs.pstate), 0x3c5);
    int size = CALL(kvm, KVM_GET_VCPU_MMAP_SIZE, 0);
    struct kvm_run *stop = mmap(NULL, size, PROT_READ | PROT_WRITE, MAP_SHARED, cpu, 0);
    if (stop == MAP_FAILED) exit(2);
    uint64_t begin = now();
    CALL(cpu, KVM_RUN, 0);
    *elapsed = now() - begin;
    printf("KVM reason=%u ipa=%#llx\n", stop->exit_reason, stop->mmio.phys_addr);
    if (stop->exit_reason != KVM_EXIT_MMIO || !stop->mmio.is_write ||
        stop->mmio.len != 4 || stop->mmio.phys_addr != ENDPOINT) exit(2);
    uint32_t value;
    memcpy(&value, stop->mmio.data, sizeof(value));
    munmap(stop, size);
    close(cpu);
    close(vm);
    close(kvm);
    return value;
}
#endif

int main(int argc, char **argv) {
    if (argc != 2) return 2;
    alarm(5);
    FILE *file = fopen(argv[1], "rb");
    unsigned char *ram = mmap(NULL, RAM, PROT_READ | PROT_WRITE,
                              MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (!file || ram == MAP_FAILED || fread(ram, 1, RAM, file) != RAM ||
        fgetc(file) != EOF || ferror(file)) return 2;
    fclose(file);
    uint64_t ns;
    uint32_t result = run(ram, &ns);
    uint64_t *report = (uint64_t *)(ram + 0xa000);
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
    printf("OUTPUT ");
    for (uint32_t i = 0; i < n; ++i) printf("%02x", ram[0x6004 + i]);
    putchar('\n');
    munmap(ram, RAM);
    return 0;
}
