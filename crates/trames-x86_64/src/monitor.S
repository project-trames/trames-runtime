/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Relocatable private long-mode monitor. Transport maps it at VIRTUAL_BASE.
 * All state/stack references are RIP-relative; user addresses are never fixed. */
#include "layout.h"
.set mailbox, _start + MAILBOX_OFFSET
.set kernel_stack, _start + STACK_OFFSET
.text
.code64
.global _start
_start:
    jmp resume

.org 0x100, 0x90
/* SYSCALL changes CS, RCX/R11 and flags, but does not switch RSP. */
syscall_entry:
    movq %rax, mailbox+0x0(%rip)
    movq %rax, mailbox+0xc8(%rip)
    movq %rbx, mailbox+0x8(%rip)
    movq %rcx, mailbox+0x10(%rip)
    movq %rdx, mailbox+0x18(%rip)
    movq %rsi, mailbox+0x20(%rip)
    movq %rdi, mailbox+0x28(%rip)
    movq %rbp, mailbox+0x30(%rip)
    movq %rsp, mailbox+0x38(%rip)
    movq %r8,  mailbox+0x40(%rip)
    movq %r9,  mailbox+0x48(%rip)
    movq %r10, mailbox+0x50(%rip)
    movq %r11, mailbox+0x58(%rip)
    movq %r12, mailbox+0x60(%rip)
    movq %r13, mailbox+0x68(%rip)
    movq %r14, mailbox+0x70(%rip)
    movq %r15, mailbox+0x78(%rip)
    movq %rcx, mailbox+0x80(%rip)
    movq %r11, mailbox+0x88(%rip)
    leaq kernel_stack(%rip), %rsp
    cld
    call save_context
    movb $1, %al
    jmp syscall_doorbell
.org 0x200, 0x90
syscall_doorbell:
    outb %al, $0xf4
resume:
    pushq $0x2b
    pushq mailbox+0x38(%rip)
    pushq mailbox+0x88(%rip)
    pushq $0x33
    pushq mailbox+0x80(%rip)
    /* Old transports leave protocol=0 and retain their unconditional CR3 flush.
     * Opt-in transports request none=0, one INVLPG=1, or full=2. Unknown modes
     * are conservative full flushes. Clear mode only after invalidation: the
     * host must observe that acknowledgement before reclaiming old tables. */
    cmpq $TLB_PROTOCOL_VERSION, mailbox+TLB_PROTOCOL_OFFSET(%rip)
    jne tlb_full
    cmpq $0, mailbox+TLB_MODE_OFFSET(%rip)
    je tlb_done
    cmpq $1, mailbox+TLB_MODE_OFFSET(%rip)
    jne tlb_full
    movq mailbox+TLB_ADDRESS_OFFSET(%rip), %rax
    invlpg (%rax)
    jmp tlb_ack
tlb_full:
    movq %cr3, %rax
    movq %rax, %cr3
tlb_ack:
    movq $0, mailbox+TLB_MODE_OFFSET(%rip)
tlb_done:
    call restore_context
    movq mailbox+0x0(%rip), %rax
    movq mailbox+0x8(%rip), %rbx
    movq mailbox+0x10(%rip), %rcx
    movq mailbox+0x18(%rip), %rdx
    movq mailbox+0x20(%rip), %rsi
    movq mailbox+0x28(%rip), %rdi
    movq mailbox+0x30(%rip), %rbp
    movq mailbox+0x40(%rip), %r8
    movq mailbox+0x48(%rip), %r9
    movq mailbox+0x50(%rip), %r10
    movq mailbox+0x58(%rip), %r11
    movq mailbox+0x60(%rip), %r12
    movq mailbox+0x68(%rip), %r13
    movq mailbox+0x70(%rip), %r14
    movq mailbox+0x78(%rip), %r15
    iretq
.org RETURN_LIMIT_OFFSET, 0x90

/* Normalize all architectural exception frames to vector,error,RIP,CS,
 * RFLAGS,RSP,SS. Only the listed hardware exceptions push an error code. */
.macro exception_vector number has_error=0
.org 0x500 + 16 * \number, 0x90
.if !\has_error
    pushq $0
.endif
    pushq $\number
    jmp exception_entry
.endm
exception_vector 0
exception_vector 1
exception_vector 2
exception_vector 3
exception_vector 4
exception_vector 5
exception_vector 6
exception_vector 7
exception_vector 8, 1
exception_vector 9
exception_vector 10, 1
exception_vector 11, 1
exception_vector 12, 1
exception_vector 13, 1
exception_vector 14, 1
exception_vector 15
exception_vector 16
exception_vector 17, 1
exception_vector 18
exception_vector 19
exception_vector 20
exception_vector 21, 1
exception_vector 22
exception_vector 23
exception_vector 24
exception_vector 25
exception_vector 26
exception_vector 27
exception_vector 28
exception_vector 29, 1
exception_vector 30, 1
exception_vector 31

.org 0x700, 0x90
exception_entry:
    /* Never overwrite user state with a half-entered/half-returned shim. */
    cmpq $0x33, 24(%rsp)
    jne internal_exception
    movq %rax, mailbox+0x0(%rip)
    movq %rbx, mailbox+0x8(%rip)
    movq %rcx, mailbox+0x10(%rip)
    movq %rdx, mailbox+0x18(%rip)
    movq %rsi, mailbox+0x20(%rip)
    movq %rdi, mailbox+0x28(%rip)
    movq %rbp, mailbox+0x30(%rip)
    movq %r8,  mailbox+0x40(%rip)
    movq %r9,  mailbox+0x48(%rip)
    movq %r10, mailbox+0x50(%rip)
    movq %r11, mailbox+0x58(%rip)
    movq %r12, mailbox+0x60(%rip)
    movq %r13, mailbox+0x68(%rip)
    movq %r14, mailbox+0x70(%rip)
    movq %r15, mailbox+0x78(%rip)
    /* The transport pins one supervisor-only PT alias and supplies the
     * authorized 2M chunk number plus one. Only plain non-present user
     * reads/writes may consume a grant. Preserve the logical trap mailbox
     * on success, including orig_rax and CR2. */
    cmpq $14, (%rsp)
    jne save_exception
    movq 8(%rsp), %rax
    andq $-3, %rax
    cmpq $4, %rax
    jne save_exception
    movq %cr2, %rdx
    movq %rdx, %rax
    shrq $21, %rax
    incq %rax
    cmpq mailbox+WINDOW_SLOT(%rip), %rax
    jne save_exception
    leaq _start+WINDOW_PT(%rip), %rdi
    movq %rdx, %rsi
    shrq $12, %rsi
    andq $511, %rsi
    movq (%rdi,%rsi,8), %rax
    testq $STAGED_BIT, %rax
    jz save_exception
    /* Only turn an intact nonpresent RW user grant into a present PTE.
     * A concurrent revocation, replacement or peer activation wins. */
    movq %rax, %rcx
    xorq $(STAGED_BIT+1), %rcx
    lock cmpxchgq %rcx, (%rdi,%rsi,8)
    jne save_exception
    incq mailbox+WINDOW_HITS(%rip)
    movq mailbox+0xb0(%rip), %rax
    movq %rax, %cr2
    movq mailbox+0x28(%rip), %rdi
    movq mailbox+0x20(%rip), %rsi
    movq mailbox+0x18(%rip), %rdx
    movq mailbox+0x10(%rip), %rcx
    movq mailbox+0x0(%rip), %rax
    addq $16, %rsp
    iretq
save_exception:
    movq 40(%rsp), %rax
    movq %rax, mailbox+0x38(%rip)
    movq 16(%rsp), %rax
    movq %rax, mailbox+0x80(%rip)
    movq %rax, mailbox+0xa8(%rip)
    movq 32(%rsp), %rax
    movq %rax, mailbox+0x88(%rip)
    movq 24(%rsp), %rax
    movq %rax, mailbox+0x90(%rip)
    movq 48(%rsp), %rax
    movq %rax, mailbox+0x98(%rip)
    movq 8(%rsp), %rax
    movq %rax, mailbox+0xa0(%rip)
    movq (%rsp), %rax
    movq %rax, mailbox+0xb8(%rip)
    movq %cr2, %rax
    movq %rax, mailbox+0xb0(%rip)
    movq %dr6, %rax
    movq %rax, mailbox+0xc0(%rip)
    movq $0xffff0ff0, %rax
    movq %rax, %dr6
    movq $-1, mailbox+0xc8(%rip)
    leaq kernel_stack(%rip), %rsp
    cld
    movq $0, mailbox+CONTEXT_SAVED_OFFSET(%rip)
    cmpq $14, mailbox+0xb8(%rip)
    je exception_saved
    call save_context
exception_saved:
    movb $2, %al
    jmp exception_doorbell
.org 0xa00, 0x90
exception_doorbell:
    outb %al, $0xf4
    /* Host may restore any accepted user state via the normal IRETQ path.
     * Without an accepted restore, do not silently repeat a faulting task. */
    hlt

.org 0xb00, 0x90
internal_exception:
    movb $0xef, %al
    outb %al, $0xf4
    hlt

.org 0xc00, 0x90
/* Test-only trusted fault site: prove a shim fault cannot become user state. */
kernel_fault_fixture:
    ud2

.org CONTEXT_SAVE_OFFSET, 0x90
/* The opt-in protocol leaves other transports' existing state ownership intact.
 * All GPRs are already saved; calls run on the private kernel stack. */
save_context:
    testq $CONTEXT_ENABLED, mailbox+CONTEXT_CONTROL_OFFSET(%rip)
    jz save_done
    xorl %eax, %eax
    movw %fs, %ax
    movq %rax, mailbox+FS_SELECTOR_OFFSET(%rip)
    movw %gs, %ax
    movq %rax, mailbox+GS_SELECTOR_OFFSET(%rip)
    testq $CONTEXT_FSGSBASE, mailbox+CONTEXT_CONTROL_OFFSET(%rip)
    jz save_msr
    rdfsbase %rax
    movq %rax, mailbox+FS_BASE_OFFSET(%rip)
    rdgsbase %rax
    movq %rax, mailbox+GS_BASE_OFFSET(%rip)
    jmp save_fp
save_msr:
    movl $0xc0000100, %ecx
    rdmsr
    shlq $32, %rdx
    orq %rdx, %rax
    movq %rax, mailbox+FS_BASE_OFFSET(%rip)
    incl %ecx
    rdmsr
    shlq $32, %rdx
    orq %rdx, %rax
    movq %rax, mailbox+GS_BASE_OFFSET(%rip)
save_fp:
    testq $CONTEXT_XSAVE, mailbox+CONTEXT_CONTROL_OFFSET(%rip)
    jz save_legacy
    movl $7, %eax
    xorl %edx, %edx
    xsave64 mailbox+XSAVE_OFFSET(%rip)
    jmp save_complete
save_legacy:
    fxsave64 mailbox+XSAVE_OFFSET(%rip)
save_complete:
    movq $1, mailbox+CONTEXT_SAVED_OFFSET(%rip)
save_done:
    ret

.org CONTEXT_RESTORE_OFFSET, 0x90
restore_context:
    testq $CONTEXT_ENABLED, mailbox+CONTEXT_CONTROL_OFFSET(%rip)
    jz restore_done
    testq $CONTEXT_RESTORE_FP, mailbox+CONTEXT_CONTROL_OFFSET(%rip)
    jz restore_tls
    testq $CONTEXT_XSAVE, mailbox+CONTEXT_CONTROL_OFFSET(%rip)
    jz restore_legacy
    movl $7, %eax
    xorl %edx, %edx
    xrstor64 mailbox+XSAVE_OFFSET(%rip)
    jmp restored_fp
restore_legacy:
    fxrstor64 mailbox+XSAVE_OFFSET(%rip)
restored_fp:
    andq $~CONTEXT_RESTORE_FP, mailbox+CONTEXT_CONTROL_OFFSET(%rip)
restore_tls:
    testq $CONTEXT_RESTORE_TLS, mailbox+CONTEXT_CONTROL_OFFSET(%rip)
    jz restore_done
    movq mailbox+FS_BASE_OFFSET(%rip), %rax
    testq $CONTEXT_FSGSBASE, mailbox+CONTEXT_CONTROL_OFFSET(%rip)
    jz restore_msr
    wrfsbase %rax
    movq mailbox+GS_BASE_OFFSET(%rip), %rax
    wrgsbase %rax
    jmp restored_tls
restore_msr:
    movq %rax, %rdx
    shrq $32, %rdx
    movl $0xc0000100, %ecx
    wrmsr
    movq mailbox+GS_BASE_OFFSET(%rip), %rax
    movq %rax, %rdx
    shrq $32, %rdx
    incl %ecx
    wrmsr
restored_tls:
    andq $~CONTEXT_RESTORE_TLS, mailbox+CONTEXT_CONTROL_OFFSET(%rip)
restore_done:
    ret
.org CONTEXT_LIMIT_OFFSET, 0
