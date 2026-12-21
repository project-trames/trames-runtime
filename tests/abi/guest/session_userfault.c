// SPDX-License-Identifier: GPL-3.0-or-later
// Exercise userfaultfd with real loads and stores, not a kernel-side copy.
#include "arm_probe.h"
#include "session_spawn.h"

enum { PAGE = 4096, LENGTH = 64 << 20 };
static unsigned char stack[16384] __attribute__((aligned(16)));
static unsigned char source[PAGE] __attribute__((aligned(PAGE)));
static int joined = 1;
static word observed;

__attribute__((used,noreturn))
void peer(word address) {
    volatile unsigned char *p = (void *)address;
    word result = p[19];
    p[PAGE + 31] = 71;
    result += p[PAGE] + p[PAGE + 31];
    result += p[2 * PAGE + 63];
    result += p[3 * PAGE + 7];
    __atomic_store_n(&observed, result, __ATOMIC_RELEASE);
    call(93, 0, 0, 0);
    __builtin_unreachable();
}

static int receive(int fd, word address, int write) {
    struct pollfd file = {fd, 1, 0};
    struct duration limit = {6, 0};
    word msg[4];
    return six(73, &file, 1, &limit, 0, 8, 0) == 1 && file.ready == 1 &&
           call(63, fd, msg, sizeof msg) == sizeof msg &&
           (msg[0] & 255) == 0x12 && (msg[1] & 1) == (word)write &&
           (msg[2] & ~(PAGE - 1UL)) == address;
}

int main(void) {
    long base = six(222, 0, LENGTH, 3, 0x22, -1, 0);
    check(base > 0);
    long fd = call(282, CE | NB | 1, 0, 0); // UFFD_USER_MODE_ONLY
    if (fd < 0) return 200 - fd;
    word api[] = {0xaa, 0, 0};
    check(!call(29, fd, 0xc018aa3f, api) && api[0] == 0xaa);
    word range[] = {base, 4 * PAGE, 1, 0}; // UFFDIO_REGISTER_MODE_MISSING
    check(!call(29, fd, 0xc020aa00, range) && (range[3] & 0x1c) == 0x1c);

    source[19] = 53;
    source[PAGE - 1] = 89;
    check(spawn(0x210f00, stack + sizeof stack, 0, 0, &joined, base) > 0);
    check(receive(fd, base, 0));
    word copy[] = {base, (word)source, PAGE, 1, 0}; // DONTWAKE
    check(!call(29, fd, 0xc028aa03, copy) && copy[4] == PAGE);
    word wake[] = {base, PAGE};
    check(!call(29, fd, 0x8010aa02, wake));
    check(receive(fd, base + PAGE, 1));
    word zero[] = {base + PAGE, PAGE, 0, 0};
    check(!call(29, fd, 0xc020aa04, zero) && zero[3] == PAGE);
    check(receive(fd, base + 2 * PAGE, 0));
    word remove[] = {base + 2 * PAGE, PAGE};
    check(!call(29, fd, 0x8010aa01, remove));
    check(receive(fd, base + 3 * PAGE, 0));
    closefd(fd);

    while (__atomic_load_n(&joined, __ATOMIC_ACQUIRE)) {
        struct duration limit = {6, 0};
        long rc = four(98, &joined, 0, 1, &limit);
        check(!rc || rc == -11 || rc == -4);
    }
    check(__atomic_load_n(&observed, __ATOMIC_ACQUIRE) == 53 + 71);
    volatile unsigned char *p = (void *)base;
    check(p[19] == 53 && p[PAGE - 1] == 89 && p[PAGE + 31] == 71);
    check(!call(215, base, LENGTH, 0));
    return 0;
}
