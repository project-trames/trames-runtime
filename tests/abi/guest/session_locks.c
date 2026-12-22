// SPDX-License-Identifier: GPL-3.0-or-later
// A sibling editing an unrelated VMA cannot invalidate a resident struct flock.
#include "arm_probe.h"
#include "session_spawn.h"

static int ready, stop, joined = 1;
static char stack[16384] __attribute__((aligned(16)));
struct range { short kind, whence; int pad; long start, len; int pid, end; };
_Static_assert(sizeof(struct range) == 32, "LP64 flock");

__attribute__((used, noreturn))
void peer(word page) {
    unsigned n = 0;
    do {
        if (call(226, page, 4096, (n & 1) ? 3 : 1)) {
            call(94, 201, 0, 0);
            __builtin_unreachable();
        }
        if (++n == 1) {
            __atomic_store_n(&ready, 1, __ATOMIC_RELEASE);
            call(98, &ready, 129, 1);
        }
    } while (!__atomic_load_n(&stop, __ATOMIC_ACQUIRE));
    call(93, 0, 0, 0);
    __builtin_unreachable();
}

static int changed(int *address, int value, int op) {
    while (__atomic_load_n(address, __ATOMIC_ACQUIRE) == value) {
        long r = six(98, address, op, value, 0, 0, 0);
        if (r && r != -11 && r != -4) return 0;
    }
    return 1;
}

int main(void) {
    long fd = call(279, "locks", 0, 0);
    long pages = six(222, 0, 3 * 4096, 3, 0x22, -1, 0);
    check(fd >= 0 && pages > 0);
    struct range local, *cross = (void *)(pages + 4096 - 16);
    for (int query = 5; query <= 36; query += 31) {
        for (int cmd = query; cmd <= query + 2; ++cmd) {
            check(call(25, -1, cmd, 0) == -9);
            check(call(25, fd, cmd, 0) == -14);
        }
        *cross = (struct range){.kind = 2};
        check(!call(226, pages, 8192, 1));
        // Linux accepts F_UNLCK for OFD_GETLK and attempts copyout.
        check(call(25, fd, query, cross) == (query == 5 ? -22 : -14));
        check(!call(226, pages, 8192, 3));
        if (query == 36) check(!call(25, fd, query, cross) && cross->kind == 2);
        cross->kind = 1;
        check(!call(226, pages, 8192, 1));
        check(call(25, fd, query, cross) == -14);
        check(!call(25, fd, query + 1, cross));
        check(!call(226, pages, 8192, 3));
        cross->kind = 2;
        check(!call(25, fd, query + 2, cross));
    }

    for (int cmd = 36; cmd <= 38; ++cmd) {
        *cross = (struct range){.kind = 1, .start = __LONG_MAX__, .len = 2, .pid = 1};
        check(call(25, fd, cmd, cross) == -75);
        cross->len = 1;
        check(call(25, fd, cmd, cross) == -22);
    }

    check(spawn(0x210f00, stack + sizeof stack, 0, 0, &joined, pages + 8192) > 0);
    check(changed(&ready, 0, 128));
    for (unsigned i = 0; i < 4096; ++i) {
        struct range *r = i & 1 ? cross : &local;
        int query = i & 2 ? 36 : 5;
        *r = (struct range){.kind = 1, .start = 120, .len = 1};
        check(!call(25, fd, query, r) && r->kind == 2);
        for (int cmd = query + 1; cmd <= query + 2; ++cmd) {
            r->kind = cmd == query + 1;
            check(!call(25, fd, cmd, r));
            r->kind = 2;
            check(!call(25, fd, cmd, r));
        }
    }
    __atomic_store_n(&stop, 1, __ATOMIC_RELEASE);
    check(changed(&joined, 1, 0));
    check(!call(215, pages, 3 * 4096, 0));
    closefd(fd);
    return 0;
}
