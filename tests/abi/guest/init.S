// SPDX-License-Identifier: GPL-3.0-or-later
// Standalone Linux amd64 binary. No probe calls, custom ports, memory
// addresses supplied by the runner, or dependencies on a particular PID.
.intel_syntax noprefix
.global _start
_start:
    cmp qword ptr [rsp], 1
    jne fail
    mov eax, 39
    syscall
    test eax, eax
    jle fail
    mov r12d, eax
    mov eax, 186
    syscall
    cmp eax, r12d
    jne fail
    mov eax, 32
    mov edi, 1
    syscall
    test eax, eax
    js fail
    mov r12d, eax
    mov eax, 3
    syscall
    test eax, eax
    jne fail
    mov eax, 1
    lea rsi, [rip + message]
    mov edx, 7
    syscall
    cmp rax, -9
    jne fail
    mov edi, r12d
    mov esi, 0x10000
    mov eax, 1
    syscall
    cmp rax, -14
    jne fail
    mov eax, 1
    lea rsi, [rip + message]
    syscall
    cmp eax, 7
    jne fail
    mov eax, 1
    lea rsi, [rip + suffix]
    mov edx, 5
    syscall
    cmp eax, 5
    jne fail
    mov eax, 3
    syscall
    test eax, eax
    jne fail
    mov edi, 37
    jmp done
fail:
    mov edi, 99
done:
    mov eax, 231
    syscall
    ud2
message:
    .ascii "Trames "
.data
suffix:
    .ascii "init\n"
