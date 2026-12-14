// SPDX-License-Identifier: GPL-3.0-or-later
// Standalone Linux amd64 binary. No probe calls, custom ports, memory
// addresses supplied by the runner, or dependencies on a particular PID.
.intel_syntax noprefix
.global _start
_start:
    cmp qword ptr [rsp], 1
    jne fail
    mov eax, 39
    syscall
    test eax, eax
    jle fail
    mov r12d, eax
    mov eax, 186
    syscall
    cmp eax, r12d
    jne fail
    // User stack rendezvous, then join on a separate BSS word. Native
    // Linux may schedule the child first, or before the parent parks.
    sub rsp, 16
    mov rbp, rsp
    mov dword ptr [rbp], 0
    xor r10d, r10d
    mov esi, 128
    xor edx, edx
    mov edi, 0x10000
    mov eax, 202
    syscall
    cmp rax, -14
    jne fail
    lea rdi, [rbp + 1]
    mov eax, 202
    syscall
    cmp rax, -22
    jne fail
    lea rdi, [rip + readonly]
    mov eax, 202
    syscall
    cmp rax, -11
    jne fail

    // CLONE_VM | FS | FILES | SIGHAND | THREAD | PARENT_SETTID |
    // CHILD_CLEARTID. No dependency on a particular kernel-assigned TID.
    mov edi, 0x310f00
    lea rsi, [rip + stack_top]
    lea rdx, [rip + child_tid]
    mov dword ptr [rdx], -1
    mov r10, rdx
    mov eax, 56
    syscall
    test rax, rax
    js fail
    jz child
    mov r13d, eax
    xor r10d, r10d
wait_flag:
    cmp dword ptr [rbp], 1
    je join
    mov rdi, rbp
    mov esi, 128
    xor edx, edx
    mov eax, 202
    syscall
    test rax, rax
    je wait_flag
    cmp rax, -11
    je wait_flag
    jmp fail
join:
    lea rdi, [rip + child_tid]
    mov edx, [rdi]
    test edx, edx
    je joined
    cmp edx, r13d
    jne fail
    xor esi, esi
    mov eax, 202
    syscall
    test rax, rax
    je join
    cmp rax, -11
    je join
    jmp fail
joined:
    add rsp, 16
    mov eax, 32
    mov edi, 1
    syscall
    test eax, eax
    js fail
    mov r12d, eax
    mov eax, 3
    syscall
    test eax, eax
    jne fail
    mov eax, 1
    lea rsi, [rip + message]
    mov edx, 7
    syscall
    cmp rax, -9
    jne fail
    mov edi, r12d
    mov esi, 0x10000
    mov eax, 1
    syscall
    cmp rax, -14
    jne fail
    mov eax, 1
    lea rsi, [rip + message]
    syscall
    cmp eax, 7
    jne fail
    mov eax, 1
    lea rsi, [rip + suffix]
    mov edx, 5
    syscall
    cmp eax, 5
    jne fail
    mov eax, 3
    syscall
    test eax, eax
    jne fail
    mov edi, 37
    jmp done
child:
    mov dword ptr [rbp], 1
    mov rdi, rbp
    mov esi, 129
    mov edx, 1
    mov eax, 202
    syscall
    cmp rax, 1
    ja fail
    mov eax, 24
    syscall
    xor edi, edi
    mov eax, 60
    syscall
    ud2
fail:
    mov edi, 99
done:
    mov eax, 231
    syscall
    ud2
.balign 4
readonly:
    .long 1
message:
    .ascii "Trames "
.data
suffix:
    .ascii "init\n"
.bss
.balign 16
child_tid:
    .zero 16
    .zero 4096
stack_top:
