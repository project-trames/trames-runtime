// SPDX-License-Identifier: GPL-3.0-or-later
// Independent Unix queues in one Session share an ownership graph. Exercise
// concurrent insertion, peek, consumption, discard and last-close retirement.
#include "arm_probe.h"

struct message {
    void *name;
    word size;
    struct vector *vec;
    word n;
    void *control;
    word capacity;
    unsigned flags;
};
struct rights { word len; int level, type, fd; };

static int transfer(unsigned round) {
    int queue[2], endpoint[2];
    check(!four(199, 1, 1, 0, queue));
    check(!four(199, 1, 1, 0, endpoint));
    char byte = 'x';
    struct vector vec = {&byte, 1};
    struct rights r = {20, 1, 1, endpoint[0]};
    struct message m = {0, 0, &vec, 1, &r, sizeof r, 0};
    check(call(211, queue[0], &m, 0) == 1);
    closefd(endpoint[0]);
    // The queued description is now the only owner of this endpoint.
    if (round % 4 == 0) {
        closefd(queue[1]);
    } else if (round % 4 == 1) {
        check(call(63, queue[1], &byte, 1) == 1);
        closefd(queue[1]);
    } else {
        // MSG_PEEK must produce an independent descriptor on each call.
        for (int step = 0; step < 3; ++step) {
            r = (struct rights){0, 0, 0, -1};
            m.capacity = sizeof r;
            byte = 0;
            check(call(212, queue[1], &m, step < 2 ? 2 : 0) == 1);
            check(byte == 'x' && !(m.flags & 8) && m.capacity >= 20);
            check(r.len == 20 && r.level == 1 && r.type == 1 && r.fd >= 0);
            check(call(64, r.fd, "y", 1) == 1);
            closefd(r.fd);
            check(call(63, endpoint[1], &byte, 1) == 1 && byte == 'y');
        }
        closefd(queue[1]);
    }
    closefd(queue[0]);
    check(call(63, endpoint[1], &byte, 1) == 0);
    closefd(endpoint[1]);
    return 0;
}

int main(void) {
    long workers[4];
    for (unsigned i = 0; i < 4; ++i) {
        workers[i] = six(220, 17, 0, 0, 0, 0, 0);
        check(workers[i] >= 0);
        if (!workers[i]) {
            for (unsigned j = 0; j < 128; ++j) {
                int result = transfer(i + j);
                if (result) return result;
            }
            return 0;
        }
    }
    for (unsigned i = 0; i < 4; ++i) {
        int status = -1;
        check(call(260, workers[i], &status, 0) == workers[i]);
        if (status) return (status >> 8) ?: 1;
    }
    return 0;
}
