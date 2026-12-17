// SPDX-License-Identifier: GPL-3.0-or-later
// Static companion for arm_probe.h. Pass argc/argv directly to main.
.text
#ifdef __x86_64__
.global _start
_start:
    mov (%rsp), %rdi
    lea 8(%rsp), %rsi
    call main
    mov %eax, %edi
    mov $231, %eax
    syscall
    ud2
.global restore_rt
restore_rt:
    mov $15, %eax
    syscall
    ud2
#else
.global __libc_start_main
__libc_start_main:
    mov x9, x0
    mov x0, x1
    mov x1, x2
    blr x9
    mov x8, #94
    svc 0
    brk #0
#endif
