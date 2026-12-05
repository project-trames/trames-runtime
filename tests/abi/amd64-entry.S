/* SPDX-License-Identifier: GPL-3.0-or-later */
.text
.byte 0x90
.global _start
.type _start,@function
_start:
    mov $60, %eax
    xor %edi, %edi
    syscall
.size _start, .-_start
.section .note.GNU-stack,"",@progbits
