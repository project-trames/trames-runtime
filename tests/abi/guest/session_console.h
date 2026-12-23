// SPDX-License-Identifier: GPL-3.0-or-later
// Opt-in local screen transport. The trusted launcher supplies the address
// and ring capacity. No Guest fd, pointer or command is interpreted here.
#ifdef _WIN32
static SOCKET screen_fd;
static HANDLE screen_socket_event;
#define SCREEN_ERROR SOCKET_ERROR
#else
#include <fcntl.h>
#include <arpa/inet.h>
#include <netinet/tcp.h>
#include <sys/socket.h>
static int screen_fd;
#define SCREEN_ERROR (-1)
#endif
static unsigned screen_port, screen_bytes, screen_rows, screen_columns;
static unsigned char *screen_area;
static int screen_closed, screen_eof;
#ifdef SESSION_DISK
// The product receives an already paired endpoint via the launch pipe.
// No address, descriptor or native protocol record comes from Guest RAM.
#ifdef _WIN32
static WSAPROTOCOL_INFOW screen_info;
#endif
static uint64_t *screen_ram_target;
static int screen_grant(void) {
    uint16_t size[2];
    if (fread(size, sizeof size, 1, stdin) != 1 || !size[0] || !size[1]) return 0;
#ifdef _WIN32
    if (fread(&screen_info, sizeof screen_info, 1, stdin) != 1) return 0;
#else
    if (fread(&screen_fd, sizeof screen_fd, 1, stdin) != 1 || screen_fd < 3) return 0;
#endif
    screen_rows = size[0];
    screen_columns = size[1];
    screen_bytes = 65536; // streaming window, not a session byte limit
    screen_port = 1; // enabled, no connect() for disk_command
    return 1;
}
#endif
static int screen_options(int argc, char **argv) {
    if (argc < 9 || strcmp(argv[2], "--capture") || strcmp(argv[argc-5], "--console")) return argc;
    screen_port = session_seconds(argv[argc-4]);
    screen_rows = session_seconds(argv[argc-3]);
    screen_columns = session_seconds(argv[argc-2]);
    screen_bytes = session_seconds(argv[argc-1]);
    if (!screen_port || screen_port > 65535 || screen_rows > 65535 || screen_columns > 65535 ||
        !screen_rows || !screen_columns || screen_bytes < 4096 || screen_bytes > (1u << 30) ||
        (screen_bytes & (screen_bytes-1))) return -1;
    return argc-5;
}
static int screen_reserve(void *ram) {
    if (!screen_port) return 1;
    uint64_t *h = (uint64_t *)((unsigned char *)ram + 0x100000);
#ifdef SESSION_DISK
    // The paired launcher alone may request a working-grant change.
    // Never accept memory control from the standalone TCP terminal.
    if (disk_command) screen_ram_target = h + 46;
#endif
    uint64_t size = 4096 + 3ull * screen_bytes;
    if (size > h[2]-8192-h[5] || (h[5] < LOW_RAM && size > LOW_RAM-h[5])) return 0;
    screen_area = (unsigned char *)ram + h[5];
    // Input and event rings have independent backpressure. Zero is a
    // legacy monitor, one means running and two requests a space wake.
    uint32_t running = 1;
    memcpy(screen_area + 64 * 9, &running, sizeof running);
    memcpy(screen_area + 64 * 10, &running, sizeof running);
    h[27] = UINT64_C(0x54524d5354545931);
    h[28] = h[5];
    h[29] = screen_bytes;
    h[30] = (screen_rows << 16) | screen_columns;
    h[5] += size;
    return 1;
}
static void screen_connect(void) {
    int on = 1;
#ifdef SESSION_DISK
    if (disk_command) {
#ifdef _WIN32
        screen_fd = WSASocketW(FROM_PROTOCOL_INFO, FROM_PROTOCOL_INFO, FROM_PROTOCOL_INFO,
                               &screen_info, 0, WSA_FLAG_OVERLAPPED | WSA_FLAG_NO_HANDLE_INHERIT);
        if (screen_fd == INVALID_SOCKET) exit(2);
#endif
    } else
#endif
    {
        screen_fd = socket(AF_INET, SOCK_STREAM, IPPROTO_TCP);
        struct sockaddr_in addr = {0};
        addr.sin_family = AF_INET;
        addr.sin_port = htons((uint16_t)screen_port);
        addr.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
        if (connect(screen_fd, (struct sockaddr *)&addr, sizeof addr) ||
            setsockopt(screen_fd, IPPROTO_TCP, TCP_NODELAY, (const char *)&on, sizeof on)) exit(2);
    }
#ifdef _WIN32
    screen_socket_event = WSACreateEvent();
    if (!screen_socket_event ||
        WSAEventSelect(screen_fd, screen_socket_event, FD_READ | FD_WRITE | FD_CLOSE)) exit(2);
#else
    if (fcntl(screen_fd, F_SETFL, O_NONBLOCK)) exit(2);
#ifdef __APPLE__
    if (setsockopt(screen_fd, SOL_SOCKET, SO_NOSIGPIPE, &on, sizeof on)) exit(2);
#endif
#endif
#ifdef SESSION_DISK
    if (disk_command && (fwrite("TRM-PTY1", 1, 8, stdout) != 8 || fflush(stdout))) exit(2);
#endif
}
static void screen_close(void) {
#ifdef _WIN32
    closesocket(screen_fd);
    WSACloseEvent(screen_socket_event);
#else
    close(screen_fd);
#endif
}
// Pairs with the acquire/release indices in guest/common/console.rs.
#define SCREEN_FIELD(i) ((uint32_t *)(screen_area+64*(i)))
#ifdef _MSC_VER
static unsigned screen_load(unsigned i) {
    uint32_t n = *(volatile uint32_t *)SCREEN_FIELD(i);
    _ReadWriteBarrier();
    return n;
}
static void screen_store(unsigned i, uint32_t n) {
    _ReadWriteBarrier();
    *(volatile uint32_t *)SCREEN_FIELD(i) = n;
}
#define screen_swap(i,v) ((unsigned)InterlockedExchange((LONG *)SCREEN_FIELD(i),(LONG)(v)))
#else
#define screen_load(i) __atomic_load_n(SCREEN_FIELD(i),__ATOMIC_ACQUIRE)
#define screen_store(i,v) __atomic_store_n(SCREEN_FIELD(i),(v),__ATOMIC_RELEASE)
#define screen_swap(i,v) __atomic_exchange_n(SCREEN_FIELD(i),(v),__ATOMIC_ACQ_REL)
#endif
static int screen_io(char *bytes, unsigned count, int send_bytes) {
    int n;
    for (;;) {
#ifdef __linux__
        int flags = MSG_NOSIGNAL;
#else
        int flags = 0;
#endif
        n = send_bytes ? (int)send(screen_fd, bytes, (int)count, flags)
                       : (int)recv(screen_fd, bytes, (int)count, 0);
        if (n != SCREEN_ERROR) break;
#ifdef _WIN32
        if (WSAGetLastError() == WSAEWOULDBLOCK) return 0;
#else
        if (errno == EINTR) continue;
        if (errno == EAGAIN || errno == EWOULDBLOCK) return 0;
#endif
        break;
    }
    if (n > 0) return n;
    screen_closed = 1;
    screen_store(6, 2);
    return 0;
}
static unsigned screen_span(unsigned index, uint32_t pos, char **where) {
    unsigned used = screen_load(index|1u) - screen_load(index&~1u);
    if (used > screen_bytes) exit(2);
    unsigned room = index & 1 ? screen_bytes-used : used;
    unsigned offset = pos & (screen_bytes-1);
    *where = (char *)screen_area + 4096 + (index/2)*screen_bytes + offset;
    return room < screen_bytes-offset ? room : screen_bytes-offset;
}
// Wire input uses a one-byte kind and a big-endian u32 (data length,
// rows << 16 | columns, signal, EOF, or paired grant). Output is an unframed byte stream.
// Preserve a partial header, never allocate or wait for an entire payload.
static int screen_input(int *readable) {
    static unsigned char header[5];
    static unsigned have, value;
    int progress = 0;
    while (!screen_closed) {
        if (have < 5) {
            int n = screen_io((char *)header+have, 5-have, 0);
            if (!n) { *readable = 1; break; }
            have += (unsigned)n;
            if (have < 5) continue;
            memcpy(&value, header+1, 4);
            value = ntohl(value);
        }
        unsigned kind = header[0];
#ifdef SESSION_DISK
        // Kind 4 is an absolute number of 2 MiB blocks to return. Zero
        // restores the original grant. No terminal event or stdin byte.
        // Kind 5 asks for an absolute mapped size, also in 2 MiB blocks.
        // The paired launcher can only grow within its declared aperture.
        if ((kind == 4 || kind == 5) && screen_ram_target) {
            static unsigned serial;
            uint64_t bytes = (uint64_t)value << 21;
            size_t ram_ceiling = ram_bound();
            uint64_t *target = screen_ram_target + (kind == 5 ? 53 - 46 : 0);
            if (kind == 5 ? bytes <= ram_ceiling || bytes > ram_capacity :
                ram_ceiling < ram_floor || bytes > ram_ceiling - ram_floor) {
                have = 0;
                continue;
            }
            // Reissuing the same target retries rejected offers once.
            uint64_t request = bytes | (++serial & 0x1fffff);
#ifdef SESSION_DISK_STATS
#ifdef _WIN32
            uint64_t previous = (uint64_t)InterlockedCompareExchange64(
                (volatile LONG64 *)(target + 1), 0, 0);
#else
            uint64_t previous = __atomic_load_n(target + 1, __ATOMIC_ACQUIRE);
#endif
            printf("RAM_REQUEST previous=%llu requested=%llu\n",
                   (unsigned long long)previous, (unsigned long long)bytes);
            fflush(stdout);
#endif
#ifdef _WIN32
            InterlockedExchange64((volatile LONG64 *)target, (LONG64)request);
#else
            __atomic_store_n(target, request, __ATOMIC_RELEASE);
#endif
            have = 0;
            progress = 1;
            continue;
        }
#endif
        if (kind == 3 && !value && !screen_eof) {
            screen_eof = 1;
            screen_store(6, 1);
        } else {
            if (kind > 2 || (!kind && (screen_eof || !value)) ||
                (kind == 2 && (!value || value > 64))) exit(2);
            unsigned index = kind ? 5 : 1;
            uint32_t tail = screen_load(index);
            char *ptr;
            unsigned size = screen_span(index, tail, &ptr);
            if (!size) {
                // Arm before rechecking head. If the consumer won the
                // exchange its released head is now visible. Otherwise
                // it observes the armed flag and kicks this pump.
                unsigned wait = kind ? 10 : 9;
                (void)screen_swap(wait, 2);
                size = screen_span(index, tail, &ptr);
                if (!size) break;
                (void)screen_swap(wait, 1);
            }
            if (!kind) {
                int n = screen_io(ptr, size < value ? size : value, 0);
                if (!n) { *readable = 1; break; }
                screen_store(index, tail + (unsigned)n);
                progress = 1;
                value -= (unsigned)n;
                if (value) continue;
            } else {
                if (size < 8) exit(2);
                memcpy(ptr, &kind, 4);
                memcpy(ptr+4, &value, 4);
                screen_store(index, tail+8);
            }
        }
        have = 0;
        progress = 1;
    }
    return progress;
}
static int screen_pump(int *readable, int *writable) {
    if (screen_closed) return 0;
    (void)screen_swap(8, 0);
    int changed = screen_input(readable);
    while (!screen_closed) {
        uint32_t head = screen_load(2);
        char *ptr;
        unsigned size = screen_span(2, head, &ptr);
        if (!size) break;
        int n = screen_io(ptr, size, 1);
        if (!n) { *writable = 1; break; }
        screen_store(2, head+(unsigned)n);
        changed = 1;
    }
    return (changed || screen_closed) && !screen_swap(7, 1);
}
