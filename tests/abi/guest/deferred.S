// SPDX-License-Identifier: GPL-3.0-or-later
// The boot thread polls until the child returns from dup. The child
// requires a reply before making another syscall. Only the deferred timer
// during dup can give the boot thread its execution slot back.
.intel_syntax noprefix
.global _start
.text
_start:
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
await_dup:
    cmp dword ptr [rip + ready], 1
    jne await_dup
    mov dword ptr [rip + reply], 1
join:
    cmp dword ptr [rip + tid], 0
    jne join
    cmp dword ptr [rip + done], 1
    jne fail
    xor edi, edi
    jmp finish
child:
    mov r12d, dword ptr fs:[0]
    movq xmm14, r12
#if USER_AVX
    vinsertf128 ymm14, ymm14, xmm14, 1
#endif
    mov eax, 32
    mov edi, 1
    syscall
    cmp rax, 3
    jb fail
    test rax, rax
    js fail
    mov dword ptr [rip + ready], 1
await_reply:
    cmp dword ptr [rip + reply], 1
    jne await_reply
    movq rax, xmm14
    cmp rax, r12
    jne fail
#if USER_AVX
    vextractf128 xmm0, ymm14, 1
    movq rax, xmm0
    cmp rax, r12
    jne fail
#endif
    mov eax, 186
    syscall
    cmp eax, r12d
    jne fail
    cmp eax, dword ptr fs:[0]
    jne fail
    mov dword ptr [rip + done], 1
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
tid: .long 0
ready: .long 0
reply: .long 0
done: .long 0
.bss
.balign 16
.zero 4096
stack_top:
