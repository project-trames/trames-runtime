// SPDX-License-Identifier: GPL-3.0-or-later
// Standard Wayland wire protocol, including an XDG toplevel, double-buffered
// wl_shm content updated after fd retirement, and compositor frame callbacks.
#include "arm_probe.h"
typedef unsigned u32;
static long display;
static u32 compositor, shm, shell, serial;
static int released;
static int same(const char *a, const char *b) {
    while (*a && *a == *b) { ++a; ++b; }
    return *a == *b;
}
static int receive(void *bytes, word len) {
    for (word done = 0; done < len;) {
        long n = call(63, display, (char *)bytes + done, len - done);
        if (n <= 0) return 0;
        done += n;
    }
    return 1;
}
static int until(u32 callback) {
    for (;;) {
        u32 h[2], body[4096];
        if (!receive(h, 8)) return 0;
        u32 bytes = h[1] >> 16, op = h[1] & 65535;
        if (bytes < 8 || bytes > sizeof body + 8 || !receive(body, bytes - 8)) return 0;
        if (h[0] == 1 && op == 0) return 0;
        if (h[0] == 2 && op == 0 && bytes >= 20 && body[1] && body[1] <= bytes - 16) {
            const char *name = (const char *)&body[2];
            if (name[body[1] - 1]) return 0;
            if (same(name, "wl_compositor")) compositor = body[0];
            if (same(name, "wl_shm")) shm = body[0];
            if (same(name, "xdg_wm_base")) shell = body[0];
        }
        if (h[0] == 8 && op == 0 && bytes == 12) serial = body[0];
        if (h[0] == 11 && op == 0) released = 1;
        if (h[0] == callback && op == 0 && bytes == (callback == 11 ? 8u : 12u)) return 1;
    }
}
#define OP(words,op) (((words) << 18) | (op))
#define send_words(...) do { u32 msg[] = {__VA_ARGS__}; \
    check(call(64, display, msg, sizeof msg) == sizeof msg); } while (0)
static int bind_global(u32 global, const char *name, u32 id) {
    u32 words[16], len = 1;
    while (name[len - 1]) ++len;
    u32 n = (len + 3) / 4;
    words[0] = 2;
    words[1] = OP(6 + n, 0);
    words[2] = global;
    words[3] = len;
    words[3+n] = 0;
    for (u32 i = 0; i < len; ++i) ((char *)(words + 4))[i] = name[i];
    words[4+n] = 1;
    words[5+n] = id;
    return call(64, display, words, (6 + n) * 4) == (6 + n) * 4;
}
struct message {
    void *name;
    word size;
    struct vector *vec;
    word n;
    void *control;
    word capacity;
    unsigned flags;
};
struct rights { word len; int level, type, fd; };
#ifdef PRESENT_GPU
#include "session_vk.h"
// Present to the very same surface. Release of the last wl_shm buffer
// proves the compositor replaced its scene after GPU completion.
static int present(void) {
    word available=0,instance=0,physical=0,dev=0,queue=0,surface=0,chain=0;
    word pool=0,cmd=0,acquired=0,done=0,images[4];
    u32 count=1,supported=0,index=0,caps[13],formats[4],modes[4];
    static u32 families[256][6];
    VK(109,PTR(&available));
    check(available==1);
    VK(1,PTR(&instance),2);
    VK(3,instance,PTR(&count),PTR(&physical));
    count=0;
    VK(6,physical,PTR(&count),0);
    check(count && count<=256);
    count=256;
    VK(6,physical,PTR(&count),PTR(families));
    unsigned family=0;
    while (family<count && !(families[family][0]&1)) ++family;
    check(family<count);
    int unrelated=call(279,"unrelated",0,0);
    check(unrelated>=0);
    check(trames_vulkan_call(110,(word[16]){instance,unrelated,7,PTR(&surface)},128).value==(word)-1000000000L);
    check(!surface);
    closefd(unrelated);
    VK(111,physical,display,family,PTR(&supported));
    check(supported==1);
    VK(110,instance,display,7,PTR(&surface));
    VK(84,physical,surface,PTR(caps));
    count=0;
    VK(85,physical,surface,PTR(&count),0);
    check(count);
    count=0;
    check(trames_vulkan_call(85,(word[16]){physical,surface,PTR(&count),PTR(formats)},128).value==5);
    check(!count);
    count=2;
    VK(85,physical,surface,PTR(&count),PTR(formats));
    check(count && formats[0]==44);
    count=0;
    VK(86,physical,surface,PTR(&count),0);
    check(count);
    count=0;
    check(trames_vulkan_call(86,(word[16]){physical,surface,PTR(&count),PTR(modes)},128).value==5);
    check(!count);
    count=4;
    VK(86,physical,surface,PTR(&count),PTR(modes));
    check(count && modes[0]==2);
    VK(8,physical,family,PTR(&dev),1);
    VK(10,dev,family,0,PTR(&queue));
    VK(87,dev,surface,2,44,0,64,32,0x12,0,0,PTR(&chain));
    count=0;
    VK(89,dev,chain,PTR(&count),0);
    check(count);
    count=0;
    check(trames_vulkan_call(89,(word[16]){dev,chain,PTR(&count),PTR(images)},128).value==5);
    check(!count);
    count=4;
    VK(89,dev,chain,PTR(&count),PTR(images));
    check(count==2);
    VK(54,dev,PTR(&acquired));
    VK(54,dev,PTR(&done));
    // The first write to this private page after fork is the result of
    // acquiring an image. No second acquire can reuse this binary semaphore
    // until the submit below consumes its signal.
    long dst=six(222,0,4096,3,0x22,-1,0);
    check(dst>0);
    volatile u32 *slot=(volatile u32 *)dst;
    *slot=~0u;
    int gate[2];
    check(!call(59,gate,0,0));
    long child=six(220,17,0,0,0,0,0);
    check(child>=0);
    if (!child) {
        closefd(gate[1]);
        char byte;
        check(!call(63,gate[0],&byte,1));
        call(93,*slot!=~0u,0,0);
        return 1;
    }
    closefd(gate[0]);
    word result=trames_vulkan_call(90,(word[16]){dev,chain,acquired,0,PTR(slot)},128).value;
    index=*slot;
    closefd(gate[1]);
    int status=-1;
    check(four(260,child,&status,0,0)==child && !status);
    check(!call(215,dst,4096,0));
    check(!result);
    check(index<count);
    VK(34,dev,family,2,PTR(&pool));
    VK(36,dev,pool,PTR(&cmd));
    VK(38,dev,cmd,0);
    word image=images[index];
    // Immutable command batch offsets start at byte eight.
    word bytes[]={0, image,0,4096,0,7, image,4096,0,7,1000001002,
                  0x3f800000,0x3f80000000000000ul, 1,0,1,0,1};
    word packet[3][17]={
        {44,dev,cmd,1,4096,0,0,8,1,0},
        {114,dev,cmd,image,7,88,104,1},
        {44,dev,cmd,4096,8192,0,0,48,1,0}
    };
    VK(276,dev,cmd,PTR(packet),3,PTR(bytes),sizeof bytes);
    VK(39,dev,cmd);
    u32 stage=4096;
    word submit[]={PTR(&acquired),1,PTR(&stage),PTR(&cmd),1,PTR(&done),1};
    VK(56,dev,queue,PTR(submit),1,0);
    VK(91,dev,queue,chain,index,PTR(&done),1);
    check(until(11));
    VK(35,dev,pool);
    VK(55,dev,done);
    VK(55,dev,acquired);
    VK(88,dev,chain);
    VK(9,dev);
    VK(82,instance,surface);
    VK(2,instance);
    return 0;
}
#endif
int main(void) {
    static const char path[] = "\1\0/run/user/0/wayland-0";
    display = call(198, 1, 1, 0);
    check(display >= 0 && !call(203, display, path, sizeof path));
    send_words(1, OP(3,1), 2, 1, OP(3,0), 3);
    check(until(3) && compositor && shm && shell);
    check(bind_global(compositor, "wl_compositor", 4));
    check(bind_global(shm, "wl_shm", 5));
    check(bind_global(shell, "xdg_wm_base", 6));
    send_words(4, OP(3,0), 7, 6, OP(4,2), 8, 7, 8, OP(3,1), 9, 7, OP(2,6));
    check(until(8) && serial);
    send_words(8, OP(3,4), serial);
    int file = call(279, "window", 0, 0);
    enum { initial = 3 * 4096, size = 5 * 4096, start = 4092, frame = 64 * 32 * 4 };
    check(file >= 0 && !call(46, file, initial, 0));
    u32 pool[] = {5, OP(4,0), 10, initial};
    struct rights right = {20,1,1,file};
    struct vector vec = {pool,sizeof pool};
    struct message msg = {0,0,&vec,1,&right,sizeof right,0};
    check(call(211, display, &msg, 0) == sizeof pool);
    send_words(10, OP(8,0), 11, start, 64, 32, 256, 1, 1, OP(3,0), 3);
    check(until(3));
    check(!call(46, file, size, 0));
    long addr = six(222, 0, size, 3, 1, file, 0);
    check(addr > 0);
    closefd(file);
    send_words(10, OP(3,2), size, 10, OP(8,0), 12, start+frame, 64, 32, 256, 1,
               10, OP(2,1), 1, OP(3,0), 13);
    check(until(13));
    for (u32 i = 0; i < 3; ++i) {
        if (i == 2) check(released);
        volatile u32 *pixels = (volatile u32 *)(addr + start + (i & 1) * frame);
        for (u32 j = 0; j < frame / 4; ++j) pixels[j] = 0xff112233u + i + j;
        send_words(7, OP(5,1), 11+(i&1), 0, 0, 7, OP(6,2), 0, 0, 64, 32,
                   7, OP(3,3), 14+i, 7, OP(2,6));
        check(until(14+i));
    }
#ifdef PRESENT_GPU
    int status = present();
    if (status) return status;
#endif
    send_words(7, OP(5,1), 0, 0, 0, 7, OP(2,6), 11, OP(2,0), 12, OP(2,0),
               9, OP(2,0), 8, OP(2,0), 7, OP(2,0), 1, OP(3,0), 17);
    check(until(17));
    check(!call(215, addr, size, 0));
    closefd(display);
    return 0;
}
