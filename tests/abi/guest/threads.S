// SPDX-License-Identifier: GPL-3.0-or-later
// Static Linux program. A parent fills the thread table, releases one
// shared wait queue in two batches, then joins and reuses every child slot.
.intel_syntax noprefix
.global _start
.text
_start:
    mov eax, 9
    xor edi, edi
    mov esi, 65536
    mov edx, 3
    mov r10d, 0x22
    mov r8, -1
    xor r9d, r9d
    syscall
    test rax, rax
    js fail
    mov r13, rax
    xor r14d, r14d
wave:
    inc r14d
    mov dword ptr [rip + ready], 0
    mov dword ptr [rip + gate], 0
    cmp dword ptr [rip + mode], 4
    je setup
    cmp dword ptr [rip + mode], 2
    jb setup
    // All tasks use one absolute deadline, including the parent in mode 2.
    mov edi, 1
    lea rsi, [rip + deadline]
    mov eax, 228
    syscall
    test rax, rax
    jne fail
    add qword ptr [rsi + 8], 20000000
    cmp qword ptr [rsi + 8], 1000000000
    jb setup
    inc qword ptr [rsi]
    sub qword ptr [rsi + 8], 1000000000
setup:
    mov r15, r13
    xor r12d, r12d
spawn:
    mov dword ptr [r15], -1
    mov dword ptr [r15 + 4], 0
    mov [r15 + 8], r14d
    mov eax, 56
    mov edi, 0x1390f00
    lea rsi, [r15 + 4096]
    mov rdx, r15
    mov r10, r15
    mov r8, r15
    syscall
    test rax, rax
    jz child
    jns spawned
    // Native Linux can accept the extra thread. At capacity the boot
    // kernel must leave both TID pointers untouched and return EAGAIN.
    cmp r12d, 15
    jne fail
    cmp rax, -11
    jne fail
    cmp dword ptr [r15], -1
    jne fail
    mov dword ptr [r15], 0
    inc dword ptr [rip + full]
spawned:
    add r15, 4096
    inc r12d
    cmp r12d, 16
    jb spawn
    cmp dword ptr [rip + mode], 4
    jne broadcast
    // All sixteen slots are runnable. Each child must complete eight
    // turns, with neither a yield nor a syscall inside this exchange.
    mov dword ptr [rip + gate], 1
busy:
    cmp dword ptr [rip + gate], 121
    jne busy
    add dword ptr [rip + rest], 120
    jmp join_all
broadcast:
    mov eax, 24
    syscall
    lea rdi, [rip + ready]
check_ready:
    mov edx, [rdi]
    cmp edx, 15
    je release
    ja fail
    mov esi, 128
    call wait_word
    jmp check_ready
release:
    cmp dword ptr [rip + mode], 2
    jne check_exit
    call wait_deadline
    jmp join_all
check_exit:
    cmp dword ptr [rip + mode], 0
    jne report
    lea rdi, [rip + gate]
    mov dword ptr [rdi], 1
    mov esi, 129
    mov edx, 5
    mov eax, 202
    syscall
    cmp rax, 5
    ja fail
    add [rip + partial], eax
    mov edx, 0x7fffffff
    mov eax, 202
    syscall
    cmp rax, 15
    ja fail
    add [rip + rest], eax
join_all:
    mov rdi, r13
    xor r12d, r12d
join:
    mov edx, [rdi]
    test edx, edx
    jz joined
    xor esi, esi
    call wait_word
    jmp join
joined:
    // Each participating child published its own slot before clear_tid.
    inc r12d
    cmp r12d, 16
    je done
    cmp [rdi + 4], r12d
    jne fail
    add rdi, 4096
    jmp join
done:
    mov [rip + completed], r14d
    cmp r14d, [rip + waves]
    jb wave
report:
    mov eax, 1
    mov edi, 1
    lea rsi, [rip + completed]
    mov edx, 16
    syscall
    cmp rax, 16
    jne fail
    xor edi, edi
    jmp finish
child:
    cmp r12d, 15
    je depart
    lea rax, [r15 + 4096]
    cmp rsp, rax
    jne fail
    mov eax, 186
    syscall
    cmp eax, dword ptr fs:[0]
    jne fail
    mov ebx, eax
    movq xmm13, rax
#if USER_AVX
    vinsertf128 ymm13, ymm13, xmm13, 1
#endif
    cmp dword ptr [rip + mode], 4
    jne notify
    lea ecx, [r12 + 1]
turn:
    cmp dword ptr [rip + gate], ecx
    jne turn
    lock inc dword ptr [rip + gate]
    add ecx, 15
    cmp ecx, 120
    jbe turn
    jmp check_state
notify:
    lea rdi, [rip + ready]
    lock inc dword ptr [rdi]
    mov eax, 202
    mov esi, 129
    mov edx, 1
    syscall
    cmp rax, 1
    ja fail
    cmp dword ptr [rip + mode], 2
    jb normal
    call wait_deadline
    jmp released
normal:
    lea rdi, [rip + gate]
await_release:
    cmp dword ptr [rdi], 1
    je released
    mov esi, 128
    xor edx, edx
    call wait_word
    jmp await_release
released:
    mov eax, 24
    syscall
check_state:
    cmp ebx, dword ptr fs:[0]
    jne fail
    cmp r14d, dword ptr fs:[8]
    jne fail
    movq rax, xmm13
    cmp rax, rbx
    jne fail
#if USER_AVX
    vextractf128 xmm0, ymm13, 1
    movq rax, xmm0
    cmp rax, rbx
    jne fail
#endif
    inc r12d
    mov dword ptr fs:[4], r12d
depart:
    mov eax, 60
    xor edi, edi
    syscall
    ud2
wait_deadline:
    lea rdi, [rip + gate]
    mov esi, 137
    xor edx, edx
    lea r10, [rip + deadline]
    mov r9d, 1
    mov eax, 202
    syscall
    cmp rax, -110
    jne fail
    lock inc dword ptr [rip + rest]
    ret
wait_word:
    mov eax, 202
    xor r10d, r10d
    syscall
    test rax, rax
    jz returned
    cmp rax, -11
    jne fail
returned:
    ret
fail:
    mov edi, 99
finish:
    mov eax, 231
    syscall
    ud2
.data
.ascii "M4threads"
waves: .long 64
mode: .long 0
.balign 4
ready: .long 0
gate: .long 0
completed: .long 0
full: .long 0
partial: .long 0
rest: .long 0
.balign 8
deadline: .quad 0, 0
