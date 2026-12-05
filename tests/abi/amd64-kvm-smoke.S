/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Hardware fixture: the same library monitor plus a bounded ring-3 program. */
#include "../../crates/trames-x86_64/src/monitor.S"
.org 0x1000, 0x90
user_entry:
    std
    movq $39, %rax
.org 0x1180, 0x90
    syscall
    cmpq $42, %rax
    jne user_fail
    pushfq
    popq %rax
    testq $0x400, %rax
    jz user_fail
    cld
    movq $39, %rax
.org 0x1280, 0x90
    syscall
    cmpq $43, %rax
    jne user_fail
.org 0x1300, 0x90
    /* Must fault: the mailbox has a supervisor-only PTE. */
    movabsq $(VIRTUAL_BASE + MAILBOX_OFFSET), %rax
.org 0x1310, 0x90
    movq (%rax), %rax
    ud2
.org 0x1380, 0x90
user_fail:
    ud2
