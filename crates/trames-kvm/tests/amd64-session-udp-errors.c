/* SPDX-License-Identifier: GPL-3.0-or-later */
#define _GNU_SOURCE
#include <errno.h>
#include <netinet/in.h>
#include <poll.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>
#ifndef IP_RECVERR
#define IP_RECVERR 11
#endif
struct extended_error { uint32_t error; uint8_t origin, type, code, pad; uint32_t info, data; };
_Static_assert(sizeof(struct extended_error) == 16, "Linux error queue layout");
#define CHECK(x) do { if (!(x)) { dprintf(2, "udp-errors line %d errno=%d\n", __LINE__, errno); _exit(1); } } while (0)
static void wait_for(int fd, short events, short required) {
    struct pollfd p = {fd, events, 0};
    CHECK(poll(&p, 1, 2000) == 1 && (p.revents & required));
}
int main(void) {
    int server = socket(AF_INET, SOCK_DGRAM | SOCK_CLOEXEC, 0);
    int client = socket(AF_INET, SOCK_DGRAM | SOCK_CLOEXEC, 0);
    CHECK(server >= 0 && client >= 0);
    struct sockaddr_in address = {.sin_family=AF_INET, .sin_addr.s_addr=htonl(INADDR_LOOPBACK)};
    CHECK(bind(server, (void *)&address, sizeof(address)) == 0);
    socklen_t size = sizeof(address);
    CHECK(getsockname(server, (void *)&address, &size) == 0);
    int enabled = 1;
    CHECK(setsockopt(client, IPPROTO_IP, IP_RECVERR, &enabled, sizeof(enabled)) == 0);
    CHECK(connect(client, (void *)&address, size) == 0);
    size = sizeof(enabled); enabled = 0;
    CHECK(getsockopt(client, IPPROTO_IP, IP_RECVERR, &enabled, &size) == 0 && enabled == 1);
    CHECK(send(client, "request", 7, 0) == 7);
    char bytes[32]; struct sockaddr_in source; size = sizeof(source);
    wait_for(server, POLLIN, POLLIN);
    CHECK(recvfrom(server, bytes, sizeof(bytes), 0, (void *)&source, &size) == 7);
    CHECK(sendto(server, "reply", 5, 0, (void *)&source, size) == 5);
    wait_for(client, POLLIN, POLLIN);
    union { struct cmsghdr align; unsigned char bytes[128]; } control;
    struct iovec iov = {bytes, sizeof(bytes)};
    struct sockaddr_in destination;
    struct msghdr msg = {.msg_name=&destination,.msg_namelen=sizeof(destination),.msg_iov=&iov,.msg_iovlen=1,.msg_control=&control,.msg_controllen=sizeof(control)};
    CHECK(recvmsg(client, &msg, MSG_ERRQUEUE) == -1 && errno == EAGAIN);
    CHECK(recv(client, bytes, sizeof(bytes), 0) == 5 && memcmp(bytes, "reply", 5) == 0);
    CHECK(close(server) == 0);
    CHECK(send(client, "closed", 6, 0) == 6);
    wait_for(client, POLLIN, POLLERR);
    iov.iov_len = 3; msg.msg_controllen=sizeof(control); msg.msg_namelen=sizeof(destination);
    CHECK(recvmsg(client, &msg, MSG_ERRQUEUE | MSG_DONTWAIT) == 3);
    CHECK(memcmp(bytes, "clo", 3) == 0 && (msg.msg_flags & (MSG_ERRQUEUE | MSG_TRUNC)) == (MSG_ERRQUEUE | MSG_TRUNC));
    CHECK(destination.sin_family == AF_INET && destination.sin_addr.s_addr == address.sin_addr.s_addr && destination.sin_port == address.sin_port);
    int found = 0;
    /* musl's CMSG_NXTHDR macro compares a size and pointer difference. */
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wsign-compare"
    for (struct cmsghdr *c=CMSG_FIRSTHDR(&msg); c; c=CMSG_NXTHDR(&msg,c)) {
        if (c->cmsg_level == IPPROTO_IP && c->cmsg_type == IP_RECVERR) {
            CHECK(c->cmsg_len >= CMSG_LEN(32));
            struct extended_error error; memcpy(&error, CMSG_DATA(c), sizeof(error));
            CHECK(error.error == ECONNREFUSED && error.origin == 2 && error.type == 3 && error.code == 3 && error.info == 0 && error.data == 0);
            struct sockaddr_in reporter; memcpy(&reporter, (char *)CMSG_DATA(c)+16, sizeof(reporter));
            CHECK(reporter.sin_family == AF_INET && reporter.sin_addr.s_addr == htonl(INADDR_LOOPBACK));
            ++found;
        }
    }
#pragma clang diagnostic pop
    CHECK(found == 1);
    enabled = 0;
    CHECK(setsockopt(client, IPPROTO_IP, IP_RECVERR, &enabled, sizeof(enabled)) == 0);
    size = sizeof(enabled); enabled = -1;
    CHECK(getsockopt(client, IPPROTO_IP, IP_RECVERR, &enabled, &size) == 0 && enabled == 0);
    CHECK(close(client) == 0);
    CHECK(write(1, "udp-errors-amd64 ok\n", 20) == 20);
    return 0;
}
