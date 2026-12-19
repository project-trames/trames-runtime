// SPDX-License-Identifier: GPL-3.0-or-later
// P0/P1/P3 workload suite for implicit VM exit measurement and preemption latency.
// Modes selected via argv[1]: idle | alone | pingpong | contended | arrive
#include "arm_probe.h"

enum { MAX_THREADS = 8 };
static unsigned char stacks[MAX_THREADS][16384] __attribute__((aligned(16)));
static int done_count;
static int turn;
static int stop_flag;
static int wake_target;
static long arrive_start_ns;
static long arrive_run_ns;
static int mode_id;

extern long spawn(word, void *, word, word, int *, word);
#ifdef __x86_64__
asm(".global spawn\nspawn:\n mov %r8,%r10\n mov %rcx,%r8\n mov $56,%eax\n syscall\n"
    "test %rax,%rax\n jnz 1f\n mov %r9,%rdi\n call worker\n ud2\n1: ret\n");
#else
asm(".global spawn\nspawn:\n mov x8,#220\n svc 0\n cbnz x0,1f\n mov x0,x5\n b worker\n1: ret\n");
#endif

static void fail(int line) {
    call(94, (word)(line % 250 + 1), 0, 0);
    __builtin_unreachable();
}
#define must(ok) do { if (!(ok)) fail(__LINE__); } while (0)

static long now_ns(void) {
    struct duration ts = {0, 0};
    must(call(113, 1, &ts, 0) == 0);
    return ts.sec * 1000000000L + ts.sub;
}

static void pin_cpu(int cpu) {
    unsigned long mask = 1UL << cpu;
    must(call(122, 0, sizeof(mask), &mask) == 0);
}

static void spin_ms(long ms) {
    long end = now_ns() + ms * 1000000L;
    volatile unsigned long acc = 0;
    while (now_ns() < end) {
        for (int i = 0; i < 65536; ++i) {
            acc = acc * 6364136223846793005UL + (unsigned long)i;
        }
    }
}

static void futex_wait_eq(int *addr, int val) {
    long rc = six(98, addr, 128, val, 0, 0, 0);
    must(rc == 0 || rc == -11 || rc == -4);
}

static void futex_wake_one(int *addr) {
    must(call(98, addr, 129, 1) >= 0);
}

static void write_str(const char *s) {
    word n = 0;
    while (s[n]) n++;
    must(call(64, 1, s, n) == (long)n);
}

static void write_u64(unsigned long v) {
    char buf[32];
    int i = 31;
    buf[i] = 0;
    if (v == 0) {
        buf[--i] = '0';
    } else {
        while (v > 0) {
            buf[--i] = (char)('0' + (v % 10));
            v /= 10;
        }
    }
    write_str(buf + i);
}

static int str_eq(const char *a, const char *b) {
    while (*a && *b && *a == *b) { a++; b++; }
    return *a == 0 && *b == 0;
}

enum { PINGPONG_ROUNDS = 2000 };

void worker(word id) __attribute__((noreturn));
void worker(word id) {
    if (mode_id == 3) {
        // pingpong peer on CPU 1
        pin_cpu(1);
        for (int r = 1; r <= PINGPONG_ROUNDS; ++r) {
            int want = r * 2 - 1;
            while (__atomic_load_n(&turn, __ATOMIC_ACQUIRE) != want) {
                futex_wait_eq(&turn, want - 1);
            }
            __atomic_store_n(&turn, r * 2, __ATOMIC_RELEASE);
            futex_wake_one(&turn);
        }
    } else if (mode_id == 4) {
        // contended compute worker
        spin_ms(150);
    } else if (mode_id == 5) {
        if (id == 1) {
            // Sleeper on CPU 1 that wakes Thread 2 pinned to CPU 0
            pin_cpu(1);
            struct duration d = {0, 8000000}; // 8 ms
            must(call(101, &d, 0, 0) == 0);
            __atomic_store_n(&arrive_start_ns, now_ns(), __ATOMIC_RELEASE);
            __atomic_store_n(&wake_target, 1, __ATOMIC_RELEASE);
            futex_wake_one(&wake_target);
        } else if (id == 2) {
            // Preemptor pinned to CPU 0, waiting for wake_target == 1
            pin_cpu(0);
            while (__atomic_load_n(&wake_target, __ATOMIC_ACQUIRE) == 0) {
                futex_wait_eq(&wake_target, 0);
            }
            __atomic_store_n(&arrive_run_ns, now_ns(), __ATOMIC_RELEASE);
            __atomic_store_n(&stop_flag, 1, __ATOMIC_RELEASE);
        }
    }
    __atomic_add_fetch(&done_count, 1, __ATOMIC_ACQ_REL);
    futex_wake_one(&done_count);
    call(93, 0, 0, 0);
    __builtin_unreachable();
}

static void launch_thread(int id) {
    word flags = 0x10900; // CLONE_VM | CLONE_SIGHAND | CLONE_THREAD
    void *sp = stacks[id] + sizeof(stacks[id]);
    must(spawn(flags, sp, 0, 0, 0, (word)id) > 0);
}

static void join_threads(int n) {
    for (;;) {
        int v = __atomic_load_n(&done_count, __ATOMIC_ACQUIRE);
        if (v >= n) return;
        futex_wait_eq(&done_count, v);
    }
}

int main(int argc, char **argv) {
    const char *mode = (argc > 1 && argv[1]) ? argv[1] : "alone";
    if (str_eq(mode, "idle")) {
        mode_id = 1;
        long t0 = now_ns();
        struct duration d = {0, 200000000}; // 200 ms
        must(call(101, &d, 0, 0) == 0);
        long dt = now_ns() - t0;
        write_str("LOAD idle ns=");
        write_u64((unsigned long)dt);
        write_str("\n");
    } else if (str_eq(mode, "alone")) {
        mode_id = 2;
        long t0 = now_ns();
        // Pure user-mode compute for ~200ms with minimal syscalls
        long end = t0 + 200000000L;
        volatile unsigned long acc = 1;
        while (now_ns() < end) {
            for (int i = 0; i < 1000000; ++i) {
                acc = acc * 6364136223846793005UL + 1UL;
            }
        }
        long dt = now_ns() - t0;
        write_str("LOAD alone ns=");
        write_u64((unsigned long)dt);
        write_str("\n");
    } else if (str_eq(mode, "pingpong")) {
        mode_id = 3;
        pin_cpu(0);
        launch_thread(1);
        long t0 = now_ns();
        for (int r = 1; r <= PINGPONG_ROUNDS; ++r) {
            int send = r * 2 - 1;
            __atomic_store_n(&turn, send, __ATOMIC_RELEASE);
            futex_wake_one(&turn);
            while (__atomic_load_n(&turn, __ATOMIC_ACQUIRE) != r * 2) {
                futex_wait_eq(&turn, send);
            }
        }
        long dt = now_ns() - t0;
        join_threads(1);
        write_str("LOAD pingpong handoffs=");
        write_u64((unsigned long)(PINGPONG_ROUNDS * 2));
        write_str(" ns=");
        write_u64((unsigned long)dt);
        write_str("\n");
    } else if (str_eq(mode, "contended")) {
        mode_id = 4;
        long t0 = now_ns();
        for (int i = 1; i < 8; ++i) launch_thread(i);
        spin_ms(150);
        join_threads(7);
        long dt = now_ns() - t0;
        write_str("LOAD contended threads=8 ns=");
        write_u64((unsigned long)dt);
        write_str("\n");
    } else if (str_eq(mode, "arrive")) {
        // Test preemption when CPU 0 is spinning alone in pure user mode
        // and a newly runnable thread arrives on CPU 0 from CPU 1.
        mode_id = 5;
        pin_cpu(0);
        launch_thread(2); // preemptor pinned to CPU 0, blocks on wake_target
        // Wait briefly so thread 2 is parked on wake_target before thread 0 spins
        struct duration d = {0, 2000000};
        must(call(101, &d, 0, 0) == 0);
        launch_thread(1); // waker on CPU 1
        // Pure user-mode spin WITHOUT syscalls until thread 2 runs and sets stop_flag!
        volatile unsigned long acc = 1;
        unsigned long guard = 0;
        while (__atomic_load_n(&stop_flag, __ATOMIC_ACQUIRE) == 0) {
            acc = acc * 6364136223846793005UL + 1UL;
            if (++guard > 500000000UL) fail(__LINE__);
        }
        join_threads(2);
        long lat = __atomic_load_n(&arrive_run_ns, __ATOMIC_ACQUIRE)
                 - __atomic_load_n(&arrive_start_ns, __ATOMIC_ACQUIRE);
        write_str("LOAD arrive latency_ns=");
        write_u64(lat > 0 ? (unsigned long)lat : 0);
        write_str("\n");
    } else {
        fail(__LINE__);
    }
    return 0;
}
