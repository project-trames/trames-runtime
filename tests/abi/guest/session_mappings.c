// SPDX-License-Identifier: GPL-3.0-or-later
// One anonymous range spans all three directory boundaries. Editing the
// middle must not drop unrelated translations or retain stale private bytes.
#include "arm_probe.h"

enum { PAGE = 4096, HALF = 256, SIZE = 2 * HALF * PAGE, ROUNDS = 32 };

// The child has no syscall between populating its writable translation
// and checking the result of the parent's discard. It may be running,
// preempted or migrating. Race the last withdrawal against its exit.
static unsigned ready, released;
static volatile unsigned *shared_page;
__attribute__((noinline, noreturn)) static void peer(void) {
    unsigned failed = 0;
    for (unsigned i = 1; i <= ROUNDS; ++i) {
        *shared_page = i;
        __atomic_store_n(&ready, i, __ATOMIC_RELEASE);
        if (i == ROUNDS) break;
        while (__atomic_load_n(&released, __ATOMIC_ACQUIRE) != i) {}
        failed |= *shared_page;
    }
    call(93, failed != 0, 0, 0);
    __builtin_unreachable();
}

static int active_withdrawal(void) {
    long region = six(222, 0, SIZE, 3, 0x22, -1, 0);
    check(region > 0);
    shared_page = (void *)region;
    long child = six(220, 0x111, region + SIZE, 0, 0, 0, 0);
    check(child >= 0);
    if (!child) peer();
    for (unsigned i = 1; i <= ROUNDS; ++i) {
        while (__atomic_load_n(&ready, __ATOMIC_ACQUIRE) != i) {}
        check(*shared_page == i && !call(233, region, PAGE, 4));
        check(!*shared_page);
        __atomic_store_n(&released, i, __ATOMIC_RELEASE);
    }
    check(reap(child) && !*shared_page);
    check(!call(215, region, SIZE, 0));
    return 0;
}

// Exercise a file range smaller than the large-VMA cutoff, with a nonzero
// origin and a split before either alias has resolved any file page.
static int file_aliases(void) {
    enum { N = 127, LEN = N * PAGE, SPLIT = 47 };
    long fd = call(279, "mapped-range", 0, 0);
    check(fd >= 0 && !call(46, fd, LEN + PAGE, 0));
    long a = six(222, 0, LEN, 3, 1, fd, PAGE);
    long b = six(222, 0, LEN, 3, 2, fd, PAGE);
    check(a > 0 && b > 0 && a != b);
    check(!call(226, a + SPLIT * PAGE, PAGE, 1));
    check(!call(57, fd, 0, 0));
    volatile unsigned char *shared = (void *)a, *private_map = (void *)b;
    for (int i = N - 1; i >= 0; --i) {
        if (i != SPLIT) shared[i * PAGE] = i + 1;
    }
    check(shared[SPLIT * PAGE] == 0);
    check(!call(226, a + SPLIT * PAGE, PAGE, 3));
    shared[SPLIT * PAGE] = SPLIT + 1;
    for (int i = 0; i < N; ++i) check(private_map[i * PAGE] == i + 1);
    private_map[PAGE] = 213;
    long child = six(220, 17, 0, 0, 0, 0, 0);
    check(child >= 0);
    if (!child) {
        check(private_map[PAGE] == 213 && shared[PAGE] == 2);
        shared[PAGE] = 129;
        private_map[PAGE] = 55;
        call(93, 0, 0, 0);
        __builtin_unreachable();
    }
    check(reap(child) && shared[PAGE] == 129 && private_map[PAGE] == 213);
    check(!call(215, a, LEN, 0) && !call(215, b, LEN, 0));
    return 0;
}

int main(void) {
    const long middle = 1L << 40;
    const long start = middle - HALF * PAGE;
    volatile unsigned char *p = (void *)start;
    check(six(222, start, SIZE, 3, 0x32, -1, 0) == start);
    for (int i = 0; i < 2 * HALF; ++i)
        p[i * PAGE] = i % 251 + 1;
    for (int round = 0; round < ROUNDS; ++round) {
        const long changed = middle - PAGE;
        check(!call(226, changed, 2 * PAGE, 1));
        for (int i = 0; i < 2 * HALF; ++i)
            check(p[i * PAGE] == i % 251 + 1);
        check(!call(215, changed, 2 * PAGE, 0));
        check(six(222, changed, 2 * PAGE, 3, 0x32, -1, 0) == changed);
        for (int i = HALF - 1; i <= HALF; ++i) {
            check(p[i * PAGE] == 0);
            p[i * PAGE] = i % 251 + 1;
        }
    }
    // Private and shared pages in the same tree across a fork. Exercise
    // read-to-write promotion and replacement of an existing shared token.
    const long at = middle + 4 * PAGE;
    check(six(222, at, PAGE, 3, 0x31, -1, 0) == at);
    volatile unsigned char *shared = (void *)at;
    check(!*shared);
    *shared = 71;
    long child = six(220, 17, 0, 0, 0, 0, 0);
    check(child >= 0);
    if (!child) {
        check(*shared == 71 && p[0] == 1);
        // A task sharing this child mm exits without writing its tid
        // address. The kernel's clear_child_tid is the first store to
        // this inherited page. The waiting owner must see zero on reap.
        volatile unsigned *tid = (void *)(start + 2 * PAGE);
        check(*tid == 3);
        long stack = six(222, 0, 4 * PAGE, 3, 0x22, -1, 0);
        check(stack > 0);
        // CLONE_VM | CLONE_CHILD_CLEARTID | SIGCHLD. The unused TLS
        // argument and child_tid trade places on amd64 and arm64.
        long task = six(220, 0x200111, stack + 4 * PAGE, 0, tid, tid, 0);
        check(task >= 0);
        if (!task) {
            call(93, 0, 0, 0);
            __builtin_unreachable();
        }
        check(reap(task));
        check(*tid == 0);
        check(!call(215, stack, 4 * PAGE, 0));
        p[0] = 29;
        *shared = 83;
        return 0;
    }
    check(reap(child));
    check(p[0] == 1 && p[2 * PAGE] == 3 && *shared == 83);
    check(six(222, at, PAGE, 3, 0x32, -1, 0) == at);
    check(!*shared);
    check(!call(215, start, SIZE, 0));
    int result = active_withdrawal();
    return result ? result : file_aliases();
}
