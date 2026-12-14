// SPDX-License-Identifier: GPL-3.0-or-later
// Linux thread pair with a permanent 1 MiB base. The reader retains just
// the first page of every other 256 KiB range while the rest is discarded.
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
    lea r13, [rax + 256*4096]
1:
    mov qword ptr [rax], -1
    add rax, 4096
    cmp rax, r13
    jb 1b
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
    mov r12, r13
extent:
    mov edi, 1
    mov rsi, r12
    mov eax, 228
    syscall
    cmp rax, -14
    je refused
    test rax, rax
    jne fail
    lea r15, [r12 + 64*4096]
1:
    // Check zeroing after both provider re-grant and local cache reuse.
    mov rax, r14
    xchg rax, [r12 + 4088]
    test rax, rax
    jne fail
    add r12, 4096
    cmp r12, r15
    jb 1b
    lea rax, [r13 + 256*4096]
    cmp r12, rax
    jb extent
    mov [rip + start], r14d
1:
    cmp [rip + ready], r14d
    jne 1b
    lea rdi, [r13 + 4096]
    mov esi, 127*4096
    call discard
    lea rdi, [r13 + 129*4096]
    mov esi, 127*4096
    call discard
    cmp dword ptr [rip + hold], 1
    jne check
    // Leave two live frames pinned past the provider deadline. The boot
    // CPU can halt while the reader runs and the earlier timer expires.
    mov eax, 35
    lea rdi, [rip + duration]
    xor esi, esi
    syscall
    test rax, rax
    jne fail
check:
    mov [rip + trimmed], r14d
1:
    cmp [rip + observed], r14d
    jne 1b
    mov rdi, r13
    mov esi, 256*4096
    call discard
    cmp dword ptr [rip + hold], 2
    jb next
    ja busy
    mov eax, 35
    lea rdi, [rip + idle]
    xor esi, esi
    syscall
    test rax, rax
    jne fail
    jmp next
busy:
    // Keep the boot task runnable, with no sleep or scheduling syscall.
    call now
    lea r15, [rax + 150000000]
1:
    call now
    cmp rax, r15
    jb 1b
    // Without the external interrupt this is the first scheduling point.
    mov eax, 24
    syscall
next:
    inc r14d
    cmp r14d, [rip + rounds]
    jbe parent
    mov [rip + start], r14d
1:
    cmp dword ptr [rip + tid], 0
    jne 1b
    jmp report
refused:
    lea rax, [r13 + 128*4096]
    cmp r12, rax
    jne fail
    mov eax, 228
    syscall
    cmp rax, -14
    jne fail
    cmp [r13 + 4088], r14
    jne fail
    cmp [r13 + 64*4096 + 4088], r14
    jne fail
    mov rdi, r13
    mov esi, 128*4096
    call discard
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
now:
    mov eax, 228
    mov edi, 1
    lea rsi, [rip + clock]
    syscall
    test rax, rax
    jne fail
    imul rax, [rsi], 1000000000
    add rax, [rsi + 8]
    ret
discard:
    mov edx, 4
    mov eax, 28
    syscall
    test rax, rax
    jne fail
    ret
child:
    cmp [rip + start], r14d
    jne child
    cmp r14d, [rip + rounds]
    ja leave
    call verify
    mov [rip + ready], r14d
1:
    call verify
    cmp [rip + trimmed], r14d
    jne 1b
    call verify
    mov [rip + observed], r14d
    inc r14d
    jmp child
verify:
    cmp [r13 + 4088], r14
    jne fail
    cmp [r13 + 128*4096 + 4088], r14
    jne fail
    ret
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
.ascii "M5ranges"
rounds: .long 16
hold: .long 0
tid: .long 0
start: .long 0
ready: .long 0
trimmed: .long 0
observed: .long 0
.balign 8
duration: .quad 0, 20000000
idle: .quad 0, 150000000
clock: .quad 0, 0
.bss
.balign 16
.zero 4096
stack_top:
