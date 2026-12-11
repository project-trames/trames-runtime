/* SPDX-License-Identifier: GPL-3.0-or-later */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <time.h>
#include <unistd.h>
#define CHECK(x) do { if (!(x)) { dprintf(2, "splice line %d errno=%d\n", __LINE__, errno); _exit(1); } } while (0)
static void close_pipe(int p[2]) { CHECK(close(p[0]) == 0 && close(p[1]) == 0); }
static void read_exact(int fd, void *buffer, size_t size) {
    char *p = buffer;
    while (size) { ssize_t n = read(fd, p, size); CHECK(n > 0); p += n; size -= n; }
}
static void delay(void) {
    struct timespec time = { .tv_nsec = 2000000 };
    CHECK(nanosleep(&time, NULL) == 0);
}
struct transfer { int input, output, ready, duplicate; };
static void *transfer_thread(void *argument) {
    struct transfer *t = argument;
    CHECK(write(t->ready, "r", 1) == 1);
    ssize_t n = t->duplicate ? tee(t->input, t->output, 3, 0) : splice(t->input, NULL, t->output, NULL, 3, 0);
    CHECK(n == 3);
    return NULL;
}
static void waits(int duplicate, int backpressure) {
    int from[2], to[2], ready[2];
    CHECK(pipe(from) == 0 && pipe(to) == 0 && pipe(ready) == 0);
    char bytes[4096]; memset(bytes, 'f', sizeof(bytes));
    size_t filled = 0;
    if (backpressure) {
        CHECK(fcntl(to[1], F_SETFL, O_NONBLOCK) == 0);
        ssize_t n;
        while ((n = write(to[1], bytes, sizeof(bytes))) > 0) filled += n;
        CHECK(n == -1 && errno == EAGAIN && filled > 0);
        CHECK(write(from[1], "abc", 3) == 3);
        n = duplicate ? tee(from[0], to[1], 3, SPLICE_F_NONBLOCK) : splice(from[0], NULL, to[1], NULL, 3, SPLICE_F_NONBLOCK);
        CHECK(n == -1 && errno == EAGAIN);
        CHECK(fcntl(to[1], F_SETFL, 0) == 0);
    }
    pthread_t thread;
    struct transfer transfer = {from[0], to[1], ready[1], duplicate};
    CHECK(pthread_create(&thread, NULL, transfer_thread, &transfer) == 0);
    read_exact(ready[0], bytes, 1);
    delay();
    if (backpressure) {
        while (filled) {
            size_t count = filled < sizeof(bytes) ? filled : sizeof(bytes);
            read_exact(to[0], bytes, count);
            for (size_t i = 0; i < count; ++i) CHECK(bytes[i] == 'f');
            filled -= count;
        }
    } else CHECK(write(from[1], "abc", 3) == 3);
    CHECK(pthread_join(thread, NULL) == 0);
    read_exact(to[0], bytes, 3); CHECK(memcmp(bytes, "abc", 3) == 0);
    if (duplicate) { read_exact(from[0], bytes, 3); CHECK(memcmp(bytes, "abc", 3) == 0); }
    else {
        CHECK(fcntl(from[0], F_SETFL, O_NONBLOCK) == 0);
        CHECK(read(from[0], bytes, 1) == -1 && errno == EAGAIN);
    }
    close_pipe(from); close_pipe(to); close_pipe(ready);
}
static volatile sig_atomic_t signals;
static void alarm_handler(int signal) { (void)signal; ++signals; }
static void interrupted(int duplicate) {
    int from[2], to[2]; CHECK(pipe(from) == 0 && pipe(to) == 0);
    struct sigaction action = {.sa_handler = alarm_handler};
    CHECK(sigemptyset(&action.sa_mask) == 0 && sigaction(SIGALRM, &action, NULL) == 0);
    struct itimerval timer = {.it_interval = {.tv_usec = 20000}, .it_value = {.tv_usec = 20000}};
    CHECK(setitimer(ITIMER_REAL, &timer, NULL) == 0);
    ssize_t n = duplicate ? tee(from[0], to[1], 3, 0) : splice(from[0], NULL, to[1], NULL, 3, 0);
    CHECK(n == -1 && errno == EINTR && signals > 0);
    timer = (struct itimerval){0}; CHECK(setitimer(ITIMER_REAL, &timer, NULL) == 0);
    CHECK(write(from[1], "ok!", 3) == 3);
    CHECK(splice(from[0], NULL, to[1], NULL, 3, 0) == 3);
    char bytes[3]; read_exact(to[0], bytes, 3); CHECK(memcmp(bytes, "ok!", 3) == 0);
    close_pipe(from); close_pipe(to);
}
static void raw_filter(void) {
    struct instruction { unsigned short code; unsigned char yes, no; unsigned value; };
    struct instruction code[] = {
        {0x20, 0, 0, 4}, {0x15, 1, 0, 0xc000003e}, {0x06, 0, 0, 0x80000000},
        {0x20, 0, 0, 0}, {0x15, 0, 4, SYS_splice}, {0x20, 0, 0, 60},
        {0x15, 0, 1, 0x11110000}, {0x06, 0, 0, 0x00050000 | EACCES},
        {0x06, 0, 0, 0x7fff0000},
        {0x15, 0, 3, SYS_tee}, {0x20, 0, 0, 44},
        {0x15, 0, 1, 0x11110000}, {0x06, 0, 0, 0x00050000 | ERANGE},
        {0x06, 0, 0, 0x7fff0000},
    };
    struct { unsigned short count; struct instruction *code; } program = {14, code};
    CHECK(prctl(PR_SET_NO_NEW_PRIVS, 1UL, 0UL, 0UL, 0UL) == 0);
    CHECK(syscall(SYS_seccomp, 1, 0, &program) == 0);
    CHECK(syscall(SYS_splice, -1, NULL, -1, NULL, 1, UINT64_C(0x1111000000000000)) == -1 && errno == EACCES);
    CHECK(syscall(SYS_tee, -1, -1, 1, UINT64_C(0x1111000000000000)) == -1 && errno == ERANGE);
}
int main(void) {
    int source = open("splice-source", O_CREAT | O_EXCL | O_RDWR | O_CLOEXEC, 0600);
    int dest = open("splice-dest", O_CREAT | O_EXCL | O_RDWR | O_CLOEXEC, 0600);
    CHECK(source >= 0 && dest >= 0 && write(source, "abcdef", 6) == 6);
    CHECK(lseek(source, 0, SEEK_SET) == 0);
    int p[2], copied[2]; CHECK(pipe2(p, O_NONBLOCK) == 0 && pipe2(copied, O_NONBLOCK) == 0);
    off_t input = 1, output = 2;
    CHECK(syscall(SYS_splice, source, &input, p[1], NULL, 3, UINT64_C(0x100000000) | SPLICE_F_NONBLOCK) == 3);
    CHECK(input == 4 && lseek(source, 0, SEEK_CUR) == 0);
    CHECK(syscall(SYS_tee, p[0], copied[1], 3, UINT64_C(0x100000000) | SPLICE_F_NONBLOCK) == 3);
    char bytes[8]; read_exact(copied[0], bytes, 3); CHECK(memcmp(bytes, "bcd", 3) == 0);
    CHECK(splice(p[0], NULL, dest, &output, 3, 0) == 3);
    CHECK(output == 5 && lseek(dest, 0, SEEK_CUR) == 0);
    CHECK(pread(dest, bytes, sizeof(bytes), 0) == 5 && memcmp(bytes, "\0\0bcd", 5) == 0);
    CHECK(read(p[0], bytes, 1) == -1 && errno == EAGAIN);
    void *bad = (void *)((uintptr_t)&input | UINT64_C(0xab00000000000000));
    CHECK(syscall(SYS_splice, source, bad, p[1], NULL, 1, 0) == -1 && errno == EFAULT);
    CHECK(syscall(SYS_splice, p[0], bad, dest, NULL, 1, 0) == -1 && errno == ESPIPE);
    CHECK(splice(source, NULL, p[1], NULL, 1, 16) == -1 && errno == EINVAL);
    CHECK(tee(p[0], copied[1], 1, 16) == -1 && errno == EINVAL);
    CHECK(tee(p[0], copied[1], 1, SPLICE_F_NONBLOCK) == -1 && errno == EAGAIN);
    CHECK(splice(source, NULL, p[1], NULL, 6, 0) == 6 && lseek(source, 0, SEEK_CUR) == 6);
    CHECK(splice(source, NULL, p[1], NULL, 1, 0) == 0);
    int sockets[2]; CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, sockets) == 0);
    CHECK(splice(p[0], NULL, sockets[0], NULL, 6, 0) == 6);
    read_exact(sockets[1], bytes, 6); CHECK(memcmp(bytes, "abcdef", 6) == 0);
    CHECK(write(sockets[1], "reply", 5) == 5);
    CHECK(splice(sockets[0], NULL, p[1], NULL, 5, 0) == 5);
    read_exact(p[0], bytes, 5); CHECK(memcmp(bytes, "reply", 5) == 0);
    close_pipe(sockets); close_pipe(p); close_pipe(copied);
    CHECK(close(source) == 0 && close(dest) == 0 && unlink("splice-source") == 0 && unlink("splice-dest") == 0);
    for (int duplicate = 0; duplicate < 2; ++duplicate) {
        waits(duplicate, 0); waits(duplicate, 1); interrupted(duplicate);
    }
    raw_filter();
    const char message[] = "splice-amd64 ok\n";
    CHECK(write(1, message, sizeof(message) - 1) == sizeof(message) - 1);
    return 0;
}
