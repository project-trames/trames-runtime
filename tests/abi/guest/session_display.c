// SPDX-License-Identifier: GPL-3.0-or-later
// A real Linux application against the opt-in short-transfer display device.
#include "arm_probe.h"

struct message {
    void *name;
    word size;
    struct vector *vec;
    word n;
    void *control;
    word capacity;
    unsigned flags;
};
struct rights { word len; int level, type, file, pipe; };

static long client(void) {
    static const char path[] = "\1\0/run/user/0/wayland-0";
    long fd = call(198, 1, 1, 0);
    if (fd < 0 || call(203, fd, path, sizeof path)) return -1;
    return fd;
}

static int transfer(unsigned seed) {
    long fd = client();
    check(fd >= 0);
    int file = call(279, "display", 0, 0), pipe[2];
    check(file >= 0 && !call(59, pipe, 0, 0));
    unsigned char data[1033], received[sizeof data];
    for (word i = 0; i < sizeof data; ++i) data[i] = seed + i;
    check(call(64, file, data, 7) == 7);
    struct rights r = {24, 1, 1, file, pipe[1]};
    struct vector vec = {data, sizeof data};
    struct message m = {0, 0, &vec, 1, &r, sizeof r, 0};
    check(call(211, fd, &m, 0) == sizeof data);
    // Writes after sendmsg must remain visible through the original inode.
    check(call(64, file, data + 7, 1) == 1);
    closefd(file);
    closefd(pipe[1]);
    long replacement = call(279, "reuse", 0, 0);
    check(replacement == file);
    int imported = -1, writer = -1;
    for (word offset = 0; offset < sizeof data;) {
        vec = (struct vector){received + offset, sizeof data - offset};
        m.capacity = sizeof r;
        long n = call(212, fd, &m, 0);
        check(n > 0 && !(m.flags & 8));
        if (!offset) {
            check(m.capacity == 24 && r.len == 24 && r.level == 1 && r.type == 1);
            imported = r.file;
            writer = r.pipe;
        } else check(!m.capacity);
        offset += n;
    }
    for (word i = 0; i < sizeof data; ++i) check(received[i] == data[i]);
    for (word i = 0; i < 99; ++i) received[i] ^= 255;
    check(call(63, imported, received, 8) == 8);
    check(call(64, imported, data, 1) == -9);
    check(call(63, replacement, received, 1) == 0);
    for (word i = 0; i < 8; ++i) check(received[i] == data[i]);
    for (word i = 0; i < 8; ++i) received[i] ^= 255;
    check(call(64, writer, data, 99) == 99);
    closefd(writer);
    for (word offset = 0; offset < 99;) {
        long n = call(63, pipe[0], received + offset, 99 - offset);
        check(n > 0);
        offset += n;
    }
    for (word i = 0; i < 99; ++i) check(received[i] == data[i]);
    check(call(63, pipe[0], received, 1) == 0);
    closefd(pipe[0]);
    closefd(imported);
    closefd(replacement);
    closefd(fd);
    return 0;
}

int main(void) {
    long connections[129], workers[4];
    for (int i = 0; i < 129; ++i) {
        connections[i] = client();
        check(connections[i] >= 0);
    }
    for (int i = 0; i < 129; ++i) {
        char byte;
        check(call(64, connections[i], "x", 1) == 1);
        check(call(63, connections[i], &byte, 1) == 1 && byte == 'x');
        closefd(connections[i]);
    }
    for (int i = 0; i < 4; ++i) {
        workers[i] = six(220, 17, 0, 0, 0, 0, 0);
        check(workers[i] >= 0);
        if (!workers[i]) {
            for (int j = 0; j < 16; ++j) {
                // Close with no I/O while peers may still be accepting.
                long abandoned = client();
                check(abandoned >= 0);
                closefd(abandoned);
                int result = transfer(16 * i + j);
                if (result) return result;
            }
            return 0;
        }
    }
    for (int i = 0; i < 4; ++i) {
        int status = -1;
        check(call(260, workers[i], &status, 0) == workers[i]);
        if (status) return (status >> 8) ?: 1;
    }
    return 0;
}
