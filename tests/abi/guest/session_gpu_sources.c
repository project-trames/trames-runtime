// SPDX-License-Identifier: GPL-3.0-or-later
// Real driver completions on one device. Only the final member of each
// wait-all should require another monitor request from the waiting task.
#include "arm_probe.h"
#include "session_vk.h"
static word dev, queue, timeline[3], fences[3];
static unsigned char stack[16384] __attribute__((aligned(16)));
static int joined, phase;

extern long spawn(word, void *, word, word, int *);
#ifdef __x86_64__
asm(".global spawn\nspawn:\n mov %r8,%r10\n mov %rcx,%r8\n mov $56,%eax\n syscall\n"
    "test %rax,%rax\n jnz 1f\n call peer\n ud2\n1: ret\n");
#else
asm(".global spawn\nspawn:\n mov x8,#220\n svc 0\n cbnz x0,1f\n b peer\n1: ret\n");
#endif
static int produce(void) {
    word submit[7] = {0};
    while (!__atomic_load_n(&phase, __ATOMIC_ACQUIRE)) {
        long rc = six(98, &phase, 128, 0, 0, 0, 0);
        check(rc == 0 || rc == -11 || rc == -4);
    }
    // Unrelated object, partial progress on a member, then both targets.
    for (word i = 1; i <= 4; ++i) {
        check(!later());
        VK(118, dev, timeline[2], i);
    }
    check(!later());
    VK(118, dev, timeline[0], 1);
    check(!later());
    VK(118, dev, timeline[0], 2);
    check(!later());
    VK(118, dev, timeline[1], 2);
    while (__atomic_load_n(&phase, __ATOMIC_ACQUIRE) == 1) {
        long rc = six(98, &phase, 128, 1, 0, 0, 0);
        check(rc == 0 || rc == -11 || rc == -4);
    }
    for (int i = 2; i >= 0; --i) {
        check(!later());
        VK(56, dev, queue, PTR(submit), 1, fences[i]);
    }
    return 0;
}
void peer(void) {
    int rc = produce();
    call(rc ? 94 : 93, rc, 0, 0);
    __builtin_unreachable();
}
static void advance(int value) {
    __atomic_store_n(&phase, value, __ATOMIC_RELEASE);
    call(98, &phase, 129, 1);
}
int main(void) {
    word instance, physical, bridge, values[2] = {2, 2};
    unsigned count = 1, families[256][6];
    VK(1, PTR(&instance));
    VK(3, instance, PTR(&count), PTR(&physical));
    count = 256;
    VK(6, physical, PTR(&count), PTR(families));
    unsigned family = 0;
    while (family < count && !(families[family][0] & 2)) ++family;
    check(family < count);
    VK(8, physical, family, PTR(&dev), 0, 0, 10);
    VK(200, dev, PTR(&bridge));
    check(bridge & 2);
    VK(10, dev, family, 0, PTR(&queue));
    for (int i = 0; i < 3; ++i) {
        VK(54, dev, PTR(&timeline[i]), 1, 0);
        VK(48, dev, 0, PTR(&fences[i]));
    }
    joined = 1;
    check(spawn(0x210f00, stack + sizeof stack, 0, 0, &joined) > 0);
    advance(1);
    VK(202, dev, PTR(timeline), PTR(values), 2, 0, 2000000000ul);
    advance(2);
    VK(201, dev, PTR(fences), 2, 1, 2000000000ul);
    while (__atomic_load_n(&joined, __ATOMIC_ACQUIRE)) {
        long rc = six(98, &joined, 0, 1, 0, 0, 0);
        check(rc == 0 || rc == -11 || rc == -4);
    }
    for (int i = 0; i < 3; ++i) {
        word value = 0;
        VK(117, dev, timeline[i], PTR(&value));
        check(value == (i == 2 ? 4ul : 2ul));
        VK(51, dev, fences[i]);
        VK(55, dev, timeline[i]);
        VK(49, dev, fences[i]);
    }
    VK(9, dev);
    VK(2, instance);
    return 0;
}
