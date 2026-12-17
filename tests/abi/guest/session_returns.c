// SPDX-License-Identifier: GPL-3.0-or-later
// Raw Linux traps, independent of libc/vDSO. Check results inside each loop.
#include "arm_probe.h"

enum { CALLS = 4096, PAIRS = 1024, ALARM = 14 };
static word now(void) {
    struct duration t;
    if (call(113, 1, &t, 0)) return 0;
    return t.sec * 1000000000UL + t.sub;
}

static volatile unsigned delivered;
static volatile int writer = -1;
static void handler(int sig) {
    if (sig != ALARM) return;
    delivered++;
    if (writer >= 0 && call(64, writer, "x", 1) != 1) delivered++;
}

// No external helper. The one-shot timer must interrupt a sleeping task,
// and SA_RESTART must complete the original read exactly once.
static int interrupted(int restart) {
    struct action { word entry, flags, restorer, mask; };
    struct action sa = {(word)handler, restart ? 0x10000000 : 0, 0, 0};
#ifdef __x86_64__
    sa.restorer = (word)restore_rt;
    sa.flags |= 0x04000000;
#endif
    check(!four(134, ALARM, &sa, 0, 8));
    int pipe[2];
    check(!call(59, pipe, 0, 0));
    delivered = 0;
    writer = restart ? pipe[1] : -1;
    struct duration alarm[] = {{0, 0}, {0, 20000}};
    check(!call(103, 0, alarm, 0));
    char byte = 0;
    long result = call(63, pipe[0], &byte, 1);
    check(delivered == 1);
    check(restart ? result == 1 && byte == 'x' : result == -4 && !byte);
    writer = -1;
    closefd(pipe[1]);
    check(!call(63, pipe[0], &byte, 1));
    closefd(pipe[0]);
    return 0;
}

static int policy(long tid) {
#ifdef __x86_64__
    const int pid_nr = nr_172;
#define control(n,a,b,c) amd64_call(n,a,b,c,0,0,0)
    const int prctl_nr = 157, seccomp_nr = 317;
#else
    const int pid_nr = 172;
#define control(n,a,b,c) call(n,a,b,c)
    const int prctl_nr = 167, seccomp_nr = 277;
#endif
    struct instruction { unsigned short op; unsigned char yes, no; unsigned k; };
    struct instruction filter[] = {
        {0x20,0,0,0}, {0x15,0,1,pid_nr}, {6,0,0,0x5002a}, {6,0,0,0x7fff0000}
    };
    struct program { unsigned short len; struct instruction *code; } program = {4,filter};
    check(!control(prctl_nr,38,1,0));
    check(!control(seccomp_nr,1,0,(word)&program));
    for (unsigned i = 0; i < 128; i++) {
        check(call(172,0,0,0) == -42);
        check(call(178,0,0,0) == tid);
    }
    return 0;
}

int main(void) {
    long pid = call(172,0,0,0), tid = call(178,0,0,0);
    check(pid > 0 && tid > 0);
    long fd = call(19,0,NB | CE,0);
    check(fd >= 0);
    word t0 = now();
    for (unsigned i = 0; i < CALLS; ++i) check(call(172,0,0,0) == pid);
    word t1 = now();
    for (unsigned i = 0; i < CALLS; ++i) check(call(178,0,0,0) == tid);
    word t2 = now();
    for (word i = 1; i <= PAIRS; ++i) {
        word value = 0;
        check(call(64,fd,&i,8) == 8);
        check(call(63,fd,&value,8) == 8 && value == i);
    }
    word t3 = now(), spare;
    check(call(63,fd,&spare,8) == -11);
    closefd(fd);
    check(t0 && t1 > t0 && t2 > t1 && t3 > t2);
    int error = interrupted(0);
    if (!error) error = interrupted(1);
    if (!error) error = policy(tid);
    if (error) return error;
    const word times[] = {CALLS,t1-t0,CALLS,t2-t1,PAIRS,t3-t2};
    check(call(64,1,times,sizeof times) == sizeof times);
    return 0;
}
