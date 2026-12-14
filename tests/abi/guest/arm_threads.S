// SPDX-License-Identifier: GPL-3.0-or-later
// One Linux thread group. All stacks and TID words live in anonymous
// memory. The dual-CPU fixture additionally exercises idle notifications.
.global _start
.text
_start:
    adr x9, config
    ldp w23, w24, [x9]
    ldr w25, [x9,#8]
    mov x8, #172
    svc #0
    mov x22, x0
    mov x26, x0
    mov x8, #178
    svc #0
    cmp x0, x22
    b.ne fail
    mov x8, #124
    svc #0
    cbnz x0, fail
    mov x0, #0
    mov x1, #65536
    cmp w25, #9
    b.lo 1f
    mov x1, #0x200000
1:
    mov x2, #3
    mov x3, #0x22
    mov x4, #-1
    mov x5, #0
    mov x8, #222
    svc #0
    cmp x0, #0
    b.le fail
    mov x28, x0
    // Reject a supervisor-only address, an unaligned word and a
    // mismatched expected value without installing a waiter.
    mov x0, #0x10000
    mov x1, #128
    mov x2, #1
    mov x3, #0
    mov x8, #98
    svc #0
    cmn x0, #14
    b.ne fail
    add x0, x28, #1
    svc #0
    cmn x0, #22
    b.ne fail
    mov x0, x28
    svc #0
    cmn x0, #11
    b.ne fail
    cmp w25, #2
    b.eq deadlock
    cmp w25, #8
    b.eq thread_test
    cmp w25, #16
    b.eq timers
    cmp w25, #17
    b.eq parallel
    cmp w25, #13
    b.hs recall_solo
    cmp w25, #4
    b.hs parallel
thread_test:
    mov x9, #82
    msr tpidr_el0, x9
    .irp r,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31
    dup v\r\().16b, w9
    .endr
wave:
    adr x9, gate
    stp wzr, wzr, [x9]
    mov x19, #1
    mov x20, x28
spawn:
    add x21, x20, #4096
    mov w9, #-1
    stp w9, w9, [x20]
    str wzr, [x20,#8]
    movz x0, #0x0f00
    movk x0, #0x139, lsl #16
    mov x1, x21
    mov x2, x20
    mov x3, x20
    add x4, x20, #4
    mov x8, #220
    svc #0
    cbz x0, child
    cmp x19, #16
    b.eq capacity
    cmp x0, #0
    b.le clone_failed
    ldr w9, [x20]
    cmp x9, x0
    b.ne fail
    cbz w25, accepted
    cmp w25, #8
    b.eq accepted
    cmp x0, x26
    b.ls fail
    mov x26, x0
accepted:
    mov x20, x21
    add x19, x19, #1
    cmp x19, #16
    b.lo spawn
    cbz w25, start_children
    cmp w25, #8
    b.eq start_children
    b spawn
capacity:
    cmn x0, #11
    b.ne fail
    ldp w9, w10, [x20]
    cmn w9, #1
    b.ne fail
    cmn w10, #1
    b.ne fail
start_children:
    cmp w25, #8
    b.ne cooperative
    adr x9, config
    ldr w9, [x9,#8]
    cmp w9, #14
    b.ne 1f
    mov x15, #0x1e0000
    mov w9, #1
    stlr w9, [x15]
1:
    mov x19, #0
    bl rotate
    b join_all
cooperative:
    mov x8, #124
    svc #0
    cbnz x0, fail
wait_ready:
    adr x0, ready
    ldar w2, [x0]
    cmp w2, #15
    b.eq broadcast
    cbnz w25, fail
    mov x1, #128
    mov x3, #0
    mov x8, #98
    svc #0
    cbz x0, wait_ready
    cmn x0, #11
    b.eq wait_ready
    b fail
broadcast:
    adr x9, config
    ldr w9, [x9,#8]
    cmp w9, #15
    b.ne 2f
    // All children have published readiness. Let any last runnable
    // child enter FUTEX_WAIT_BITSET before requesting a checkpoint.
    mov x8, #124
    svc #0
    mov x15, #0x1e0000
    mov w9, #1
    stlr w9, [x15]
1:
    ldar w9, [x15]
    cmp w9, #2
    b.ne 1b
2:
    adr x0, gate
    mov w9, #1
    stlr w9, [x0]
    mov x1, #138
    mov x2, #15
    mov x5, #1
    mov x8, #98
    svc #0
    cbz w25, second
    cmp x0, #8
    b.ne fail
second:
    adr x0, gate
    mov x5, #2
    svc #0
    cbz w25, join_all
    cmp x0, #7
    b.ne fail
    // The final even child is last in the cooperative FIFO.
    add x20, x28, #13, lsl #12
    bl join
join_all:
    mov x20, x28
    mov x19, #15
1:
    bl join
    ldr w9, [x20,#8]
    cmp w9, w23
    b.ne fail
    add x20, x20, #4096
    subs x19, x19, #1
    b.ne 1b
    mov x9, #82
    bl check_vectors
    mrs x10, tpidr_el0
    cmp x10, #82
    b.ne fail
    subs w23, w23, #1
    b.ne wave
    adr x9, config
    ldr w9, [x9,#8]
    cmp w9, #14
    b.hs recall_joined
    mov x0, x28
    mov x1, #65536
    mov x8, #215
    svc #0
    cbnz x0, fail
    mov x0, #37
    mov x8, #93
    svc #0
    b fail
join:
    add x0, x20, #4
    ldar w2, [x0]
    cbz w2, joined
    mov x1, #0
    mov x3, #0
    mov x8, #98
    svc #0
    cbz x0, join
    cmn x0, #11
    b.eq join
    b fail
joined:
    ret

child:
    mov x9, #82
    bl check_vectors
    cmp sp, x21
    b.ne fail
    mov x8, #172
    svc #0
    cmp x0, x22
    b.ne fail
    mov x8, #178
    svc #0
    mov x26, x0
    ldr w9, [x20,#4]
    cmp x9, x26
    b.ne fail
    tbnz x19, #0, 1f
    add x0, x20, #4
    mov x8, #96
    svc #0
    cmp x0, x26
    b.ne fail
1:
    mov x9, x19
    .irp r,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31
    dup v\r\().16b, w9
    .endr
    and x27, x19, #3
    lsl x27, x27, #22
    msr fpcr, x27
    msr fpsr, x19
    cmp w25, #8
    b.ne register_wait
    bl rotate
    b verify
register_wait:
    adr x0, ready
2:
    ldaxr w9, [x0]
    add w9, w9, #1
    stlxr w10, w9, [x0]
    cbnz w10, 2b
    mov x1, #129
    mov x2, #1
    mov x8, #98
    svc #0
    adr x0, gate
    mov x1, #137
    mov x2, #0
    mov x3, #0
    and x5, x19, #1
    eor x5, x5, #1
    add x5, x5, #1
    svc #0
    cbz x0, verify
    cbnz w25, fail
    cmn x0, #11
    b.ne fail
verify:
    mov x9, x19
    bl check_vectors
    mrs x9, fpcr
    cmp x9, x27
    b.ne fail
    mrs x9, fpsr
    cmp x9, x19
    b.ne fail
    mrs x9, tpidr_el0
    cmp x9, x20
    b.ne fail
    cmp sp, x21
    b.ne fail
    mov x8, #178
    svc #0
    cmp x0, x26
    b.ne fail
    cmp w25, #8
    b.eq done
    cbz w24, done
    sub w24, w24, #1
    mov x8, #124
    svc #0
    cbnz x0, fail
    b verify
done:
    add x9, x20, #8
    stlr w23, [x9]
    mov x0, #0
    mov x8, #93
    svc #0
    b fail

// Sixteen CPU-bound participants. No syscall, yield or memory fault
// between turns. A cooperative scheduler cannot complete this ring.
rotate:
    adr x10, gate
    mov w11, w19
    mov w12, w24
    mov x0, x26
    mov x1, x20
    mov x8, #0x456
1:
    cmp w19, #16
2:
    ldar w9, [x10]
    eor w9, w9, w11
    cbnz w9, 2b
    b.hs fail
    cmp x0, x26
    b.ne fail
    cmp x1, x20
    b.ne fail
    cmp x8, #0x456
    b.ne fail
    add w9, w11, #1
    stlr w9, [x10]
    add w11, w11, #16
    subs w12, w12, #1
    b.ne 1b
    ret

check_vectors:
    sub sp, sp, #512
    .irp r,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31
    str q\r, [sp,#(\r*16)]
    .endr
    mov x10, sp
    mov x11, #64
    mov x12, #0x0101010101010101
    mul x12, x12, x9
1:
    ldr x13, [x10], #8
    cmp x12, x13
    b.ne fail
    subs x11, x11, #1
    b.ne 1b
    add sp, sp, #512
    ret
// No scheduling point in the two-party rendezvous. This test can only
// finish with both vCPUs live. Each round races two hardware walks, then
// two writes to distinct words of the same shared zero-page translation.
.macro await reg
1:
    ldar w9, [\reg]
    cmp w9, w26
    b.lo 1b
    b.ne fail
.endm
parallel:
    adr x20, request
    adr x21, reply
    adr x27, childtid
    mov x26, #0
    movz x0, #0x0f00
    movk x0, #0x139, lsl #16
    add x1, x28, #65536
    adr x2, parenttid
    mov x3, x27
    mov x4, x27
    mov x8, #220
    svc #0
    cbz x0, peer
    cmp x0, #0
    b.le fail
    ldr w9, [x2]
    cmp w9, w0
    b.ne fail
    cmp w25, #17
    b.eq race_parent
    cmp w25, #9
    b.hs loans_parent
again:
    mov x0, x28
    mov x1, #4096
    mov x2, #4
    mov x8, #233
    svc #0
    cbnz x0, fail
    add w26, w26, #1
    stlr w26, [x20]
    ldr x9, [x28]
    cbnz x9, fail
    await x21
    add w26, w26, #1
    stlr w26, [x20]
    str w26, [x28]
    await x21
    ldr w9, [x28,#4]
    cmp w9, w26
    b.ne fail
    subs w23, w23, #1
    b.ne again
    cmp w25, #4
    b.eq complete
    // The peer retains a writable translation until this point. Test
    // downgrading to R, setting PROT_NONE, and removing the page.
    mov x0, x28
    mov x1, #4096
    cmp w25, #5
    cset x2, eq
    mov x8, #226
    cmp w25, #7
    b.ne 1f
    mov x8, #215
1:
    svc #0
    cbnz x0, fail
    add w26, w26, #1
    stlr w26, [x20]
    await x21
    b fail
complete:
    add w26, w26, #1
    stlr w26, [x20]
1:
    ldar w9, [x27]
    cbnz w9, 1b
    mov x0, #37
    mov x8, #93
    svc #0
    b fail
peer:
    mrs x9, tpidr_el0
    cmp x9, x27
    b.ne fail
    mov x8, #178
    svc #0
    ldr w9, [x27]
    cmp x9, x0
    b.ne fail
    cmp w25, #17
    b.eq race_peer
    cmp w25, #9
    b.hs loans_peer
peer_round:
    add w26, w26, #1
    await x20
    ldr x9, [x28]
    cbnz x9, fail
    stlr w26, [x21]
    add w26, w26, #1
    await x20
    str w26, [x28,#4]
    stlr w26, [x21]
    subs w23, w23, #1
    b.ne peer_round
    add w26, w26, #1
    await x20
    cmp w25, #4
    b.eq peer_done
    cmp w25, #5
    b.ne peer_read
    str wzr, [x28]
    b fail
peer_read:
    ldr w9, [x28]
    b fail
peer_done:
    ldr w9, [x28]
    add w9, w9, #1
    cmp w9, w26
    b.ne fail
peer_exit:
    // The exit store itself releases the parent without another syscall.
    mov x0, #0
    mov x8, #93
    svc #0
    b fail
// Hold 64 pages permanently. Mode 9 makes the peer grow seven ranges,
// mode 10 races two faults into each new range. Validate both ends of
// each page, including after replacing a hole between two live ranges.
.macro loan_pages start, end, step, op
    mov x11, #\start
1:
    add x10, x28, x11, lsl #12
    ldr x12, [x10]
    ldr x13, [x10,#4088]
    add x14, x11, x23, lsl #12
    .ifc \op,check
        cmp x12, x14
        b.ne fail
        cmp x13, x14
        b.ne fail
    .else
        cbnz x12, fail
        cbnz x13, fail
        .ifc \op,fill
            str x14, [x10]
            str x14, [x10,#4088]
        .endif
    .endif
    add x11, x11, #\step
    cmp x11, #\end
    b.lo 1b
.endm
.macro discard first, pages
    add x0, x28, #\first, lsl #12
    mov x1, #\pages
    lsl x1, x1, #12
    mov x2, #4
    mov x8, #233
    svc #0
    cbnz x0, fail
.endm
.macro signal reg
    add w26, w26, #1
    stlr w26, [\reg]
.endm
loans_parent:
    loan_pages 0,64,1,fill
loans_round:
    signal x20
    cmp w25, #11
    b.eq revoke_pending
    cmp w25, #10
    b.ne loans_wait
    loan_pages 64,512,2,fill
loans_wait:
    await x21
    loan_pages 64,512,1,check
    discard 128,64
    add x23, x23, #4096
    loan_pages 128,192,1,fill
    sub x23, x23, #4096
    signal x20
    await x21
    discard 64,448
    signal x20
    await x21
    subs w23, w23, #1
    b.ne loans_round
    cmp w25, #12
    b.eq recall_sparse
    b complete
recall_solo:
    mov w23, #0
    loan_pages 0,64,1,fill
recall_sparse:
    // Retain only two live frames in separate physical ranges. All
    // other pages are available to satisfy an asynchronous host recall.
    loan_pages 64,512,1,fill
    discard 65,383
    discard 449,63
    cmp w25, #18
    b.eq freeze_wait
    cmp w25, #14
    b.lo 1f
    mov w23, #1
    mov w25, #8
    csel w25, w25, wzr, eq
    b thread_test
recall_joined:
    mov x15, #0x1e0000
    mov w23, #0
    mov w26, #2
    b released
1:
    mov x17, x26
    mov x15, #0x1e0000
    mov w26, #1
    stlr w26, [x15]
    mov w26, #2
    // No yield, syscall or memory fault until the host has observed
    // both the partial return and the missed deadline.
released:
    await x15
    mov x26, x17
    loan_pages 64,65,1,check
    loan_pages 448,449,1,check
    discard 64,448
    loan_pages 64,512,1,zero
    cmp w25, #12
    b.eq complete
    mov x0, #37
    mov x8, #93
    svc #0
    b fail
revoke_pending:
    mov x15, #0x1e0000
    await x15
    add x0, x28, #64, lsl #12
    mov x1, #4096
    mov x2, #1
    mov x8, #226
    svc #0
    cbnz x0, fail
    signal x15
    // The peer's denied write must terminate this run.
    await x21
    b fail
loans_peer:
    add w26, w26, #1
    await x20
    cmp w25, #10
    b.eq loans_odd
    loan_pages 64,512,1,fill
    b loans_reply
loans_odd:
    loan_pages 65,512,2,fill
loans_reply:
    stlr w26, [x21]
    add w26, w26, #1
    await x20
    loan_pages 64,128,1,check
    add x23, x23, #4096
    loan_pages 128,192,1,check
    sub x23, x23, #4096
    loan_pages 192,512,1,check
    stlr w26, [x21]
    add w26, w26, #1
    await x20
    loan_pages 64,512,1,zero
    stlr w26, [x21]
    subs w23, w23, #1
    b.ne loans_peer
    add w26, w26, #1
    await x20
    b peer_exit
deadlock:
    mov x0, x28
    mov x2, #0
    svc #0
clone_failed:
    // Distinguish a slot that remained busy after a successful join.
    cmn x0, #11
    b.ne fail
    add x0, x19, #100
    mov x8, #94
    svc #0
    brk #0
fail:
    mov x0, #99
    mov x8, #94
    svc #0
    brk #0
// Stop with both CPUs idle and two distinct deadlines on CPU 0.
// After resume, memory pressure must fire before the user timeout.
freeze_wait:
    mov x15, #0x1e0000
    add x19, x15, #16
    mov x0, #1
    mov x1, x19
    mov x8, #113
    svc #0
    cbnz x0, fail
    ldp x9, x10, [x19]
    mov x11, #0xca00
    movk x11, #0x3b9a, lsl #16
    madd x12, x9, x11, x10
    mov x13, #0x6800
    movk x13, #0x989, lsl #16  // 160ms
    add x12, x12, x13
    stp xzr, x13, [x19]
    mov w26, #3
    stlr w26, [x15]
    add x0, x15, #8
    mov x1, #128
    mov x2, #0
    mov x3, x19
    mov x8, #98
    svc #0
    cmn x0, #110
    b.ne fail
    mov x0, #1
    mov x1, x19
    mov x8, #113
    svc #0
    cbnz x0, fail
    ldp x9, x10, [x19]
    madd x9, x9, x11, x10
    cmp x9, x12
    b.lo fail
    mov w26, #2
    ldar w9, [x15]
    cmp w9, w26
    b.ne fail
    mov x17, #0
    b released

// Both halves of each timespec touch a different page. The clock
// write must promote the original zero mapping without touching code.
timers:
    add x19, x28, #4088
    mov x0, #1
    adr x1, _start
    mov x8, #113
    svc #0
    cmn x0, #14
    b.ne fail
    mov x0, #0x10000
    mov x1, #0
    mov x8, #101
    svc #0
    cmn x0, #14
    b.ne fail
    mov x0, #1
    mov x1, x19
    mov x8, #113
    svc #0
    cbnz x0, fail
    mov x20, #0xca00
    movk x20, #0x3b9a, lsl #16  // 1s
    stp xzr, x20, [x19]
    mov x0, x19
    mov x1, #0
    mov x8, #101
    svc #0
    cmn x0, #22
    b.ne fail
    stp xzr, xzr, [x19]
    mov x0, x28
    mov x1, #137
    mov x2, #1
    mov x3, x19
    mov x5, #1
    mov x8, #98
    svc #0
    cmn x0, #11
    b.ne fail
    mov x0, #7
    mov x1, x19
    mov x8, #113
    svc #0
    cbnz x0, fail
    ldp x9, x10, [x19]
    mov x11, #0x4240
    movk x11, #15, lsl #16  // 1ms
    add x10, x10, x11
    cmp x10, x20
    b.lo 2f
    sub x10, x10, x20
    add x9, x9, #1
2:
    stp x9, x10, [x19]
    mov x0, #1
    mov x1, #1
    mov x2, x19
    mov x3, #0
    mov x8, #115
    svc #0
    cbnz x0, fail
    mov x0, #1
    mov x1, x19
    mov x8, #113
    svc #0
    cbnz x0, fail
    ldp x11, x12, [x19]
    cmp x11, x9
    b.lo fail
    b.hi 3f
    cmp x12, x10
    b.lo fail
3:
    mov x0, x28
    mov x1, #137
    mov x2, #0
    mov x3, x19
    mov x5, #1
    mov x8, #98
    svc #0
    cmn x0, #110
    b.ne fail
    mov x0, #0
    mov x1, x19
    mov x8, #113
    svc #0
    cbnz x0, fail
    ldr x9, [x19]
    cbz x9, fail
    mov x0, x28
    mov x1, #393
    mov x2, #0
    mov x3, x19
    mov x5, #1
    mov x8, #98
    svc #0
    cmn x0, #110
    b.ne fail
    mov x9, #50000
    stp xzr, x9, [x19]
4:
    mov x0, x19
    mov x1, #0
    mov x8, #101
    svc #0
    cbnz x0, fail
    mov x0, x28
    mov x1, #128
    mov x2, #0
    mov x3, x19
    mov x8, #98
    svc #0
    cmn x0, #110
    b.ne fail
    subs w23, w23, #1
    b.ne 4b
    mov x0, #37
    mov x8, #93
    svc #0
    b fail

// Reuse the same key and slot. On even rounds wake only after
// timeout. On odd rounds race the waiter until one side wins.
race_parent:
    add x19, x28, #4088
    add x22, x28, #8
5:
    mov x9, #50000
    tbz w23, #0, 6f
    tbnz w23, #1, 6f
    lsl x9, x9, #6
6:
    stp xzr, x9, [x19]
    signal x20
    mov x0, x28
    mov x1, #128
    mov x2, #0
    mov x3, x19
    mov x8, #98
    svc #0
    stlr w26, [x22]
    await x21
    ldr w9, [x28,#4]
    cmp w9, #1
    b.hi fail
    b.eq 7f
    cmn x0, #110
    b.ne fail
    b 8f
7:
    cbnz x0, fail
    tbz w23, #0, fail
8:
    subs w23, w23, #1
    b.ne 5b
    b complete

race_peer:
    add x22, x28, #8
5:
    add w26, w26, #1
    await x20
    tbnz w23, #0, 6f
    await x22
6:
    mov x0, x28
    mov x1, #129
    mov x2, #1
    mov x8, #98
    svc #0
    cbnz x0, 7f
    ldar w9, [x22]
    cmp w9, w26
    b.ne 6b
7:
    str w0, [x28,#4]
    stlr w26, [x21]
    subs w23, w23, #1
    b.ne 5b
    add w26, w26, #1
    await x20
    b peer_exit
.data
.balign 8
.ascii "M5thread"
config: .word 8, 4, 0
.balign 8
gate: .word 0
ready: .word 0
.balign 64
request: .word 0
.balign 64
reply: .word 0
parenttid: .word 0
childtid: .word 0
