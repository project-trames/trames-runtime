// SPDX-License-Identifier: GPL-3.0-or-later
// Each processor owns an 8 KiB local block. R12 addresses it until
// GS is installed. Neither LTR nor gate construction writes another CPU's tables.
.macro gate number, target, ist
    lea rax, [rip + \target]
    mov [r12 + 4096 + \number*16], ax
    mov word ptr [r12 + 4096 + \number*16 + 2], 8
    mov word ptr [r12 + 4096 + \number*16 + 4], 0x8e00 + \ist
    shr rax, 16
    mov [r12 + 4096 + \number*16 + 6], ax
.endm
.section .text.boot,"ax"
.global _start
_start:
    cli
    cld
    lea r12, [rip + cpu_blocks]
    mov rax, rdi
    shl rax, 13
    add r12, rax
    cmp rsp, [r12]
    jne double_fault
    lea rax, [r12 + 144]
    mov [r12 + 106], ax
    shr rax, 16
    mov [r12 + 108], al
    shr rax, 8
    mov [r12 + 111], al
    lgdt [r12 + 120]
    mov ax, 40
    ltr ax
    gate 8, double_fault, 2
    gate 14, page_entry, 0
    gate 64, timer_entry, 1
    gate 65, wake_entry, 1
    gate 66, reschedule_entry, 1
    gate 67, revoke_entry, 1
    gate 68, acknowledged, 1
    gate 69, promote_entry, 1
    gate 255, spurious, 1
    lidt [r12 + 130]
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
    mov ecx, 0xc0000101
    mov rax, r12
    wrmsr
    mov ecx, 0xc0000100
    mov eax, 0x1e0000
    wrmsr
    mov ax, 27
    mov ds, ax
    mov es, ax
    call initial_fp
    mov rdi, [r12 + 56]
    call start_cpu
    cmp qword ptr gs:[56], 0
    jne secondary_idle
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
    swapgs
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
    test eax, eax
    jnz secondary_idle
.endm

spurious:
    iretq
double_fault:
    // No call, allocation or dependence on the interrupted stack.
    mov eax, 0xbad8
    cmp rsp, 0xe8000 - 48
    je 1f
    cmp rsp, 0x118000 - 48
    je 1f
    mov eax, 0xbad9
1:
    out 0xf4, eax
    ud2

// Local idle with IF initially clear. STI defers maskable delivery
// through HLT so a pending timer cannot fall into a check/sleep gap.
.global sleep_until_irq
sleep_until_irq:
    sti
    hlt
    cli
    movzx eax, byte ptr gs:[32]
    mov byte ptr gs:[32], 0
    ret

// An IPI is only a doorbell. The scheduler consumes published work
// after returning to the interrupted stack. No GPR or FP register used.
wake_entry:
    test byte ptr [rsp + 8], 3
    jz 1f
    swapgs
1:
    cmp rsp, qword ptr gs:[48]
    jne double_fault
    inc qword ptr gs:[40]
    mov dword ptr [0x50b0], 0
    test byte ptr [rsp + 8], 3
    jz 2f
    swapgs
2:
    iretq

// PTE revocation is independent of task ownership. Use the private IST,
// preserve live registers, and never enter Rust or touch vector state.
// Independent slots allow simultaneous requests with IF enabled only
// across STI/HLT. All intervals are below 4 GiB.
.macro invalidate request, target
    push rax
    push rdx
    mov rdx, [rip + \request]
    cmp rdx, -1 // Empty rendezvous after short lock contention.
    je 2f
    mov eax, edx
    shr rdx, 32
1:
    invlpg [rax]
    add rax, 4096
    cmp rax, rdx
    jb 1b
2:
    mov dword ptr [0x50b0], 0
    // Aligned release store on amd64, after the last invalidation.
    mov qword ptr [rip + \request], 0
    mov eax, [rip + \target]
    mov dword ptr [0x5310], eax
    mov dword ptr [0x5300], 0x4000 | 68
    pop rdx
    pop rax
    iretq
.endm
revoke_entry:
    invalidate SHOOT, BOOT_APIC
promote_entry:
    invalidate PROMOTE, PEER_APIC
acknowledged:
    mov dword ptr [0x50b0], 0
    iretq

// A remote task became runnable, or the group is shutting down.
reschedule_entry:
    test byte ptr [rsp + 8], 3
    jnz 3f
    mov byte ptr gs:[256], 1
    mov dword ptr [0x50b0], 0
    iretq
3:
    cld
    swapgs
    cmp rsp, qword ptr gs:[48]
    jne double_fault
    mov dword ptr [0x50b0], 0
    jmp .Lcopy_user

timer_entry:
    cld
    test byte ptr [rsp + 8], 3
    jz 2f
    swapgs
2:
    cmp rsp, qword ptr gs:[48]
    jne double_fault
    mov dword ptr [0x50b0], 0  // EOI
    mov byte ptr gs:[32], 1
    test byte ptr [rsp + 8], 3
    jz 1f
    // CPL3 has no live kernel frames. Transfer the hardware frame and
    // every GPR from IST1 to the resident main stack before scheduling.
.Lcopy_user:
    save
    mov rax, [rsp + 15*8]
    mov gs:[16], rax
    mov rsi, rsp
    mov rsp, gs:[0]
    sub rsp, 160
    mov rdi, rsp
    mov ecx, 20
    rep movsq
    jmp timer_return
1:
    // CPL0 must reach its normal scheduling boundary first.
    inc qword ptr gs:[24]
    iretq

timer_return:
    mov byte ptr gs:[256], 0
    enter_fp
    mov eax, yield_action // Yield. Rescheduling IPIs do not consume a timer.
    cmp byte ptr gs:[32], 0
    je 3f
    mov byte ptr gs:[32], 0
    call preempt
3:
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
    cmp byte ptr gs:[256], 0
    je 4f
    mov byte ptr gs:[256], 0
    test eax, eax
    jnz 4f
    cmp byte ptr gs:[32], 0
    jne 4f
    mov eax, yield_action
4:
    cmp byte ptr gs:[32], 0
    je 2f
    test eax, eax
    jnz 2f // switch_local consumes the pending tick after dispatch.
    mov byte ptr gs:[32], 0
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

// No Rust frame or guard survives the transition. The secondary consumes
// a fully initialized slot before returning through the shared user ABI.
secondary_idle:
    mov rsp, gs:[0]
    sub rsp, 160
    mov rdi, rsp
    xor eax, eax
    mov ecx, 20
    rep stosq
    mov rdi, rsp
    enter_fp
    mov rsi, rsp
    call next_remote
    leave_fp
    restore
    swapgs
    iretq

page_entry:
    // Hardware aligns RSP and pushes SS:RSP, flags, CS:RIP and error.
    // Both CPUs can fill anonymous leaves in the shared address space.
    // Only the boot CPU can edit permissions and recycle backing.
    test byte ptr [rsp + 16], 3
    jz 1f
    swapgs
    cmp qword ptr gs:[56], 0
    jne remote_fault
    jmp 2f
1:
    cmp qword ptr gs:[56], 0
    jne double_fault
2:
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
    test byte ptr [rsp + 8], 3
    jz 3f
    cmp byte ptr gs:[32], 0
    jne 4f
    cmp byte ptr gs:[256], 0
    jne 4f
    swapgs
3:
    iretq
4:
    // An IPI wait may have let a timer or a task return through.
    save
    jmp timer_return

remote_fault:
    cld
    push qword ptr [rsp]
    pop qword ptr gs:[264]
    add rsp, 8
    save
    enter_fp
    mov rdi, cr2
    mov rsi, gs:[264]
    call remote_admit
    test eax, eax
    jz 1f
    cmp byte ptr gs:[256], 0
    jne 2f
    leave_fp
    restore
    swapgs
    iretq
1:
    mov eax, fault_action
    jmp 3f
2:
    mov eax, yield_action
3:
    mov byte ptr gs:[256], 0
    schedule_from_stack
    ud2

.if !kernel_simd
.global snapshot_fp
snapshot_fp:
    save_fp rdi
    ret
.global resume_fp
resume_fp:
    restore_fp rdi
    ret
.endif

.section .data,"aw"
.balign 4
default_mxcsr:
    .long 0x1f80

.macro local_cpu index, main, irq, emergency
    // GS offsets 0..63: kernel/user SP, interrupted PC, deferred IRQs,
    // timer pending, IPI count, expected IST1 frame and logical index.
    .quad \main, 0, 0, 0, 0, 0, \irq - 40, \index
.Lgdt\@:
    .quad 0, 0x00af9b000000ffff, 0x00cf93000000ffff
    .quad 0x00cff3000000ffff, 0x00affb000000ffff
    .quad 0x0000890000000067, 0
    .short 55
    .quad .Lgdt\@
    .short 4095
    .quad .Lidt\@
    .zero 4
    // TSS starts at offset 144. RSP0, IST1 and IST2 have guard pages.
    .long 0
    .quad \main
    .zero 24
    .quad \irq, \emergency
    .zero 50
    .short 104 // no I/O bitmap within the TSS limit
    .quad 1 // GS:[248] current task, initially slot zero / TID one
    .quad 0, 0 // reschedule pending, secondary fault code
    .balign 4096
.Lidt\@:
    .zero 4096
.endm
.balign 4096
cpu_blocks:
    local_cpu 0, 0x100000, 0x112000, 0x118000
    local_cpu 1, 0xd0000, 0xe2000, 0xe8000

.section .rodata,"a"
.balign 64
clean_fp:
    .short 0x37f
    .zero 22
    .long 0x1f80, 0xffff
    .zero fp_bytes - 32
