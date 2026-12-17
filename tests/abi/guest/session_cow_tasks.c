// SPDX-License-Identifier: GPL-3.0-or-later
// Measure the same stores with one or two tasks in this mm and one or
// two processes retaining the original bytes. No unrelated task writes
// the range. The two holders use separate pipes and both must exit cleanly.
#include "arm_probe.h"

enum { PAGE = 4096, PAGES = 512 };
static unsigned char token = 1, reply[3];
static volatile int receive, announce;
static volatile unsigned char *shared;
static unsigned ready_page, written_page;

// Use only the new stack and the shared address space after CLONE_VM.
__attribute__((noinline, noreturn)) static void sleeping_reader(void) {
    unsigned failed = 0;
    for (int i = 0; i < PAGES; ++i)
        failed |= shared[i * PAGE] != i % 251 + 1;
    long sent = call(64, announce, &token, 1);
    long got = call(63, receive, reply + 1, 1);
    for (int i = 0; i < PAGES; ++i)
        failed |= shared[i * PAGE] != 0;
    call(93, failed || sent != 1 || got != 1, 0, 0);
    __builtin_unreachable();
}

// Keep a second walker in user mode with a read-only translation. Each
// release orders its next load after the writer changed physical storage.
enum { ACTIVE = 32 };
__attribute__((noinline, noreturn)) static void active_reader(void) {
    unsigned failed = 0;
    for (unsigned i = 1; i <= ACTIVE; ++i) {
        failed |= shared[i * PAGE] != 17;
        __atomic_store_n(&ready_page, i, __ATOMIC_RELEASE);
        while (__atomic_load_n(&written_page, __ATOMIC_ACQUIRE) != i) {}
        failed |= shared[i * PAGE] != 42;
    }
    call(93, failed != 0, 0, 0);
    __builtin_unreachable();
}

static int race(void) {
    int holder[2];
    check(!call(59, holder, 0, 0));
    long size = (ACTIVE + 9) * PAGE;
    long base = six(222, 0, size, 3, 0x22, -1, 0);
    check(base > 0);
    shared = (void *)base;
    for (unsigned i = 1; i <= ACTIVE; ++i) shared[i * PAGE] = 17;
    long owner = six(220, 17, 0, 0, 0, 0, 0);
    check(owner >= 0);
    if (!owner) {
        check(call(63, holder[0], reply, 1) == 1);
        for (unsigned i = 1; i <= ACTIVE; ++i) check(shared[i * PAGE] == 17);
        call(93, 0, 0, 0);
        __builtin_unreachable();
    }
    long reader = six(220, 0x111, base + size, 0, 0, 0, 0);
    check(reader >= 0);
    if (!reader) active_reader();
    for (unsigned i = 1; i <= ACTIVE; ++i) {
        while (__atomic_load_n(&ready_page, __ATOMIC_ACQUIRE) != i) {}
        shared[i * PAGE] = 42;
        __atomic_store_n(&written_page, i, __ATOMIC_RELEASE);
    }
    check(reap(reader));
    check(call(64, holder[1], &token, 1) == 1 && reap(owner));
    closefd(holder[0]);
    closefd(holder[1]);
    check(!call(215, base, size, 0));
    return 0;
}

static word time_ns(void) {
    struct duration t;
    if (call(113, 1, &t, 0)) return 0;
    return t.sec * 1000000000UL + t.sub;
}

static int measure(int peer, int last) {
    int holder[2], block[2], ready[2];
    check(!call(59, holder, 0, 0));
    check(!call(59, block, 0, 0));
    check(!call(59, ready, 0, 0));
    long stack = six(222, 0, 8 * PAGE, 3, 0x22, -1, 0);
    long addr = six(222, 0, PAGES * PAGE, 3, 0x22, -1, 0);
    check(addr > 0 && stack > 0);
    volatile unsigned char *p = (void *)addr;
    for (int i = 0; i < PAGES; ++i) p[i * PAGE] = i % 251 + 1;
    long owner = six(220, 17, 0, 0, 0, 0, 0);
    check(owner >= 0);
    if (!owner) {
        check(call(63, holder[0], reply, 1) == 1);
        for (int i = 0; i < PAGES; ++i) check(p[i * PAGE] == i % 251 + 1);
        call(93, 0, 0, 0);
        __builtin_unreachable();
    }
    long task = 0;
    if (peer) {
        shared = p;
        receive = block[0];
        announce = ready[1];
        task = six(220, 0x111, stack + 8 * PAGE, 0, 0, 0, 0);
        check(task >= 0);
        if (!task) sleeping_reader();
        check(call(63, ready[0], reply + 2, 1) == 1);
    }
    // Establish read mappings while the other process still owns its copy.
    for (int i = 0; i < PAGES; ++i) check(p[i * PAGE] == i % 251 + 1);
    if (last) check(call(64, holder[1], &token, 1) == 1 && reap(owner));
    word start = time_ns();
    for (int i = 0; i < PAGES; ++i) p[i * PAGE] = 0;
    word wrote = time_ns();
    for (int i = 0; i < PAGES; ++i) check(!p[i * PAGE]);
    word read = time_ns();
    check(start && wrote >= start && read >= wrote);
    if (peer) check(call(64, block[1], &token, 1) == 1 && reap(task));
    if (!last) check(call(64, holder[1], &token, 1) == 1 && reap(owner));
    word row[] = {peer, last, wrote - start, read - wrote};
    check(call(64, 1, row, sizeof row) == sizeof row);
    check(!call(215, addr, PAGES * PAGE, 0) && !call(215, stack, 8 * PAGE, 0));
    for (int i = 0; i < 2; ++i) {
        closefd(holder[i]);
        closefd(block[i]);
        closefd(ready[i]);
    }
    return 0;
}

int main(void) {
    for (int i = 0; i < 4; ++i) {
        int status = measure(i / 2, i % 2);
        if (status) return status;
    }
    return race();
}
