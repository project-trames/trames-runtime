// SPDX-License-Identifier: GPL-3.0-or-later
// The original selection must survive concurrent joins and final releases.
#include "arm_probe.h"
#define join_ring(name) call(219,1,name,0)
#define selection() call(219,0,-3,0)

int main(int argc, char **argv) {
    (void)argc;
    (void)argv;
    const char *shared = "trames-session-retirement";
    long owner = join_ring(shared);
    check(owner > 0 && selection() == owner);
    // Once a child selects a private ring, it no longer has possessor
    // rights on the original. Grant the owner SEARCH for the named join.
    check(!call(219,5,owner,0x3f1b0000));
    long workers[8];
    for (int i = 0; i < 8; ++i) {
        long child = call(220,17,0,0);
        check(child >= 0);
        if (!child) {
            check(selection() == owner);
            for (int round = 0; round < 32; ++round) {
                long private_ring = join_ring(0);
                check(private_ring > 0 && private_ring != owner && selection() == private_ring);
                check(join_ring(shared) == owner && selection() == owner);
            }
            return 0;
        }
        workers[i] = child;
    }
    for (int i = 0; i < 8; ++i) {
        int status = -1;
        check(call(260,workers[i],&status,0) == workers[i]);
        if (status) return status & 127 ? 128 + (status & 127) : status >> 8;
    }
    check(selection() == owner);
    return 0;
}
