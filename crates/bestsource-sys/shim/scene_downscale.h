// Bit-exact 4x4 box-filter luma downscaler matching `scene-detect` (`crates/scene-detect/src/lib.rs`).
// Part of hlouis-sub-edit, BSD-3-Clause.
#ifndef HLOUIS_SCENE_DOWNSCALE_H
#define HLOUIS_SCENE_DOWNSCALE_H

#include <algorithm>
#include <cstddef>
#include <cstdint>
#include <cstring>
#include <vector>

namespace bs_scene {

inline void Downscale4x4RowU8(const uint8_t *r0, const uint8_t *r1, const uint8_t *r2, const uint8_t *r3,
                              int full_w, uint8_t *out_row) {
    int dx = 0;
    for (; dx + 8 <= full_w; dx += 8) {
        const size_t sx = static_cast<size_t>(dx) * 4;
        uint16_t v[32];
        for (size_t i = 0; i < 32; ++i) {
            v[i] = static_cast<uint16_t>(r0[sx + i]) + static_cast<uint16_t>(r1[sx + i]) +
                   static_cast<uint16_t>(r2[sx + i]) + static_cast<uint16_t>(r3[sx + i]);
        }
        for (int g = 0; g < 8; ++g) {
            const uint16_t s = v[g * 4] + v[g * 4 + 1] + v[g * 4 + 2] + v[g * 4 + 3] + 8;
            out_row[dx + g] = static_cast<uint8_t>(s >> 4);
        }
    }
    for (; dx < full_w; ++dx) {
        const size_t sx = static_cast<size_t>(dx) * 4;
        const uint16_t v0 = static_cast<uint16_t>(r0[sx]) + r1[sx] + r2[sx] + r3[sx];
        const uint16_t v1 = static_cast<uint16_t>(r0[sx + 1]) + r1[sx + 1] + r2[sx + 1] + r3[sx + 1];
        const uint16_t v2 = static_cast<uint16_t>(r0[sx + 2]) + r1[sx + 2] + r2[sx + 2] + r3[sx + 2];
        const uint16_t v3 = static_cast<uint16_t>(r0[sx + 3]) + r1[sx + 3] + r2[sx + 3] + r3[sx + 3];
        out_row[dx] = static_cast<uint8_t>((v0 + v1 + v2 + v3 + 8) >> 4);
    }
}

inline void Downscale4x4U8(const uint8_t *src, int width, int height, ptrdiff_t stride,
                           std::vector<uint8_t> &dst, int &out_w, int &out_h) {
    if (width <= 0 || height <= 0 || stride < width) {
        out_w = 0;
        out_h = 0;
        dst.clear();
        return;
    }
    if (width < 8 || height < 8) {
        out_w = width;
        out_h = height;
        dst.resize(static_cast<size_t>(width) * static_cast<size_t>(height));
        for (int y = 0; y < height; ++y) {
            std::memcpy(dst.data() + static_cast<size_t>(y) * width, src + ptrdiff_t(y) * stride, width);
        }
        return;
    }
    const int dst_w = (width + 3) / 4;
    const int dst_h = (height + 3) / 4;
    const int full_w = width / 4;
    const int full_h = height / 4;
    const int rem_w = width % 4;
    const int rem_h = height % 4;
    out_w = dst_w;
    out_h = dst_h;
    dst.resize(static_cast<size_t>(dst_w) * static_cast<size_t>(dst_h));

    for (int dy = 0; dy < full_h; ++dy) {
        const int sy = dy * 4;
        const uint8_t *r0 = src + ptrdiff_t(sy) * stride;
        const uint8_t *r1 = src + ptrdiff_t(sy + 1) * stride;
        const uint8_t *r2 = src + ptrdiff_t(sy + 2) * stride;
        const uint8_t *r3 = src + ptrdiff_t(sy + 3) * stride;
        uint8_t *out_row = dst.data() + static_cast<size_t>(dy) * dst_w;

        Downscale4x4RowU8(r0, r1, r2, r3, full_w, out_row);

        if (rem_w > 0) {
            const int x0 = full_w * 4;
            uint32_t sum = 0;
            for (int oy = 0; oy < 4; ++oy) {
                const uint8_t *row = src + ptrdiff_t(sy + oy) * stride;
                for (int x = x0; x < width; ++x)
                    sum += row[x];
            }
            const uint32_t cnt = static_cast<uint32_t>(rem_w * 4);
            out_row[full_w] = static_cast<uint8_t>((sum + cnt / 2) / cnt);
        }
    }

    if (rem_h > 0) {
        const int sy = full_h * 4;
        uint8_t *out_row = dst.data() + static_cast<size_t>(full_h) * dst_w;
        const uint32_t full_cnt = static_cast<uint32_t>(4 * rem_h);
        for (int dx = 0; dx < full_w; ++dx) {
            const int x0 = dx * 4;
            uint32_t sum = 0;
            for (int oy = 0; oy < rem_h; ++oy) {
                const uint8_t *row = src + ptrdiff_t(sy + oy) * stride + x0;
                sum += static_cast<uint32_t>(row[0]) + row[1] + row[2] + row[3];
            }
            out_row[dx] = static_cast<uint8_t>((sum + full_cnt / 2) / full_cnt);
        }
        if (rem_w > 0) {
            const int x0 = full_w * 4;
            uint32_t sum = 0;
            for (int oy = 0; oy < rem_h; ++oy) {
                const uint8_t *row = src + ptrdiff_t(sy + oy) * stride;
                for (int x = x0; x < width; ++x)
                    sum += row[x];
            }
            const uint32_t cnt = static_cast<uint32_t>(rem_w * rem_h);
            out_row[full_w] = static_cast<uint8_t>((sum + cnt / 2) / cnt);
        }
    }
}

inline uint16_t ShiftClamp8(uint16_t v, int shift) {
    const uint16_t shifted = static_cast<uint16_t>(v >> shift);
    return shifted > 255 ? 255 : shifted;
}

inline void Downscale4x4U16(const uint16_t *src, int width, int height, ptrdiff_t stride_samples,
                            int shift, std::vector<uint8_t> &dst, int &out_w, int &out_h) {
    if (width <= 0 || height <= 0 || stride_samples < width || shift < 0 || shift > 15) {
        out_w = 0;
        out_h = 0;
        dst.clear();
        return;
    }
    if (width < 8 || height < 8) {
        out_w = width;
        out_h = height;
        dst.resize(static_cast<size_t>(width) * static_cast<size_t>(height));
        for (int y = 0; y < height; ++y) {
            const uint16_t *row = src + ptrdiff_t(y) * stride_samples;
            uint8_t *out_row = dst.data() + static_cast<size_t>(y) * width;
            for (int x = 0; x < width; ++x)
                out_row[x] = static_cast<uint8_t>(ShiftClamp8(row[x], shift));
        }
        return;
    }
    const int dst_w = (width + 3) / 4;
    const int dst_h = (height + 3) / 4;
    const int full_w = width / 4;
    const int full_h = height / 4;
    const int rem_w = width % 4;
    const int rem_h = height % 4;
    out_w = dst_w;
    out_h = dst_h;
    dst.resize(static_cast<size_t>(dst_w) * static_cast<size_t>(dst_h));

    for (int dy = 0; dy < full_h; ++dy) {
        const int sy = dy * 4;
        const uint16_t *r0 = src + ptrdiff_t(sy) * stride_samples;
        const uint16_t *r1 = src + ptrdiff_t(sy + 1) * stride_samples;
        const uint16_t *r2 = src + ptrdiff_t(sy + 2) * stride_samples;
        const uint16_t *r3 = src + ptrdiff_t(sy + 3) * stride_samples;
        uint8_t *out_row = dst.data() + static_cast<size_t>(dy) * dst_w;

        int dx = 0;
        for (; dx + 8 <= full_w; dx += 8) {
            const size_t sx = static_cast<size_t>(dx) * 4;
            uint16_t v[32];
            for (size_t i = 0; i < 32; ++i) {
                v[i] = ShiftClamp8(r0[sx + i], shift) + ShiftClamp8(r1[sx + i], shift) +
                       ShiftClamp8(r2[sx + i], shift) + ShiftClamp8(r3[sx + i], shift);
            }
            for (int g = 0; g < 8; ++g) {
                const uint16_t s = v[g * 4] + v[g * 4 + 1] + v[g * 4 + 2] + v[g * 4 + 3] + 8;
                out_row[dx + g] = static_cast<uint8_t>(s >> 4);
            }
        }
        for (; dx < full_w; ++dx) {
            const size_t sx = static_cast<size_t>(dx) * 4;
            uint16_t s = 8;
            for (size_t i = 0; i < 4; ++i) {
                s += ShiftClamp8(r0[sx + i], shift) + ShiftClamp8(r1[sx + i], shift) +
                     ShiftClamp8(r2[sx + i], shift) + ShiftClamp8(r3[sx + i], shift);
            }
            out_row[dx] = static_cast<uint8_t>(s >> 4);
        }

        if (rem_w > 0) {
            const int x0 = full_w * 4;
            uint32_t sum = 0;
            for (int oy = 0; oy < 4; ++oy) {
                const uint16_t *row = src + ptrdiff_t(sy + oy) * stride_samples;
                for (int x = x0; x < width; ++x)
                    sum += ShiftClamp8(row[x], shift);
            }
            const uint32_t cnt = static_cast<uint32_t>(rem_w * 4);
            out_row[full_w] = static_cast<uint8_t>((sum + cnt / 2) / cnt);
        }
    }

    if (rem_h > 0) {
        const int sy = full_h * 4;
        uint8_t *out_row = dst.data() + static_cast<size_t>(full_h) * dst_w;
        const uint32_t full_cnt = static_cast<uint32_t>(4 * rem_h);
        for (int dx = 0; dx < full_w; ++dx) {
            const int x0 = dx * 4;
            uint32_t sum = 0;
            for (int oy = 0; oy < rem_h; ++oy) {
                const uint16_t *row = src + ptrdiff_t(sy + oy) * stride_samples + x0;
                for (int i = 0; i < 4; ++i)
                    sum += ShiftClamp8(row[i], shift);
            }
            out_row[dx] = static_cast<uint8_t>((sum + full_cnt / 2) / full_cnt);
        }
        if (rem_w > 0) {
            const int x0 = full_w * 4;
            uint32_t sum = 0;
            for (int oy = 0; oy < rem_h; ++oy) {
                const uint16_t *row = src + ptrdiff_t(sy + oy) * stride_samples;
                for (int x = x0; x < width; ++x)
                    sum += ShiftClamp8(row[x], shift);
            }
            const uint32_t cnt = static_cast<uint32_t>(rem_w * rem_h);
            out_row[full_w] = static_cast<uint8_t>((sum + cnt / 2) / cnt);
        }
    }
}

} // namespace bs_scene

#endif
