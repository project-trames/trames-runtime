// SPDX-License-Identifier: GPL-3.0-or-later
// Identity entry, EL1h with interrupts masked. The runner installs only
// physical RAM and the initial PC/PSTATE/CPU index, never live user translations.
.section .text.boot,"ax"
.global _start
_start:
    msr daifset, #15
    // X0 is supplied by the vCPU creator. The kernel owns TPIDR_EL1.
    and x19, x0, #1
    and x20, x0, #2 // fresh CPU returning to a quiescent image
    msr tpidr_el1, x19
    mov x0, #0x100000
    add x1, x0, #18, lsl #12
    cmp x19, #0
    csel x0, x0, x1, eq
    mov sp, x0
    adr x0, boot_vectors
    msr vbar_el1, x0
    mov x0, #0x300000
    msr cpacr_el1, x0
    mov x0, #2
    msr cntkctl_el1, x0
    mov x0, #0x1000
    msr ttbr0_el1, x0
    mov x0, #0x3510
    movk x0, #0x80, lsl #16
    movk x0, #1, lsl #32 // IPS=36 bits for the dynamic banks above 4 GiB
    msr tcr_el1, x0
    mov x0, #0x4ff
    msr mair_el1, x0
    isb
    tlbi vmalle1
    dsb sy
    isb
    mov x0, #0xd805
    movk x0, #0x34d4, lsl #16
    msr sctlr_el1, x0
    isb
    // Only this identity page is needed before the translated branch.
    // Keep normal exception entry and Rust in the same branch range.
    adrp x0, kernel_entry
    add x0, x0, :lo12:kernel_entry
    br x0
.p2align 11
boot_vectors:
    .rept 16
        b .
        .balign 128
    .endr

.section .text.entry,"ax"
kernel_entry:
    adr x0, vectors
    msr vbar_el1, x0
    isb
    bl init_irq
    cbnz x20, peer_entry
    cbnz x19, peer_entry
    bl load_user
    msr elr_el1, x0
    msr sp_el0, x1
    // Only EL0 admits IRQs. EL1 dispatch and transfer run masked.
    mov x1, #0xf000
    movk x1, #0x11, lsl #16
    ldr x1, [x1,#24]
    mov x0, #0x3c0
    cbz x1, 1f
    bic x0, x0, #0x80
1:
    msr spsr_el1, x0
    msr tpidr_el0, xzr
    bl initial_fp
    .irp r,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30
    mov x\r, xzr
    .endr
    eret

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
    mov x3, #0xa000
    mrs x4, tpidr_el1
    add x3, x3, x4, lsl #9
    stp x0, x1, [x3,#64]
    str x2, [x3,#80]
    mov w0, #0xbad1
    b leave_vm

// No vector state from kernel initialization can reach the new task.
.arch_extension simd
initial_fp:
    msr fpcr, xzr
    msr fpsr, xzr
    .irp r,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31
    movi v\r\().16b, #0
    .endr
    ret

.macro xpairs op
    \op x0, x1, [sp, #0]
    \op x2, x3, [sp, #16]
    \op x4, x5, [sp, #32]
    \op x6, x7, [sp, #48]
    \op x8, x9, [sp, #64]
    \op x10, x11, [sp, #80]
    \op x12, x13, [sp, #96]
    \op x14, x15, [sp, #112]
    \op x16, x17, [sp, #128]
    \op x18, x19, [sp, #144]
    \op x20, x21, [sp, #160]
    \op x22, x23, [sp, #176]
    \op x24, x25, [sp, #192]
    \op x26, x27, [sp, #208]
    \op x28, x29, [sp, #224]
.endm

.macro qpairs op, base=sp
    \op q0, q1, [\base, #0]
    \op q2, q3, [\base, #32]
    \op q4, q5, [\base, #64]
    \op q6, q7, [\base, #96]
    \op q8, q9, [\base, #128]
    \op q10, q11, [\base, #160]
    \op q12, q13, [\base, #192]
    \op q14, q15, [\base, #224]
    \op q16, q17, [\base, #256]
    \op q18, q19, [\base, #288]
    \op q20, q21, [\base, #320]
    \op q22, q23, [\base, #352]
    \op q24, q25, [\base, #384]
    \op q26, q27, [\base, #416]
    \op q28, q29, [\base, #448]
    \op q30, q31, [\base, #480]
.endm

.if !kernel_simd
// In the integer kernel the live lanes belong to the outgoing user.
// Enter these helpers only when cloning or transferring a whole task.
.global snapshot_fp
snapshot_fp:
    qpairs stp, x0
    mrs x9, fpcr
    mrs x10, fpsr
    str x9, [x0,#512]
    str x10, [x0,#520]
    ret
.global resume_fp
resume_fp:
    ldr x9, [x0,#512]
    ldr x10, [x0,#520]
    msr fpcr, x9
    msr fpsr, x10
    qpairs ldp, x0
    ret
.endif

peer_entry:
    bl initial_fp
    sub sp, sp, #288
    mov x0, sp
.if kernel_simd
    sub sp, sp, #528
.endif
    mov x1, sp
    mov x2, x20
    bl enter_peer
    mov x19, #0
    b .Lreturn_user

irq_entry:
    sub sp, sp, #288
    xpairs stp
    mov x19, #1
    b .Lsaved
sync_entry:
    sub sp, sp, #288
    xpairs stp
    mov x19, #0
.Lsaved:
    // Exception entry synchronizes the virtual counter read. Only the
    // single dynamic CPU writes this window. All scratch GPRs are saved.
    adrp x9, CPU_WINDOW
    add x9, x9, :lo12:CPU_WINDOW
    ldr x10, [x9]
    cbz x10, .Laccounted
    mrs x10, cntvct_el0
    ldp x11, x12, [x9,#8]
    sub x10, x10, x11
    add x12, x12, x10
    str x12, [x9,#16]
.Laccounted:
    mrs x9, sp_el0
    stp x30, x9, [sp,#240]
    mrs x9, elr_el1
    mrs x10, spsr_el1
    stp x9, x10, [sp,#256]
    mrs x9, tpidr_el0
    stp x9, xzr, [sp,#272]
    mov x0, sp
.if kernel_simd
    sub sp, sp, #528
    qpairs stp
    mrs x9, fpcr
    mrs x10, fpsr
    str x9, [sp,#512]
    str x10, [sp,#520]
    // User rounding and exceptions must not affect kernel execution.
    msr fpcr, xzr
    msr fpsr, xzr
.if clobber_q
    bl initial_fp
.endif
.endif
    cbnz x19, .Lirq
    mrs x1, esr_el1
    mrs x2, far_el1
    mov x3, sp
    bl dispatch
    b .Laction
.Lirq:
    bl dispatch_irq
.Laction:
    cbz w0, .Lreturn_user
    // No syscall borrow or stack-local state survives this boundary.
    mov x2, sp
.if kernel_simd
    add x1, sp, #528
.else
    mov x1, sp
.endif
    bl switch_task
.Lreturn_user:
    // Static SMP bypasses dynamic task accounting.
    adrp x9, CPU_WINDOW
    add x9, x9, :lo12:CPU_WINDOW
    ldr x10, [x9]
    cbz x10, 4f
    tbz x10, #1, .Lsample
    bl resume_intervals
    adrp x9, CPU_WINDOW
    add x9, x9, :lo12:CPU_WINDOW
.Lsample:
    isb
    mrs x10, cntvct_el0
    str x10, [x9,#8]
4:
.if kernel_simd
    ldr x9, [sp,#512]
    ldr x10, [sp,#520]
    msr fpcr, x9
    msr fpsr, x10
.if lose_q31
    // Optionally isolate corruption to parked-task restore in switch_task.
    mov x9, #0xf000
    movk x9, #0x11, lsl #16
    ldr x9, [x9,#16]
    // Mode 2 isolates damage to an asynchronous IRQ return. x19
    // is callee-saved up to this point, even across task selection.
    cbz x9, 3f
    cmp x9, #2
    b.ne 2f
    cbz x19, 2f
3:
    str xzr, [sp,#504] // negative control: lose only Q31's upper half
2:
.endif
    qpairs ldp
    add sp, sp, #528
.endif
    ldr x9, [sp,#272]
    msr tpidr_el0, x9
    ldp x9, x10, [sp,#256]
    msr elr_el1, x9
    msr spsr_el1, x10
    ldp x30, x9, [sp,#240]
    msr sp_el0, x9
    xpairs ldp
    add sp, sp, #288
    eret

.global leave_vm
leave_vm:
    mov x1, #{endpoint}
    dsb sy
    str w0, [x1]
    b .
