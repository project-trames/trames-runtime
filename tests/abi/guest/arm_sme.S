// SPDX-License-Identifier: GPL-3.0-or-later
// Linux arm64 freestanding SME2 context switch and fork test.
.arch armv9.2-a+sme2
.text
.global _start
_start:
    sub sp,sp,#256
    // Install SIGUSR1 with a local rt_sigreturn trampoline.
    adr x4,handler
    mov x5,#0x4000000
    adr x6,restorer
    stp x4,x5,[sp,#128]
    stp x6,xzr,[sp,#144]
    str xzr,[sp,#192]
    mov x0,#10
    add x1,sp,#128
    mov x2,#0
    mov x3,#8
    mov x8,#134
    svc #0
    cbnz x0,fail
    mov x8,#172
    svc #0
    mov x19,x0
    msr tpidr2_el0,x19
    str x19,[sp]
    mov x20,sp
    smstart
    rdsvl x1,#1
    cmp x1,#64
    b.ne fail
    ldr zt0,[x20]
    mov w12,#0
    ldr za[w12,0],[x20]
    mov z31.b,#42
    ptrue p15.b
    mov x2,#0x2000
    lsl x2,x2,#16
1:  subs x2,x2,#1
    b.ne 1b
    add x21,sp,#64
    str z31,[x21]
    ldrb w3,[x21,#63]
    cmp w3,#42
    b.ne fail
    str p15,[x21]
    ldr x3,[x21]
    cmn x3,#1
    b.ne fail
    mov x8,#124
    svc #0
    // The handler starts without ZA, modifies its own task context,
    // then sigreturn must restore the interrupted matrices and TLS.
    mov x0,x19
    mov x1,#10
    mov x8,#129
    svc #0
    cbnz x0,fail
    ldr x3,[sp,#192]
    cmp x3,#1
    b.ne fail
    mov x8,#220
    mov x0,#17
    mov x1,#0
    mov x2,#0
    mov x3,#0
    mov x4,#0
    svc #0
    mov x22,x0
    mov x23,#128
2:  mov x8,#124
    svc #0
    mrs x3,svcr
    cmp x3,#2
    b.ne fail
    mrs x3,tpidr2_el0
    cmp x3,x19
    b.ne fail
    str zt0,[x21]
    ldr x3,[x21]
    cmp x3,x19
    b.ne fail
    str xzr,[x21]
    mov w12,#0
    str za[w12,0],[x21]
    ldr x3,[x21]
    cmp x3,x19
    b.ne fail
    subs x23,x23,#1
    b.ne 2b
    smstop
    msr tpidr2_el0,xzr
    cbz x22,ok
    mov x0,x22
    mov x1,x21
    mov x2,#0
    mov x3,#0
    mov x8,#260
    svc #0
    cmp x0,x22
    b.ne fail
    ldr w3,[x21]
    cbnz w3,fail
ok: mov x0,#0
    b exit
fail: mov x0,#1
exit: mov x8,#93
    svc #0

handler:
    mrs x3,svcr
    cbnz x3,fail
    mrs x3,tpidr2_el0
    cbnz x3,fail
    mov x3,#1
    str x3,[x20,#192]
    msr tpidr2_el0,x3
    smstart za
    zero {za}
    ret
restorer:
    mov x8,#139
    svc #0
