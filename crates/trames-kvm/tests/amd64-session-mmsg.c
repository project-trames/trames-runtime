/* SPDX-License-Identifier: GPL-3.0-or-later */
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/eventfd.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

_Static_assert(sizeof(struct msghdr) == 56, "LP64 msghdr");
_Static_assert(sizeof(struct mmsghdr) == 64, "LP64 batch stride");
_Static_assert(offsetof(struct mmsghdr, msg_len) == 56, "batch length");
_Static_assert(sizeof(struct iovec) == 16, "LP64 iovec");
_Static_assert(sizeof(struct cmsghdr) == 16, "LP64 ancillary header");
_Static_assert(sizeof(struct timespec) == 16, "LP64 timespec");
#define CHECK(x) do { if (!(x)) { dprintf(2, "mmsg line %d errno=%d\n", __LINE__, errno); _exit(1); } } while (0)
static void *tagged(void *p) { return (void *)((uintptr_t)p | UINT64_C(0xab00000000000000)); }
static void headers(struct mmsghdr *m, struct iovec *iov, char data[2][8], size_t capacity) {
    memset(m, 0, 2 * sizeof(*m));
    for (int i = 0; i < 2; ++i) {
        iov[i] = (struct iovec){ data[i], capacity };
        m[i].msg_hdr.msg_iov = &iov[i];
        m[i].msg_hdr.msg_iovlen = 1;
        m[i].msg_len = 0xfacecafe;
        memcpy((char *)&m[i] + 60, "KEEP", 4);
    }
}
static void canaries(struct mmsghdr *m) {
    for (int i = 0; i < 2; ++i) CHECK(!memcmp((char *)&m[i] + 60, "KEEP", 4));
}
static void empty(int fd) {
    char byte;
    CHECK(recv(fd, &byte, 1, MSG_DONTWAIT) == -1 && errno == EAGAIN);
}
static void *writer(void *argument) {
    struct timespec delay = { .tv_nsec = 2000000 };
    CHECK(nanosleep(&delay, NULL) == 0);
    CHECK(send(*(int *)argument, "wake", 4, MSG_NOSIGNAL) == 4);
    return NULL;
}
static void batches(int tx, int rx) {
    struct mmsghdr sent[2], received[2];
    struct iovec in[2], out[2];
    char source[2][8] = { "one", "two" }, destination[2][8] = { {0}, {0} };
    headers(sent, in, source, 3);
    headers(received, out, destination, 8);
    CHECK(syscall(SYS_sendmmsg, tx, sent, UINT64_C(0x100000002), UINT64_C(0x100004000)) == 2);
    CHECK(sent[0].msg_len == 3 && sent[1].msg_len == 3);
    CHECK(syscall(SYS_recvmmsg, rx, received, UINT64_C(0x100000002), MSG_DONTWAIT, NULL) == 2);
    CHECK(received[0].msg_len == 3 && received[1].msg_len == 3);
    CHECK(!memcmp(destination[0], "one", 3) && !memcmp(destination[1], "two", 3));
    canaries(sent); canaries(received); empty(rx);

    headers(sent, in, source, 3);
    in[1].iov_base = tagged(source[1]);
    CHECK(syscall(SYS_sendmmsg, tx, sent, 2, MSG_NOSIGNAL) == 1);
    CHECK(sent[0].msg_len == 3 && sent[1].msg_len == 0xfacecafe);
    headers(received, out, destination, 8);
    CHECK(syscall(SYS_recvmmsg, rx, received, 2, MSG_WAITFORONE, NULL) == 1);
    CHECK(received[0].msg_len == 3 && received[1].msg_len == 0xfacecafe);
    empty(rx);
    CHECK(syscall(SYS_sendmmsg, tx, tagged(sent), 1, MSG_NOSIGNAL) == -1 && errno == EFAULT);
    empty(rx);

    CHECK(send(tx, "longer", 6, MSG_NOSIGNAL) == 6);
    headers(received, out, destination, 2);
    struct timespec timeout = {0};
    CHECK(syscall(SYS_recvmmsg, rx, received, 2, MSG_TRUNC, tagged(&timeout)) == -1 && errno == EFAULT);
    CHECK(received[0].msg_len == 0xfacecafe);
    CHECK(syscall(SYS_recvmmsg, rx, received, 2, MSG_TRUNC, &timeout) == 1);
    CHECK(received[0].msg_len == 6 && (received[0].msg_hdr.msg_flags & MSG_TRUNC));
    CHECK(!memcmp(destination[0], "lo", 2) && received[1].msg_len == 0xfacecafe);
    CHECK(timeout.tv_sec == 0 && timeout.tv_nsec == 0);
    canaries(sent); canaries(received); empty(rx);

    headers(received, out, destination, 8);
    pthread_t thread;
    CHECK(pthread_create(&thread, NULL, writer, &tx) == 0);
    timeout = (struct timespec){ .tv_sec = 1 };
    CHECK(syscall(SYS_recvmmsg, rx, received, 2, MSG_WAITFORONE, &timeout) == 1);
    CHECK(pthread_join(thread, NULL) == 0);
    CHECK(received[0].msg_len == 4 && !memcmp(destination[0], "wake", 4));
    CHECK(timeout.tv_sec == 0 && timeout.tv_nsec >= 0 && timeout.tv_nsec < 1000000000);
    empty(rx);
}
static void rights(int tx, int rx) {
    int event = eventfd(17, EFD_CLOEXEC);
    CHECK(event >= 0);
    struct mmsghdr sent[2], received[2];
    struct iovec in[2], out[2];
    char source[2][8] = { "fd", "ok" }, destination[2][8] = { {0}, {0} };
    union { struct cmsghdr align; char bytes[CMSG_SPACE(sizeof(int))]; } input = {0}, output = {0};
    headers(sent, in, source, 2);
    headers(received, out, destination, 8);
    sent[0].msg_hdr.msg_control = input.bytes;
    sent[0].msg_hdr.msg_controllen = sizeof(input.bytes);
    struct cmsghdr *control = CMSG_FIRSTHDR(&sent[0].msg_hdr);
    control->cmsg_len = CMSG_LEN(sizeof(int));
    control->cmsg_level = SOL_SOCKET;
    control->cmsg_type = SCM_RIGHTS;
    memcpy(CMSG_DATA(control), &event, sizeof(event));
    CHECK(syscall(SYS_sendmmsg, tx, sent, 2, MSG_NOSIGNAL) == 2);
    CHECK(close(event) == 0);
    received[0].msg_hdr.msg_control = output.bytes;
    received[0].msg_hdr.msg_controllen = sizeof(output.bytes);
    CHECK(syscall(SYS_recvmmsg, rx, received, 2, MSG_DONTWAIT | MSG_CMSG_CLOEXEC, NULL) == 2);
    control = CMSG_FIRSTHDR(&received[0].msg_hdr);
    CHECK(control && control->cmsg_level == SOL_SOCKET && control->cmsg_type == SCM_RIGHTS);
    CHECK(control->cmsg_len == CMSG_LEN(sizeof(int)));
    memcpy(&event, CMSG_DATA(control), sizeof(event));
    CHECK(fcntl(event, F_GETFD) == FD_CLOEXEC);
    uint64_t value = 0;
    CHECK(read(event, &value, sizeof(value)) == sizeof(value) && value == 17);
    CHECK(close(event) == 0);
    CHECK(received[0].msg_len == 2 && received[1].msg_len == 2);
    CHECK(!memcmp(destination[0], "fd", 2) && !memcmp(destination[1], "ok", 2));
    canaries(sent); canaries(received); empty(rx);
}
static void post_send_fault(int tx, int rx) {
    struct mmsghdr *m = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(m != MAP_FAILED);
    struct iovec iov = { "once", 4 };
    m->msg_hdr.msg_iov = &iov;
    m->msg_hdr.msg_iovlen = 1;
    CHECK(mprotect(m, 4096, PROT_READ) == 0);
    CHECK(syscall(SYS_sendmmsg, tx, m, 1, MSG_NOSIGNAL) == -1 && errno == EFAULT);
    char bytes[8] = {0};
    CHECK(recv(rx, bytes, sizeof(bytes), MSG_DONTWAIT) == 4 && !memcmp(bytes, "once", 4));
    empty(rx);
    CHECK(munmap(m, 4096) == 0);
}
static void raw_filter(int tx) {
    struct instruction { unsigned short code; unsigned char yes, no; unsigned value; };
    struct instruction code[] = {
        {0x20, 0, 0, 4}, {0x15, 1, 0, 0xc000003e}, {0x06, 0, 0, 0x80000000},
        {0x20, 0, 0, 0}, {0x15, 0, 3, SYS_sendmmsg}, {0x20, 0, 0, 36},
        {0x15, 0, 1, 0x11110000}, {0x06, 0, 0, 0x00050000 | ERANGE},
        {0x06, 0, 0, 0x7fff0000},
    };
    struct { unsigned short count; struct instruction *code; } program = {9, code};
    CHECK(prctl(PR_SET_NO_NEW_PRIVS, 1UL, 0UL, 0UL, 0UL) == 0);
    CHECK(syscall(SYS_seccomp, 1, 0, &program) == 0);
    CHECK(syscall(SYS_sendmmsg, tx, NULL, UINT64_C(0x1111000000000000), 0) == -1 && errno == ERANGE);
    CHECK(syscall(SYS_sendmmsg, tx, NULL, 0, 0) == 0);
}
int main(void) {
    int pair[2];
    CHECK(socketpair(AF_UNIX, SOCK_DGRAM | SOCK_CLOEXEC, 0, pair) == 0);
    batches(pair[0], pair[1]);
    rights(pair[0], pair[1]);
    post_send_fault(pair[0], pair[1]);
    int tx = socket(AF_INET, SOCK_DGRAM | SOCK_CLOEXEC, 0);
    int rx = socket(AF_INET, SOCK_DGRAM | SOCK_CLOEXEC, 0);
    CHECK(tx >= 0 && rx >= 0);
    struct sockaddr_in address = { .sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK) };
    CHECK(bind(rx, (struct sockaddr *)&address, sizeof(address)) == 0);
    socklen_t length = sizeof(address);
    CHECK(getsockname(rx, (struct sockaddr *)&address, &length) == 0);
    CHECK(connect(tx, (struct sockaddr *)&address, length) == 0);
    batches(tx, rx);
    post_send_fault(tx, rx);
    CHECK(close(tx) == 0 && close(rx) == 0);
    raw_filter(pair[0]);
    CHECK(close(pair[0]) == 0 && close(pair[1]) == 0);
    CHECK(write(1, "mmsg-amd64 ok\n", 14) == 14);
    return 0;
}
