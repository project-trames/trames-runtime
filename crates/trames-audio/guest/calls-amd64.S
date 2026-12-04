/* SPDX-License-Identifier: GPL-3.0-or-later */
.text
.p2align 4
.hidden trames_audio_call
.global trames_audio_call
.type trames_audio_call,@function
trames_audio_call:
    movl $0x10008, %r10d
    movl $1, %r11d
    .byte 0x0f, 0x0b, 0x54, 0x52 /* UD2 + TR marker */
    ret
.size trames_audio_call,.-trames_audio_call
.section .note.GNU-stack,"",@progbits
