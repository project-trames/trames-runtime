// SPDX-License-Identifier: GPL-3.0-or-later
// One interrupt-masked CPU owns the TSS and syscall scratch until user return.
.section .text.boot,"ax"
.global _start
_start:
    cli
    cld
    movabs rax, offset high
    jmp rax

.macro gate n, dpl=0, ist=0
    lea rax, [rip + vector\n]
    mov [rdi + \n * 16], ax
    mov word ptr [rdi + \n * 16 + 2], 8
    mov word ptr [rdi + \n * 16 + 4], 0x8e00 + (\dpl << 13) + \ist
    shr rax, 16
    mov [rdi + \n * 16 + 6], ax
    shr rax, 16
    mov [rdi + \n * 16 + 8], eax
.endm
.section .text.entry,"ax"
high:
    mov rax, 0xffff800000100000
    mov rsp, [rax]
    // Drop the bootstrap identity mapping before entering any Rust.
    mov rax, 0xffff800000001000
    mov qword ptr [rax], 0
    mov eax, 0x1000
    mov cr3, rax
    lea rax, [rip + emergency_top]
    mov [rip + tss + 36], rax
    lea rax, [rip + tss]
    mov [rip + descriptor + 2], ax
    shr rax, 16
    mov [rip + descriptor + 4], al
    shr rax, 8
    mov [rip + descriptor + 7], al
    shr rax, 8
    mov [rip + descriptor + 8], eax
    lgdt [rip + gdtr]
    mov ax, 56
    ltr ax
    lea rdi, [rip + idt]
    .irp n,0,1,5,6,7,10,11,12,13,14,16,17,19,64,255
        gate \n
    .endr
    gate 3,3
    gate 4,3
    gate 8,0,1
    lidt [rip + idtr]
    mov ecx, 0xc0000081
    xor eax, eax
    mov edx, 0x00200008
    wrmsr
    mov ecx, 0xc0000082
    lea rax, [rip + syscall_entry]
    mov rdx, rax
    shr rdx, 32
    wrmsr
    mov ecx, 0xc0000084
    mov eax, 0x47700
    xor edx, edx
    wrmsr
    mov ax, 43
    mov ds, ax
    mov es, ax
    xor eax, eax
    mov fs, ax
    mov gs, ax
    // Check the hardware MXCSR mask before admitting Linux FP images.
    sub rsp, 512
    mov rsi, rsp
    call snapshot_fp
    cmp dword ptr [rsp + 28], 0xffff
    jne fatal
    add rsp, 512
initial_fp:
    fxrstor64 [rip + clean]
    call start_session
    ud2

// Always return to the original Rust caller before a scheduling decision.
// RSP0 points to a 16-byte aligned set of three arguments followed by the
// callee-saved kernel registers. No kernel pointer is held in user state.
.global enter_user
enter_user:
    push rbp
    push rbx
    push r12
    push r13
    push r14
    push r15
    push rdx
    push rsi
    push rdi
    mov [rip + tss + 4], rsp
    call resume_fp
    push 43
    push qword ptr [rdi + 56]
    mov eax, [rdi + 136]
    and eax, 0x250dd5
    or eax, 0x202
    push rax
    push 51
    push qword ptr [rdi + 128]
    mov rax, [rdi]
    mov rbx, [rdi+8]
    mov rcx, [rdi+16]
    mov rdx, [rdi+24]
    mov rsi, [rdi+32]
    mov rbp, [rdi+48]
    mov r8,  [rdi+64]
    mov r9,  [rdi+72]
    mov r10, [rdi+80]
    mov r11, [rdi+88]
    mov r12, [rdi+96]
    mov r13, [rdi+104]
    mov r14, [rdi+112]
    mov r15, [rdi+120]
    mov rdi, [rdi+40]
    iretq

syscall_entry:
    mov [rip + user_sp], rsp
    mov rsp, [rip + tss + 4]
    push 43
    push qword ptr [rip + user_sp]
    push r11
    push 51
    push rcx
    push 0
    push 256
    jmp stopped
vector255:
    iretq
vector64:
    test byte ptr [rsp+8], 3
    jz vector255
    push 0
    push 64
    jmp stopped
vector8:
fatal:
    mov eax, 0xbad8
    out 0xf4, eax
    ud2
.irp n,0,1,3,4,5,6,7,16,19
vector\n:
    push 0
    push \n
    jmp stopped
.endr
.irp n,10,11,12,13,14,17
vector\n:
    push \n
    jmp stopped
.endr
stopped:
    cld
    test byte ptr [rsp+24], 3
    jz fatal
    push rdi
    mov rdi, [rsp+64]
    mov [rdi], rax
    mov [rdi+8], rbx
    mov [rdi+16], rcx
    mov [rdi+24], rdx
    mov [rdi+32], rsi
    pop qword ptr [rdi+40]
    mov [rdi+48], rbp
    mov [rdi+64], r8
    mov [rdi+72], r9
    mov [rdi+80], r10
    mov [rdi+88], r11
    mov [rdi+96], r12
    mov [rdi+104], r13
    mov [rdi+112], r14
    mov [rdi+120], r15
    mov rax, [rsp+16]
    mov [rdi+128], rax
    mov rax, [rsp+32]
    mov [rdi+136], rax
    mov rax, [rsp+40]
    mov [rdi+56], rax
    mov rdx, [rsp+72]
    pop qword ptr [rdx]
    pop qword ptr [rdx+8]
    mov rax, cr2
    mov [rdx+16], rax
    cmp qword ptr [rdx], 1
    jne 1f
    mov rax, dr6
    mov [rdx+24], rax
    mov eax, 0xffff0ff0
    mov dr6, rax
1:
    add rsp, 48
    pop rsi
    add rsp, 8
    call snapshot_fp
    pop r15
    pop r14
    pop r13
    pop r12
    pop rbx
    pop rbp
    ret

snapshot_fp:
    fxsave64 [rsi]
    ret
resume_fp:
    fxrstor64 [rsi]
    ret
.global leave_vm
leave_vm:
    mov rax, 0xffff800000100200
    mov [rax], rdi
    mov [rax+8], rsi
    mov [rax+16], rdx
    mov [rax+24], rcx
    mov eax, ecx
    out 0xf4, eax
    ud2

.data
.balign 16
clean:
    .word 0x37f
    .zero 22
    .long 0x1f80
    .zero 484
gdt:
    .quad 0,0x00af9b000000ffff,0x00cf93000000ffff,0,0
    .quad 0x00cff3000000ffff,0x00affb000000ffff
descriptor:
    .quad 0x890000000067,0
gdtr:
    .word 71
    .quad gdt
idtr:
    .word 4095
    .quad idt
.balign 16
tss:
    .zero 102
    .word 104
.bss
.balign 16
user_sp:
    .zero 8
.balign 4096
idt:
    .zero 4096
    .zero 4096
emergency_top:
