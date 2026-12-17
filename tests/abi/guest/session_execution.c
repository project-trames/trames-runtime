// SPDX-License-Identifier: GPL-3.0-or-later
// Same Linux ELF for both deployments. Report elapsed time, never infer
// scheduler CPU time or VM exits from it. All output follows the timed loops.
#include "arm_probe.h"

enum { PAGE = 4096, CALLS = 2048, EDITS = 8 };
static word now(void) {
    struct duration t;
    if (call(113, 1, &t, 0)) return 0;
    return t.sec * 1000000000UL + t.sub;
}

static int report(const char *name, word pages, word operations, word value) {
    char line[100], *p = line;
    while (*name) *p++ = *name++;
    word fields[] = {pages, operations, value};
    for (unsigned i = 0; i < 3; i++) {
        *p++ = ' ';
        char digits[20];
        unsigned n = 0;
        do {
            digits[n++] = '0' + fields[i] % 10;
            fields[i] /= 10;
        } while (fields[i]);
        while (n) *p++ = digits[--n];
    }
    *p++ = '\n';
    return call(64, 1, line, p - line) == p - line;
}

static int compute(void) {
    word n = 1;
    word start = now();
    for (unsigned i = 0; i < 64000000; ++i) {
        n = 3 * n + 1;
        asm volatile("" : "+r"(n));
    }
    word end = now();
    check(n == 0x733c576853ede001UL && start && end > start);
    check(report("scalar", 0, 64000000, end - start));
    return 0;
}

static int measure(word pages, int shared) {
    const word size = pages * PAGE;
    long fd = -1;
    if (shared) {
        fd = call(279, "session-execution", 1, 0);
        check(fd >= 0 && !call(46, fd, size, 0));
    }
    long mapping = six(222, 0, size, 3, shared ? 1 : 0x22, fd, 0);
    check(mapping > 0);
    volatile unsigned char *bytes = (void *)mapping;
    long target = six(222, 0, PAGE, 3, 0x22, -1, 0);
    check(target > 0);
    *(volatile unsigned char *)target = 9;
    long pid = call(172, 0, 0, 0);
    check(pid > 0);
    word t[7];
    t[0] = now();
    for (word i = 0; i < pages; i++) bytes[i * PAGE] = (i % 251) + 1;
    t[1] = now();
    for (word i = 0; i < pages; i++) check(bytes[i * PAGE] == (i % 251) + 1);
    t[2] = now();
    for (unsigned i = 0; i < CALLS; ++i) check(call(172, 0, 0, 0) == pid);
    t[3] = now();
    // Flush initial obligations separately. Toggle one unrelated page.
    // The memfd stays writable and the same bytes must remain visible.
    check(!call(226, target, PAGE, 1) && !call(226, target, PAGE, 3));
    t[4] = now();
    for (unsigned phase = 0; phase < 2; ++phase) {
        for (unsigned i = 0; i < EDITS; i++) {
            if (phase) bytes[0] = i + 2;
            check(!call(226, target, PAGE, 1));
            check(*(volatile unsigned char *)target == 9);
            check(!call(226, target, PAGE, 3));
            check(bytes[0] == (phase ? i + 2 : 1));
        }
        t[5 + phase] = now();
    }
    if (shared) {
        unsigned char value = 0;
        check(four(67, fd, &value, 1, 0) == 1 && value == EDITS + 1);
        closefd(fd);
    }
    check(!call(215, mapping, size, 0) && !call(215, target, PAGE, 0));
    for (unsigned i = 0; i < 6; i++) check(t[i] && t[i + 1] > t[i]);
#define ROW(i, name, count) check(report(shared ? "memfd_" name : "anon_" name, pages, count, t[i+1] - t[i]))
    ROW(0, "touch", pages);
    ROW(1, "read", pages);
    ROW(2, "getpid", CALLS);
    ROW(3, "initial_pair", 1);
    ROW(4, "clean_pair", EDITS);
    ROW(5, "write_pair", EDITS);
#undef ROW
    return 0;
}

int main(void) {
#ifdef __x86_64__
    unsigned a, b, c, d;
    asm volatile("cpuid" : "=a"(a), "=b"(b), "=c"(c), "=d"(d) : "a"(1), "c"(0));
    check(report("cpuid_1_ecx", 0, 0, c));
    if (c & (1u << 27)) {
        asm volatile("xgetbv" : "=a"(a), "=d"(d) : "c"(0));
        check(report("xcr0", 0, 0, a | (word)d << 32));
    }
    asm volatile("cpuid" : "=a"(a), "=b"(b), "=c"(c), "=d"(d) : "a"(7), "c"(0));
    check(report("cpuid_7_ebx", 0, 0, b));
#endif
    int error = compute();
    if (error) return error;
    word counts[] = {16, 512, 4096};
    for (unsigned i = 0; i < 3; ++i) {
        for (int shared = 0; shared <= 1; ++shared) {
            error = measure(counts[i], shared);
            if (error) return error;
        }
    }
    return 0;
}
