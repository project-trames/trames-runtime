// SPDX-License-Identifier: GPL-3.0-or-later
// The same binary runs in Linux, Hosted and Guest. All traffic stays inside
// a private network. Only the Linux fixture creates its own dummy link.
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <net/if.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

#define CHECK(test) do { if (!(test)) { \
    fprintf(stderr, "multicast line %d: %s (%s)\n", __LINE__, #test, strerror(errno)); \
    exit(1); } } while (0)

static unsigned index_;
static struct sockaddr_storage address(int af, const char *ip, int port) {
    struct sockaddr_storage ss = {0};
    ss.ss_family = af;
    if (af == AF_INET) {
        struct sockaddr_in *v = (struct sockaddr_in *)&ss;
        v->sin_port = htons(port);
        CHECK(inet_pton(af, ip, &v->sin_addr) == 1);
    } else {
        struct sockaddr_in6 *v = (struct sockaddr_in6 *)&ss;
        v->sin6_port = htons(port);
        CHECK(inet_pton(af, ip, &v->sin6_addr) == 1);
        if (IN6_IS_ADDR_MULTICAST(&v->sin6_addr)) v->sin6_scope_id = index_;
    }
    return ss;
}

static int apply(int fd, int level, int option, const void *p, socklen_t n) {
    int rc = setsockopt(fd, level, option, p, n);
    return rc < 0 ? errno : 0;
}
static void scalar(int fd, int level, int name, int value) {
    CHECK(apply(fd, level, name, &value, sizeof(value)) == 0);
}
static void verify(int fd, char byte) {
    char data[8];
    int n = recv(fd, data, sizeof(data), MSG_DONTWAIT | MSG_PEEK);
    if (!byte) {
        CHECK(n == -1 && errno == EAGAIN);
        return;
    }
    CHECK(n == 1 && data[0] == byte);
    CHECK(recv(fd, data, sizeof(data), MSG_DONTWAIT) == 1 && data[0] == byte);
    verify(fd, 0);
}

static void ipv4_legacy(void) {
    int fd = socket(AF_INET, SOCK_DGRAM, 0);
    CHECK(fd >= 0);
    struct ip_mreq_source req = {
        .imr_multiaddr.s_addr = inet_addr("239.255.255.250"),
        .imr_interface.s_addr = inet_addr("10.0.0.2"),
        .imr_sourceaddr.s_addr = inet_addr("10.0.0.7"),
    };
    struct ip_mreq all = {.imr_multiaddr=req.imr_multiaddr, .imr_interface=req.imr_interface};
    const int actions[] = {IP_ADD_MEMBERSHIP, IP_DROP_MEMBERSHIP, IP_ADD_SOURCE_MEMBERSHIP,
        IP_DROP_SOURCE_MEMBERSHIP, IP_BLOCK_SOURCE, IP_UNBLOCK_SOURCE};
    for (int mode=0; mode<4; mode++) {
        printf("ip-mreq-source-%d", mode);
        for (int i=0; i<6; i++) {
            int s = socket(AF_INET, SOCK_DGRAM, 0);
            CHECK(s >= 0);
            if (mode == 1 || mode == 3)
                CHECK(!apply(s, IPPROTO_IP, IP_ADD_MEMBERSHIP, &all, sizeof(all)));
            if (mode == 2 || mode == 3)
                CHECK(!apply(s, IPPROTO_IP, mode == 2 ? IP_ADD_SOURCE_MEMBERSHIP : IP_BLOCK_SOURCE,
                             &req, sizeof(req)));
            int err = i < 2 ? apply(s, IPPROTO_IP, actions[i], &all, sizeof(all))
                            : apply(s, IPPROTO_IP, actions[i], &req, sizeof(req));
            printf("\t%d",err);
            close(s);
        }
        puts("");
    }
    CHECK(!apply(fd, 0, IP_ADD_SOURCE_MEMBERSHIP, &req, sizeof(req)));
    struct ip_msfilter *f = calloc(1, IP_MSFILTER_SIZE(2));
    CHECK(f != NULL);
    f->imsf_multiaddr = req.imr_multiaddr;
    f->imsf_interface = req.imr_interface;
    f->imsf_fmode = MCAST_EXCLUDE;
    f->imsf_numsrc = 2;
    f->imsf_slist[0].s_addr = inet_addr("10.0.0.9");
    f->imsf_slist[1] = req.imr_sourceaddr;
    CHECK(!apply(fd, 0, IP_MSFILTER, f, IP_MSFILTER_SIZE(2)));
    f->imsf_numsrc = 1;
    f->imsf_slist[0].s_addr = 0;
    socklen_t len = IP_MSFILTER_SIZE(1);
    CHECK(!getsockopt(fd, 0, IP_MSFILTER, f, &len));
    CHECK(len == IP_MSFILTER_SIZE(1) && f->imsf_fmode == MCAST_EXCLUDE);
    CHECK(f->imsf_numsrc == 2 && f->imsf_slist[0].s_addr == inet_addr("10.0.0.9"));
    f->imsf_numsrc = 0;
    f->imsf_fmode = MCAST_INCLUDE;
    CHECK(!apply(fd, 0, IP_MSFILTER, f, IP_MSFILTER_SIZE(0)));
    CHECK(apply(fd, 0, IP_DROP_MEMBERSHIP, &all, sizeof(all)) == EADDRNOTAVAIL);
    puts("ip-msfilter\tok");
    free(f);
    close(fd);
}
static void dual(int af) {
    int v6 = af == AF_INET6;
    const int level = v6 ? IPPROTO_IPV6 : IPPROTO_IP;
    const char *local = v6 ? "fd00::2" : "10.0.0.2";
    const char *other = v6 ? "fd00::7" : "10.0.0.7";
    const char *group = v6 ? "ff02::fb" : "224.0.0.251";
    socklen_t width = v6 ? sizeof(struct sockaddr_in6) : sizeof(struct sockaddr_in);
    struct sockaddr_storage src = address(af, local, 0);
    struct sockaddr_storage dst = address(af, group, 5353);
    struct sockaddr_storage wildcard = address(af, v6 ? "::" : "0.0.0.0", 5353);
    struct group_req g = {.gr_interface=index_, .gr_group=address(af, group, 0)};
    struct group_source_req s = {
        .gsr_interface=index_, .gsr_group=g.gr_group, .gsr_source=src,
    };
    int tx = socket(af, SOCK_DGRAM, 0);
    CHECK(tx >= 0);
    CHECK(!bind(tx, (struct sockaddr *)&src, width));
    if (v6) {
        scalar(tx, level, IPV6_MULTICAST_IF, index_);
        scalar(tx, level, IPV6_MULTICAST_HOPS, 5);
    } else {
        struct in_addr addr = {.s_addr=inet_addr(local)};
        CHECK(!apply(tx, level, IP_MULTICAST_IF, &addr, sizeof(addr)));
        scalar(tx, level, IP_MULTICAST_TTL, 5);
    }

    int rx[3];
    for (int i=0; i<3; i++) {
        rx[i] = socket(af, SOCK_DGRAM, 0);
        CHECK(rx[i] >= 0);
        if (v6) scalar(rx[i], level, IPV6_V6ONLY, 1);
        scalar(rx[i], SOL_SOCKET, SO_REUSEADDR, 1);
        scalar(rx[i], level, v6 ? IPV6_MULTICAST_ALL : IP_MULTICAST_ALL, 0);
        CHECK(!bind(rx[i], (struct sockaddr *)&wildcard, width));
    }
    CHECK(!apply(rx[0], level, MCAST_JOIN_GROUP, &g, sizeof(g)));
    CHECK(apply(rx[0], level, MCAST_JOIN_GROUP, &g, sizeof(g)) == EADDRINUSE);
    CHECK(!apply(rx[1], level, MCAST_JOIN_SOURCE_GROUP, &s, sizeof(s)));
    CHECK(apply(rx[1], level, MCAST_JOIN_SOURCE_GROUP, &s, sizeof(s)) == EADDRNOTAVAIL);
    CHECK(apply(rx[1], level, MCAST_BLOCK_SOURCE, &s, sizeof(s)) == EINVAL);
    CHECK(!apply(rx[0], level, MCAST_BLOCK_SOURCE, &s, sizeof(s)));
    CHECK(sendto(tx, "a", 1, 0, (struct sockaddr *)&dst, width) == 1);
    verify(rx[0], 0); verify(rx[1], 'a'); verify(rx[2], 0);
    CHECK(!apply(rx[0], level, MCAST_UNBLOCK_SOURCE, &s, sizeof(s)));
    CHECK(sendto(tx, "b", 1, 0, (struct sockaddr *)&dst, width) == 1);
    verify(rx[0], 'b'); verify(rx[1], 'b'); verify(rx[2], 0);
    printf("ipv%d-fanout-block-unblock\tok\n",v6 ? 6 : 4);

    struct group_filter *f = calloc(1, GROUP_FILTER_SIZE(2));
    CHECK(f != NULL);
    f->gf_interface = index_;
    f->gf_group = g.gr_group;
    f->gf_fmode = MCAST_INCLUDE;
    f->gf_numsrc = 2;
    f->gf_slist[0] = address(af, other, 0);
    f->gf_slist[1] = src;
    CHECK(!apply(rx[1], level, MCAST_MSFILTER, f, GROUP_FILTER_SIZE(2)));
    CHECK(apply(rx[1], level, MCAST_MSFILTER, f, GROUP_FILTER_SIZE(1)) == EINVAL);
    memset(f->gf_slist, 0, sizeof(struct sockaddr_storage) * 2);
    socklen_t len = GROUP_FILTER_SIZE(2);
    CHECK(!getsockopt(rx[1], level, MCAST_MSFILTER, f, &len));
    CHECK(len == GROUP_FILTER_SIZE(2) && f->gf_numsrc == 2 && f->gf_fmode == MCAST_INCLUDE);
    CHECK(!memcmp(&f->gf_slist[1], &src, width));
    f->gf_numsrc = 1;
    CHECK(!apply(rx[1], level, MCAST_MSFILTER, f, GROUP_FILTER_SIZE(1)));
    CHECK(sendto(tx, "c", 1, 0, (struct sockaddr *)&dst, width) == 1);
    verify(rx[0], 'c'); verify(rx[1], 0); verify(rx[2], 0);
    s.gsr_source = address(af, other, 0);
    CHECK(!apply(rx[1], level, MCAST_LEAVE_SOURCE_GROUP, &s, sizeof(s)));
    CHECK(apply(rx[1], level, MCAST_LEAVE_GROUP, &g, sizeof(g)) == EADDRNOTAVAIL);
    printf("ipv%d-group-filter\tok\n",v6 ? 6 : 4);

    scalar(tx, level, v6 ? IPV6_MULTICAST_LOOP : IP_MULTICAST_LOOP, 0);
    CHECK(sendto(tx, "d", 1, 0, (struct sockaddr *)&dst, width) == 1);
    verify(rx[0], 0);
    scalar(tx, level, v6 ? IPV6_MULTICAST_LOOP : IP_MULTICAST_LOOP, 1);
    scalar(tx, level, v6 ? IPV6_MULTICAST_HOPS : IP_MULTICAST_TTL, 0);
    CHECK(sendto(tx, "e", 1, 0, (struct sockaddr *)&dst, width) == 1);
    verify(rx[0], 'e');
    CHECK(!apply(rx[0], level, MCAST_LEAVE_GROUP, &g, sizeof(g)));
    CHECK(sendto(tx, "f", 1, 0, (struct sockaddr *)&dst, width) == 1);
    verify(rx[0], 0);
    printf("ipv%d-loop-zero-leave\tok\n",v6 ? 6 : 4);
    free(f);
    for (int i=0; i<3; i++) close(rx[i]);
    close(tx);
}
// The segment assigns .2 to the receiver and .3 and .4 to two senders.
// Both senders transmit to a discovery group and a source-specific group.
static const char *groups[2][2] = {
    {"224.0.0.251", "232.1.2.3"}, {"ff02::c", "ff3e::1234"}
};
static const int ports[2][2] = {{5353, 5100}, {1900, 5101}};
static const char *sources[2][2] = {
    {"10.0.0.3", "10.0.0.4"}, {"fd00::3", "fd00::4"}
};

static void transmit(int id) {
    for (int v = 0; v < 2; v++) {
        int af = v ? AF_INET6 : AF_INET;
        int level = v ? IPPROTO_IPV6 : IPPROTO_IP;
        int tx = socket(af, SOCK_DGRAM, 0);
        CHECK(tx >= 0);
        socklen_t len = v ? sizeof(struct sockaddr_in6) : sizeof(struct sockaddr_in);
        struct sockaddr_storage src = address(af, sources[v][id], 0);
        CHECK(!bind(tx, (struct sockaddr *)&src, len));
        if (v) {
            scalar(tx, level, IPV6_MULTICAST_IF, index_);
        } else {
            struct ip_mreqn dev = {.imr_ifindex = index_};
            CHECK(!apply(tx, level, IP_MULTICAST_IF, &dev, sizeof(dev)));
        }
        for (int s = 0; s < 2; s++) {
            struct sockaddr_storage dst = address(af, groups[v][s], ports[v][s]);
            // Probes 0..3 vary sender membership and loopback at zero hops.
            // Probe 4 is the ordinary one-hop datagram.
            for (int probe = 0; probe < 5; probe++) {
                if (probe == 2) {
                    struct group_req g = {
                        .gr_interface = index_, .gr_group = address(af, groups[v][s], 0),
                    };
                    CHECK(!apply(tx, level, MCAST_JOIN_GROUP, &g, sizeof(g)));
                }
                scalar(tx, level, v ? IPV6_MULTICAST_LOOP : IP_MULTICAST_LOOP, probe & 1);
                scalar(tx, level, v ? IPV6_MULTICAST_HOPS : IP_MULTICAST_TTL, probe == 4);
                char data[4] = {v, s, id, probe};
                CHECK(sendto(tx, data, sizeof(data), 0, (struct sockaddr *)&dst, len) == 4);
            }
        }
        close(tx);
    }
}

static void receive_segment(void) {
    struct pollfd rx[6] = {0};
    // Expected sender bitsets. Filter the discovery group to .3 on one
    // socket while a sibling receives both. Only .4 may reach the SSM socket.
    const unsigned expect[6] = {3, 1, 2, 3, 1, 2};
    unsigned seen[6][5] = {0}, zero[2][4] = {0};
    for (int i = 0; i < 6; i++) {
        int v = i / 3, s = i % 3 == 2;
        int af = v ? AF_INET6 : AF_INET;
        int level = v ? IPPROTO_IPV6 : IPPROTO_IP;
        int fd = socket(af, SOCK_DGRAM, 0);
        CHECK(fd >= 0);
        rx[i] = (struct pollfd){.fd = fd, .events = POLLIN};
        if (v) scalar(fd, level, IPV6_V6ONLY, 1);
        scalar(fd, level, v ? IPV6_RECVHOPLIMIT : IP_RECVTTL, 1);
        scalar(fd, SOL_SOCKET, SO_REUSEADDR, 1);
        scalar(fd, level, v ? IPV6_MULTICAST_ALL : IP_MULTICAST_ALL, 0);
        struct sockaddr_storage any = address(af, v ? "::" : "0.0.0.0", ports[v][s]);
        CHECK(!bind(fd, (struct sockaddr *)&any,
                    v ? sizeof(struct sockaddr_in6) : sizeof(struct sockaddr_in)));
        struct group_req req = {.gr_interface = index_, .gr_group = address(af, groups[v][s], 0)};
        if (i % 3 == 0) {
            CHECK(!apply(fd, level, MCAST_JOIN_GROUP, &req, sizeof(req)));
        } else {
            struct group_source_req one = {
                .gsr_interface = index_, .gsr_group = req.gr_group,
                .gsr_source = address(af, sources[v][s], 0),
            };
            CHECK(!apply(fd, level, MCAST_JOIN_SOURCE_GROUP, &one, sizeof(one)));
        }
    }
    puts("listeners ready");
    int remaining = 8;
    for (;;) {
        int n = poll(rx, 6, remaining ? 15000 : 100);
        if (!remaining && !n) break;
        CHECK(n > 0);
        for (int i = 0; i < 6; i++) {
            if (!rx[i].revents) continue;
            CHECK(rx[i].revents == POLLIN);
            unsigned char data[8];
            struct sockaddr_storage from = {0};
            union { struct cmsghdr align; char bytes[128]; } control;
            struct iovec vec = {data, sizeof(data)};
            struct msghdr msg = {
                .msg_name = &from, .msg_namelen = sizeof(from), .msg_iov = &vec, .msg_iovlen = 1,
                .msg_control = control.bytes, .msg_controllen = sizeof(control.bytes),
            };
            CHECK(recvmsg(rx[i].fd, &msg, 0) == 4);
            int v = i / 3, s = i % 3 == 2, id = data[2], probe = data[3], hops = -1;
            CHECK(data[0] == v && data[1] == s && id < 2 && (expect[i] & (1u << id)));
            CHECK(probe <= 4 && !(seen[i][probe] & (1u << id)));
            seen[i][probe] |= 1u << id;
            for (struct cmsghdr *c = CMSG_FIRSTHDR(&msg); c; c = CMSG_NXTHDR(&msg, c)) {
                if (c->cmsg_level == (v ? IPPROTO_IPV6 : IPPROTO_IP)
                        && c->cmsg_type == (v ? IPV6_HOPLIMIT : IP_TTL)) {
                    CHECK(c->cmsg_len == CMSG_LEN(sizeof(hops)));
                    memcpy(&hops, CMSG_DATA(c), sizeof(hops));
                }
            }
            CHECK(hops == (probe == 4));
            struct sockaddr_storage wanted = address(v ? AF_INET6 : AF_INET, sources[v][id], 0);
            CHECK(from.ss_family == wanted.ss_family);
            if (v) {
                CHECK(!memcmp(&((struct sockaddr_in6 *)&from)->sin6_addr,
                              &((struct sockaddr_in6 *)&wanted)->sin6_addr, 16));
            } else {
                CHECK(((struct sockaddr_in *)&from)->sin_addr.s_addr ==
                      ((struct sockaddr_in *)&wanted)->sin_addr.s_addr);
            }
            if (probe == 4) --remaining;
            else ++zero[v][probe];
        }
    }
    for (int i = 0; i < 6; i++) close(rx[i].fd);
    for (int v = 0; v < 2; v++) {
        CHECK(!zero[v][3]);
        printf("zero-hop ipv%d %u %u %u %u\n", v ? 6 : 4,
               zero[v][0], zero[v][1], zero[v][2], zero[v][3]);
    }
    puts("segment multicast ok");
}

int main(int argc, char **argv) {
    setbuf(stdout, NULL);
    index_ = if_nametoindex("eth0");
    CHECK(index_ != 0);
    if (argc == 2 && !strcmp(argv[1], "listen")) {
        receive_segment();
        return 0;
    }
    if (argc == 2 && (!strcmp(argv[1], "3") || !strcmp(argv[1], "4"))) {
        transmit(argv[1][0] - '3');
        return 0;
    }
    CHECK(argc == 1);
    ipv4_legacy();
    dual(AF_INET);
    dual(AF_INET6);
    return 0;
}
