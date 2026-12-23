// SPDX-License-Identifier: GPL-3.0-or-later
// Each CPU owns a GS bank, GDT, TSS, IDT and separate #DF and #PF stacks.
// Only the monitor-supplied RDI selects a bank. Never trust user TLS.
.set bank_size, 28672
.set user_sp, 8
.set tss, 16
.set rsp0, tss + 4
.set gdt, 128
.set descriptor, gdt + 56
.set gdtr, gdt + 72
.set idtr, gdtr + 10
.set idle_irq, 224
.set idle_sp, 232
.section .text.boot,"ax"
.global _start
_start:
    cli
    cld
    movabs rax, offset high
    jmp rax
    // The monitor may grant AVX only to a kernel with the YMM handoff.
.section .rodata.boot,"a"
    .quad 0x5452414d41565831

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
    mov rsp, [rax + 136]
    imul rsp, rdi
    add rsp, [rax]
    // All CPUs may still be fetching the trampoline through CR3=0x1000.
    // Switch locally to its high-only sibling, never edit the shared root.
    mov eax, 0x2000
    mov cr3, rax
    lea rbx, [rip + banks]
    imul rcx, rdi, bank_size
    add rbx, rcx
    mov [rbx], rdi
    // Reserve the upper portion of page 0 of this permanently mapped CPU bank
    // ([rbx + 240 .. rbx + 4096)) as the CPL0 HLT interrupt stack so local IRQ
    // frame pushes never fault on an on-demand task stack page boundary.
    lea rax, [rbx + 4096]
    mov [rbx + idle_sp], rax
    lea rax, [rbx + 12288]
    mov [rbx + tss + 36], rax
    lea rax, [rbx + bank_size]
    mov [rbx + tss + 44], rax
    mov word ptr [rbx + tss + 102], 104
    lea rsi, [rip + template_gdt]
    lea rdi, [rbx + gdt]
    mov [rbx + gdtr + 2], rdi
    mov word ptr [rbx + gdtr], 71
    mov ecx, 9
    rep movsq
    lea rax, [rbx + tss]
    mov [rbx + descriptor + 2], ax
    shr rax, 16
    mov [rbx + descriptor + 4], al
    shr rax, 8
    mov [rbx + descriptor + 7], al
    shr rax, 8
    mov [rbx + descriptor + 8], eax
    lgdt [rbx + gdtr]
    mov ax, 56
    ltr ax
    lea rdi, [rbx + 4096]
    mov word ptr [rbx + idtr], 4095
    mov [rbx + idtr + 2], rdi
    .irp n,0,1,5,6,7,10,11,12,13,16,17,19,64,65,66,255
        gate \n
    .endr
    gate 3,3
    gate 4,3
    gate 8,0,1
    gate 14,0,2
    lidt [rbx + idtr]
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
    mov ecx, 0xc0000101
    mov rax, rbx
    mov rdx, rbx
    shr rdx, 32
    wrmsr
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

// Reload RSP0 from this task's kernel stack on every user entry, including
// after migration. It points to four 16-byte aligned arguments followed by the
// callee-saved kernel registers. No kernel pointer is held in user state.
.global enter_user
enter_user:
    push rbp
    push rbx
    push r12
    push r13
    push r14
    push r15
    // Keep RSP0 16-byte aligned. No CPU-local pointer survives this call.
    sub rsp, 8
    push rcx
    push rdx
    push rsi
    push rdi
    mov gs:[rsp0], rsp
    // All trap frames, including the #PF copied from IST2, must fit
    // before changing GS or carrying live user registers.
    mov qword ptr [rsp - 64], 0
    call resume_fp
    test rcx, rcx
    jz 1f
    call resume_ymm
1:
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
    swapgs
    iretq

syscall_entry:
    swapgs
    mov gs:[user_sp], rsp
    mov rsp, gs:[rsp0]
    push 43
    push qword ptr gs:[user_sp]
    push r11
    push 51
    push rcx
    push 0
    push 256
    jmp save_user
vector255:
    iretq
// Wait for local interrupts on the permanently mapped per-CPU idle stack so
// hardware interrupt frame delivery never faults on an on-demand task stack
// page boundary. Preserves SysV callee-saved registers; idle64/65/66 and
// vector255 touch no GPRs so RCX safely retains the caller's RSP.
.global idle_wait
idle_wait:
    mov rcx, rsp
    mov rsp, gs:[idle_sp]
    mov dword ptr gs:[idle_irq], 0
    sti
    hlt
    cli
    mov rsp, rcx
    mov eax, dword ptr gs:[idle_irq]
    ret
idle66:
    or dword ptr gs:[idle_irq], 4
    iretq
idle65:
    or dword ptr gs:[idle_irq], 2
    iretq
idle64:
    or dword ptr gs:[idle_irq], 1
    iretq
vector66:
    test byte ptr [rsp+8], 3
    jz idle66
    push 0
    push 66
    jmp stopped
vector65:
    test byte ptr [rsp+8], 3
    jz idle65
    push 0
    push 65
    jmp stopped
vector64:
    test byte ptr [rsp+8], 3
    jz idle64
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
.irp n,10,11,12,13,17
vector\n:
    push \n
    jmp stopped
.endr
// CR0.WP is set at boot. The user half contains only user leaves.
// Kernel code never sets DF or enables supervisor access to a high alias.
// A normal user #PF takes exactly the original register capture path.
vector14:
    test byte ptr [rsp+16], 3
    jz copy_page_fault
    // IST2 is for fault entry only. Return user faults to the original
    // task's RSP0 and the same save path as the other user exceptions.
    swapgs
    cld
    push rax
    lea rax, [rsp + 8]
    mov rsp, gs:[rsp0]
    push qword ptr [rax + 40]
    push qword ptr [rax + 32]
    push qword ptr [rax + 24]
    push qword ptr [rax + 16]
    push qword ptr [rax + 8]
    push qword ptr [rax]
    mov rax, [rax - 8]
    push 14
    jmp save_user

// Use a single user operand for scalar copies. A byte string move does
// not guarantee a coherent futex word. Only the labelled user load or
// store may recover from a missing translation or insufficient permission.
.global trames_get_user
trames_get_user:
    // RCX remains the exact residual count on either fault path.
    // A scalar straddling two pages must use byte-string progress.
    mov rcx, rdx
    lea rax, [rsi+rdx-1]
    xor rax, rsi
    shr rax, 12
    jnz .Luload
    cmp rdx, 4
    je .Luload_dword
    cmp rdx, 8
    je .Luload_qword
    cmp rdx, 2
    je .Luload_word
.Luload:
    rep movsb
    xor eax, eax
    ret
.Luload_dword:
    mov eax, dword ptr [rsi]
    mov dword ptr [rdi], eax
    xor eax, eax
    ret
.Luload_qword:
    mov rax, qword ptr [rsi]
    mov qword ptr [rdi], rax
    xor eax, eax
    ret
.Luload_word:
    mov ax, word ptr [rsi]
    mov word ptr [rdi], ax
    xor eax, eax
    ret
.global trames_put_user
trames_put_user:
    // RCX remains the exact residual count on either fault path.
    // A scalar straddling two pages must use byte-string progress.
    mov rcx, rdx
    lea rax, [rdi+rdx-1]
    xor rax, rdi
    shr rax, 12
    jnz .Lustore
    cmp rdx, 4
    je .Lustore_dword_copy
    cmp rdx, 8
    je .Lustore_qword_copy
    cmp rdx, 2
    je .Lustore_word_copy
.Lustore:
    rep movsb
    xor eax, eax
    ret
.Lustore_dword_copy:
    mov eax, dword ptr [rsi]
.Lustore_dword:
    mov dword ptr [rdi], eax
    xor eax, eax
    ret
.Lustore_qword_copy:
    mov rax, qword ptr [rsi]
.Lustore_qword:
    mov qword ptr [rdi], rax
    xor eax, eax
    ret
.Lustore_word_copy:
    mov ax, word ptr [rsi]
.Lustore_word:
    mov word ptr [rdi], ax
    xor eax, eax
    ret

copy_page_fault:
    // Only data translation/permission faults on the exact user operand.
    // The kernel's stack, RIP and direction are trusted only after all
    // checks. Do not touch user FS/GS or invoke a general exception path.
    test qword ptr [rsp], -4
    jnz fatal
    push rax
    mov rax, cr2
    test rax, rax
    js stack_page_fault
    add rsp, 8
    mov r8, rax
    shr r8, 47
    jnz fatal
    test byte ptr [rsp], 2
    jnz .Lustore_check
    cmp rax, rsi
    jne fatal
    lea rax, [rip + .Luload_dword]
    cmp [rsp+8], rax
    je .Lucopy_resume
    lea rax, [rip + .Luload_qword]
    cmp [rsp+8], rax
    je .Lucopy_resume
    lea rax, [rip + .Luload_word]
    cmp [rsp+8], rax
    je .Lucopy_resume
    lea rax, [rip + .Luload]
    jmp .Lucopy_check
.Lustore_check:
    cmp rax, rdi
    jne fatal
    lea rax, [rip + .Lustore_dword]
    cmp [rsp+8], rax
    je .Lucopy_resume
    lea rax, [rip + .Lustore_qword]
    cmp [rsp+8], rax
    je .Lucopy_resume
    lea rax, [rip + .Lustore_word]
    cmp [rsp+8], rax
    je .Lucopy_resume
    lea rax, [rip + .Lustore]
.Lucopy_check:
    cmp [rsp+8], rax
    jne fatal
.Lucopy_resume:
    lea rax, [rip + .Lucopy_miss]
    mov [rsp+8], rax
    add rsp, 8
    iretq
.Lucopy_miss:
    mov rax, rcx
    ret

stack_page_fault:
    // CPL0 not-present data access. The Rust handler accepts only a
    // reserved interior stack leaf. Keep every interrupted register.
    test byte ptr [rsp + 8], 1
    jnz fatal
    cld
    push rcx
    push rdx
    push rsi
    push rdi
    push r8
    push r9
    push r10
    push r11
    sub rsp, 8
    mov rdi, rax
    call trames_stack_fault
    test rax, rax
    jz fatal
    add rsp, 8
    pop r11
    pop r10
    pop r9
    pop r8
    pop rdi
    pop rsi
    pop rdx
    pop rcx
    pop rax
    add rsp, 8
    iretq

stopped:
    cld
    test byte ptr [rsp+24], 3
    jz fatal
    swapgs
save_user:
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
    pop rcx
    add rsp, 8
    test rcx, rcx
    jz 1f
    call snapshot_ymm
1:
    call snapshot_fp
.if register_probe
    lea rsi, [rip + clean]
    call resume_fp
.endif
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
// Keep XSAVE padding and supervisor state out of the task. Save just
// YMM_Hi128 to the original 256-byte ABI bank and leave legacy SSE mode
// clean before FXSAVE. AVX1 suffices, no AVX2 or compiler SIMD needed.
snapshot_ymm:
    .irp i,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15
    vextractf128 [rcx + 16*\i], ymm\i, 1
    .endr
    vzeroupper
    ret
resume_ymm:
    .irp i,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15
    vinsertf128 ymm\i, ymm\i, [rcx + 16*\i], 1
    .endr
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

.section .rodata,"a"
.balign 16
clean:
    .word 0x37f
    .zero 22
    .long 0x1f80
    .zero 484
template_gdt:
    .quad 0,0x00af9b000000ffff,0x00cf93000000ffff,0,0
    .quad 0x00cff3000000ffff,0x00affb000000ffff
    .quad 0x890000000067,0
.bss
.balign 4096
banks:
    .zero bank_size * boot_cpus
