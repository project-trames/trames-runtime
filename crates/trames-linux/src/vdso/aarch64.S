// SPDX-License-Identifier: GPL-3.0-or-later
.text
.p2align 2
.global __kernel_rt_sigreturn
.type __kernel_rt_sigreturn,%function
__kernel_rt_sigreturn:
    mov x8,#139
    svc #0
    ret
.size __kernel_rt_sigreturn,.-__kernel_rt_sigreturn
.section .note.GNU-stack,"",%progbits
