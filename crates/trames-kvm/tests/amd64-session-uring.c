/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Use Linux UAPI headers, never host libc's private io_uring definitions. */
#define _GNU_SOURCE
#define UAPI_LINUX_IO_URING_H_SKIP_LINUX_TIME_TYPES_H
#include <stdint.h>
/* liburing supplies this wire type when kernel time headers are absent. */
struct __kernel_timespec { int64_t tv_sec, tv_nsec; };
#include <errno.h>
#include <fcntl.h>
#include <linux/io_uring.h>
#include <linux/openat2.h>
#include <pthread.h>
#include <signal.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/eventfd.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <time.h>
#include <unistd.h>

_Static_assert(sizeof(struct io_uring_params) == 120, "LP64 params");
_Static_assert(sizeof(struct io_uring_sqe) == 64, "baseline SQE");
_Static_assert(sizeof(struct io_uring_cqe) == 16, "baseline CQE");
_Static_assert(offsetof(struct io_uring_params, sq_off) == 40, "SQ offsets");
_Static_assert(offsetof(struct io_uring_params, cq_off) == 80, "CQ offsets");
_Static_assert(offsetof(struct io_uring_sqe, addr) == 16, "SQE address");
_Static_assert(offsetof(struct io_uring_sqe, user_data) == 32, "SQE user data");
_Static_assert(sizeof(struct io_uring_getevents_arg) == 24, "EXT_ARG descriptor");
_Static_assert(sizeof(struct __kernel_timespec) == 16, "LP64 kernel timespec");
#define CHECK(x) do { if (!(x)) { dprintf(2, "uring line %d errno=%d\n", __LINE__, errno); _exit(1); } } while (0)

struct ring {
    int fd;
    struct io_uring_params p;
    unsigned char *queue;
    struct io_uring_sqe *sqes;
    size_t queue_bytes, sqe_bytes;
};
static struct ring ring;
static unsigned load(unsigned *p) { return __atomic_load_n(p, __ATOMIC_ACQUIRE); }
static void publish(unsigned *p, unsigned v) { __atomic_store_n(p, v, __ATOMIC_RELEASE); }
static unsigned *field(unsigned offset) { return (void *)(ring.queue + offset); }
static void submit(struct io_uring_sqe entry, unsigned minimum) {
    unsigned tail = load(field(ring.p.sq_off.tail));
    unsigned slot = tail & *field(ring.p.sq_off.ring_mask);
    ring.sqes[slot] = entry;
    field(ring.p.sq_off.array)[slot] = slot;
    publish(field(ring.p.sq_off.tail), tail + 1);
    CHECK(syscall(SYS_io_uring_enter, ring.fd, 1, minimum,
                  minimum ? IORING_ENTER_GETEVENTS : 0, NULL, 0) == 1);
}
static struct io_uring_cqe take(void) {
    unsigned head = load(field(ring.p.cq_off.head));
    if (load(field(ring.p.cq_off.tail)) == head)
        CHECK(syscall(SYS_io_uring_enter, ring.fd, 0, 1, IORING_ENTER_GETEVENTS, NULL, 0) == 0);
    CHECK(load(field(ring.p.cq_off.tail)) != head);
    unsigned slot = head & *field(ring.p.cq_off.ring_mask);
    struct io_uring_cqe result = ((struct io_uring_cqe *)field(ring.p.cq_off.cqes))[slot];
    publish(field(ring.p.cq_off.head), head + 1);
    return result;
}
static void completed(uint64_t tag, int result) {
    struct io_uring_cqe cqe = take();
    CHECK(cqe.user_data == tag && cqe.res == result && cqe.flags == 0);
}
static void *writer(void *argument) {
    struct timespec delay = { .tv_nsec = 2000000 };
    CHECK(nanosleep(&delay, NULL) == 0);
    CHECK(write(*(int *)argument, "uring-pipe", 10) == 10);
    return NULL;
}
static void raw_filter(void) {
    struct instruction { unsigned short code; unsigned char yes, no; unsigned value; };
    struct instruction code[] = {
        { 0x20, 0, 0, 4 }, { 0x15, 1, 0, 0xc000003e }, { 0x06, 0, 0, 0x80000000 },
        { 0x20, 0, 0, 0 }, { 0x15, 0, 3, SYS_io_uring_enter }, { 0x20, 0, 0, 28 },
        { 0x15, 0, 1, 0x11110000 }, { 0x06, 0, 0, 0x00050000 | ERANGE },
        { 0x06, 0, 0, 0x7fff0000 },
    };
    struct { unsigned short count; struct instruction *code; } program = { 9, code };
    CHECK(prctl(PR_SET_NO_NEW_PRIVS, 1UL, 0UL, 0UL, 0UL) == 0);
    CHECK(syscall(SYS_seccomp, 1, 0, &program) == 0);
}
int main(void) {
    struct io_uring_params invalid = { .flags = 0x80000000 };
    CHECK(syscall(SYS_io_uring_setup, 8, &invalid) == -1 && errno == EINVAL);
    CHECK(syscall(SYS_io_uring_setup, 8, (void *)((uintptr_t)&invalid | UINT64_C(0xab00000000000000))) == -1 && errno == EFAULT);
    ring.fd = syscall(SYS_io_uring_setup, 8, &ring.p);
    CHECK(ring.fd >= 0 && ring.p.sq_entries >= 8 && (ring.p.features & IORING_FEAT_SINGLE_MMAP));
    ring.queue_bytes = ring.p.sq_off.array + ring.p.sq_entries * 4;
    size_t cq_bytes = ring.p.cq_off.cqes + ring.p.cq_entries * 16;
    if (cq_bytes > ring.queue_bytes) ring.queue_bytes = cq_bytes;
    ring.sqe_bytes = ring.p.sq_entries * sizeof(struct io_uring_sqe);
    ring.queue = mmap(NULL, ring.queue_bytes, PROT_READ | PROT_WRITE, MAP_SHARED, ring.fd, IORING_OFF_SQ_RING);
    ring.sqes = mmap(NULL, ring.sqe_bytes, PROT_READ | PROT_WRITE, MAP_SHARED, ring.fd, IORING_OFF_SQES);
    CHECK(ring.queue != MAP_FAILED && ring.sqes != MAP_FAILED);
    const uint64_t tag = UINT64_C(0xfedcba9876543210);
    submit((struct io_uring_sqe){ .opcode = IORING_OP_NOP, .user_data = tag }, 1);
    completed(tag, 0);

    int file = open("uring-data", O_CREAT | O_TRUNC | O_RDWR | O_CLOEXEC, 0600);
    CHECK(file >= 0);
    struct iovec vectors[] = { { "uring-", 6 }, { "amd64", 5 } };
    submit((struct io_uring_sqe){ .opcode = IORING_OP_WRITEV, .fd = file,
        .addr = (uintptr_t)vectors, .len = 2, .user_data = 2 }, 1);
    completed(2, 11);
    char bytes[16] = {0};
    struct iovec read_vectors[] = { { bytes, 6 }, { bytes + 6, 5 } };
    submit((struct io_uring_sqe){ .opcode = IORING_OP_READV, .fd = file,
        .addr = (uintptr_t)read_vectors, .len = 2, .user_data = 3 }, 1);
    completed(3, 11);
    CHECK(memcmp(bytes, "uring-amd64", 11) == 0);
    submit((struct io_uring_sqe){ .opcode = IORING_OP_OPENAT, .fd = AT_FDCWD,
        .addr = (uintptr_t)"uring-data", .open_flags = O_DIRECTORY, .user_data = 4 }, 1);
    completed(4, -ENOTDIR);
    struct open_how how = { .flags = O_PATH | O_DIRECTORY };
    submit((struct io_uring_sqe){ .opcode = IORING_OP_OPENAT2, .fd = AT_FDCWD,
        .addr = (uintptr_t)".", .addr2 = (uintptr_t)&how, .len = sizeof how, .user_data = 5 }, 1);
    struct io_uring_cqe opened = take();
    CHECK(opened.user_data == 5 && opened.res >= 0);
    CHECK((fcntl(opened.res, F_GETFL) & O_DIRECTORY) && close(opened.res) == 0);

    char *fixed = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(fixed != MAP_FAILED);
    struct iovec buffer = { (void *)((uintptr_t)fixed | UINT64_C(0xab00000000000000)), 4096 };
    CHECK(syscall(SYS_io_uring_register, ring.fd, IORING_REGISTER_BUFFERS, &buffer, 1) == -1 && errno == EFAULT);
    buffer.iov_base = fixed;
    CHECK(syscall(SYS_io_uring_register, ring.fd, IORING_REGISTER_BUFFERS, &buffer, 1) == 0);
    submit((struct io_uring_sqe){ .opcode = IORING_OP_READ_FIXED, .fd = file,
        .addr = (uintptr_t)fixed, .len = 11, .user_data = 6 }, 1);
    completed(6, 11);
    CHECK(memcmp(fixed, "uring-amd64", 11) == 0);
    submit((struct io_uring_sqe){ .opcode = IORING_OP_WRITE_FIXED, .fd = file,
        .addr = (uintptr_t)fixed | UINT64_C(0xab00000000000000), .len = 11, .user_data = 7 }, 1);
    completed(7, -EFAULT);
    CHECK(syscall(SYS_io_uring_register, ring.fd, IORING_REGISTER_FILES, &file, 1) == 0);
    CHECK(close(file) == 0);
    int replacement = open("uring-replacement", O_CREAT | O_TRUNC | O_RDWR, 0600);
    CHECK(replacement == file && write(replacement, "fake", 4) == 4);
    memset(fixed, 0, 11);
    submit((struct io_uring_sqe){ .opcode = IORING_OP_READ_FIXED, .flags = IOSQE_FIXED_FILE,
        .fd = 0, .addr = (uintptr_t)fixed, .len = 11, .user_data = 8 }, 1);
    completed(8, 11);
    CHECK(memcmp(fixed, "uring-amd64", 11) == 0);
    CHECK(syscall(SYS_io_uring_register, ring.fd, IORING_UNREGISTER_FILES, NULL, 0) == 0);
    CHECK(syscall(SYS_io_uring_register, ring.fd, IORING_UNREGISTER_BUFFERS, NULL, 0) == 0);

    int pipefd[2];
    CHECK(pipe(pipefd) == 0);
    pthread_t thread;
    CHECK(pthread_create(&thread, NULL, writer, &pipefd[1]) == 0);
    submit((struct io_uring_sqe){ .opcode = IORING_OP_READ, .fd = pipefd[0],
        .addr = (uintptr_t)bytes, .len = 10, .user_data = 9 }, 1);
    completed(9, 10);
    CHECK(memcmp(bytes, "uring-pipe", 10) == 0 && pthread_join(thread, NULL) == 0);
    submit((struct io_uring_sqe){ .opcode = IORING_OP_POLL_ADD, .fd = pipefd[0],
        .poll32_events = 1, .user_data = tag }, 0);
    submit((struct io_uring_sqe){ .opcode = IORING_OP_ASYNC_CANCEL, .addr = tag, .user_data = 10 }, 0);
    struct io_uring_cqe first = take(), second = take();
    CHECK((first.user_data == tag && first.res == -ECANCELED && second.user_data == 10 && second.res == 0)
        || (second.user_data == tag && second.res == -ECANCELED && first.user_data == 10 && first.res == 0));

    int event = eventfd(0, 0), epoll = epoll_create1(EPOLL_CLOEXEC);
    CHECK(event >= 0 && epoll >= 0);
    CHECK(syscall(SYS_io_uring_register, ring.fd, IORING_REGISTER_EVENTFD, &event, 1) == 0);
    struct epoll_event interest = { .events = EPOLLIN | EPOLLONESHOT, .data.u64 = tag };
    CHECK(epoll_ctl(epoll, EPOLL_CTL_ADD, ring.fd, &interest) == 0);
    submit((struct io_uring_sqe){ .opcode = IORING_OP_NOP, .user_data = 11 }, 0);
    struct epoll_event ready;
    CHECK(epoll_wait(epoll, &ready, 1, 1000) == 1 && ready.events == EPOLLIN && ready.data.u64 == tag);
    completed(11, 0);
    uint64_t count = 0;
    CHECK(read(event, &count, sizeof count) == sizeof count && count == 1);
    CHECK(syscall(SYS_io_uring_register, ring.fd, IORING_UNREGISTER_EVENTFD, NULL, 0) == 0);
    CHECK(close(event) == 0 && close(epoll) == 0);

    struct __kernel_timespec delay = { .tv_nsec = 2000000 };
    submit((struct io_uring_sqe){ .opcode = IORING_OP_TIMEOUT, .addr = (uintptr_t)&delay,
        .len = 1, .user_data = 12 }, 1);
    completed(12, -ETIME);
    sigset_t mask, original, after;
    sigemptyset(&mask); sigaddset(&mask, SIGUSR1);
    CHECK(pthread_sigmask(SIG_SETMASK, NULL, &original) == 0);
    struct io_uring_getevents_arg args = { .sigmask = (uintptr_t)&mask, .sigmask_sz = 8, .ts = (uintptr_t)&delay };
    CHECK(syscall(SYS_io_uring_enter, ring.fd, 0, 1, IORING_ENTER_GETEVENTS | IORING_ENTER_EXT_ARG, &args, sizeof args) == -1 && errno == ETIME);
    CHECK(pthread_sigmask(SIG_SETMASK, NULL, &after) == 0 && sigismember(&original, SIGUSR1) == sigismember(&after, SIGUSR1));
    raw_filter();
    CHECK(syscall(SYS_io_uring_enter, ring.fd, UINT64_C(0x1111000000000000), 0, 0, NULL, 0) == -1 && errno == ERANGE);
    CHECK(munmap(fixed, 4096) == 0 && close(pipefd[0]) == 0 && close(pipefd[1]) == 0 && close(replacement) == 0);
    CHECK(munmap(ring.sqes, ring.sqe_bytes) == 0 && munmap(ring.queue, ring.queue_bytes) == 0 && close(ring.fd) == 0);
    CHECK(unlink("uring-data") == 0 && unlink("uring-replacement") == 0);
    CHECK(puts("uring-amd64 ok") >= 0);
    return 0;
}
