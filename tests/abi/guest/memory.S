// SPDX-License-Identifier: GPL-3.0-or-later
// Linux amd64. The default case emits raw TSC deltas. Negative cases
// supplied by memory.py must fault before the final failure exit.
.intel_syntax noprefix
.global _start
.macro ticks
    lfence
    rdtsc
    lfence
    shl rdx, 32
    or rax, rdx
.endm
.macro begin
    ticks
    mov r15, rax
.endm
.macro record
    ticks
    sub rax, r15
    mov [rbp], rax
    add rbp, 8
.endm
_start:
    lea rbp, [rip + samples]
    mov r13d, 11
again:
    xor edi, edi
    mov esi, 0x200000
    mov edx, 3
    mov r10d, 0x22
    mov r8, -1
    xor r9d, r9d
    mov eax, 9
    syscall
    test rax, rax
    js fail
    mov r14, rax
    mov ebx, [rip + scenario]
    test ebx, ebx
    jnz deny
    // Lower half reads, then stores. Upper half stores immediately.
    mov rdi, r14
    mov ecx, 256
    begin
read_zero:
    cmp qword ptr [rdi], 0
    jne fail
    add rdi, 4096
    loop read_zero
    record
    mov rdi, r14
    mov ecx, 256
    begin
promote:
    mov [rdi + 8], rdi
    add rdi, 4096
    loop promote
    record
    mov ecx, 256
    begin
first_store:
    mov [rdi + 8], rdi
    add rdi, 4096
    loop first_store
    record
    mov rdi, r14
    mov ecx, 512
    begin
check_all:
    cmp [rdi + 8], rdi
    jne fail
    cmp qword ptr [rdi], 0
    jne fail
    mov qword ptr [rdi], -1
    add rdi, 4096
    loop check_all
    record
    mov rdi, r14
    mov esi, 0x200000
    mov eax, 11
    syscall
    test rax, rax
    jne fail
    dec r13d
    jnz again

    // Warm one round trip. Start and stop with the parent running and
    // the counter even. Neither participant spins if the peer is late.
    mov r13d, [rip + limit]
    mov edi, 0x310f00
    lea rsi, [rip + stack_top]
    lea rdx, [rip + child_tid]
    mov r10, rdx
    mov eax, 56
    syscall
    test rax, rax
    js fail
    setz r12b
    movzx r12d, r12b
    lea rdi, [rip + turn]
    xor r10d, r10d
wait_turn:
    mov edx, [rdi]
    cmp edx, r12d
    je mine
    ja fail
    mov esi, 128
    mov eax, 202
    syscall
    test rax, rax
    je wait_turn
    cmp rax, -11
    jne fail
    jmp wait_turn
mine:
    cmp r12d, 2
    jne check_end
    begin
check_end:
    cmp r12d, r13d
    jne post
    record
post:
    lea edx, [r12 + 1]
    mov [rdi], edx
    mov esi, 129
    mov edx, 1
    mov eax, 202
    syscall
    cmp rax, 1
    ja fail
    add r12d, 2
    lea eax, [r13 + 2]
    cmp r12d, eax
    jb wait_turn
    je join
    xor edi, edi
    mov eax, 60
    syscall
    ud2
join:
    lea rdi, [rip + child_tid]
    mov edx, [rdi]
    test edx, edx
    je done
    xor esi, esi
    mov eax, 202
    syscall
    test rax, rax
    je join
    cmp rax, -11
    je join
    jmp fail
done:
    lea eax, [r13 + 2]
    cmp [rip + turn], eax
    jne fail
    mov edi, 1
    lea rsi, [rip + samples]
    mov edx, 360
    mov eax, 1
    syscall
    cmp rax, 360
    jne fail
    xor edi, edi
    jmp finish

deny:
    mov rdi, r14
    mov esi, 4096
    mov byte ptr [rdi], 0xc3
    cmp ebx, 1
    jne unmap
    mov edx, 1
    mov eax, 10
    syscall
    test eax, eax
    jne fail
    mov byte ptr [rdi], 0
    jmp fail
unmap:
    cmp ebx, 2
    jne alias
    mov eax, 11
    syscall
    test eax, eax
    jne fail
    mov eax, [rdi]
    jmp fail
alias:
    cmp ebx, 3
    jne noexec
    mov eax, [0x400000]
    jmp fail
noexec:
    cmp ebx, 4
    jne fail
    call rdi
fail:
    mov edi, 99
finish:
    mov eax, 231
    syscall
    ud2
.data
    .ascii "M4memory"
scenario:
    .long 0
limit:
    .long 66
.bss
.balign 16
turn:
    .zero 4
child_tid:
    .zero 4
samples:
    .zero 360
    .zero 4096
stack_top:
