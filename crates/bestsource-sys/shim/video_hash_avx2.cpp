// Part of hlouis-sub-edit, BSD-3-Clause.
// Plane order and visible row sizes follow BestSource's GetHash
// (MIT, Copyright (c) Fredrik Mellbin, see licenses/BestSource-MIT.txt).

#include <cstdint>

extern "C" {
#include <libavutil/frame.h>
}

#include "xxhash.h"
#define BS_HASH_AVX2
#include "hash_semiplanar.h"

namespace bs_shim_hooks {
uint64_t HashDisplayPlanesAvx2(const AVFrame *Frame) {
    return HashDisplayPlanes(Frame);
}

uint64_t HashVideoPlanesAvx2(const AVFrame *Frame, const int *SampleSizes, int Planes, int ChromaW, int ChromaH) {
    XXH3_state_t State;
    XXH3_INITSTATE(&State);
    XXH3_64bits_reset(&State);
    for (int P = 0; P < Planes; ++P) {
        const bool Chroma = P == 1 || P == 2;
        const int Width = (Frame->width >> (Chroma ? ChromaW : 0)) * SampleSizes[P];
        const int Height = Frame->height >> (Chroma ? ChromaH : 0);
        const int Stride = Frame->linesize[P];
        const uint8_t *Data = Frame->data[P];
        if (Width == Stride) {
            XXH3_64bits_update(&State, Data, static_cast<size_t>(Width) * Height);
        } else {
            for (int Y = 0; Y < Height; ++Y) {
                XXH3_64bits_update(&State, Data, Width);
                Data += Stride;
            }
        }
    }
    return XXH3_64bits_digest(&State);
}
} // namespace bs_shim_hooks
