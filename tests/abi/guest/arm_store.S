// SPDX-License-Identifier: GPL-3.0-or-later
// PIE under the Alpine loader. Check shared position, independent pwrite,
// kernel-only packet and cache addresses, and zero fill after shrinking.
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
    // Direct invocation of musl can shift argv by one machine word.
    sub x10, sp, #64
    and sp, x10, #-16
    mov x0, #-100
    adr x1, path
    mov x2, #0xc2
    mov x3, #384
    mov x8, #56
    svc #0
    cmp x0, #0
    b.lt fail
    mov x19, x0
    mov x0, #-100
    adr x1, path
    mov x2, #0xc2
    mov x3, #384
    expect 56, -17
    mov x0, x19
    mov x8, #23
    svc #0
    cmp x0, #0
    b.lt fail
    mov x20, x0
    adr x1, head
    adr x2, tail
    mov x3, #2
    stp x1, x3, [sp]
    stp x2, x3, [sp, #16]
    mov x0, x20
    mov x1, sp
    mov x2, #2
    expect 66, 4
    mov x0, x19
    adr x1, replacement
    mov x2, #1
    mov x3, #1
    expect 68, 1
    .irp addr, 0x134, 0x138, 0x13c, 0x140
    mov x0, x19
    mov x1, #\addr
    lsl x1, x1, #12
    mov x2, #1
    expect 64, -14
    mov x0, x19
    mov x1, #\addr
    lsl x1, x1, #12
    mov x2, #1
    mov x3, #0
    expect 67, -14
    .endr
    mov x0, x19
    mov x1, #0
    mov x2, #1
    expect 62, 4
    mov x0, x20
    mov x1, #3
    expect 46, 0
    mov x0, x19
    adr x1, newline
    mov x2, #1
    expect 64, 1
    mov x0, x20
    mov x1, sp
    mov x2, #8
    mov x3, #0
    expect 67, 5
    mov x0, #1
    mov x1, sp
    mov x2, #5
    expect 64, 5
    mov x0, x20
    expect 82, 0
    mov x0, #0
    b exit
fail:
    mov x0, #1
exit:
    mov x8, #93
    svc #0
    brk #0
path: .asciz "tmp/check"
head: .ascii "ab"
tail: .ascii "cd"
replacement: .ascii "X"
newline: .byte 10
