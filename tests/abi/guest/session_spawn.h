// SPDX-License-Identifier: GPL-3.0-or-later
extern long spawn(word, void *, word, word, int *, word);
#ifdef __x86_64__
asm(".global spawn\nspawn:\n mov %r8,%r10\n mov %rcx,%r8\n mov $56,%eax\n syscall\n"
    "test %rax,%rax\n jnz 1f\n mov %r9,%rdi\n call peer\n ud2\n1: ret\n");
#else
asm(".global spawn\nspawn:\n mov x8,#220\n svc 0\n cbnz x0,1f\n mov x0,x5\n b peer\n1: ret\n");
#endif
