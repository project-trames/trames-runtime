// SPDX-License-Identifier: GPL-3.0-or-later
// Same ELF for native Linux and all Session backends. Use session_handoff.configure
// to set the operation, timed iterations and unrelated fds / mappings. Untimed
// setup, warmup, reporting and shutdown are identical for a pair of trip counts.
#include "arm_probe.h"
#include "session_spawn.h"

enum { PID, READ, COPY_ZERO, COPY_ONE, PIPE_READY, PIPE_WAIT };
static volatile struct {
    char tag[8];
    unsigned op, rounds, fds, maps;
} config = { {'T','a','s','k','C','o','s','t'}, PID, 8192, 0, 0 };

static int a[2], b[2], joined = 1;
static unsigned char stack[16384] __attribute__((aligned(16)));

static word clock_ns(long id) {
    struct duration t;
    if (call(113, id, &t, 0)) {
        call(94, 201, 0, 0);
        __builtin_unreachable();
    }
    return t.sec * 1000000000UL + t.sub;
}

__attribute__((used,noreturn))
void peer(word count) {
    word value;
    for (word i = 0; i < count; i++) {
        if (call(63, a[0], &value, 8) != 8 || call(64, b[1], &value, 8) != 8) {
            call(94, 202, 0, 0);
            __builtin_unreachable();
        }
    }
    call(93, 0, 0, 0);
    __builtin_unreachable();
}

int main(void) {
    const unsigned op = config.op, warm = 128;
    const word rounds = config.rounds;
    word allowed[16] = {};
    check(op <= PIPE_WAIT && call(123, 0, sizeof allowed, allowed) > 0 && allowed[0]);
    word first = allowed[0] & -allowed[0];
    check(call(122, 0, sizeof first, &first) == 0);
    for (unsigned i = 0; i < config.fds; i++) check(call(19, 0, 0, 0) >= 0);
    for (unsigned i = 0; i < config.maps; i++)
        check(six(222, 0, 4096, 1 + (i & 1), 0x22, -1, 0) > 0);
    long pid = call(172, 0, 0, 0);
    long input = call(279, "in", 0, 0), output = call(279, "out", 0, 0);
    check(pid > 0 && input >= 0 && output >= 0);
    check(call(64, input, "abcdefgh", 8) == 8 && call(64, output, "--", 2) == 2);
    check(!call(59, a, 0, 0) && !call(59, b, 0, 0));
    if (op == PIPE_WAIT)
        check(spawn(0x210f00, stack + sizeof stack, 0, 0, &joined, warm + rounds) > 0);

    word wall = 0, cpu = 0;
    for (unsigned pass = 0; pass < 2; ++pass) {
        word count = pass ? rounds : warm;
        wall = clock_ns(1);
        cpu = clock_ns(3);
        for (word i = 0; i < count; ++i) {
            word value = 0;
            if (op == PID) {
                check(call(172, 0, 0, 0) == pid);
            } else if (op == READ) {
                check(four(67, input, &value, 8, 0) == 8 && value == 0x6867666564636261UL);
            } else if (op == COPY_ZERO || op == COPY_ONE) {
                long from = i & 1, to = from, n = op == COPY_ONE;
                check(six(285, input, &from, output, &to, n, 0) == n);
                check(from == (long)(i & 1) + n && to == from);
            } else {
                check(call(64, a[1], &i, 8) == 8);
                check(call(63, op == PIPE_WAIT ? b[0] : a[0], &value, 8) == 8 && value == i);
            }
        }
        cpu = clock_ns(3) - cpu;
        wall = clock_ns(1) - wall;
    }
    if (op == PIPE_WAIT) {
        while (__atomic_load_n(&joined, __ATOMIC_ACQUIRE)) {
            long rc = six(98, &joined, 0, 1, 0, 0, 0);
            check(rc == 0 || rc == -11 || rc == -4);
        }
    }
    char last[2];
    check(four(67, output, last, 2, 0) == 2);
    check(op == COPY_ONE ? last[0] == 'a' && last[1] == 'b' : last[0] == '-' && last[1] == '-');
    const word result[] = {op, rounds, wall, cpu};
    check(call(64, 1, result, sizeof result) == sizeof result);
    return 0;
}
