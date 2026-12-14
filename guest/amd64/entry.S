// SPDX-License-Identifier: GPL-3.0-or-later
// One resident stack with an unmapped guard. No interrupt sources yet.
.section .text.boot,"ax"
.global _start
_start:
    cli
    cld
    lea rax, [rip + tss]
    mov [rip + tss_descriptor + 2], ax
    shr rax, 16
    mov [rip + tss_descriptor + 4], al
    mov [rip + tss_descriptor + 7], ah
    lgdt [rip + gdtr]
    mov ax, 40
    ltr ax
    lea rax, [rip + page_entry]
    mov [rip + idt + 14*16], ax
    shr rax, 16
    mov [rip + idt + 14*16 + 6], ax
    lidt [rip + idtr]

    // STAR kernel CS=8, user data/code=27/35. Return via IRETQ.
    mov ecx, 0xc0000081
    xor eax, eax
    mov edx, 0x00100008
    wrmsr
    mov ecx, 0xc0000082
    lea rax, [rip + syscall_entry]
    xor edx, edx
    wrmsr
    mov ecx, 0xc0000084
    mov eax, 0x47700  // clear TF, IF, DF, IOPL, NT and AC for Rust
    wrmsr
    mov ecx, 0xc0000102
    lea rax, [rip + cpu]
    wrmsr
    mov ecx, 0xc0000100
    mov eax, 0x1e0000
    wrmsr
    mov ax, 27
    mov ds, ax
    mov es, ax
    push 27
    push 0x1f0000
    push 0x202
    push 35
    push 0x180000
    iretq

.macro save
    push rax
    push rbx
    push rcx
    push rdx
    push rsi
    push rdi
    push rbp
    push r8
    push r9
    push r10
    push r11
    push r12
    push r13
    push r14
    push r15
.endm
.macro restore
    pop r15
    pop r14
    pop r13
    pop r12
    pop r11
    pop r10
    pop r9
    pop r8
    pop rbp
    pop rdi
    pop rsi
    pop rdx
    pop rcx
    pop rbx
    pop rax
.endm

// Use a fresh, aligned area per entry. A fault inside a syscall must
// preserve the interrupted kernel's vectors as well as the outer user image.
.macro enter_fp
.if kernel_simd
    sub rsp, 512
    fxsave64 [rsp]
    fninit
    ldmxcsr [rip + default_mxcsr]
    pxor xmm0, xmm0
    pxor xmm15, xmm15
.endif
.endm
.macro leave_fp
.if kernel_simd
    fxrstor64 [rsp]
    add rsp, 512
.endif
.endm

syscall_entry:
    swapgs
    mov gs:[8], rsp
    mov rsp, gs:[0]
    push 27
    push qword ptr gs:[8]
    push r11
    push 35
    push rcx
    save
    mov rdi, rsp
    enter_fp
    // The null probe pays the same entry and FP policy, with no Rust call.
    cmp dword ptr [rdi + 14*8], 0x7fff0000
    je 1f
    call dispatch
    test eax, eax
    jz 1f
    mov edi, eax
    mov rsi, rsp
.if kernel_simd
    add rsi, 512
    mov rdx, rsp
.else
    xor edx, edx
.endif
    call switch_task
1:
.if lose_xmm14
    // Only the explicitly broken test image corrupts the saved user lane.
    mov qword ptr [rsp + 160 + 14*16], 0
.endif
    leave_fp
    restore
    swapgs
    iretq

page_entry:
    // Hardware aligns RSP and pushes SS:RSP, flags, CS:RIP and error.
    // This handler never accesses GS (including faults from CPL0).
    cld
    save
    mov rdi, cr2
    mov rsi, [rsp + 15*8]
    sub rsp, 8
    enter_fp
    call page_fault
    leave_fp
    add rsp, 8
    restore
    add rsp, 8
    iretq

.if !kernel_simd
.global switch_fp
switch_fp:
    fxsave64 [rdi]
    fxrstor64 [rsi]
    ret
.endif

.section .data,"aw"
.balign 16
default_mxcsr:
    .long 0x1f80
.balign 16
cpu:
    .quad 0x100000, 0
gdt:
    .quad 0, 0x00af9b000000ffff, 0x00cf93000000ffff
    .quad 0x00cff3000000ffff, 0x00affb000000ffff
tss_descriptor:
    .quad 0x0000890000000067, 0
gdtr:
    .short 55
    .quad gdt
tss:
    .long 0
    .quad 0x100000
    .zero 90
    .short 104
.balign 16
idt:
    .zero 14*16
    .short 0, 8, 0x8e00, 0
    .quad 0
idtr:
    .short 15*16-1
    .quad idt
