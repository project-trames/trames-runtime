/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Freestanding ELF fixture: all syscalls are served by Runtime Linux/VFS. */
.text
.global _start
_start:
    movq %r15, 0x20300
    movl $257, %eax
    movq $-100, %rdi
    movl $0x20000, %esi
    movl $0x242, %edx
    movl $0600, %r10d
.org 0x40, 0x90
    syscall
    testq %rax, %rax
    js fail
    movq %rax, %r12
    movl $1, %eax
    movq %r12, %rdi
    movl $0x20100, %esi
    movl $5, %edx
.org 0x80, 0x90
    syscall
    cmpq $5, %rax
    jne fail
    movl $8, %eax
    movq %r12, %rdi
    xorl %esi, %esi
    xorl %edx, %edx
.org 0xc0, 0x90
    syscall
    testq %rax, %rax
    jne fail
    xorl %eax, %eax
    movq %r12, %rdi
    movl $0x20200, %esi
    movl $5, %edx
.org 0x100, 0x90
    syscall
    cmpq $5, %rax
    jne fail
    movl $1, %eax
    movl $1, %edi
    movl $0x20200, %esi
    movl $5, %edx
.org 0x140, 0x90
    syscall
    cmpq $5, %rax
    jne fail
    cmpl $0x6c6c6568, 0x20200
    jne fail
    cmpb $0x6f, 0x20204
    jne fail
    movl $10, %eax
    movl $0x20000, %edi
    movl $4096, %esi
    movl $1, %edx
.org 0x1c0, 0x90
    syscall
    testq %rax, %rax
    jne fail
.org 0x300, 0x90
    /* Must fault after Runtime mprotect changed the authoritative mapping. */
    movq %r15, 0x20308
    ud2
.org 0x380, 0x90
fail:
    ud2
.data
    .asciz "/shared.txt"
.org 0x100
    .ascii "hello"
.org 0x200
    .zero 5
.org 0x300
    .zero 16
