// SPDX-License-Identifier: GPL-3.0-or-later
// Static Linux ELF. Both threads keep running while their shared address
// space goes through zero promotion, protection changes and frame reuse.
.intel_syntax noprefix
.global _start
.text
_start:
    mov eax, 9
    xor edi, edi
    mov esi, 0x200000
    mov edx, 3
    mov r10d, 0x22
    mov r8, -1
    xor r9d, r9d
    syscall
    test rax, rax
    js fail
    mov r12, rax
    mov r13d, [rip + pages]
    shl r13, 12
    lea r15, [r12 + r13]
    mov r14d, 1
    // Read the stack before clone so its first push must promote ZERO.
    lea rsi, [r12 + 0x200000]
    cmp qword ptr [rsi - 8], 0
    jne fail
    mov eax, 56
    mov edi, 0x13d0f00
    lea rdx, [rip + tid]
    mov r10, rdx
    mov r8, rdx
    syscall
    test rax, rax
    js fail
    jz child
    mov ebp, eax
parent:
    // Opposite ends start out as shared zero translations. Each CPU
    // promotes one while its peer may be waiting for an invalidation.
    cmp dword ptr [r12], 0
    jne fail
    cmp dword ptr [r15], 0
    jne fail
    mov [rip + start], r14d
    mov [r15], r14d
    // When the entire pool is occupied, wait until exactly one frame
    // remains and have both CPUs fault on that final virtual page.
    cmp r13, 510*4096
    jne interior
1:
    cmp [rip + last], r14d
    jne 1b
    mov [rip + race], r14d
    lock inc dword ptr [r15 - 4096]
    jmp wait_child
interior:
    lea rsi, [r12 + 4096]
1:
    cmp rsi, r15
    jae wait_child
    lock inc dword ptr [rsi]
    add rsi, 4096
    jmp 1b
wait_child:
    cmp [rip + done], r14d
    jne wait_child
    mov rsi, r12
    mov eax, 1
verify:
    cmp [rsi], eax
    jne fail
    cmp [rsi + 8], r14d
    jne fail
    cmp r13, 510*4096
    jne 2f
    lea rdx, [rsi + 8192]
    cmp rdx, r15
    jne 1f
2:
    mov eax, 2
1:
    add rsi, 4096
    cmp rsi, r15
    jb verify
    cmp [r15], r14d
    jne fail
    mov rdi, r12
    lea rsi, [r13 + 4096]
    mov edx, 1
    mov eax, 10
    cmp dword ptr [rip + deny], 2
    jne 1f
    mov eax, 11
1:
    syscall
    test rax, rax
    jne fail
    // Child keeps reading throughout the downgrade, then confirms
    // the contents under read-only permissions before we recycle.
    mov [rip + protected], r14d
1:
    cmp [rip + observed], r14d
    jne 1b
    mov edx, 3
    mov eax, 10
    syscall
    test rax, rax
    jne fail
    test r14d, 1
    jz remap
    mov edx, 4
    mov eax, 28
    syscall
    test rax, rax
    jne fail
    jmp next
remap:
    mov r10d, 0x32
    test r14d, 2
    jz replace
    mov eax, 11
    syscall
    test rax, rax
    jne fail
    mov r10d, 0x100022
replace:
    mov r8, -1
    xor r9d, r9d
    mov eax, 9
    syscall
    cmp rax, r12
    jne fail
next:
    inc r14d
    cmp r14d, [rip + rounds]
    jbe parent
    mov [rip + start], r14d
join:
    lea rdi, [rip + tid]
    mov edx, [rdi]
    test edx, edx
    je joined
    cmp edx, ebp
    jne fail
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
    mov eax, 1
    mov edi, 1
    lea rsi, [rip + observed]
    mov edx, 4
    syscall
    cmp rax, 4
    jne fail
    xor edi, edi
    mov eax, 231
    syscall
    ud2
child:
    mov eax, 186
    syscall
    cmp eax, dword ptr fs:[0]
    jne fail
    movq xmm14, r15
#if USER_AVX
    vinsertf128 ymm14, ymm14, xmm14, 1
#endif
    push r15
again:
    cmp [rip + start], r14d
    jne again
    cmp r14d, [rip + rounds]
    ja leave
    mov rsi, r12
fill:
    cmp r13, 510*4096
    jne 2f
    lea rdx, [rsi + 4096]
    cmp rdx, r15
    jne 2f
    mov [rip + last], r14d
1:
    cmp [rip + race], r14d
    jne 1b
2:
    lock inc dword ptr [rsi]
    cmp qword ptr [rsi + 8], 0
    jne fail
    mov [rsi + 8], r14d
    add rsi, 4096
    cmp rsi, r15
    jb fill
    mov [rip + done], r14d
    cmp dword ptr [rip + deny], 0
    je read_only
    // Both probes first cache a writable translation, then wait until
    // the owner's mprotect or munmap has actually returned.
1:
    cmp [rip + protected], r14d
    jne 1b
    cmp dword ptr [rip + deny], 1
    jne 2f
    mov dword ptr [r12], 77
    jmp fail
2:
    mov eax, [r12]
    jmp fail
read_only:
    cmp [r12 + 8], r14d
    jne fail
    cmp [rip + protected], r14d
    jne read_only
    cmp [r15], r14d
    jne fail
    movq rax, xmm14
    cmp rax, [rsp]
    jne fail
#if USER_AVX
    vextractf128 xmm0, ymm14, 1
    movq rax, xmm0
    cmp rax, r15
    jne fail
#endif
    mov [rip + observed], r14d
    inc r14d
    jmp again
leave:
    pop rax
    cmp rax, r15
    jne fail
    xor edi, edi
    mov eax, 60
    syscall
    ud2
fail:
    mov edi, 99
    mov eax, 231
    syscall
    ud2
.data
.ascii "M5shared"
pages: .long 64
rounds: .long 32
deny: .long 0
.bss
.balign 64
tid: .zero 4
start: .zero 4
done: .zero 4
protected: .zero 4
observed: .zero 4
last: .zero 4
race: .zero 4
