// SPDX-License-Identifier: GPL-3.0-or-later
.text
.p2align 4
.global trames_jit2_enter
.hidden trames_jit2_enter
.type trames_jit2_enter, %function
trames_jit2_enter:
    hint #34 // bti c
    .cfi_startproc
    sub sp, sp, #176
    .cfi_def_cfa_offset 176
    stp x19, x20, [sp, #0]
    .cfi_offset x19, -176
    .cfi_offset x20, -168
    stp x21, x22, [sp, #16]
    .cfi_offset x21, -160
    .cfi_offset x22, -152
    stp x23, x24, [sp, #32]
    .cfi_offset x23, -144
    .cfi_offset x24, -136
    stp x25, x26, [sp, #48]
    .cfi_offset x25, -128
    .cfi_offset x26, -120
    stp x27, x28, [sp, #64]
    .cfi_offset x27, -112
    .cfi_offset x28, -104
    stp x29, x30, [sp, #80]
    .cfi_offset x29, -96
    .cfi_offset x30, -88
    mov x28, x0
    str x1, [sp, #160]
    mov x16, sp
    str x16, [x28, #{host_sp}]
    // CFA = *(x28 + host_sp) + 176, independent of nested RAS frames.
    .cfi_escape 0x0f, 0x07, 0x8c, 0xb8, 0x01, 0x06, 0x23, 0xb0, 0x01
    ldr x16, [x28, #{gpr}]
    ldr x0, [x16, #0]
    ldr x1, [x16, #8]
    ldr x2, [x16, #16]
    ldr x3, [x16, #24]
    ldr x4, [x16, #32]
    ldr x5, [x16, #40]
    ldr x6, [x16, #48]
    ldr x7, [x16, #56]
    ldr x8, [x16, #64]
    ldr x9, [x16, #72]
    ldr x10, [x16, #80]
    ldr x11, [x16, #88]
    ldr x19, [x16, #152]
    ldr x20, [x16, #160]
    ldr x21, [x16, #168]
    ldr x22, [x16, #176]
    ldr x23, [x16, #184]
    ldr x24, [x16, #192]
    ldr x25, [x16, #200]
    ldr x26, [x16, #208]
    ldr x12, [x16, #216]
    ldr x13, [x16, #224]
    ldr x14, [x16, #232]
    ldr x15, [x16, #240]
    ldr x17, [x16, #96]
    str x17, [x28, #0]
    ldr x17, [x16, #104]
    str x17, [x28, #8]
    ldr x17, [x16, #112]
    str x17, [x28, #16]
    ldr x17, [x16, #120]
    str x17, [x28, #24]
    ldr x17, [x16, #128]
    str x17, [x28, #32]
    ldr x17, [x16, #136]
    str x17, [x28, #40]
    ldr x17, [x16, #144]
    str x17, [x28, #48]
    ldr x29, [x28, #{sp_guest}]
    ldr x27, [x28, #{membase}]
    ldr x16, [x28, #{nzcv}]
    msr nzcv, x16
    ldr x17, [sp, #160]
    sub sp, sp, #16
    mov x16, sp
    str x16, [x28, #{ras_base}]
    adr x30, trames_jit2_ras_miss
    str x30, [sp]
    clrex // Rust/helper execution never supplies a guest reservation.
    br x17
.global trames_jit2_leave
.hidden trames_jit2_leave
trames_jit2_leave:
    hint #36 // bti j
    clrex
    mrs x17, nzcv
    str x17, [x28, #{nzcv}]
    str x29, [x28, #{sp_guest}]
    ldr x16, [x28, #{gpr}]
    str x0, [x16, #0]
    str x1, [x16, #8]
    str x2, [x16, #16]
    str x3, [x16, #24]
    str x4, [x16, #32]
    str x5, [x16, #40]
    str x6, [x16, #48]
    str x7, [x16, #56]
    str x8, [x16, #64]
    str x9, [x16, #72]
    str x10, [x16, #80]
    str x11, [x16, #88]
    str x19, [x16, #152]
    str x20, [x16, #160]
    str x21, [x16, #168]
    str x22, [x16, #176]
    str x23, [x16, #184]
    str x24, [x16, #192]
    str x25, [x16, #200]
    str x26, [x16, #208]
    str x12, [x16, #216]
    str x13, [x16, #224]
    str x14, [x16, #232]
    str x15, [x16, #240]
    ldr x17, [x28, #0]
    str x17, [x16, #96]
    ldr x17, [x28, #8]
    str x17, [x16, #104]
    ldr x17, [x28, #16]
    str x17, [x16, #112]
    ldr x17, [x28, #24]
    str x17, [x16, #120]
    ldr x17, [x28, #32]
    str x17, [x16, #128]
    ldr x17, [x28, #40]
    str x17, [x16, #136]
    ldr x17, [x28, #48]
    str x17, [x16, #144]
    ldr x17, [x28, #{host_sp}]
    mov sp, x17
    .cfi_def_cfa sp, 176
    ldr x17, [x28, #{fp_active}]
    cbz x17, .Lrestore_integer
    ldr x16, [x28, #{vectors}]
    stp q0, q1, [x16, #0]
    stp q2, q3, [x16, #32]
    stp q4, q5, [x16, #64]
    stp q6, q7, [x16, #96]
    stp q8, q9, [x16, #128]
    stp q10, q11, [x16, #160]
    stp q12, q13, [x16, #192]
    stp q14, q15, [x16, #224]
    stp q16, q17, [x16, #256]
    stp q18, q19, [x16, #288]
    stp q20, q21, [x16, #320]
    stp q22, q23, [x16, #352]
    stp q24, q25, [x16, #384]
    stp q26, q27, [x16, #416]
    stp q28, q29, [x16, #448]
    stp q30, q31, [x16, #480]
    // Native arithmetic does not change guest FPCR. Keep software-modeled
    // bits even when this host ignores them; merge accrued FPSR like the
    // interpreter's compute scope rather than erasing reserved guest bits.
    mrs x16, fpsr
    ldr x17, [x28, #{fpsr}]
    orr x16, x16, x17
    str x16, [x28, #{fpsr}]
    ldr x16, [x28, #{host_fpcr}]
    msr fpcr, x16
    ldr x16, [x28, #{host_fpsr}]
    msr fpsr, x16
    ldp d8, d9, [sp, #96]
    ldp d10, d11, [sp, #112]
    ldp d12, d13, [sp, #128]
    ldp d14, d15, [sp, #144]
.Lrestore_integer:
    ldp x19, x20, [sp, #0]
    .cfi_restore x19
    .cfi_restore x20
    ldp x21, x22, [sp, #16]
    .cfi_restore x21
    .cfi_restore x22
    ldp x23, x24, [sp, #32]
    .cfi_restore x23
    .cfi_restore x24
    ldp x25, x26, [sp, #48]
    .cfi_restore x25
    .cfi_restore x26
    ldp x27, x28, [sp, #64]
    .cfi_restore x27
    .cfi_restore x28
    ldp x29, x30, [sp, #80]
    .cfi_restore x29
    .cfi_restore x30
    add sp, sp, #176
    .cfi_def_cfa_offset 0
    ret
    .cfi_endproc
.size trames_jit2_enter, .-trames_jit2_enter
.p2align 4
.global trames_jit2_ras_miss
.hidden trames_jit2_ras_miss
.type trames_jit2_ras_miss, %function
trames_jit2_ras_miss:
    hint #38 // bti jc; RET reached the entry sentinel
    // RET consumed the sentinel. Restore it before dispatching another body;
    // no guest register or FP bank is spilled on an IBTC hit.
    sub sp, sp, #16
    adr x30, trames_jit2_ras_miss
    str x30, [sp]
    ldr w17, [x28, #{stop_flag}]
    cbnz w17, .Lras_yield
    ubfx x30, x16, #0, #2
    cbnz x30, .Lras_next
    eor x30, x16, x16, lsr #12
    ubfx x30, x30, #2, #12
    ldr x17, [x28, #{ibtc}]
    add x17, x17, x30, lsl #4
    // Use the same 32-byte bucket as a generated BR/BLR lookup.
    // Neither tag comparison may alter guest NZCV or the target in x16.
    ldr x30, [x17]
    eor x30, x30, x16
    cbz x30, .Lras_hit
    eor x17, x17, #16
    ldr x30, [x17]
    eor x30, x30, x16
    cbnz x30, .Lras_next
.Lras_hit:
    ldr x17, [x17, #8]
    br x17
.Lras_yield:
    mov x17, #4
    b .Lras_leave
.Lras_next:
    mov x17, #0
.Lras_leave:
    str x16, [x28, #{pc}]
    str x17, [x28, #{exit}]
    ldr x17, [x28, #{leave}]
    br x17
.size trames_jit2_ras_miss, .-trames_jit2_ras_miss
.p2align 4
.global trames_jit2_ensure_fp
.hidden trames_jit2_ensure_fp
.type trames_jit2_ensure_fp, %function
trames_jit2_ensure_fp:
    hint #34 // bti c
    .cfi_startproc
    ldr x17, [x28, #{host_sp}]
    stp d8, d9, [x17, #96]
    stp d10, d11, [x17, #112]
    stp d12, d13, [x17, #128]
    stp d14, d15, [x17, #144]
    mrs x16, fpcr
    str x16, [x28, #{host_fpcr}]
    mrs x16, fpsr
    str x16, [x28, #{host_fpsr}]
    ldr x16, [x28, #{fpcr}]
    msr fpcr, x16
    ldr x16, [x28, #{fpsr}]
    msr fpsr, x16
    ldr x16, [x28, #{vectors}]
    ldp q0, q1, [x16, #0]
    ldp q2, q3, [x16, #32]
    ldp q4, q5, [x16, #64]
    ldp q6, q7, [x16, #96]
    ldp q8, q9, [x16, #128]
    ldp q10, q11, [x16, #160]
    ldp q12, q13, [x16, #192]
    ldp q14, q15, [x16, #224]
    ldp q16, q17, [x16, #256]
    ldp q18, q19, [x16, #288]
    ldp q20, q21, [x16, #320]
    ldp q22, q23, [x16, #352]
    ldp q24, q25, [x16, #384]
    ldp q26, q27, [x16, #416]
    ldp q28, q29, [x16, #448]
    ldp q30, q31, [x16, #480]
    mov x16, #1
    str x16, [x28, #{fp_active}]
    ret
    .cfi_endproc
.size trames_jit2_ensure_fp, .-trames_jit2_ensure_fp
.section .note.GNU-stack,"",%progbits
