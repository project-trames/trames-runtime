/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Fixed, bounded transport fixture, linked at 0x10000. Not a production shim. */
.text
.code64
.global _start
_start:
    movq %cr3, %rax
    movq %rax, %cr3
    pushq $0x2b
    pushq $0x13000
    pushq $0x202
    pushq $0x33
    pushq $0x11000
    iretq

.org 0x100, 0x90
/* SYSCALL changes CS, RCX/R11 and flags, but does not switch RSP. */
syscall_entry:
    movq %rax, 0x8000
    movq %rbx, 0x8008
    movq %rcx, 0x8010
    movq %rdx, 0x8018
    movq %rsi, 0x8020
    movq %rdi, 0x8028
    movq %rbp, 0x8030
    movq %rsp, 0x8038
    movq %r8,  0x8040
    movq %r9,  0x8048
    movq %r10, 0x8050
    movq %r11, 0x8058
    movq %r12, 0x8060
    movq %r13, 0x8068
    movq %r14, 0x8070
    movq %r15, 0x8078
    movq %rcx, 0x8080
    movq %r11, 0x8088
    movq $0xa000, %rsp
    cld
    movb $1, %al
.org 0x200, 0x90
    outb %al, $0xf4
    pushq $0x2b
    pushq 0x8038
    pushq 0x8088
    pushq $0x33
    pushq 0x8080
    /* No PCID/PGE: joined mapping edits take effect before returning to user mode. */
    movq %cr3, %rax
    movq %rax, %cr3
    movq 0x8000, %rax
    movq 0x8008, %rbx
    movq 0x8010, %rcx
    movq 0x8018, %rdx
    movq 0x8020, %rsi
    movq 0x8028, %rdi
    movq 0x8030, %rbp
    movq 0x8040, %r8
    movq 0x8048, %r9
    movq 0x8050, %r10
    movq 0x8058, %r11
    movq 0x8060, %r12
    movq 0x8068, %r13
    movq 0x8070, %r14
    movq 0x8078, %r15
    iretq

.org 0x500, 0x90
page_fault:
    movq (%rsp), %rax
    movq %rax, 0x80a0
    movq 8(%rsp), %rax
    movq %rax, 0x80a8
    movq %cr2, %rax
    movq %rax, 0x80b0
    movb $2, %al
.org 0x540, 0x90
    outb %al, $0xf4
    hlt

.org 0x600, 0x90
unexpected_exception:
    movb $0xef, %al
    outb %al, $0xf4
    hlt

.org 0x1000, 0x90
user_entry:
    std
    movq $39, %rax
.org 0x1180, 0x90
    syscall
    cmpq $42, %rax
    jne user_fail
    pushfq
    popq %rax
    testq $0x400, %rax
    jz user_fail
    cld
    movq $39, %rax
.org 0x1280, 0x90
    syscall
    cmpq $43, %rax
    jne user_fail
.org 0x1300, 0x90
    /* Must fault: the mailbox has a supervisor-only PTE. */
    movq 0x8000, %rax
    ud2
.org 0x1380, 0x90
user_fail:
    ud2
