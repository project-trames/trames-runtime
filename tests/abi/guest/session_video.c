// SPDX-License-Identifier: GPL-3.0-or-later
// Synthetic gray IDR from the native decoder tests. No Vulkan grant required.
#include "arm_probe.h"
extern long video_call(word, const word*, word);
#ifdef __x86_64__
asm(".text\n.p2align 4\nvideo_call:\n"
    "movl $0x10007,%r10d\n movl $1,%r11d\n .byte 0x0f,0x0b,0x54,0x52\n ret\n");
#else
asm(".text\n.p2align 2\nvideo_call:\n"
    "movz x16,#7\n movk x16,#1,lsl #16\n movz x17,#1\n hlt #0x5452\n ret\n");
#endif
#define VIDEO(op, ...) video_call(op, (word[16]){__VA_ARGS__}, 128)
static const unsigned char sps[] = {103, 66, 192, 13, 218, 5, 7,  236, 4,   64, 0,
                                    0,   3,  0,   64, 0,   0, 15, 3,   197, 10, 168};
static const unsigned char pps[] = {104, 206, 15, 44, 128};
#include "gray_idr.h"
#include "../../../crates/trames-video/guest/picture.h"
static unsigned char pixels[115200];
int main(void) {
    long caps = VIDEO(0, 0);
    check(caps > 0 && (caps & 1));
    long decoder = VIDEO(1, 320, 240, 0);
    check(decoder > 0);
    long fd = call(19, 0, CE, 0);
    check(fd >= 0);
    long surface = VIDEO(3, fd, 320, 240);
    check(surface > 0);
    static TramesPicture pic = {.version = 1,
                                .width_mbs = 20,
                                .height_mbs = 15,
                                .refs = 1,
                                .flags = 0x8040,
                                .poc_type = 2,
                                .direct = 1,
                                .init_qp = -3,
                                .chroma = -2,
                                .second_chroma = -2,
                                .deblock = 1};
    static TramesMatrix matrix;
    for (unsigned j = 0; j < 16; j++)
        pic.ref[j].id = UINT32_MAX;
    for (unsigned j = 0; j < sizeof matrix; j++)
        ((volatile unsigned char*)&matrix)[j] = 16;
    for (unsigned i = 0; i < 4; i++) {
        if (caps & TRAMES_H264_PICTURE)
            check(VIDEO(5, decoder, surface, (word)&pic, sizeof pic, (word)&matrix, sizeof matrix,
                        (word)sample, sizeof sample) == 0);
        else
            check(VIDEO(5, decoder, surface, (word)sps, sizeof sps, (word)pps, sizeof pps,
                        (word)sample, sizeof sample) == 0);
        word event = 0, size[2] = {0}, planes[8] = {0};
        check(call(63, fd, &event, 8) == 8 && event == 1);
        long result = VIDEO(6, surface);
        if (result)
            return 100 - result;
        check(VIDEO(7, surface, (word)pixels, sizeof pixels, (word)size) == 0);
        check(size[0] == 320 && size[1] == 240);
        for (unsigned j = 0; j < sizeof pixels; j++)
            check(pixels[j] == (j < 76800 ? 126 : 128));
        check(VIDEO(8, surface, (word)planes) == 0);
        check(planes[0] == 320 && planes[1] == 240 && planes[2] != planes[3]);
        closefd(planes[2]);
        closefd(planes[3]);
    }
    check(VIDEO(4, surface) == 0);
    closefd(fd);
    check(VIDEO(2, decoder) == 0);
    return 0;
}
