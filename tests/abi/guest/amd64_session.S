// SPDX-License-Identifier: GPL-3.0-or-later
// Linux LP64 executable. No monitor interface. Each invalid access runs in
// a fresh process and must terminate with the same signal as on Linux.
.intel_syntax noprefix
.global _start
_start:
    cmp qword ptr [rsp], 2
    jne fail
    mov rsi, [rsp+16]
    movzx eax, byte ptr [rsi]
    mov rdi, 0xffffffff80200000
    cmp al, 'r'
    je read
    cmp al, 'w'
    je write
    cmp al, 'x'
    je execute
    cmp al, 'i'
    je illegal
    cmp al, 'u'
    je recover_illegal
    cmp al, 't'
    je breakpoint
    cmp al, 'd'
    je divide
    cmp al, 'm'
    je unmapped
    cmp al, 'p'
    je protected
    cmp al, 'n'
    je noexec
    cmp al, 's'
    jne fail

    // Exercise both TLS bases, real signal delivery, sigreturn and the
    // complete XMM/YMM bank across 4096 syscalls, a demand page fault and
    // a syscall-free loop with timer preemption.
    mov eax, 1
    cpuid
    and ecx, 0x18000000
    cmp ecx, 0x18000000
    jne 0f
    xor ecx, ecx
    xgetbv
    and eax, 6
    cmp eax, 6
    jne 0f
    mov byte ptr [rip+has_avx], 1
0:
    mov ax, 43
    mov fs, ax
    mov gs, ax
    mov edi, 0x1002
    lea rsi, [rip+first]
    mov eax, 158
    syscall
    test rax, rax
    jne fail
    mov edi, 0x1001
    lea rsi, [rip+second]
    mov eax, 158
    syscall
    test rax, rax
    jne fail
    mov ax, fs
    test ax, ax
    jne fail
    mov ax, gs
    test ax, ax
    jne fail
    mov edi, 10
    lea rsi, [rip+action]
    xor edx, edx
    mov r10d, 8
    mov eax, 13
    syscall
    test rax, rax
    jne fail
    // Force two entropy page refills before the final exit.
    lea rdi, [rip+buffer]
    mov esi, 9000
    xor edx, edx
1:
    mov eax, 318
    syscall
    test rax, rax
    jle fail
    add rdi, rax
    sub rsi, rax
    jne 1b
    fld1
    ldmxcsr [rip+control]
    .irp i,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15
        mov eax, 0x101 + \i
        movd xmm\i, eax
        pshufd xmm\i, xmm\i, 0
    .endr
    cmp byte ptr [rip+has_avx], 0
    je 4f
    .irp i,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15
        mov eax, 0x201 + \i
        mov dword ptr [rip+buffer], eax
        mov dword ptr [rip+buffer+4], eax
        mov dword ptr [rip+buffer+8], eax
        mov dword ptr [rip+buffer+12], eax
        vinsertf128 ymm\i, ymm\i, [rip+buffer], 1
    .endr
4:
    // T1: 4096 getpid syscalls while the full vector bank is live.
    mov ebp, 4096
5:
    mov eax, 39
    syscall
    test eax, eax
    jle fail
    dec ebp
    jnz 5b
    mov r12d, eax
    // T2: demand-zero anonymous page fault while the full vector bank is live.
    xor edi, edi
    mov esi, 4096
    mov edx, 3
    mov r10d, 0x22
    mov r8, -1
    xor r9d, r9d
    mov eax, 9
    syscall
    cmp rax, -4095
    jae fail
    mov r13, rax
    mov dword ptr [r13], 0x5a5a1234
    cmp dword ptr [r13], 0x5a5a1234
    jne fail
    mov rdi, r13
    mov esi, 4096
    mov eax, 11
    syscall
    test rax, rax
    jne fail
    mov edi, r12d
    mov esi, 10
    mov eax, 62
    syscall
    test eax, eax
    jnz fail
    cmp byte ptr [rip+seen], 1
    jne fail
    mov ebx, 0x1234
    mov r15d, 0x5678
    mov ecx, 30000000
2:
    sub ecx, 1
    jnz 2b
    cmp ebx, 0x1234
    jne fail
    cmp r15d, 0x5678
    jne fail
    cmp dword ptr fs:[0], 111
    jne fail
    cmp dword ptr gs:[0], 222
    jne fail
    fistp dword ptr [rip+buffer]
    cmp dword ptr [rip+buffer], 1
    jne fail
    stmxcsr [rip+buffer]
    cmp dword ptr [rip+buffer], 0x3f80
    jne fail
    cmp byte ptr [rip+has_avx], 0
    je 6f
    .irp i,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15
        vmovdqu [rip+buffer], ymm\i
        .irp j,0,4,8,12
            cmp dword ptr [rip+buffer+\j], 0x101 + \i
            jne fail
        .endr
        .irp j,16,20,24,28
            cmp dword ptr [rip+buffer+\j], 0x201 + \i
            jne fail
        .endr
    .endr
    vzeroupper
    jmp 7f
6:
    .irp i,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15
        movdqu [rip+buffer], xmm\i
        .irp j,0,4,8,12
            cmp dword ptr [rip+buffer+\j], 0x101 + \i
            jne fail
        .endr
    .endr
7:
    xor edi, edi
    jmp done
handler:
    mov byte ptr [rip+seen], 1
    fninit
    cmp byte ptr [rip+has_avx], 0
    je 8f
    .irp i,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15
        vpxor xmm\i, xmm\i, xmm\i
    .endr
    vzeroupper
    ret
8:
    .irp i,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15
        pxor xmm\i, xmm\i
    .endr
    ret
restorer:
    mov eax, 15
    syscall
    ud2
noexec:
    lea rdi, [rip+second]
    mov byte ptr [rdi], 0xc3
execute:
    call rdi
    jmp fail
unmapped:
    xor edi, edi
read:
    mov rax, [rdi]
    jmp fail
protected:
    lea rdi, [rip+_start]
write:
    mov byte ptr [rdi], 0
    jmp fail
illegal:
    ud2
// A JIT can use a real #UD as a recoverable trap. Exercise an unaligned
// UD2 across two RX pages and require a second delivery after sigreturn.
recover_illegal:
    mov edi, 4
    lea rsi, [rip+ill_action]
    xor edx, edx
    mov r10d, 8
    mov eax, 13
    syscall
    test rax, rax
    jne fail
    xor edi, edi
    mov esi, 8192
    mov edx, 3
    mov r10d, 0x22
    mov r8, -1
    xor r9d, r9d
    mov eax, 9
    syscall
    test rax, rax
    js fail
    mov rdi, rax
    lea r12, [rax+4095]
    mov word ptr [r12], 0x0b0f
    mov byte ptr [r12+2], 0xc3
    mov edx, 5
    mov eax, 10
    syscall
    test rax, rax
    jne fail
    call r12
    call r12
    cmp byte ptr [rip+seen], 2
    jne fail
    xor edi, edi
    jmp done
ill_handler:
    cmp edi, 4
    jne fail
    cmp dword ptr [rsi], 4
    jne fail
    cmp dword ptr [rsi+8], 2       // ILL_ILLOPN
    jne fail
    cmp [rsi+16], r12              // si_addr
    jne fail
    cmp [rdx+168], r12             // uc_mcontext.gregs[REG_RIP]
    jne fail
    cmp qword ptr [rdx+192], 0     // REG_ERR
    jne fail
    cmp qword ptr [rdx+200], 6     // REG_TRAPNO
    jne fail
    add qword ptr [rdx+168], 2
    inc byte ptr [rip+seen]
    ret
breakpoint:
    int3
    jmp fail
divide:
    xor ecx, ecx
    div ecx
fail:
    mov edi, 99
done:
    mov eax, 231
    syscall
    ud2
.data
action:
    .quad handler, 0x04000000, restorer, 0
ill_action:
    .quad ill_handler, 0x04000004, restorer, 0
first:
    .long 111
second:
    .long 222
control:
    .long 0x3f80
.bss
seen:
    .zero 1
has_avx:
    .zero 1
buffer:
    .zero 9000
