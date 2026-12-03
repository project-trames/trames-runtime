/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Same trusted fixture, with a second user entry for FP/TLS task switching. */
#include "amd64-kvm-smoke.S"

.org 0x1400, 0x90
context_entry:
    movq %fs:0, %rdi
    movq %gs:0, %rsi
    stmxcsr %fs:8
    fnstcw %gs:8
    paddq %xmm1, %xmm0
    fld1
    faddp %st, %st(1)
    movq $39, %rax
.org 0x1480, 0x90
    syscall
    /* Prove that the installed result and continuation really execute. */
    cmpq %rdx, %rax
    jne context_fail
    incq %rbx
    jmp context_entry
context_fail:
    ud2
