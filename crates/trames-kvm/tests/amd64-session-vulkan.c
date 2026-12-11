/* SPDX-License-Identifier: GPL-3.0-or-later */
#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/auxv.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <ucontext.h>
#include <unistd.h>
#define CHECK(x) do { if (!(x)) { dprintf(2, "vulkan line %d errno=%d\n", __LINE__, errno); _exit(1); } } while (0)
extern int64_t trames_vulkan_call(uint64_t, uint64_t *, uint64_t);
extern int64_t vulkan_unaligned(uint64_t, uint64_t *, uint64_t);
extern int64_t vulkan_cross_page(uint64_t, uint64_t *, uint64_t);
extern int64_t vulkan_forged(uint64_t, uint64_t *, uint64_t);
__asm__(".text\n.p2align 4\n.byte 0x90\n.global vulkan_unaligned\nvulkan_unaligned:\n"
        "movl $0x10006,%r10d\nmovl $1,%r11d\n.byte 0x0f,0x0b,0x54,0x52\nret\n"
        ".p2align 12\n.space 4083,0x90\n.global vulkan_cross_page\nvulkan_cross_page:\n"
        "movl $0x10006,%r10d\nmovl $1,%r11d\n.byte 0x0f,0x0b,0x54,0x52\nret\n"
        ".p2align 4\n.global vulkan_forged\nvulkan_forged:\n"
        "movabs $0x10006,%r10\nmovl $1,%r11d\n.byte 0x0f,0x0b,0x54,0x52\nret\n");
static volatile sig_atomic_t expected_signal, caught;
static void handler(int signal, siginfo_t *info, void *opaque) {
    (void)info;
    if (signal != expected_signal) _exit(91);
    ucontext_t *context = opaque;
    context->uc_mcontext.gregs[REG_RIP] += 4;
    ++caught;
}
static void display_query(void) {
    uint64_t result[4] = {11, 22, 33, 44};
    uint64_t record[16] = {(uintptr_t)result};
    CHECK(trames_vulkan_call(79, record, sizeof(record)) == 0);
    CHECK(result[0] == 0 && result[1] == 0 && result[2] == 0 && result[3] == 44);
}
static void *query(void *unused) {
    (void)unused;
    for (int i = 0; i < 8; ++i) display_query();
    return NULL;
}
int main(int argc, char **argv) {
    struct sigaction action = {.sa_sigaction = handler, .sa_flags = SA_SIGINFO};
    CHECK(sigemptyset(&action.sa_mask) == 0 && sigaction(SIGILL, &action, NULL) == 0 && sigaction(SIGSEGV, &action, NULL) == 0);
    uint64_t record[16] = {0};
    if (strstr(argv[0], "disabled")) {
        CHECK(getauxval(0x54520008) == 0);
        expected_signal = SIGILL;
        trames_vulkan_call(0, record, sizeof(record));
        CHECK(caught == 1);
        const char message[] = "vulkan-disabled-amd64 ok\n";
        CHECK(write(1, message, sizeof(message)-1) == sizeof(message)-1);
        return 0;
    }
    CHECK(getauxval(0x54520008) == 0x10006);
    display_query();
    if (argc == 2) return 0;
    uint64_t result[4] = {0, 0, 0, 77};
    record[0] = (uintptr_t)result;
    CHECK(vulkan_unaligned(79, record, sizeof(record)) == 0);
    CHECK(vulkan_cross_page(79, record, sizeof(record)) == 0);
    CHECK(result[3] == 77);
    CHECK(trames_vulkan_call(79, record, 127) == -13); // VK_ERROR_UNKNOWN
    CHECK(trames_vulkan_call(79, record, 136) == -13);
    CHECK(trames_vulkan_call(79, record, 8) == 0); // compact record
    CHECK(trames_vulkan_call(UINT64_MAX, NULL, 0) == -3); // no instance
    expected_signal = SIGILL;
    vulkan_forged(79, record, sizeof(record)); CHECK(caught == 1);
    expected_signal = SIGSEGV;
    trames_vulkan_call(79, (void *)((uintptr_t)record | UINT64_C(0xab00000000000000)), sizeof(record));
    CHECK(caught == 2);
    record[0] = (uintptr_t)result | UINT64_C(0xab00000000000000);
    trames_vulkan_call(79, record, sizeof(record)); CHECK(caught == 3);
    record[0] = UINT64_C(1) << 47;
    trames_vulkan_call(79, record, sizeof(record)); CHECK(caught == 4);
    void *page = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(page != MAP_FAILED && mprotect(page, 4096, PROT_READ) == 0);
    record[0] = (uintptr_t)page;
    trames_vulkan_call(79, record, sizeof(record)); CHECK(caught == 5);
    CHECK(munmap(page, 4096) == 0);
    display_query();
    pthread_t threads[2];
    for (int i = 0; i < 2; ++i) CHECK(pthread_create(&threads[i], NULL, query, NULL) == 0);
    for (int i = 0; i < 2; ++i) CHECK(pthread_join(threads[i], NULL) == 0);
    pid_t child = fork(); CHECK(child >= 0);
    if (child == 0) {
        display_query();
        execl("/vulkan-test", "/vulkan-test", "child", NULL);
        _exit(92);
    }
    int status; CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    const char message[] = "vulkan-amd64 ok\n";
    CHECK(write(1, message, sizeof(message)-1) == sizeof(message)-1);
    return 0;
}
