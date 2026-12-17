// SPDX-License-Identifier: GPL-3.0-or-later
// PIE using Linux AArch64 syscall numbers. No libc stubs or test-only calls.
.global _start
.text
.macro call nr
    mov x8, #\nr
    svc #0
.endm
.macro expect nr, value
    call \nr
    mov x9, #\value
    cmp x0, x9
    b.ne fail
.endm
_start:
    // Direct musl invocation can shift SP by one word. Use a GPR
    // until the stack is aligned for normal memory accesses.
    mov x10, sp
    ldr x24, [x10]
    sub x10, x10, #512
    and sp, x10, #-16
    cmp x24, #2
    b.eq replace
    cmp x24, #129
    b.eq replaced
    // Identity is inherited only as the child's parent.
    call 172
    mov x19, x0
    mov x25, #11
    mov x0, #1
    mov x1, #0
    mov x2, sp
    mov x3, #4
    mov x4, #0
    expect 95, -22
    mov x0, sp
    mov x1, #4
    expect 133, -22

    // Install SA_SIGINFO without SA_RESTORER and block SIGCHLD.
    mov x25, #12
    adr x0, handler
    mov x1, #4
    stp x0, x1, [sp]
    stp xzr, xzr, [sp, #16]
    mov x0, #17
    mov x1, sp
    mov x2, #0
    mov x3, #8
    expect 134, 0
    mov x0, #65536
    str x0, [sp]
    mov x0, #0
    mov x1, sp
    mov x2, #0
    mov x3, #8
    expect 135, 0

    mov x25, #13
    mov x0, #17
    mov x1, #0
    call 220
    cbz x0, child
    cmp x0, #0
    b.lt fail
    mov x20, x0
    // Wait without consuming, then examine the coalesced pending bit.
    mov x0, #1
    mov x1, x20
    mov x2, sp
    mov x3, #0x1000000
    add x3, x3, #4
    mov x4, #0
    expect 95, 0
    ldr w0, [sp, #16]
    cmp x0, x20
    b.ne fail
    ldr w0, [sp, #24]
    cmp w0, #37
    b.ne fail
    mov x25, #14
    mov x0, sp
    mov x1, #8
    expect 136, 0
    ldr x0, [sp]
    tbz x0, #16, fail

    // Temporary unmask delivers the original info. Handler damages
    // both Q31 lanes and x19. Sigreturn must recover the full context.
    mov x25, #15
    movi v31.16b, #55
    str xzr, [sp]
    mov x0, sp
    mov x1, #8
    expect 133, -4
    umov w0, v31.b[15]
    cmp w0, #55
    b.ne fail
    umov w0, v31.b[0]
    cmp w0, #55
    b.ne fail
    call 172
    cmp x0, x19
    b.ne fail
    adr x0, noticed
    ldr w1, [x0]
    cmp w1, #37
    b.ne fail
    mov x0, #0
    mov x1, #0
    mov x2, sp
    mov x3, #8
    expect 135, 0
    ldr x0, [sp]
    tbz x0, #16, fail

    mov x25, #16
    mov x0, x20
    mov x1, sp
    mov x2, #0
    mov x3, #0
    call 260
    cmp x0, x20
    b.ne fail
    ldr w0, [sp]
    mov w1, #0x2500
    cmp w0, w1
    b.ne fail
    mov x0, #-1
    mov x1, sp
    mov x2, #1
    mov x3, #0
    expect 260, -10
    mov x0, #0
    call 94

child:
    mov x25, #17
    call 173
    cmp x0, x19
    b.ne fail
    call 172
    cmp x0, x19
    b.eq fail
    // Neither invalid inputs nor a corrupt executable may replace
    // this address space or close an FD_CLOEXEC descriptor.
    mov x0, #1
    mov x1, #1030
    mov x2, #16
    expect 25, 16
    stp xzr, xzr, [sp]
    adr x0, missing
    mov x1, sp
    mov x2, #0
    expect 221, -2
    adr x0, broken
    mov x1, #-1
    mov x2, #0
    expect 221, -14
    adr x0, broken
    mov x1, sp
    mov x2, #0
    expect 221, -8
    mov x0, #16
    mov x1, #1
    expect 25, 1
    mov x0, #37
    call 93

// One unterminated 32-page string exceeds Linux MAX_ARG_STRLEN on
// 4 KiB pages. A vector of 129 short arguments must still work.
replace:
    mov x25, #21
    mov x0, #1
    mov x1, #1030
    mov x2, #16
    expect 25, 16
    sub sp, sp, #1056
    adr x0, overlong
    stp x0, xzr, [sp]
    adr x0, program
    mov x1, sp
    mov x2, #0
    expect 221, -7
    adr x0, handler
    stp x0, xzr, [sp]
    stp xzr, xzr, [sp, #16]
    mov x0, #17
    mov x1, sp
    mov x2, #0
    mov x3, #8
    expect 134, 0
    adr x0, program
    mov x1, sp
    mov x2, #129
1:
    str x0, [x1], #8
    subs x2, x2, #1
    b.ne 1b
    str xzr, [x1]
    mov x1, sp
    mov x2, #0
    call 221
    b fail
replaced:
    mov x25, #22
    mov x0, #16
    mov x1, #1
    expect 25, -9
    mov x0, #17
    mov x1, #0
    mov x2, sp
    mov x3, #8
    expect 134, 0
    ldr x0, [sp]
    cbnz x0, fail
    // Keep all thirty-one child address spaces live until the capacity and
    // WNOHANG checks complete, regardless of host preemption. The last
    // child has its own gate so earlier exits cannot satisfy its wait.
    mov x25, #23
    mov x0, sp
    mov x1, #0
    expect 59, 0
    add x0, sp, #8
    mov x1, #0
    expect 59, 0
    ldp w22, w23, [sp]
    ldp w26, w27, [sp, #8]
    mov x21, #1
2:
    mov x0, #17
    mov x1, #0
    call 220
    cbz x0, gated
    cmp x0, #0
    b.lt fail
    mov x20, x0
    add x21, x21, #1
    cmp x21, #32
    b.ne 2b
    mov x0, #1
    mov x1, x20
    mov x2, sp
    mov x3, #5
    mov x4, #0
    str x20, [sp, #16]
    expect 95, 0
    ldr w0, [sp, #16]
    cbnz w0, fail
    mov x25, #24
    mov x0, x23
    mov x1, sp
    mov x2, #30
    expect 64, 30
    // Observe one earlier exit without consuming it. All thirty-two
    // reaps (including the later slot reuse) are still required.
    mov x0, #0
    mov x1, #0
    mov x2, sp
    mov x3, #0x1000000
    add x3, x3, #4
    mov x4, #0
    expect 95, 0
    ldr w0, [sp, #16]
    cbz w0, fail
    cmp w0, w20
    b.eq fail
    mov x0, x27
    mov x1, sp
    mov x2, #1
    expect 64, 1
    mov x0, x20
    mov x1, sp
    mov x2, #0
    mov x3, #0
    call 260
    cmp x0, x20
    b.ne fail
    ldr w0, [sp]
    mov w9, #7936
    cmp w0, w9
    b.ne fail
    .rept 30
    mov x0, #-1
    mov x1, sp
    mov x2, #0
    mov x3, #0
    call 260
    cmp x0, #0
    b.le fail
    .endr
    // Reuse a slot and verify that EL0 cannot read its direct map.
    mov x25, #25
    mov x0, #17
    mov x1, #0
    call 220
    cbz x0, bad_access
    mov x20, x0
    mov x1, sp
    mov x2, #0
    mov x3, #0
    call 260
    cmp x0, x20
    b.ne fail
    ldr w0, [sp]
    cmp w0, #11
    b.ne fail
    mov x0, #0
    call 94
gated:
    cmp x21, #31
    csel x0, x26, x22, eq
    mov x1, sp
    mov x2, #1
    expect 63, 1
    mov x0, x21
    call 94
bad_access:
    mov x0, #0xffff000000000000
    ldr x0, [x0]
    b fail

handler:
    cmp x0, #17
    b.ne fail
    ldr w0, [x1, #16]
    cmp w0, w20
    b.ne fail
    ldr w0, [x1, #24]
    adr x1, noticed
    str w0, [x1]
    movi v31.16b, #0
    mov x19, #0
    ret
fail:
    mov x0, x25
    call 94
.section .rodata
program: .asciz "bin/probe"
broken: .asciz "bin/broken"
missing: .asciz "bin/missing"
overlong: .fill 131072, 1, 0x41
    .byte 0
.data
noticed: .word 0
