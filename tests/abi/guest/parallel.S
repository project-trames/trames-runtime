// SPDX-License-Identifier: GPL-3.0-or-later
// Ordinary Linux clone, TLS and futex join. Each record contains the
// parent's and child's TSC spans for two independent dependency chains.
.intel_syntax noprefix
.global _start

.macro stamp offset
    lfence
    rdtsc
    lfence
    shl rdx, 32
    or rax, rdx
    mov [r15 + \offset], rax
.endm
.macro verify
    movq rax, xmm14
    cmp rax, r14
    jne failed
#if USER_AVX
    vextractf128 xmm0, ymm14, 1
    movq rax, xmm0
    cmp rax, r14
    jne failed
#endif
.endm

.text
_start:
    mov eax, 39
    syscall
    mov ebp, eax
    mov r14d, 1
    lea r15, [rip + spans]
spawn:
    movq xmm14, r14
#if USER_AVX
    vinsertf128 ymm14, ymm14, xmm14, 1
#endif
    mov eax, 56
    // Share the empty SysV semaphore undo list as well as VM/FS/files.
    mov edi, 0x13d0f00
    lea rsi, [rip + stack_top]
    lea rdx, [rip + tid]
    mov r8, rdx
    mov r10, rdx
    syscall
    test rax, rax
    js failed
    jz child
    mov r12d, eax
    cmp eax, ebp
    je failed
    cmp r14d, 33
    je stop_group
    xor ebx, ebx
    jmp compute

child:
    cmp rsp, rsi
    jne failed
    mov eax, 186
    syscall
    cmp eax, dword ptr fs:[0]
    jne failed
    mov r12d, eax
    cmp r14d, 33
    je forever
    mov eax, 39
    syscall
    cmp eax, ebp
    jne failed
    lea rdi, [rip + tid]
    mov eax, 218
    syscall
    cmp eax, r12d
    jne failed
    mov ebx, 1
    add r15, 16
compute:
    verify
    mov r13, r14
    mov ecx, 1200000
    stamp 0
1:
    imul r13, r13, 65537
    dec ecx
    jne 1b
    stamp 8
    verify
    test ebx, ebx
    jz join
    // Migrate with live TLS, stack, integer result and vector state.
    push r13
    mov eax, 24
    syscall
    test rax, rax
    jne failed
    verify
    cmp r12d, dword ptr fs:[0]
    jne failed
    pop rax
    cmp rax, r13
    jne failed
    mov [rip + result], r13
    xor edi, edi
    mov eax, 60
    syscall
    ud2
join:
    lea rdi, [rip + tid]
    mov edx, [rdi]
    test edx, edx
    je joined
    cmp edx, r12d
    jne failed
    xor esi, esi
    xor r10d, r10d
    mov eax, 202
    syscall
    test rax, rax
    je join
    cmp rax, -11
    je join
    jmp failed
joined:
    verify
    cmp [rip + result], r13
    jne failed
    inc r14
    add r15, 32
    jmp spawn
forever:
    mov dword ptr [rip + ready], 1
1:
    pause
    jmp 1b
stop_group:
    cmp dword ptr [rip + ready], 1
    jne stop_group
    mov eax, 1
    mov edi, 1
    lea rsi, [rip + spans]
    mov edx, 1024
    syscall
    cmp eax, 1024
    jne failed
    xor edi, edi
    jmp finish
failed:
    mov edi, 99
finish:
    mov eax, 231
    syscall
    ud2

.data
.balign 16
tid: .long 0
ready: .long 0
result: .quad 0
.bss
.balign 16
spans: .zero 1024
    .zero 4096
stack_top:
