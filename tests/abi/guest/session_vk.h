// SPDX-License-Identifier: GPL-3.0-or-later
struct result { word value, fallback; };
extern struct result trames_vulkan_call(word, const word *, word);
#ifdef __x86_64__
asm(".text\n.p2align 4\ntrames_vulkan_call:\n"
    "movl $0x10006,%r10d\n movl $1,%r11d\n .byte 0x0f,0x0b,0x54,0x52\n ret\n");
#else
asm(".text\n.p2align 2\ntrames_vulkan_call:\n"
    "movz x16,#6\n movk x16,#1,lsl #16\n movz x17,#1\n hlt #0x5452\n ret\n");
#endif
#define PTR(x) ((word)(x))
#define VK(op,...) check(trames_vulkan_call(op,(word[16]){__VA_ARGS__},128).value==0)
