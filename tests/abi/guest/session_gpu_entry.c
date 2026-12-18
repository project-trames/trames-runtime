// SPDX-License-Identifier: GPL-3.0-or-later
// Verify concurrent Vulkan media-call entry validation under executable-page
// region contention (both aligned .text and cross-page RX stubs), while
// preserving SIGILL delivery for non-stub UD2, unmapped tails, and bad prefixes.
#include "arm_probe.h"
#include "session_vk.h"

typedef struct result (*vk_fn)(word, const word *, word);

static unsigned char stacks[3][16384] __attribute__((aligned(16)));
static int joined[3];
static int pipes[2];
static volatile int go_flag;
static volatile int stop_flag;
static volatile int worker_err;
static unsigned pages_read;
static vk_fn cross_stub;
static word text_page;
static word cross_page;

extern long spawn(word, void *, word, word, int *, word);
#ifdef __x86_64__
asm(".global spawn\nspawn:\n"
    "mov %r8,%r10\n mov %rcx,%r8\n mov $56,%eax\n syscall\n"
    "test %rax,%rax\n jnz 1f\n mov %r9,%rdi\n call peer\n ud2\n1: ret\n");
#else
asm(".global spawn\nspawn:\n"
    "mov x8,#220\n svc 0\n cbnz x0,1f\n mov x0,x5\n b peer\n1: ret\n");
#endif

static void call_vk_loop(int rounds) {
    for (int i = 0; i < rounds; i++) {
        // Op 109 writes a Boolean even when the display is disabled.
        word available = ~(word)0;
        word args[16] = { PTR(&available) };
        struct result r = (i & 1)
            ? cross_stub(109, args, 128)
            : trames_vulkan_call(109, args, 128);
        if (r.value != 0 || r.fallback != 0 || available > 1) {
            __atomic_store_n(&worker_err, 10 + (i & 1), __ATOMIC_RELEASE);
            return;
        }
    }
}

void peer(word role) __attribute__((noreturn));
void peer(word role) {
    while (!__atomic_load_n(&go_flag, __ATOMIC_ACQUIRE)) {
        call(124, 0, 0, 0);
    }
    if (role == 0) {
        // Repeatedly read entire executable pages containing both stubs via
        // pipe write/read so View::read holds request_raw(0, 4096) concurrently
        // with sibling threads trapping on the Vulkan media call instruction.
        static unsigned char sink[4096];
        word pages[3] = { text_page, cross_page, cross_page + 4096 };
        unsigned idx = 0;
        while (!__atomic_load_n(&stop_flag, __ATOMIC_ACQUIRE)) {
            word page = pages[idx++ % 3];
            if (call(64, pipes[1], page, 4096) != 4096) {
                __atomic_store_n(&worker_err, 21, __ATOMIC_RELEASE);
                break;
            }
            if (call(63, pipes[0], (word)sink, 4096) != 4096) {
                __atomic_store_n(&worker_err, 22, __ATOMIC_RELEASE);
                break;
            }
            if (idx == 3) __atomic_store_n(&pages_read, 3, __ATOMIC_RELEASE);
        }
    } else {
        call_vk_loop(1500);
    }
    call(93, 0, 0, 0);
    for (;;) {}
}

#ifdef __x86_64__
static volatile word expected_ill_pc;
static volatile word ill_advance;
static volatile int ill_seen;
static volatile int ill_bad;

struct k_sigaction {
    void (*handler)(int, void *, void *);
    word flags;
    void (*restorer)(void);
    word mask;
};

static void ill_handler(int sig, void *info, void *uc) {
    unsigned *si = (unsigned *)info;
    word si_addr = *(word *)((unsigned char *)info + 16);
    word *rip = (word *)((unsigned char *)uc + 168);
    // Linux x86-64 sigcontext starts at ucontext + 40.
    word *err = (word *)((unsigned char *)uc + 192);
    word *trapno = (word *)((unsigned char *)uc + 200);
    if (sig != 4 || si[0] != 4 || si[2] != 2 || si_addr != expected_ill_pc ||
        *rip != expected_ill_pc || *err != 0 || *trapno != 6) {
        ill_bad = 1;
    }
    *rip += ill_advance;
    ill_seen++;
}

static int check_amd64_negative_traps(void) {
    struct k_sigaction sa = { ill_handler, 0x04000004, restore_rt, 0 };
    check(four(134, 4, PTR(&sa), 0, 8) == 0);

    // Reserve two contiguous pages; unmap the second for the tail-unmapped UD2 check.
    long raw = six(222, 0, 8192, 3, 0x22, -1, 0);
    check(raw > 0);
    unsigned char *p = (unsigned char *)raw;

    // Case A: valid r10/r11 selectors, UD2 with wrong marker (0f 0b 90 90) -> SIGILL.
    static const unsigned char wrong_marker[] = {
        0x41, 0xba, 0x06, 0x00, 0x01, 0x00, // mov r10d, VULKAN
        0x41, 0xbb, 0x01, 0x00, 0x00, 0x00, // mov r11d, 1
        0x0f, 0x0b, 0x90, 0x90,             // ud2; nop; nop
        0xc3,                               // ret
    };
    for (unsigned i = 0; i < sizeof wrong_marker; i++) p[i] = wrong_marker[i];

    // Case B: valid r10/r11 selectors, UD2; TR with NOP-clobbered prefix -> SIGILL.
    static const unsigned char bad_prefix[] = {
        0x41, 0xba, 0x06, 0x00, 0x01, 0x00, // mov r10d, VULKAN
        0x41, 0xbb, 0x01, 0x00, 0x00, 0x00, // mov r11d, 1
        0x90, 0x90, 0x90, 0x90,             // breaks stub prefix before ud2
        0x0f, 0x0b, 0x54, 0x52,             // ud2; "TR"
        0xc3,                               // ret
    };
    for (unsigned i = 0; i < sizeof bad_prefix; i++) p[64 + i] = bad_prefix[i];

    // Case C: valid r10/r11 selectors, UD2 at page+4094 followed by unmapped page -> SIGILL (not SIGSEGV).
    // Handler sets RIP back to the ret at p+4079 rather than advancing into the unmapped page.
    p[4079] = 0xc3; // ret
    p[4080] = 0x41; p[4081] = 0xba; p[4082] = 0x06; p[4083] = 0x00; p[4084] = 0x01; p[4085] = 0x00;
    p[4086] = 0x41; p[4087] = 0xbb; p[4088] = 0x01; p[4089] = 0x00; p[4090] = 0x00; p[4091] = 0x00;
    p[4092] = 0x90; p[4093] = 0x90;
    p[4094] = 0x0f; p[4095] = 0x0b; // ud2 right before unmapped p+4096!

    check(call(215, (word)(p + 4096), 4096, 0) == 0);
    check(call(226, (word)p, 4096, 5) == 0);

    word avail = 0;
    word args[16] = { PTR(&avail) };

    // A: wrong marker
    ill_seen = 0; ill_bad = 0;
    expected_ill_pc = (word)(p + 12);
    ill_advance = 2;
    ((vk_fn)p)(109, args, 128);
    check(ill_seen == 1 && ill_bad == 0);

    // B: bad prefix (enters media_slot, rejected by authorize_stateful_amd64)
    ill_seen = 0; ill_bad = 0;
    expected_ill_pc = (word)(p + 64 + 16);
    ill_advance = 4;
    ((vk_fn)(p + 64))(109, args, 128);
    check(ill_seen == 1 && ill_bad == 0);

    // C: UD2 at page+4094 with next page unmapped and valid Vulkan selectors -> SIGILL, not SIGSEGV
    ill_seen = 0; ill_bad = 0;
    expected_ill_pc = (word)(p + 4094);
    ill_advance = (word)(-15L); // 4094 - 15 = 4079 (ret)
    ((vk_fn)(p + 4080))(109, args, 128);
    check(ill_seen == 1 && ill_bad == 0);

    check(call(215, (word)p, 4096, 0) == 0);
    return 0;
}
#endif

int main(void) {
    // Verify output writeback even if the device reports no Wayland server.
    word available = ~(word)0;
    VK(109, PTR(&available));
    check(available <= 1);

    check(call(59, PTR(pipes), 0, 0) == 0);
    text_page = (word)&trames_vulkan_call & ~(word)4095;

    // Build a cross-page RX copy of the exact Vulkan call stub.
    long mapped = six(222, 0, 8192, 3, 0x22, -1, 0);
    check(mapped > 0);
    cross_page = (word)mapped;
    unsigned char *dst = (unsigned char *)mapped;
#ifdef __x86_64__
    // 17-byte stub starting at 4096 - 13 puts UD2; TR at 4095 (unaligned + cross-page).
    static const unsigned char stub[] = {
        0x41, 0xba, 0x06, 0x00, 0x01, 0x00,
        0x41, 0xbb, 0x01, 0x00, 0x00, 0x00,
        0x0f, 0x0b, 0x54, 0x52,
        0xc3,
    };
    unsigned off = 4096 - 13;
#else
    // 20-byte ARM64 stub starting at 4096 - 12 puts HLT #0x5452 at 4096 (cross-page).
    static const unsigned char stub[] = {
        0xd0, 0x00, 0x80, 0xd2, // movz x16, #6
        0x30, 0x00, 0xa0, 0xf2, // movk x16, #1, lsl #16
        0x31, 0x00, 0x80, 0xd2, // movz x17, #1
        0x40, 0x8a, 0x4a, 0xd4, // hlt #0x5452
        0xc0, 0x03, 0x5f, 0xd6, // ret
    };
    unsigned off = 4096 - 12;
#endif
    for (unsigned i = 0; i < sizeof stub; i++) dst[off + i] = stub[i];
    check(call(226, cross_page, 8192, 5) == 0);
    cross_stub = (vk_fn)(dst + off);

    // Spawn 1 contender + 2 concurrent Vulkan callers alongside main (4 threads total).
    for (int i = 0; i < 3; i++) {
        joined[i] = 1;
        check(spawn(0x210f00, stacks[i] + sizeof stacks[i], 0, 0, &joined[i], (word)i) > 0);
    }
    __atomic_store_n(&go_flag, 1, __ATOMIC_RELEASE);

    call_vk_loop(1500);

    // Wait for caller peers (1 and 2) before stopping the contender (0).
    for (int i = 1; i < 3; i++) {
        for (int tries = 0; tries < 500; tries++) {
            if (!__atomic_load_n(&joined[i], __ATOMIC_ACQUIRE)) break;
            later();
        }
        check(!__atomic_load_n(&joined[i], __ATOMIC_ACQUIRE));
    }
    __atomic_store_n(&stop_flag, 1, __ATOMIC_RELEASE);
    for (int tries = 0; tries < 500; tries++) {
        if (!__atomic_load_n(&joined[0], __ATOMIC_ACQUIRE)) break;
        later();
    }
    check(!__atomic_load_n(&joined[0], __ATOMIC_ACQUIRE));
    check(__atomic_load_n(&worker_err, __ATOMIC_ACQUIRE) == 0);

    check(__atomic_load_n(&pages_read, __ATOMIC_ACQUIRE) == 3);
    closefd(pipes[0]);
    closefd(pipes[1]);
    check(call(215, cross_page, 8192, 0) == 0);

#ifdef __x86_64__
    int neg = check_amd64_negative_traps();
    if (neg) return neg;
#endif
    return 0;
}
