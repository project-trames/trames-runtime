// SPDX-License-Identifier: GPL-3.0-or-later
.intel_syntax noprefix
.global _start
.text
_start:
    mov r12d, 1
    mov edi, 1
    lea rsi, [rip + start]
    mov eax, 228
    syscall
    test rax, rax
    jne fail
    mov r12d, 2
    lea rdi, [rip + delay]
    xor esi, esi
    mov eax, 35
    syscall
    test rax, rax
    jne fail
    mov r12d, 3
    lea rdi, [rip + word]
    mov esi, 128
    xor edx, edx
    lea r10, [rip + delay]
    mov eax, 202
    syscall
    cmp rax, -110
    jne fail
    mov r12d, 4
    mov edi, 1
    lea rsi, [rip + end_time]
    mov eax, 228
    syscall
    test rax, rax
    jne fail
    // Invalid and expired timespecs. The futex word comparison still wins
    // over an already elapsed timeout when no wait can be registered.
    mov r12d, 5
    lea rdi, [rip + invalid]
    xor esi, esi
    mov eax, 35
    syscall
    cmp rax, -22
    jne fail
    mov edi, 1
    mov esi, 1
    mov eax, 228
    syscall
    cmp rax, -14
    jne fail
    lea rdi, [rip + word]
    mov esi, 128
    mov edx, 1
    lea r10, [rip + zero]
    mov eax, 202
    syscall
    cmp rax, -11
    jne fail
    xor edx, edx
    mov r10d, 1
    mov eax, 202
    syscall
    cmp rax, -14
    jne fail
    lea r10, [rip + zero]
    mov eax, 202
    syscall
    cmp rax, -110
    jne fail

    // Cross-page monotonic clock output and absolute sleep input.
    mov r12d, 6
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
    lea r13, [rax + 4088]
    mov edi, 1
    mov rsi, r13
    call target_time
    mov esi, 1
    mov rdx, r13
    xor r10d, r10d
    mov eax, 230
    syscall
    test rax, rax
    jne fail
    mov edi, 1
    mov rsi, r13
    call verify_time
    lea rdi, [r13 + 8]
    mov esi, 4096
    xor edx, edx
    mov eax, 10
    syscall
    test rax, rax
    jne fail
    mov rdi, r13
    xor esi, esi
    mov eax, 35
    syscall
    cmp rax, -14
    jne fail

    // Absolute realtime and monotonic futex waits, then prove neither
    // registration consumes a later wake.
    mov r12d, 7
    xor r14d, r14d
both_clocks:
    mov edi, r14d
    lea rsi, [rip + absolute]
    call target_time
    mov r10, rsi
    lea rdi, [rip + word]
    mov esi, 393
    test r14d, r14d
    jz realtime
    mov esi, 137
realtime:
    xor edx, edx
    mov r9d, 2
    mov eax, 202
    syscall
    cmp rax, -110
    jne fail
    mov edi, r14d
    mov rsi, r10
    call verify_time
    inc r14d
    cmp r14d, 2
    jb both_clocks
    lea rdi, [rip + word]
    mov esi, 129
    mov edx, 1
    mov eax, 202
    syscall
    test rax, rax
    jne fail

    mov r12d, 8
    mov edi, 0x310f00
    lea rsi, [rip + stack_top]
    lea rdx, [rip + child_tid]
    mov r10, rdx
    mov eax, 56
    syscall
    test rax, rax
    js fail
    jz child
    // Intentionally compute while the child is sleeping. Its alarm must
    // also be serviced from the user-mode interrupt path.
busy:
    cmp dword ptr [rip + ready], 0
    je busy
    mov r12d, 9
    lea rdi, [rip + delay]
    xor esi, esi
    mov eax, 35
    syscall
    test rax, rax
    jne fail
    lea rdi, [rip + word]
    mov esi, 138
    mov edx, 1
    mov r9d, 1
    mov eax, 202
    syscall
    test rax, rax
    jne fail
    mov dword ptr [rdi], 1
    mov r9d, 2
    mov eax, 202
    syscall
    cmp rax, 1
    ja fail
    mov [rip + woke], rax
    lea rdi, [rip + child_tid]
join:
    mov edx, [rdi]
    test edx, edx
    jz joined
    xor esi, esi
    xor r10d, r10d
    mov eax, 202
    syscall
    test rax, rax
    je join
    cmp rax, -11
    je join
    jmp fail
joined:
    cmp dword ptr [rip + ready], 2
    jne fail
    jmp report

child:
    mov r12d, 10
    lea rdi, [rip + delay]
    xor esi, esi
    mov eax, 35
    syscall
    test rax, rax
    jne fail
    mov edi, 1
    lea rsi, [rip + absolute]
    call target_time
    add qword ptr [rsi + 8], 37000000
    call normalize
    mov r10, rsi
    mov dword ptr [rip + ready], 1
    lea rdi, [rip + word]
    mov esi, 137
    xor edx, edx
    mov r9d, 2
    mov eax, 202
    syscall
    test rax, rax
    je second
    cmp rax, -11
    jne fail
second:
    // The old 40 ms alarm must not complete the next wait on this slot.
    mov r12d, 11
    mov edi, 1
    lea rsi, [rip + second_start]
    mov eax, 228
    syscall
    test rax, rax
    jne fail
    lea rdi, [rip + word]
    mov esi, 128
    mov edx, 1
    lea r10, [rip + long_delay]
    mov eax, 202
    syscall
    cmp rax, -110
    jne fail
    mov edi, 1
    lea rsi, [rip + second_end]
    mov eax, 228
    syscall
    test rax, rax
    jne fail
    mov dword ptr [rip + ready], 2
    xor edi, edi
    mov eax, 60
    syscall
    ud2

target_time:
    mov eax, 228
    syscall
    test rax, rax
    jne fail
    add qword ptr [rsi + 8], 3000000
normalize:
    cmp qword ptr [rsi + 8], 1000000000
    jb normalized
    inc qword ptr [rsi]
    sub qword ptr [rsi + 8], 1000000000
normalized:
    ret
verify_time:
    mov rbx, rsi
    lea rsi, [rip + observed]
    mov eax, 228
    syscall
    test rax, rax
    jne fail
    mov rax, [rsi]
    cmp rax, [rbx]
    jb fail
    ja valid
    mov rax, [rsi + 8]
    cmp rax, [rbx + 8]
    jb fail
valid:
    ret

report:
    mov edi, 1
    lea rsi, [rip + start]
    mov edx, 72
    mov eax, 1
    syscall
    cmp rax, 72
    jne fail
    xor edi, edi
    jmp finish
fail:
    mov edi, r12d
finish:
    mov eax, 231
    syscall
    ud2
.data
.balign 8
delay: .quad 0, 3000000
long_delay: .quad 0, 50000000
invalid: .quad 0, 1000000000
zero: .quad 0, 0
word: .long 0
.bss
.balign 8
start: .zero 16
end_time: .zero 16
second_start: .zero 16
second_end: .zero 16
woke: .zero 8
ready: .zero 4
child_tid: .zero 4
absolute: .zero 16
observed: .zero 16
.balign 16
    .zero 4096
stack_top:
