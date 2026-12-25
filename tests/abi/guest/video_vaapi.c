// SPDX-License-Identifier: GPL-3.0-or-later
// Linux driver ABI probe. Build with libva headers and -ldl and run in Trames.
#include <dlfcn.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>
#include <va/va_backend.h>
#include <va/va_drmcommon.h>
#include "gray_idr.h"
#define CHECK(expr)                                                                                \
    do {                                                                                           \
        int r = (expr);                                                                            \
        if (r) {                                                                                   \
            fprintf(stderr, "%s failed (%d)\n", #expr, r);                                         \
            return 1;                                                                              \
        }                                                                                          \
    } while (0)
int main(void) {
    void* lib = dlopen("/usr/local/lib/dri/trames_drv_video.so", RTLD_NOW);
    if (!lib) {
        fprintf(stderr, "%s\n", dlerror());
        return 1;
    }
    VAStatus (*init)(VADriverContextP) = dlsym(lib, "__vaDriverInit_1_0");
    CHECK(!init);
    struct VADriverVTable v = {0};
    struct VADriverContext ctx = {.vtable = &v};
    CHECK(init(&ctx));
    VAConfigID config;
    VASurfaceID surface;
    VAContextID context;
    CHECK(v.vaCreateConfig(&ctx, VAProfileH264ConstrainedBaseline, VAEntrypointVLD, NULL, 0,
                           &config));
    CHECK(v.vaCreateSurfaces(&ctx, 320, 240, VA_RT_FORMAT_YUV420, 1, &surface));
    CHECK(v.vaCreateContext(&ctx, config, 320, 240, VA_PROGRESSIVE, &surface, 1, &context));
    VAPictureParameterBufferH264 p = {0};
    p.CurrPic.picture_id = surface;
    for (int i = 0; i < 16; i++)
        p.ReferenceFrames[i].flags = VA_PICTURE_H264_INVALID;
    p.picture_width_in_mbs_minus1 = 19;
    p.picture_height_in_mbs_minus1 = 14;
    p.num_ref_frames = 1;
    p.seq_fields.bits.frame_mbs_only_flag = 1;
    p.seq_fields.bits.chroma_format_idc = 1;
    p.seq_fields.bits.pic_order_cnt_type = 2;
    p.seq_fields.bits.direct_8x8_inference_flag = 1;
    p.pic_fields.bits.reference_pic_flag = 1;
    p.pic_fields.bits.deblocking_filter_control_present_flag = 1;
    p.pic_init_qp_minus26 = -3;
    p.chroma_qp_index_offset = p.second_chroma_qp_index_offset = -2;
    VAIQMatrixBufferH264 q;
    memset(&q, 16, sizeof q);
    VASliceParameterBufferH264 slice = {.slice_type = 2, .slice_data_size = sizeof sample - 4};
    VABufferID ids[4];
    CHECK(v.vaCreateBuffer(&ctx, context, VAPictureParameterBufferType, sizeof p, 1, &p, ids));
    CHECK(v.vaCreateBuffer(&ctx, context, VAIQMatrixBufferType, sizeof q, 1, &q, ids + 1));
    CHECK(v.vaCreateBuffer(&ctx, context, VASliceParameterBufferType, sizeof slice, 1, &slice,
                           ids + 2));
    CHECK(v.vaCreateBuffer(&ctx, context, VASliceDataBufferType, sizeof sample - 4, 1,
                           (void*)(sample + 4), ids + 3));
#ifndef TRAMES_TEST_IMPORT
    VAImage image;
    VAImageFormat fmt = {.fourcc = VA_FOURCC_NV12};
    CHECK(v.vaCreateImage(&ctx, &fmt, 320, 240, &image));
#else
    static unsigned char expected[115200];
    memset(expected, 126, 76800);
    memset(expected + 76800, 128, 38400);
#endif
    for (int i = 0; i < 4; i++) {
        CHECK(v.vaBeginPicture(&ctx, context, surface));
        CHECK(v.vaRenderPicture(&ctx, context, ids, 4));
        CHECK(v.vaEndPicture(&ctx, context));
        CHECK(v.vaSyncSurface(&ctx, surface));
#ifndef TRAMES_TEST_IMPORT
        CHECK(v.vaGetImage(&ctx, surface, 0, 0, 320, 240, image.image_id));
        void* pixels;
        CHECK(v.vaMapBuffer(&ctx, image.buf, &pixels));
        CHECK(image.data_size != 115200);
        for (unsigned j = 0; j < image.data_size; j++)
            CHECK(((unsigned char*)pixels)[j] != (j < 76800 ? 126 : 128));
        CHECK(v.vaUnmapBuffer(&ctx, image.buf));
#endif
        VADRMPRIMESurfaceDescriptor d;
        CHECK(v.vaExportSurfaceHandle(
            &ctx, surface, VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2,
            VA_EXPORT_SURFACE_READ_ONLY | VA_EXPORT_SURFACE_SEPARATE_LAYERS, &d));
        CHECK(d.num_objects != 2 || d.num_layers != 2);
#ifdef TRAMES_TEST_IMPORT
        int fds[] = {d.objects[0].fd, d.objects[1].fd};
        TRAMES_TEST_IMPORT(&d, fds, expected);
#else
        for (int plane = 0; plane < 2; plane++) {
            size_t size = d.objects[plane].size;
            int fd = d.objects[plane].fd;
            unsigned char* bytes = mmap(NULL, size, PROT_READ, MAP_SHARED, fd, 0);
            if (bytes == MAP_FAILED) {
                perror("plane mmap");
                return 1;
            }
            CHECK(close(fd));
            for (unsigned y = 0; y < (240u >> plane); y++)
                for (unsigned x = 0; x < 320; x++)
                    CHECK(bytes[y * d.layers[plane].pitch[0] + x] != (plane ? 128 : 126));
            CHECK(munmap(bytes, size));
        }
#endif
    }
#ifndef TRAMES_TEST_IMPORT
    CHECK(v.vaDestroyImage(&ctx, image.image_id));
#endif
    for (int i = 0; i < 4; i++)
        CHECK(v.vaDestroyBuffer(&ctx, ids[i]));
    CHECK(v.vaDestroyContext(&ctx, context));
    CHECK(v.vaDestroySurfaces(&ctx, &surface, 1));
    CHECK(v.vaDestroyConfig(&ctx, config));
    CHECK(v.vaTerminate(&ctx));
    dlclose(lib);
#ifdef TRAMES_TEST_IMPORT
    puts("PASS H264 4/4 GPU Y/UV imported and verified");
#else
    puts("PASS H264 4/4 NV12 readback and mapped Y/UV planes");
#endif
    return 0;
}
