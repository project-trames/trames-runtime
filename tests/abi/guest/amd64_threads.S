// SPDX-License-Identifier: GPL-3.0-or-later
// Freestanding Linux LP64. Run the same ELF natively, on KVM and on WHPX.
// The launcher patches the same waves/rounds/mode record as arm_threads.S.
.intel_syntax noprefix
.global _start

// No polling. A changed value during admission is a successful recheck.
wait_for:
    mov r9d, esi
1:
    mov edx, [rdi]
    cmp edx, r9d
    je 2f
    xor esi, esi
    xor r10d, r10d
    mov eax, 202
    syscall
    test eax, eax
    jz 1b
    cmp eax, -11
    je 1b
    jmp fail
2:
    ret
wake_all:
    mov esi, 1
    mov edx, 0x7fffffff
    mov eax, 202
    syscall
    test eax, eax
    js fail
    ret

_start:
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
    mov byte ptr [rip+has_avx], 1
0:
    mov r14d, [rip+mode]
    mov r15d, [rip+waves]
    mov r13d, 15
    test r14d, r14d
    jz wave
    cmp r14d, 8
    je wave
    cmp r14d, 17
    je timeout
    mov r13d, 1
wave:
    mov dword ptr [rip+ready], 0
    mov dword ptr [rip+go], 0
    test r14d, r14d
    jz spawn
    cmp r14d, 8
    je spawn
    // Map a fresh page at a stable VA. The peer populates its translation.
    mov edi, 0x6000000
    mov esi, 4096
    mov edx, 3
    mov r10d, 0x32
    mov r8, -1
    xor r9d, r9d
    mov eax, 9
    syscall
    cmp rax, rdi
    jne fail
spawn:
    mov r12d, 1
1:
    lea r10, [rip+tids]
    lea r10, [r10+r12*4]
    mov dword ptr [r10], 1
    lea rsi, [rip+stacks]
    mov eax, r12d
    shl eax, 14
    add rsi, rax
    mov edi, 0x250f00   // VM, FS, FILES, SIGHAND, THREAD, SYSVSEM, CHILD_CLEARTID
    xor edx, edx
    xor r8d, r8d
    mov eax, 56
    syscall
    test rax, rax
    js fail
    jz worker
    inc r12d
    cmp r12d, r13d
    jbe 1b
    xor r12d, r12d
    lea rdi, [rip+ready]
    mov esi, r13d
    call wait_for
    test r14d, r14d
    jz release
    cmp r14d, 8
    je release
    mov edi, 0x6000000
    mov esi, 4096
    cmp dword ptr [rdi], 23
    jne fail
    cmp r14d, 4
    je remap
    cmp r14d, 7
    je unmap
    xor edx, edx
    cmp r14d, 5
    sete dl
    mov eax, 10
    jmp change
unmap:
    mov eax, 11
    jmp change
remap:
    mov edx, 3
    mov r10d, 0x32
    mov r8, -1
    xor r9d, r9d
    mov eax, 9
change:
    syscall
    test rax, rax
    js fail
release:
    lea rdi, [rip+go]
    mov dword ptr [rdi], 1
    call wake_all
    test r14d, r14d
    jz participate
    cmp r14d, 8
    jne join
    jmp participate

worker:
    test r14d, r14d
    jz announce
    cmp r14d, 8
    je announce
    mov dword ptr [0x6000000], 23
announce:
    lea rdi, [rip+ready]
    lock inc dword ptr [rdi]
    call wake_all
    lea rdi, [rip+go]
    mov esi, 1
    call wait_for
    test r14d, r14d
    jz participate
    cmp r14d, 8
    je participate
    cmp r14d, 4
    je zero
    mov dword ptr [0x6000000], 99
    jmp fail
zero:
    cmp dword ptr [0x6000000], 0
    jne fail
    jmp leave

participate:
    // Independent user FS/GS values and full XMM bank on every thread.
    lea rbx, [rip+tls]
    mov eax, r12d
    shl eax, 6
    add rbx, rax
    mov [rbx], r12d
    mov eax, r12d
    not eax
    mov [rbx+8], eax
    mov edi, 0x1002
    mov rsi, rbx
    mov eax, 158
    syscall
    test rax, rax
    jne fail
    mov edi, 0x1001
    lea rsi, [rbx+8]
    mov eax, 158
    syscall
    test rax, rax
    jne fail
    fild dword ptr [rbx]
    .irp n,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15
        lea eax, [r12+0x100+\n*16]
        movd xmm\n, eax
        pshufd xmm\n, xmm\n, 0
    .endr
    cmp byte ptr [rip+has_avx], 0
    je 4f
    .irp n,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15
        lea eax, [r12+0x500+\n*16]
        mov [rbx+16], eax
        mov [rbx+20], eax
        mov [rbx+24], eax
        mov [rbx+28], eax
        vinsertf128 ymm\n, ymm\n, [rbx+16], 1
    .endr
4:
    mov ebp, [rip+rounds]
1:
    mov eax, 24
    syscall
    test eax, eax
    jne fail
    cmp r14d, 8
    jne 3f
    mov ecx, 12000000
2:
    dec ecx
    jnz 2b
3:
    cmp dword ptr fs:[0], r12d
    jne fail
    mov eax, dword ptr gs:[0]
    not eax
    cmp eax, r12d
    jne fail
    cmp byte ptr [rip+has_avx], 0
    je 5f
    .irp n,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15
        vmovdqu [rbx+16], ymm\n
        lea eax, [r12+0x100+\n*16]
        .irp j,0,4,8,12
            cmp [rbx+16+\j], eax
            jne fail
        .endr
        lea eax, [r12+0x500+\n*16]
        .irp j,16,20,24,28
            cmp [rbx+16+\j], eax
            jne fail
        .endr
    .endr
    jmp 6f
5:
    .irp n,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15
        lea eax, [r12+0x100+\n*16]
        movdqu [rbx+16], xmm\n
        .irp j,0,4,8,12
            cmp [rbx+16+\j], eax
            jne fail
        .endr
    .endr
6:
    dec ebp
    jnz 1b
    cmp byte ptr [rip+has_avx], 0
    je 7f
    vzeroupper
7:
    fistp dword ptr [rbx+32]
    cmp [rbx+32], r12d
    jne fail
leave:
    test r12d, r12d
    je join
    xor edi, edi
    mov eax, 60
    syscall
    ud2
join:
    lea rdi, [rip+tids]
    mov ebx, r13d
1:
    add rdi, 4
    xor esi, esi
    call wait_for
    dec ebx
    jnz 1b
    dec r15d
    jnz wave
    jmp success
timeout:
    lea rdi, [rip+ready]
    xor esi, esi
    xor edx, edx
    lea r10, [rip+delay]
    mov eax, 202
    syscall
    cmp eax, -110
    jne fail
    dec r15d
    jnz timeout
success:
    mov edi, 37
    jmp done
fail:
    mov edi, 99
done:
    mov eax, 231
    syscall
    ud2
.data
.ascii "M5thread"
waves: .long 1
rounds: .long 4
mode: .long 0
.balign 8
delay: .quad 0, 1000000
.bss
ready: .zero 4
go: .zero 4
has_avx: .zero 4
tids: .zero 64
.balign 64
tls: .zero 1024
stacks: .zero 15*16384
