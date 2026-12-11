/* SPDX-License-Identifier: GPL-3.0-or-later */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

_Static_assert(sizeof(struct flock) == 32, "LP64 flock");
_Static_assert(offsetof(struct flock, l_start) == 8, "LP64 start");
_Static_assert(offsetof(struct flock, l_len) == 16, "LP64 length");
_Static_assert(offsetof(struct flock, l_pid) == 24, "LP64 owner");
#define CHECK(x) do { if (!(x)) { dprintf(2, "locks line %d errno=%d\n", __LINE__, errno); _exit(1); } } while (0)
static struct flock lock(short kind) {
    return (struct flock){ .l_type = kind, .l_whence = SEEK_SET, .l_start = 4, .l_len = 8 };
}
static void delay(void) {
    struct timespec time = { .tv_nsec = 2000000 };
    CHECK(nanosleep(&time, NULL) == 0);
}
struct thread_args { int fd, ready; };
static void *ofd_waiter(void *argument) {
    struct thread_args *a = argument;
    struct flock request = lock(F_WRLCK);
    CHECK(write(a->ready, "r", 1) == 1);
    CHECK(syscall(SYS_fcntl, a->fd, F_OFD_SETLKW, &request) == 0);
    return NULL;
}
static void raw_filter(void) {
    struct instruction { unsigned short code; unsigned char yes, no; unsigned value; };
    struct instruction code[] = {
        {0x20, 0, 0, 4}, {0x15, 1, 0, 0xc000003e}, {0x06, 0, 0, 0x80000000},
        {0x20, 0, 0, 0}, {0x15, 0, 3, SYS_fcntl}, {0x20, 0, 0, 28},
        {0x15, 0, 1, 0x11110000}, {0x06, 0, 0, 0x00050000 | ERANGE},
        {0x06, 0, 0, 0x7fff0000},
    };
    struct { unsigned short count; struct instruction *code; } program = {9, code};
    CHECK(prctl(PR_SET_NO_NEW_PRIVS, 1UL, 0UL, 0UL, 0UL) == 0);
    CHECK(syscall(SYS_seccomp, 1, 0, &program) == 0);
    CHECK(syscall(SYS_fcntl, -1, UINT64_C(0x1111000000000006), NULL) == -1 && errno == ERANGE);
}
int main(void) {
    int fd = open("native-locks", O_CREAT | O_TRUNC | O_RDWR | O_CLOEXEC, 0600);
    int other = open("native-locks", O_RDWR | O_CLOEXEC);
    int path = open("native-locks", O_PATH | O_CLOEXEC);
    CHECK(fd >= 0 && other >= 0 && path >= 0);
    struct flock request = lock(F_WRLCK);
    void *tagged = (void *)((uintptr_t)&request | UINT64_C(0xab00000000000000));
    int commands[] = { F_GETLK, F_SETLK, F_SETLKW, F_OFD_GETLK, F_OFD_SETLK, F_OFD_SETLKW };
    for (unsigned i = 0; i < sizeof(commands) / sizeof(*commands); ++i) {
        CHECK(syscall(SYS_fcntl, fd, commands[i], tagged) == -1 && errno == EFAULT);
        CHECK(syscall(SYS_fcntl, path, commands[i], tagged) == -1 && errno == EBADF);
    }
    CHECK(close(path) == 0);
    CHECK(syscall(SYS_fcntl, fd, UINT64_C(0x100000006), &request) == 0);
    int ready[2], done[2];
    CHECK(pipe(ready) == 0 && pipe(done) == 0);
    pid_t parent = getpid();
    pid_t child = fork();
    CHECK(child >= 0);
    if (!child) {
        CHECK(close(ready[0]) == 0 && close(done[1]) == 0);
        request = lock(F_WRLCK);
        CHECK(syscall(SYS_fcntl, other, F_GETLK, &request) == 0);
        CHECK(request.l_type == F_WRLCK && request.l_start == 4 && request.l_len == 8 && request.l_pid == parent);
        request = lock(F_WRLCK);
        CHECK(syscall(SYS_fcntl, other, F_SETLK, &request) == -1 && (errno == EAGAIN || errno == EACCES));
        CHECK(write(ready[1], "r", 1) == 1);
        CHECK(syscall(SYS_fcntl, other, F_SETLKW, &request) == 0);
        CHECK(write(ready[1], "a", 1) == 1);
        char byte;
        CHECK(read(done[0], &byte, 1) == 1);
        _exit(0);
    }
    CHECK(close(ready[1]) == 0 && close(done[0]) == 0);
    char byte;
    CHECK(read(ready[0], &byte, 1) == 1 && byte == 'r');
    delay();
    request = lock(F_UNLCK);
    CHECK(syscall(SYS_fcntl, fd, F_SETLK, &request) == 0);
    CHECK(read(ready[0], &byte, 1) == 1 && byte == 'a');
    request = lock(F_WRLCK);
    CHECK(syscall(SYS_fcntl, fd, F_GETLK, &request) == 0 && request.l_pid == child && request.l_type == F_WRLCK);
    CHECK(write(done[1], "x", 1) == 1);
    int status;
    CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    CHECK(close(ready[0]) == 0 && close(done[1]) == 0);
    request = lock(F_WRLCK);
    CHECK(syscall(SYS_fcntl, fd, F_GETLK, &request) == 0 && request.l_type == F_UNLCK);

    request = lock(F_WRLCK);
    CHECK(syscall(SYS_fcntl, fd, F_OFD_SETLK, &request) == 0);
    CHECK(syscall(SYS_fcntl, other, F_OFD_GETLK, &request) == 0);
    CHECK(request.l_type == F_WRLCK && request.l_pid == -1);
    request = lock(F_WRLCK); request.l_pid = 1;
    CHECK(syscall(SYS_fcntl, other, F_OFD_SETLK, &request) == -1 && errno == EINVAL);
    CHECK(pipe(ready) == 0);
    pthread_t thread;
    struct thread_args argument = { other, ready[1] };
    CHECK(pthread_create(&thread, NULL, ofd_waiter, &argument) == 0);
    CHECK(read(ready[0], &byte, 1) == 1);
    delay();
    request = lock(F_UNLCK);
    CHECK(syscall(SYS_fcntl, fd, F_OFD_SETLK, &request) == 0);
    CHECK(pthread_join(thread, NULL) == 0);
    int duplicate = dup(other);
    CHECK(duplicate >= 0 && close(other) == 0);
    request = lock(F_WRLCK);
    CHECK(syscall(SYS_fcntl, fd, F_GETLK, &request) == 0 && request.l_pid == -1 && request.l_type == F_WRLCK);
    CHECK(close(duplicate) == 0);
    request = lock(F_WRLCK);
    CHECK(syscall(SYS_fcntl, fd, F_GETLK, &request) == 0 && request.l_type == F_UNLCK);
    CHECK(close(ready[0]) == 0 && close(ready[1]) == 0 && close(fd) == 0);
    CHECK(unlink("native-locks") == 0);
    raw_filter();
    CHECK(write(1, "locks-amd64 ok\n", 15) == 15);
    return 0;
}
