// SPDX-License-Identifier: GPL-3.0-or-later
// The kernel image and all gates reside below 4 GiB. TSS and stacks
// belong to the boot CPU. Only the local APIC timer can interrupt user mode.
.macro gate number, target, ist
    lea rax, [rip + \target]
    mov [rip + idt + \number*16], ax
    mov word ptr [rip + idt + \number*16 + 2], 8
    mov word ptr [rip + idt + \number*16 + 4], 0x8e00 + \ist
    shr rax, 16
    mov [rip + idt + \number*16 + 6], ax
.endm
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
    gate 8, double_fault, 2
    gate 14, page_entry, 0
    gate 64, timer_entry, 1
    gate 255, spurious, 1
    lidt [rip + idtr]
.if overflow_probe
    // #PF cannot push its own frame onto the unmapped guard. #DF must
    // switch to IST2 without trying to use this stack or enter Rust.
    mov rsp, 0xf0000
    push rax
    ud2
.endif
    mov dword ptr [0x50f0], 0x1ff // SVR enable
    mov dword ptr [0x53e0], 0xb   // timer divider 1
    mov dword ptr [0x5320], 64    // one-shot, vector 64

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
    call initial_fp
    call load_user
    call initial_fp
    // Preserve only the validated entry. The next user task gets its own
    // initial FP state on the normal task handoff path.
    push 27
    push initial_sp
    push 0x202
    push 35
    push rax
    xor eax, eax
    xor ebx, ebx
    xor ecx, ecx
    xor edx, edx
    xor esi, esi
    xor edi, edi
    xor ebp, ebp
    xor r8d, r8d
    xor r9d, r9d
    xor r10d, r10d
    xor r11d, r11d
    xor r12d, r12d
    xor r13d, r13d
    xor r14d, r14d
    xor r15d, r15d
    iretq

// Boot Rust can use SIMD in B. Install the architectural initial state
// both before calling it and before starting the first thread.
initial_fp:
.if user_avx
    push rax
    mov eax, 7
    xor edx, edx
    xrstor64 [rip + clean_fp]
    pop rax
.else
    fxrstor64 [rip + clean_fp]
.endif
    ret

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
.macro save_fp base
.if user_avx
    // Only x87, SSE and AVX. Clear the full 64-byte header including
    // XCOMP_BV and reserved bits on each reuse of stack or task storage.
    .irp off,512,520,528,536,544,552,560,568
        mov qword ptr [\base + \off], 0
    .endr
    mov eax, 7
    xor edx, edx
    xsave64 [\base]
.else
    fxsave64 [\base]
.endif
.endm

.macro restore_fp base
.if user_avx
    mov eax, 7
    xor edx, edx
    xrstor64 [\base]
.else
    fxrstor64 [\base]
.endif
.endm

.macro enter_fp
.if kernel_simd
.if user_avx
    // RBX is already in the trap frame and callee-saved across Rust.
    mov rbx, rsp
    and rsp, -64
.endif
    sub rsp, fp_bytes
    save_fp rsp
.if user_avx
    vzeroupper
.endif
    fninit
    ldmxcsr [rip + default_mxcsr]
    pxor xmm0, xmm0
    pxor xmm15, xmm15
.endif
.endm
.macro leave_fp
.if kernel_simd
    restore_fp rsp
.if user_avx
    mov rsp, rbx
.else
    add rsp, fp_bytes
.endif
.endif
.endm

.macro schedule_from_stack
    mov edi, eax
    mov rsi, rsp
.if kernel_simd
.if user_avx
    mov rsi, rbx
.else
    add rsi, fp_bytes
.endif
    mov rdx, rsp
.else
    xor edx, edx
.endif
    call switch_task
.endm

spurious:
    iretq
double_fault:
    // No call, allocation or dependence on the interrupted stack.
    mov eax, 0xbad8
    cmp rsp, 0x118000 - 48
    je 1f
    mov eax, 0xbad9
1:
    out 0xf4, eax
    ud2

// Single-CPU idle with IF initially clear. STI defers maskable delivery
// through HLT so a pending timer cannot fall into a check/sleep gap.
.global sleep_until_irq
sleep_until_irq:
    sti
    hlt
    cli
    mov byte ptr [rip + timer_due], 0
    ret

timer_entry:
    cld
    cmp rsp, 0x112000 - 40
    jne double_fault
    mov dword ptr [0x50b0], 0  // EOI
    mov byte ptr [rip + timer_due], 1
    test byte ptr [rsp + 8], 3
    jz 1f
    // CPL3 has no live kernel frames. Transfer the hardware frame and
    // every GPR from IST1 to the resident main stack before scheduling.
    swapgs
    save
    mov rax, [rsp + 15*8]
    mov [rip + interrupted_pc], rax
    mov rsi, rsp
    mov rsp, gs:[0]
    sub rsp, 160
    mov rdi, rsp
    mov ecx, 20
    rep movsq
    jmp timer_return
1:
    // CPL0 must reach its normal scheduling boundary first.
    inc qword ptr [rip + deferred]
    iretq

timer_return:
    enter_fp
    mov byte ptr [rip + timer_due], 0
    call preempt
    schedule_from_stack
    leave_fp
    restore
    swapgs
    iretq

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
    jne 3f
    cmp qword ptr [0x11f008], 0
    je 1f
3:
.if kernel_simd
    mov rsi, rsp
.else
    xor esi, esi
.endif
    call dispatch
    cmp byte ptr [rip + timer_due], 0
    je 2f
    mov byte ptr [rip + timer_due], 0
    test eax, eax
    jnz 2f // the original operation already selected a scheduling point
    call preempt
2:
    test eax, eax
    jz 1f
    schedule_from_stack
1:
.if lose_xmm14
    // Only the explicitly broken test image corrupts the saved user lane.
.if user_avx
    mov qword ptr [rsp + 576 + 14*16], 0
.else
    mov qword ptr [rsp + 160 + 14*16], 0
.endif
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
.global snapshot_fp
snapshot_fp:
    save_fp rdi
    ret
.global switch_fp
switch_fp:
    save_fp rdi
    restore_fp rsi
    ret
.endif

.section .data,"aw"
.balign 16
.global interrupted_pc, deferred
interrupted_pc:
    .quad 0
deferred:
    .quad 0
timer_due:
    .byte 0
.balign 4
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
    .zero 24
    .quad 0x112000, 0x118000
    .zero 50
    .short 104
.balign 16
idt:
    .zero 4096
idtr:
    .short 4095
    .quad idt

.section .rodata,"a"
.balign 64
clean_fp:
    .short 0x37f
    .zero 22
    .long 0x1f80, 0xffff
    .zero fp_bytes - 32
