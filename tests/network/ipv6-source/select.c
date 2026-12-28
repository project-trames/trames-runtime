// SPDX-License-Identifier: GPL-3.0-or-later
// Compare Linux UDP source selection on a private, disposable network.
// connect() selects a source. No packet or application data is sent.
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <net/if.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

static void check(int ok, const char *operation) {
    if (!ok) {
        perror(operation);
        exit(1);
    }
}

static void probe(const char *name, const char *dev, const char *dst, const char *src) {
    int fd = socket(AF_INET6, SOCK_DGRAM, 0);
    check(fd >= 0, "socket");
    if (dev)
        check(!setsockopt(fd, SOL_SOCKET, SO_BINDTODEVICE, dev, strlen(dev) + 1), "device");
    struct sockaddr_in6 peer = {.sin6_family = AF_INET6, .sin6_port = htons(4242)};
    check(inet_pton(AF_INET6, dst, &peer.sin6_addr) == 1, "destination");
    if (IN6_IS_ADDR_LINKLOCAL(&peer.sin6_addr)) {
        peer.sin6_scope_id = if_nametoindex(dev);
        check(peer.sin6_scope_id != 0, "interface");
    }
    check(!connect(fd, (struct sockaddr *)&peer, sizeof(peer)), name);
    struct sockaddr_in6 local = {0};
    socklen_t n = sizeof(local);
    check(!getsockname(fd, (struct sockaddr *)&local, &n), "getsockname");
    check(n == sizeof(local) && local.sin6_family == AF_INET6, "local address");
    char ip[INET6_ADDRSTRLEN];
    check(inet_ntop(AF_INET6, &local.sin6_addr, ip, sizeof(ip)) != NULL, "source");
    printf("%s\t%s\t%s\t%s\n", name, dst, ip, strcmp(ip, src) == 0 ? "ok" : "different");
    close(fd);
}

int main(int argc, char **argv) {
    if (argc != 2) return 2;
    setbuf(stdout, NULL);
    if (!strcmp(argv[1], "first")) {
        probe("global", NULL, "2001:db8::7", "2001:db8:1::5");
        probe("ula", NULL, "fd00:8::7", "fd00:1::5");
        probe("local", "src6a", "fe80::99", "fe80::5");
        probe("on-link", NULL, "2001:db8:3::7", "2001:db8:3::5");
        probe("shared-bits", NULL, "2001:db8:2::7", "2001:db8:3::5");
        probe("bound-device", "src6b", "2001:db8:2::7", "2001:db8:4::5");
        probe("bound-ula", "src6b", "fd00:8::7", "fd00:2::5");
    } else if (!strcmp(argv[1], "removed")) {
        probe("removed", NULL, "2001:db8:3::7", "2001:db8:1::5");
    } else if (!strcmp(argv[1], "switched")) {
        probe("switch-global", NULL, "2001:db8:3::7", "2001:db8:4::5");
        probe("switch-ula", NULL, "fd00:8::7", "fd00:2::5");
    } else return 2;
    return 0;
}
