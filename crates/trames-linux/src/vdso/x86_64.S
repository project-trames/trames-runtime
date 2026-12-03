/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Baseline LP64 vDSO, audited against the bytes emitted by VdsoAbi. */
.text
.macro entry name, number
.global \name
.type \name,@function
\name:
    mov $\number, %eax
    syscall
    ret
.size \name, .-\name
.endm
entry __vdso_clock_gettime, 228
entry __vdso_clock_getres, 229
entry __vdso_gettimeofday, 96
entry __vdso_time, 201
.section .note.GNU-stack,"",@progbits
