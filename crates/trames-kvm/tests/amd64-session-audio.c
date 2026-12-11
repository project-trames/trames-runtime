/* SPDX-License-Identifier: GPL-3.0-or-later */
#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/auxv.h>
#include <sys/eventfd.h>
#include <sys/wait.h>
#include <ucontext.h>
#include <unistd.h>
#define CHECK(x) do { if (!(x)) { dprintf(2, "audio line %d errno=%d\n", __LINE__, errno); _exit(1); } } while (0)
extern int64_t trames_audio_call(uint64_t, uint64_t *, uint64_t);
extern int64_t audio_unaligned(uint64_t, uint64_t *, uint64_t);
extern int64_t audio_cross_page(uint64_t, uint64_t *, uint64_t);
extern int64_t audio_forged(uint64_t, uint64_t *, uint64_t);
__asm__(".text\n.p2align 4\n.byte 0x90\n.global audio_unaligned\naudio_unaligned:\n"
        "movl $0x10008,%r10d\nmovl $1,%r11d\n.byte 0x0f,0x0b,0x54,0x52\nret\n"
        ".p2align 12\n.space 4083,0x90\n.global audio_cross_page\naudio_cross_page:\n"
        "movl $0x10008,%r10d\nmovl $1,%r11d\n.byte 0x0f,0x0b,0x54,0x52\nret\n"
        ".p2align 4\n.global audio_forged\naudio_forged:\n"
        "movabs $0x10008,%r10\nmovl $1,%r11d\n.byte 0x0f,0x0b,0x54,0x52\nret\n");
static volatile sig_atomic_t expected_signal, caught;
static void handler(int signal, siginfo_t *info, void *opaque) {
    (void)info;
    if (signal != expected_signal) _exit(91);
    ucontext_t *context = opaque;
    context->uc_mcontext.gregs[REG_RIP] += 4;
    ++caught;
}
static void *query(void *unused) {
    (void)unused;
    uint64_t record[16] = {0};
    for (int i = 0; i < 8; ++i) CHECK(trames_audio_call(0, record, sizeof(record)) == 1);
    return NULL;
}
int main(int argc, char **argv) {
    struct sigaction action = {.sa_sigaction = handler, .sa_flags = SA_SIGINFO};
    CHECK(sigemptyset(&action.sa_mask) == 0 && sigaction(SIGILL, &action, NULL) == 0 && sigaction(SIGSEGV, &action, NULL) == 0);
    uint64_t record[16] = {0};
    if (strstr(argv[0], "disabled")) {
        CHECK(getauxval(0x5452000a) == 0 && getauxval(0x5452000b) == 0);
        expected_signal = SIGILL;
        trames_audio_call(0, record, sizeof(record));
        CHECK(caught == 1);
        const char message[] = "audio-disabled-amd64 ok\n";
        CHECK(write(1, message, sizeof(message)-1) == sizeof(message)-1);
        return 0;
    }
    CHECK(getauxval(0x5452000a) == 0x10008 && getauxval(0x5452000b) == 1);
    CHECK(trames_audio_call(0, record, sizeof(record)) == 1);
    if (argc == 2) return 0;
    CHECK(audio_unaligned(0, record, sizeof(record)) == 1);
    CHECK(audio_cross_page(0, record, sizeof(record)) == 1);
    CHECK(trames_audio_call(0, record, 127) == -EINVAL);
    CHECK(trames_audio_call(2, record, sizeof(record)) == -ENOENT);
    int fd = eventfd(0, EFD_NONBLOCK | EFD_CLOEXEC); CHECK(fd >= 0);
    record[0] = fd; record[1] = 1; // capture was not enabled; no host stream opens
    CHECK(trames_audio_call(1, record, sizeof(record)) == -EACCES);
    record[1] = 0; // output is enabled, but invalid zero rate rejects before host open
    CHECK(trames_audio_call(1, record, sizeof(record)) == -EINVAL);
    CHECK(close(fd) == 0);
    expected_signal = SIGILL;
    audio_forged(0, record, sizeof(record)); CHECK(caught == 1);
    expected_signal = SIGSEGV;
    trames_audio_call(0, (void *)((uintptr_t)record | UINT64_C(0xab00000000000000)), sizeof(record));
    CHECK(caught == 2);
    CHECK(trames_audio_call(0, record, sizeof(record)) == 1);
    pthread_t threads[2];
    for (int i = 0; i < 2; ++i) CHECK(pthread_create(&threads[i], NULL, query, NULL) == 0);
    for (int i = 0; i < 2; ++i) CHECK(pthread_join(threads[i], NULL) == 0);
    pid_t child = fork(); CHECK(child >= 0);
    if (child == 0) {
        CHECK(trames_audio_call(0, record, sizeof(record)) == 1);
        execl("/audio-test", "/audio-test", "child", NULL);
        _exit(92);
    }
    int status; CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    const char message[] = "audio-amd64 ok\n";
    CHECK(write(1, message, sizeof(message)-1) == sizeof(message)-1);
    return 0;
}
