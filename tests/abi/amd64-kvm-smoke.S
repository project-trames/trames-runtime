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

/* Normalize all architectural exception frames to vector,error,RIP,CS,
 * RFLAGS,RSP,SS. Only the listed hardware exceptions push an error code. */
.macro exception_vector number has_error=0
.org 0x500 + 16 * \number, 0x90
.if !\has_error
    pushq $0
.endif
    pushq $\number
    jmp exception_entry
.endm
exception_vector 0
exception_vector 1
exception_vector 2
exception_vector 3
exception_vector 4
exception_vector 5
exception_vector 6
exception_vector 7
exception_vector 8, 1
exception_vector 9
exception_vector 10, 1
exception_vector 11, 1
exception_vector 12, 1
exception_vector 13, 1
exception_vector 14, 1
exception_vector 15
exception_vector 16
exception_vector 17, 1
exception_vector 18
exception_vector 19
exception_vector 20
exception_vector 21, 1
exception_vector 22
exception_vector 23
exception_vector 24
exception_vector 25
exception_vector 26
exception_vector 27
exception_vector 28
exception_vector 29, 1
exception_vector 30, 1
exception_vector 31

.org 0x700, 0x90
exception_entry:
    /* Never overwrite user state with a half-entered/half-returned shim. */
    cmpq $0x33, 24(%rsp)
    jne internal_exception
    movq %rax, 0x8000
    movq %rbx, 0x8008
    movq %rcx, 0x8010
    movq %rdx, 0x8018
    movq %rsi, 0x8020
    movq %rdi, 0x8028
    movq %rbp, 0x8030
    movq %r8,  0x8040
    movq %r9,  0x8048
    movq %r10, 0x8050
    movq %r11, 0x8058
    movq %r12, 0x8060
    movq %r13, 0x8068
    movq %r14, 0x8070
    movq %r15, 0x8078
    movq 40(%rsp), %rax
    movq %rax, 0x8038
    movq 16(%rsp), %rax
    movq %rax, 0x8080
    movq %rax, 0x80a8
    movq 32(%rsp), %rax
    movq %rax, 0x8088
    movq 24(%rsp), %rax
    movq %rax, 0x8090
    movq 48(%rsp), %rax
    movq %rax, 0x8098
    movq 8(%rsp), %rax
    movq %rax, 0x80a0
    movq (%rsp), %rax
    movq %rax, 0x80b8
    movq %cr2, %rax
    movq %rax, 0x80b0
    movq %dr6, %rax
    movq %rax, 0x80c0
    movq $0xffff0ff0, %rax
    movq %rax, %dr6
    movq $0xa000, %rsp
    cld
    movb $2, %al
.org 0xa00, 0x90
    outb %al, $0xf4
    /* Host may restore any accepted user state via the normal IRETQ path.
     * Without an accepted restore, do not silently repeat a faulting task. */
    hlt

.org 0xb00, 0x90
internal_exception:
    movb $0xef, %al
    outb %al, $0xf4
    hlt

.org 0xc00, 0x90
/* Test-only trusted fault site: prove a shim fault cannot become user state. */
kernel_fault_fixture:
    ud2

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
