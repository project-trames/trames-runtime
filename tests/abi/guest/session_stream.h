// SPDX-License-Identifier: GPL-3.0-or-later
// Explicit local Ethernet attachment for boards without vhost. QEMU
// stream framing: big-endian u32 length followed by one Ethernet frame.
// The monitor owns the stream. Private RX/TX pairs can also run on a
// vCPU during an existing TX doorbell exit.
#include "session_queue.h"
#ifdef _WIN32
#pragma comment(lib, "Ws2_32.lib")
static SOCKET net_fd;
static HANDLE net_bell, net_socket_event;
static WHV_PARTITION_HANDLE net_vm;
#else
#include <sys/event.h>
#include <netinet/tcp.h>
static int net_fd, net_events;
#endif
static unsigned net_port, net_count;
static unsigned net_pairs = 1;
static struct net_queue net_rx, net_tx;
#ifdef SESSION_DISK
#include "session_gateway.h"
#else
#define net_outbound 0
#endif

static int net_enabled(void) { return net_outbound || net_port; }

static int stream_active(void) {
#ifdef SESSION_GPU
    if (gpu_device) return 1;
#endif
#ifdef SESSION_DISK
    if (disk_pages) return 1;
#endif
#ifdef SESSION_CONSOLE
    if (screen_port) return 1;
#endif
    return net_enabled();
}

static int net_options(int argc, char **argv) {
    if (argc != 7 || strcmp(argv[2], "--capture") || strcmp(argv[4], "--net-stream")) return argc;
    net_port = session_seconds(argv[5]);
    net_count = session_seconds(argv[6]);
    return net_port && net_port <= 65535 && net_depth(net_count) ? 4 : -1;
}
#ifdef _MSC_VER
__declspec(noreturn)
#endif
static void net_error(const char *where) {
#ifdef _WIN32
    fprintf(stderr, "Ethernet %s (Winsock %d)\n", where, WSAGetLastError());
#else
    fprintf(stderr, "Ethernet %s (errno %d)\n", where, errno);
#endif
    exit(2);
}
static void net_invalid(const char *reason) {
    fprintf(stderr, "Ethernet %s\n", reason);
    exit(2);
}
#ifdef _WIN32
static void net_kick(void) {
    if (!SetEvent(net_bell)) net_error("kick");
}
static void net_irq(void) {
    WHV_INTERRUPT_CONTROL irq = {0};
    irq.Type = WHvX64InterruptTypeFixed;
    irq.Vector = 66;
    HRESULT hr = WHvRequestInterrupt(net_vm, &irq, sizeof irq);
    if (FAILED(hr)) {
        fprintf(stderr, "Ethernet interrupt %#lx\n", (unsigned long)hr);
        exit(2);
    }
}
#ifdef SESSION_DESKTOP
extern int session_desktop_wait(const void *, intptr_t, intptr_t, intptr_t);
#endif
static int net_wait(HANDLE cpu) {
#ifdef SESSION_DISK
#ifdef SESSION_DESKTOP
    int desktop = gpu_device && screen_port && !net_port;
#else
    int desktop = 0;
#endif
    if (net_outbound || desktop) {
        HANDLE screen = NULL;
#ifdef SESSION_CONSOLE
        if (screen_port && !screen_closed) screen = screen_socket_event;
#endif
        int active;
#ifdef SESSION_DESKTOP
        if (desktop)
            active = session_desktop_wait(net_owner, (intptr_t)net_bell, (intptr_t)screen, (intptr_t)cpu);
        else
#endif
            active = session_net_wait(net_owner, (intptr_t)net_bell, (intptr_t)screen, (intptr_t)cpu);
        if (active < 0) net_error("gateway wait");
#ifdef SESSION_CONSOLE
        if (active && screen) {
            WSANETWORKEVENTS pending;
            if (WSAEnumNetworkEvents(screen_fd, screen, &pending)) net_error("screen event");
        }
#endif
        return active;
    }
#endif
    HANDLE waiters[4] = {cpu, net_bell};
    DWORD count = 2;
    if (net_port) waiters[count++] = net_socket_event;
#ifdef SESSION_CONSOLE
    if (screen_port && !screen_closed) waiters[count++] = screen_socket_event;
#endif
    DWORD index = WaitForMultipleObjects(count, waiters, FALSE, INFINITE) - WAIT_OBJECT_0;
    if (index >= count) net_error("wait");
    if (index < 2) return (int)index;
    SOCKET fd = net_fd;
#ifdef SESSION_CONSOLE
    if (waiters[index] == screen_socket_event) fd = screen_fd;
#endif
    WSANETWORKEVENTS events;
    if (WSAEnumNetworkEvents(fd, waiters[index], &events)) net_error("socket event");
    return 1;
}
#else
static void net_event(uintptr_t id) {
    struct kevent event;
    EV_SET(&event, id, EVFILT_USER, 0, NOTE_TRIGGER, 0, NULL);
    while (kevent(net_events, &event, 1, NULL, 0, NULL) < 0)
        if (errno != EINTR) net_error("signal");
}
static void net_kick(void) { net_event(1); }
static void net_irq(void) {
    if (__builtin_available(macOS 15.0, *)) {
        if (hv_gic_set_spi(32, true) != HV_SUCCESS) net_error("interrupt");
    } else net_error("GIC");
}
static int net_wait(void) {
    struct kevent events[4];
    int n;
    const struct timespec *timeout = NULL;
#ifdef SESSION_DISK
    const struct timespec drain = {0, 0};
    if (net_outbound) {
        // kqueue itself is readable for a kick, CPU exit or console event.
        // If only DNS or a native socket woke us, do not sleep a second time.
        if (session_net_wait(net_owner, net_events, 0, 0) < 0) net_error("gateway wait");
        timeout = &drain;
    }
#endif
    do { n = kevent(net_events, NULL, 0, events, 4, timeout); } while (n < 0 && errno == EINTR);
    if (n < 0) net_error("wait");
    for (int i = 0; i < n; ++i)
        if (events[i].filter == EVFILT_USER && events[i].ident == 2) return 0;
    return 1;
}
#endif
static int net_register(uint64_t address, uint64_t first, uint64_t extra) {
    return net_enabled() ? net_register_index(address, first, extra, net_pairs) : -1;
}
static void net_doorbell(unsigned queue) {
#ifdef SESSION_DISK
    if (net_pairs > 1 && (queue & 1) && gateway_assist(queue / 2)
        && gateway_turn_pair((uint16_t)(queue / 2), 1))
        net_irq();
#else
    (void)queue;
#endif
    // Refresh the combined native wait after any inline change. A busy
    // owner also gets a fresh turn if a kick raced its final recheck.
    net_kick();
}
static void net_open(void *ram) {
#ifdef SESSION_GPU
    if (gpu_device) session_gpu_enable_queue(gpu_device, net_kick);
#endif
#ifdef SESSION_DISK
    disk_enable_reads(net_kick);
#endif
#ifdef _WIN32
    WSADATA data;
    if (WSAStartup(MAKEWORD(2, 2), &data)) net_error("WSAStartup");
    net_bell = CreateEvent(NULL, FALSE, FALSE, NULL);
    if (!net_bell) net_error("events");
#else
    net_events = kqueue();
    struct kevent e[2];
    EV_SET(&e[0], 1, EVFILT_USER, EV_ADD | EV_CLEAR, 0, 0, NULL);
    EV_SET(&e[1], 2, EVFILT_USER, EV_ADD | EV_CLEAR, 0, 0, NULL);
    if (kevent(net_events, e, 2, NULL, 0, NULL)) net_error("events");
#endif
#ifdef SESSION_CONSOLE
    if (screen_port) {
        screen_connect();
#ifndef _WIN32
        EV_SET(&e[0], screen_fd, EVFILT_READ, EV_ADD | EV_CLEAR, 0, 0, NULL);
        EV_SET(&e[1], screen_fd, EVFILT_WRITE, EV_ADD | EV_CLEAR, 0, 0, NULL);
        if (kevent(net_events, e, 2, NULL, 0, NULL)) net_error("screen events");
#endif
    }
#endif
    if (!net_enabled()) return;
#ifdef SESSION_DISK
    if (net_outbound) {
        net_pairs = net_private_pairs(ram);
#ifdef SESSION_NET_STATS
        // A measurement build can reduce the width on a fixed CPU grant.
#ifdef _WIN32
        char width_value[32];
        DWORD length = GetEnvironmentVariableA("TRAMES_TEST_NET_PAIRS", width_value, sizeof width_value);
        if (length >= sizeof width_value) net_invalid("test pair count");
        const char *width = length ? width_value : NULL;
#else
        const char *width = getenv("TRAMES_TEST_NET_PAIRS");
#endif
        if (width) {
            unsigned requested = session_seconds(width);
            if (!requested || requested > net_pairs) net_invalid("test pair count");
            net_pairs = requested;
        }
#endif
        int offer = ((uint64_t *)((unsigned char *)ram + 0x100000))[2] >= (512ull << 20);
        net_count = offer ? 32 : 256;
        struct net_layout layout = net_reserve_pairs(ram, net_count, offer ? NET_GSO_STRIDE : NET_STRIDE, &net_pairs);
        int udp = offer && net_private_udp(ram);
#ifdef SESSION_NET_STATS
#ifdef _WIN32
        if (GetEnvironmentVariableA("TRAMES_TEST_NET_LEGACY_UDP", NULL, 0)) udp = 0;
#else
        if (getenv("TRAMES_TEST_NET_LEGACY_UDP")) udp = 0;
#endif
#endif
        gateway_open(layout, net_private_rx(ram), udp);
        return;
    }
#endif
    struct net_layout r = net_reserve(ram, net_count);
    net_rx = net_queue_at(r, 0);
    net_tx = net_queue_at(r, 1);
    net_fd = socket(AF_INET, SOCK_STREAM, IPPROTO_TCP);
    struct sockaddr_in addr = {0};
    addr.sin_family = AF_INET;
    addr.sin_port = htons((uint16_t)net_port);
    addr.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    int on = 1;
    if (connect(net_fd, (struct sockaddr *)&addr, sizeof addr) ||
        setsockopt(net_fd, IPPROTO_TCP, TCP_NODELAY, (const char *)&on, sizeof on))
        net_error("connect");
#ifdef _WIN32
    net_socket_event = WSACreateEvent();
    if (!net_socket_event ||
        WSAEventSelect(net_fd, net_socket_event, FD_READ | FD_WRITE | FD_CLOSE))
        net_error("events");
#else
    EV_SET(&e[0], net_fd, EVFILT_READ, EV_ADD | EV_CLEAR, 0, 0, NULL);
    EV_SET(&e[1], net_fd, EVFILT_WRITE, EV_ADD | EV_CLEAR, 0, 0, NULL);
    if (setsockopt(net_fd, SOL_SOCKET, SO_NOSIGPIPE, &on, sizeof on) ||
        fcntl(net_fd, F_SETFL, O_NONBLOCK) || kevent(net_events, e, 2, NULL, 0, NULL))
        net_error("events");
#endif
}

struct net_packet {
    char bytes[4 + NET_FRAME];
    unsigned offset, end;
};
static struct net_packet net_incoming, net_outgoing;
// Partial I/O and backpressure in either direction must never stall
// the other queue. Hold at most one frame outside each bounded ring.
static int net_io(struct net_packet *p, unsigned tx) {
    while (p->offset < p->end) {
        char *ptr = p->bytes + p->offset;
        int size = (int)(p->end - p->offset);
        int n = tx ? (int)send(net_fd, ptr, size, 0) : (int)recv(net_fd, ptr, size, 0);
        if (n < 0) {
#ifdef _WIN32
            if (WSAGetLastError() == WSAEWOULDBLOCK) return 0;
#else
            if (errno == EINTR) continue;
            if (errno == EAGAIN || errno == EWOULDBLOCK) return 0;
#endif
            net_error("I/O");
        }
        if (!n) net_invalid("disconnected");
        p->offset += (unsigned)n;
    }
    return 1;
}
static int net_receive(void) {
    if (!net_incoming.end) {
        net_incoming.end = 4;
        net_incoming.offset = 0;
    }
    if (net_incoming.end == 4) {
        if (!net_io(&net_incoming, 0)) return 0;
        uint32_t size;
        memcpy(&size, net_incoming.bytes, 4);
        size = ntohl(size);
        if (size < 14 || size > NET_FRAME) net_invalid("frame length");
        net_incoming.end += size;
    }
    return net_io(&net_incoming, 0);
}
static int net_pump(struct net_queue *q) {
    unsigned n = 0;
    net_store(net_flags(q), 1);
    for (; n < q->ring.count; ++n) {
        if (q->tx ? !net_io(&net_outgoing, 1) : !net_receive()) break;
        struct net_buffer buf;
        int ready = net_next(q, &buf, NET_WAIT);
        if (ready < 0) net_invalid("descriptor");
        if (!ready) break;
        if (q->tx) {
            if (buf.data[0] || buf.data[1]) net_invalid("unnegotiated offload");
            uint32_t len = buf.size - NET_HEADER, prefix = htonl(len);
            memcpy(net_outgoing.bytes, &prefix, 4);
            memcpy(net_outgoing.bytes + 4, buf.data + NET_HEADER, len);
            net_outgoing.offset = 0;
            net_outgoing.end = 4 + len;
            net_complete(q, buf.id, 0);
        } else {
            unsigned len = net_incoming.end - 4;
            memset(buf.data, 0, NET_HEADER);
            memcpy(buf.data + NET_HEADER, net_incoming.bytes + 4, len);
            net_incoming.end = 0;
            net_complete(q, buf.id, NET_HEADER + len);
        }
    }
    if (n) net_publish(q);
    return (int)n;
}
static void net_service(void) {
#ifdef SESSION_GPU
    if (gpu_device) session_gpu_service(gpu_device);
#endif
#ifdef SESSION_DISK
    if (disk_service()) net_irq();
#endif
#ifdef SESSION_CONSOLE
    int rd = 0, wr = 0;
    if (screen_port && screen_pump(&rd, &wr)) net_irq();
#endif
#ifdef SESSION_DISK
    if (net_outbound) {
        if (gateway_turn()) net_irq();
        return;
    }
#endif
    if (!net_port) return;
    int rx, tx;
    do {
        rx = net_pump(&net_rx);
        tx = net_pump(&net_tx);
        if (rx || tx) net_irq();
    } while ((unsigned)rx == net_count || (unsigned)tx == net_count);
}
static void net_close(void) {
#ifdef SESSION_CONSOLE
    if (screen_port) screen_close();
#endif
#ifdef SESSION_DISK
    gateway_close();
#endif
#ifdef SESSION_NET_STATS
    if (net_enabled())
#else
    if (net_port)
#endif
        fprintf(stderr, "Ethernet rx=%llu tx=%llu\n", net_rx.frames, net_tx.frames);
#ifdef _WIN32
    if (net_port) { closesocket(net_fd); WSACloseEvent(net_socket_event); }
    CloseHandle(net_bell);
    WSACleanup();
#else
    close(net_events);
    if (net_port) close(net_fd);
#endif
}
