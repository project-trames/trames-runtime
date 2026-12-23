// SPDX-License-Identifier: GPL-3.0-or-later
// One thread per vCPU. Run only the matching trusted test image.
#include <errno.h>
#include <pthread.h>
#include <fcntl.h>
#include <linux/kvm.h>
#include <stdint.h>
#include <stdio.h>
#include "timing.h"
#include <stdlib.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <unistd.h>

#include "extent.h"
#include "session.h"
#ifdef SESSION_CONSOLE
#include "session_console_kvm.h"
#endif
#ifdef SESSION_VHOST
#include "session_vhost.h"
#endif

#ifdef SESSION_WATCHDOG_MS
#include <signal.h>
// Only a timed-out diagnostic run dispatches this callback. Do not use
// stdio from SIGALRM. Keep alarm as a backstop if diagnostics cannot run.
static void expired(union sigval value) {
    report_idle(value.sival_ptr);
    fflush(stderr);
    _Exit(124);
}
#endif

#ifdef KVM_GET_STATS_FD
static void dump_kvm_vm_stats(int vm_fd) {
    int fd = ioctl(vm_fd, KVM_GET_STATS_FD, 0);
    if (fd < 0) return;
    struct kvm_stats_header hdr;
    if (pread(fd, &hdr, sizeof(hdr), 0) != (ssize_t)sizeof(hdr)) {
        close(fd);
        return;
    }
    size_t desc_size = sizeof(struct kvm_stats_desc) + hdr.name_size;
    size_t desc_bytes = desc_size * hdr.num_desc;
    unsigned char *descs = malloc(desc_bytes);
    if (descs && pread(fd, descs, desc_bytes, hdr.desc_offset) == (ssize_t)desc_bytes) {
        size_t total_items = 0;
        for (uint32_t i = 0; i < hdr.num_desc; ++i) {
            const struct kvm_stats_desc *d = (const struct kvm_stats_desc *)(descs + i * desc_size);
            total_items += d->size;
        }
        uint64_t *vals = calloc(total_items, sizeof(uint64_t));
        if (vals && pread(fd, vals, total_items * sizeof(uint64_t), hdr.data_offset) ==
                        (ssize_t)(total_items * sizeof(uint64_t))) {
            printf("KVM_VM_STATS");
            size_t pos = 0;
            for (uint32_t i = 0; i < hdr.num_desc; ++i) {
                const struct kvm_stats_desc *d =
                    (const struct kvm_stats_desc *)(descs + i * desc_size);
                if (d->size == 1) {
                    const char *name = d->name;
                    if (!strcmp(name, "pages_4k") || !strcmp(name, "pages_2m") ||
                        !strcmp(name, "pages_1g") || !strcmp(name, "remote_tlb_flush")) {
                        printf(" %s=%llu", name, (unsigned long long)vals[pos]);
                    }
                }
                pos += d->size;
            }
            putchar('\n');
        }
        free(vals);
    }
    free(descs);
    close(fd);
}

static void dump_kvm_vcpu_stats(unsigned index, int cpu_fd) {
    int fd = ioctl(cpu_fd, KVM_GET_STATS_FD, 0);
    if (fd < 0) return;
    struct kvm_stats_header hdr;
    if (pread(fd, &hdr, sizeof(hdr), 0) != (ssize_t)sizeof(hdr)) {
        close(fd);
        return;
    }
    size_t desc_size = sizeof(struct kvm_stats_desc) + hdr.name_size;
    size_t desc_bytes = desc_size * hdr.num_desc;
    unsigned char *descs = malloc(desc_bytes);
    if (descs && pread(fd, descs, desc_bytes, hdr.desc_offset) == (ssize_t)desc_bytes) {
        size_t total_items = 0;
        for (uint32_t i = 0; i < hdr.num_desc; ++i) {
            const struct kvm_stats_desc *d = (const struct kvm_stats_desc *)(descs + i * desc_size);
            total_items += d->size;
        }
        uint64_t *vals = calloc(total_items, sizeof(uint64_t));
        if (vals && pread(fd, vals, total_items * sizeof(uint64_t), hdr.data_offset) ==
                        (ssize_t)(total_items * sizeof(uint64_t))) {
            printf("KVM_STATS cpu=%u", index);
            size_t pos = 0;
            for (uint32_t i = 0; i < hdr.num_desc; ++i) {
                const struct kvm_stats_desc *d =
                    (const struct kvm_stats_desc *)(descs + i * desc_size);
                if (d->size == 1) {
                    const char *name = d->name;
                    if (!strcmp(name, "exits") || !strcmp(name, "halt_exits") ||
                        !strcmp(name, "irq_exits") || !strcmp(name, "mmio_exits") ||
                        !strcmp(name, "io_exits") || !strcmp(name, "pf_taken") ||
                        !strcmp(name, "pf_fixed") || !strcmp(name, "signal_exits") ||
                        !strcmp(name, "halt_successful_poll") ||
                        !strcmp(name, "halt_attempted_poll")) {
                        printf(" %s=%llu", name, (unsigned long long)vals[pos]);
                    }
                }
                pos += d->size;
            }
            putchar('\n');
        }
        free(vals);
    }
    free(descs);
    close(fd);
}
#endif
static int check(int result, const char *name) {
    if (result < 0) {
        perror(name);
        exit(2);
    }
    return result;
}
#define call(fd, op, arg) check(ioctl(fd, op, arg), #op)

static uint64_t kvm_detect_features(int kvm) {
    const unsigned max = 256;
    struct kvm_cpuid2 *id = calloc(1, sizeof(*id) + max * sizeof(id->entries[0]));
    if (!id) exit(2);
    id->nent = max;
    call(kvm, KVM_GET_SUPPORTED_CPUID, id);
    int avx_feat = 0, avx_state = 0;
    uint64_t caps = 0;
    for (unsigned i = 0; i < id->nent; ++i) {
        const struct kvm_cpuid_entry2 *leaf = &id->entries[i];
        if (leaf->function == 1 && leaf->index == 0) {
            avx_feat = (leaf->ecx & 0x14000000u) == 0x14000000u;
            if (leaf->ecx & (1u << 21)) caps |= 2; // x2APIC
            if (leaf->ecx & (1u << 24)) caps |= 4; // TSC-Deadline
        }
        if (leaf->function == 13 && leaf->index == 0)
            avx_state = (leaf->eax & 7u) == 7u;
    }
    free(id);
    if (avx_feat && avx_state && ioctl(kvm, KVM_CHECK_EXTENSION, KVM_CAP_XCRS) > 0)
        caps |= 1;
    return caps;
}

static void configure_cpuid(int kvm, int cpu, int avx, int session) {
    const unsigned max = 256;
    struct kvm_cpuid2 *id = calloc(1, sizeof(*id) + max * sizeof(id->entries[0]));
    if (!id || (avx && !call(kvm, KVM_CHECK_EXTENSION, KVM_CAP_XCRS))) exit(2);
    id->nent = max;
    call(kvm, KVM_GET_SUPPORTED_CPUID, id);
    int features = 0, state = 0;
    unsigned out = 0;
    for (unsigned i = 0; i < id->nent; ++i) {
        struct kvm_cpuid_entry2 leaf = id->entries[i];
        if (leaf.function == 1 && leaf.index == 0) {
            features = (leaf.ecx & 0x14000000u) == 0x14000000u;
            if (session && !avx) {
                // Hide FMA, XSAVE, OSXSAVE, AVX, F16C when baseline SSE2 is selected.
                leaf.ecx &= ~0x3c001000u;
            }
        } else if (session && leaf.function == 7) {
            if (leaf.index == 0) {
                // Never expose XCR0 > 7 state (MPX, AVX-512, PKU, AMX).
                uint32_t ebx_mask = (1u << 14) | (1u << 16) | (1u << 17) | (1u << 21) |
                                    (1u << 26) | (1u << 27) | (1u << 28) | (1u << 30) | (1u << 31);
                uint32_t ecx_mask = (1u << 1) | (1u << 3) | (1u << 4) | (1u << 6) |
                                    (1u << 11) | (1u << 12) | (1u << 14);
                uint32_t edx_mask = (1u << 2) | (1u << 3) | (1u << 8) | (1u << 22) |
                                    (1u << 23) | (1u << 24) | (1u << 25);
                if (!avx) {
                    ebx_mask |= (1u << 5); // AVX2
                    ecx_mask |= (1u << 9) | (1u << 10); // VAES, VPCLMULQDQ
                }
                leaf.ebx &= ~ebx_mask;
                leaf.ecx &= ~ecx_mask;
                leaf.edx &= ~edx_mask;
            } else if (!avx) {
                continue;
            } else {
                // Hide AMX/AVX10 subleaf extensions beyond YMM.
                leaf.eax &= ~((1u << 21) | (1u << 22));
                leaf.ebx = 0;
                leaf.ecx = 0;
                leaf.edx = 0;
            }
        } else if (leaf.function == 13) {
            if (leaf.index == 0) state = (leaf.eax & 7u) == 7u;
            if (session) {
                if (!avx) continue;
                if (leaf.index == 0) {
                    leaf.eax = 7u;
                    leaf.ebx = 832u;
                    leaf.ecx = 832u;
                    leaf.edx = 0u;
                } else if (leaf.index == 1) {
                    leaf.eax &= 0x7u;
                    leaf.ebx = 832u;
                    leaf.ecx = 0u;
                    leaf.edx = 0u;
                } else if (leaf.index > 2) {
                    continue;
                }
            }
        }
        id->entries[out++] = leaf;
    }
    id->nent = out;
    if (avx && (!features || !state)) { fputs("KVM lacks AVX state\n", stderr); exit(2); }
    call(cpu, KVM_SET_CPUID2, id);
    free(id);
}

struct processor {
    int cpu;
    struct kvm_run *run;
    unsigned index;
    unsigned entries;
    int pause;
    struct provider *provider;
};

static struct processor create_cpu(int kvm, int vm, void *ram, unsigned index, int session, int avx) {
    int cpu = call(vm, KVM_CREATE_VCPU, index);
    int khz = call(cpu, KVM_GET_TSC_KHZ, 0);
    if (!khz) exit(2);
    if (!index) ((uint64_t *)ram)[0x11f038 / 8] = (uint64_t)khz * 1000;
    int size = call(kvm, KVM_GET_VCPU_MMAP_SIZE, 0);
    struct kvm_run *run = mmap(NULL, size, PROT_READ | PROT_WRITE, MAP_SHARED, cpu, 0);
    if (run == MAP_FAILED) exit(2);
    if (avx || session) configure_cpuid(kvm, cpu, avx, session);
    struct kvm_sregs s;
    call(cpu, KVM_GET_SREGS, &s);
    s.cs = (struct kvm_segment){.selector = 8, .type = 11, .s = 1, .present = 1,
                                .l = 1, .limit = 0xffffffff, .g = 1};
    s.ds = s.es = s.fs = s.gs = s.ss =
        (struct kvm_segment){.selector = 16, .type = 3, .s = 1, .present = 1,
                             .db = 1, .limit = 0xffffffff, .g = 1};
    s.cr0 = 0x80010033; // paging, supervisor write protect, protected mode
    s.cr3 = 0x1000;
    s.cr4 = 0x620 | (avx ? 1u << 18 : 0); // optional OSXSAVE
    s.efer = 0xd01;     // NXE, long mode, SYSCALL
    call(cpu, KVM_SET_SREGS, &s);
    if (avx) {
        struct kvm_xcrs xs = {.nr_xcrs = 1, .xcrs = {{.xcr = 0, .value = 7}}};
        call(cpu, KVM_SET_XCRS, &xs);
    }
    struct kvm_regs regs = {.rip = 0x10000, .rsp = index ? 0xd0000 : 0x100000,
                            .rdi = index, .rflags = 2};
    call(cpu, KVM_SET_REGS, &regs);

    if (index) {
        struct kvm_mp_state mp = {.mp_state = KVM_MP_STATE_RUNNABLE};
        call(cpu, KVM_SET_MP_STATE, &mp);
    }
    return (struct processor){cpu, run, index, 0, !session && ((uint64_t *)ram)[0x11f060 / 8] == index + 1, NULL};
}

static void *execute(void *arg) {
    struct processor *p = arg;
    call(p->cpu, KVM_RUN, 0);
    p->entries = 1;
    if (p->pause) {
        struct kvm_run *run = p->run;
        if (run->exit_reason != KVM_EXIT_IO || run->io.port != 0xf5 ||
            run->io.direction != KVM_EXIT_IO_OUT || run->io.count != 1 || run->io.size != 4 ||
            *(uint32_t *)((char *)run + run->io.data_offset) != (0x4d355000u | p->index))
            exit(2);
        // Only a --pause image can opt in. KVM completes OUT on reentry.
        if (usleep(30000)) exit(2);
        call(p->cpu, KVM_RUN, 0);
        ++p->entries;
    }
    struct kvm_run *exit_info = p->run;
    while (exit_info->exit_reason == KVM_EXIT_IO) {
        int session = p->provider && p->provider->session;
        unsigned port = exit_info->io.port;
        int disk = 0, screen = 0, gpu = 0;
#ifdef SESSION_GPU
        gpu = session && port == 0xfa;
#endif

#ifdef SESSION_CONSOLE
        screen = session && screen_port && port == 0xf9;
#endif
#ifdef SESSION_DISK
        disk = session && port == 0xf8;
#endif
        if (!(session && port == 0xfb) && !gpu && !disk && !screen && port != (session ? 0xf7u : 0xf6u)) break;
        if (exit_info->io.direction != KVM_EXIT_IO_OUT || exit_info->io.count != 1 ||
            exit_info->io.size != 4) exit(2);
        uint32_t value;
        memcpy(&value, (char *)exit_info + exit_info->io.data_offset, sizeof(value));
#ifdef SESSION_CONSOLE
        if (screen) {
            if (value != 1) exit(2);
            screen_kick();
        } else
#endif
#ifdef SESSION_GPU
        if (gpu) {
            if (value != 1 || !gpu_submit(p->index)) exit(2);
        } else
#endif
#ifdef SESSION_DISK
        if (disk) {
            if (value != 1 || !disk_submit(p->index)) exit(2);
        } else
#endif
        if (session && port == 0xfb) {
            if (value != 1 || !ram_transfer(p->provider->ram, p->index)) exit(2);
        } else if (session ? value != 1 || !replenish(p->provider->ram, p->index)
                    : !handle_extent(p->provider, value)) exit(2);
        call(p->cpu, KVM_RUN, 0);
        ++p->entries;
    }
    return NULL;
}

static void *alloc_session_ram(size_t size) {
    const int prot = PROT_READ | PROT_WRITE;
    const int flags = MAP_ANONYMOUS | MAP_PRIVATE;
#ifdef MADV_HUGEPAGE
    const size_t align = 2u << 20;
    if (size >= align) {
        unsigned char *base = mmap(NULL, size + align, prot, flags, -1, 0);
        if (base != MAP_FAILED) {
            size_t prefix = (-(uintptr_t)base) & (align - 1);
            unsigned char *aligned = base + prefix;
            if (prefix && munmap(base, prefix)) exit(2);
            if (munmap(aligned + size, align - prefix)) exit(2);
            // Best-effort THP hint before loading the boot prefix so KVM can
            // back both boot RAM and on-demand heap with 2 MiB EPT mappings
            // without eagerly committing untouched heap pages.
            (void)madvise(aligned, size, MADV_HUGEPAGE);
            return aligned;
        }
    }
#endif
    return mmap(NULL, size, prot, flags, -1, 0);
}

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

static uint32_t result_of(struct processor *p);

int main(int argc, char **argv) {
#ifdef SESSION_CONSOLE
    argc = screen_options(argc, argv);
    if (argc < 0) return 2;
#endif
#ifdef SESSION_DISK
    argc = disk_options(argc, argv);
#endif
#ifdef SESSION_VHOST
    argc = net_options(argc, argv);
    if (argc < 0) return 2;
#endif
    argc = avx_options(argc, argv);
    int session = (argc == 3 || argc == 4) && strcmp(argv[2], "--capture") == 0;
#ifdef SESSION_DISK
    // disk_options consumed the store path. A foreground launch still loads
    // the Session template and reads its command from the control pipe.
    if (disk_command) session = 1;
#endif
    unsigned seconds = argc == 4 ? session_seconds(argv[3]) : 0;
    if (argc == 4 && !seconds) return 2;
    if (!session && argc != 2) return 2;
#ifdef SESSION_DISK
    if (!disk_command)
#endif
        alarm(seconds ? seconds : (session ? 25 : 5));
    FILE *image = fopen(argv[1], "rb");
    size_t size = session ? session_size(image, DIRECT_LIMIT) : RAM;
    if (!size) return 2;
    void *ram = session ? alloc_session_ram(ram_capacity)
                        : mmap(NULL, size, PROT_READ | PROT_WRITE,
                               MAP_ANONYMOUS | MAP_PRIVATE, -1, 0);
    if (!image || ram == MAP_FAILED || (session ? !load_session(ram, image, size) :
        fread(ram, 1, RAM, image) != RAM || fgetc(image) != EOF || ferror(image))) return 2;
    fclose(image);

    // The KVM test profile uses a 1 GHz local APIC bus, independent of TSC.
    ((uint64_t *)ram)[0x11f028 / 8] = 1000000000;

    int kvm = check(open("/dev/kvm", O_RDWR | O_CLOEXEC), "open kvm");
    if (call(kvm, KVM_GET_API_VERSION, 0) != KVM_API_VERSION) return 2;
    int vm = call(kvm, KVM_CREATE_VM, 0);
    call(vm, KVM_CREATE_IRQCHIP, 0);
    struct provider provider = {.vm = vm};
#ifdef SESSION_GPU
    gpu_vm = vm;
#endif

    provider.session = session;
    provider.ram = ram;
    size_t initial = session ? low_bytes(size) : initial_size(&provider, ram);
    if (!initial) return 2;
    struct kvm_userspace_memory_region region = {
        .memory_size = initial, .userspace_addr = (uintptr_t)ram,
    };
    call(vm, KVM_SET_USER_MEMORY_REGION, &region);
    if (session && size > initial) {
        region.slot = 1;
        region.guest_phys_addr = HIGH_IPA;
        region.memory_size = size - initial;
        region.userspace_addr += initial;
        call(vm, KVM_SET_USER_MEMORY_REGION, &region);
    }
    unsigned count = session ? session_cpus : (((uint64_t *)ram)[0x11f048 / 8] ? 2u : 1u);
    struct processor *cpus = calloc(count, sizeof *cpus);
    pthread_t *threads = calloc(count, sizeof *threads);
    if (!cpus || !threads) return 2;
    uint64_t kvm_caps = kvm_detect_features(kvm);
    int avx = session ? (session_kernel_avx(ram) && ((kvm_caps & 1) != 0))
                      : (((const uint64_t *)ram)[0x11f010 / 8] == 1);
    if (session) ((uint64_t *)ram)[0x100000 / 8 + 110] = (uint64_t)avx | (kvm_caps & 6);
    for (unsigned i = 0; i < count; ++i) {
        cpus[i] = create_cpu(kvm, vm, ram, i, session, avx);
        if (!i || session) cpus[i].provider = &provider;
    }
#ifdef KVM_PRE_FAULT_MEMORY
    if (session && ioctl(vm, KVM_CHECK_EXTENSION, KVM_CAP_PRE_FAULT_MEMORY) > 0) {
        const uint64_t align = UINT64_C(2) << 20;
        uint64_t loaded = ((const uint64_t *)((const unsigned char *)ram + 0x100000))[5];
        uint64_t end = (loaded + align - 1) & ~(align - 1);
        if (end > size) end = size;
        uint64_t low_end = end < initial ? end : initial;
        if (low_end) prefault_kvm_range(cpus[0].cpu, 0, low_end);
        if (end > initial) prefault_kvm_range(cpus[0].cpu, HIGH_IPA, end - initial);
    }
#endif
#ifdef SESSION_VHOST
    int net = net_start(vm, ram);
#endif
#ifdef SESSION_CONSOLE
    if (screen_port) screen_start(vm);
#endif
    set_epoch(ram);
    if (session) { ram_enable(ram, size, (uintptr_t)vm); session_epoch(ram); }
#ifdef SESSION_WATCHDOG_MS
    timer_t watchdog;
    if (session) {
        struct sigevent event = {.sigev_notify = SIGEV_THREAD, .sigev_notify_function = expired,
                                 .sigev_value.sival_ptr = ram};
        if (seconds > UINT32_MAX / 1000u) return 2;
        unsigned ms = seconds ? seconds * 1000u : SESSION_WATCHDOG_MS;
        struct itimerspec limit = {.it_value = {ms / 1000, (ms % 1000) * 1000000L}};
        alarm(ms / 1000 + 6);
        check(timer_create(CLOCK_MONOTONIC, &event, &watchdog), "watchdog");
        check(timer_settime(watchdog, 0, &limit, NULL), "arm watchdog");
    }
#endif
    struct stamp start = sample();
    for (unsigned i = 1; i < count; ++i)
        if (pthread_create(&threads[i], NULL, execute, &cpus[i])) return 2;
    // Match the ARM monitor interval. Include Session startup and
    // execution, exclude host thread creation and diagnostic formatting.
    if (session) start = sample();
    execute(&cpus[0]);
    struct stamp end = sample();
    uint32_t result = result_of(&cpus[0]);
    if (session && !session_stop(0, result, ram)) return 1;
    for (unsigned i = 1; i < count; ++i) {
        if (pthread_join(threads[i], NULL)) return 2;
        uint32_t code = result_of(&cpus[i]);
        if (session ? !session_stop(i, code, ram) : !report_smp(ram, code)) return 1;
    }
#ifdef KVM_GET_STATS_FD
    if (session && ((const uint64_t *)(ram + 0x100000))[116] == UINT64_C(0x5452414d45585431)) {
        dump_kvm_vm_stats(vm);
        for (unsigned i = 0; i < count; ++i) dump_kvm_vcpu_stats(i, cpus[i].cpu);
    }
#endif
#ifdef SESSION_VHOST
    net_stop(net);
#endif
#ifdef SESSION_CONSOLE
    if (screen_port) screen_stop();
#endif
#ifdef SESSION_WATCHDOG_MS
    if (session) check(timer_delete(watchdog), "disarm watchdog");
#endif
    free(threads);
    free(cpus);
    if (!join_injection(&provider)) return 2;
#ifdef SESSION_GPU
    gpu_detach();
#endif
#ifdef SESSION_DISK
    disk_detach();
#endif
    if (!session) {
        end = sample();
        report(ram, start, end);
        report_extent(&provider);
    }
    if (session) return capture_session(ram, ram_bound(), result, end.wall-start.wall);
    if ((result >> 8) == 0x4d3500) return (int)(result & 255);
    return result != 0x4d340001;
}

static uint32_t result_of(struct processor *p) {
    int cpu = p->cpu;
    struct kvm_run *run = p->run;
    struct kvm_regs regs;
    call(cpu, KVM_GET_REGS, &regs);
    if (run->exit_reason != KVM_EXIT_IO || run->io.port != 0xf4 ||
        run->io.direction != KVM_EXIT_IO_OUT || run->io.count != 1 || run->io.size != 4) {
        fprintf(stderr, "exit=%u rip=%llx rsp=%llx rax=%llx\n",
                run->exit_reason, regs.rip, regs.rsp, regs.rax);
        exit(1);
    }
    uint32_t result = *(uint32_t *)((char *)run + run->io.data_offset);
    printf("KVM_RUN=%u exit=OUT result=%#x rip=%llx\n", p->entries, result, regs.rip);
    return result;
}
