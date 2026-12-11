/* SPDX-License-Identifier: GPL-3.0-or-later */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <stdint.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/epoll.h>
#include <sys/eventfd.h>
#include <sys/prctl.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <sys/utsname.h>
#include <time.h>
#include <unistd.h>

static __thread int thread_value = 11;
static int channel[2];

static void native_filter(void) {
    struct instruction { unsigned short code; unsigned char yes, no; unsigned value; };
    struct instruction instructions[] = {
        { 0x20, 0, 0, 4 }, { 0x15, 1, 0, 0xc000003e }, { 0x06, 0, 0, 0x80000000 },
        { 0x20, 0, 0, 0 }, { 0x15, 0, 3, SYS_fstat }, { 0x20, 0, 0, 16 },
        { 0x15, 0, 1, 0xfffffff0 }, { 0x06, 0, 0, 0x00050000 | ERANGE },
        { 0x20, 0, 0, 0 }, { 0x15, 0, 3, SYS_epoll_wait }, { 0x20, 0, 0, 32 },
        { 0x15, 0, 1, 0xfffffff0 }, { 0x06, 0, 0, 0x00050000 | ERANGE },
        { 0x06, 0, 0, 0x7fff0000 },
    };
    struct { unsigned short count; struct instruction *instructions; } program = { 14, instructions };
    if (prctl(PR_SET_NO_NEW_PRIVS, 1UL, 0UL, 0UL, 0UL) != 0
        || syscall(SYS_seccomp, 1, 0, &program) != 0) _exit(117);
}

static void check(int ok, int code) {
    if (!ok) {
        dprintf(2, "libc check %d errno=%d\n", code, errno);
        _exit(code);
    }
}

static void *writer(void *argument) {
    check(argument == (void *)0x1234 && thread_value == 11, 91);
    thread_value = 22;
    errno = EDOM;
    struct timespec delay = { .tv_nsec = 2000000 };
    check(nanosleep(&delay, NULL) == 0, 92);
    const struct iovec parts[] = { { "thread", 6 }, { "-io", 3 } };
    check(writev(channel[1], parts, 2) == 9, 93);
    check(thread_value == 22 && errno == EDOM, 94);
    return (void *)0x5678;
}

static void native_epoll(void) {
    _Static_assert(sizeof(struct epoll_event) == 12, "native packed epoll wire");
    check(epoll_create(0) == -1 && errno == EINVAL, 119);
    int old = epoll_create(1);
    check(old >= 0 && close(old) == 0, 120);
    int ep = epoll_create1(EPOLL_CLOEXEC);
    check(ep >= 0 && fcntl(ep, F_GETFD) == FD_CLOEXEC, 121);
    int fd[2] = { eventfd(1, EFD_NONBLOCK), eventfd(1, EFD_NONBLOCK) };
    check(fd[0] >= 0 && fd[1] >= 0, 122);
    const uint64_t data[2] = { UINT64_C(0xfedcba9876543210), UINT64_C(0x0123456789abcdef) };
    char *pages = mmap(NULL, 8192, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    check(pages != MAP_FAILED && mprotect(pages + 4096, 4096, PROT_NONE) == 0, 123);
    struct epoll_event *input = (void *)(pages + 4096 - 12);
    for (int i = 0; i < 2; ++i) {
        *input = (struct epoll_event){ .events = EPOLLIN | EPOLLONESHOT, .data.u64 = data[i] };
        check(epoll_ctl(ep, EPOLL_CTL_ADD, fd[i], input) == 0, 124);
    }
    struct { unsigned char before[5]; struct epoll_event events[2]; unsigned char after[7]; } result;
    memset(&result, 0xa5, sizeof result);
    check(syscall(SYS_epoll_wait, ep, result.events, 2, 0, -1L, 1L) == 2, 125);
    check(result.events[0].events == EPOLLIN && result.events[1].events == EPOLLIN, 126);
    check((result.events[0].data.u64 == data[0] && result.events[1].data.u64 == data[1])
        || (result.events[0].data.u64 == data[1] && result.events[1].data.u64 == data[0]), 127);
    for (unsigned i = 0; i < sizeof result.before; ++i) check(result.before[i] == 0xa5, 128);
    for (unsigned i = 0; i < sizeof result.after; ++i) check(result.after[i] == 0xa5, 129);
    check(epoll_wait(ep, result.events, 2, 0) == 0, 130);
    check(epoll_ctl(ep, EPOLL_CTL_MOD, fd[0], (void *)((uintptr_t)input | UINT64_C(0xab00000000000000))) == -1 && errno == EFAULT, 131);
    *input = (struct epoll_event){ .events = EPOLLIN | EPOLLONESHOT, .data.u64 = data[0] };
    check(epoll_ctl(ep, EPOLL_CTL_MOD, fd[0], input) == 0, 132);
    check(mprotect(pages + 4096, 4096, PROT_READ | PROT_WRITE) == 0, 133);
    struct epoll_event *crossing = (void *)(pages + 4096 - 8);
    check(epoll_wait(ep, crossing, 1, 0) == 1 && crossing->data.u64 == data[0], 134);
    check(epoll_ctl(ep, EPOLL_CTL_DEL, fd[0], (void *)-1L) == 0
        && epoll_ctl(ep, EPOLL_CTL_DEL, fd[1], NULL) == 0, 135);
    check(pipe(channel) == 0, 143);
    struct epoll_event pipe_event = { .events = EPOLLIN, .data.u64 = data[1] };
    check(epoll_ctl(ep, EPOLL_CTL_ADD, channel[0], &pipe_event) == 0, 144);
    pthread_t thread;
    check(pthread_create(&thread, NULL, writer, (void *)0x1234) == 0, 145);
    check(epoll_wait(ep, result.events, 2, -1) == 1 && result.events[0].data.u64 == data[1], 146);
    char bytes[9];
    void *value;
    check(read(channel[0], bytes, sizeof bytes) == 9 && memcmp(bytes, "thread-io", 9) == 0, 147);
    check(pthread_join(thread, &value) == 0 && value == (void *)0x5678, 148);
    check(epoll_ctl(ep, EPOLL_CTL_DEL, channel[0], NULL) == 0
        && close(channel[0]) == 0 && close(channel[1]) == 0, 149);
    sigset_t mask, original, after;
    sigemptyset(&mask);
    sigaddset(&mask, SIGUSR1);
    check(pthread_sigmask(SIG_SETMASK, NULL, &original) == 0, 136);
    check(epoll_pwait(ep, result.events, 2, 2, &mask) == 0, 137);
    check(pthread_sigmask(SIG_SETMASK, NULL, &after) == 0
        && sigismember(&original, SIGUSR1) == sigismember(&after, SIGUSR1), 138);
    const struct timespec zero = { 0, 0 }, invalid = { 0, 1000000000 };
    check(syscall(SYS_epoll_pwait2, ep, result.events, 2, &zero, &mask, 8) == 0, 139);
    check(syscall(SYS_epoll_pwait2, ep, result.events, 2, &invalid, NULL, 0) == -1 && errno == EINVAL, 140);
    check(syscall(SYS_epoll_wait, ep, result.events, 0xfffffff0L, 0) == -1 && errno == ERANGE, 141);
    check(close(fd[0]) == 0 && close(fd[1]) == 0 && close(ep) == 0 && munmap(pages, 8192) == 0, 142);
}

int main(void) {
    check(getpid() == 1 && thread_value == 11, 95);
    struct utsname uts;
    check(uname(&uts) == 0 && strcmp(uts.machine, "x86_64") == 0, 96);
    check(pipe(channel) == 0, 97);
    pthread_t thread;
    errno = E2BIG;
    check(pthread_create(&thread, NULL, writer, (void *)0x1234) == 0, 98);
    char first[6], second[3];
    const struct iovec parts[] = { { first, sizeof first }, { second, sizeof second } };
    check(readv(channel[0], parts, 2) == 9, 99);
    check(memcmp(first, "thread", 6) == 0 && memcmp(second, "-io", 3) == 0, 100);
    void *value;
    check(pthread_join(thread, &value) == 0 && value == (void *)0x5678, 101);
    check(thread_value == 11 && errno == E2BIG, 102);
    struct pollfd poll = { channel[0], POLLIN, 0 };
    const struct timespec zero = { 0, 0 };
    check(ppoll(&poll, 1, &zero, NULL) == 0, 103);
    check(close(channel[0]) == 0 && close(channel[1]) == 0, 104);

    native_filter();
    native_epoll();

    int fd = open("/libc-data", O_CREAT | O_TRUNC | O_RDWR, 0600);
    check(fd >= 0, 105);
    check(write(fd, "original", 8) == 8, 106);
    char bytes[8];
    check(pread(fd, bytes, 8, 0) == 8 && memcmp(bytes, "original", 8) == 0, 107);
    struct stat status;
    check(fstat(fd, &status) == 0 && status.st_size == 8, 108);
    check(syscall(SYS_fstat, 0xfffffff0L, &status) == -1 && errno == ERANGE, 118);
    struct iovec invalid = { (void *)((uintptr_t)bytes | UINT64_C(0xab00000000000000)), 8 };
    check(writev(fd, &invalid, 1) == -1 && errno == EFAULT, 109);
    check(fstat(fd, &status) == 0 && status.st_size == 8, 110);
    check(close(fd) == 0, 111);

    char *page = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    check(page != MAP_FAILED, 112);
    page[0] = 42;
    check(mprotect(page, 4096, PROT_READ) == 0 && page[0] == 42, 113);
    check(mprotect(page, 4096, PROT_READ | PROT_WRITE) == 0, 114);
    check(munmap(page, 4096) == 0, 115);
    check(puts("libc-amd64 ok") >= 0, 116);
    return 0;
}
