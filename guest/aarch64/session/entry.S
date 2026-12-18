// SPDX-License-Identifier: GPL-3.0-or-later
// Identity page only until the high, supervisor-only TTBR1 mapping is live.
.section .text.boot,"ax"
.global _start
_start:
    msr daifset, #15
    msr tpidr_el1, x0
    mov x0, #0x300000
    msr cpacr_el1, x0
    mov x0, #2
    msr cntkctl_el1, x0
    mov x0, #0x1000
    msr ttbr0_el1, x0
    mov x0, #0x2000
    msr ttbr1_el1, x0
    mov x0, #0x3510
    movk x0, #0xb510, lsl #16
    movk x0, #0x21, lsl #32
    msr tcr_el1, x0
    mov x0, #0x4ff
    msr mair_el1, x0
    isb
    tlbi vmalle1
    dsb sy
    isb
    movz x1, #:abs_g3:high_entry
    movk x1, #:abs_g2_nc:high_entry
    movk x1, #:abs_g1_nc:high_entry
    movk x1, #:abs_g0_nc:high_entry
    mov x0, #0xd805
    movk x0, #0x34d4, lsl #16
    msr sctlr_el1, x0
    isb
    br x1

.section .text.entry,"ax"
high_entry:
    adr x0, vectors
    msr vbar_el1, x0
    msr ttbr0_el1, xzr
    isb
    tlbi vmalle1
    dsb ish
    isb
    mov x0, #0xffff000000000000
    movk x0, #0x10, lsl #16
    ldr x1, [x0]
    mrs x2, tpidr_el1
    ldr x3, [x0, #136]
    madd x1, x2, x3, x1
    mov sp, x1
    bl initial_fp
    bl start_session

.p2align 11
vectors:
    .rept 8
        b unexpected
        .balign 128
    .endr
    b sync_entry
    .balign 128
    b irq_entry
    .balign 128
    .rept 6
        b unexpected
        .balign 128
    .endr

unexpected:
    mrs x0, esr_el1
    mrs x1, elr_el1
    mrs x2, far_el1
    mov x3, #0xbad1
    b leave_vm
.global leave_vm
leave_vm:
    mov x4, #0xffff000000000000
    movk x4, #0x14, lsl #16
    mov x5, #0xffff000000000000
    movk x5, #0x10, lsl #16
    movk x5, #0x200
    stp x0, x1, [x5]
    stp x2, x3, [x5,#16]
    mov x0, x3
    dsb sy
    str w0, [x4]
    b .

// x0 = Aarch64State, x1 = ESR/FAR.
// Return to the original Rust caller before selecting or parking any task.
.global enter_el0
enter_el0:
    sub sp, sp, #128
    stp x19, x20, [sp]
    stp x21, x22, [sp,#16]
    stp x23, x24, [sp,#32]
    stp x25, x26, [sp,#48]
    stp x27, x28, [sp,#64]
    stp x29, x30, [sp,#80]
    stp x0, x1, [sp,#96]
    add x0, x0, #state_vectors
    bl resume_fp
    ldr x30, [sp,#96]
    ldr x9, [x30,#248]
    msr sp_el0, x9
    ldr x9, [x30,#256]
    msr elr_el1, x9
    ldr w9, [x30,#264]
    and x9, x9, #0xf0000000
    orr x9, x9, #0x300
    orr x9, x9, #0x40
    msr spsr_el1, x9
    ldr x9, [x30,#272]
    msr tpidr_el0, x9
    xpairs ldp, x30
    ldr x30, [x30,#240]
    eret

// Spill only LR to free a scratch register. The saved stack belongs to
// this vCPU and contains the exclusive state pointer until this call returns.
irq_entry:
    str x30, [sp,#112]
    mov x30, #-1
    b save_user
sync_entry:
    str x30, [sp,#112]
    mrs x30, esr_el1
save_user:
    str x30, [sp,#120]
    ldr x30, [sp,#96]
    xpairs stp, x30
    ldr x9, [sp,#112]
    mrs x10, sp_el0
    stp x9, x10, [x30,#240]
    mrs x9, elr_el1
    str x9, [x30,#256]
    mrs x9, spsr_el1
    and x9, x9, #0xf0000000
    str w9, [x30,#264]
    mrs x9, tpidr_el0
    str x9, [x30,#272]
    ldr x10, [sp,#120]
    ldr x9, [sp,#104]
    mrs x11, far_el1
    stp x10, x11, [x9]
    add x0, x30, #state_vectors
    bl snapshot_fp
.if register_probe
    bl initial_fp
.endif
    clrex
    ldp x19, x20, [sp]
    ldp x21, x22, [sp,#16]
    ldp x23, x24, [sp,#32]
    ldp x25, x26, [sp,#48]
    ldp x27, x28, [sp,#64]
    ldp x29, x30, [sp,#80]
    add sp, sp, #128
    ret
