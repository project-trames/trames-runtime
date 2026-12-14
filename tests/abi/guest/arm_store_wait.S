// SPDX-License-Identifier: GPL-3.0-or-later
// Delay a synchronous write while its sibling reuses the original fd.
// argc selects shared offset, competing write, exit_group, early IRQ,
// interruption of compute, quota failure, or descriptor reservation.
.global _start
.text
.macro expect nr, result
    mov x8, #\nr
    svc #0
    mov x9, #\result
    cmp x0, x9
    b.ne fail
.endm
_start:
    ldr x22, [sp]
    movi v31.16b, #55
    mov x0, #-100
    adr x1, path
    mov x2, #0x10c2
    cmp x22, #3
    b.ne 1f
    mov x2, #0xc2
1:
    mov x3, #384
    expect 56, 3
    expect 23, 4
    cmp x22, #4
    b.eq parent
    mov x0, #0
    mov x1, #16384
    mov x2, #3
    mov x3, #0x22
    mov x4, #-1
    mov x5, #0
    mov x8, #222
    svc #0
    cmp x0, #0
    b.le fail
    add x1, x0, #16384
    mov x0, #0xf00
    movk x0, #1, lsl #16
    mov x8, #220
    svc #0
    cbz x0, child
    cmp x0, #0
    b.lt fail
parent:
    cmp x22, #7
    b.eq reserve
    cmp x22, #6
    b.eq over
    mov x0, #3
    adr x1, first
    mov x2, #1
    expect 64, 1
    cmp x22, #5
    b.ne success
    adr x9, ready
    mov w10, #1
    stlr w10, [x9]
    b success
reserve:
    mov x0, #-100
    adr x1, path
    mov x2, #0x202
    mov x3, #0
    expect 56, 5
    b success
over:
    mov x0, #3
    adr x1, path
    mov x2, #9
    expect 64, -28
    b success
child:
    // Be independent of the scheduling quantum at clone return.
    adr x0, delay
    mov x1, #0
    expect 101, 0
    mov x0, #1
    mov x1, #3
    mov x2, #0
    expect 24, 3
    mov x0, #3
    adr x1, marker
    mov x2, #1
    expect 64, 1
    cmp x22, #3
    b.eq cancel
    cmp x22, #5
    b.eq compute
    cmp x22, #7
    b.eq collision
    cmp x22, #6
    b.eq offset_zero
    cmp x22, #1
    b.ne write
    // Must see the shared position only after the original write.
    mov x0, #4
    mov x1, #0
    mov x2, #1
    expect 62, 1
    b write
compute:
    // No syscall or yield. The parent can publish ready only after
    // completion interrupts this thread and selects its waiting sibling.
    adr x9, ready
    mov x11, #0x40000000
1:
    ldar w10, [x9]
    cbnz w10, success
    subs x11, x11, #1
    b.ne 1b
    b fail
collision:
    mov x0, #1
    mov x1, #5
    mov x2, #0
    expect 24, -16
    b success
offset_zero:
    mov x0, #4
    mov x1, #0
    mov x2, #1
    expect 62, 0
write:
    mov x0, #4
    adr x1, second
    mov x2, #1
    expect 64, 1
success:
    umov w0, v31.b[15]
    cmp w0, #55
    b.ne fail
    mov x0, #0
    mov x8, #93
    svc #0
fail:
    mov x0, #1
    b exit
cancel:
    mov x0, #37
exit:
    mov x8, #94
    svc #0
    brk #0
.balign 8
delay: .quad 0, 5000000
path: .asciz "tmp/check"
marker: .ascii "R"
first: .ascii "A"
second: .ascii "B"
.data
.balign 4
ready: .word 0
