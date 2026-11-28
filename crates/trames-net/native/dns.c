// SPDX-License-Identifier: GPL-3.0-or-later
// Preserve the host's configured DNS servers and real RR data. Address lookups
// continue to use getaddrinfo, including /etc/hosts and platform name services.
#if defined(__ANDROID__)
#include <android/multinetwork.h>
#include <errno.h>
#include <poll.h>
#elif defined(TRAMES_TARGET_MUSL)
// The target ABI, rather than the C compiler's host headers, selects musl's
// public stateless resolver entry point. The wire arguments are plain C ints
// and byte pointers; no libc-private resolver state crosses this boundary.
extern int res_send(const unsigned char *, int, unsigned char *, int);
#else
#include <resolv.h>
#endif

int trames_dns_send(const unsigned char *query, int query_len,
                    unsigned char *reply, int reply_len) {
#if defined(__ANDROID__)
    // Android's public resolver preserves the app's actual network, including
    // VPN/private DNS. Wait on the existing DNS worker, never on a guest CPU.
    int fd = android_res_nsend(NETWORK_UNSPECIFIED, query, (size_t)query_len, 0);
    if (fd < 0) { errno = -fd; return -1; }
    struct pollfd pending = { .fd = fd, .events = POLLIN };
    int ready;
    do { ready = poll(&pending, 1, 3000); } while (ready < 0 && errno == EINTR);
    if (ready <= 0) {
        int error = ready == 0 ? ETIMEDOUT : errno;
        android_res_cancel(fd);
        errno = error;
        return -1;
    }
    int rcode;
    int size = android_res_nresult(fd, &rcode, reply, (size_t)reply_len);
    if (size < 0) { errno = -size; return -1; }
    return size;
#elif !defined(TRAMES_TARGET_MUSL) && (defined(__APPLE__) || defined(__GLIBC__))
    struct __res_state state = {0};
    if (res_ninit(&state) != 0) return -1;
    state.retrans = 1;
    state.retry = 1;
    int size = res_nsend(&state, query, query_len, reply, reply_len);
#ifdef __APPLE__
    res_ndestroy(&state);
#else
    res_nclose(&state);
#endif
    return size;
#else
    // musl's res_send reads configuration per call and keeps no global mutable
    // resolver context. It is safe to use from the existing two DNS workers.
    return res_send(query, query_len, reply, reply_len);
#endif
}
