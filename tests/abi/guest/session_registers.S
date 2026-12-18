// SPDX-License-Identifier: GPL-3.0-or-later
// One Linux ELF per ABI, byte-identical between all controls. Keep a live
// lane through a short trap, voluntary sleep, preemption and sigreturn.
// 98 requires exactly the missing half. Any other mismatch returns 99.
.text
.global _start
.global after_sleep
#ifdef __x86_64__
.intel_syntax noprefix
_start:
    // Detect whether both OSXSAVE+AVX and XCR0[SSE|AVX] are active.
    xor r13d, r13d
    mov eax, 1
    cpuid
    and ecx, 0x18000000
    cmp ecx, 0x18000000
    jne 0f
    xor ecx, ecx
    xgetbv
    and eax, 6
    cmp eax, 6
    jne 0f
    mov r13d, 1
    mov byte ptr [rip+has_avx], 1
0:
    mov edi, 10
    lea rsi, [rip+action]
    xor edx, edx
    mov r10d, 8
    mov eax, 13
    syscall
    test rax, rax
    jne fail
    pcmpeqd xmm14, xmm14
    test r13d, r13d
    jz 1f
    vinsertf128 ymm14, ymm14, xmm14, 1
1:
    mov eax, 39
    syscall
    test rax, rax
    jle fail
    mov r12, rax
    lea rdi, [rip+delay]
    xor esi, esi
    mov eax, 35
    syscall
after_sleep:
    test rax, rax
    jne fail
    mov ecx, 30000000
2:
    dec ecx
    jne 2b
    mov rdi, r12
    mov esi, 10
    mov eax, 62
    syscall
    test rax, rax
    jne fail
    cmp byte ptr [rip+seen], 1
    jne fail
    test r13d, r13d
    jz check_sse
    vextractf128 xmm0, ymm14, 1
    vzeroupper
    movq rax, xmm14
    cmp rax, -1
    jne fail
    psrldq xmm14, 8
    movq rdx, xmm14
    cmp rdx, -1
    jne fail
    movq rdx, xmm0
    cmp rdx, -1
    jne fail
    psrldq xmm0, 8
    movq rax, xmm0
    xor edi, edi
    cmp rax, -1
    je exit
    mov edi, 98
    test rax, rax
    je exit
    jmp fail
check_sse:
    movq rax, xmm14
    psrldq xmm14, 8
    movq rdx, xmm14
    cmp rdx, -1
    jne fail
    xor edi, edi
    cmp rax, -1
    je exit
    mov edi, 98
    test rax, rax
    je exit
fail:
    mov edi, 99
exit:
    mov eax, 231
    syscall
    ud2
handler:
    mov byte ptr [rip+seen], 1
    cmp byte ptr [rip+has_avx], 0
    je 3f
    vpxor xmm14, xmm14, xmm14
    vzeroupper
    ret
3:
    pxor xmm14, xmm14
    ret
restorer:
    mov eax, 15
    syscall
    ud2
#else
_start:
    mov x0, #10
    adr x1, action
    mov x2, #0
    mov x3, #8
    mov x8, #134
    svc #0
    cbnz x0, fail
    movi v31.16b, #255
    mov x8, #172
    svc #0
    cmp x0, #0
    b.le fail
    mov x19, x0
    adr x0, delay
    mov x1, #0
    mov x8, #101
    svc #0
after_sleep:
    cbnz x0, fail
    movz x9, #0xc380
    movk x9, #0x1c9, lsl #16
1:
    subs x9, x9, #1
    b.ne 1b
    mov x0, x19
    mov x1, #10
    mov x8, #129
    svc #0
    cbnz x0, fail
    adr x9, seen
    ldrb w9, [x9]
    cmp w9, #1
    b.ne fail
    umov x9, v31.d[0]
    cmn x9, #1
    b.ne fail
    umov x9, v31.d[1]
    mov x0, #0
    cmn x9, #1
    b.eq exit
    mov x0, #98
    cbz x9, exit
fail:
    mov x0, #99
exit:
    mov x8, #94
    svc #0
    brk #0
handler:
    adr x9, seen
    mov w10, #1
    strb w10, [x9]
    movi v31.16b, #0
    ret
restorer:
    mov x8, #139
    svc #0
    brk #0
#endif
.data
.balign 8
action:
    .quad handler, 0x04000000, restorer, 0
delay:
    .quad 0, 20000000
seen:
    .byte 0
has_avx:
    .byte 0
