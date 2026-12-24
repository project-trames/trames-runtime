// SPDX-License-Identifier: GPL-3.0-or-later
// Task-owned SmeState. No current-vCPU vector owner survives an EL0 exit.
// Both TPIDR2 and SME trap for an unallocated task. No ordinary SVE or FA64.
.section .text.entry,"ax"
.arch armv9.2-a+sme2
.global init_sme
init_sme:
    mov x0, #0
    mrs x1, id_aa64pfr1_el1
    ubfx x1, x1, #24, #4
    cbz x1, 1f
    mrs x2, cpacr_el1
    orr x3, x2, #(3 << 24)
    msr cpacr_el1, x3
    isb
    mrs x4, id_aa64smfr0_el1
    mov x3, #3
    ubfx x5, x4, #56, #4
    cbz x5, 2f
    orr x3, x3, #(1 << 30)
2:  msr smcr_el1, x3
    isb
    rdsvl x5, #1
    cmp x5, #64
    csel x0, x4, xzr, eq
    msr cpacr_el1, x2
    isb
1:  ret

// x0 is exclusively borrowed until save_sme. Keep ZA/ZT in the
// task's 64-byte SVL layout. Only transfer banks whose SVCR bit is set.
.macro za_bank op
    add x1, x0, #2192
    mov w12, #0
1:  \op za[w12, 0], [x1]
    add x1, x1, #64
    add w12, w12, #1
    cmp w12, #64
    b.lo 1b
    ldr x1, [sp, #144]
    tbz x1, #37, 2f
    add x1, x0, #4096
    add x1, x1, #2192
    \op zt0, [x1]
2:
.endm
.macro streaming_bank op
    add x1, x0, #16
    .irp n,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31
    \op z\n, [x1, #\n, mul vl]
    .endr
    add x1, x0, #2064
    .irp n,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15
    \op p\n, [x1, #\n, mul vl]
    .endr
.endm
restore_sme:
    mrs x1, cpacr_el1
    orr x1, x1, #(3 << 24)
    msr cpacr_el1, x1
    mrs x1, sctlr_el1
    orr x1, x1, #(1 << 60)
    msr sctlr_el1, x1
    isb
    ldr x1, [sp,#96]
    ldr x1, [x1,#state_tpidr2]
    msr tpidr2_el0, x1
    ldr x2, [x0,#8]
    tbz x2, #1, 3f
    smstart za
    za_bank ldr
3:  tbz x2, #0, 4f
    smstart sm
    streaming_bank ldr
4:  ret
save_sme:
    mrs x1, tpidr2_el0
    ldr x3, [sp,#96]
    str x1, [x3,#state_tpidr2]
    mrs x2, svcr
    str x2, [x0,#8]
    tbz x2, #0, 3f
    streaming_bank str
    smstop sm
    // SMSTOP clears the SIMD bank. The Linux SVC and signal ABIs also
    // need the low 128 bits of each saved streaming Z register.
    add x1, x0, #16
    .irp n,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31
    ldr q\n, [x1], #64
    .endr
3:  tbz x2, #1, 4f
    za_bank str
    smstop za
4:  mrs x1, cpacr_el1
    bic x1, x1, #(3 << 24)
    msr cpacr_el1, x1
    mrs x1, sctlr_el1
    bic x1, x1, #(1 << 60)
    msr sctlr_el1, x1
    isb
    ret
