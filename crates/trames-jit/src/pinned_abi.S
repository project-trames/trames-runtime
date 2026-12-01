// SPDX-License-Identifier: GPL-3.0-or-later
// AAPCS64 outer frame: x18 is never touched; real SP stays 16-byte aligned.
.text
.p2align 4
.macro SAVE_GPRS
    ldr x16,[x25,#{registers}]
    stp x0,x1,[x16,#0]
    stp x2,x3,[x16,#16]
    stp x4,x5,[x16,#32]
    stp x6,x7,[x16,#48]
    stp x8,x9,[x16,#64]
    stp x10,x11,[x16,#80]
    stp x12,x13,[x16,#96]
    stp x14,x15,[x16,#112]
    stp x19,x20,[x16,#152]
    stp x21,x22,[x16,#168]
    str x23,[x16,#184]
    stp x27,x28,[x16,#232]
    ldp x0,x1,[x25,#0]
    stp x0,x1,[x16,#128]
    ldr x0,[x25,#16]
    str x0,[x16,#144]
    ldp x0,x1,[x25,#24]
    stp x0,x1,[x16,#192]
    ldp x0,x1,[x25,#40]
    stp x0,x1,[x16,#208]
    ldr x0,[x25,#56]
    str x0,[x16,#224]
    str x29,[x25,#{sp}]
    str x24,[x25,#{remaining}]
    mrs x17,nzcv
    str x17,[x25,#{nzcv}]
.endm
.macro LOAD_GPRS
    ldr x16,[x25,#{registers}]
    ldp x0,x1,[x16,#0]
    ldp x2,x3,[x16,#16]
    ldp x4,x5,[x16,#32]
    ldp x6,x7,[x16,#48]
    ldp x8,x9,[x16,#64]
    ldp x10,x11,[x16,#80]
    ldp x12,x13,[x16,#96]
    ldp x14,x15,[x16,#112]
    ldp x19,x20,[x16,#152]
    ldp x21,x22,[x16,#168]
    ldr x23,[x16,#184]
    ldp x27,x28,[x16,#232]
    ldr x29,[x25,#{sp}]
    ldr x24,[x25,#{remaining}]
    ldr x26,[x25,#{tlb}]
    ldr x17,[x25,#{nzcv}]
    msr nzcv,x17
.endm
.macro SAVE_VECTORS
    ldr x16,[x25,#{vectors}]
    stp q0,q1,[x16,#0]
    stp q2,q3,[x16,#32]
    stp q4,q5,[x16,#64]
    stp q6,q7,[x16,#96]
    stp q8,q9,[x16,#128]
    stp q10,q11,[x16,#160]
    stp q12,q13,[x16,#192]
    stp q14,q15,[x16,#224]
    stp q16,q17,[x16,#256]
    stp q18,q19,[x16,#288]
    stp q20,q21,[x16,#320]
    stp q22,q23,[x16,#352]
    stp q24,q25,[x16,#384]
    stp q26,q27,[x16,#416]
    stp q28,q29,[x16,#448]
    stp q30,q31,[x16,#480]
    mrs x16,fpcr
    mrs x17,fpsr
    str x16,[x25,#{guest_control}]
    str x17,[x25,#{guest_status}]
.endm
.macro LOAD_VECTORS
    ldr x16,[x25,#{vectors}]
    ldp q0,q1,[x16,#0]
    ldp q2,q3,[x16,#32]
    ldp q4,q5,[x16,#64]
    ldp q6,q7,[x16,#96]
    ldp q8,q9,[x16,#128]
    ldp q10,q11,[x16,#160]
    ldp q12,q13,[x16,#192]
    ldp q14,q15,[x16,#224]
    ldp q16,q17,[x16,#256]
    ldp q18,q19,[x16,#288]
    ldp q20,q21,[x16,#320]
    ldp q22,q23,[x16,#352]
    ldp q24,q25,[x16,#384]
    ldp q26,q27,[x16,#416]
    ldp q28,q29,[x16,#448]
    ldp q30,q31,[x16,#480]
    ldr x16,[x25,#{guest_control}]
    ldr x17,[x25,#{guest_status}]
    msr fpcr,x16
    msr fpsr,x17
.endm
.macro SAVE_HOST_FP
    // Integer-only native entries never change FP state. Capture before the
    // first guest FP operation or Rust callback, once per native entry.
    ldr x16,[x25,#{host_saved}]
    cbnz x16,9f
    mrs x16,fpcr
    mrs x17,fpsr
    str x16,[x25,#{host_control}]
    str x17,[x25,#{host_status}]
    mov x16,#1
    str x16,[x25,#{host_saved}]
9:
.endm
.macro HOST_FP
    ldr x16,[x25,#{host_control}]
    ldr x17,[x25,#{host_status}]
    msr fpcr,x16
    msr fpsr,x17
.endm
.globl trames_jit_pinned_enter
.hidden trames_jit_pinned_enter
.type trames_jit_pinned_enter,%function
trames_jit_pinned_enter:
    .cfi_startproc
    bti c
    stp x19,x20,[sp,#-160]!
    .cfi_def_cfa_offset 160
    .cfi_offset x19,-160
    .cfi_offset x20,-152
    stp x21,x22,[sp,#16]
    stp x23,x24,[sp,#32]
    stp x25,x26,[sp,#48]
    stp x27,x28,[sp,#64]
    stp x29,x30,[sp,#80]
    .cfi_offset x21,-144
    .cfi_offset x22,-136
    .cfi_offset x23,-128
    .cfi_offset x24,-120
    .cfi_offset x25,-112
    .cfi_offset x26,-104
    .cfi_offset x27,-96
    .cfi_offset x28,-88
    .cfi_offset x29,-80
    .cfi_offset x30,-72
    stp d8,d9,[sp,#96]
    stp d10,d11,[sp,#112]
    stp d12,d13,[sp,#128]
    stp d14,d15,[sp,#144]
    mov x25,x0
    str x1,[x25,#{entry}]
    str xzr,[x25,#{host_saved}]
    LOAD_GPRS
    ldr x16,[x25,#{entry}]
    br x16
    .cfi_endproc
.size trames_jit_pinned_enter,.-trames_jit_pinned_enter

.p2align 4
.globl trames_jit_pinned_leave
.hidden trames_jit_pinned_leave
.type trames_jit_pinned_leave,%function
trames_jit_pinned_leave:
    bti j
    SAVE_GPRS
    ldr x17,[x25,#{fp_active}]
    cbz x17,1f
    SAVE_VECTORS
1:  ldr x17,[x25,#{host_saved}]
    cbz x17,2f
    HOST_FP
2:  ldp d8,d9,[sp,#96]
    ldp d10,d11,[sp,#112]
    ldp d12,d13,[sp,#128]
    ldp d14,d15,[sp,#144]
    ldp x21,x22,[sp,#16]
    ldp x23,x24,[sp,#32]
    ldp x25,x26,[sp,#48]
    ldp x27,x28,[sp,#64]
    ldp x29,x30,[sp,#80]
    ldp x19,x20,[sp],#160
    ret
.size trames_jit_pinned_leave,.-trames_jit_pinned_leave

.p2align 4
.globl trames_jit_pinned_fp_enter
.hidden trames_jit_pinned_fp_enter
.type trames_jit_pinned_fp_enter,%function
trames_jit_pinned_fp_enter:
    bti c
    ldr x16,[x25,#{fp_active}]
    cbnz x16,1f
    SAVE_HOST_FP
    LOAD_VECTORS
    mov x16,#1
    str x16,[x25,#{fp_active}]
1:  ret
.size trames_jit_pinned_fp_enter,.-trames_jit_pinned_fp_enter

.macro PINNED_HELPER name, callback
.p2align 4
.globl \name
.hidden \name
.type \name,%function
\name:
    .cfi_startproc
    bti c
    // Linux Rust/libc may allocate caller-saved x18. Keep the embedding's
    // platform register intact with the already required 16-byte helper slot.
    stp x30,x18,[sp,#-16]!
    .cfi_def_cfa_offset 176
    .cfi_offset x30,-176
    SAVE_GPRS
    SAVE_HOST_FP
    ldr x17,[x25,#{fp_active}]
    cbz x17,1f
    SAVE_VECTORS
    HOST_FP
1:  mov x0,x25
    ldr x16,[x25,#\callback]
    blr x16
    ldr x17,[x25,#{fp_active}]
    cbz x17,2f
    // Restoring guest controls replaces callback FP state directly. Restoring
    // host controls first would immediately overwrite them a second time.
    LOAD_VECTORS
    b 3f
2:  HOST_FP
3:  LOAD_GPRS
    ldp x30,x18,[sp],#16
    ret
    .cfi_endproc
.size \name,.-\name
.endm
PINNED_HELPER trames_jit_pinned_helper,{helper}
PINNED_HELPER trames_jit_pinned_region_helper,{region_helper}

PINNED_HELPER trames_jit_pinned_span_helper,{span_helper}

PINNED_HELPER trames_jit_pinned_span_access,{span_access}
