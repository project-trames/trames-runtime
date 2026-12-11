/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Original guest bytes, copied into canonical Runtime RX memory. */
.section .rodata.trames_amd64_probe,"a",@progbits
.balign 16
.global trames_amd64_probe_start, trames_amd64_probe_resume, trames_amd64_probe_end
.hidden trames_amd64_probe_start, trames_amd64_probe_resume, trames_amd64_probe_end
trames_amd64_probe_start:
    movq %rax, %r9
    movl $39, %eax
    syscall
trames_amd64_probe_resume:
    jmp trames_amd64_probe_start
trames_amd64_probe_end:

.balign 16
.global trames_amd64_memory_start, trames_amd64_memory_ro, trames_amd64_memory_hole
.global trames_amd64_memory_store
.global trames_amd64_memory_private, trames_amd64_memory_end
.hidden trames_amd64_memory_start, trames_amd64_memory_ro, trames_amd64_memory_hole
.hidden trames_amd64_memory_store, trames_amd64_memory_private, trames_amd64_memory_end
trames_amd64_memory_start:
    incq (%rdi)
    movl $39, %eax
    syscall
trames_amd64_memory_ro:
    movq (%rdi), %rsi
trames_amd64_memory_store:
    movq %rsi, 4096(%rdi)
    movl $39, %eax
    syscall
trames_amd64_memory_hole:
    movq 8192(%rdi), %rdx
trames_amd64_memory_private:
    movq (%rbx), %rsi
    ud2
trames_amd64_memory_end:

.balign 16
.global trames_amd64_busy_start, trames_amd64_busy_branch, trames_amd64_busy_end
.hidden trames_amd64_busy_start, trames_amd64_busy_branch, trames_amd64_busy_end
trames_amd64_busy_start:
    incq %r12
trames_amd64_busy_branch:
    jmp trames_amd64_busy_start
trames_amd64_busy_end:
