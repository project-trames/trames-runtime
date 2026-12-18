// SPDX-License-Identifier: GPL-3.0-or-later
// Four CLONE_VM tasks race first touches and permissions on the same leaves.
// All data and synchronization are local. No disk, display or network grant.
#include "arm_probe.h"

enum { LANES = 4, PAGE = 4096, PAGES = 513, SIZE = PAGE * PAGES };
static unsigned char stacks[LANES][16384] __attribute__((aligned(16)));
static int joined[LANES], phase, finished;
static volatile unsigned char *shared, *private;

extern long spawn(word, void *, word, word, int *, word);
#ifdef __x86_64__
asm(".global spawn\nspawn:\n mov %r8,%r10\n mov %rcx,%r8\n mov $56,%eax\n syscall\n"
    "test %rax,%rax\n jnz 1f\n mov %r9,%rdi\n call peer\n ud2\n1: ret\n");
#else
asm(".global spawn\nspawn:\n mov x8,#220\n svc 0\n cbnz x0,1f\n mov x0,x5\n b peer\n1: ret\n");
#endif

static void require(int ok, int line) {
    if (!ok) {
        call(94, line, 0, 0);
        __builtin_unreachable();
    }
}
#define must(ok) require((ok), __LINE__)
static void await_count(int *p, int n) {
    for (;;) {
        int value = __atomic_load_n(p, __ATOMIC_ACQUIRE);
        if (value >= n) return;
        long rc = six(98, p, 128, value, 0, 0, 0);
        must(rc == 0 || rc == -11 || rc == -4);
    }
}
static void advance(int *p) {
    __atomic_add_fetch(p, 1, __ATOMIC_ACQ_REL);
    must(call(98, p, 129, LANES) >= 0);
}

static void visit(int lane, int step) {
    for (int i = 0; i < PAGES; i++) {
        int offset = i * PAGE + lane;
        unsigned char old = (unsigned char)(1 + lane + i % 211);
        if (step == 1) {
            must(shared[offset] == 0 && private[offset] == 0);
            shared[offset] = old;
            private[offset] = old;
        } else {
            must(shared[offset] == old);
            must(private[offset] == (step == 2 ? old : 0));
            if (step == 3) private[offset] = old;
        }
    }
}

void peer(word lane) __attribute__((noreturn));
void peer(word lane) {
    for (int step = 1; step <= 3; ++step) {
        await_count(&phase, step);
        visit(lane, step);
        advance(&finished);
    }
    call(93, 0, 0, 0);
    __builtin_unreachable();
}

static void run(int step) {
    advance(&phase);
    visit(0, step);
    await_count(&finished, step * (LANES - 1));
}

int main(void) {
    long fd = call(279, "mm", 1, 0);
    check(fd >= 0 && !call(46, fd, SIZE, 0));
    long file = six(222, 0, SIZE, 3, 1, fd, 0);
    long anon = six(222, 0, SIZE, 3, 0x22, -1, 0);
    check(file > 0 && anon > 0);
    shared = (void *)file;
    private = (void *)anon;
    for (int i = 1; i < LANES; i++) {
        joined[i] = 1;
        check(spawn(0x210f00, stacks[i] + sizeof stacks[i], 0, 0, &joined[i], i) > 0);
    }
    run(1);
    // Retire write permission and verify the file through a separate read.
    check(!call(226, file, SIZE, 1));
    for (int i = 0; i < PAGES; i++) {
        unsigned char bytes[LANES];
        check(four(67, fd, bytes, LANES, i * PAGE) == LANES);
        for (int j = 0; j < LANES; j++) check(bytes[j] == 1 + j + i % 211);
    }
    run(2);
    // A private child write must leave every parent's lane unchanged.
    long child = six(220, 17, 0, 0, 0, 0, 0);
    check(child >= 0);
    if (!child) {
        for (int i = 0; i < PAGES; i++) private[i * PAGE] = 255;
        return 0;
    }
    check(reap(child));
    visit(0, 2);
    // Reuse the same VA after dropping the old mapping and its physical pins.
    check(!call(215, anon, SIZE, 0));
    check(six(222, anon, SIZE, 3, 0x32, -1, 0) == anon);
    run(3);
    for (int i = 1; i < LANES; i++) {
        while (__atomic_load_n(&joined[i], __ATOMIC_ACQUIRE)) {
            long rc = six(98, &joined[i], 0, 1, 0, 0, 0);
            check(rc == 0 || rc == -11 || rc == -4);
        }
    }
    for (int i = 0; i < LANES; i++) visit(i, 2);
    check(!call(215, file, SIZE, 0) && !call(215, anon, SIZE, 0));
    closefd(fd);
    return 0;
}
