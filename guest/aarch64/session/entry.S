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
    adrp x1, fault_stacks
    add x1, x1, :lo12:fault_stacks
    add x2, x2, #1
    add x1, x1, x2, lsl #14
    msr sp_el0, x1
    bl initial_fp
    bl start_session

.p2align 11
vectors:
    // A second exception on the fault stack is never recoverable.
    .rept 4
        b unexpected
        .balign 128
    .endr
    b .Lkernel_abort
    .balign 128
    .rept 3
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

// Unprivileged user operands keep EL0 permission checks for reads
// (including execute-only pages) and writes without changing PSTATE.PAN.
// One natural-width user access for an aligned scalar, including futex
// words. Byte assembly could observe a word that was never stored.
.global trames_get_user
trames_get_user:
    // Keep the fault address equal to the current user operand.
    // Peel an unaligned prefix only for a transfer spanning pages.
    add x5, x1, x2
    sub x5, x5, #1
    eor x5, x5, x1
    lsr x5, x5, #12
    cbz x5, .Lget_aligned
.Lget_align:
    tst x1, #7
    b.ne .Lget_byte
.Lget_aligned:
    cmp x2, #8
    b.lo .Lget_tail
.Lget_word:
    ldtr x4, [x1]
    str x4, [x0], #8
    add x1, x1, #8
    sub x2, x2, #8
    cmp x2, #8
    b.hs .Lget_word
.Lget_tail:
    cmp x2, #4
    b.ne .Lget_not_int
.Lget_int:
    ldtr w4, [x1]
    str w4, [x0]
    b .Lcopy_ok
.Lget_not_int:
    cmp x2, #2
    b.ne .Lget_not_half
.Lget_half:
    ldtrh w4, [x1]
    strh w4, [x0]
    b .Lcopy_ok
.Lget_not_half:
    cbz x2, .Lcopy_ok
.Lget_byte:
    ldtrb w4, [x1]
    strb w4, [x0], #1
    add x1, x1, #1
    subs x2, x2, #1
    b.ne .Lget_align
    b .Lcopy_ok

.global trames_put_user
trames_put_user:
    // Keep the fault address equal to the current user operand.
    // Peel an unaligned prefix only for a transfer spanning pages.
    add x5, x0, x2
    sub x5, x5, #1
    eor x5, x5, x0
    lsr x5, x5, #12
    cbz x5, .Lput_aligned
.Lput_align:
    tst x0, #7
    b.ne .Lput_last
.Lput_aligned:
    cmp x2, #8
    b.lo .Lput_tail
.Lput_next:
    ldr x4, [x1], #8
.Lput_word:
    sttr x4, [x0]
    add x0, x0, #8
    sub x2, x2, #8
    cmp x2, #8
    b.hs .Lput_next
.Lput_tail:
    cmp x2, #4
    b.ne .Lput_not_int
    ldr w4, [x1]
.Lput_int:
    sttr w4, [x0]
    b .Lcopy_ok
.Lput_not_int:
    cmp x2, #2
    b.ne .Lput_not_half
    ldrh w4, [x1]
.Lput_half:
    sttrh w4, [x0]
    b .Lcopy_ok
.Lput_not_half:
    cbz x2, .Lcopy_ok
.Lput_last:
    ldrb w4, [x1], #1
.Lput_byte:
    sttrb w4, [x0]
    add x0, x0, #1
    subs x2, x2, #1
    b.ne .Lput_align
.Lcopy_ok:
    mov x0, #0
    ret
.Lcopy_miss:
    mov x0, x2
    ret

.Lkernel_abort:
    // SP_EL1 can already point at a missing task page. Keep SP_EL0 on a
    // resident CPU stack outside the user register transfer interval.
    msr spsel, #0
    stp x9, x10, [sp, #-16]!
    mrs x9, far_el1
    tbz x9, #63, .Lcopy_abort
    mrs x10, esr_el1
    ubfx x10, x10, #26, #6
    cmp x10, #0x25
    b.ne unexpected
    mrs x10, esr_el1
    // Data abort, level 3 translation fault, not a table walk.
    tbnz x10, #7, unexpected
    and x10, x10, #63
    cmp x10, #7
    b.ne unexpected
    stp x0, x1, [sp, #-160]!
    stp x2, x3, [sp, #16]
    stp x4, x5, [sp, #32]
    stp x6, x7, [sp, #48]
    stp x8, x11, [sp, #64]
    stp x12, x13, [sp, #80]
    stp x14, x15, [sp, #96]
    stp x16, x17, [sp, #112]
    stp x18, x30, [sp, #128]
    mov x0, x9
    bl trames_stack_fault
    cbz x0, unexpected
    ldp x2, x3, [sp, #16]
    ldp x4, x5, [sp, #32]
    ldp x6, x7, [sp, #48]
    ldp x8, x11, [sp, #64]
    ldp x12, x13, [sp, #80]
    ldp x14, x15, [sp, #96]
    ldp x16, x17, [sp, #112]
    ldp x18, x30, [sp, #128]
    ldp x0, x1, [sp], #160
    ldp x9, x10, [sp], #16
    msr spsel, #1
    eret
.Lcopy_abort:
    add sp, sp, #16
    msr spsel, #1
    // EL1 data abort only. Fail closed for alignment, table walks,
    // external aborts, and faults in a kernel source/destination.
    mrs x9, esr_el1
    lsr x10, x9, #26
    and x10, x10, #63
    cmp x10, #0x25
    b.ne unexpected
    tbnz x9, #7, unexpected
    and x10, x9, #63
    sub x10, x10, #4
    cmp x10, #11
    b.hi unexpected
    mrs x10, far_el1
    lsr x11, x10, #48
    cbnz x11, unexpected
    mrs x11, elr_el1
    tbnz x9, #6, .Lput_abort
    cmp x10, x1
    b.ne unexpected
    adr x10, .Lget_word
    cmp x11, x10
    b.eq .Luser_miss
    adr x10, .Lget_int
    cmp x11, x10
    b.eq .Luser_miss
    adr x10, .Lget_half
    cmp x11, x10
    b.eq .Luser_miss
    adr x10, .Lget_byte
    b .Llast_pc
.Lput_abort:
    cmp x10, x0
    b.ne unexpected
    adr x10, .Lput_word
    cmp x11, x10
    b.eq .Luser_miss
    adr x10, .Lput_int
    cmp x11, x10
    b.eq .Luser_miss
    adr x10, .Lput_half
    cmp x11, x10
    b.eq .Luser_miss
    adr x10, .Lput_byte
.Llast_pc:
    cmp x11, x10
    b.ne unexpected
.Luser_miss:
    adr x10, .Lcopy_miss
    msr elr_el1, x10
    eret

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
    sub sp, sp, #160
    stp x2, x3, [sp,#136]
    mrs x9, sp_el0
    str x9, [sp,#128]
    stp x19, x20, [sp]
    stp x21, x22, [sp,#16]
    stp x23, x24, [sp,#32]
    stp x25, x26, [sp,#48]
    stp x27, x28, [sp,#64]
    stp x29, x30, [sp,#80]
    stp x0, x1, [sp,#96]
    add x0, x0, #state_vectors
    bl resume_fp
    ldr x0, [sp,#136]
    cbz x0, 1f
    bl restore_sme
1:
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

// EL1 retains the current task stack. The exclusive state pointer is live
// only through this user entry, before a scheduler handoff can occur.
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
    ldr x9, [sp,#128]
    msr sp_el0, x9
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
    ldr x0, [sp,#136]
    cbz x0, 1f
    bl save_sme
    ldr x30, [sp,#96]
1:  add x0, x30, #state_vectors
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
    add sp, sp, #160
    ret

.bss
.balign 4096
fault_stacks:
    .zero 16384 * boot_cpus
