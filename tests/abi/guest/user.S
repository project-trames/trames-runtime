// SPDX-License-Identifier: GPL-3.0-or-later
// Static, freestanding Linux amd64 caller. The result is checked twice:
// here at CPL3 and by the kernel's test completion hook.
.intel_syntax noprefix
.global _start
_start:
    mov ax, cs
    and eax, 3
    cmp eax, 3
    jne fail
    mov rbp, rsp
    mov rbx, 0x123456789abcdef0
    movq xmm0, rbx
    movq xmm15, rbx
    mov r8, 8
    mov r9, 9
    mov r10, 10
    mov r12, 12
    mov r13, 13
    mov r14, 14
    mov r15, 15
    mov edi, 16
    mov esi, 17
    mov edx, 18
    // Deliberately unusable user stack and set DF. No user-stack access
    // may precede the switch, and Rust must always enter with DF cleared.
    mov rsp, 0xdead0000
    std
    stc
    mov eax, 39
    syscall
after_pid:
    jnc fail
    cmp rax, 1
    jne fail
    lea rax, [rip + after_pid]
    cmp rcx, rax
    jne fail
    mov eax, 0xdead0000
    cmp rsp, rax
    jne fail
    mov rsp, rbp
    pushfq
    pop rax
    test eax, 0x400
    jz fail
    cld
    and r11d, 0x401
    cmp r11d, 0x401
    jne fail
    // Don't rely on arithmetic flags left by the initial CPL check.
    mov eax, 186
    syscall
    cmp rax, 1
    jne fail
    mov eax, -1
    syscall
    cmp rax, -38
    jne fail
    xor eax, eax
    cmp [0x1a0000], rax
    jne fail
    mov [0x1a0000], rbx
    mov eax, 24
    syscall
    test rax, rax
    jne fail
    cmp [0x1a0000], rbx
    jne fail
    cmp r8, 8
    jne fail
    cmp r9, 9
    jne fail
    cmp r10, 10
    jne fail
    cmp r12, 12
    jne fail
    cmp r13, 13
    jne fail
    cmp r14, 14
    jne fail
    cmp r15, 15
    jne fail
    cmp rdi, 16
    jne fail
    cmp rsi, 17
    jne fail
    cmp rdx, 18
    jne fail
    movq rax, xmm0
    cmp rax, rbx
    jne fail
    movq rax, xmm15
    cmp rax, rbx
    jne fail
    mov rax, 0x123456789abcdef0
    cmp rax, rbx
    jne fail
    cmp rsp, 0x1f0000
    jne fail
    xor edi, edi
    jmp finish
fail:
    mov edi, 1
finish:
    mov eax, 60
    syscall
    ud2
