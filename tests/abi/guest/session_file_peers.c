// SPDX-License-Identifier: GPL-3.0-or-later
// Keep every CLONE_VM owner alive at once. Both the rendezvous and final
// clear_child_tid completion run on the same Linux ABI on both architectures.
#include "arm_probe.h"
#include "session_spawn.h"

struct lane {
    int joined, ready;
    word sent, received;
    unsigned char stack[16384 - 24];
};
static int release;

static int wait_while(int *address, int value, int op) {
    while (__atomic_load_n(address, __ATOMIC_ACQUIRE) == value) {
        long rc = six(98, address, op, value, 0, 0, 0);
        if (rc && rc != -11 && rc != -4) return 0;
    }
    return 1;
}

__attribute__((used,noreturn))
void peer(word address) {
    struct lane *lane = (void *)address;
    word sent = __atomic_load_n(&lane->sent, __ATOMIC_ACQUIRE);
    __atomic_store_n(&lane->received, sent, __ATOMIC_RELEASE);
    __atomic_store_n(&lane->ready, 1, __ATOMIC_RELEASE);
    if (call(98, &lane->ready, 129, 1) < 0 || !wait_while(&release, 0, 128)) {
        call(94, 201, 0, 0);
        __builtin_unreachable();
    }
    __atomic_store_n(&lane->received, sent + 1, __ATOMIC_RELEASE);
    call(93, 0, 0, 0);
    __builtin_unreachable();
}

int main(int argc, char **argv) {
    check(argc == 2);
    char *s = argv[1];
    long fd = four(56, -100, "/control", 0, 0);
    check(fd >= 0);
    word n = (s[0] - '0') * 10 + s[1] - '0';
    check(n <= 0x7fffffffUL);
    word length = n * sizeof(struct lane);
    long base = n ? six(222, 0, length, 3, 0x22, -1, 0) : 0;
    check(!n || base > 0);
    struct lane *lanes = (void *)base;
    for (word i = 0; i < n; ++i) {
        struct lane *lane = &lanes[i];
        lane->joined = 1;
        __atomic_store_n(&lane->sent, i + 1, __ATOMIC_RELEASE);
        check(spawn(0x210f00, lane + 1, 0, 0, &lane->joined, (word)lane) > 0);
    }
    word before = 0, after = 0;
    for (word i = 0; i < n; ++i) {
        check(wait_while(&lanes[i].ready, 0, 128));
        check(__atomic_load_n(&lanes[i].joined, __ATOMIC_ACQUIRE) == 1);
        before += __atomic_load_n(&lanes[i].received, __ATOMIC_ACQUIRE);
    }
    if (s[2] == 'S') {
#ifdef __x86_64__
        const int getpid = nr_172;
#else
        const int getpid = 172;
#endif
        struct insn { unsigned short op; unsigned char yes, no; unsigned k; };
        struct insn filter[] = {
            {0x20,0,0,0}, {0x15,0,1,getpid}, {6,0,0,0x5002a}, {6,0,0,0x7fff0000}
        };
        struct { unsigned short len; struct insn *code; } program = {4, filter};
        check(!call(167,38,1,0));
        check(!call(277,1,0,&program));
    }
    enum { P = 4096 };
    if (s[2] == 'I') {
        // The accepted event count is a system budget, independent of
        // ring padding and of the number of context IDs in one mm.
        long usage = four(56,-100,"/proc/sys/fs/aio-nr",0,0);
        long limit = four(56,-100,"/proc/sys/fs/aio-max-nr",2,0);
        check(usage >= 0 && limit >= 0);
        check(four(68,limit,"130",3,0) == 3);
        word ids[131];
        for (int i = 0; i < 131; ++i) {
            ids[i] = 0;
            check(call(0,1,&ids[i],0) == (i == 130 ? -11 : 0));
        }
        char used[8];
        check(four(67,usage,used,8,0) == 4);
        check(used[0] == '1' && used[1] == '3' && used[2] == '0');
        for (int i = 0; i < 130; ++i) check(!call(1,ids[i],0,0));
        check(four(67,usage,used,8,0) == 2 && used[0] == '0');
        check(four(68,limit,"65536",5,0) == 5);
        closefd(limit);
        closefd(usage);
    }
    for (int i = 0; i < 32; ++i) {
        if (s[2] == 'S') {
            check(call(172,0,0,0) == -42);
            long a = six(222, 0, P, 1, 2, fd, 0);
            check(a > 0 && *(volatile char *)a == 'C');
            check(six(222, 0, P, 1, 2, -1, 0) == -9);
            check(!call(215,a,P,0));
        }
        // 'R' replays ring lifetime on a native Linux machine without
        // writing a system-wide sysctl. 'I' also verifies the isolated budget.
        if (s[2] == 'I' || s[2] == 'R') {
            word h = 0;
            check(!call(0,129,&h,0) && h);
            check(*(volatile unsigned *)(h+16) == 0xa10a10a1U);
            word size = ((*(volatile unsigned *)(h+4)+1UL)*32+P-1) & -P;
            check(size >= 2*P);
            *(volatile char *)(h+P) = i+1;
            long moved = six(222,0,size,0,0x22,-1,0);
            check(moved > 0);
            check(six(216,h,size,size,3,moved,0) == moved);
            check(*(volatile char *)(moved+P) == i+1);
            check(call(1,h,0,0) == -22);
            check(!call(1,moved,0,0));
            unsigned char resident;
            check(call(232,moved,P,&resident) == -12);
            check(call(0,1,&h,0) == -22);
            h = 0;
            check(call(0,0,&h,0) == -22);
            long ro = six(222,0,P,1,0x22,-1,0);
            check(ro > 0 && call(0,1,ro,0) == -14);
            check(!call(215,ro,P,0));
        }
        const char op = s[2];
        if (op == 'U' || op == 'Y' || op == 'Z' || op == 'D' ||
            op == 'V' || op == 'H' || op == 'Q') {
            unsigned params[30] __attribute__((aligned(8))) = {0};
            long ring = call(425,op == 'Q' ? 256 : 4,params,0);
            check(ring >= 0);
            if (op == 'U') {
                long a = six(222,0,2*P,3,0x22,-1,0);
                check(a > 0);
                struct vector v = {(void *)(a+P-8), 16};
                check(!four(427,ring,0,&v,1));
                check(!call(215,a,2*P,0));
                check(!four(427,ring,1,0,0));
                check(four(427,ring,0,&v,1) == -14);
            } else if (op == 'V') {
                check(six(222,0,P,3,1,ring,0x18000000) == -12);
            } else if (op == 'Q') {
                // SQEs are distinct from the queues. Exercise a second alias,
                // close, a hole in the middle, rejected relocation and VA reuse.
                long a = six(222,0,4*P,3,1,ring,0x10000000);
                long b = six(222,0,4*P,3,1,ring,0x10000000);
                long dst = six(222,0,4*P,0,0x22,-1,0);
                check(a > 0 && b > 0 && dst > 0);
                closefd(ring);
                for (int k = 0; k < 4; ++k) *(volatile char *)(a+k*P) = i+k;
                check(!call(233,a+P,P,4));
                check(six(216,a,4*P,4*P,3,dst,0) == -22);
                unsigned char resident;
                check(call(232,dst,P,&resident) == -12);
                check(four(67,fd,a+P,1,0) == -14);
                for (int k = 0; k < 4; ++k) {
                    if (k != 1) check(*(volatile char *)(a+k*P) == i+k);
                }
                check(six(222,a,4*P,3,0x32,-1,0) == a);
                for (int k = 0; k < 4; ++k) {
                    check(*(volatile char *)(a+k*P) == 0);
                    check(*(volatile char *)(b+k*P) == i+k);
                }
                check(!call(215,a,4*P,0) && !call(215,b,4*P,0));
                continue;
            } else if (op != 'Y') {
                long a = six(222,0,P,3,1,ring,0);
                check(a > 0);
                // sq_off.ring_mask and sq_off.ring_entries are byte offsets.
                unsigned mask = params[12], entries = params[13];
                check(mask <= P-4 && entries <= P-4 && !((mask|entries)&3));
                check(*(volatile unsigned *)(a+entries) == 4);
                check(*(volatile unsigned *)(a+mask) == 3);
                if (op == 'H') {
                    check(!call(226,a,P,1));
                    check(*(volatile unsigned *)(a+entries) == 4);
                }
                if (op != 'Z') check(!call(215,a,P,0));
            }
            closefd(ring);
        }
        if (s[2] == 'M') {
            long a = six(222, 0, P, 3, 0x22, -1, 0);
            check(a > 0);
            check(!six(167,0x53564d41,0,a,P,"alias",0));
            check(!six(235,a,P,0,0,0,0));
            check(!call(233,a,P,10) && !call(233,a,P,11));
            check(!call(228,a,P,0));
            unsigned char resident = 0;
            check(!call(232,a,P,&resident) && (resident & 1));
            check(!call(229,a,P,0));
            check(!call(215,a,P,0));
            long guard = six(222,0,P,0,0x8022,-1,0);
            check(guard > 0 && call(228,guard,P,0) == -12);
            check(!call(229,guard,P,0));
            check(!call(284,guard,P,1));
            check(!call(229,guard,P,0));
            check(!call(215,guard,P,0));
        }
        if (s[2] == 'J') {
            long id = call(194,0,513*P,01600);
            check(id >= 0);
            long a = call(196,id,0,0), b = call(196,id,0,0);
            check(a > 0 && b > 0 && a != b);
            check(!call(195,id,0,0));
            *(volatile char *)(a+512*P) = i+1;
            check(*(volatile char *)(b+512*P) == i+1);
            // The segment owns the bytes across both regrowth and a second
            // VMA created from old_size == 0. Past EOF only access fails.
            check(six(216,b,513*P,512*P,0,0,0) == b);
            check(six(216,b,512*P,513*P,0,0,0) == b);
            long c = six(216,b,0,514*P,1,0,0);
            check(c > 0 && *(volatile char *)(c+512*P) == i+1);
            check(four(67,fd,c+513*P,1,0) == -14);
            check(!call(215,c,514*P,0));
            check(!call(215,a+P,P,0));
            check(!call(197,a,0,0));
            check(*(volatile char *)(b+512*P) == i+1);
            check(!call(197,b,0,0));
        }
        if (s[2] == 'X') {
            long a = six(222, 0, P, 3, 0x22, -1, 0);
            check(a > 0);
            *(volatile char *)a = 19;
            check(six(222,a,P,1,0x12,fd,0) == a);
            check(*(volatile char *)a == 'C');
            check(!call(226,a,P,5));
            check(*(volatile char *)a == 'C');
            check(!call(226,a,P,0));
            check(!call(215,a,P,0));
        }
        if (s[2] == 'F') check(six(222, 0, 4096, 1, 2, fd, 0) > 0);
        if (s[2] == 'P') check(six(222, 0, 4096, 1, 0x8002, fd, 0) > 0);
        if (s[2] == 'A') check(six(222, 0, 4096, 1, 0x22, -1, 0) > 0);
        if (s[2] == 'E') check(six(222, 0, 4096, 1, 2, -1, 0) == -9);
        if (s[2] == 'G') check(call(172, 0, 0, 0) > 0);
    }
    __atomic_store_n(&release, 1, __ATOMIC_RELEASE);
    check(call(98, &release, 129, n) >= 0);
    for (word i = 0; i < n; ++i) {
        check(wait_while(&lanes[i].joined, 1, 0));
        check(!__atomic_load_n(&lanes[i].joined, __ATOMIC_ACQUIRE));
        after += __atomic_load_n(&lanes[i].received, __ATOMIC_ACQUIRE);
    }
    if (n) check(!call(215, base, length, 0));
    const word result[] = {n, before, after};
    check(call(64, 1, result, sizeof result) == sizeof result);
    return 0;
}
