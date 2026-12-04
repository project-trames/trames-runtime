/* SPDX-License-Identifier: GPL-3.0-or-later */
.text
.p2align 4
.hidden trames_video_call
.global trames_video_call
.type trames_video_call,@function
trames_video_call:
    movl $0x10007, %r10d
    movl $1, %r11d
    .byte 0x0f, 0x0b, 0x54, 0x52 /* UD2 + TR marker */
    ret
.size trames_video_call,.-trames_video_call
.section .note.GNU-stack,"",@progbits
