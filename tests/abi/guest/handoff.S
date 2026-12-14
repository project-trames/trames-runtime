// SPDX-License-Identifier: GPL-3.0-or-later
// Two Linux threads force a real queue removal on every half-turn.
// Retrying a zero WAKE is intentional in this two-CPU stress fixture.
.intel_syntax noprefix
.global _start

.macro tag
    movq xmm14, r14
#if USER_AVX
    vinsertf128 ymm14, ymm14, xmm14, 1
#endif
.endm
.macro verify
    movq rax, xmm14
    cmp rax, r14
    jne fail
#if USER_AVX
    vextractf128 xmm0, ymm14, 1
    movq rax, xmm0
    cmp rax, r14
    jne fail
#endif
.endm

// Keep the last 240 samples in each direction. The next successful
// wake requires a reply, so neither timestamp can be overwritten before
// its consumer reads it. Failed WAKE attempts refresh the start time.
.macro stamp
    lfence
    rdtsc
    lfence
    shl rdx, 32
    or rax, rdx
.endm
.macro send
    stamp
    mov [rip + sent], rax
    mov edx, 1
.endm
.macro received offset
    stamp
    sub rax, [rip + sent]
    cmp r13d, 240
    ja 1f
    lea rbx, [rip + samples - 8 + \offset]
    mov [rbx + r13*8], rax
1:
.endm

.text
_start:
    mov eax, 9
    xor edi, edi
    mov esi, 4096
    mov edx, 3
    mov r10d, 0x22
    mov r8, -1
    xor r9d, r9d
    syscall
    test rax, rax
    js fail
    mov r15, rax
    // Use the immutable zero first, then a writable frame from wave two.
    xor ebp, ebp
spawn:
    inc ebp
    cmp ebp, 2
    jne fresh
    mov dword ptr [r15], 0
fresh:
    mov r13d, [rip + rounds]
    mov eax, 56
    mov edi, 0x13d0f00
    lea rsi, [rip + stack_top]
    lea rdx, [rip + tid]
    mov r8, rdx
    mov r10, rdx
    syscall
    test rax, rax
    js fail
    jz child
    mov r14d, eax
    tag
parent:
    mov rdi, r15
    mov esi, 138
    mov edx, 1
    mov r9d, 2
    mov eax, 202
    syscall
    test rax, rax
    jne fail
    mov r9d, 1
wake_child:
    send
    mov eax, 202
    syscall
    test rax, rax
    jz wake_child
    cmp eax, 1
    jne fail
    // A real deadline on every second wave must be unlinked on wake.
    lea rdi, [r15 + 256]
    mov esi, 128
    xor edx, edx
    xor r10d, r10d
    test ebp, 1
    jnz sleep
    lea r10, [rip + limit]
sleep:
    mov eax, 202
    syscall
    test rax, rax
    jne fail
    received 0
    verify
    dec r13d
    jnz parent
join:
    lea rdi, [rip + tid]
    mov edx, [rdi]
    test edx, edx
    jz joined
    cmp edx, r14d
    jne fail
    xor esi, esi
    xor r10d, r10d
    mov eax, 202
    syscall
    test rax, rax
    jz join
    cmp rax, -11
    je join
    jmp fail
joined:
    cmp ebp, [rip + waves]
    jb spawn
    mov eax, 1
    mov edi, 1
    lea rsi, [rip + rounds]
    mov edx, 3848
    syscall
    cmp eax, 3848
    jne fail
    xor edi, edi
    jmp finish
child:
    mov eax, 186
    syscall
    mov r14d, eax
    not r14
    tag
    mov rdi, r15
    mov esi, 128
    mov edx, 1
    xor r10d, r10d
    mov eax, 202
    syscall
    cmp rax, -11
    jne fail
again:
    mov rdi, r15
    mov esi, 137
    xor edx, edx
    xor r10d, r10d
    mov r9d, 1
    mov eax, 202
    syscall
    test rax, rax
    jne fail
    received 1920
    verify
    mov eax, dword ptr fs:[0]
    not rax
    cmp rax, r14
    jne fail
    lea rdi, [r15 + 256]
    mov esi, 129
    mov edx, 1
wake_parent:
    send
    mov eax, 202
    syscall
    test rax, rax
    jz wake_parent
    cmp eax, 1
    jne fail
    dec r13d
    jnz again
    xor edi, edi
    mov eax, 60
    syscall
    ud2
fail:
    mov edi, 99
finish:
    mov eax, 231
    syscall
    ud2

.data
.ascii "M5futex!"
rounds: .long 64
waves: .long 8
samples: .zero 3840
sent: .quad 0
limit: .quad 3, 0
tid: .long 0
.bss
.balign 16
.zero 4096
stack_top:
