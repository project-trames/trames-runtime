// SPDX-License-Identifier: GPL-3.0-or-later
// Run the identical ELF on Linux and a resident Session. The two WAKE_OP
// directions contend on the same pair. Missing or replayed updates change
// the final counters. The PI word protects a separate, non-atomic increment.
#include "arm_probe.h"
#include "session_spawn.h"

enum { workers = 4, rounds = 128, private = 128 };
static unsigned char stacks[workers][16384] __attribute__((aligned(16)));
static int joined[workers], start, pair[2], pi, total;
static struct node { word next; unsigned owner; } nodes[workers][2];
static struct head { word next, offset, pending; } heads[workers];

static void require(int ok, int line) {
    if (!ok) {
        call(94, line, 0, 0);
        __builtin_unreachable();
    }
}
#define must(ok) require((ok), __LINE__)

__attribute__((used,noreturn))
void peer(word id) {
    unsigned tid = call(178, 0, 0, 0);
    struct head *head = &heads[id];
    struct node *list = nodes[id];
    // Process the linked first word and the pending second word exactly once.
    list[0].next = (word)&list[1];
    list[1].next = (word)head;
    list[0].owner = list[1].owner = tid | 0x80000000u;
    *head = (struct head){ (word)list, __builtin_offsetof(struct node, owner), (word)&list[1] };
    must(!call(99, head, sizeof *head, 0));
    while (!__atomic_load_n(&start, __ATOMIC_ACQUIRE)) {
        long rc = call(98, &start, private, 0);
        must(rc == 0 || rc == -11 || rc == -4);
    }
    for (unsigned i = 0; i < rounds; ++i) {
        unsigned a = (i + id) & 1;
        must(!six(98, &pair[a], private | 5, 1, 1, &pair[!a], 0x10001000));
        must(!call(98, &pi, private | 6, 0));
        must(((unsigned)pi & 0x3fffffff) == tid);
        ++total;
        must(!call(98, &pi, private | 7, 0));
    }
    call(93, 0, 0, 0);
    __builtin_unreachable();
}

int main(void) {
    for (int i = 0; i < workers; ++i) {
        joined[i] = 1;
        check(spawn(0x210f00, stacks[i] + sizeof stacks[i], 0, 0, &joined[i], i) > 0);
    }
    __atomic_store_n(&start, 1, __ATOMIC_RELEASE);
    check(call(98, &start, private | 1, workers) >= 0);
    for (int i = 0; i < workers; ++i) {
        while (__atomic_load_n(&joined[i], __ATOMIC_ACQUIRE)) {
            long rc = call(98, &joined[i], 0, 1);
            check(rc == 0 || rc == -11 || rc == -4);
        }
        check(nodes[i][0].owner == 0xc0000000u);
        check(nodes[i][1].owner == 0xc0000000u);
    }
    check(!pi && total == workers * rounds);
    check(pair[0] == workers * rounds / 2 && pair[1] == pair[0]);
    return 0;
}
