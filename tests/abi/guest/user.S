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
    fninit
    fld1
    fldcw [rip + cw]
    ldmxcsr [rip + user_mxcsr]
    .irp n,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15
        movq xmm\n, rbx
        pinsrw xmm\n, ebx, 7
        inc rbx
    .endr
    sub rbx, 16
    fxsave64 [rsp - 1024]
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
    // Compare defined baseline state through XMM15. Both areas began
    // zero-filled. PUSHFQ only used the tail outside the compared region.
    fxsave64 [rsp - 512]
    lea rsi, [rsp - 1024]
    lea rdi, [rsp - 512]
    mov ecx, 52
    repe cmpsq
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
.balign 4
user_mxcsr:
    .long 0x5f80
cw:
    .short 0x077f
