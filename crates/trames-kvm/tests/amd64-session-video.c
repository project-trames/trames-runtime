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
#define CHECK(x) do { if (!(x)) { dprintf(2, "video line %d errno=%d\n", __LINE__, errno); _exit(1); } } while (0)
extern int64_t trames_video_call(uint64_t, uint64_t *, uint64_t);
extern int64_t video_unaligned(uint64_t, uint64_t *, uint64_t);
extern int64_t video_cross_page(uint64_t, uint64_t *, uint64_t);
extern int64_t video_forged(uint64_t, uint64_t *, uint64_t);
__asm__(".text\n.p2align 4\n.byte 0x90\n.global video_unaligned\nvideo_unaligned:\n"
        "movl $0x10007,%r10d\nmovl $1,%r11d\n.byte 0x0f,0x0b,0x54,0x52\nret\n"
        ".p2align 12\n.space 4083,0x90\n.global video_cross_page\nvideo_cross_page:\n"
        "movl $0x10007,%r10d\nmovl $1,%r11d\n.byte 0x0f,0x0b,0x54,0x52\nret\n"
        ".p2align 4\n.global video_forged\nvideo_forged:\n"
        "movabs $0x10007,%r10\nmovl $1,%r11d\n.byte 0x0f,0x0b,0x54,0x52\nret\n");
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
    for (int i = 0; i < 8; ++i) CHECK(trames_video_call(0, record, sizeof(record)) == 0);
    return NULL;
}
int main(int argc, char **argv) {
    struct sigaction action = {.sa_sigaction = handler, .sa_flags = SA_SIGINFO};
    CHECK(sigemptyset(&action.sa_mask) == 0 && sigaction(SIGILL, &action, NULL) == 0 && sigaction(SIGSEGV, &action, NULL) == 0);
    uint64_t record[16] = {0};
    if (strstr(argv[0], "disabled")) {
        CHECK(getauxval(0x54520009) == 0);
        expected_signal = SIGILL;
        trames_video_call(0, record, sizeof(record));
        CHECK(caught == 1);
        const char message[] = "video-disabled-amd64 ok\n";
        CHECK(write(1, message, sizeof(message)-1) == sizeof(message)-1);
        return 0;
    }
    CHECK(getauxval(0x54520009) == 0x10007);
    CHECK(trames_video_call(0, record, sizeof(record)) == 0);
    if (argc == 2) return 0;
    CHECK(video_unaligned(0, record, sizeof(record)) == 0);
    CHECK(video_cross_page(0, record, sizeof(record)) == 0);
    CHECK(trames_video_call(0, record, 127) == -EINVAL);
    CHECK(trames_video_call(2, record, sizeof(record)) == -ENOENT);
    record[0] = 32; record[1] = 32;
    CHECK(trames_video_call(1, record, sizeof(record)) == -ENOTSUP);
    record[2] = 3;
    CHECK(trames_video_call(1, record, sizeof(record)) == -EINVAL);
    int fd = eventfd(0, EFD_NONBLOCK | EFD_CLOEXEC); CHECK(fd >= 0);
    memset(record, 0, sizeof(record)); record[0] = fd; record[1] = 32; record[2] = 32;
    int64_t surface = trames_video_call(3, record, sizeof(record)); CHECK(surface > 0);
    CHECK(close(fd) == 0);
    // The surface owns the original event object, not a reusable descriptor number.
    int reused = eventfd(0, EFD_NONBLOCK | EFD_CLOEXEC); CHECK(reused == fd);
    uint64_t value; CHECK(read(reused, &value, 8) == -1 && errno == EAGAIN);
    record[0] = surface;
    CHECK(trames_video_call(6, record, sizeof(record)) == 0);
    CHECK(trames_video_call(8, record, sizeof(record)) == -EINVAL);
    CHECK(trames_video_call(4, record, sizeof(record)) == 0);
    CHECK(trames_video_call(4, record, sizeof(record)) == -ENOENT);
    CHECK(trames_video_call(6, record, sizeof(record)) == -ENOENT);
    record[0] = -1;
    CHECK(trames_video_call(3, record, sizeof(record)) == -EINVAL);
    CHECK(close(reused) == 0);
    memset(record, 0, sizeof(record));
    expected_signal = SIGILL;
    video_forged(0, record, sizeof(record)); CHECK(caught == 1);
    expected_signal = SIGSEGV;
    trames_video_call(0, (void *)((uintptr_t)record | UINT64_C(0xab00000000000000)), sizeof(record));
    CHECK(caught == 2);
    CHECK(trames_video_call(0, record, sizeof(record)) == 0);
    pthread_t threads[2];
    for (int i = 0; i < 2; ++i) CHECK(pthread_create(&threads[i], NULL, query, NULL) == 0);
    for (int i = 0; i < 2; ++i) CHECK(pthread_join(threads[i], NULL) == 0);
    pid_t child = fork(); CHECK(child >= 0);
    if (child == 0) {
        CHECK(trames_video_call(0, record, sizeof(record)) == 0);
        execl("/video-test", "/video-test", "child", NULL);
        _exit(92);
    }
    int status; CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    const char message[] = "video-amd64 ok\n";
    CHECK(write(1, message, sizeof(message)-1) == sizeof(message)-1);
    return 0;
}
