// SPDX-License-Identifier: GPL-3.0-or-later
// Static, freestanding Linux amd64 caller. The result is checked twice:
// here at CPL3 and by the kernel's test completion hook.
.intel_syntax noprefix
.global _start
_start:
    fxsave64 [rsp - 1024]
    cmp word ptr [rsp - 1024], 0x37f
    jne fail
    cmp dword ptr [rsp - 1024 + 24], 0x1f80
    jne fail
    lea rdi, [rsp - 1024 + 160]
    xor eax, eax
    mov ecx, 32
    repe scasq
    jne fail
    mov ax, cs
    and eax, 3
    cmp eax, 3
    jne fail
    mov eax, 186
    syscall
    mov fs:[0], rax
    cmp eax, 1
    jne fail
    cmp qword ptr [rsp], 1
    jne fail
    mov rax, [rsp + 8]
    cmp dword ptr [rax], 0x696e692f
    jne fail
    cmp word ptr [rax + 4], 0x74
    jne fail
    cmp qword ptr [rsp + 40], 0x180040
    jne fail
    cmp qword ptr [rsp + 56], 56
    jne fail
    cmp qword ptr [rsp + 72], 2
    jne fail
    cmp qword ptr [rsp + 88], 4096
    jne fail
    lea rax, [rip + _start]
    cmp [rsp + 104], rax
    jne fail
    cmp qword ptr [rip + initialized], 0x1234
    jne fail
    cmp qword ptr [rip + zeroed], 0
    jne fail
    cmp qword ptr [rip + zeroed + 8184], 0
    jne fail
    mov qword ptr [rip + zeroed], 1
    call timings
    // The scratch word, TID addresses and futexes now belong to an
    // ordinary private mapping. First read and first store fault separately.
    mov edi, 0x200000
    mov esi, 4096
    mov edx, 3
    mov r10d, 0x100022
    mov r8, -1
    xor r9d, r9d
    mov eax, 9
    syscall
    cmp rax, rdi
    jne fail
    cmp qword ptr [rdi], 0
    jne fail
    // Invalid flags and invalid TLS cannot publish a task or consume a TID.
    mov edi, 0x200028
    mov dword ptr [rdi], 1
    mov eax, 218
    syscall
    cmp rax, 1
    jne fail
    mov edi, 0x10000
    mov esi, 0x1d0000
    xor edx, edx
    xor r10d, r10d
    mov r8, -1
    mov eax, 56
    syscall
    cmp rax, -22
    jne fail
    mov edi, 0x90f00
    mov eax, 56
    syscall
    cmp rax, -1
    jne fail
    mov edi, 0x1390f00
    mov edx, 0x200020
    mov r10d, 0x200024
    mov r8d, 0x1c0000
    mov r12d, 0x5a5a
    movq xmm13, r12
#if USER_AVX
    vinsertf128 ymm13, ymm13, xmm13, 1
#endif
    mov eax, 56
    syscall
    test rax, rax
    jz child
    cmp eax, 2
    jne fail
    cmp dword ptr [rdx], 2
    jne fail
    pxor xmm13, xmm13
    // The only peer slot is occupied. This rejected call must not replace it.
    mov eax, 56
    syscall
    cmp rax, -11
    jne fail
    jmp active
child:
    cmp dword ptr [r10], 2
    jne fail
    cmp rsp, rsi
    jne fail
    cmp r12d, 0x5a5a
    jne fail
#if USER_AVX
    vextractf128 xmm12, ymm13, 1
    movq rax, xmm12
    cmp rax, r12
    jne fail
#endif
    movq rax, xmm13
    cmp rax, r12
    jne fail
    cmp qword ptr fs:[0], 0
    jne fail
    mov eax, 186
    syscall
    cmp eax, 2
    jne fail
    mov fs:[0], rax
active:
    mov rbp, rsp
    mov rbx, 0x123456789abcdef0
    fninit
    cmp qword ptr fs:[0], 2
    je second
    cmp qword ptr fs:[0], 1
    jne fail
    cmp rsp, 0x1eff00
    jne fail
    fld1
    fldcw [rip + cw]
    ldmxcsr [rip + user_mxcsr]
    jmp seed
second:
    cmp rsp, 0x1d0000
    jne fail
    not rbx
    fldpi
    fldcw [rip + cw2]
    ldmxcsr [rip + mxcsr2]
seed:
    .irp n,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15
        movq xmm\n, rbx
#if USER_AVX
        vinsertf128 ymm\n, ymm\n, xmm\n, 1
        vextractf128 [rsp - 1536 + 16*\n], ymm\n, 1
#endif
        pinsrw xmm\n, ebx, 7
        inc rbx
    .endr
    sub rbx, 16
    fxsave64 [rsp - 1024]
    mov r8, 8
    mov r9, 9
    mov r10, 10
    mov r13, 13
    mov r14, 14
    mov r15, 15
    mov edi, 16
    mov esi, 17
    mov edx, 18
    // Deliberately unusable user stack and set DF. No user-stack access
    // may precede the switch, and Rust must always enter with DF cleared.
    mov rsp, 0xdead0000
    std
    stc
    mov eax, 39
    syscall
after_pid:
    jnc fail
    cmp rax, 1
    jne fail
    lea rax, [rip + after_pid]
    cmp rcx, rax
    jne fail
    mov eax, 0xdead0000
    cmp rsp, rax
    jne fail
    mov rsp, rbp
    pushfq
    pop rax
    test eax, 0x400
    jz fail
    cld
    and r11d, 0x401
    cmp r11d, 0x401
    jne fail
    mov eax, 186
    syscall
    cmp rax, fs:[0]
    jne fail
    mov eax, -1
    syscall
    cmp rax, -38
    jne fail
    cmp qword ptr fs:[0], 1
    jne peer
    xor eax, eax
    cmp [0x200000], rax
    jne fail
    mov [0x200000], rbx
    mov r12, 0
    jmp handoff
peer:
    mov r12, 1
handoff:
    cmp [0x200008], r12
    jne fail
    inc qword ptr [0x200008]
    mov eax, 24
    syscall
    test rax, rax
    jne fail
    mov eax, 186
    syscall
    cmp rax, fs:[0]
    jne fail
    add r12, 2
    cmp r12, 64
    jb handoff
    cmp qword ptr [0x200008], 64
    jne fail
    mov rax, 0x123456789abcdef0
    cmp [0x200000], rax
    jne fail
    cmp r8, 8
    jne fail
    cmp r9, 9
    jne fail
    cmp r10, 10
    jne fail
    cmp r13, 13
    jne fail
    cmp r14, 14
    jne fail
    cmp r15, 15
    jne fail
    cmp rdi, 16
    jne fail
    cmp rsi, 17
    jne fail
    cmp rdx, 18
    jne fail
    // Thread 1 does not yield, make another syscall or touch an absent
    // page while computing. Only the virtual timer can make thread 2 run.
    cmp qword ptr fs:[0], 1
    jne signal_peer
    mov eax, 0x7fff0001
    syscall
    test eax, eax
    jne fail
    mov eax, 0x40000000
    mov ecx, 0x23456789
    mov r11d, 0x6543210
compute:
    cmp dword ptr [0x200018], 1
    je resumed
    dec eax
    jnz compute
    jmp fail
resumed:
    cmp ecx, 0x23456789
    jne fail
    cmp r11d, 0x6543210
    jne fail
    cmp qword ptr fs:[0], 1
    jne fail
    mov eax, 0x7fff0002
    syscall
    cmp rax, 0x1234
    jne fail
    cmp dword ptr [0x20001c], 1
    jne fail
    lea rdi, [rip + compute]
    lea rsi, [rip + resumed]
    mov eax, 0x7fff0003
    syscall
    mov [0x190ff8], rax
    jmp wait_test
signal_peer:
    mov dword ptr [0x200018], 1
    mov eax, 24
    syscall
    mov dword ptr [0x20001c], 1
    mov eax, 24
    syscall
wait_test:
    // Thread 1 obtains an early offer and yields. A normal dup in thread
    // 2 must sleep behind the reservation until thread 1 resumes.
    mov edi, 1
    cmp qword ptr fs:[0], 1
    jne second_dup
    mov eax, 0x7fff0004
    syscall
    cmp rax, 3
    jne fail
    jmp dup_done
second_dup:
    mov eax, 32
    syscall
    cmp rax, 4
    jne fail
dup_done:
    mov edi, 0x200010
    xor r10d, r10d
    cmp qword ptr fs:[0], 1
    jne wake
    // A mismatched word must never publish a waiter.
    mov esi, 128
    mov edx, 1
    mov eax, 202
    syscall
    cmp rax, -11
    jne fail
    xor edx, edx
    mov eax, 202
    syscall
    test rax, rax
    jne fail
    cmp dword ptr [rdi], 1
    jne fail
    cmp qword ptr fs:[0], 1
    jne fail
    // Join on CLONE_CHILD_CLEARTID. The shared key must differ from
    // the private key even though both threads use the same virtual word.
    mov edi, 0x200024
    xor esi, esi
    mov edx, 2
    mov eax, 202
    syscall
    test rax, rax
    jne fail
    cmp dword ptr [rdi], 0
    jne fail
    cmp dword ptr [0x200028], 1
    jne fail
    jmp verify
wake:
    // Yield while the peer is asleep. Only an exact wake may resume it.
    mov eax, 24
    syscall
    test rax, rax
    jne fail
    mov esi, 129
    mov edx, 1
    add edi, 4
    mov eax, 202
    syscall
    test rax, rax
    jne fail
    sub edi, 4
    mov dword ptr [rdi], 1
    mov eax, 202
    syscall
    cmp rax, 1
    jne fail
    mov eax, 202
    syscall
    test rax, rax
    jne fail
    mov eax, 24
    syscall
    cmp qword ptr fs:[0], 2
    jne fail
    mov edi, 0x200024
    mov esi, 129
    mov edx, 1
    mov eax, 202
    syscall
    test rax, rax
    jne fail
    cmp dword ptr [rdi], 2
    jne fail
verify:
#if USER_AVX
    .irp n,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15
        vextractf128 [rsp - 1280 + 16*\n], ymm\n, 1
    .endr
    lea rsi, [rsp - 1536]
    lea rdi, [rsp - 1280]
    mov ecx, 32
    repe cmpsq
    jne fail
#endif
    // Compare defined baseline state through XMM15. Both areas began
    // zero-filled. PUSHFQ only used the tail outside the compared region.
    fxsave64 [rsp - 512]
    lea rsi, [rsp - 1024]
    lea rdi, [rsp - 512]
    mov ecx, 52
    repe cmpsq
    jne fail
    mov rax, 0x123456789abcdef0
    cmp qword ptr fs:[0], 1
    je check
    not rax
check:
    cmp rax, rbx
    jne fail
    cmp rsp, rbp
    jne fail
    xor edi, edi
    jmp finish
fail:
    mov edi, 1
finish:
    mov eax, 60
    syscall
    ud2
.balign 4
user_mxcsr:
    .long 0x5f80
cw:
    .short 0x077f
.balign 4
mxcsr2:
    .long 0x3f80
cw2:
    .short 0x0b7f

// Each column has the same loop and result check. The first row warms up.
// Record all ticks in a dedicated user page without calling the host.
.macro stamp
    lfence
    rdtsc
    lfence
    shl rdx, 32
    or rax, rdx
.endm
.macro batch nr, result
    mov r14d, 4096
    stamp
    mov r15, rax
2:
    mov eax, \nr
.if \nr != 1
    syscall
.endif
    cmp eax, \result
    jne fail
    dec r14d
    jnz 2b
    stamp
    sub rax, r15
    mov [rdi], rax
    add rdi, 8
.endm
timings:
    mov edi, 0x190010
    mov r13d, 101
    stamp
    mov [0x190000], rax
3:
    batch 1, 1
    batch 0x7fff0000, 0x7fff0000
    batch 186, 1
    dec r13d
    jnz 3b
    stamp
    mov [0x190008], rax
    ret
.data
initialized:
    .quad 0x1234
.bss
zeroed:
    .zero 8192
