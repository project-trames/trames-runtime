// SPDX-License-Identifier: GPL-3.0-or-later
// Ordinary static Linux binary. Keep every vector live across SVC and
// translation faults, including promotion of the shared zero frame.
.global _start
.text
_start:
    ldr x0, [sp]
    cmp x0, #1
    b.ne fail
    adr x0, zero
    ldr x0, [x0]
    cbnz x0, fail
    sub sp, sp, #544
    mov x0, #0x4321
    msr tpidr_el0, x0
    mov x0, #0x400000
    msr fpcr, x0
    mov x0, #16
    msr fpsr, x0
    .irp r,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31
    movi v\r\().16b, #(\r+1)
    .endr
    .irp r,1,2,3,4,5,6,7,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30
    mov x\r, #(256+\r)
    .endr
    mov x8, #172
    cmp x8, #172
    svc #0
    b.ne fail
    .irp r,1,2,3,4,5,6,7,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30
    cmp x\r, #(256+\r)
    b.ne fail
    .endr
    cmp x8, #172
    b.ne fail
    cmp x0, #0
    b.le fail
    mov x20, x0
    mov x8, #178
    svc #0
    cmp x0, x20
    b.ne fail
    mov x0, #0
    mov x1, #8193
    mov x2, #3
    mov x3, #0x22
    mov x4, #-1
    mov x5, #0
    mov x8, #222
    svc #0
    cmp x0, #0
    b.le fail
    mov x19, x0
    ldr x1, [x19]
    cbnz x1, fail
    ldr x1, [x19,#4096]
    cbnz x1, fail
    mov x2, #42
    str x2, [x19]
    ldr x1, [x19,#4096]
    cbnz x1, fail
    str x2, [x19,#8192]
    adr x21, selector
    ldr w21, [x21]
#ifdef SESSION_BOOT
    // TTBR1 kernel text and the writable boot header are EL1-only.
    mov x24, #0xffff000000000000
    add x24, x24, #0x200000
    cmp w21, #16
    b.eq high_read
    cmp w21, #17
    b.eq high_write
    cmp w21, #18
    b.eq high_execute
#endif
    cmp w21, #1
    b.eq privileged
    cmp w21, #7
    b.eq kernel_zero
    cmp w21, #8
    b.eq kernel_write
    cmp w21, #9
    b.eq stack_guard
    cmp w21, #10
    b.eq constants_read
    cmp w21, #11
    b.eq constants_write
    cmp w21, #12
    b.eq constants_execute
    cmp w21, #13
    b.eq text_read
    cmp w21, #14
    b.eq text_write
    cmp w21, #15
    b.eq text_execute
    cmp w21, #4
    b.eq execute
    mov x0, x19
    mov x1, #4096
    mov x2, #0
    mov x8, #226
    svc #0
    cbnz x0, fail
    cmp w21, #2
    b.eq denied
    mov x0, #1
    mov x1, x19
    mov x2, #8
    mov x8, #64
    svc #0
    cmn x0, #14
    b.ne fail
    mov x0, x19
    mov x1, #4096
    mov x2, #3
    mov x8, #226
    svc #0
    cbnz x0, fail
    ldr x1, [x19]
    cmp x1, #42
    b.ne fail
    mov x0, x19
    mov x1, #4096
    mov x2, #4
    mov x8, #233
    svc #0
    cbnz x0, fail
    ldr x0, [x19]
    cbnz x0, fail
    str x20, [x19,#8]
    ldr x0, [x19]
    cbnz x0, fail
    ldr x0, [x19,#8192]
    cmp x0, #42
    b.ne fail
    // Turn a cold data page into code, publish it and execute at EL0.
    movz x1, #0x0920
    movk x1, #0x5280, lsl #16
    movk x1, #0x03c0, lsl #32
    movk x1, #0xd65f, lsl #48
    add x23, x19, #4096
    str x1, [x23]
    dc cvau, x23
    dsb ish
    ic ivau, x23
    dsb ish
    isb
    mov x0, x23
    mov x1, #4096
    mov x2, #5
    mov x8, #226
    svc #0
    cbnz x0, fail
    cmp w21, #5
    b.eq readonly
    blr x23
    cmp x0, #73
    b.ne fail
    mov x0, x19
    mov x1, #12288
    mov x8, #215
    svc #0
    cbnz x0, fail
    cmp w21, #3
    b.eq denied
    adr x22, calls
    ldr w22, [x22]
1:
    mov x8, #172
    svc #0
    cmp x0, x20
    b.ne fail
    subs x22, x22, #1
    b.ne 1b
#ifdef SESSION_BOOT
    // No SVC in this interval. Exercise asynchronous restore with all 32
    // vector registers live, then run the same scalar, TLS and FP checks.
    cmp w21, #19
    b.ne 4f
    mrs x19, cntfrq_el0
    lsr x19, x19, #6
    mrs x22, cntvct_el0
3:
    isb
    mrs x23, cntvct_el0
    sub x23, x23, x22
    cmp x23, x19
    b.lo 3b
4:
#endif
    mrs x0, tpidr_el0
    mov x1, #0x4321
    cmp x0, x1
    b.ne fail
    mrs x0, fpcr
    cmp x0, #0x400000
    b.ne fail
    mrs x0, fpsr
    cmp x0, #16
    b.ne fail
    .irp r,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31
    str q\r, [sp,#(\r*16)]
    .endr
    mov x1, sp
    mov x2, #0
2:
    ldrb w0, [x1,x2]
    lsr x3, x2, #4
    add x3, x3, #1
    cmp x0, x3
    b.ne fail
    add x2, x2, #1
    cmp x2, #512
    b.ne 2b
    mov x0, #1
    adr x1, message
    mov x2, #12
    mov x8, #64
    svc #0
    cmp x0, #12
    b.ne fail
    cmp w21, #6
    b.eq timing
ok:
    mov x0, #37
    b exit

// 128 interleaved batches per boot. Same countdown and timer barriers
// for the loop control, entry-only trap and regular Linux gettid.
.macro batch which
    mov x11, #256
    isb
    mrs x12, cntvct_el0
    isb
1:
.if \which == 0
    nop
.else
.if \which == 1
    svc #1
.else
    svc #0
.endif
.endif
    subs x11, x11, #1
    b.ne 1b
    isb
    mrs x13, cntvct_el0
    isb
    sub x13, x13, x12
    str x13, [x10], #8
.endm
timing:
    adr x10, samples
    mrs x11, cntfrq_el0
    str x11, [x10], #8
    mov x8, #178
    mov x14, #128
3:
    batch 0
    batch 1
    batch 2
    cmp x0, x20
    b.ne fail
    subs x14, x14, #1
    b.ne 3b
    mov x0, #1
    adr x1, samples
    mov x2, #3080
    mov x8, #64
    svc #0
    cmp x0, #3080
    b.ne fail
    b ok
readonly:
    str xzr, [x23]
    b fail
kernel_zero:
    mov x19, #0x1b0000
    b denied
kernel_write:
    mov x19, #0x1b0000
    str xzr, [x19]
    b fail
text_read:
    mov x19, #0x10400000
    b denied
text_write:
    mov x19, #0x10400000
    str xzr, [x19]
    b fail
text_execute:
    mov x19, #0x10400000
    br x19
constants_read:
    mov x19, #0xd0000
    b denied
constants_write:
    mov x19, #0xd0000
    str xzr, [x19]
    b fail
constants_execute:
    mov x19, #0xd0000
    br x19
stack_guard:
    mov x19, #0xef
    lsl x19, x19, #12
    b denied
#ifdef SESSION_BOOT
high_read:
    ldr x0, [x24]
    b fail
high_write:
    sub x24, x24, #0x100000
    str xzr, [x24]
    b fail
high_execute:
    br x24
#endif
privileged:
    mov x19, #0x400000
denied:
    ldr x0, [x19]
    b fail
execute:
    br x19
fail:
    mov x0, #99
exit:
    mov x8, #94
    svc #0
    brk #0
.data
message: .ascii "Trames init\n"
.ascii "M5armEL0"
selector: .word 0
calls: .word 4096
.bss
.balign 8
zero: .zero 8
samples: .zero 3080
