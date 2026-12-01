// Canonical BestSource XXH3 order: visible Y, then U, then V.
#include <vector>

#include <libavutil/frame.h>
#include <libavutil/pixfmt.h>
#include <xxhash.h>

#ifdef BS_HASH_AVX2
#include <immintrin.h>
#endif

namespace {

template <typename Sample, int Shift>
uint64_t HashSemiplanar(const AVFrame *Frame) {
    XXH3_state_t State;
    XXH3_INITSTATE(&State);
    XXH3_64bits_reset(&State);
    const int ChromaWidth = Frame->width / 2;
    const int ChromaHeight = Frame->height / 2;
    // XXH3 must see all U bytes before V. Keep V in reusable scratch storage so
    // that the source planes are visited only once, including interleaved UV.
    thread_local std::vector<Sample> Row;
    thread_local std::vector<Sample> VPlane;
    Row.resize(Shift == 0 ? ChromaWidth : Frame->width);
    VPlane.resize(static_cast<size_t>(ChromaWidth) * ChromaHeight);

    if constexpr (Shift == 0) {
        if (Frame->linesize[0] == Frame->width) {
            XXH3_64bits_update(&State, Frame->data[0], static_cast<size_t>(Frame->width) * Frame->height);
        } else {
            for (int y = 0; y < Frame->height; ++y) {
                const auto *Y = Frame->data[0] + ptrdiff_t(y) * Frame->linesize[0];
                XXH3_64bits_update(&State, Y, Frame->width);
            }
        }
    } else {
        for (int y = 0; y < Frame->height; ++y) {
            const auto *Y = reinterpret_cast<const Sample *>(Frame->data[0] + ptrdiff_t(y) * Frame->linesize[0]);
            int x = 0;
#ifdef BS_HASH_AVX2
            for (; x + 32 <= Frame->width; x += 32) {
                const auto P0 = _mm256_loadu_si256(reinterpret_cast<const __m256i *>(Y + x));
                const auto P1 = _mm256_loadu_si256(reinterpret_cast<const __m256i *>(Y + x + 16));
                _mm256_storeu_si256(reinterpret_cast<__m256i *>(Row.data() + x), _mm256_srli_epi16(P0, Shift));
                _mm256_storeu_si256(reinterpret_cast<__m256i *>(Row.data() + x + 16), _mm256_srli_epi16(P1, Shift));
            }
            for (; x + 16 <= Frame->width; x += 16) {
                const auto Pixels = _mm256_loadu_si256(reinterpret_cast<const __m256i *>(Y + x));
                _mm256_storeu_si256(reinterpret_cast<__m256i *>(Row.data() + x), _mm256_srli_epi16(Pixels, Shift));
            }
#endif
            for (; x < Frame->width; ++x)
                Row[x] = Y[x] >> Shift;
            XXH3_64bits_update(&State, Row.data(), Frame->width * sizeof(Sample));
        }
    }
    if (VPlane.empty())
        return XXH3_64bits_digest(&State);
#ifdef BS_HASH_AVX2
    const auto UMask = _mm256_broadcastsi128_si256(
        Shift == 0 ? _mm_setr_epi8(0, 2, 4, 6, 8, 10, 12, 14, -1, -1, -1, -1, -1, -1, -1, -1)
                   : _mm_setr_epi8(0, 1, 4, 5, 8, 9, 12, 13, -1, -1, -1, -1, -1, -1, -1, -1));
    const auto VMask = _mm256_add_epi8(UMask, _mm256_set1_epi8(sizeof(Sample)));
    constexpr int Pairs = 16 / sizeof(Sample);
#endif
    for (int y = 0; y < ChromaHeight; ++y) {
        const auto *UV = reinterpret_cast<const Sample *>(Frame->data[1] + ptrdiff_t(y) * Frame->linesize[1]);
        auto *V = VPlane.data() + static_cast<size_t>(y) * ChromaWidth;
        int x = 0;
#ifdef BS_HASH_AVX2
        for (; x + Pairs <= ChromaWidth; x += Pairs) {
            auto Pixels = _mm256_loadu_si256(reinterpret_cast<const __m256i *>(UV + 2 * x));
            if constexpr (Shift != 0)
                Pixels = _mm256_srli_epi16(Pixels, Shift);
            const auto U = _mm256_permute4x64_epi64(_mm256_shuffle_epi8(Pixels, UMask), 0xd8);
            const auto PackedV = _mm256_permute4x64_epi64(_mm256_shuffle_epi8(Pixels, VMask), 0xd8);
            _mm_storeu_si128(reinterpret_cast<__m128i *>(Row.data() + x), _mm256_castsi256_si128(U));
            _mm_storeu_si128(reinterpret_cast<__m128i *>(V + x), _mm256_castsi256_si128(PackedV));
        }
#endif
        for (; x < ChromaWidth; ++x) {
            Row[x] = UV[2 * x] >> Shift;
            V[x] = UV[2 * x + 1] >> Shift;
        }
        XXH3_64bits_update(&State, Row.data(), ChromaWidth * sizeof(Sample));
    }
    XXH3_64bits_update(&State, VPlane.data(), VPlane.size() * sizeof(Sample));
    return XXH3_64bits_digest(&State);
}

uint64_t HashDisplayPlanes(const AVFrame *Frame) {
    return Frame->format == AV_PIX_FMT_P010LE ? HashSemiplanar<uint16_t, 6>(Frame)
                                             : HashSemiplanar<uint8_t, 0>(Frame);
}

} // namespace
