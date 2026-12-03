/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Compile-only oracle for the test program's raw KVM ABI, not libc wrappers. */
#include <stddef.h>
#include <linux/kvm.h>
#if !defined(__x86_64__) || defined(__ILP32__)
#error This oracle requires x86-64 LP64
#endif
#define EQ(name, value) _Static_assert((name) == (value), #name)
EQ(KVM_GET_API_VERSION, 0xae00); EQ(KVM_CREATE_VM, 0xae01);
EQ(KVM_CHECK_EXTENSION, 0xae03); EQ(KVM_GET_VCPU_MMAP_SIZE, 0xae04);
EQ(KVM_GET_SUPPORTED_CPUID, 0xc008ae05); EQ(KVM_CREATE_VCPU, 0xae41);
EQ(KVM_SET_USER_MEMORY_REGION, 0x4020ae46); EQ(KVM_SET_TSS_ADDR, 0xae47);
EQ(KVM_GET_DIRTY_LOG, 0x4010ae42); EQ(KVM_MEM_LOG_DIRTY_PAGES, 1);
EQ(KVM_RUN, 0xae80); EQ(KVM_GET_REGS, 0x8090ae81); EQ(KVM_SET_REGS, 0x4090ae82);
EQ(KVM_GET_SREGS, 0x8138ae83); EQ(KVM_SET_SREGS, 0x4138ae84);
EQ(KVM_GET_XSAVE, 0x9000aea4); EQ(KVM_SET_XSAVE, 0x5000aea5);
EQ(KVM_GET_XSAVE2, 0x9000aecf); EQ(KVM_CAP_XSAVE, 55); EQ(KVM_CAP_XSAVE2, 208);
EQ(KVM_SET_MSRS, 0x4008ae89); EQ(KVM_SET_CPUID2, 0x4008ae90);
EQ(KVM_SET_GUEST_DEBUG, 0x4048ae9b); EQ(KVM_CAP_SET_GUEST_DEBUG, 23);
EQ(KVM_GET_VCPU_EVENTS, 0x8040ae9f);
EQ(KVM_SET_VCPU_EVENTS, 0x4040aea0);
EQ(sizeof(struct kvm_guest_debug), 72); EQ(sizeof(struct kvm_vcpu_events), 64);
EQ(offsetof(struct kvm_vcpu_events, exception_payload), 56);
EQ(KVM_GUESTDBG_ENABLE, 1); EQ(KVM_GUESTDBG_SINGLESTEP, 2);
EQ(KVM_GUESTDBG_USE_HW_BP, 0x20000); EQ(KVM_EXIT_DEBUG, 4); EQ(KVM_EXIT_INTR, 10);
EQ(KVM_CAP_USER_MEMORY, 3); EQ(KVM_CAP_SET_TSS_ADDR, 4); EQ(KVM_CAP_IMMEDIATE_EXIT, 136);
EQ(KVM_EXIT_IO, 2); EQ(KVM_EXIT_HLT, 5); EQ(KVM_EXIT_IO_OUT, 1);
EQ(sizeof(struct kvm_regs), 144); EQ(offsetof(struct kvm_regs, rsp), 48);
EQ(sizeof(struct kvm_sregs), 312); EQ(offsetof(struct kvm_sregs, cr0), 224);
EQ(sizeof(struct kvm_segment), 24); EQ(sizeof(struct kvm_dtable), 16);
EQ(sizeof(struct kvm_xsave), 4096); EQ(offsetof(struct kvm_xsave, region), 0);
EQ(sizeof(struct kvm_userspace_memory_region), 32); EQ(sizeof(struct kvm_cpuid_entry2), 40);
EQ(offsetof(struct kvm_msrs, entries), 8); EQ(offsetof(struct kvm_cpuid2, entries), 8);
EQ(offsetof(struct kvm_run, immediate_exit), 1); EQ(offsetof(struct kvm_run, exit_reason), 8);
EQ(offsetof(struct kvm_run, io.direction), 32); EQ(offsetof(struct kvm_run, io.size), 33);
EQ(offsetof(struct kvm_run, io.port), 34); EQ(offsetof(struct kvm_run, io.count), 36);
EQ(offsetof(struct kvm_run, io.data_offset), 40);
EQ(sizeof(struct kvm_dirty_log), 16); EQ(offsetof(struct kvm_dirty_log, dirty_bitmap), 8);
