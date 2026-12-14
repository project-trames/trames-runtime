// SPDX-License-Identifier: GPL-3.0-or-later
// A Linux waiter and waker exchange roles after every operation.
// Compare the wake count with the matching WAIT result before reuse.
.intel_syntax noprefix
.global _start
.text
_start:
    mov eax, 9
    xor edi, edi
    mov esi, 12288
    mov edx, 3
    mov r10d, 0x22
    mov r8, -1
    xor r9d, r9d
    syscall
    test rax, rax
    js fail
    lea r15, [rax + 4088]
    lea rdi, [rax + 8192]
    mov esi, 4096
    xor edx, edx
    mov eax, 10
    syscall
    test rax, rax
    jne fail
    mov eax, 56
    mov edi, 0x13d0f00
    lea rsi, [rip + stack_top]
    lea rdx, [rip + tid]
    mov r8, rdx
    mov r10, rdx
    syscall
    test rax, rax
    js fail
    setz r13b
    movzx r13d, r13b
    jnz parent
    // Check a record whose second half is unreadable, then read an
    // untouched zero record across two pages without writing either.
    lea rdi, [r15 + 4096]
    xor esi, esi
    mov eax, 35
    syscall
    cmp rax, -14
    jne fail
    mov rdi, r15
    xor esi, esi
    mov eax, 35
    syscall
    test rax, rax
    jne fail
    mov edi, 1
    lea rsi, [r15 + 4096]
    mov eax, 228
    syscall
    cmp rax, -14
    jne fail
    lea rdi, [rip + gate]
    mov esi, 128
    xor edx, edx
    lea r10, [r15 + 4096]
    mov eax, 202
    syscall
    cmp rax, -14
    jne fail
parent:
    mov r12d, 1
    lea r14, [r13 + 17]
    movq xmm14, r14
#if USER_AVX
    vinsertf128 ymm14, ymm14, xmm14, 1
#endif
next:
    // Four pairs per cycle. Alternate CLOCK_MONOTONIC and REALTIME.
    lea ebx, [r12 - 1]
    shr ebx, 1
    mov ebp, ebx
    shr ebp, 2
    and ebp, 1
    and ebx, 3
    mov eax, r12d
    and eax, 1
    cmp eax, r13d
    jne waker
    mov edi, ebp
    mov rsi, r15
    mov eax, 228
    syscall
    test rax, rax
    jne fail
    mov eax, 250000
    test ebx, ebx
    jnz short_delay
    mov eax, 200000000
short_delay:
    add [r15 + 8], rax
    cmp qword ptr [r15 + 8], 1000000000
    jb publish
    sub qword ptr [r15 + 8], 1000000000
    inc qword ptr [r15]
publish:
    mov [rip + ready], r12d
    lea rdi, [rip + gate]
    mov esi, 393
    test ebp, ebp
    jz wait
    mov esi, 137
wait:
    xor edx, edx
    mov r10, r15
    mov r9d, 4
    mov eax, 202
    syscall
    test rax, rax
    jz woken
    cmp rax, -110
    jne fail
    // Check that no earlier deadline completed this operation.
    mov edi, ebp
    lea rsi, [rip + observed]
    mov eax, 228
    syscall
    test rax, rax
    jne fail
    mov rax, [rsi]
    cmp rax, [r15]
    jb fail
    ja expired
    mov rax, [rsi + 8]
    cmp rax, [r15 + 8]
    jb fail
expired:
    xor eax, eax
    jmp received
woken:
    mov eax, 1
received:
    lea rdi, [rip + counts]
    lea edx, [rax + r13 * 2]
    inc dword ptr [rdi + rdx * 4]
    mov [rip + outcome], eax
    mov [rip + done], r12d
ack:
    cmp [rip + checked], r12d
    jne ack
    jmp complete
waker:
    cmp [rip + ready], r12d
    jne waker
    test ebx, ebx
    jz signal
    cmp ebx, 1
    je after_timeout
    // Compete at the same deadline or slightly before it. The scheduler
    // is free to select either outcome in both cases.
    mov rdi, [r15]
    mov rsi, [r15 + 8]
    cmp ebx, 3
    jne save
    sub rsi, 30000
    jns save
    add rsi, 1000000000
    dec rdi
save:
    lea rdx, [rip + target]
    mov [rdx], rdi
    mov [rdx + 8], rsi
    mov edi, ebp
    mov esi, 1
    xor r10d, r10d
    mov eax, 230
    syscall
    test rax, rax
    jne fail
    jmp signal
after_timeout:
    cmp [rip + done], r12d
    jne after_timeout
signal:
    lea rdi, [rip + gate]
    mov esi, 138
    mov edx, 1
    mov r9d, 4
send:
    mov eax, 202
    syscall
    cmp rax, 1
    ja fail
    je compare
    test ebx, ebx
    jnz compare
    cmp [rip + done], r12d
    jne send
compare:
    cmp [rip + done], r12d
    jne compare
    cmp eax, [rip + outcome]
    jne fail
    mov [rip + checked], r12d
complete:
    movq rax, xmm14
    cmp rax, r14
    jne fail
#if USER_AVX
    vextractf128 xmm0, ymm14, 1
    movq rax, xmm0
    cmp rax, r14
    jne fail
#endif
    inc r12d
    cmp r12d, 256
    jbe next
    test r13d, r13d
    jz join
    mov eax, 186
    syscall
    cmp eax, dword ptr fs:[0]
    jne fail
    xor edi, edi
    mov eax, 60
    syscall
    ud2
join:
    lea rdi, [rip + tid]
    mov edx, [rdi]
    test edx, edx
    jz report
    xor esi, esi
    xor r10d, r10d
    mov eax, 202
    syscall
    test rax, rax
    je join
    cmp rax, -11
    je join
    jmp fail
report:
    lea rsi, [rip + counts]
    mov edx, 16
    mov edi, 1
    mov eax, 1
    syscall
    cmp eax, 16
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
counts: .zero 16
tid: .long 0
gate: .long 0
ready: .long 0
done: .long 0
checked: .long 0
outcome: .long 0
target: .zero 16
observed: .zero 16
.bss
.balign 16
.zero 4096
stack_top:
