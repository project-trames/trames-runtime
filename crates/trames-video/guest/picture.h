// SPDX-License-Identifier: GPL-3.0-or-later
// Capability bit 8 selects the parsed progressive H.264 picture ABI for
// operation 5. All fields are little-endian. IDs are local to one decoder.
// No libva padding, host D3D structures, addresses or HANDLEs are exchanged.
#pragma once
#include <stdint.h>
#define TRAMES_H264_PICTURE 256
typedef struct {
    uint32_t id, index;
    int32_t top, bottom;
    uint32_t long_term;
} TramesReference;
typedef struct {
    uint32_t version, target, width_mbs, height_mbs, frame_num, refs, flags;
    int32_t top, bottom;
    int8_t init_qp, init_qs, chroma, second_chroma;
    uint8_t l0, l1, log_frame, poc_type, log_poc, direct, entropy, present, deblock, redundant;
    uint8_t reserved[2];
    TramesReference ref[16];
} TramesPicture;
typedef struct {
    uint8_t four_by_four[6][16], eight_by_eight[2][64];
} TramesMatrix;
