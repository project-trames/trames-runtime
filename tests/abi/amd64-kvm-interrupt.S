/* SPDX-License-Identifier: GPL-3.0-or-later */
#include "amd64-kvm-context.S"

.org 0x1600, 0x90
infinite_user_loop:
    movq %fs:0, %rdi
    movq %gs:0, %rsi
    incq %r12
    paddq %xmm1, %xmm0
    jmp infinite_user_loop

.org 0x1700, 0x90
exception_user:
    ud2
