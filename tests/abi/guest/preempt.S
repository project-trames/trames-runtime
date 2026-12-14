// SPDX-License-Identifier: GPL-3.0-or-later
// Deliberately require preemption. No yield, blocking syscall or fault
// between the two CPU-bound threads' first and last exchanges.
.intel_syntax noprefix
.global _start
.text
_start:
    mov eax, 56
    mov edi, 0x10f00
    lea rsi, [rip + stack_top]
    syscall
    test rax, rax
    js fail
    setz r12b
    movzx r12d, r12b
    lea r13, [rip + exchanges]
    lea ebx, [r12 + 1]
    movq xmm13, rbx
#if USER_AVX
    vinsertf128 ymm13, ymm13, xmm13, 1
#endif
    mov r14d, 32
    xor r15d, r15d
compute:
    inc r15
    mov eax, [r13]
    and eax, 1
    cmp eax, r12d
    jne compute
    movq rax, xmm13
    cmp rax, rbx
    jne fail
#if USER_AVX
    vextractf128 xmm0, ymm13, 1
    movq rax, xmm0
    cmp rax, rbx
    jne fail
#endif
    dec r14d
    jz last
    lock inc dword ptr [r13]
    jmp compute
last:
    mov [r13 + 8 + r12*8], r15
    lock inc dword ptr [r13]
    test r12d, r12d
    jz parent
    xor edi, edi
    mov eax, 60
    syscall
    ud2
parent:
    cmp dword ptr [r13], 64
    jne parent
    mov eax, 1
    mov edi, 1
    mov rsi, r13
    mov edx, 24
    syscall
    cmp rax, 24
    jne fail
    xor edi, edi
    jmp finish
fail:
    mov edi, 99
finish:
    mov eax, 231
    syscall
    ud2
.data
.balign 8
exchanges: .quad 0,0,0
.bss
.balign 16
    .zero 4096
stack_top:
