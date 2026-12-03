/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Freestanding ELF fixture: all syscalls are served by Runtime Linux/VFS. */
.text
.global _start
_start:
    movabsq $0x100000000, %rbx
    movq %r15, 0x300(%rbx)
    movl $257, %eax
    movq $-100, %rdi
    movq %rbx, %rsi
    movl $0x242, %edx
    movl $0600, %r10d
.org 0x40, 0x90
    syscall
    testq %rax, %rax
    js fail
    movq %rax, %r12
    movl $1, %eax
    movq %r12, %rdi
    leaq 0x100(%rbx), %rsi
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
    leaq 0x200(%rbx), %rsi
    movl $5, %edx
.org 0x100, 0x90
    syscall
    cmpq $5, %rax
    jne fail
    movl $1, %eax
    movl $1, %edi
    leaq 0x200(%rbx), %rsi
    movl $5, %edx
.org 0x140, 0x90
    syscall
    cmpq $5, %rax
    jne fail
    cmpl $0x6c6c6568, 0x200(%rbx)
    jne fail
    cmpb $0x6f, 0x204(%rbx)
    jne fail
    movl $10, %eax
    movq %rbx, %rdi
    movl $4096, %esi
    movl $1, %edx
.org 0x1c0, 0x90
    syscall
    testq %rax, %rax
    jne fail
.org 0x300, 0x90
    /* Must fault after Runtime mprotect changed the authoritative mapping. */
    movq %r15, 0x308(%rbx)
    ud2
.org 0x380, 0x90
fail:
    ud2
.org 0x400, 0x90
signal_handler:
    cmpl $11, %edi
    jne fail
    cmpl $2, 8(%rsi)
    jne fail
    movabsq $0x100000308, %rax
    cmpq %rax, 16(%rsi)
    jne fail
    cmpq $7, 192(%rdx)
    jne fail
    cmpq $14, 200(%rdx)
    jne fail
    cmpq %rax, 216(%rdx)
    jne fail
    /* Edit REG_RIP in the original ucontext to skip the rejected store. */
    movq $0x400500, 168(%rdx)
    xorq %r12, %r12
    xorq %r15, %r15
    pxor %xmm15, %xmm15
    ret
.org 0x480, 0x90
signal_restorer:
    movl $15, %eax
.org 0x4c0, 0x90
    syscall
    ud2
.org 0x500, 0x90
recovered:
    cmpq %r15, 0x300(%rbx)
    jne fail
    movl $9, %eax
    movabsq $0x400000000000, %rdi
    movl $0x100000, %esi
    movl $3, %edx
    movl $0x100022, %r10d
    movq $-1, %r8
    xorl %r9d, %r9d
.org 0x580, 0x90
    syscall
    cmpq %rdi, %rax
    jne fail
    movq %rax, %r13
    movabsq $0xfacebeef12345678, %r14
    movq %r14, (%r13)
    movq %r14, 0xffff8(%r13)
    movl $10, %eax
    movq %r13, %rdi
    movl $4096, %esi
    movl $1, %edx
.org 0x5c0, 0x90
    syscall
    testq %rax, %rax
    jne fail
    cmpq %r14, (%r13)
    jne fail
    cmpq %r14, 0xffff8(%r13)
    jne fail
    movl $11, %eax
    movq %r13, %rdi
    movl $0x100000, %esi
.org 0x600, 0x90
    syscall
    testq %rax, %rax
    jne fail
    movl $9, %eax
    movabsq $0x400000000000, %rdi
    movl $0x100000, %esi
    movl $3, %edx
    movl $0x100022, %r10d
    movq $-1, %r8
    xorl %r9d, %r9d
.org 0x640, 0x90
    syscall
    cmpq %rdi, %rax
    jne fail
    movq %rax, %r13
    cmpq $0, (%r13)
    jne fail
    cmpq $0, 0xffff8(%r13)
    jne fail
    movl $11, %eax
    movq %r13, %rdi
    movl $0x100000, %esi
.org 0x680, 0x90
    syscall
    testq %rax, %rax
    jne fail
    movl $60, %eax
    xorl %edi, %edi
.org 0x6c0, 0x90
    syscall
    ud2
.data
    .asciz "/shared.txt"
.org 0x100
    .ascii "hello"
.org 0x200
    .zero 5
.org 0x300
    .zero 16
