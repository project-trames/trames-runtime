// SPDX-License-Identifier: GPL-3.0-or-later
// Linux thread pair. The parent fills the permanent pool, the child
// dirties the loan and retains the last translation across a partial trim.
.intel_syntax noprefix
.global _start
.text
_start:
    mov eax, 9
    xor edi, edi
    mov esi, 512*4096
    mov edx, 3
    mov r10d, 0x22
    mov r8, -1
    xor r9d, r9d
    syscall
    test rax, rax
    js fail
    mov r12, rax
    lea r13, [rax + 448*4096]
    mov r15d, [rip + pages]
    shl r15, 12
    lea r15, [r13 + r15 - 4096]
    mov r14d, 1
    mov eax, 56
    mov edi, 0x13d0f00
    lea rsi, [rip + stack_top]
    lea rdx, [rip + tid]
    mov r10, rdx
    mov r8, rdx
    syscall
    test rax, rax
    js fail
    jz child
parent:
    mov rdi, r12
fill:
    cmp qword ptr [rdi], 0
    jne fail
    mov [rdi], r14
    add rdi, 4096
    cmp rdi, r13
    jb fill
    cmp dword ptr [rip + trigger], 0
    jne peer_first
    // An inaccessible output span reports EFAULT on a rejected grant.
    mov edi, 1
    mov rsi, r13
    mov eax, 228
    syscall
    cmp rax, -14
    je denied
    test rax, rax
    jne fail
    cmp qword ptr [r13 + 16], 0
    jne fail
    mov [r13], r14
    mov [rip + start], r14d
1:
    cmp [rip + ready], r14d
    jne 1b
    mov rdi, r12
    mov rsi, r15
    sub rsi, r12
    mov edx, 4
    mov eax, 28
    syscall
    test rax, rax
    jne fail
    mov [rip + trimmed], r14d
1:
    cmp [rip + observed], r14d
    jne 1b
    // PROT_NONE still owns its frame. Only MADV_DONTNEED frees it.
    mov rdi, r15
    mov esi, 4096
    xor edx, edx
    mov eax, 10
    syscall
    test rax, rax
    jne fail
    mov edx, 3
    mov eax, 10
    syscall
    test rax, rax
    jne fail
    cmp [r15], r14
    jne fail
    mov edx, 4
    mov eax, 28
    syscall
    test rax, rax
    jne fail
    inc r14d
    cmp r14d, [rip + rounds]
    jbe parent
    mov [rip + start], r14d
1:
    cmp dword ptr [rip + tid], 0
    jne 1b
    jmp report
peer_first:
    mov [rip + start], r14d
1:
    cmp dword ptr [rip + tid], 0
    jne 1b
    cmp [rip + observed], r14d
    jne fail
    mov rdi, r12
    mov esi, 512*4096
    mov edx, 4
    mov eax, 28
    syscall
    test rax, rax
    jne fail
    jmp report
denied:
    cmp r14d, 2
    ja fail
    mov eax, 228
    syscall
    cmp rax, -14
    jne fail
report:
    mov eax, 1
    mov edi, 1
    lea rsi, [rip + observed]
    mov edx, 4
    syscall
    cmp rax, 4
    jne fail
    xor edi, edi
    jmp finish
child:
    cmp [rip + start], r14d
    jne child
    cmp r14d, [rip + rounds]
    ja leave
    cmp dword ptr [rip + trigger], 0
    jne grow
    lea rdi, [r13 + 4096]
    cmp rdi, r15
    ja filled
1:
    // First store faults locally. Detect any unzeroed provider bytes.
    lock add [rdi], r14
    cmp [rdi], r14
    jne fail
    cmp qword ptr [rdi + 4088], 0
    jne fail
    add rdi, 4096
    cmp rdi, r15
    jbe 1b
filled:
    mov [rip + ready], r14d
1:
    cmp [r15], r14
    jne fail
    cmp [rip + trimmed], r14d
    jne 1b
    cmp [r15], r14
    jne fail
    mov [rip + observed], r14d
    inc r14d
    jmp child
grow:
    cmp dword ptr [rip + trigger], 1
    jne clock
    lock add [r13], r14
    cmp [r13], r14
    jne fail
    jmp grown
clock:
    // The entire timespec must be admitted before copying the first byte.
    lea rsi, [r13 - 8]
    mov edi, 1
    mov eax, 228
    syscall
    test rax, rax
    jne fail
    cmp qword ptr [r13], 1000000000
    jae fail
grown:
    cmp qword ptr [r13 + 8], 0
    jne fail
    mov [rip + observed], r14d
leave:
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
.ascii "M5extent"
rounds: .long 16
trigger: .long 0
pages: .long 64
tid: .long 0
start: .long 0
ready: .long 0
trimmed: .long 0
observed: .long 0
.bss
.balign 16
.zero 4096
stack_top:
