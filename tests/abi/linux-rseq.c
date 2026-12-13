// SPDX-License-Identifier: GPL-3.0-or-later
// Run with GLIBC_TUNABLES=glibc.pthread.rseq=0 so libc does not own the slot.
#define _GNU_SOURCE
#include <errno.h>
#include <sched.h>
#include <stdint.h>
#include <stdio.h>
#include <sys/rseq.h>
#include <sys/syscall.h>
#include <unistd.h>

static _Alignas(64) uint32_t area[32];

static int request(const char *name, void *address, unsigned length,
                   unsigned flags, unsigned signature) {
    int error = syscall(SYS_rseq, address, length, flags, signature) ? errno : 0;
    printf("%s %d\n", name, error);
    return error;
}

int main(void) {
    if (__rseq_size != 0) return 2;
    request("missing", area, 32, 1, RSEQ_SIG);
    request("flags", area, 32, 1U << 31, RSEQ_SIG);
    request("short", area, 31, 0, RSEQ_SIG);
    request("unaligned", area + 1, 32, 0, RSEQ_SIG);
    if (request("register", area, 32, 0, RSEQ_SIG)) return 3;
    request("duplicate", area, 32, 0, RSEQ_SIG);
    request("wrong-signature", area, 32, 0, 1);
    request("wrong-length", area, 64, 1, 1);
    request("wrong-address", area + 8, 32, 1, 1);
    request("unregister-signature", area, 32, 1, 1);

    cpu_set_t original, one;
    if (sched_getaffinity(0, sizeof(original), &original)) return 4;
    for (int cpu = 0; cpu < CPU_SETSIZE; ++cpu) {
        if (!CPU_ISSET(cpu, &original)) continue;
        CPU_ZERO(&one);
        CPU_SET(cpu, &one);
        if (sched_setaffinity(0, sizeof(one), &one)) return 5;
        if (area[0] != (unsigned)cpu || area[1] != (unsigned)cpu) return 6;
        printf("cpu %d %u %u\n", cpu, area[0], area[1]);
    }
    if (sched_setaffinity(0, sizeof(original), &original)) return 7;
    if (request("unregister", area, 32, 1, RSEQ_SIG)) return 8;
    printf("reset %u %u %u %u\n", area[0], area[1], area[5], area[6]);
    request("again", area, 32, 1, RSEQ_SIG);
    return 0;
}
