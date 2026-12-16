// SPDX-License-Identifier: GPL-3.0-or-later
// Optional inbound byte streams. Only the launching parent can grant an
// already listening 127.0.0.1 socket. Guest bytes never select a host fd,
// address, mapping, syscall or length outside a fixed ring.
#include <arpa/inet.h>
#include <fcntl.h>
#include <limits.h>
#include <sys/socket.h>

enum { LANES = 8, RING = 65536, STRIDE = 3 * RING, HEADER = 4096,
       FORWARD_BASE = 4 << 20,
       FORWARD_IRQ = 37, OPEN = 1 << 8, STOP = 1 << 9, FIN = 1, RESET = 2 };
enum { FORWARD_BELL = ENDPOINT + 56 };
enum { GENERATION, STATUS, RX_TAIL, TX_HEAD, DONE, FLAGS, RX_HEAD, TX_TAIL, WANT_TX };
_Static_assert(HEADER + LANES * STRIDE <= 2 << 20 && ATOMIC_INT_LOCK_FREE == 2, "stream layout");
// Keep a bounded diagnostic prefix without stalling Guest stdout/stderr.
static unsigned char service_log[65536];
static size_t captured, discarded;
static void capture_log(unsigned char *ram, size_t n) {
    size_t room = sizeof(service_log) - captured;
    size_t keep = n < room ? n : room;
    memcpy(service_log + captured, ram + 0x6004, keep);
    captured += keep;
    discarded += n - keep;
}

static int listener = -1;
static uint16_t port;
static unsigned char *window;
static _Atomic uint32_t *events, *kicks;
static unsigned long long accepted, retired, inbound, outbound, bells, interrupts, blocked;
struct stream {
    int fd;
    uint32_t serial, rx, tx, status;
    bool eof, shutdown, failed;
};
static struct stream streams[LANES];
static unsigned long long retired_before_stop, disconnected;
static bool browser_control, browser_reset;

// The integrated terminal can become usable before the extension host
// has started. Observe the application log only at existing exits of
// the sole dynamic vCPU. The network thread never reads guest RAM here.
static void browser_ready(const unsigned char *ram) {
    static size_t inspected;
    if (!browser_reset) return;
    uint32_t used;
    memcpy(&used, ram + 0x6000, sizeof(used));
    if (used > 4092 || used >= sizeof(service_log) - captured) exit(2);
    if (captured + used <= inspected) return;
    // Preview the current partial page. capture_log still owns the
    // committed length and will replace the preview on the next flush.
    memcpy(service_log + captured, ram + 0x6004, used);
    inspected = captured + used;
    service_log[inspected] = 0;
    if (!strstr((const char *)service_log, "[reconnection-grace-time] Extension host: read ")) return;
    static const char signal[] = "EXTENSION\n";
    if (write(STDOUT_FILENO, signal, sizeof(signal)-1) != sizeof(signal)-1) exit(2);
    browser_reset = false;
}

static void nonblocking(int fd) {
    int flags = fcntl(fd, F_GETFL);
    if (flags < 0 || fcntl(fd, F_SETFL, flags | O_NONBLOCK)) exit(2);
}
#ifdef GUEST_STORE
#ifdef __APPLE__
#include <libproc.h>
#endif
static bool listening(int fd) {
#ifdef __APPLE__
    // Darwin returns ENOPROTOOPT for getsockopt(SO_ACCEPTCONN).
    struct socket_fdinfo info;
    return proc_pidfdinfo(getpid(), fd, PROC_PIDFDSOCKETINFO, &info, sizeof(info)) == sizeof(info) &&
           info.psi.soi_kind == SOCKINFO_TCP && info.psi.soi_proto.pri_tcp.tcpsi_state == TSI_S_LISTEN;
#else
    int value;
    socklen_t size = sizeof(value);
    return !getsockopt(fd, SOL_SOCKET, SO_ACCEPTCONN, &value, &size) && value;
#endif
}
static unsigned number(const char *s, unsigned max) {
    char *end;
    errno = 0;
    unsigned long n = strtoul(s, &end, 10);
    if (!*s || *end || errno || !n || n > max) exit(2);
    return (unsigned)n;
}
static void authorized(const char *descriptor, const char *destination) {
    listener = (int)number(descriptor, INT_MAX);
    port = (uint16_t)number(destination, 65535);
    struct sockaddr_in a;
    socklen_t size = sizeof(a);
    int value = 0;
    socklen_t len = sizeof(value);
    if (listener <= STDERR_FILENO ||
        getsockname(listener, (struct sockaddr *)&a, &size) || size != sizeof(a) ||
        a.sin_family != AF_INET || a.sin_addr.s_addr != htonl(INADDR_LOOPBACK) ||
        !listening(listener) ||
        getsockopt(listener, SOL_SOCKET, SO_TYPE, &value, &len) || value != SOCK_STREAM) exit(2);
    nonblocking(listener);
    for (int i = 0; i < LANES; ++i) streams[i].fd = -1;
}

#endif

static void stream_setup(unsigned char *ram) {
    // Revoke any launch bytes claiming to supply a device.
    uint64_t cap = 0;
    if (listener >= 0) {
        cap = UINT64_C(0x54524d5300010000) | port;
        window = ram + RAM + volume_bytes + CHILD_BYTES + USER_BYTES + FORWARD_BASE;
        events = (_Atomic uint32_t *)window;
        kicks = events + 1;
    }
    memcpy(ram + 0x11f0c8, &cap, sizeof(cap));
}
static unsigned char *area(int i) { return window + HEADER + i * STRIDE; }
static _Atomic uint32_t *control(int i) { return (_Atomic uint32_t *)area(i); }
static void notify_guest(uint32_t mask) {
    if (mask && !atomic_fetch_or_explicit(events, mask, memory_order_release)) {
        ++interrupts;
        pulse(FORWARD_IRQ);
    }
}
static void notify_host(void) {
    ++bells;
    ssize_t n;
    do { n = write(grant[1], "n", 1); } while (n < 0 && errno == EINTR);
    if (n != 1 && !(n < 0 && errno == EAGAIN)) exit(2);
}
static uint32_t distance32(uint32_t tail, uint32_t head) {
    uint32_t n = tail - head;
    if (n > RING) exit(2);
    return n;
}
static size_t contiguous(uint32_t pos, uint32_t n) {
    uint32_t left = RING - pos % RING;
    return left < n ? left : n;
}

static void incoming(int i) {
    struct sockaddr_in peer;
    socklen_t len = sizeof(peer);
    int fd = accept(listener, (struct sockaddr *)&peer, &len);
    if (fd < 0) {
        if (errno == EAGAIN || errno == EINTR || errno == ECONNABORTED) return;
        exit(2);
    }
    if (len != sizeof(peer) || peer.sin_family != AF_INET ||
        (ntohl(peer.sin_addr.s_addr) >> 24) != 127 || !peer.sin_port) {
        close(fd);
        return;
    }
    nonblocking(fd);
#ifdef __APPLE__
    int on = 1;
    if (setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &on, sizeof(on))) exit(2);
#endif
    struct stream *s = &streams[i];
    if (s->serial == UINT32_MAX) exit(2);
    *s = (struct stream){.fd=fd, .serial=s->serial+1, .status=(uint32_t)ntohs(peer.sin_port)<<16};
    _Atomic uint32_t *c = control(i);
    // The old generation has been acknowledged and drained before reuse.
    for (int j = STATUS; j <= WANT_TX; ++j) if (j != DONE) atomic_store_explicit(c+j, 0, memory_order_relaxed);
    atomic_store_explicit(c+STATUS, s->status, memory_order_relaxed);
    atomic_store_explicit(c+GENERATION, s->serial, memory_order_release);
    ++accepted;
    notify_guest(1u << i);
}

static void failed(int i) {
    struct stream *s = &streams[i];
    s->failed = true;
    atomic_store_explicit(control(i)+STATUS, s->status | RESET, memory_order_release);
    notify_guest(1u << i);
}

// Only this event source owns host streams. The vCPU never blocks in
// accept/read/write. Counters in the provider are authoritative.
static short advance(int i, short revents) {
    struct stream *s = &streams[i];
    _Atomic uint32_t *c = control(i);
    bool done = atomic_load_explicit(c+DONE, memory_order_acquire) == s->serial;
    uint32_t flags = atomic_load_explicit(c+FLAGS, memory_order_acquire);
    if (flags & RESET) s->failed = true;
    if (!s->failed && (revents & (POLLERR | POLLNVAL))) failed(i);
    if (!s->failed && !s->eof && !done && (revents & (POLLIN | POLLHUP))) {
        uint32_t room = RING - distance32(s->rx, atomic_load_explicit(c+RX_HEAD, memory_order_acquire));
        if (room) {
            ssize_t n = recv(s->fd, area(i) + RING + s->rx % RING, contiguous(s->rx, room), 0);
            if (n > 0) {
                inbound += n;
                s->rx += (uint32_t)n;
                atomic_store_explicit(c+RX_TAIL, s->rx, memory_order_release);
                notify_guest(1u << i);
            } else if (!n) {
                s->eof = true;
                atomic_store_explicit(c+STATUS, s->status | FIN, memory_order_release);
                notify_guest(1u << i);
            } else if (errno != EAGAIN && errno != EINTR) failed(i);
        }
    }
    uint32_t used = distance32(atomic_load_explicit(c+TX_TAIL, memory_order_acquire), s->tx);
    if (used && !s->failed && !s->shutdown) {
#ifdef __APPLE__
        const int mode = 0;
#else
        const int mode = MSG_NOSIGNAL;
#endif
        ssize_t n = send(s->fd, area(i) + 2 * RING + s->tx % RING, contiguous(s->tx, used), mode);
        if (n > 0) {
            outbound += n;
            used -= (uint32_t)n;
            s->tx += (uint32_t)n;
            atomic_store_explicit(c+TX_HEAD, s->tx, memory_order_release);
            if (atomic_exchange_explicit(c+WANT_TX, 0, memory_order_acq_rel)) {
                ++blocked;
                notify_guest(1u << i);
            }
        } else if (n == 0 || (errno != EAGAIN && errno != EINTR)) failed(i);
    }
    if (done && (s->failed || !used)) {
        if (s->failed) {
            struct linger reset = {1, 0};
            (void)setsockopt(s->fd, SOL_SOCKET, SO_LINGER, &reset, sizeof(reset));
        }
        close(s->fd);
        s->fd = -1;
        ++retired;
        notify_guest(1u << i);
        return 0;
    }
    if (s->failed) return 0;
    if (!used && (flags & FIN) && !s->shutdown) {
        shutdown(s->fd, SHUT_WR);
        s->shutdown = true;
    }
    short want = used ? POLLOUT : 0;
    if (!s->eof && !done &&
        distance32(s->rx, atomic_load_explicit(c+RX_HEAD, memory_order_acquire)) < RING) want |= POLLIN;
    return want;
}

static void *network(void *unused) {
    (void)unused;
    bool ready = false, stopping = false;
    unsigned long long resume_at = 0;
    struct pollfd p[LANES+3] = {{grant[0], POLLIN, 0}, {-1, POLLIN, 0}, {-1, POLLIN, 0}};
    for (;;) {
        int vacant = -1;
        for (int i = 0; i < LANES; ++i) {
            struct stream *s = &streams[i];
            short want = s->fd < 0 ? 0 : advance(i, p[i+3].revents);
            if (s->fd < 0 && vacant < 0) vacant = i;
            p[i+3] = (struct pollfd){want ? s->fd : -1, want, 0};
        }
        p[1].fd = ready && !stopping && vacant >= 0 ? listener : -1;
        p[2].fd = ready && !stopping ? STDIN_FILENO : -1;
        int result;
        do { result = poll(p, LANES+3, -1); } while (result < 0 && errno == EINTR);
        if (result < 0) exit(2);
        if (p[0].revents) {
            char buffer[128];
            ssize_t n = read(grant[0], buffer, sizeof(buffer));
            if (n < 0 && errno == EINTR) continue;
            if (n < 0) exit(2);
            if (!n) break;
            uint32_t bits = atomic_exchange_explicit(kicks, 0, memory_order_acq_rel);
            ready |= (bits & OPEN) != 0;
        }
        if (p[2].revents) {
            // Browser fixture only. Drop existing transports through
            // normal reset handling, keeping the grant and VM alive.
            char command;
            ssize_t n = browser_control ? read(STDIN_FILENO, &command, 1) : 0;
            if (n < 0 && errno == EINTR) continue;
            if (n == 1 && command == 'D') {
                resume_at = accepted + 2;
                for (int i = 0; i < LANES; ++i) {
                    if (streams[i].fd >= 0 && !streams[i].failed) {
                        failed(i);
                        ++disconnected;
                    }
                }
            } else {
                retired_before_stop = retired;
                stopping = true;
                notify_guest(STOP);
            }
        }
        if (!stopping && (p[1].revents & POLLIN)) incoming(vacant);
        // Wait for two replacement transports, not a fixed sleep. The
        // client also checks both application-level connection identities.
        if (resume_at && accepted >= resume_at) {
            static const char signal[] = "RESUMING\n";
            if (write(STDOUT_FILENO, signal, sizeof(signal)-1) != sizeof(signal)-1) exit(2);
            resume_at = 0;
        }
    }
    for (int i=0; i<LANES; ++i) if (streams[i].fd>=0) close(streams[i].fd);
    close(listener);
    return NULL;
}
