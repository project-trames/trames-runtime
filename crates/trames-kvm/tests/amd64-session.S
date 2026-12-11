/* SPDX-License-Identifier: GPL-3.0-or-later */
.section .text
.global _start
.macro expect value, failure
    cmp $\value, %rax
    jne fail\failure
.endm
_start:
#ifdef CHILD_IMAGE
    mov $158, %eax
    mov $0x1003, %edi
    lea fs_value(%rip), %rsi
    syscall
    expect 0, 81
    cmpq $0, fs_value(%rip)
    jne fail81
    mov $1, %eax
    mov $1, %edi
    lea child_message(%rip), %rsi
    mov $11, %edx
    syscall
    mov $60, %eax
    mov $7, %edi
    syscall
#else
    mov %rsp, %r12
    mov $39, %eax
    syscall
    expect 1, 71
    mov $186, %eax
    syscall
    expect 1, 71
    mov $158, %eax
    mov $0x1002, %edi
    lea tls(%rip), %rsi
    syscall
    expect 0, 72
    mov %fs:8, %rax
    expect 0x1234, 72
    mov $158, %eax
    mov $0x1003, %edi
    lea fs_value(%rip), %rsi
    syscall
    expect 0, 72
    lea tls(%rip), %rax
    cmp fs_value(%rip), %rax
    jne fail72
    mov $35, %eax
    lea duration(%rip), %rdi
    xor %esi, %esi
    syscall
    expect 0, 73
    mov $63, %eax
    lea uts(%rip), %rdi
    syscall
    expect 0, 74
    mov $0x34365f363878, %rax
    cmp uts+260(%rip), %rax
    jne fail74
    /* Walk argv, envp, auxv from the loader's original native stack. */
    lea 16(%r12), %r12
1:  cmpq $0, (%r12)
    lea 8(%r12), %r12
    jne 1b
2:  cmpq $0, (%r12)
    lea 8(%r12), %r12
    jne 2b
3:  mov (%r12), %rax
    test %rax, %rax
    je fail75
    cmp $33, %rax
    je 4f
    add $16, %r12
    jmp 3b
4:  mov 8(%r12), %rax
    add $0x600, %rax
    mov $1, %edi
    lea clock_value(%rip), %rsi
    call *%rax
    expect 0, 75
    /* rt_sigaction installs the native restorer and SA_SIGINFO handler. */
    mov $13, %eax
    mov $10, %edi
    lea action(%rip), %rsi
    xor %edx, %edx
    mov $8, %r10d
    syscall
    expect 0, 76
    mov $234, %eax
    mov $1, %edi
    mov $1, %esi
    mov $10, %edx
    syscall
    expect 0, 76
    cmpq $1, handled(%rip)
    jne fail76
    mov %fs:8, %rax
    expect 0x1234, 76
    /* A native filter sees AUDIT_ARCH_X86_64, raw nr=39 and RDI, including
       when later inherited by fork and exec. */
    mov $157, %eax
    mov $38, %edi
    mov $1, %esi
    xor %edx, %edx
    xor %r10d, %r10d
    xor %r8d, %r8d
    syscall
    expect 0, 85
    mov $317, %eax
    mov $1, %edi
    xor %esi, %esi
    lea filter_program(%rip), %rdx
    syscall
    expect 0, 85
    mov $39, %eax
    mov $0x1234, %edi
    syscall
    expect -13, 85
    mov $57, %eax
    syscall
    test %rax, %rax
    je child
    cmp $2, %rax
    jne fail77
    mov %rax, %rdi
    lea child_status(%rip), %rsi
    xor %edx, %edx
    xor %r10d, %r10d
    mov $61, %eax
    syscall
    expect 2, 82
    cmpl $0x700, child_status(%rip)
    jne fail83
    cmpq $0, cow_marker(%rip)
    jne fail84
    /* Native clone puts child_tid in R10 and TLS in R8. Exercise the original
       Birth transaction rather than treating this as ARM's argument order. */
    mov $56, %eax
    mov $0x1380011, %edi
    xor %esi, %esi
    lea parent_tid(%rip), %rdx
    lea child_tid(%rip), %r10
    lea child_tls(%rip), %r8
    syscall
    test %rax, %rax
    je clone_child
    expect 3, 87
    cmpl $3, parent_tid(%rip)
    jne fail87
    cmpl $0, child_tid(%rip)
    jne fail87
    mov %fs:8, %rax
    expect 0x1234, 87
    mov $61, %eax
    mov $3, %edi
    lea child_status(%rip), %rsi
    xor %edx, %edx
    xor %r10d, %r10d
    syscall
    expect 3, 87
    cmpl $0x900, child_status(%rip)
    jne fail87
    mov $1, %eax
    mov $1, %edi
    lea message(%rip), %rsi
    mov $17, %edx
    syscall
    expect 17, 79
    mov $231, %eax
    xor %edi, %edi
    syscall
clone_child:
    mov %fs:8, %rax
    expect 0x5678, 88
    cmpl $3, child_tid(%rip)
    jne fail88
    mov $60, %eax
    mov $9, %edi
    syscall
child:
    movq $1, cow_marker(%rip)
    mov $110, %eax
    syscall
    expect 1, 80
    mov %fs:8, %rax
    expect 0x1234, 80
    mov $59, %eax
    lea child_path(%rip), %rdi
    movabs $0xab00000000000000, %rsi
    or %rsi, %rdi
    lea child_argv(%rip), %rsi
    xor %edx, %edx
    syscall
    expect -14, 86
    mov $59, %eax
    lea child_path(%rip), %rdi
    lea child_argv(%rip), %rsi
    xor %edx, %edx
    syscall
    jmp fail80
handler:
    cmp $10, %edi
    jne fail76
    incq handled(%rip)
    ret
restorer:
    mov $15, %eax
    syscall
#endif
.macro fail value
fail\value:
    mov $\value, %edi
    mov $231, %eax
    syscall
    ud2
.endm
fail 71
fail 72
fail 73
fail 74
fail 75
fail 76
fail 77
fail 78
fail 79
fail 80
fail 81
fail 82
fail 83
fail 84
fail 85
fail 86
fail 87
fail 88
.section .data
.balign 16
tls: .quad 0, 0x1234
child_tls: .quad 0, 0x5678
parent_tid: .long 0
child_tid: .long 0
fs_value: .quad 0
duration: .quad 0, 2000000
clock_value: .quad 0, 0
uts: .zero 390
.balign 8
#ifndef CHILD_IMAGE
action: .quad handler, 0x04000004, restorer, 0
filter_program: .short 9
    .zero 6
    .quad filter
filter:
    .short 0x20; .byte 0,0; .long 4
    .short 0x15; .byte 1,0; .long 0xc000003e
    .short 0x06; .byte 0,0; .long 0x80000000
    .short 0x20; .byte 0,0; .long 0
    .short 0x15; .byte 0,3; .long 39
    .short 0x20; .byte 0,0; .long 16
    .short 0x15; .byte 0,1; .long 0x1234
    .short 0x06; .byte 0,0; .long 0x0005000d
    .short 0x06; .byte 0,0; .long 0x7fff0000
#endif
handled: .quad 0
child_status: .quad 0
cow_marker: .quad 0
child_path: .asciz "/child"
.balign 8
child_argv: .quad child_path, 0
message: .ascii "session-amd64 ok\n"
child_message: .ascii "child-exec\n"
