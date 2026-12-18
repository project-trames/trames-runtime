// SPDX-License-Identifier: GPL-3.0-or-later
.section .text.entry,"ax"
// No vector state from kernel initialization can reach the new task.
.arch_extension simd
initial_fp:
    msr fpcr, xzr
    msr fpsr, xzr
    .irp r,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31
    movi v\r\().16b, #0
    .endr
    ret

.macro xpairs op, base=sp
    \op x0, x1, [\base, #0]
    \op x2, x3, [\base, #16]
    \op x4, x5, [\base, #32]
    \op x6, x7, [\base, #48]
    \op x8, x9, [\base, #64]
    \op x10, x11, [\base, #80]
    \op x12, x13, [\base, #96]
    \op x14, x15, [\base, #112]
    \op x16, x17, [\base, #128]
    \op x18, x19, [\base, #144]
    \op x20, x21, [\base, #160]
    \op x22, x23, [\base, #176]
    \op x24, x25, [\base, #192]
    \op x26, x27, [\base, #208]
    \op x28, x29, [\base, #224]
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
// Session passes the task's vector bank directly. Its FP control and
// status are 32-bit fields in the same Aarch64State. The boot harness
// uses the earlier Vectors layout with two trailing 64-bit slots.
.global snapshot_fp
snapshot_fp:
    qpairs stp, x0
    mrs x9, fpcr
    mrs x10, fpsr
.ifdef state_vectors
    stur w9, [x0,#(state_control-state_vectors)]
    stur w10, [x0,#(state_status-state_vectors)]
.else
    str x9, [x0,#512]
    str x10, [x0,#520]
.endif
    ret
.global resume_fp
resume_fp:
.ifdef state_vectors
    ldur w9, [x0,#(state_control-state_vectors)]
    ldur w10, [x0,#(state_status-state_vectors)]
.else
    ldr x9, [x0,#512]
    ldr x10, [x0,#520]
.endif
    msr fpcr, x9
    msr fpsr, x10
    qpairs ldp, x0
    ret
.endif
