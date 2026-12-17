// extern "C" shim over BestSource. Part of hlouis-sub-edit, BSD-3-Clause.
// BestSource itself is MIT (Copyright (c) 2022-2024 Fredrik Mellbin), see licenses/BestSource-MIT.txt.

#include "bs_shim.h"

#include <cerrno>
#include <climits>
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstdarg>
#include <cstring>
#include <algorithm>
#include <array>
#include <atomic>
#include <condition_variable>
#include <exception>
#include <filesystem>
#include <map>
#include <memory>
#include <mutex>
#include <new>
#include <string>
#include <system_error>
#include <thread>
#include <vector>
#if defined(_M_X64) || defined(__x86_64__) || defined(__SSE2__)
#include <emmintrin.h>
#include <immintrin.h>
#endif
#ifdef _MSC_VER
#include <intrin.h>
#elif defined(__clang__) || defined(__GNUC__)
#include <cpuid.h>
#endif
#include <d3d11.h>
#include <dxgi1_4.h>
#include <wrl/client.h>

#include "audiosource.h"
#include "bsshared.h"
#include "tracklist.h"
#include "version.h"
#include "videosource.h"

extern "C" {
#include <libavcodec/avcodec.h>
#include <libavformat/avformat.h>
#include <libavutil/buffer.h>
#include <libavutil/dict.h>
#include <libavutil/display.h>
#include <libavutil/dovi_meta.h>
#include <libavutil/downmix_info.h>
#include <libavutil/error.h>
#include <libavutil/frame.h>
#include <libavutil/hwcontext.h>
#include <libavutil/hwcontext_d3d11va.h>
#include <libavutil/mastering_display_metadata.h>
#include <libavutil/mem.h>
#include <libavutil/pixdesc.h>
#include <libavutil/samplefmt.h>
#include <libavutil/log.h>
#include <libavutil/pixfmt.h>
#include <libswscale/swscale.h>
}

struct bs_display_budget;

extern "C" {
uint64_t bs_rust_hash_display_planes(const uint8_t *y_plane, int y_stride, const uint8_t *uv_plane,
                                     int uv_stride, int width, int height, int is_p010);
int bs_rust_scene_downscale_and_emit(const uint8_t *y_plane, int width, int height, ptrdiff_t stride,
                                     int step, int depth, int shift, uint32_t frame_idx,
                                     bs_scene_frame_cb cb, void *user);
void bs_rust_interleave_audio(const uint8_t *const *planes, size_t offset, size_t count,
                              size_t channels, size_t sample_bytes, int is_planar, uint8_t *dst);
int bs_rust_sws_colorspace(int colorspace, int height);
int bs_rust_is_sequential_display_frame(int64_t prev_frame, int64_t n);
int bs_rust_validate_d3d11_frame(int64_t frame_pts, int64_t indexed_pts, int frame_width,
                                 int frame_height, int indexed_width, int indexed_height,
                                 int frame_format, int indexed_format);
bs_display_budget *bs_rust_display_budget_new(void);
void bs_rust_display_budget_free(bs_display_budget *budget);
void bs_rust_display_budget_reset(bs_display_budget *budget);
void bs_rust_display_budget_set_luid(bs_display_budget *budget, int32_t luid_high, uint32_t luid_low);
int bs_rust_display_budget_should_poll(bs_display_budget *budget);
void bs_rust_display_budget_record_poll(bs_display_budget *budget, int has_vram_info,
                                        uint64_t vram_budget, uint64_t vram_usage);
uint64_t bs_rust_display_budget_query(const bs_display_budget *budget, int width, int height,
                                      int is_p010);
}

static_assert(AVCOL_SPC_BT709 == 1 && AVCOL_SPC_FCC == 4 && AVCOL_SPC_BT470BG == 5 &&
              AVCOL_SPC_SMPTE170M == 6 && AVCOL_SPC_SMPTE240M == 7 &&
              AVCOL_SPC_BT2020_NCL == 9 && AVCOL_SPC_BT2020_CL == 10);
static_assert(SWS_CS_ITU709 == 1 && SWS_CS_FCC == 4 && SWS_CS_ITU601 == 5 &&
              SWS_CS_SMPTE240M == 7 && SWS_CS_BT2020 == 9);
static_assert(AV_PIX_FMT_YUV420P == 0 && AV_PIX_FMT_YUVJ420P == 12 && AV_PIX_FMT_NV12 == 23 &&
              AV_PIX_FMT_YUV420P10LE == 62 && AV_PIX_FMT_P010LE == 158);
static_assert(D3D11_REQ_TEXTURE2D_U_OR_V_DIMENSION == 16384);

namespace {

void SetErr(char *err, size_t len, const char *msg) {
    if (!err || len == 0)
        return;
    std::snprintf(err, len, "%s", msg ? msg : "unknown error");
}

bool ValidRgbaLayout(int width, int height, ptrdiff_t stride) {
    return width > 0 && height > 0 && width <= INT_MAX / 4 &&
           stride >= static_cast<ptrdiff_t>(width) * 4 && stride <= INT_MAX;
}

int NormalizeRotationDeg(int raw_deg) noexcept {
    const int rem = ((raw_deg % 360) + 360) % 360;
    return ((rem + 45) / 90 * 90) % 360;
}

bool IsFullRange(const AVFrame *F) noexcept {
    if (!F)
        return false;
    return F->color_range == AVCOL_RANGE_JPEG ||
           F->format == AV_PIX_FMT_YUVJ420P ||
           F->format == AV_PIX_FMT_YUVJ422P ||
           F->format == AV_PIX_FMT_YUVJ444P ||
           F->format == AV_PIX_FMT_YUVJ440P ||
           F->format == AV_PIX_FMT_YUVJ411P;
}

bool DetectCpuAvx2() noexcept {
#if defined(_M_X64) || defined(__x86_64__)
    int regs1[4]{};
    int regs7[4]{};
#ifdef _MSC_VER
    __cpuid(regs1, 0);
    if (regs1[0] < 7)
        return false;
    __cpuid(regs1, 1);
    __cpuidex(regs7, 7, 0);
    const unsigned osxsave = static_cast<unsigned>(regs1[2]) & (1u << 27);
    const unsigned avx = static_cast<unsigned>(regs1[2]) & (1u << 28);
    const unsigned avx2 = static_cast<unsigned>(regs7[1]) & (1u << 5);
    if (!osxsave || !avx || !avx2)
        return false;
    return (_xgetbv(0) & 0x6u) == 0x6u;
#else
    unsigned max_leaf = __get_cpuid_max(0, nullptr);
    if (max_leaf < 7)
        return false;
    unsigned eax = 0, ebx = 0, ecx = 0, edx = 0;
    __cpuid(1, eax, ebx, ecx, edx);
    if (!(ecx & (1u << 27)) || !(ecx & (1u << 28)))
        return false;
    __cpuid_count(7, 0, eax, ebx, ecx, edx);
    if (!(ebx & (1u << 5)))
        return false;
    unsigned xcr0_lo = 0, xcr0_hi = 0;
    __asm__ volatile("xgetbv" : "=a"(xcr0_lo), "=d"(xcr0_hi) : "c"(0));
    return (xcr0_lo & 0x6u) == 0x6u;
#endif
#else
    return false;
#endif
}

bool CpuHasAvx2() noexcept {
    static const bool kAvx2 = DetectCpuAvx2();
    return kAvx2;
}

class HdrLutWorkerPool {
    using JobFn = void (*)(const void *, int, int) noexcept;
    std::mutex DispatchMu;
    std::mutex Mu;
    std::condition_variable CvWork;
    std::condition_variable CvDone;
    std::vector<std::thread> Threads;
    JobFn Fn = nullptr;
    const void *Ctx = nullptr;
    int Height = 0;
    int TotalWorkers = 1;
    uint64_t Generation = 0;
    int Remaining = 0;

    void WorkerLoop(int worker_id) noexcept {
        uint64_t seen_gen = 0;
        for (;;) {
            JobFn job = nullptr;
            const void *ctx = nullptr;
            int y0 = 0;
            int y1 = 0;
            {
                std::unique_lock<std::mutex> Lock(Mu);
                CvWork.wait(Lock, [&]() noexcept { return Generation != seen_gen; });
                seen_gen = Generation;
                job = Fn;
                ctx = Ctx;
                const int64_t h64 = static_cast<int64_t>(Height);
                const int64_t w64 = static_cast<int64_t>(TotalWorkers);
                y0 = static_cast<int>((h64 * worker_id) / w64);
                y1 = static_cast<int>((h64 * (worker_id + 1)) / w64);
            }
            if (job && y0 < y1)
                job(ctx, y0, y1);
            {
                std::lock_guard<std::mutex> Lock(Mu);
                if (--Remaining == 0)
                    CvDone.notify_one();
            }
        }
    }

public:
    HdrLutWorkerPool() noexcept {
        const unsigned hw = std::thread::hardware_concurrency();
        const int target_workers = (hw > 1) ? static_cast<int>(std::min<unsigned>(hw, 4)) : 1;
        for (int id = 1; id < target_workers; ++id) {
            try {
                Threads.emplace_back([this, id]() { WorkerLoop(id); });
            } catch (...) {
                break;
            }
        }
        TotalWorkers = 1 + static_cast<int>(Threads.size());
    }

    static HdrLutWorkerPool &Instance() noexcept {
        // Intentionally leaked singleton so worker threads never join under the Windows
        // loader lock during process exit.
        static auto *Pool = new HdrLutWorkerPool();
        return *Pool;
    }

    int WorkerCount() const noexcept {
        return TotalWorkers;
    }

    void Run(int height, JobFn fn, const void *ctx) noexcept {
        if (height <= 0 || !fn)
            return;
        if (TotalWorkers <= 1 || height <= 1) {
            fn(ctx, 0, height);
            return;
        }
        std::unique_lock<std::mutex> DispatchLock(DispatchMu, std::try_to_lock);
        if (!DispatchLock.owns_lock()) {
            fn(ctx, 0, height);
            return;
        }
        const int64_t h64 = static_cast<int64_t>(height);
        const int64_t w64 = static_cast<int64_t>(TotalWorkers);
        const int inline_end = static_cast<int>(h64 / w64);
        {
            std::lock_guard<std::mutex> Lock(Mu);
            Fn = fn;
            Ctx = ctx;
            Height = height;
            Remaining = TotalWorkers - 1;
            ++Generation;
        }
        CvWork.notify_all();
        if (inline_end > 0)
            fn(ctx, 0, inline_end);
        std::unique_lock<std::mutex> Lock(Mu);
        CvDone.wait(Lock, [&]() noexcept { return Remaining == 0; });
        Fn = nullptr;
        Ctx = nullptr;
    }
};

int ExtractRotationFromMatrixBytes(const uint8_t *data, size_t size) noexcept {
    if (!data || size < sizeof(int32_t) * 9)
        return 0;
    int32_t m[9];
    std::memcpy(m, data, sizeof(m));
    const int64_t det = static_cast<int64_t>(m[0]) * m[4] - static_cast<int64_t>(m[1]) * m[3];
    if (det == 0)
        return 0;
    const bool flipped = det < 0;
    if (flipped)
        av_display_matrix_flip(m, 0, 1);
    int rot = static_cast<int>(std::lround(av_display_rotation_get(m)));
    if (!flipped)
        rot = -rot;
    return NormalizeRotationDeg(rot);
}

int ExtractStreamRotationDeg(const AVStream *st) noexcept {
    if (!st)
        return 0;
    if (st->codecpar && st->codecpar->coded_side_data && st->codecpar->nb_coded_side_data > 0) {
        const AVPacketSideData *sd = av_packet_side_data_get(
            st->codecpar->coded_side_data, st->codecpar->nb_coded_side_data, AV_PKT_DATA_DISPLAYMATRIX);
        if (sd)
            return ExtractRotationFromMatrixBytes(sd->data, sd->size);
    }
    if (st->metadata) {
        const AVDictionaryEntry *entry = av_dict_get(st->metadata, "rotate", nullptr, 0);
        if (entry && entry->value) {
            char *end = nullptr;
            const long val = std::strtol(entry->value, &end, 10);
            if (end != entry->value)
                return NormalizeRotationDeg(static_cast<int>(val));
        }
    }
    return 0;
}

bs_frame_props ExtractStreamVideoMeta(const AVStream *st) noexcept {
    bs_frame_props meta{};
    meta.colorspace = AVCOL_SPC_UNSPECIFIED;
    meta.primaries = AVCOL_PRI_UNSPECIFIED;
    meta.transfer = AVCOL_TRC_UNSPECIFIED;
    if (!st || !st->codecpar)
        return meta;
    const AVCodecParameters *par = st->codecpar;
    switch (par->field_order) {
    case AV_FIELD_TT:
    case AV_FIELD_BT:
        meta.interlaced_frame = 1;
        meta.top_field_first = 1;
        break;
    case AV_FIELD_BB:
    case AV_FIELD_TB:
        meta.interlaced_frame = 1;
        meta.top_field_first = 0;
        break;
    default:
        break;
    }
    meta.colorspace = par->color_space;
    meta.color_range = par->color_range;
    meta.primaries = par->color_primaries;
    meta.transfer = par->color_trc;
    meta.rotation_deg = ExtractStreamRotationDeg(st);
    if (par->coded_side_data && par->nb_coded_side_data > 0) {
        if (const AVPacketSideData *cll = av_packet_side_data_get(
                par->coded_side_data, par->nb_coded_side_data, AV_PKT_DATA_CONTENT_LIGHT_LEVEL)) {
            if (cll->size >= sizeof(AVContentLightMetadata)) {
                const auto *m = reinterpret_cast<const AVContentLightMetadata *>(cll->data);
                meta.max_cll = m->MaxCLL;
                meta.max_fall = m->MaxFALL;
            }
        }
        if (const AVPacketSideData *mdm = av_packet_side_data_get(
                par->coded_side_data, par->nb_coded_side_data, AV_PKT_DATA_MASTERING_DISPLAY_METADATA)) {
            if (mdm->size >= sizeof(AVMasteringDisplayMetadata)) {
                const auto *m = reinterpret_cast<const AVMasteringDisplayMetadata *>(mdm->data);
                if (m->has_luminance && m->max_luminance.den > 0)
                    meta.mastering_max_nits = av_q2d(m->max_luminance);
            }
        }
        if (const AVPacketSideData *dovi = av_packet_side_data_get(
                par->coded_side_data, par->nb_coded_side_data, AV_PKT_DATA_DOVI_CONF)) {
            if (dovi->size >= sizeof(AVDOVIDecoderConfigurationRecord)) {
                const auto *cfg = reinterpret_cast<const AVDOVIDecoderConfigurationRecord *>(dovi->data);
                if (cfg->dv_profile == 5) {
                    meta.colorspace = AVCOL_SPC_IPT_C2;
                    if (meta.primaries == AVCOL_PRI_UNSPECIFIED)
                        meta.primaries = AVCOL_PRI_BT2020;
                    if (meta.transfer == AVCOL_TRC_UNSPECIFIED)
                        meta.transfer = AVCOL_TRC_SMPTE2084;
                }
            }
        }
    }
    return meta;
}

bs_frame_props PopulateFrameProps(const AVFrame *F, const bs_frame_props *StreamMeta,
                                  const LWVideoProperties *VP) noexcept {
    bs_frame_props out = StreamMeta ? *StreamMeta : bs_frame_props{};
    if (!StreamMeta) {
        out.colorspace = AVCOL_SPC_UNSPECIFIED;
        out.primaries = AVCOL_PRI_UNSPECIFIED;
        out.transfer = AVCOL_TRC_UNSPECIFIED;
    }
    if (VP) {
        if (VP->HasContentLightLevel) {
            if (out.max_cll == 0 && VP->ContentLightLevelMax > 0)
                out.max_cll = VP->ContentLightLevelMax;
            if (out.max_fall == 0 && VP->ContentLightLevelAverage > 0)
                out.max_fall = VP->ContentLightLevelAverage;
        }
        if (VP->HasMasteringDisplayLuminance && VP->MasteringDisplayMaxLuminance.Den > 0 &&
            out.mastering_max_nits <= 0.0) {
            out.mastering_max_nits =
                static_cast<double>(VP->MasteringDisplayMaxLuminance.Num) /
                static_cast<double>(VP->MasteringDisplayMaxLuminance.Den);
        }
        if (out.rotation_deg == 0 && VP->Rotation != 0)
            out.rotation_deg = NormalizeRotationDeg(VP->Rotation);
    }
    if (F) {
        if (F->flags & AV_FRAME_FLAG_INTERLACED) {
            out.interlaced_frame = 1;
            out.top_field_first = (F->flags & AV_FRAME_FLAG_TOP_FIELD_FIRST) ? 1 : 0;
        }
        if (F->colorspace != AVCOL_SPC_UNSPECIFIED)
            out.colorspace = F->colorspace;
        if (IsFullRange(F))
            out.color_range = AVCOL_RANGE_JPEG;
        else if (F->color_range != AVCOL_RANGE_UNSPECIFIED)
            out.color_range = F->color_range;
        if (F->color_primaries != AVCOL_PRI_UNSPECIFIED)
            out.primaries = F->color_primaries;
        if (F->color_trc != AVCOL_TRC_UNSPECIFIED)
            out.transfer = F->color_trc;
        if (const AVFrameSideData *sd = av_frame_get_side_data(F, AV_FRAME_DATA_DOVI_METADATA)) {
            if (sd->size >= sizeof(AVDOVIMetadata)) {
                const auto *dovi = reinterpret_cast<const AVDOVIMetadata *>(sd->data);
                const AVDOVIRpuDataHeader *hdr = av_dovi_get_header(dovi);
                if (hdr && hdr->vdr_rpu_profile == 5) {
                    out.colorspace = AVCOL_SPC_IPT_C2;
                    if (out.primaries == AVCOL_PRI_UNSPECIFIED)
                        out.primaries = AVCOL_PRI_BT2020;
                    if (out.transfer == AVCOL_TRC_UNSPECIFIED)
                        out.transfer = AVCOL_TRC_SMPTE2084;
                }
            }
        }
        if (const AVFrameSideData *sd = av_frame_get_side_data(F, AV_FRAME_DATA_CONTENT_LIGHT_LEVEL)) {
            if (sd->size >= sizeof(AVContentLightMetadata)) {
                const auto *m = reinterpret_cast<const AVContentLightMetadata *>(sd->data);
                if (m->MaxCLL > 0)
                    out.max_cll = m->MaxCLL;
                if (m->MaxFALL > 0)
                    out.max_fall = m->MaxFALL;
            }
        }
        if (const AVFrameSideData *sd = av_frame_get_side_data(F, AV_FRAME_DATA_MASTERING_DISPLAY_METADATA)) {
            if (sd->size >= sizeof(AVMasteringDisplayMetadata)) {
                const auto *m = reinterpret_cast<const AVMasteringDisplayMetadata *>(sd->data);
                if (m->has_luminance && m->max_luminance.den > 0)
                    out.mastering_max_nits = av_q2d(m->max_luminance);
            }
        }
        if (const AVFrameSideData *sd = av_frame_get_side_data(F, AV_FRAME_DATA_DISPLAYMATRIX))
            out.rotation_deg = ExtractRotationFromMatrixBytes(sd->data, sd->size);
    }
    return out;
}

float PqEotfNits(float n) noexcept {
    constexpr float m1 = 0.1593017578125f;
    constexpr float m2 = 78.84375f;
    constexpr float c1 = 0.8359375f;
    constexpr float c2 = 18.8515625f;
    constexpr float c3 = 18.6875f;
    const float clamped = std::clamp(n, 0.0f, 1.0f);
    if (clamped <= 0.0f)
        return 0.0f;
    const float p = std::pow(clamped, 1.0f / m2);
    const float num = std::max(p - c1, 0.0f);
    const float den = std::max(c2 - c3 * p, 1e-6f);
    return std::pow(num / den, 1.0f / m1) * 10000.0f;
}

float PqOetfFromNits(float nits) noexcept {
    constexpr float m1 = 0.1593017578125f;
    constexpr float m2 = 78.84375f;
    constexpr float c1 = 0.8359375f;
    constexpr float c2 = 18.8515625f;
    constexpr float c3 = 18.6875f;
    const float y = std::pow(std::clamp(nits / 10000.0f, 0.0f, 1.0f), m1);
    return std::pow((c1 + c2 * y) / (1.0f + c3 * y), m2);
}

float HlgInvOetf(float e) noexcept {
    constexpr float a = 0.17883277f;
    constexpr float b = 0.28466892f;
    constexpr float c = 0.55991073f;
    const float v = std::clamp(e, 0.0f, 1.0f);
    if (v <= 0.5f)
        return (v * v) / 3.0f;
    return (std::exp((v - c) / a) + b) / 12.0f;
}

float Bt2390MapNits(float nits, float max_src_nits, float dst_white_nits) noexcept {
    const float peak = std::max(max_src_nits, dst_white_nits);
    if (peak <= dst_white_nits + 1.0f)
        return std::min(nits, dst_white_nits);
    const float max_lum = PqOetfFromNits(peak);
    const float max_tgt = PqOetfFromNits(dst_white_nits);
    const float e1 = std::clamp(PqOetfFromNits(nits) / std::max(max_lum, 1e-6f), 0.0f, 1.0f);
    const float max_t = std::clamp(max_tgt / std::max(max_lum, 1e-6f), 0.0f, 1.0f);
    const float ks = std::max(1.5f * max_t - 0.5f, 0.0f);
    float e2 = e1;
    if (e1 >= ks && 1.0f - ks > 1e-6f) {
        const float t = std::clamp((e1 - ks) / (1.0f - ks), 0.0f, 1.0f);
        const float t2 = t * t;
        const float t3 = t2 * t;
        e2 = (2.0f * t3 - 3.0f * t2 + 1.0f) * ks + (t3 - 2.0f * t2 + t) * (1.0f - ks) +
             (-2.0f * t3 + 3.0f * t2) * max_t;
    }
    return PqEotfNits(e2 * max_lum);
}

uint8_t LinearToSrgbByte(float lin) noexcept {
    const float c = std::clamp(lin, 0.0f, 1.0f);
    const float enc = (c <= 0.0031308f) ? (12.92f * c) : (1.055f * std::pow(c, 1.0f / 2.4f) - 0.055f);
    return static_cast<uint8_t>(std::clamp(static_cast<int>(std::lround(enc * 255.0f)), 0, 255));
}

struct ProgressCtx {
    bs_progress_cb Cb;
    void *User;
    bool Cancelled = false;
};

ProgressFunction MakeProgress(ProgressCtx &Ctx) {
    if (!Ctx.Cb)
        return nullptr;
    return [&Ctx](int Track, int64_t Current, int64_t Total) -> bool {
        if (Ctx.Cb(Ctx.User, Track, Current, Total) != 0) {
            Ctx.Cancelled = true;
            return false;
        }
        return true;
    };
}

std::filesystem::path CachePathOf(const char *CachePath) {
    if (!CachePath || !*CachePath)
        return {};
    return CreateProbablyUTF8Path(CachePath);
}

int ThreadsOf(int Threads) {
    return Threads > 0 ? Threads : 0;
}

/* Runs Fn, mapping every exception to an error code + message. */
template <typename F>
int Guard(char *err, size_t len, F &&Fn) {
    try {
        return Fn();
    } catch (const BestSourceCancelledException &e) {
        SetErr(err, len, e.what());
        return BS_CANCELLED;
    } catch (const std::exception &e) {
        SetErr(err, len, e.what());
        return BS_ERR;
    } catch (...) {
        SetErr(err, len, "unknown C++ exception");
        return BS_ERR;
    }
}

/* Cached swscale context converting decoded frames to RGBA8 with the frame's own matrix,
 * plus opt-in L1-cached LUT HDR/Dolby Vision Profile 5 software tone-mapping fallback. */
class RgbaConverter {
    SwsContext *Sws = nullptr;
    int W = 0, H = 0, Fmt = -1, Cs = -1, Range = -1;

    SwsContext *UnpackSws = nullptr;
    int UnpackW = 0, UnpackH = 0, UnpackFmt = -1, UnpackCs = -1, UnpackRange = -1;
    AVFrame *UnpackFrame = nullptr;

    static constexpr size_t kLutSize = 4096;
    bool LutsReady = false;
    bool SrgbReady = false;
    int LutTrc = -1;
    float LutPeakNits = 0.0f;
    uint64_t LutRebuilds = 0;
    std::array<float, kLutSize> EotfLut{};
    std::array<float, kLutSize> ToneNitsLut{};
    std::array<float, kLutSize> HlgGainLut{};
    std::array<uint8_t, kLutSize> SrgbLut{};

    void EnsureToneMapLuts(int trc, float peak_nits) noexcept {
        if (!SrgbReady) {
            for (size_t i = 0; i < kLutSize; ++i) {
                const float u = static_cast<float>(i) / static_cast<float>(kLutSize - 1);
                SrgbLut[i] = LinearToSrgbByte(u * u);
            }
            SrgbReady = true;
        }
        const bool is_hlg = (trc == AVCOL_TRC_ARIB_STD_B67);
        const float safe_peak = std::clamp(peak_nits > 0.0f ? peak_nits : 1000.0f, 203.0f, 10000.0f);
        if (LutsReady && LutTrc == trc && std::fabs(LutPeakNits - safe_peak) < 1.0f)
            return;
        for (size_t i = 0; i < kLutSize; ++i) {
            const float t = static_cast<float>(i) / static_cast<float>(kLutSize - 1);
            EotfLut[i] = is_hlg ? HlgInvOetf(t) : PqEotfNits(t);
            const float t2 = t * t;
            const float nits = t2 * t2 * safe_peak;
            ToneNitsLut[i] = Bt2390MapNits(nits, safe_peak, 203.0f) / 203.0f;
            if (is_hlg) {
                const float ys = std::max(t2, 1e-7f);
                HlgGainLut[i] = 1000.0f * std::pow(ys, 0.2f);
            }
        }
        LutTrc = trc;
        LutPeakNits = safe_peak;
        LutsReady = true;
        ++LutRebuilds;
    }

    static float LookupLinear(const std::array<float, kLutSize> &lut, float x) noexcept {
        const float pos = std::clamp(x, 0.0f, 1.0f) * static_cast<float>(kLutSize - 1);
        const size_t idx = std::min(static_cast<size_t>(pos), kLutSize - 2);
        const float frac = pos - static_cast<float>(idx);
        return lut[idx] + (lut[idx + 1] - lut[idx]) * frac;
    }

    static uint16_t ReadU16Le(const uint8_t *p) noexcept {
        uint16_t v = 0;
        std::memcpy(&v, p, sizeof(v));
        return v;
    }

    static float FastSqrt1(float x) noexcept {
        const float v = x > 0.0f ? x : 0.0f;
#if defined(_M_X64) || defined(__SSE2__)
        return _mm_cvtss_f32(_mm_sqrt_ss(_mm_set_ss(v)));
#else
        return std::sqrt(v);
#endif
    }

    static void FastSqrt3(float r, float g, float b, float out[3]) noexcept {
#if defined(_M_X64) || defined(__SSE2__)
        alignas(16) float tmp[4];
        const __m128 v = _mm_max_ps(_mm_set_ps(0.0f, b, g, r), _mm_setzero_ps());
        _mm_store_ps(tmp, _mm_sqrt_ps(v));
        out[0] = tmp[0];
        out[1] = tmp[1];
        out[2] = tmp[2];
#else
        out[0] = std::sqrt(std::max(0.0f, r));
        out[1] = std::sqrt(std::max(0.0f, g));
        out[2] = std::sqrt(std::max(0.0f, b));
#endif
    }

    enum class HdrSrcFormat { Yuv420P8, Nv12, Yuv420P10, Yuv444P16, P010 };

    struct HdrLutParams {
        const AVFrame *Src;
        uint8_t *Dst;
        ptrdiff_t Stride;
        int Width;
        int lsb_shift;
        bool is_dovi5;
        bool is_hlg;
        bool use_2020_pri;
        float inv_max_code;
        float y_off;
        float y_scale;
        float uv_off;
        float uv_scale;
        float kr;
        float kg;
        float kb;
        float cr_to_r;
        float cb_to_b;
        float cr_to_g;
        float cb_to_g;
        float inv_peak;
    };

    static void LookupLinear8(const std::array<float, kLutSize> &lut, __m256 x, __m256 zero, __m256 one,
                              __m256 max_pos, __m256i max_idx, __m256 &out) noexcept {
        const __m256 clamped = _mm256_min_ps(_mm256_max_ps(x, zero), one);
        const __m256 pos = _mm256_mul_ps(clamped, max_pos);
        const __m256i idx = _mm256_min_epi32(_mm256_cvttps_epi32(pos), max_idx);
        const __m256 frac = _mm256_sub_ps(pos, _mm256_cvtepi32_ps(idx));
        const __m256 v0 = _mm256_i32gather_ps(lut.data(), idx, 4);
        const __m256 v1 = _mm256_i32gather_ps(lut.data() + 1, idx, 4);
        out = _mm256_add_ps(v0, _mm256_mul_ps(_mm256_sub_ps(v1, v0), frac));
    }

    template <HdrSrcFormat FmtKind>
    void ToneMapSinglePixel(const HdrLutParams &P, float ny, float cb_l, float cr_l, uint8_t *out_rgba) const noexcept {
        const float y_l = (ny - P.y_off) * P.y_scale;
        float r_nits = 0.0f, g_nits = 0.0f, b_nits = 0.0f;
        if (P.is_dovi5) {
            const float i_v = std::clamp(y_l, 0.0f, 1.0f);
            const float lp = std::clamp(i_v + 0.097569f * cb_l + 0.205226f * cr_l, 0.0f, 1.0f);
            const float mp = std::clamp(i_v - 0.113876f * cb_l + 0.133217f * cr_l, 0.0f, 1.0f);
            const float sp = std::clamp(i_v + 0.032615f * cb_l - 0.676887f * cr_l, 0.0f, 1.0f);
            const float l = LookupLinear(EotfLut, lp);
            const float m = LookupLinear(EotfLut, mp);
            const float s = LookupLinear(EotfLut, sp);
            r_nits = std::max(0.0f, 3.4366067f * l - 2.5064521f * m + 0.0698454f * s);
            g_nits = std::max(0.0f, -0.7913296f * l + 1.9836005f * m - 0.1922709f * s);
            b_nits = std::max(0.0f, -0.0259499f * l - 0.0989137f * m + 1.1248636f * s);
        } else {
            const float rp = std::clamp(y_l + P.cr_to_r * cr_l, 0.0f, 1.0f);
            const float gp = std::clamp(y_l + P.cb_to_g * cb_l + P.cr_to_g * cr_l, 0.0f, 1.0f);
            const float bp = std::clamp(y_l + P.cb_to_b * cb_l, 0.0f, 1.0f);
            r_nits = LookupLinear(EotfLut, rp);
            g_nits = LookupLinear(EotfLut, gp);
            b_nits = LookupLinear(EotfLut, bp);
            if (P.is_hlg) {
                const float ys = std::clamp(P.kr * r_nits + P.kg * g_nits + P.kb * b_nits, 0.0f, 1.0f);
                const float gain = LookupLinear(HlgGainLut, FastSqrt1(ys));
                r_nits *= gain;
                g_nits *= gain;
                b_nits *= gain;
            }
        }

        const float lum = std::max(0.2627f * r_nits + 0.6780f * g_nits + 0.0593f * b_nits, 1e-6f);
        const float tm_key = FastSqrt1(FastSqrt1(std::min(lum * P.inv_peak, 1.0f)));
        const float sdr_lum = LookupLinear(ToneNitsLut, tm_key);
        const float scale = sdr_lum / lum;
        float rl = r_nits * scale;
        float gl = g_nits * scale;
        float bl = b_nits * scale;

        if (P.use_2020_pri) {
            const float r7 = 1.6604910f * rl - 0.5876411f * gl - 0.0728499f * bl;
            const float g7 = -0.1245505f * rl + 1.1328999f * gl - 0.0083494f * bl;
            const float b7 = -0.0181508f * rl - 0.1005789f * gl + 1.1187297f * bl;
            rl = r7;
            gl = g7;
            bl = b7;
        }

        const float l7 = std::clamp(0.2126f * rl + 0.7152f * gl + 0.0722f * bl, 0.0f, 1.0f);
        const float min_c = std::min({rl, gl, bl});
        if (min_c < 0.0f) {
            const float desat = std::clamp(l7 / std::max(l7 - min_c, 1e-6f), 0.0f, 1.0f);
            rl = l7 + (rl - l7) * desat;
            gl = l7 + (gl - l7) * desat;
            bl = l7 + (bl - l7) * desat;
        }
        const float max_c = std::max({rl, gl, bl});
        if (max_c > 1.0f) {
            const float comp = std::clamp((1.0f - l7) / std::max(max_c - l7, 1e-6f), 0.0f, 1.0f);
            rl = l7 + (rl - l7) * comp;
            gl = l7 + (gl - l7) * comp;
            bl = l7 + (bl - l7) * comp;
        }

        float s_idx[3];
        FastSqrt3(std::min(rl, 1.0f), std::min(gl, 1.0f), std::min(bl, 1.0f), s_idx);
        constexpr float kLutScale = static_cast<float>(kLutSize - 1);
        out_rgba[0] = SrgbLut[std::min(static_cast<size_t>(s_idx[0] * kLutScale + 0.5f), kLutSize - 1)];
        out_rgba[1] = SrgbLut[std::min(static_cast<size_t>(s_idx[1] * kLutScale + 0.5f), kLutSize - 1)];
        out_rgba[2] = SrgbLut[std::min(static_cast<size_t>(s_idx[2] * kLutScale + 0.5f), kLutSize - 1)];
        out_rgba[3] = 255;
    }

    template <HdrSrcFormat FmtKind>
    void ToneMapHorizontalPair(const HdrLutParams &P, float ny0, float ny1, float ncb, float ncr,
                               uint8_t *out_rgba0, uint8_t *out_rgba1) const noexcept {
        const float cb_l = (ncb - P.uv_off) * P.uv_scale;
        const float cr_l = (ncr - P.uv_off) * P.uv_scale;
        if (!P.is_dovi5) {
            // Compute chroma contribution once for both horizontal 4:2:0 pixels.
            const float d_r = P.cr_to_r * cr_l;
            const float d_g = P.cb_to_g * cb_l + P.cr_to_g * cr_l;
            const float d_b = P.cb_to_b * cb_l;
            const auto finish_y = [&](float ny, uint8_t *dst) noexcept {
                const float y_l = (ny - P.y_off) * P.y_scale;
                float r_nits = LookupLinear(EotfLut, std::clamp(y_l + d_r, 0.0f, 1.0f));
                float g_nits = LookupLinear(EotfLut, std::clamp(y_l + d_g, 0.0f, 1.0f));
                float b_nits = LookupLinear(EotfLut, std::clamp(y_l + d_b, 0.0f, 1.0f));
                if (P.is_hlg) {
                    const float ys = std::clamp(P.kr * r_nits + P.kg * g_nits + P.kb * b_nits, 0.0f, 1.0f);
                    const float gain = LookupLinear(HlgGainLut, FastSqrt1(ys));
                    r_nits *= gain;
                    g_nits *= gain;
                    b_nits *= gain;
                }
                const float lum = std::max(0.2627f * r_nits + 0.6780f * g_nits + 0.0593f * b_nits, 1e-6f);
                const float tm_key = FastSqrt1(FastSqrt1(std::min(lum * P.inv_peak, 1.0f)));
                const float sdr_lum = LookupLinear(ToneNitsLut, tm_key);
                const float scale = sdr_lum / lum;
                float rl = r_nits * scale;
                float gl = g_nits * scale;
                float bl = b_nits * scale;
                if (P.use_2020_pri) {
                    const float r7 = 1.6604910f * rl - 0.5876411f * gl - 0.0728499f * bl;
                    const float g7 = -0.1245505f * rl + 1.1328999f * gl - 0.0083494f * bl;
                    const float b7 = -0.0181508f * rl - 0.1005789f * gl + 1.1187297f * bl;
                    rl = r7;
                    gl = g7;
                    bl = b7;
                }
                const float l7 = std::clamp(0.2126f * rl + 0.7152f * gl + 0.0722f * bl, 0.0f, 1.0f);
                const float min_c = std::min({rl, gl, bl});
                if (min_c < 0.0f) {
                    const float desat = std::clamp(l7 / std::max(l7 - min_c, 1e-6f), 0.0f, 1.0f);
                    rl = l7 + (rl - l7) * desat;
                    gl = l7 + (gl - l7) * desat;
                    bl = l7 + (bl - l7) * desat;
                }
                const float max_c = std::max({rl, gl, bl});
                if (max_c > 1.0f) {
                    const float comp = std::clamp((1.0f - l7) / std::max(max_c - l7, 1e-6f), 0.0f, 1.0f);
                    rl = l7 + (rl - l7) * comp;
                    gl = l7 + (gl - l7) * comp;
                    bl = l7 + (bl - l7) * comp;
                }
                float s_idx[3];
                FastSqrt3(std::min(rl, 1.0f), std::min(gl, 1.0f), std::min(bl, 1.0f), s_idx);
                constexpr float kLutScale = static_cast<float>(kLutSize - 1);
                dst[0] = SrgbLut[std::min(static_cast<size_t>(s_idx[0] * kLutScale + 0.5f), kLutSize - 1)];
                dst[1] = SrgbLut[std::min(static_cast<size_t>(s_idx[1] * kLutScale + 0.5f), kLutSize - 1)];
                dst[2] = SrgbLut[std::min(static_cast<size_t>(s_idx[2] * kLutScale + 0.5f), kLutSize - 1)];
                dst[3] = 255;
            };
            finish_y(ny0, out_rgba0);
            finish_y(ny1, out_rgba1);
        } else {
            ToneMapSinglePixel<FmtKind>(P, ny0, cb_l, cr_l, out_rgba0);
            ToneMapSinglePixel<FmtKind>(P, ny1, cb_l, cr_l, out_rgba1);
        }
    }

    template <HdrSrcFormat FmtKind>
    void ConvertHdrLutRowsScalar(const HdrLutParams &P, int y_begin, int y_end) const noexcept {
        const AVFrame *Src = P.Src;
        constexpr bool is_444 = (FmtKind == HdrSrcFormat::Yuv444P16);
        for (int y = y_begin; y < y_end; ++y) {
            const int cy = is_444 ? y : (y >> 1);
            const uint8_t *py = Src->data[0] + static_cast<ptrdiff_t>(y) * Src->linesize[0];
            const uint8_t *p1 = Src->data[1] + static_cast<ptrdiff_t>(cy) * Src->linesize[1];
            const uint8_t *p2 =
                (FmtKind == HdrSrcFormat::Yuv420P8 || FmtKind == HdrSrcFormat::Yuv420P10 || is_444)
                    ? (Src->data[2] + static_cast<ptrdiff_t>(cy) * Src->linesize[2])
                    : nullptr;
            uint8_t *row_out = P.Dst + static_cast<ptrdiff_t>(y) * P.Stride;

            int x = 0;
            if constexpr (!is_444) {
                for (; x + 1 < P.Width; x += 2) {
                    const int cx = x >> 1;
                    float ny0 = 0.0f, ny1 = 0.0f, ncb = 0.0f, ncr = 0.0f;
                    if constexpr (FmtKind == HdrSrcFormat::Yuv420P8) {
                        ny0 = static_cast<float>(py[x]) * P.inv_max_code;
                        ny1 = static_cast<float>(py[x + 1]) * P.inv_max_code;
                        ncb = static_cast<float>(p1[cx]) * P.inv_max_code;
                        ncr = static_cast<float>(p2[cx]) * P.inv_max_code;
                    } else if constexpr (FmtKind == HdrSrcFormat::Nv12) {
                        ny0 = static_cast<float>(py[x]) * P.inv_max_code;
                        ny1 = static_cast<float>(py[x + 1]) * P.inv_max_code;
                        const size_t uv_off_b = static_cast<size_t>(cx) * 2;
                        ncb = static_cast<float>(p1[uv_off_b]) * P.inv_max_code;
                        ncr = static_cast<float>(p1[uv_off_b + 1]) * P.inv_max_code;
                    } else if constexpr (FmtKind == HdrSrcFormat::Yuv420P10) {
                        ny0 = static_cast<float>(ReadU16Le(py + static_cast<size_t>(x) * 2)) * P.inv_max_code;
                        ny1 = static_cast<float>(ReadU16Le(py + static_cast<size_t>(x + 1) * 2)) * P.inv_max_code;
                        ncb = static_cast<float>(ReadU16Le(p1 + static_cast<size_t>(cx) * 2)) * P.inv_max_code;
                        ncr = static_cast<float>(ReadU16Le(p2 + static_cast<size_t>(cx) * 2)) * P.inv_max_code;
                    } else {
                        ny0 = static_cast<float>(ReadU16Le(py + static_cast<size_t>(x) * 2) >> P.lsb_shift) *
                              P.inv_max_code;
                        ny1 = static_cast<float>(ReadU16Le(py + static_cast<size_t>(x + 1) * 2) >> P.lsb_shift) *
                              P.inv_max_code;
                        const size_t uv_off_b = static_cast<size_t>(cx) * 4;
                        ncb = static_cast<float>(ReadU16Le(p1 + uv_off_b) >> P.lsb_shift) * P.inv_max_code;
                        ncr = static_cast<float>(ReadU16Le(p1 + uv_off_b + 2) >> P.lsb_shift) * P.inv_max_code;
                    }
                    ToneMapHorizontalPair<FmtKind>(P, ny0, ny1, ncb, ncr, row_out + 4 * x,
                                                   row_out + 4 * (x + 1));
                }
            }
            for (; x < P.Width; ++x) {
                const int cx = is_444 ? x : (x >> 1);
                float ny = 0.0f, ncb = 0.0f, ncr = 0.0f;
                if constexpr (FmtKind == HdrSrcFormat::Yuv420P8) {
                    ny = static_cast<float>(py[x]) * P.inv_max_code;
                    ncb = static_cast<float>(p1[cx]) * P.inv_max_code;
                    ncr = static_cast<float>(p2[cx]) * P.inv_max_code;
                } else if constexpr (FmtKind == HdrSrcFormat::Nv12) {
                    ny = static_cast<float>(py[x]) * P.inv_max_code;
                    const size_t uv_off_b = static_cast<size_t>(cx) * 2;
                    ncb = static_cast<float>(p1[uv_off_b]) * P.inv_max_code;
                    ncr = static_cast<float>(p1[uv_off_b + 1]) * P.inv_max_code;
                } else if constexpr (FmtKind == HdrSrcFormat::Yuv420P10 || is_444) {
                    ny = static_cast<float>(ReadU16Le(py + static_cast<size_t>(x) * 2)) * P.inv_max_code;
                    ncb = static_cast<float>(ReadU16Le(p1 + static_cast<size_t>(cx) * 2)) * P.inv_max_code;
                    ncr = static_cast<float>(ReadU16Le(p2 + static_cast<size_t>(cx) * 2)) * P.inv_max_code;
                } else {
                    ny = static_cast<float>(ReadU16Le(py + static_cast<size_t>(x) * 2) >> P.lsb_shift) * P.inv_max_code;
                    const size_t uv_off_b = static_cast<size_t>(cx) * 4;
                    ncb = static_cast<float>(ReadU16Le(p1 + uv_off_b) >> P.lsb_shift) * P.inv_max_code;
                    ncr = static_cast<float>(ReadU16Le(p1 + uv_off_b + 2) >> P.lsb_shift) * P.inv_max_code;
                }
                const float cb_l = (ncb - P.uv_off) * P.uv_scale;
                const float cr_l = (ncr - P.uv_off) * P.uv_scale;
                ToneMapSinglePixel<FmtKind>(P, ny, cb_l, cr_l, row_out + 4 * x);
            }
        }
    }

#if defined(_M_X64) || defined(__x86_64__)
#ifdef _MSC_VER
    __declspec(noinline)
#elif defined(__clang__) || defined(__GNUC__)
    __attribute__((noinline, target("avx2")))
#endif
    void ConvertHdrLutRowsAvx2(HdrSrcFormat fmt_kind, const HdrLutParams &P, int y_begin, int y_end) const noexcept {
        switch (fmt_kind) {
            case HdrSrcFormat::Yuv420P8:
                ConvertHdrLutRowsAvx2Impl<HdrSrcFormat::Yuv420P8>(P, y_begin, y_end);
                break;
            case HdrSrcFormat::Nv12:
                ConvertHdrLutRowsAvx2Impl<HdrSrcFormat::Nv12>(P, y_begin, y_end);
                break;
            case HdrSrcFormat::Yuv420P10:
                ConvertHdrLutRowsAvx2Impl<HdrSrcFormat::Yuv420P10>(P, y_begin, y_end);
                break;
            case HdrSrcFormat::Yuv444P16:
                ConvertHdrLutRowsAvx2Impl<HdrSrcFormat::Yuv444P16>(P, y_begin, y_end);
                break;
            case HdrSrcFormat::P010:
                ConvertHdrLutRowsAvx2Impl<HdrSrcFormat::P010>(P, y_begin, y_end);
                break;
        }
    }

    template <HdrSrcFormat FmtKind>
#if defined(__clang__) || defined(__GNUC__)
    __attribute__((target("avx2")))
#endif
    void ConvertHdrLutRowsAvx2Impl(const HdrLutParams &P, int y_begin, int y_end) const noexcept {
        const AVFrame *Src = P.Src;
        constexpr bool is_444 = (FmtKind == HdrSrcFormat::Yuv444P16);

        const __m256 v_zero = _mm256_setzero_ps();
        const __m256 v_one = _mm256_set1_ps(1.0f);
        const __m256 v_half = _mm256_set1_ps(0.5f);
        const __m256 v_eps = _mm256_set1_ps(1e-6f);
        const __m256 v_inv_max = _mm256_set1_ps(P.inv_max_code);
        const __m256 v_y_off = _mm256_set1_ps(P.y_off);
        const __m256 v_y_scale = _mm256_set1_ps(P.y_scale);
        const __m256 v_uv_off = _mm256_set1_ps(P.uv_off);
        const __m256 v_uv_scale = _mm256_set1_ps(P.uv_scale);
        const __m256 v_kr = _mm256_set1_ps(P.kr);
        const __m256 v_kg = _mm256_set1_ps(P.kg);
        const __m256 v_kb = _mm256_set1_ps(P.kb);
        const __m256 v_cr_r = _mm256_set1_ps(P.cr_to_r);
        const __m256 v_cb_b = _mm256_set1_ps(P.cb_to_b);
        const __m256 v_cr_g = _mm256_set1_ps(P.cr_to_g);
        const __m256 v_cb_g = _mm256_set1_ps(P.cb_to_g);
        const __m256 v_inv_peak = _mm256_set1_ps(P.inv_peak);
        const __m256 v_lut_scale = _mm256_set1_ps(static_cast<float>(kLutSize - 1));
        const __m256i v_max_lut_idx = _mm256_set1_epi32(static_cast<int>(kLutSize - 2));
        const __m256i v_max_srgb_idx = _mm256_set1_epi32(static_cast<int>(kLutSize - 1));
        const __m256i v_dup_idx = _mm256_setr_epi32(0, 0, 1, 1, 2, 2, 3, 3);
        const __m128i v_lsb_shift128 = _mm_cvtsi32_si128(P.lsb_shift);
        const __m128 v_inv_max_128 = _mm_set1_ps(P.inv_max_code);

        for (int y = y_begin; y < y_end; ++y) {
            const int cy = is_444 ? y : (y >> 1);
            const uint8_t *py = Src->data[0] + static_cast<ptrdiff_t>(y) * Src->linesize[0];
            const uint8_t *p1 = Src->data[1] + static_cast<ptrdiff_t>(cy) * Src->linesize[1];
            const uint8_t *p2 =
                (FmtKind == HdrSrcFormat::Yuv420P8 || FmtKind == HdrSrcFormat::Yuv420P10 || is_444)
                    ? (Src->data[2] + static_cast<ptrdiff_t>(cy) * Src->linesize[2])
                    : nullptr;
            uint8_t *row_out = P.Dst + static_cast<ptrdiff_t>(y) * P.Stride;

            int x = 0;
            for (; x + 8 <= P.Width; x += 8) {
                __m256 ny = v_zero;
                __m256 ncb = v_zero;
                __m256 ncr = v_zero;

                if constexpr (FmtKind == HdrSrcFormat::Yuv420P8) {
                    uint64_t y8_raw = 0;
                    std::memcpy(&y8_raw, py + x, 8);
                    const __m256i yi = _mm256_cvtepu8_epi32(_mm_cvtsi64_si128(static_cast<long long>(y8_raw)));
                    ny = _mm256_mul_ps(_mm256_cvtepi32_ps(yi), v_inv_max);
                    const int cx = x >> 1;
                    uint32_t cb4 = 0, cr4 = 0;
                    std::memcpy(&cb4, p1 + cx, 4);
                    std::memcpy(&cr4, p2 + cx, 4);
                    const __m128 cb_f4 = _mm_mul_ps(
                        _mm_cvtepi32_ps(_mm_cvtepu8_epi32(_mm_cvtsi32_si128(static_cast<int>(cb4)))),
                        v_inv_max_128);
                    const __m128 cr_f4 = _mm_mul_ps(
                        _mm_cvtepi32_ps(_mm_cvtepu8_epi32(_mm_cvtsi32_si128(static_cast<int>(cr4)))),
                        v_inv_max_128);
                    ncb = _mm256_permutevar8x32_ps(_mm256_castps128_ps256(cb_f4), v_dup_idx);
                    ncr = _mm256_permutevar8x32_ps(_mm256_castps128_ps256(cr_f4), v_dup_idx);
                } else if constexpr (FmtKind == HdrSrcFormat::Nv12) {
                    uint64_t y8_raw = 0, uv8_raw = 0;
                    std::memcpy(&y8_raw, py + x, 8);
                    const __m256i yi = _mm256_cvtepu8_epi32(_mm_cvtsi64_si128(static_cast<long long>(y8_raw)));
                    ny = _mm256_mul_ps(_mm256_cvtepi32_ps(yi), v_inv_max);
                    const int cx = x >> 1;
                    std::memcpy(&uv8_raw, p1 + static_cast<size_t>(cx) * 2, 8);
                    const __m128i uv16 = _mm_cvtepu8_epi16(_mm_cvtsi64_si128(static_cast<long long>(uv8_raw)));
                    const __m128i cb32 = _mm_srli_epi32(_mm_slli_epi32(uv16, 16), 16);
                    const __m128i cr32 = _mm_srli_epi32(uv16, 16);
                    const __m128 cb_f4 = _mm_mul_ps(_mm_cvtepi32_ps(cb32), v_inv_max_128);
                    const __m128 cr_f4 = _mm_mul_ps(_mm_cvtepi32_ps(cr32), v_inv_max_128);
                    ncb = _mm256_permutevar8x32_ps(_mm256_castps128_ps256(cb_f4), v_dup_idx);
                    ncr = _mm256_permutevar8x32_ps(_mm256_castps128_ps256(cr_f4), v_dup_idx);
                } else if constexpr (FmtKind == HdrSrcFormat::Yuv420P10) {
                    const __m256i yi =
                        _mm256_cvtepu16_epi32(_mm_loadu_si128(reinterpret_cast<const __m128i *>(py + x * 2)));
                    ny = _mm256_mul_ps(_mm256_cvtepi32_ps(yi), v_inv_max);
                    const int cx = x >> 1;
                    uint64_t cb4 = 0, cr4 = 0;
                    std::memcpy(&cb4, p1 + cx * 2, 8);
                    std::memcpy(&cr4, p2 + cx * 2, 8);
                    const __m128 cb_f4 = _mm_mul_ps(
                        _mm_cvtepi32_ps(_mm_cvtepu16_epi32(_mm_cvtsi64_si128(static_cast<long long>(cb4)))),
                        v_inv_max_128);
                    const __m128 cr_f4 = _mm_mul_ps(
                        _mm_cvtepi32_ps(_mm_cvtepu16_epi32(_mm_cvtsi64_si128(static_cast<long long>(cr4)))),
                        v_inv_max_128);
                    ncb = _mm256_permutevar8x32_ps(_mm256_castps128_ps256(cb_f4), v_dup_idx);
                    ncr = _mm256_permutevar8x32_ps(_mm256_castps128_ps256(cr_f4), v_dup_idx);
                } else if constexpr (FmtKind == HdrSrcFormat::Yuv444P16) {
                    const __m256i yi =
                        _mm256_cvtepu16_epi32(_mm_loadu_si128(reinterpret_cast<const __m128i *>(py + x * 2)));
                    const __m256i cbi =
                        _mm256_cvtepu16_epi32(_mm_loadu_si128(reinterpret_cast<const __m128i *>(p1 + x * 2)));
                    const __m256i cri =
                        _mm256_cvtepu16_epi32(_mm_loadu_si128(reinterpret_cast<const __m128i *>(p2 + x * 2)));
                    ny = _mm256_mul_ps(_mm256_cvtepi32_ps(yi), v_inv_max);
                    ncb = _mm256_mul_ps(_mm256_cvtepi32_ps(cbi), v_inv_max);
                    ncr = _mm256_mul_ps(_mm256_cvtepi32_ps(cri), v_inv_max);
                } else {
                    const __m256i yi_raw =
                        _mm256_cvtepu16_epi32(_mm_loadu_si128(reinterpret_cast<const __m128i *>(py + x * 2)));
                    const __m256i yi = _mm256_srl_epi32(yi_raw, v_lsb_shift128);
                    ny = _mm256_mul_ps(_mm256_cvtepi32_ps(yi), v_inv_max);
                    const int cx = x >> 1;
                    const __m128i uv16 =
                        _mm_loadu_si128(reinterpret_cast<const __m128i *>(p1 + static_cast<size_t>(cx) * 4));
                    const __m128i cb32 = _mm_srl_epi32(_mm_srli_epi32(_mm_slli_epi32(uv16, 16), 16), v_lsb_shift128);
                    const __m128i cr32 = _mm_srl_epi32(_mm_srli_epi32(uv16, 16), v_lsb_shift128);
                    const __m128 cb_f4 = _mm_mul_ps(_mm_cvtepi32_ps(cb32), v_inv_max_128);
                    const __m128 cr_f4 = _mm_mul_ps(_mm_cvtepi32_ps(cr32), v_inv_max_128);
                    ncb = _mm256_permutevar8x32_ps(_mm256_castps128_ps256(cb_f4), v_dup_idx);
                    ncr = _mm256_permutevar8x32_ps(_mm256_castps128_ps256(cr_f4), v_dup_idx);
                }

                const __m256 y_l = _mm256_mul_ps(_mm256_sub_ps(ny, v_y_off), v_y_scale);
                const __m256 cb_l = _mm256_mul_ps(_mm256_sub_ps(ncb, v_uv_off), v_uv_scale);
                const __m256 cr_l = _mm256_mul_ps(_mm256_sub_ps(ncr, v_uv_off), v_uv_scale);

                __m256 r_nits = v_zero, g_nits = v_zero, b_nits = v_zero;
                if (P.is_dovi5) {
                    const __m256 i_v = _mm256_min_ps(_mm256_max_ps(y_l, v_zero), v_one);
                    const __m256 lp = _mm256_add_ps(
                        i_v, _mm256_add_ps(_mm256_mul_ps(_mm256_set1_ps(0.097569f), cb_l),
                                           _mm256_mul_ps(_mm256_set1_ps(0.205226f), cr_l)));
                    const __m256 mp = _mm256_add_ps(
                        i_v, _mm256_add_ps(_mm256_mul_ps(_mm256_set1_ps(-0.113876f), cb_l),
                                           _mm256_mul_ps(_mm256_set1_ps(0.133217f), cr_l)));
                    const __m256 sp = _mm256_add_ps(
                        i_v, _mm256_add_ps(_mm256_mul_ps(_mm256_set1_ps(0.032615f), cb_l),
                                           _mm256_mul_ps(_mm256_set1_ps(-0.676887f), cr_l)));
                    __m256 l{}, m{}, s{};
                    LookupLinear8(EotfLut, lp, v_zero, v_one, v_lut_scale, v_max_lut_idx, l);
                    LookupLinear8(EotfLut, mp, v_zero, v_one, v_lut_scale, v_max_lut_idx, m);
                    LookupLinear8(EotfLut, sp, v_zero, v_one, v_lut_scale, v_max_lut_idx, s);
                    r_nits = _mm256_max_ps(
                        v_zero,
                        _mm256_add_ps(_mm256_mul_ps(_mm256_set1_ps(3.4366067f), l),
                                      _mm256_add_ps(_mm256_mul_ps(_mm256_set1_ps(-2.5064521f), m),
                                                    _mm256_mul_ps(_mm256_set1_ps(0.0698454f), s))));
                    g_nits = _mm256_max_ps(
                        v_zero,
                        _mm256_add_ps(_mm256_mul_ps(_mm256_set1_ps(-0.7913296f), l),
                                      _mm256_add_ps(_mm256_mul_ps(_mm256_set1_ps(1.9836005f), m),
                                                    _mm256_mul_ps(_mm256_set1_ps(-0.1922709f), s))));
                    b_nits = _mm256_max_ps(
                        v_zero,
                        _mm256_add_ps(_mm256_mul_ps(_mm256_set1_ps(-0.0259499f), l),
                                      _mm256_add_ps(_mm256_mul_ps(_mm256_set1_ps(-0.0989137f), m),
                                                    _mm256_mul_ps(_mm256_set1_ps(1.1248636f), s))));
                } else {
                    const __m256 rp = _mm256_add_ps(y_l, _mm256_mul_ps(v_cr_r, cr_l));
                    const __m256 gp = _mm256_add_ps(
                        y_l, _mm256_add_ps(_mm256_mul_ps(v_cb_g, cb_l), _mm256_mul_ps(v_cr_g, cr_l)));
                    const __m256 bp = _mm256_add_ps(y_l, _mm256_mul_ps(v_cb_b, cb_l));
                    LookupLinear8(EotfLut, rp, v_zero, v_one, v_lut_scale, v_max_lut_idx, r_nits);
                    LookupLinear8(EotfLut, gp, v_zero, v_one, v_lut_scale, v_max_lut_idx, g_nits);
                    LookupLinear8(EotfLut, bp, v_zero, v_one, v_lut_scale, v_max_lut_idx, b_nits);
                    if (P.is_hlg) {
                        const __m256 ys = _mm256_min_ps(
                            _mm256_max_ps(_mm256_add_ps(_mm256_mul_ps(v_kr, r_nits),
                                                        _mm256_add_ps(_mm256_mul_ps(v_kg, g_nits),
                                                                      _mm256_mul_ps(v_kb, b_nits))),
                                          v_zero),
                            v_one);
                        __m256 gain{};
                        LookupLinear8(HlgGainLut, _mm256_sqrt_ps(ys), v_zero, v_one, v_lut_scale,
                                      v_max_lut_idx, gain);
                        r_nits = _mm256_mul_ps(r_nits, gain);
                        g_nits = _mm256_mul_ps(g_nits, gain);
                        b_nits = _mm256_mul_ps(b_nits, gain);
                    }
                }

                const __m256 lum = _mm256_max_ps(
                    _mm256_add_ps(_mm256_mul_ps(_mm256_set1_ps(0.2627f), r_nits),
                                  _mm256_add_ps(_mm256_mul_ps(_mm256_set1_ps(0.6780f), g_nits),
                                                _mm256_mul_ps(_mm256_set1_ps(0.0593f), b_nits))),
                    v_eps);
                const __m256 tm_in = _mm256_min_ps(_mm256_mul_ps(lum, v_inv_peak), v_one);
                const __m256 tm_key = _mm256_sqrt_ps(_mm256_sqrt_ps(_mm256_max_ps(tm_in, v_zero)));
                __m256 sdr_lum{};
                LookupLinear8(ToneNitsLut, tm_key, v_zero, v_one, v_lut_scale, v_max_lut_idx, sdr_lum);
                const __m256 scale = _mm256_div_ps(sdr_lum, lum);
                __m256 rl = _mm256_mul_ps(r_nits, scale);
                __m256 gl = _mm256_mul_ps(g_nits, scale);
                __m256 bl = _mm256_mul_ps(b_nits, scale);

                if (P.use_2020_pri) {
                    const __m256 r7 = _mm256_add_ps(
                        _mm256_mul_ps(_mm256_set1_ps(1.6604910f), rl),
                        _mm256_add_ps(_mm256_mul_ps(_mm256_set1_ps(-0.5876411f), gl),
                                      _mm256_mul_ps(_mm256_set1_ps(-0.0728499f), bl)));
                    const __m256 g7 = _mm256_add_ps(
                        _mm256_mul_ps(_mm256_set1_ps(-0.1245505f), rl),
                        _mm256_add_ps(_mm256_mul_ps(_mm256_set1_ps(1.1328999f), gl),
                                      _mm256_mul_ps(_mm256_set1_ps(-0.0083494f), bl)));
                    const __m256 b7 = _mm256_add_ps(
                        _mm256_mul_ps(_mm256_set1_ps(-0.0181508f), rl),
                        _mm256_add_ps(_mm256_mul_ps(_mm256_set1_ps(-0.1005789f), gl),
                                      _mm256_mul_ps(_mm256_set1_ps(1.1187297f), bl)));
                    rl = r7;
                    gl = g7;
                    bl = b7;
                }

                const __m256 l7 = _mm256_min_ps(
                    _mm256_max_ps(_mm256_add_ps(_mm256_mul_ps(_mm256_set1_ps(0.2126f), rl),
                                                _mm256_add_ps(_mm256_mul_ps(_mm256_set1_ps(0.7152f), gl),
                                                              _mm256_mul_ps(_mm256_set1_ps(0.0722f), bl))),
                                  v_zero),
                    v_one);
                const __m256 min_c = _mm256_min_ps(rl, _mm256_min_ps(gl, bl));
                const __m256 desat_mask = _mm256_cmp_ps(min_c, v_zero, _CMP_LT_OQ);
                if (_mm256_movemask_ps(desat_mask) != 0) {
                    const __m256 desat = _mm256_min_ps(
                        _mm256_max_ps(_mm256_div_ps(l7, _mm256_max_ps(_mm256_sub_ps(l7, min_c), v_eps)),
                                      v_zero),
                        v_one);
                    rl = _mm256_blendv_ps(rl, _mm256_add_ps(l7, _mm256_mul_ps(_mm256_sub_ps(rl, l7), desat)),
                                          desat_mask);
                    gl = _mm256_blendv_ps(gl, _mm256_add_ps(l7, _mm256_mul_ps(_mm256_sub_ps(gl, l7), desat)),
                                          desat_mask);
                    bl = _mm256_blendv_ps(bl, _mm256_add_ps(l7, _mm256_mul_ps(_mm256_sub_ps(bl, l7), desat)),
                                          desat_mask);
                }
                const __m256 max_c = _mm256_max_ps(rl, _mm256_max_ps(gl, bl));
                const __m256 comp_mask = _mm256_cmp_ps(max_c, v_one, _CMP_GT_OQ);
                if (_mm256_movemask_ps(comp_mask) != 0) {
                    const __m256 comp = _mm256_min_ps(
                        _mm256_max_ps(_mm256_div_ps(_mm256_sub_ps(v_one, l7),
                                                    _mm256_max_ps(_mm256_sub_ps(max_c, l7), v_eps)),
                                      v_zero),
                        v_one);
                    rl = _mm256_blendv_ps(rl, _mm256_add_ps(l7, _mm256_mul_ps(_mm256_sub_ps(rl, l7), comp)),
                                          comp_mask);
                    gl = _mm256_blendv_ps(gl, _mm256_add_ps(l7, _mm256_mul_ps(_mm256_sub_ps(gl, l7), comp)),
                                          comp_mask);
                    bl = _mm256_blendv_ps(bl, _mm256_add_ps(l7, _mm256_mul_ps(_mm256_sub_ps(bl, l7), comp)),
                                          comp_mask);
                }

                const __m256 sr = _mm256_sqrt_ps(_mm256_max_ps(_mm256_min_ps(rl, v_one), v_zero));
                const __m256 sg = _mm256_sqrt_ps(_mm256_max_ps(_mm256_min_ps(gl, v_one), v_zero));
                const __m256 sb = _mm256_sqrt_ps(_mm256_max_ps(_mm256_min_ps(bl, v_one), v_zero));

                const __m256i ir = _mm256_min_epi32(
                    _mm256_cvttps_epi32(_mm256_add_ps(_mm256_mul_ps(sr, v_lut_scale), v_half)),
                    v_max_srgb_idx);
                const __m256i ig = _mm256_min_epi32(
                    _mm256_cvttps_epi32(_mm256_add_ps(_mm256_mul_ps(sg, v_lut_scale), v_half)),
                    v_max_srgb_idx);
                const __m256i ib = _mm256_min_epi32(
                    _mm256_cvttps_epi32(_mm256_add_ps(_mm256_mul_ps(sb, v_lut_scale), v_half)),
                    v_max_srgb_idx);

                alignas(32) int32_t r_idx[8], g_idx[8], b_idx[8];
                _mm256_store_si256(reinterpret_cast<__m256i *>(r_idx), ir);
                _mm256_store_si256(reinterpret_cast<__m256i *>(g_idx), ig);
                _mm256_store_si256(reinterpret_cast<__m256i *>(b_idx), ib);
                for (int k = 0; k < 8; ++k) {
                    const uint32_t px =
                        static_cast<uint32_t>(SrgbLut[static_cast<size_t>(r_idx[k])]) |
                        (static_cast<uint32_t>(SrgbLut[static_cast<size_t>(g_idx[k])]) << 8) |
                        (static_cast<uint32_t>(SrgbLut[static_cast<size_t>(b_idx[k])]) << 16) |
                        0xFF000000u;
                    std::memcpy(row_out + static_cast<size_t>(x + k) * 4, &px, sizeof(px));
                }
            }

            // Scalar tail for remaining < 8 pixels, reusing horizontal chroma pairs.
            if constexpr (!is_444) {
                for (; x + 1 < P.Width; x += 2) {
                    const int cx = x >> 1;
                    float ny0 = 0.0f, ny1 = 0.0f, ncb = 0.0f, ncr = 0.0f;
                    if constexpr (FmtKind == HdrSrcFormat::Yuv420P8) {
                        ny0 = static_cast<float>(py[x]) * P.inv_max_code;
                        ny1 = static_cast<float>(py[x + 1]) * P.inv_max_code;
                        ncb = static_cast<float>(p1[cx]) * P.inv_max_code;
                        ncr = static_cast<float>(p2[cx]) * P.inv_max_code;
                    } else if constexpr (FmtKind == HdrSrcFormat::Nv12) {
                        ny0 = static_cast<float>(py[x]) * P.inv_max_code;
                        ny1 = static_cast<float>(py[x + 1]) * P.inv_max_code;
                        const size_t uv_off_b = static_cast<size_t>(cx) * 2;
                        ncb = static_cast<float>(p1[uv_off_b]) * P.inv_max_code;
                        ncr = static_cast<float>(p1[uv_off_b + 1]) * P.inv_max_code;
                    } else if constexpr (FmtKind == HdrSrcFormat::Yuv420P10) {
                        ny0 = static_cast<float>(ReadU16Le(py + static_cast<size_t>(x) * 2)) * P.inv_max_code;
                        ny1 = static_cast<float>(ReadU16Le(py + static_cast<size_t>(x + 1) * 2)) * P.inv_max_code;
                        ncb = static_cast<float>(ReadU16Le(p1 + static_cast<size_t>(cx) * 2)) * P.inv_max_code;
                        ncr = static_cast<float>(ReadU16Le(p2 + static_cast<size_t>(cx) * 2)) * P.inv_max_code;
                    } else {
                        ny0 = static_cast<float>(ReadU16Le(py + static_cast<size_t>(x) * 2) >> P.lsb_shift) *
                              P.inv_max_code;
                        ny1 = static_cast<float>(ReadU16Le(py + static_cast<size_t>(x + 1) * 2) >> P.lsb_shift) *
                              P.inv_max_code;
                        const size_t uv_off_b = static_cast<size_t>(cx) * 4;
                        ncb = static_cast<float>(ReadU16Le(p1 + uv_off_b) >> P.lsb_shift) * P.inv_max_code;
                        ncr = static_cast<float>(ReadU16Le(p1 + uv_off_b + 2) >> P.lsb_shift) * P.inv_max_code;
                    }
                    ToneMapHorizontalPair<FmtKind>(P, ny0, ny1, ncb, ncr, row_out + 4 * x,
                                                   row_out + 4 * (x + 1));
                }
            }
            for (; x < P.Width; ++x) {
                const int cx = is_444 ? x : (x >> 1);
                float ny = 0.0f, ncb = 0.0f, ncr = 0.0f;
                if constexpr (FmtKind == HdrSrcFormat::Yuv420P8) {
                    ny = static_cast<float>(py[x]) * P.inv_max_code;
                    ncb = static_cast<float>(p1[cx]) * P.inv_max_code;
                    ncr = static_cast<float>(p2[cx]) * P.inv_max_code;
                } else if constexpr (FmtKind == HdrSrcFormat::Nv12) {
                    ny = static_cast<float>(py[x]) * P.inv_max_code;
                    const size_t uv_off_b = static_cast<size_t>(cx) * 2;
                    ncb = static_cast<float>(p1[uv_off_b]) * P.inv_max_code;
                    ncr = static_cast<float>(p1[uv_off_b + 1]) * P.inv_max_code;
                } else if constexpr (FmtKind == HdrSrcFormat::Yuv420P10 || is_444) {
                    ny = static_cast<float>(ReadU16Le(py + static_cast<size_t>(x) * 2)) * P.inv_max_code;
                    ncb = static_cast<float>(ReadU16Le(p1 + static_cast<size_t>(cx) * 2)) * P.inv_max_code;
                    ncr = static_cast<float>(ReadU16Le(p2 + static_cast<size_t>(cx) * 2)) * P.inv_max_code;
                } else {
                    ny = static_cast<float>(ReadU16Le(py + static_cast<size_t>(x) * 2) >> P.lsb_shift) * P.inv_max_code;
                    const size_t uv_off_b = static_cast<size_t>(cx) * 4;
                    ncb = static_cast<float>(ReadU16Le(p1 + uv_off_b) >> P.lsb_shift) * P.inv_max_code;
                    ncr = static_cast<float>(ReadU16Le(p1 + uv_off_b + 2) >> P.lsb_shift) * P.inv_max_code;
                }
                const float cb_l = (ncb - P.uv_off) * P.uv_scale;
                const float cr_l = (ncr - P.uv_off) * P.uv_scale;
                ToneMapSinglePixel<FmtKind>(P, ny, cb_l, cr_l, row_out + 4 * x);
            }
        }
    }
#endif

    template <HdrSrcFormat FmtKind>
    void ConvertHdrLutRows(const HdrLutParams &P, int y_begin, int y_end) const noexcept {
#if defined(_M_X64) || defined(__x86_64__)
        if (CpuHasAvx2()) {
            ConvertHdrLutRowsAvx2(FmtKind, P, y_begin, y_end);
            return;
        }
#endif
        ConvertHdrLutRowsScalar<FmtKind>(P, y_begin, y_end);
    }

public:
    uint64_t ToneMapLutRebuildsForTest() const noexcept { return LutRebuilds; }

    template <typename SpawnFn, typename RowFn>
    static void RunRowWorkersWithFallback(int Workers, int Height, SpawnFn &&Spawn, RowFn &&RunRows) {
        if (Workers <= 1 || Height <= 1) {
            RunRows(0, Height);
            return;
        }
        struct ThreadJoinGuard {
            std::vector<std::thread> &Threads;
            ~ThreadJoinGuard() noexcept {
                for (auto &th : Threads) {
                    if (th.joinable())
                        th.join();
                }
            }
        };
        std::vector<std::thread> Threads;
        ThreadJoinGuard Guard{Threads};
        const int64_t InlineEnd = static_cast<int64_t>(Height) / Workers;
        try {
            Threads.reserve(static_cast<size_t>(Workers - 1));
            for (int t = 1; t < Workers; ++t) {
                const int y0 = static_cast<int>((static_cast<int64_t>(Height) * t) / Workers);
                const int y1 = static_cast<int>((static_cast<int64_t>(Height) * (t + 1)) / Workers);
                Threads.push_back(Spawn([&RunRows, y0, y1]() { RunRows(y0, y1); }));
            }
        } catch (const std::system_error &) {
            const int failed_t = static_cast<int>(Threads.size()) + 1;
            if (InlineEnd > 0)
                RunRows(0, static_cast<int>(InlineEnd));
            const int tail_y0 = static_cast<int>((static_cast<int64_t>(Height) * failed_t) / Workers);
            if (tail_y0 < Height)
                RunRows(tail_y0, Height);
            return;
        } catch (const std::bad_alloc &) {
            const int failed_t = static_cast<int>(Threads.size()) + 1;
            if (InlineEnd > 0)
                RunRows(0, static_cast<int>(InlineEnd));
            const int tail_y0 = static_cast<int>((static_cast<int64_t>(Height) * failed_t) / Workers);
            if (tail_y0 < Height)
                RunRows(tail_y0, Height);
            return;
        }
        RunRows(0, static_cast<int>(InlineEnd));
    }

    template <HdrSrcFormat FmtKind>
    void RunConvertHdrLutRows(const HdrLutParams &P, int Height) const {
        struct JobCtx {
            const RgbaConverter *Self;
            const HdrLutParams *Params;
        };
        if (Height < 128 || static_cast<int64_t>(P.Width) * Height < 65536) {
            ConvertHdrLutRows<FmtKind>(P, 0, Height);
            return;
        }
        const JobCtx Ctx{this, &P};
        HdrLutWorkerPool::Instance().Run(
            Height,
            [](const void *raw, int y0, int y1) noexcept {
                const auto *C = static_cast<const JobCtx *>(raw);
                C->Self->ConvertHdrLutRows<FmtKind>(*C->Params, y0, y1);
            },
            &Ctx);
    }

    void ConvertHdrLut(const AVFrame *F, const bs_frame_props *Meta, int Width, int Height,
                       uint8_t *Dst, ptrdiff_t Stride) {
        const bs_frame_props Props = PopulateFrameProps(F, Meta, nullptr);
        const bool is_dovi5 = (Props.colorspace == AVCOL_SPC_IPT_C2);
        const int eff_trc = is_dovi5 ? AVCOL_TRC_SMPTE2084 : Props.transfer;
        const float peak_nits = static_cast<float>(
            std::max(Props.mastering_max_nits, static_cast<double>(Props.max_cll)));
        EnsureToneMapLuts(eff_trc, peak_nits);

        const bool full_range = is_dovi5 || IsFullRange(F);
        const int unpack_cs = bs_rust_sws_colorspace(Props.colorspace, Height);
        const int unpack_range = full_range ? 1 : 0;

        const AVFrame *Src = F;
        int bit_depth = 8;
        int lsb_shift = 0;
        bool direct_420p8 = (F->format == AV_PIX_FMT_YUV420P || F->format == AV_PIX_FMT_YUVJ420P);
        bool direct_420p10 = (F->format == AV_PIX_FMT_YUV420P10LE);
        bool direct_nv12 = (F->format == AV_PIX_FMT_NV12);
        bool direct_p010 = (F->format == AV_PIX_FMT_P010LE);
        bool direct_444p16 = (F->format == AV_PIX_FMT_YUV444P16LE);

        if (direct_420p10 || direct_p010)
            bit_depth = 10;
        if (direct_p010)
            lsb_shift = 6;
        if (direct_444p16)
            bit_depth = 16;

        if (!direct_420p8 && !direct_420p10 && !direct_nv12 && !direct_p010 && !direct_444p16) {
            if (!UnpackSws || !UnpackFrame || !UnpackFrame->data[0] ||
                UnpackW != Width || UnpackH != Height || UnpackFmt != F->format ||
                UnpackCs != unpack_cs || UnpackRange != unpack_range) {
                sws_freeContext(UnpackSws);
                av_frame_free(&UnpackFrame);
                UnpackSws = nullptr;
                UnpackW = UnpackH = UnpackFmt = UnpackCs = UnpackRange = 0;
                UnpackSws = sws_getContext(Width, Height, static_cast<AVPixelFormat>(F->format),
                                           Width, Height, AV_PIX_FMT_YUV444P16LE,
                                           SWS_BILINEAR, nullptr, nullptr, nullptr);
                if (!UnpackSws)
                    throw BestSourceException("HDR unpack sws_getContext failed");
                const int *coeffs = sws_getCoefficients(unpack_cs);
                const int src_range = IsFullRange(F) ? 1 : 0;
                sws_setColorspaceDetails(UnpackSws, coeffs, src_range, coeffs, unpack_range,
                                         0, 1 << 16, 1 << 16);
                UnpackFrame = av_frame_alloc();
                if (!UnpackFrame)
                    throw BestSourceException("av_frame_alloc failed");
                UnpackFrame->format = AV_PIX_FMT_YUV444P16LE;
                UnpackFrame->width = Width;
                UnpackFrame->height = Height;
                if (av_frame_get_buffer(UnpackFrame, 32) < 0) {
                    av_frame_free(&UnpackFrame);
                    throw BestSourceException("av_frame_get_buffer failed");
                }
                UnpackW = Width;
                UnpackH = Height;
                UnpackFmt = F->format;
                UnpackCs = unpack_cs;
                UnpackRange = unpack_range;
            }
            if (sws_scale(UnpackSws, F->data, F->linesize, 0, Height, UnpackFrame->data, UnpackFrame->linesize) != Height)
                throw BestSourceException("HDR unpack sws_scale failed");
            Src = UnpackFrame;
            direct_444p16 = true;
            bit_depth = 16;
            lsb_shift = 0;
        }

        const float max_code = static_cast<float>((1u << bit_depth) - 1u);
        const float y_off = full_range ? 0.0f : (static_cast<float>(16u << (bit_depth - 8)) / max_code);
        const float y_scale = full_range ? 1.0f : (max_code / static_cast<float>(219u << (bit_depth - 8)));
        const float uv_off = static_cast<float>(128u << (bit_depth - 8)) / max_code;
        const float uv_scale = full_range ? 1.0f : (max_code / static_cast<float>(224u << (bit_depth - 8)));
        const bool is_hlg = (!is_dovi5 && eff_trc == AVCOL_TRC_ARIB_STD_B67);
        const bool use_2020_cs = is_dovi5 || Props.colorspace == AVCOL_SPC_BT2020_NCL ||
                                 Props.colorspace == AVCOL_SPC_BT2020_CL || Props.primaries == AVCOL_PRI_BT2020;
        const bool use_2020_pri = use_2020_cs;

        // YCbCr coefficients (Kr, Kb) and Kg = 1 - Kr - Kb
        float kr = 0.2126f, kb = 0.0722f;
        if (Props.colorspace == AVCOL_SPC_BT470BG || Props.colorspace == AVCOL_SPC_SMPTE170M) {
            kr = 0.299f;
            kb = 0.114f;
        } else if (use_2020_cs) {
            kr = 0.2627f;
            kb = 0.0593f;
        }
        const float kg = 1.0f - kr - kb;
        const float cr_to_r = 2.0f * (1.0f - kr);
        const float cb_to_b = 2.0f * (1.0f - kb);
        const float cr_to_g = -2.0f * kr * (1.0f - kr) / kg;
        const float cb_to_g = -2.0f * kb * (1.0f - kb) / kg;

        const float inv_max_code = 1.0f / max_code;
        const float inv_peak = 1.0f / LutPeakNits;

        const HdrLutParams Params{
            Src,      Dst,     Stride,      Width,      lsb_shift, is_dovi5, is_hlg,
            use_2020_pri, inv_max_code, y_off,      y_scale,   uv_off,    uv_scale,
            kr,       kg,      kb,          cr_to_r,    cb_to_b,   cr_to_g,   cb_to_g,
            inv_peak,
        };
        if (direct_420p8)
            RunConvertHdrLutRows<HdrSrcFormat::Yuv420P8>(Params, Height);
        else if (direct_nv12)
            RunConvertHdrLutRows<HdrSrcFormat::Nv12>(Params, Height);
        else if (direct_420p10)
            RunConvertHdrLutRows<HdrSrcFormat::Yuv420P10>(Params, Height);
        else if (direct_444p16)
            RunConvertHdrLutRows<HdrSrcFormat::Yuv444P16>(Params, Height);
        else
            RunConvertHdrLutRows<HdrSrcFormat::P010>(Params, Height);
    }

public:
    static bool VerifyScalarParityForTest(const AVFrame *F, int Width, int Height) {
        std::vector<uint8_t> out_pool(static_cast<size_t>(Width) * Height * 4, 0);
        std::vector<uint8_t> out_scalar(static_cast<size_t>(Width) * Height * 4, 0);
        RgbaConverter conv;
        conv.ConvertWithOptions(F, nullptr, Width, Height, out_pool.data(), Width * 4, true);

        const bs_frame_props Props = PopulateFrameProps(F, nullptr, nullptr);
        const bool is_dovi5 = (Props.colorspace == AVCOL_SPC_IPT_C2);
        const int eff_trc = is_dovi5 ? AVCOL_TRC_SMPTE2084 : Props.transfer;
        const float peak_nits =
            static_cast<float>(std::max(Props.mastering_max_nits, static_cast<double>(Props.max_cll)));
        conv.EnsureToneMapLuts(eff_trc, peak_nits);
        const bool full_range = is_dovi5 || IsFullRange(F);
        int bit_depth = 8;
        int lsb_shift = 0;
        const bool direct_420p8 = (F->format == AV_PIX_FMT_YUV420P || F->format == AV_PIX_FMT_YUVJ420P);
        const bool direct_420p10 = (F->format == AV_PIX_FMT_YUV420P10LE);
        const bool direct_nv12 = (F->format == AV_PIX_FMT_NV12);
        const bool direct_p010 = (F->format == AV_PIX_FMT_P010LE);
        const bool direct_444p16 = (F->format == AV_PIX_FMT_YUV444P16LE);
        if (direct_420p10 || direct_p010)
            bit_depth = 10;
        if (direct_p010)
            lsb_shift = 6;
        if (direct_444p16)
            bit_depth = 16;
        const float max_code = static_cast<float>((1u << bit_depth) - 1u);
        const float y_off = full_range ? 0.0f : (static_cast<float>(16u << (bit_depth - 8)) / max_code);
        const float y_scale = full_range ? 1.0f : (max_code / static_cast<float>(219u << (bit_depth - 8)));
        const float uv_off = static_cast<float>(128u << (bit_depth - 8)) / max_code;
        const float uv_scale = full_range ? 1.0f : (max_code / static_cast<float>(224u << (bit_depth - 8)));
        const bool is_hlg = (!is_dovi5 && eff_trc == AVCOL_TRC_ARIB_STD_B67);
        const bool use_2020_cs = is_dovi5 || Props.colorspace == AVCOL_SPC_BT2020_NCL ||
                                 Props.colorspace == AVCOL_SPC_BT2020_CL || Props.primaries == AVCOL_PRI_BT2020;
        float kr = 0.2126f, kb = 0.0722f;
        if (Props.colorspace == AVCOL_SPC_BT470BG || Props.colorspace == AVCOL_SPC_SMPTE170M) {
            kr = 0.299f;
            kb = 0.114f;
        } else if (use_2020_cs) {
            kr = 0.2627f;
            kb = 0.0593f;
        }
        const float kg = 1.0f - kr - kb;
        const HdrLutParams Params{
            F,
            out_scalar.data(),
            Width * 4,
            Width,
            lsb_shift,
            is_dovi5,
            is_hlg,
            use_2020_cs,
            1.0f / max_code,
            y_off,
            y_scale,
            uv_off,
            uv_scale,
            kr,
            kg,
            kb,
            2.0f * (1.0f - kr),
            2.0f * (1.0f - kb),
            -2.0f * kr * (1.0f - kr) / kg,
            -2.0f * kb * (1.0f - kb) / kg,
            1.0f / conv.LutPeakNits,
        };
        if (direct_420p8)
            conv.ConvertHdrLutRowsScalar<HdrSrcFormat::Yuv420P8>(Params, 0, Height);
        else if (direct_nv12)
            conv.ConvertHdrLutRowsScalar<HdrSrcFormat::Nv12>(Params, 0, Height);
        else if (direct_420p10)
            conv.ConvertHdrLutRowsScalar<HdrSrcFormat::Yuv420P10>(Params, 0, Height);
        else if (direct_444p16)
            conv.ConvertHdrLutRowsScalar<HdrSrcFormat::Yuv444P16>(Params, 0, Height);
        else
            conv.ConvertHdrLutRowsScalar<HdrSrcFormat::P010>(Params, 0, Height);
        for (size_t i = 0; i < out_pool.size(); ++i) {
            if (std::abs(static_cast<int>(out_pool[i]) - static_cast<int>(out_scalar[i])) > 1)
                return false;
        }
        return true;
    }

    RgbaConverter() = default;
    RgbaConverter(const RgbaConverter &) = delete;
    RgbaConverter &operator=(const RgbaConverter &) = delete;
    ~RgbaConverter() {
        sws_freeContext(Sws);
        sws_freeContext(UnpackSws);
        av_frame_free(&UnpackFrame);
    }

    static bool IsHdrOrDovi5(const AVFrame *F, const bs_frame_props *Meta) noexcept {
        const bs_frame_props Props = PopulateFrameProps(F, Meta, nullptr);
        return Props.colorspace == AVCOL_SPC_IPT_C2 ||
               Props.transfer == AVCOL_TRC_SMPTE2084 ||
               Props.transfer == AVCOL_TRC_ARIB_STD_B67;
    }

    void ConvertWithOptions(const AVFrame *F, const bs_frame_props *Meta, int Width, int Height,
                            uint8_t *Dst, ptrdiff_t Stride, bool ToneMapHdr) {
        if (!F || !Dst || !ValidRgbaLayout(Width, Height, Stride))
            throw BestSourceException("invalid RGBA output dimensions or stride");
        if (ToneMapHdr && IsHdrOrDovi5(F, Meta)) {
            ConvertHdrLut(F, Meta, Width, Height, Dst, Stride);
            return;
        }
        Convert(F, Meta, Width, Height, Dst, Stride);
    }

    static void ConvertSdr10BitDirect(const AVFrame *F, int Width, int Height, int NewCs, int NewRange,
                                      uint8_t *Dst, ptrdiff_t Stride) noexcept {
        const bool is_p010 = (F->format == AV_PIX_FMT_P010LE);
        const int shift = is_p010 ? 6 : 0;
        const int *tbl = sws_getCoefficients(NewCs);
        int coeff[4] = {tbl[0], tbl[1], -tbl[2], -tbl[3]};
        int scale_10;
        int offset_10;
        if (NewRange != 0) {
            for (int k = 0; k < 4; ++k) {
                const int64_t c_full = (static_cast<int64_t>(coeff[k]) * 224) / 255;
                coeff[k] = static_cast<int>((c_full * 1020 + 511) / 1023);
            }
            scale_10 = (65536 * 1020 + 511) / 1023;
            offset_10 = 0;
        } else {
            scale_10 = (65536 * 255) / 219;
            offset_10 = 64;
        }

        const int chroma_h = (Height + 1) / 2;
        const int last_row = std::max(0, chroma_h - 1);
        for (int py = 0; py < Height; ++py) {
            const auto *y_row = reinterpret_cast<const uint16_t *>(
                F->data[0] + static_cast<ptrdiff_t>(py) * F->linesize[0]);
            const int r0 = (py <= 0) ? 0 : std::min(last_row, (py - 1) / 2);
            const int r1 = (py <= 0) ? 0 : std::min(last_row, r0 + 1);
            const int weight = ((py & 1) != 0) ? 1 : 3;
            const int w0 = 4 - weight;
            uint8_t *dst_row = Dst + static_cast<ptrdiff_t>(py) * Stride;

            if (is_p010) {
                const auto *uv_r0 = reinterpret_cast<const uint16_t *>(
                    F->data[1] + static_cast<ptrdiff_t>(r0) * F->linesize[1]);
                const auto *uv_r1 = reinterpret_cast<const uint16_t *>(
                    F->data[1] + static_cast<ptrdiff_t>(r1) * F->linesize[1]);
                for (int px = 0; px < Width; ++px) {
                    const int cx2 = (px >> 1) * 2;
                    const int au = static_cast<int>(uv_r0[cx2] >> shift);
                    const int av = static_cast<int>(uv_r0[cx2 + 1] >> shift);
                    const int bu = static_cast<int>(uv_r1[cx2] >> shift);
                    const int bv = static_cast<int>(uv_r1[cx2 + 1] >> shift);
                    const int u10 = std::clamp((au * w0 + bu * weight + 2) >> 2, 0, 1023) - 512;
                    const int v10 = std::clamp((av * w0 + bv * weight + 2) >> 2, 0, 1023) - 512;
                    const int y_val = std::clamp(static_cast<int>(y_row[px] >> shift), 0, 1023);
                    const int64_t y_term = static_cast<int64_t>(y_val - offset_10) * scale_10;
                    const int r = static_cast<int>(
                        (y_term + static_cast<int64_t>(v10) * coeff[0] + 131072) >> 18);
                    const int g = static_cast<int>(
                        (y_term + static_cast<int64_t>(u10) * coeff[2] +
                         static_cast<int64_t>(v10) * coeff[3] + 131072) >>
                        18);
                    const int b = static_cast<int>(
                        (y_term + static_cast<int64_t>(u10) * coeff[1] + 131072) >> 18);
                    dst_row[px * 4 + 0] = static_cast<uint8_t>(std::clamp(r, 0, 255));
                    dst_row[px * 4 + 1] = static_cast<uint8_t>(std::clamp(g, 0, 255));
                    dst_row[px * 4 + 2] = static_cast<uint8_t>(std::clamp(b, 0, 255));
                    dst_row[px * 4 + 3] = 255;
                }
            } else {
                const auto *u_r0 = reinterpret_cast<const uint16_t *>(
                    F->data[1] + static_cast<ptrdiff_t>(r0) * F->linesize[1]);
                const auto *u_r1 = reinterpret_cast<const uint16_t *>(
                    F->data[1] + static_cast<ptrdiff_t>(r1) * F->linesize[1]);
                const auto *v_r0 = reinterpret_cast<const uint16_t *>(
                    F->data[2] + static_cast<ptrdiff_t>(r0) * F->linesize[2]);
                const auto *v_r1 = reinterpret_cast<const uint16_t *>(
                    F->data[2] + static_cast<ptrdiff_t>(r1) * F->linesize[2]);
                for (int px = 0; px < Width; ++px) {
                    const int cx = px >> 1;
                    const int au = static_cast<int>(u_r0[cx]);
                    const int bu = static_cast<int>(u_r1[cx]);
                    const int av = static_cast<int>(v_r0[cx]);
                    const int bv = static_cast<int>(v_r1[cx]);
                    const int u10 = std::clamp((au * w0 + bu * weight + 2) >> 2, 0, 1023) - 512;
                    const int v10 = std::clamp((av * w0 + bv * weight + 2) >> 2, 0, 1023) - 512;
                    const int y_val = std::clamp(static_cast<int>(y_row[px]), 0, 1023);
                    const int64_t y_term = static_cast<int64_t>(y_val - offset_10) * scale_10;
                    const int r = static_cast<int>(
                        (y_term + static_cast<int64_t>(v10) * coeff[0] + 131072) >> 18);
                    const int g = static_cast<int>(
                        (y_term + static_cast<int64_t>(u10) * coeff[2] +
                         static_cast<int64_t>(v10) * coeff[3] + 131072) >>
                        18);
                    const int b = static_cast<int>(
                        (y_term + static_cast<int64_t>(u10) * coeff[1] + 131072) >> 18);
                    dst_row[px * 4 + 0] = static_cast<uint8_t>(std::clamp(r, 0, 255));
                    dst_row[px * 4 + 1] = static_cast<uint8_t>(std::clamp(g, 0, 255));
                    dst_row[px * 4 + 2] = static_cast<uint8_t>(std::clamp(b, 0, 255));
                    dst_row[px * 4 + 3] = 255;
                }
            }
        }
    }

    void Convert(const AVFrame *F, const bs_frame_props *Meta, int Width, int Height, uint8_t *Dst,
                 ptrdiff_t Stride) {
        if (!F || !Dst || !ValidRgbaLayout(Width, Height, Stride))
            throw BestSourceException("invalid RGBA output dimensions or stride");
        const int effective_cs = PopulateFrameProps(F, Meta, nullptr).colorspace;
        int NewCs = bs_rust_sws_colorspace(effective_cs, F->height);
        int NewRange = IsFullRange(F) ? 1 : 0;
        if (Width == F->width && Height == F->height && F->data[0] && F->data[1] &&
            F->linesize[0] > 0 && F->linesize[1] > 0 &&
            (F->format == AV_PIX_FMT_P010LE ||
             (F->format == AV_PIX_FMT_YUV420P10LE && F->data[2] && F->linesize[2] > 0))) {
            ConvertSdr10BitDirect(F, Width, Height, NewCs, NewRange, Dst, Stride);
            return;
        }
        if (!Sws || W != Width || H != Height || Fmt != F->format || Cs != NewCs || Range != NewRange) {
            sws_freeContext(Sws);
            Sws = sws_getContext(Width, Height, static_cast<AVPixelFormat>(F->format), Width, Height, AV_PIX_FMT_RGBA,
                                 SWS_BILINEAR, nullptr, nullptr, nullptr);
            if (!Sws)
                throw BestSourceException("sws_getContext failed");
            sws_setColorspaceDetails(Sws, sws_getCoefficients(NewCs), NewRange, sws_getCoefficients(SWS_CS_DEFAULT), 1,
                                     0, 1 << 16, 1 << 16);
            W = Width;
            H = Height;
            Fmt = F->format;
            Cs = NewCs;
            Range = NewRange;
        }
        uint8_t *D[4] = {Dst, nullptr, nullptr, nullptr};
        int DS[4] = {static_cast<int>(Stride), 0, 0, 0};
        if (sws_scale(Sws, F->data, F->linesize, 0, Height, D, DS) != Height)
            throw BestSourceException("sws_scale failed");
    }
};

struct PartialIndexData {
    std::mutex Mu;
    std::vector<int64_t> Pts;
    std::vector<int64_t> Keyframes;
    bool StrictlyIncreasing = true;
};

static bool IsPtsStrictlyIncreasing(const std::vector<int64_t> &pts) noexcept {
    if (pts.empty() || pts[0] == AV_NOPTS_VALUE)
        return false;
    for (size_t i = 1; i < pts.size(); ++i) {
        if (pts[i] == AV_NOPTS_VALUE || pts[i] <= pts[i - 1])
            return false;
    }
    return true;
}

struct CpuReadbackBlock {
    uint8_t *Ptr = nullptr;
    size_t Capacity = 0;
};

struct CpuReadbackPool {
    static constexpr size_t kMaxBlocks = 16;
    static constexpr size_t kMaxTotalBytes = 512u * 1024u * 1024u;
    std::mutex Mu;
    std::vector<CpuReadbackBlock> Free;
    size_t TotalBytes = 0;

    static CpuReadbackPool &Instance() noexcept {
        // Intentionally heap-allocated so cached readback buffers never run atexit
        // destructors under the Windows loader lock.
        static auto *Pool = new CpuReadbackPool();
        return *Pool;
    }

    uint8_t *Acquire(size_t Need, size_t *OutCap) noexcept {
        if (Need == 0 || !OutCap)
            return nullptr;
        {
            std::lock_guard<std::mutex> Lock(Mu);
            for (size_t i = Free.size(); i > 0; --i) {
                const size_t idx = i - 1;
                const CpuReadbackBlock B = Free[idx];
                if (B.Capacity >= Need && B.Capacity <= Need * 2) {
                    Free.erase(Free.begin() + static_cast<ptrdiff_t>(idx));
                    TotalBytes -= B.Capacity;
                    *OutCap = B.Capacity;
                    return B.Ptr;
                }
            }
        }
        auto *Ptr = static_cast<uint8_t *>(av_malloc(Need));
        if (!Ptr)
            return nullptr;
        *OutCap = Need;
        return Ptr;
    }

    void Release(uint8_t *Ptr, size_t Cap) noexcept {
        if (!Ptr)
            return;
        try {
            std::lock_guard<std::mutex> Lock(Mu);
            if (Free.size() < kMaxBlocks && TotalBytes + Cap <= kMaxTotalBytes) {
                Free.push_back(CpuReadbackBlock{Ptr, Cap});
                TotalBytes += Cap;
                return;
            }
        } catch (...) {
        }
        av_free(Ptr);
    }

    size_t CachedCount() noexcept {
        std::lock_guard<std::mutex> Lock(Mu);
        return Free.size();
    }
};

struct PooledCpuLease {
    size_t Capacity = 0;
};

void FreePooledCpuLease(void *Opaque, uint8_t *Data) noexcept {
    auto *Lease = static_cast<PooledCpuLease *>(Opaque);
    const size_t Cap = Lease ? Lease->Capacity : 0;
    delete Lease;
    if (Cap > 0)
        CpuReadbackPool::Instance().Release(Data, Cap);
    else
        av_free(Data);
}

bool AllocPooledReadbackFrame(AVFrame *Dst, AVPixelFormat SwFmt, int W, int H, size_t Bpp) noexcept {
    if (!Dst || W <= 0 || H <= 0 || Bpp == 0 || (W & 1) || (H & 1))
        return false;
    const size_t RowBytes = static_cast<size_t>(W) * Bpp;
    if (RowBytes > static_cast<size_t>(INT_MAX))
        return false;
    const size_t UvRows = static_cast<size_t>((H + 1) / 2);
    if (static_cast<size_t>(H) > SIZE_MAX / RowBytes || UvRows > SIZE_MAX / RowBytes)
        return false;
    const size_t YBytes = static_cast<size_t>(H) * RowBytes;
    const size_t UvBytes = UvRows * RowBytes;
    if (YBytes > SIZE_MAX - UvBytes)
        return false;
    const size_t TotalBytes = YBytes + UvBytes;
    const size_t AllocNeed = TotalBytes + AV_INPUT_BUFFER_PADDING_SIZE;
    if (AllocNeed < TotalBytes)
        return false;

    size_t Cap = 0;
    uint8_t *Buf = CpuReadbackPool::Instance().Acquire(AllocNeed, &Cap);
    if (!Buf)
        return false;
    auto *Lease = new (std::nothrow) PooledCpuLease{Cap};
    if (!Lease) {
        CpuReadbackPool::Instance().Release(Buf, Cap);
        return false;
    }
    AVBufferRef *Ref = av_buffer_create(Buf, TotalBytes, &FreePooledCpuLease, Lease, 0);
    if (!Ref) {
        delete Lease;
        CpuReadbackPool::Instance().Release(Buf, Cap);
        return false;
    }
    av_frame_unref(Dst);
    Dst->format = SwFmt;
    Dst->width = W;
    Dst->height = H;
    Dst->data[0] = Buf;
    Dst->data[1] = Buf + YBytes;
    Dst->linesize[0] = static_cast<int>(RowBytes);
    Dst->linesize[1] = static_cast<int>(RowBytes);
    Dst->buf[0] = Ref;
    Dst->extended_data = Dst->data;
    return true;
}

// Persistent D3D11 staging texture for low-stall NV12/P010 readbacks.
class D3D11StagingReadback {
    template <class T> using ComPtr = Microsoft::WRL::ComPtr<T>;
    static constexpr size_t kSlots = 1;
    ComPtr<ID3D11Texture2D> Staging[kSlots];
    ID3D11Device *OwnerDevice = nullptr;
    UINT Width[kSlots]{};
    UINT Height[kSlots]{};
    DXGI_FORMAT Format[kSlots]{};
    size_t NextSlot = 0;

    struct LockGuard {
        const AVD3D11VADeviceContext *Ctx;
        explicit LockGuard(const AVD3D11VADeviceContext *C) : Ctx(C) {
            if (Ctx && Ctx->lock)
                Ctx->lock(Ctx->lock_ctx);
        }
        ~LockGuard() {
            if (Ctx && Ctx->unlock)
                Ctx->unlock(Ctx->lock_ctx);
        }
    };

    struct ScopedStagingUnmap {
        const AVD3D11VADeviceContext *D3D11;
        ID3D11Resource *Res;
        bool Active = false;
        ~ScopedStagingUnmap() {
            if (Active && D3D11 && D3D11->device_context && Res) {
                LockGuard Lock(D3D11);
                D3D11->device_context->Unmap(Res, 0);
            }
        }
    };

public:
    void Reset() {
        for (size_t i = 0; i < kSlots; ++i) {
            Staging[i].Reset();
            Width[i] = 0;
            Height[i] = 0;
            Format[i] = DXGI_FORMAT_UNKNOWN;
        }
        OwnerDevice = nullptr;
        NextSlot = 0;
    }

    int Transfer(AVBufferRef *Device, AVFrame *Dst, const AVFrame *HWFrame) noexcept {
        if (!Device || !Device->data || !Dst || !HWFrame || HWFrame->format != AV_PIX_FMT_D3D11 ||
            !HWFrame->data[0] || HWFrame->width <= 0 || HWFrame->height <= 0)
            return av_hwframe_transfer_data(Dst, HWFrame, 0);
        const auto *DevCtx = reinterpret_cast<const AVHWDeviceContext *>(Device->data);
        const auto *D3D11 = static_cast<const AVD3D11VADeviceContext *>(DevCtx->hwctx);
        if (!D3D11 || !D3D11->device || !D3D11->device_context)
            return av_hwframe_transfer_data(Dst, HWFrame, 0);
        auto *SrcTex = reinterpret_cast<ID3D11Texture2D *>(HWFrame->data[0]);
        const UINT Subresource = static_cast<UINT>(reinterpret_cast<uintptr_t>(HWFrame->data[1]));
        D3D11_TEXTURE2D_DESC SrcDesc{};
        SrcTex->GetDesc(&SrcDesc);
        AVPixelFormat SwFmt = AV_PIX_FMT_NONE;
        size_t Bpp = 1;
        if (SrcDesc.Format == DXGI_FORMAT_NV12) {
            SwFmt = AV_PIX_FMT_NV12;
            Bpp = 1;
        } else if (SrcDesc.Format == DXGI_FORMAT_P010) {
            SwFmt = AV_PIX_FMT_P010LE;
            Bpp = 2;
        } else {
            return av_hwframe_transfer_data(Dst, HWFrame, 0);
        }
        if (static_cast<UINT>(HWFrame->width) > SrcDesc.Width ||
            static_cast<UINT>(HWFrame->height) > SrcDesc.Height)
            return av_hwframe_transfer_data(Dst, HWFrame, 0);

        // Allocate/recycle destination CPU frame buffers outside D3D11->lock.
        if (!AllocPooledReadbackFrame(Dst, SwFmt, HWFrame->width, HWFrame->height, Bpp)) {
            av_frame_unref(Dst);
            Dst->format = SwFmt;
            Dst->width = HWFrame->width;
            Dst->height = HWFrame->height;
            if (av_frame_get_buffer(Dst, 0) < 0)
                return AVERROR(ENOMEM);
        }

        const size_t Slot = NextSlot;
        NextSlot = (NextSlot + 1) % kSlots;
        D3D11_MAPPED_SUBRESOURCE Mapped{};
        bool NeedFallback = false;
        int ErrCode = 0;
        {
            LockGuard Lock(D3D11);
            if (OwnerDevice != D3D11->device) {
                Reset();
                OwnerDevice = D3D11->device;
            }
            if (!Staging[Slot] || Width[Slot] != SrcDesc.Width || Height[Slot] != SrcDesc.Height ||
                Format[Slot] != SrcDesc.Format) {
                Staging[Slot].Reset();
                D3D11_TEXTURE2D_DESC StageDesc{};
                StageDesc.Width = SrcDesc.Width;
                StageDesc.Height = SrcDesc.Height;
                StageDesc.MipLevels = 1;
                StageDesc.ArraySize = 1;
                StageDesc.Format = SrcDesc.Format;
                StageDesc.SampleDesc.Count = 1;
                StageDesc.Usage = D3D11_USAGE_STAGING;
                StageDesc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
                if (FAILED(D3D11->device->CreateTexture2D(&StageDesc, nullptr, &Staging[Slot]))) {
                    Reset();
                    if (D3D11->device->GetDeviceRemovedReason() != S_OK)
                        ErrCode = AVERROR(ENODEV);
                    else
                        NeedFallback = true;
                } else {
                    Width[Slot] = SrcDesc.Width;
                    Height[Slot] = SrcDesc.Height;
                    Format[Slot] = SrcDesc.Format;
                }
            }
            if (ErrCode == 0 && !NeedFallback) {
                // Copy the full subresource (passing nullptr lets the GPU copy engine use a
                // direct DMA transfer instead of a sub-rect 2D blit on padded decoder surfaces).
                D3D11->device_context->CopySubresourceRegion(Staging[Slot].Get(), 0, 0, 0, 0, SrcTex,
                                                             Subresource, nullptr);
                const HRESULT Hr =
                    D3D11->device_context->Map(Staging[Slot].Get(), 0, D3D11_MAP_READ, 0, &Mapped);
                if (FAILED(Hr)) {
                    const bool Removed = (D3D11->device->GetDeviceRemovedReason() != S_OK);
                    Reset();
                    ErrCode = Removed ? AVERROR(ENODEV) : AVERROR(EIO);
                }
            }
        }

        if (NeedFallback) {
            av_frame_unref(Dst);
            return av_hwframe_transfer_data(Dst, HWFrame, 0);
        }
        if (ErrCode != 0) {
            av_frame_unref(Dst);
            return ErrCode;
        }

        ScopedStagingUnmap UnmapGuard{D3D11, Staging[Slot].Get(), true};
        const auto *SrcBase = static_cast<const uint8_t *>(Mapped.pData);
        const size_t RowBytes = static_cast<size_t>(HWFrame->width) * Bpp;
        const size_t SrcPitch = static_cast<size_t>(Mapped.RowPitch);
        if (!SrcBase || Mapped.RowPitch == 0 || SrcPitch < RowBytes || Dst->linesize[0] < 0 ||
            static_cast<size_t>(Dst->linesize[0]) < RowBytes || Dst->linesize[1] < 0 ||
            static_cast<size_t>(Dst->linesize[1]) < RowBytes) {
            av_frame_unref(Dst);
            return AVERROR(EIO);
        }
        if (Dst->linesize[0] > 0 && static_cast<size_t>(Dst->linesize[0]) == SrcPitch && RowBytes == SrcPitch) {
            std::memcpy(Dst->data[0], SrcBase, static_cast<size_t>(HWFrame->height) * RowBytes);
        } else {
            for (int y = 0; y < HWFrame->height; ++y)
                std::memcpy(Dst->data[0] + static_cast<size_t>(y) * Dst->linesize[0],
                            SrcBase + static_cast<size_t>(y) * SrcPitch, RowBytes);
        }
        const auto *SrcUv = SrcBase + static_cast<size_t>(SrcDesc.Height) * SrcPitch;
        const int UvHeight = (HWFrame->height + 1) / 2;
        if (Dst->linesize[1] > 0 && static_cast<size_t>(Dst->linesize[1]) == SrcPitch && RowBytes == SrcPitch) {
            std::memcpy(Dst->data[1], SrcUv, static_cast<size_t>(UvHeight) * RowBytes);
        } else {
            for (int y = 0; y < UvHeight; ++y)
                std::memcpy(Dst->data[1] + static_cast<size_t>(y) * Dst->linesize[1],
                            SrcUv + static_cast<size_t>(y) * SrcPitch, RowBytes);
        }
        return 0;
    }
};

std::mutex g_shared_d3d11_mu;
AVBufferRef *g_shared_d3d11 = nullptr;
IDXGIAdapter3 *g_shared_adapter3 = nullptr;
bool g_shared_luid_valid = false;
int32_t g_shared_luid_high = 0;
uint32_t g_shared_luid_low = 0;

struct StagingPool {
    std::mutex Mu;
    std::vector<D3D11StagingReadback *> Free;
};

StagingPool &GetStagingPool() noexcept {
    // Intentionally heap-allocated so COM staging textures never run atexit destructors under the
    // Windows loader lock during process shutdown.
    static auto *Pool = new StagingPool();
    return *Pool;
}

struct ScopedPooledStaging {
    D3D11StagingReadback *Ptr = nullptr;
    ScopedPooledStaging() noexcept {
        try {
            auto &Pool = GetStagingPool();
            std::lock_guard<std::mutex> Lock(Pool.Mu);
            if (!Pool.Free.empty()) {
                Ptr = Pool.Free.back();
                Pool.Free.pop_back();
                return;
            }
        } catch (...) {
        }
        Ptr = new (std::nothrow) D3D11StagingReadback();
    }
    ~ScopedPooledStaging() {
        if (!Ptr)
            return;
        try {
            auto &Pool = GetStagingPool();
            std::lock_guard<std::mutex> Lock(Pool.Mu);
            if (Pool.Free.size() < 4) {
                Pool.Free.push_back(Ptr);
                return;
            }
        } catch (...) {
        }
        delete Ptr;
    }
};

bool IsD3D11DeviceHealthy(const AVBufferRef *Device) noexcept {
    if (!Device || !Device->data)
        return false;
    const auto *Context = reinterpret_cast<const AVHWDeviceContext *>(Device->data);
    const auto *D3D11 = Context ? static_cast<const AVD3D11VADeviceContext *>(Context->hwctx) : nullptr;
    return D3D11 && D3D11->device && SUCCEEDED(D3D11->device->GetDeviceRemovedReason());
}

void ResetSharedD3D11Locked() noexcept {
    if (g_shared_adapter3) {
        g_shared_adapter3->Release();
        g_shared_adapter3 = nullptr;
    }
    av_buffer_unref(&g_shared_d3d11);
    g_shared_luid_valid = false;
    g_shared_luid_high = 0;
    g_shared_luid_low = 0;
    std::vector<D3D11StagingReadback *> ToDelete;
    {
        auto &Pool = GetStagingPool();
        std::lock_guard<std::mutex> Lock(Pool.Mu);
        ToDelete.swap(Pool.Free);
    }
    for (D3D11StagingReadback *P : ToDelete)
        delete P;
}

void InvalidateSharedD3D11IfRemoved(const AVBufferRef *Device) noexcept {
    std::lock_guard<std::mutex> Lock(g_shared_d3d11_mu);
    if (!g_shared_d3d11)
        return;
    if (Device && Device->data != g_shared_d3d11->data && IsD3D11DeviceHealthy(g_shared_d3d11))
        return;
    if (!IsD3D11DeviceHealthy(g_shared_d3d11) || (Device && !IsD3D11DeviceHealthy(Device)))
        ResetSharedD3D11Locked();
}

bool HasSharedD3D11Device() noexcept {
    std::lock_guard<std::mutex> Lock(g_shared_d3d11_mu);
    if (g_shared_d3d11 && !IsD3D11DeviceHealthy(g_shared_d3d11))
        ResetSharedD3D11Locked();
    return g_shared_d3d11 != nullptr;
}

AVBufferRef *GetOrCreateSharedD3D11Device() noexcept {
    std::lock_guard<std::mutex> Lock(g_shared_d3d11_mu);
    if (g_shared_d3d11 && !IsD3D11DeviceHealthy(g_shared_d3d11))
        ResetSharedD3D11Locked();
    if (!g_shared_d3d11) {
        if (av_hwdevice_ctx_create(&g_shared_d3d11, AV_HWDEVICE_TYPE_D3D11VA, nullptr, nullptr, 0) < 0)
            return nullptr;
        const auto *Context = reinterpret_cast<const AVHWDeviceContext *>(g_shared_d3d11->data);
        const auto *D3D11 = Context ? static_cast<const AVD3D11VADeviceContext *>(Context->hwctx) : nullptr;
        if (D3D11 && D3D11->device) {
            Microsoft::WRL::ComPtr<IDXGIDevice> DxgiDevice;
            Microsoft::WRL::ComPtr<IDXGIAdapter> Adapter;
            if (SUCCEEDED(D3D11->device->QueryInterface(IID_PPV_ARGS(&DxgiDevice))) &&
                SUCCEEDED(DxgiDevice->GetAdapter(&Adapter))) {
                Microsoft::WRL::ComPtr<IDXGIAdapter3> Adapter3;
                if (SUCCEEDED(Adapter.As(&Adapter3)))
                    g_shared_adapter3 = Adapter3.Detach();
                DXGI_ADAPTER_DESC Desc{};
                if (SUCCEEDED(Adapter->GetDesc(&Desc))) {
                    g_shared_luid_high = static_cast<int32_t>(Desc.AdapterLuid.HighPart);
                    g_shared_luid_low = static_cast<uint32_t>(Desc.AdapterLuid.LowPart);
                    g_shared_luid_valid = true;
                }
            }
        }
    }
    return av_buffer_ref(g_shared_d3d11);
}

bool TryGetCachedSharedAdapter(const AVBufferRef *Device, Microsoft::WRL::ComPtr<IDXGIAdapter3> &AdapterOut,
                               int32_t &High, uint32_t &Low, bool &HasLuid) noexcept {
    std::lock_guard<std::mutex> Lock(g_shared_d3d11_mu);
    if (!g_shared_d3d11 || !Device || Device->data != g_shared_d3d11->data)
        return false;
    AdapterOut = g_shared_adapter3;
    High = g_shared_luid_high;
    Low = g_shared_luid_low;
    HasLuid = g_shared_luid_valid;
    return AdapterOut != nullptr || HasLuid;
}

thread_local AVBufferRef *g_d3d11_device = nullptr;
thread_local bool *g_decoder_reset = nullptr;
thread_local int64_t g_previous_playback_frame = -1;
thread_local D3D11StagingReadback *g_d3d11_staging = nullptr;
thread_local int64_t g_target_display_pts = AV_NOPTS_VALUE;
thread_local bool g_all_pts_strictly_increasing = false;
thread_local const bs_video *g_current_bs_video = nullptr;

struct ScopedDisplayDecoder {
    AVBufferRef *PreviousDevice = g_d3d11_device;
    bool *PreviousReset = g_decoder_reset;
    int64_t PreviousFrame = g_previous_playback_frame;
    D3D11StagingReadback *PreviousStaging = g_d3d11_staging;
    int64_t PreviousTargetPts = g_target_display_pts;
    bool PreviousAllPtsIncreasing = g_all_pts_strictly_increasing;
    const bs_video *PreviousVideo = g_current_bs_video;

    ScopedDisplayDecoder(AVBufferRef *Device, bool &Reset, int64_t PreviousPlaybackFrame = -1,
                         D3D11StagingReadback *Staging = nullptr,
                         int64_t TargetPts = AV_NOPTS_VALUE, bool AllPtsStrictlyIncreasing = false,
                         const bs_video *Video = nullptr) {
        g_d3d11_device = Device;
        g_decoder_reset = &Reset;
        g_previous_playback_frame = PreviousPlaybackFrame;
        g_d3d11_staging = Staging;
        g_target_display_pts = TargetPts;
        g_all_pts_strictly_increasing = AllPtsStrictlyIncreasing;
        g_current_bs_video = Video;
    }
    ~ScopedDisplayDecoder() {
        g_d3d11_device = PreviousDevice;
        g_decoder_reset = PreviousReset;
        g_previous_playback_frame = PreviousFrame;
        g_d3d11_staging = PreviousStaging;
        g_target_display_pts = PreviousTargetPts;
        g_all_pts_strictly_increasing = PreviousAllPtsIncreasing;
        g_current_bs_video = PreviousVideo;
    }
};

// Thin DXGI COM glue; peer slot tracking, polling interval, and budget math live in Rust (`d3d11.rs`).
class DisplayMemoryBudget {
    template <class T> using ComPtr = Microsoft::WRL::ComPtr<T>;
    ComPtr<IDXGIAdapter3> Adapter3;
    bs_display_budget *Rust = nullptr;

public:
    DisplayMemoryBudget() : Rust(bs_rust_display_budget_new()) {}
    DisplayMemoryBudget(const DisplayMemoryBudget &) = delete;
    DisplayMemoryBudget &operator=(const DisplayMemoryBudget &) = delete;
    DisplayMemoryBudget(DisplayMemoryBudget &&) = delete;
    DisplayMemoryBudget &operator=(DisplayMemoryBudget &&) = delete;
    ~DisplayMemoryBudget() {
        Adapter3.Reset();
        bs_rust_display_budget_free(Rust);
    }

    void Reset() {
        Adapter3.Reset();
        bs_rust_display_budget_reset(Rust);
    }

    void Open(const AVBufferRef *Device) {
        Reset();
        if (!Device || !Device->data)
            return;
        int32_t CachedHigh = 0;
        uint32_t CachedLow = 0;
        bool CachedHasLuid = false;
        if (TryGetCachedSharedAdapter(Device, Adapter3, CachedHigh, CachedLow, CachedHasLuid)) {
            if (CachedHasLuid)
                bs_rust_display_budget_set_luid(Rust, CachedHigh, CachedLow);
            return;
        }
        const auto *Context = reinterpret_cast<const AVHWDeviceContext *>(Device->data);
        const auto *D3D11 = static_cast<const AVD3D11VADeviceContext *>(Context->hwctx);
        if (!D3D11 || !D3D11->device)
            return;
        ComPtr<IDXGIDevice> DxgiDevice;
        ComPtr<IDXGIAdapter> Adapter;
        if (FAILED(D3D11->device->QueryInterface(IID_PPV_ARGS(&DxgiDevice))) ||
            FAILED(DxgiDevice->GetAdapter(&Adapter)))
            return;
        Adapter.As(&Adapter3);
        DXGI_ADAPTER_DESC Desc{};
        if (SUCCEEDED(Adapter->GetDesc(&Desc))) {
            bs_rust_display_budget_set_luid(Rust, static_cast<int32_t>(Desc.AdapterLuid.HighPart),
                                            static_cast<uint32_t>(Desc.AdapterLuid.LowPart));
        }
    }

    uint64_t Query(const AVFrame *Frame) {
        if (!Frame)
            return 0;
        if (bs_rust_display_budget_should_poll(Rust)) {
            DXGI_QUERY_VIDEO_MEMORY_INFO Memory{};
            const bool Ok = Adapter3 &&
                SUCCEEDED(Adapter3->QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &Memory));
            bs_rust_display_budget_record_poll(Rust, Ok ? 1 : 0, Memory.Budget, Memory.CurrentUsage);
        }
        return bs_rust_display_budget_query(Rust, Frame->width, Frame->height,
                                            Frame->format == AV_PIX_FMT_P010LE ? 1 : 0);
    }
};

thread_local PartialIndexData *g_partial_sink = nullptr;
thread_local bs_scene_frame_cb g_scene_cb = nullptr;
thread_local void *g_scene_user = nullptr;
thread_local uint32_t g_scene_frame_idx = 0;
thread_local bool g_abort_on_cache_miss = false;
thread_local bool g_video_cache_probe = false;
thread_local const AVFormatContext *g_stream_probe = nullptr;
thread_local bool g_stream_audio = false;
thread_local bool g_probe_all_streams = false;

struct QuickProbeMeta {
    bool Active = false;
    int64_t DurationUs = 0;
    std::vector<AVRational> AvgFrameRate;
    std::vector<AVRational> RFrameRate;
    std::vector<bs_frame_props> StreamVideoMeta;
    std::vector<int> StreamCodecId;
    bool HasIndexedFrameMeta = false;
    bs_frame_props IndexedFrameMeta{};
};
thread_local QuickProbeMeta g_quick_probe_meta;

struct ScopedQuickProbeMeta {
    QuickProbeMeta Prev = std::move(g_quick_probe_meta);
    ScopedQuickProbeMeta() {
        g_quick_probe_meta = {};
        g_quick_probe_meta.Active = true;
    }
    ~ScopedQuickProbeMeta() { g_quick_probe_meta = std::move(Prev); }
};

void CaptureQuickProbeMeta(const AVFormatContext *Format) {
    if (!g_quick_probe_meta.Active || !Format)
        return;
    g_quick_probe_meta.DurationUs = Format->duration;
    g_quick_probe_meta.AvgFrameRate.resize(Format->nb_streams);
    g_quick_probe_meta.RFrameRate.resize(Format->nb_streams);
    g_quick_probe_meta.StreamVideoMeta.resize(Format->nb_streams);
    g_quick_probe_meta.StreamCodecId.resize(Format->nb_streams, AV_CODEC_ID_NONE);
    for (unsigned i = 0; i < Format->nb_streams; ++i) {
        g_quick_probe_meta.AvgFrameRate[i] = Format->streams[i]->avg_frame_rate;
        g_quick_probe_meta.RFrameRate[i] = Format->streams[i]->r_frame_rate;
        g_quick_probe_meta.StreamVideoMeta[i] = ExtractStreamVideoMeta(Format->streams[i]);
        g_quick_probe_meta.StreamCodecId[i] =
            Format->streams[i]->codecpar ? Format->streams[i]->codecpar->codec_id : AV_CODEC_ID_NONE;
    }
}

struct ScopedAllStreamsProbe {
    bool Previous = g_probe_all_streams;
    ScopedAllStreamsProbe() noexcept { g_probe_all_streams = true; }
    ~ScopedAllStreamsProbe() { g_probe_all_streams = Previous; }
};

struct ScopedMpegtsProbeBump {
    AVFormatContext *Format = nullptr;
    int64_t PrevProbeSize = 0;
    int64_t PrevAnalyzeDur = 0;
    bool Bumped = false;

    ScopedMpegtsProbeBump(AVFormatContext *Fmt, bool Enable) noexcept : Format(Fmt) {
        if (Enable && Format && Format->iformat && Format->iformat->name &&
            !strcmp(Format->iformat->name, "mpegts")) {
            PrevProbeSize = Format->probesize;
            PrevAnalyzeDur = Format->max_analyze_duration;
            Format->probesize = std::max<int64_t>(Format->probesize, 64LL * 1024 * 1024);
            Format->max_analyze_duration =
                std::max<int64_t>(Format->max_analyze_duration, 60LL * 1000 * 1000);
            Bumped = true;
        }
    }

    ~ScopedMpegtsProbeBump() {
        if (Bumped && Format) {
            Format->probesize = PrevProbeSize;
            Format->max_analyze_duration = PrevAnalyzeDur;
        }
    }
};

static bool StreamLacksCodecParams(const AVStream *St) noexcept {
    const AVCodecParameters *Par = St ? St->codecpar : nullptr;
    if (!Par || Par->codec_id == AV_CODEC_ID_NONE)
        return true;
    if (Par->codec_type == AVMEDIA_TYPE_VIDEO) {
        return !(St->disposition & AV_DISPOSITION_ATTACHED_PIC) &&
               (Par->width <= 0 || Par->height <= 0 || St->time_base.den <= 0);
    }
    if (Par->codec_type == AVMEDIA_TYPE_AUDIO)
        return Par->sample_rate <= 0 || Par->ch_layout.nb_channels <= 0;
    return false;
}

static bool FormatNeedsMpegtsStreamProbe(const AVFormatContext *Format, bool VideoOnly,
                                         bool /*RequireAllAudioAndVideo*/) noexcept {
    if (!Format || !Format->iformat || !Format->iformat->name ||
        strcmp(Format->iformat->name, "mpegts") != 0)
        return false;
    if (Format->nb_streams == 0)
        return true;
    bool saw_video = false;
    bool saw_audio = false;
    for (unsigned i = 0; i < Format->nb_streams; ++i) {
        const AVStream *St = Format->streams[i];
        const AVCodecParameters *Par = St ? St->codecpar : nullptr;
        if (!Par)
            return true;
        if (Par->codec_type == AVMEDIA_TYPE_VIDEO &&
            !(St->disposition & AV_DISPOSITION_ATTACHED_PIC)) {
            saw_video = true;
            if (StreamLacksCodecParams(St))
                return true;
        } else if (Par->codec_type == AVMEDIA_TYPE_AUDIO) {
            saw_audio = true;
            if (!VideoOnly && StreamLacksCodecParams(St))
                return true;
        }
    }
    return !saw_video && !saw_audio;
}

struct ScopedAudioProbe {
    bool Previous = g_stream_audio;
    ScopedAudioProbe() { g_stream_audio = true; }
    ~ScopedAudioProbe() { g_stream_audio = Previous; }
};

struct ScopedVideoCacheProbe {
    bool Previous = g_video_cache_probe;
    ScopedVideoCacheProbe() { g_video_cache_probe = true; }
    ~ScopedVideoCacheProbe() { g_video_cache_probe = Previous; }
};

void BestSourceLog(void *Object, int Level, const char *Format, va_list Args) {
    // FFmpeg emits this warning on the format context, not an AVStream. Scope the
    // filter to our probe and use the reported stream index to identify attachments.
    constexpr char MissingParameters[] = "Could not find codec parameters for stream %d (";
    if (Level == AV_LOG_WARNING && g_stream_probe && Object == g_stream_probe && Format &&
        std::strncmp(Format, MissingParameters, sizeof(MissingParameters) - 1) == 0) {
        va_list Copy;
        va_copy(Copy, Args);
        const unsigned Stream = va_arg(Copy, unsigned);
        va_end(Copy);
        if (Stream < g_stream_probe->nb_streams) {
            const AVCodecParameters *Codec = g_stream_probe->streams[Stream]->codecpar;
            if (Codec && Codec->codec_type == AVMEDIA_TYPE_ATTACHMENT && Codec->codec_id == AV_CODEC_ID_NONE)
                return;
        }
    }
    av_log_default_callback(Object, Level, Format, Args);
}

struct ScopedPartialHook {
    PartialIndexData *Prev;
    explicit ScopedPartialHook(PartialIndexData *Sink) : Prev(g_partial_sink) { g_partial_sink = Sink; }
    ~ScopedPartialHook() { g_partial_sink = Prev; }
};

struct ScopedSceneHook {
    bs_scene_frame_cb PrevCb;
    void *PrevUser;
    uint32_t PrevIdx;
    ScopedSceneHook(bs_scene_frame_cb Cb, void *User)
        : PrevCb(g_scene_cb), PrevUser(g_scene_user), PrevIdx(g_scene_frame_idx) {
        g_scene_cb = Cb;
        g_scene_user = User;
        g_scene_frame_idx = 0;
    }
    ~ScopedSceneHook() {
        g_scene_cb = PrevCb;
        g_scene_user = PrevUser;
        g_scene_frame_idx = PrevIdx;
    }
};

struct ScopedCacheOnlyGuard {
    bool Prev;
    explicit ScopedCacheOnlyGuard(bool Enable) : Prev(g_abort_on_cache_miss) { g_abort_on_cache_miss = Enable; }
    ~ScopedCacheOnlyGuard() { g_abort_on_cache_miss = Prev; }
};

struct SequentialFileIo {
    FILE *File = nullptr;
    AVIOContext *Pb = nullptr;
    int64_t Size = -1;

    SequentialFileIo() = default;
    SequentialFileIo(const SequentialFileIo &) = delete;
    SequentialFileIo &operator=(const SequentialFileIo &) = delete;
    ~SequentialFileIo() {
        if (Pb) {
            av_freep(&Pb->buffer);
            avio_context_free(&Pb);
        }
        if (File)
            std::fclose(File);
    }

    static int ReadPacket(void *opaque, uint8_t *buf, int buf_size) {
        auto *self = static_cast<SequentialFileIo *>(opaque);
        if (!self || !self->File || buf_size <= 0)
            return AVERROR(EINVAL);
#ifdef _WIN32
        const size_t got = _fread_nolock(buf, 1, static_cast<size_t>(buf_size), self->File);
#else
        const size_t got = std::fread(buf, 1, static_cast<size_t>(buf_size), self->File);
#endif
        if (got > 0)
            return static_cast<int>(got);
        return std::ferror(self->File) ? AVERROR(errno ? errno : EIO) : AVERROR_EOF;
    }

    static int64_t Seek(void *opaque, int64_t offset, int whence) {
        auto *self = static_cast<SequentialFileIo *>(opaque);
        if (!self || !self->File)
            return AVERROR(EINVAL);
        if (whence == AVSEEK_SIZE)
            return self->Size >= 0 ? self->Size : AVERROR(ENOSYS);
        const int origin = whence & ~AVSEEK_FORCE;
#ifdef _WIN32
        if (_fseeki64(self->File, offset, origin) != 0)
            return AVERROR(errno ? errno : EIO);
        const int64_t pos = _ftelli64(self->File);
#else
        if (fseeko(self->File, offset, origin) != 0)
            return AVERROR(errno ? errno : EIO);
        const int64_t pos = static_cast<int64_t>(ftello(self->File));
#endif
        return pos >= 0 ? pos : AVERROR(errno ? errno : EIO);
    }

    bool TryOpenRegular(const char *path_utf8, int buffer_bytes) {
        std::error_code ec;
        const auto fs_path = CreateProbablyUTF8Path(path_utf8);
        if (!std::filesystem::is_regular_file(fs_path, ec))
            return false;
        const auto file_bytes = std::filesystem::file_size(fs_path, ec);
        if (!ec && file_bytes <= static_cast<uintmax_t>(INT64_MAX))
            Size = static_cast<int64_t>(file_bytes);
#ifdef _WIN32
        File = _wfopen(fs_path.c_str(), L"rbS");
#else
        File = std::fopen(path_utf8, "rb");
#endif
        if (!File)
            return false;
        // Bypass CRT 4 KiB buffering; AVIOContext manages the large sequential read buffer directly.
        std::setvbuf(File, nullptr, _IONBF, 0);
        auto *buf = static_cast<unsigned char *>(av_malloc(static_cast<size_t>(buffer_bytes)));
        if (!buf) {
            std::fclose(File);
            File = nullptr;
            return false;
        }
        Pb = avio_alloc_context(buf, buffer_bytes, 0, this, &ReadPacket, nullptr, &Seek);
        if (!Pb) {
            av_free(buf);
            std::fclose(File);
            File = nullptr;
            return false;
        }
        return true;
    }
};

} // namespace

namespace bs_shim_hooks {
AVBufferRef *D3D11Device() noexcept {
    return g_d3d11_device;
}

bool ConsumeDecoderReset() noexcept {
    if (!g_decoder_reset || !*g_decoder_reset)
        return false;
    *g_decoder_reset = false;
    return true;
}

bool IsSequentialDisplayFrame(int64_t N) noexcept {
    return bs_rust_is_sequential_display_frame(g_previous_playback_frame, N) != 0;
}

bool CanIdentifyAnchorByPts() noexcept;
bool IsAllPtsNonDecreasing() noexcept;
bool IsUniqueAnchorPts(int64_t FramePts) noexcept;
bool LookupD3D11AnchorHash(int64_t Pts, uint8_t *OutHash, size_t OutLen) noexcept;
bool ShouldSkipD3D11Readback(int64_t FramePts) noexcept;

int TransferD3D11Frame(AVFrame *Dst, const AVFrame *HWFrame) noexcept {
    if (g_d3d11_device) {
        if (g_d3d11_staging)
            return g_d3d11_staging->Transfer(g_d3d11_device, Dst, HWFrame);
        ScopedPooledStaging Pooled;
        if (Pooled.Ptr)
            return Pooled.Ptr->Transfer(g_d3d11_device, Dst, HWFrame);
    }
    return av_hwframe_transfer_data(Dst, HWFrame, 0);
}

uint64_t HashD3D11Readback(const AVFrame *F) {
    if (!F || !F->data[0] || !F->data[1])
        return 0;
    return bs_rust_hash_display_planes(F->data[0], F->linesize[0], F->data[1], F->linesize[1],
                                       F->width, F->height,
                                       F->format == AV_PIX_FMT_P010LE ? 1 : 0);
}

struct ScopedStreamProbe {
    const AVFormatContext *Previous = g_stream_probe;
    explicit ScopedStreamProbe(const AVFormatContext *Format) noexcept {
        g_stream_probe = Format;
    }
    ~ScopedStreamProbe() noexcept {
        g_stream_probe = Previous;
    }
};

struct ScopedRestoreDiscard {
    AVFormatContext *Format = nullptr;
    std::vector<AVDiscard> PrevDiscard;
    explicit ScopedRestoreDiscard(AVFormatContext *Fmt) noexcept : Format(Fmt) {}
    ~ScopedRestoreDiscard() noexcept {
        if (!Format || PrevDiscard.empty())
            return;
        for (unsigned i = 0; i < Format->nb_streams && i < PrevDiscard.size(); ++i) {
            if (Format->streams[i])
                Format->streams[i]->discard = PrevDiscard[i];
        }
    }
};

int ProbeStreamInfo(AVFormatContext *Format) {
    static std::once_flag LogInstalled;
    std::call_once(LogInstalled, [] { av_log_set_callback(BestSourceLog); });
    const ScopedStreamProbe ProbeGuard(Format);
    // Matroska and ISO BMFF headers already carry the video codec parameters needed when reopening a cached index.
    if (g_video_cache_probe && Format && Format->iformat && Format->iformat->name &&
        Format->duration > 0 &&
        (!strcmp(Format->iformat->name, "matroska,webm") ||
         !strcmp(Format->iformat->name, "mov,mp4,m4a,3gp,3g2,mj2"))) {
        bool saw_video = false;
        bool all_video_ready = true;
        for (unsigned i = 0; i < Format->nb_streams; ++i) {
            const AVStream *St = Format->streams[i];
            const AVCodecParameters *Par = St ? St->codecpar : nullptr;
            if (!Par || Par->codec_type != AVMEDIA_TYPE_VIDEO ||
                (St->disposition & AV_DISPOSITION_ATTACHED_PIC))
                continue;
            saw_video = true;
            if (Par->codec_id == AV_CODEC_ID_NONE || Par->width <= 0 || Par->height <= 0 ||
                St->time_base.den <= 0) {
                all_video_ready = false;
                break;
            }
        }
        if (saw_video && all_video_ready) {
            CaptureQuickProbeMeta(Format);
            return 0;
        }
    }
    // When opening a cached video index, avoid probing audio/subtitle/attachment streams
    // (font attachments with AV_CODEC_ID_NONE otherwise force FFmpeg to read up to probesize).
    ScopedRestoreDiscard DiscardGuard(Format);
    if (g_video_cache_probe && Format && Format->nb_streams > 0) {
        DiscardGuard.PrevDiscard.resize(Format->nb_streams);
        for (unsigned i = 0; i < Format->nb_streams; ++i) {
            AVStream *St = Format->streams[i];
            DiscardGuard.PrevDiscard[i] = St->discard;
            const AVCodecParameters *Par = St->codecpar;
            if (!Par || Par->codec_type != AVMEDIA_TYPE_VIDEO ||
                (St->disposition & AV_DISPOSITION_ATTACHED_PIC)) {
                St->discard = AVDISCARD_ALL;
            }
        }
    }
    const bool NeedBump =
        FormatNeedsMpegtsStreamProbe(Format, g_video_cache_probe, g_probe_all_streams);
    const ScopedMpegtsProbeBump ProbeBump(Format, NeedBump);
    const int Result = avformat_find_stream_info(Format, nullptr);
    if (Result >= 0)
        CaptureQuickProbeMeta(Format);
    return Result;
}

static int ResolveSelectedAudioStream(const AVFormatContext *Format, int Track) noexcept {
    if (!Format)
        return -1;
    int Rel = Track;
    for (unsigned i = 0; i < Format->nb_streams; ++i) {
        const auto *p = Format->streams[i] ? Format->streams[i]->codecpar : nullptr;
        if (!p || p->codec_type != AVMEDIA_TYPE_AUDIO)
            continue;
        if (Rel < 0 ? ++Rel != 0 : i != static_cast<unsigned>(Track))
            continue;
        return static_cast<int>(i);
    }
    return -1;
}

static bool AudioStreamNeedsCodecParams(const AVFormatContext *Format, int Selected) noexcept {
    if (!Format || Format->nb_streams == 0)
        return true;
    bool saw = false;
    bool saw_valid_av = false;
    for (unsigned i = 0; i < Format->nb_streams; ++i) {
        const AVStream *St = Format->streams[i];
        const AVCodecParameters *p = St ? St->codecpar : nullptr;
        if (!p)
            continue;
        if (p->codec_type == AVMEDIA_TYPE_VIDEO &&
            !(St->disposition & AV_DISPOSITION_ATTACHED_PIC) &&
            !StreamLacksCodecParams(St)) {
            saw_valid_av = true;
        }
        if (p->codec_type != AVMEDIA_TYPE_AUDIO)
            continue;
        if (Selected >= 0 && static_cast<int>(i) != Selected)
            continue;
        saw = true;
        if (p->codec_id == AV_CODEC_ID_NONE || p->sample_rate <= 0 ||
            p->ch_layout.nb_channels <= 0) {
            return true;
        }
    }
    if (Selected < 0 && !saw && saw_valid_av)
        return false;
    return !saw;
}

int ProbeAudioStreamInfo(AVFormatContext *Format, int Track) {
    const int Selected = g_stream_audio ? ResolveSelectedAudioStream(Format, Track) : -1;
    if (g_stream_audio && Selected >= 0 && Format && Format->iformat && Format->iformat->name &&
        Format->duration > 0 &&
        (!strcmp(Format->iformat->name, "matroska,webm") ||
         !strcmp(Format->iformat->name, "mov,mp4,m4a,3gp,3g2,mj2") ||
         !strcmp(Format->iformat->name, "ogg") ||
         !strcmp(Format->iformat->name, "flac") ||
         !strcmp(Format->iformat->name, "wav"))) {
        const auto *p = Format->streams[Selected]->codecpar;
        if (p && p->codec_id != AV_CODEC_ID_NONE && p->sample_rate > 0 &&
            p->ch_layout.nb_channels > 0)
            return 0;
    }
    // Avoid probing unrelated streams during audio open / audio track listing.
    ScopedRestoreDiscard DiscardGuard(Format);
    if (Format && Format->nb_streams > 0 && ((g_stream_audio && Selected >= 0) || !g_stream_audio)) {
        DiscardGuard.PrevDiscard.resize(Format->nb_streams);
        for (unsigned i = 0; i < Format->nb_streams; ++i) {
            AVStream *St = Format->streams[i];
            DiscardGuard.PrevDiscard[i] = St->discard;
            if (g_stream_audio) {
                if (static_cast<int>(i) != Selected)
                    St->discard = AVDISCARD_ALL;
            } else if (!St->codecpar || St->codecpar->codec_type != AVMEDIA_TYPE_AUDIO) {
                St->discard = AVDISCARD_ALL;
            }
        }
    }
    const ScopedMpegtsProbeBump ProbeBump(Format, AudioStreamNeedsCodecParams(Format, Selected));
    return ProbeStreamInfo(Format);
}

void OnFrameIndexed(int64_t pts, bool keyframe, const AVFrame *frame) noexcept {
    if (frame && g_quick_probe_meta.Active && !g_quick_probe_meta.HasIndexedFrameMeta) {
        g_quick_probe_meta.IndexedFrameMeta = PopulateFrameProps(frame, nullptr, nullptr);
        g_quick_probe_meta.HasIndexedFrameMeta = true;
    }
    if (PartialIndexData *Sink = g_partial_sink) {
        try {
            std::lock_guard<std::mutex> Lock(Sink->Mu);
            const int64_t Idx = static_cast<int64_t>(Sink->Pts.size());
            Sink->StrictlyIncreasing = Sink->StrictlyIncreasing && pts != AV_NOPTS_VALUE &&
                                       (Sink->Pts.empty() || pts > Sink->Pts.back());
            Sink->Pts.push_back(pts);
            if (keyframe)
                Sink->Keyframes.push_back(Idx);
        } catch (...) {
        }
    }
    if (g_scene_cb && frame && frame->data[0] && frame->width > 0 && frame->height > 0 && frame->linesize[0] > 0) {
        try {
            const uint32_t FrameIdx = g_scene_frame_idx++;
            const AVPixFmtDescriptor *Desc = av_pix_fmt_desc_get(static_cast<AVPixelFormat>(frame->format));
            if (!Desc || (Desc->flags & (AV_PIX_FMT_FLAG_RGB | AV_PIX_FMT_FLAG_PAL | AV_PIX_FMT_FLAG_BE |
                                         AV_PIX_FMT_FLAG_BITSTREAM | AV_PIX_FMT_FLAG_FLOAT)) ||
                Desc->nb_components < 1) {
                return;
            }
            const AVComponentDescriptor &YComp = Desc->comp[0];
            if (YComp.plane != 0 || YComp.offset != 0)
                return;
            if (bs_rust_scene_downscale_and_emit(frame->data[0], frame->width, frame->height,
                                                 frame->linesize[0], YComp.step, YComp.depth,
                                                 YComp.shift, FrameIdx, g_scene_cb, g_scene_user) != 0) {
                g_scene_cb = nullptr;
                g_scene_user = nullptr;
            }
        } catch (...) {
        }
    }
}

bool ShouldAbortOnCacheMiss() noexcept {
    return g_abort_on_cache_miss;
}

static bool WavDataEndExceedsFile(AVFormatContext *Format) noexcept {
    if (!Format || !Format->iformat || !Format->iformat->name ||
        strcmp(Format->iformat->name, "wav") != 0 || !Format->pb)
        return false;
    AVIOContext *Pb = Format->pb;
    if (!(Pb->seekable & AVIO_SEEKABLE_NORMAL))
        return false;
    const int64_t FileSize = avio_size(Pb);
    if (FileSize <= 12)
        return false;
    const int64_t SavedPos = avio_tell(Pb);
    const auto Restore = [&]() noexcept {
        if (SavedPos >= 0)
            avio_seek(Pb, SavedPos, SEEK_SET);
    };
    if (avio_seek(Pb, 0, SEEK_SET) < 0) {
        Restore();
        return false;
    }
    uint8_t Hdr[12]{};
    if (avio_read(Pb, Hdr, 12) != 12) {
        Restore();
        return false;
    }
    if (memcmp(Hdr, "RIFF", 4) != 0 || memcmp(Hdr + 8, "WAVE", 4) != 0) {
        Restore();
        return false;
    }
    int64_t Pos = 12;
    bool Truncated = false;
    for (int Chunk = 0; Chunk < 64 && Pos + 8 <= FileSize; ++Chunk) {
        uint8_t Ch[8]{};
        if (avio_seek(Pb, Pos, SEEK_SET) < 0 || avio_read(Pb, Ch, 8) != 8)
            break;
        const uint32_t Size = static_cast<uint32_t>(Ch[4]) |
                              (static_cast<uint32_t>(Ch[5]) << 8) |
                              (static_cast<uint32_t>(Ch[6]) << 16) |
                              (static_cast<uint32_t>(Ch[7]) << 24);
        const int64_t PayloadStart = Pos + 8;
        if (memcmp(Ch, "data", 4) == 0) {
            if (Size > 0 && Size != 0xFFFFFFFFu) {
                const int64_t DeclaredEnd = PayloadStart + static_cast<int64_t>(Size);
                Truncated = DeclaredEnd > FileSize;
            }
            break;
        }
        const uint64_t Padded = (static_cast<uint64_t>(Size) + 1ull) & ~1ull;
        if (Padded > static_cast<uint64_t>(FileSize - PayloadStart))
            break;
        Pos = PayloadStart + static_cast<int64_t>(Padded);
    }
    Restore();
    return Truncated;
}

bool IsTruncatedContainerAtEof(AVFormatContext *Format, int Track, int64_t CurrentSample,
                               int SampleRate, bool Seeked, bool LastPacketCorrupt) noexcept {
    if (!Format || Seeked)
        return false;
    if (LastPacketCorrupt)
        return true;
    if (!Format->iformat || !Format->iformat->name)
        return false;
    if (strcmp(Format->iformat->name, "wav") == 0)
        return WavDataEndExceedsFile(Format);
    if (strcmp(Format->iformat->name, "flac") == 0 && Track >= 0 &&
        static_cast<unsigned>(Track) < Format->nb_streams && SampleRate > 0) {
        const AVStream *St = Format->streams[Track];
        if (St && St->duration > 0 && St->time_base.num > 0 && St->time_base.den > 0) {
            const int64_t ExpectedSamples =
                av_rescale_q(St->duration, St->time_base, AVRational{1, SampleRate});
            if (ExpectedSamples > SampleRate && CurrentSample >= 0 &&
                CurrentSample + SampleRate < ExpectedSamples)
                return true;
        }
    }
    return false;
}

bool ShouldRetryReadPacket(const AVFormatContext *Format, int Rc, int64_t PrevPos,
                           int &ReadErrors) noexcept {
    if (Rc == AVERROR_EOF || !Format || !Format->pb || Format->pb->error ||
        avio_feof(Format->pb) || ReadErrors >= 16)
        return false;
    const int64_t CurPos = avio_tell(Format->pb);
    const bool IsMpegTs =
        Format->iformat && Format->iformat->name && !strcmp(Format->iformat->name, "mpegts");
    const bool CanRetry =
        (Rc == AVERROR(EAGAIN)) || (IsMpegTs && Rc == AVERROR_INVALIDDATA && CurPos > PrevPos);
    if (!CanRetry)
        return false;
    ++ReadErrors;
    return true;
}

static bool HasMpegtsExtension(const char *Path) noexcept {
    if (!Path)
        return false;
    const char *Dot = strrchr(Path, '.');
    if (!Dot)
        return false;
    const auto EqCi = [](const char *A, const char *B) noexcept {
        while (*A && *B) {
            const char Ca = (*A >= 'A' && *A <= 'Z') ? static_cast<char>(*A + ('a' - 'A')) : *A;
            const char Cb = (*B >= 'A' && *B <= 'Z') ? static_cast<char>(*B + ('a' - 'A')) : *B;
            if (Ca != Cb)
                return false;
            ++A;
            ++B;
        }
        return *A == '\0' && *B == '\0';
    };
    return EqCi(Dot, ".m2ts") || EqCi(Dot, ".mts") || EqCi(Dot, ".m2t") || EqCi(Dot, ".ts");
}

// FFmpeg's format auto-prober stops at PROBE_BUF_MAX (1 MiB) before demuxer-level resync runs,
// so MPEG-TS/M2TS files with >1 MiB leading zero gaps require falling back to an explicit
// "mpegts" input format retry alongside 64 MiB resync_size.
using TestOpenInputFn = int (*)(AVFormatContext **ctx, const char *path_utf8, AVDictionary **opts) noexcept;
inline thread_local TestOpenInputFn g_test_open_input = nullptr;

int OpenInput(AVFormatContext **Ctx, const char *PathUtf8, AVDictionary **Opts) noexcept {
    if (g_test_open_input)
        return g_test_open_input(Ctx, PathUtf8, Opts);
    const bool MpegtsCandidate = HasMpegtsExtension(PathUtf8);
    AVDictionary *BackupOpts = nullptr;
    if (MpegtsCandidate) {
        if (Opts && *Opts)
            av_dict_copy(&BackupOpts, *Opts, 0);
        av_dict_set(&BackupOpts, "resync_size", "67108864", AV_DICT_DONT_OVERWRITE);
    }
    int Rc = avformat_open_input(Ctx, PathUtf8, nullptr, Opts);
    if (Rc != 0 && MpegtsCandidate) {
        if (Ctx && *Ctx)
            avformat_close_input(Ctx);
        if (const AVInputFormat *MpegTs = av_find_input_format("mpegts")) {
            AVDictionary *RetryOpts = nullptr;
            if (BackupOpts)
                av_dict_copy(&RetryOpts, BackupOpts, 0);
            Rc = avformat_open_input(Ctx, PathUtf8, MpegTs, &RetryOpts);
            if (Opts) {
                av_dict_free(Opts);
                *Opts = RetryOpts;
            } else {
                av_dict_free(&RetryOpts);
            }
        }
    }
    av_dict_free(&BackupOpts);
    return Rc;
}
} // namespace bs_shim_hooks

// Allow MPEG-TS/M2TS demuxing to resync across large damaged zero-filled gaps (up to 64 MiB)
// instead of failing at FFmpeg's 64 KiB default resync_size.
static int OpenInputWithMpegtsResync(AVFormatContext **ctx, const char *path_utf8) noexcept {
    AVDictionary *opts = nullptr;
    av_dict_set(&opts, "resync_size", "67108864", 0);
    const int rc = bs_shim_hooks::OpenInput(ctx, path_utf8, &opts);
    av_dict_free(&opts);
    return rc;
}

struct bs_partial_index {
    std::shared_ptr<PartialIndexData> Data;
};

struct bs_video {
    std::unique_ptr<BestVideoSource> Src;
    RgbaConverter Conv;
    AVBufferRef *D3D11 = nullptr;
    bool ResetDecoder = false;
    bool D3D11DeviceInitFailed = false;
    bool ActiveDecoderIsD3D11 = false;
    bool CheckedPtsMonotonic = false;
    bool AllPtsStrictlyIncreasing = false;
    bool AllPtsNonDecreasing = false;
    struct UniquePtsHash {
        int64_t Pts = AV_NOPTS_VALUE;
        std::array<uint8_t, HashSize> Hash{};
    };
    std::vector<UniquePtsHash> UniqueSortedPtsFallback;
    int64_t LastDisplayFrame = -1;
    DisplayMemoryBudget DisplayBudget;
    std::unique_ptr<BestVideoFrame> DisplayFrame;
    bs_frame_props StreamMeta{};
    bs_frame_props LastFrameProps{};
    int CodecId = AV_CODEC_ID_NONE;
    bs_cancel_cb CancelCb = nullptr;
    void *CancelUser = nullptr;

    void InitStreamMeta(const char *path_utf8) noexcept {
        if (!Src)
            return;
        const int Track = Src->GetTrack();
        const BSVideoProperties &P = Src->GetVideoProperties();
        if (Track >= 0 && static_cast<size_t>(Track) < g_quick_probe_meta.StreamVideoMeta.size()) {
            StreamMeta = g_quick_probe_meta.StreamVideoMeta[static_cast<size_t>(Track)];
            if (static_cast<size_t>(Track) < g_quick_probe_meta.StreamCodecId.size())
                CodecId = g_quick_probe_meta.StreamCodecId[static_cast<size_t>(Track)];
        } else if (path_utf8) {
            AVFormatContext *raw = nullptr;
            if (OpenInputWithMpegtsResync(&raw, path_utf8) == 0 && raw) {
                if (Track >= 0 && Track < static_cast<int>(raw->nb_streams)) {
                    StreamMeta = ExtractStreamVideoMeta(raw->streams[Track]);
                    if (raw->streams[Track]->codecpar)
                        CodecId = raw->streams[Track]->codecpar->codec_id;
                }
                avformat_close_input(&raw);
            }
        }
        StreamMeta = PopulateFrameProps(nullptr, &StreamMeta, &P);
        if (g_quick_probe_meta.Active && g_quick_probe_meta.HasIndexedFrameMeta) {
            const bs_frame_props &F = g_quick_probe_meta.IndexedFrameMeta;
            if (F.interlaced_frame) {
                StreamMeta.interlaced_frame = 1;
                StreamMeta.top_field_first = F.top_field_first;
            }
            if (StreamMeta.colorspace == AVCOL_SPC_UNSPECIFIED && F.colorspace != AVCOL_SPC_UNSPECIFIED)
                StreamMeta.colorspace = F.colorspace;
            if (StreamMeta.color_range == AVCOL_RANGE_UNSPECIFIED)
                StreamMeta.color_range = F.color_range;
            if (StreamMeta.primaries == AVCOL_PRI_UNSPECIFIED && F.primaries != AVCOL_PRI_UNSPECIFIED)
                StreamMeta.primaries = F.primaries;
            if (StreamMeta.transfer == AVCOL_TRC_UNSPECIFIED && F.transfer != AVCOL_TRC_UNSPECIFIED)
                StreamMeta.transfer = F.transfer;
            if (StreamMeta.max_cll == 0 && F.max_cll > 0)
                StreamMeta.max_cll = F.max_cll;
            if (StreamMeta.max_fall == 0 && F.max_fall > 0)
                StreamMeta.max_fall = F.max_fall;
            if (StreamMeta.mastering_max_nits <= 0.0 && F.mastering_max_nits > 0.0)
                StreamMeta.mastering_max_nits = F.mastering_max_nits;
            if (StreamMeta.rotation_deg == 0 && F.rotation_deg != 0)
                StreamMeta.rotation_deg = F.rotation_deg;
        }
        LastFrameProps = StreamMeta;
    }

    void EnsurePtsMonotonicChecked() {
        if (CheckedPtsMonotonic)
            return;
        CheckedPtsMonotonic = true;
        UniqueSortedPtsFallback.clear();
        const int64_t NumFrames = Src ? Src->GetVideoProperties().NumFrames : 0;
        if (NumFrames <= 0) {
            AllPtsStrictlyIncreasing = false;
            AllPtsNonDecreasing = false;
            return;
        }
        int64_t Prev = Src->GetFrameInfo(0).PTS;
        if (Prev == AV_NOPTS_VALUE) {
            AllPtsStrictlyIncreasing = false;
            AllPtsNonDecreasing = false;
            return;
        }
        bool StrictlyIncreasing = true;
        bool NonDecreasing = true;
        for (int64_t i = 1; i < NumFrames; ++i) {
            const int64_t Cur = Src->GetFrameInfo(i).PTS;
            if (Cur == AV_NOPTS_VALUE) {
                AllPtsStrictlyIncreasing = false;
                AllPtsNonDecreasing = false;
                return;
            }
            if (Cur < Prev) {
                StrictlyIncreasing = false;
                NonDecreasing = false;
                break;
            }
            if (Cur == Prev)
                StrictlyIncreasing = false;
            Prev = Cur;
        }
        AllPtsStrictlyIncreasing = StrictlyIncreasing;
        AllPtsNonDecreasing = NonDecreasing;
        if (!NonDecreasing) {
            // Non-monotonic timestamps: collect and sort all valid (PTS, Hash) pairs so unique
            // PTS anchors can both skip intermediate GPU->CPU readbacks and resolve indexed hashes.
            std::vector<UniquePtsHash> All;
            All.reserve(static_cast<size_t>(NumFrames));
            for (int64_t i = 0; i < NumFrames; ++i) {
                const auto &FI = Src->GetFrameInfo(i);
                if (FI.PTS == AV_NOPTS_VALUE) {
                    UniqueSortedPtsFallback.clear();
                    return;
                }
                All.push_back(UniquePtsHash{FI.PTS, FI.Hash});
            }
            BuildUniquePtsHashTable(All, UniqueSortedPtsFallback);
        }
    }

    static void BuildUniquePtsHashTable(std::vector<UniquePtsHash> &All,
                                        std::vector<UniquePtsHash> &Out) {
        std::sort(All.begin(), All.end(), [](const UniquePtsHash &A, const UniquePtsHash &B) {
            return A.Pts < B.Pts;
        });
        Out.clear();
        for (size_t i = 0; i < All.size();) {
            size_t j = i + 1;
            while (j < All.size() && All[j].Pts == All[i].Pts)
                ++j;
            if (j == i + 1)
                Out.push_back(All[i]);
            i = j;
        }
    }

    static bool LookupUniquePtsHashEntry(const std::vector<UniquePtsHash> &Table, int64_t Pts,
                                         uint8_t *OutHash, size_t OutLen) noexcept {
        if (Pts == AV_NOPTS_VALUE || !OutHash || OutLen != HashSize)
            return false;
        auto It = std::lower_bound(Table.begin(), Table.end(), Pts,
            [](const UniquePtsHash &Entry, int64_t P) { return Entry.Pts < P; });
        if (It == Table.end() || It->Pts != Pts)
            return false;
        std::memcpy(OutHash, It->Hash.data(), OutLen);
        return true;
    }

    bool IsUniqueSortedPts(int64_t Pts) const noexcept {
        if (Pts == AV_NOPTS_VALUE || !Src)
            return false;
        if (!AllPtsNonDecreasing) {
            auto It = std::lower_bound(UniqueSortedPtsFallback.begin(), UniqueSortedPtsFallback.end(), Pts,
                [](const UniquePtsHash &Entry, int64_t P) { return Entry.Pts < P; });
            return It != UniqueSortedPtsFallback.end() && It->Pts == Pts;
        }
        const int64_t NumFrames = Src->GetVideoProperties().NumFrames;
        int64_t Lo = 0;
        int64_t Hi = NumFrames;
        while (Lo < Hi) {
            const int64_t Mid = Lo + (Hi - Lo) / 2;
            if (Src->GetFrameInfo(Mid).PTS < Pts)
                Lo = Mid + 1;
            else
                Hi = Mid;
        }
        if (Lo >= NumFrames || Src->GetFrameInfo(Lo).PTS != Pts)
            return false;
        if (Lo > 0 && Src->GetFrameInfo(Lo - 1).PTS == Pts)
            return false;
        if (Lo + 1 < NumFrames && Src->GetFrameInfo(Lo + 1).PTS == Pts)
            return false;
        return true;
    }

    bool LookupUniqueAnchorHash(int64_t Pts, uint8_t *OutHash, size_t OutLen) const noexcept {
        if (AllPtsNonDecreasing)
            return false;
        return LookupUniquePtsHashEntry(UniqueSortedPtsFallback, Pts, OutHash, OutLen);
    }

    void ResetHardwareRequestState() {
        DisplayFrame.reset();
        LastDisplayFrame = -1;
        ResetDecoder = true;
    }

    void SwitchToSoftwareBackend() {
        if (ActiveDecoderIsD3D11) {
            if (Src)
                Src->SetSeekPreRoll(-1);
            DisplayFrame.reset();
            LastDisplayFrame = -1;
            ResetDecoder = true;
            ActiveDecoderIsD3D11 = false;
        }
    }

    void CloseDisplay() {
        DisplayFrame.reset();
        av_buffer_unref(&D3D11);
        DisplayBudget.Reset();
        ActiveDecoderIsD3D11 = false;
        LastDisplayFrame = -1;
        ResetDecoder = true;
    }

    ~bs_video() { CloseDisplay(); }
};

namespace bs_shim_hooks {
bool CanIdentifyAnchorByPts() noexcept {
    return g_d3d11_device &&
           (g_all_pts_strictly_increasing ||
            (g_current_bs_video &&
             (g_current_bs_video->AllPtsNonDecreasing || !g_current_bs_video->UniqueSortedPtsFallback.empty())));
}

bool IsAllPtsNonDecreasing() noexcept {
    return g_all_pts_strictly_increasing ||
           (g_current_bs_video && g_current_bs_video->AllPtsNonDecreasing);
}

bool IsUniqueAnchorPts(int64_t FramePts) noexcept {
    if (FramePts == AV_NOPTS_VALUE)
        return false;
    if (g_all_pts_strictly_increasing)
        return true;
    return g_current_bs_video && g_current_bs_video->IsUniqueSortedPts(FramePts);
}

bool LookupD3D11AnchorHash(int64_t Pts, uint8_t *OutHash, size_t OutLen) noexcept {
    if (!g_d3d11_device || !g_current_bs_video || g_current_bs_video->AllPtsNonDecreasing)
        return false;
    return g_current_bs_video->LookupUniqueAnchorHash(Pts, OutHash, OutLen);
}

bool ShouldSkipD3D11Readback(int64_t FramePts) noexcept {
    if (!g_d3d11_device || FramePts == AV_NOPTS_VALUE || g_target_display_pts == AV_NOPTS_VALUE ||
        FramePts == g_target_display_pts) {
        return false;
    }
    if (g_all_pts_strictly_increasing)
        return true;
    return g_current_bs_video && g_current_bs_video->IsUniqueSortedPts(FramePts);
}
} // namespace bs_shim_hooks

struct bs_audio {
    std::unique_ptr<BestAudioSource> Src;
    bs_cancel_cb CancelCb = nullptr;
    void *CancelUser = nullptr;
    int HasDownmixInfo = 0;
    double CenterMixLevel = 0.0;
    double SurroundMixLevel = 0.0;
    double LfeMixLevel = 0.0;
};

static void ExtractDownmixInfo(const AVFrame *f, int *has_dm, double *cmix, double *smix, double *lfe) {
    *has_dm = 0;
    *cmix = 0.0;
    *smix = 0.0;
    *lfe = 0.0;
    if (!f)
        return;
    if (const AVFrameSideData *sd = av_frame_get_side_data(f, AV_FRAME_DATA_DOWNMIX_INFO)) {
        if (sd->size >= sizeof(AVDownmixInfo)) {
            const auto *dm = reinterpret_cast<const AVDownmixInfo *>(sd->data);
            const bool ltrt = dm->preferred_downmix_type == AV_DOWNMIX_TYPE_LTRT;
            const double c = ltrt ? dm->center_mix_level_ltrt : dm->center_mix_level;
            const double s = ltrt ? dm->surround_mix_level_ltrt : dm->surround_mix_level;
            const double l = dm->lfe_mix_level;
            if (std::isfinite(c) && c >= 0.0 && c <= 4.0 &&
                std::isfinite(s) && s >= 0.0 && s <= 4.0 &&
                std::isfinite(l) && l >= 0.0 && l <= 4.0) {
                *has_dm = 1;
                *cmix = c;
                *smix = s;
                *lfe = l;
            }
        }
    }
}

static void ProbeBestAudioDownmixInfo(bs_audio *a) {
    if (!a || !a->Src)
        return;
    const BSAudioProperties &P = a->Src->GetAudioProperties();
    if (P.Channels <= 2 || P.NumFrames <= 0)
        return;
    try {
        std::unique_ptr<BestAudioFrame> F0(a->Src->GetFrame(0));
        if (F0)
            ExtractDownmixInfo(F0->GetAVFrame(), &a->HasDownmixInfo, &a->CenterMixLevel,
                               &a->SurroundMixLevel, &a->LfeMixLevel);
    } catch (...) {
    }
}

extern "C" bs_partial_index *bs_partial_index_create(void) {
    try {
        return new bs_partial_index{std::make_shared<PartialIndexData>()};
    } catch (...) {
        return nullptr;
    }
}

extern "C" void bs_partial_index_free(bs_partial_index *p) {
    try {
        delete p;
    } catch (...) {
    }
}

extern "C" int64_t bs_partial_index_len(const bs_partial_index *p) {
    if (!p || !p->Data)
        return 0;
    try {
        std::lock_guard<std::mutex> Lock(p->Data->Mu);
        return static_cast<int64_t>(p->Data->Pts.size());
    } catch (...) {
        return 0;
    }
}

extern "C" int bs_partial_index_is_exact_at(const bs_partial_index *p, int64_t n) {
    if (!p || !p->Data || n < 0)
        return 0;
    try {
        std::lock_guard<std::mutex> Lock(p->Data->Mu);
        const size_t Idx = static_cast<size_t>(n);
        return (Idx < p->Data->Pts.size() && p->Data->Pts[Idx] != AV_NOPTS_VALUE) ? 1 : 0;
    } catch (...) {
        return 0;
    }
}

extern "C" int64_t bs_partial_index_next_keyframe(const bs_partial_index *p, int64_t current) {
    if (!p || !p->Data)
        return -1;
    try {
        std::lock_guard<std::mutex> Lock(p->Data->Mu);
        const auto &Kfs = p->Data->Keyframes;
        auto It = std::upper_bound(Kfs.begin(), Kfs.end(), current);
        return (It != Kfs.end()) ? *It : -1;
    } catch (...) {
        return -1;
    }
}

extern "C" int64_t bs_partial_index_prev_keyframe(const bs_partial_index *p, int64_t current) {
    if (!p || !p->Data)
        return -1;
    try {
        std::lock_guard<std::mutex> Lock(p->Data->Mu);
        const auto &Kfs = p->Data->Keyframes;
        auto It = std::lower_bound(Kfs.begin(), Kfs.end(), current);
        if (It == Kfs.begin())
            return -1;
        --It;
        return *It;
    } catch (...) {
        return -1;
    }
}

extern "C" int bs_version(void) {
    return BEST_SOURCE_VERSION_MAJOR * 100 + BEST_SOURCE_VERSION_MINOR;
}

extern "C" void bs_set_ffmpeg_log_level(int level) {
    try {
        SetFFmpegLogLevel(level);
    } catch (...) {
    }
}

extern "C" int bs_track_list(const char *path_utf8, int *media_types, int cap, char *err, size_t err_len) {
    if (!path_utf8) {
        SetErr(err, err_len, "null argument");
        return BS_ERR;
    }
    return Guard(err, err_len, [&]() -> int {
        ScopedAllStreamsProbe AllStreams;
        BestTrackList TL(CreateProbablyUTF8Path(path_utf8), nullptr);
        int N = TL.GetNumTracks();
        if (media_types && cap > 0) {
            for (int i = 0; i < N && i < cap; i++)
                media_types[i] = TL.GetTrackInfo(i).MediaType;
        }
        return N;
    });
}

template <size_t N>
static void CopyCStringSafe(char (&dst)[N], const char *src) noexcept {
    static_assert(N > 0);
    if (!src) {
        dst[0] = '\0';
        return;
    }
    size_t i = 0;
    while (i + 1 < N && src[i] != '\0') {
        dst[i] = src[i];
        ++i;
    }
    dst[i] = '\0';
}

static bool IsSelfDescribingHeaderFormat(const AVFormatContext *fmt) noexcept {
    if (!fmt || !fmt->iformat || !fmt->iformat->name)
        return false;
    const char *name = fmt->iformat->name;
    return !strcmp(name, "matroska,webm") ||
           !strcmp(name, "mov,mp4,m4a,3gp,3g2,mj2") ||
           !strcmp(name, "ogg") ||
           !strcmp(name, "flac") ||
           !strcmp(name, "wav") ||
           !strcmp(name, "avi") ||
           !strcmp(name, "asf") ||
           !strcmp(name, "flv") ||
           !strcmp(name, "caf") ||
           !strcmp(name, "aiff");
}

extern "C" int bs_audio_track_list(const char *path_utf8, bs_audio_track_info *out, int cap, char *err, size_t err_len) {
    if (!path_utf8 || (cap > 0 && !out)) {
        SetErr(err, err_len, "null argument");
        return BS_ERR;
    }
    return Guard(err, err_len, [&]() -> int {
        AVFormatContext *raw = nullptr;
        const int open_rc = bs_shim_hooks::HasMpegtsExtension(path_utf8)
                                ? OpenInputWithMpegtsResync(&raw, path_utf8)
                                : bs_shim_hooks::OpenInput(&raw, path_utf8, nullptr);
        if (open_rc < 0 || !raw)
            throw BestSourceException("cannot open file to inspect audio tracks");
        const auto close = [](AVFormatContext *ctx) { avformat_close_input(&ctx); };
        const std::unique_ptr<AVFormatContext, decltype(close)> ctx(raw, close);

        bool needs_probe = (raw->nb_streams == 0);
        bool has_audio = false;
        for (unsigned i = 0; i < raw->nb_streams; ++i) {
            const AVCodecParameters *par = raw->streams[i]->codecpar;
            if (par && par->codec_type == AVMEDIA_TYPE_AUDIO) {
                has_audio = true;
                if (par->codec_id == AV_CODEC_ID_NONE || par->sample_rate <= 0 ||
                    par->ch_layout.nb_channels <= 0) {
                    needs_probe = true;
                    break;
                }
            }
        }
        if (!has_audio && (raw->nb_streams == 0 || !IsSelfDescribingHeaderFormat(raw)))
            needs_probe = true;
        if (needs_probe)
            bs_shim_hooks::ProbeAudioStreamInfo(raw, -1);

        int count = 0;
        for (unsigned i = 0; i < raw->nb_streams; ++i) {
            const AVStream *st = raw->streams[i];
            const AVCodecParameters *par = st->codecpar;
            if (!par || par->codec_type != AVMEDIA_TYPE_AUDIO)
                continue;
            if (out && count < cap) {
                bs_audio_track_info &dst = out[count];
                dst = {};
                dst.stream_index = static_cast<int>(i);
                dst.channels = par->ch_layout.nb_channels > 0 ? par->ch_layout.nb_channels : 0;
                dst.sample_rate = par->sample_rate > 0 ? par->sample_rate : 0;
                dst.is_default = (st->disposition & AV_DISPOSITION_DEFAULT) ? 1 : 0;
                const char *codec_name =
                    par->codec_id != AV_CODEC_ID_NONE ? avcodec_get_name(par->codec_id) : "";
                CopyCStringSafe(dst.codec, codec_name);
                const AVDictionaryEntry *lang = av_dict_get(st->metadata, "language", nullptr, 0);
                CopyCStringSafe(dst.language, lang ? lang->value : nullptr);
                const AVDictionaryEntry *title = av_dict_get(st->metadata, "title", nullptr, 0);
                CopyCStringSafe(dst.title, title ? title->value : nullptr);
            }
            ++count;
        }
        return count;
    });
}

extern "C" int bs_video_track_list(const char *path_utf8, bs_video_track_info *out, int cap, char *err, size_t err_len) {
    if (!path_utf8 || (cap > 0 && !out)) {
        SetErr(err, err_len, "null argument");
        return BS_ERR;
    }
    return Guard(err, err_len, [&]() -> int {
        AVFormatContext *raw = nullptr;
        if (OpenInputWithMpegtsResync(&raw, path_utf8) < 0 || !raw)
            throw BestSourceException("cannot open file to inspect video tracks");
        const auto close = [](AVFormatContext *ctx) { avformat_close_input(&ctx); };
        const std::unique_ptr<AVFormatContext, decltype(close)> ctx(raw, close);

        bool needs_probe = (raw->nb_streams == 0);
        bool has_video = false;
        for (unsigned i = 0; i < raw->nb_streams; ++i) {
            const AVStream *st = raw->streams[i];
            const AVCodecParameters *par = st->codecpar;
            if (par && par->codec_type == AVMEDIA_TYPE_VIDEO &&
                !(st->disposition & AV_DISPOSITION_ATTACHED_PIC)) {
                has_video = true;
                if (par->width <= 0 || par->height <= 0 || par->codec_id == AV_CODEC_ID_NONE) {
                    needs_probe = true;
                    break;
                }
            }
        }
        if (!has_video)
            needs_probe = true;
        if (needs_probe) {
            ScopedVideoCacheProbe VideoProbe;
            bs_shim_hooks::ProbeStreamInfo(raw);
        }

        int count = 0;
        for (unsigned i = 0; i < raw->nb_streams; ++i) {
            const AVStream *st = raw->streams[i];
            const AVCodecParameters *par = st->codecpar;
            if (!par || par->codec_type != AVMEDIA_TYPE_VIDEO)
                continue;
            if (st->disposition & AV_DISPOSITION_ATTACHED_PIC)
                continue;
            if (out && count < cap) {
                bs_video_track_info &dst = out[count];
                dst = {};
                dst.stream_index = static_cast<int>(i);
                dst.width = par->width > 0 ? par->width : 0;
                dst.height = par->height > 0 ? par->height : 0;
                dst.is_default = (st->disposition & AV_DISPOSITION_DEFAULT) ? 1 : 0;
                dst.is_forced = (st->disposition & AV_DISPOSITION_FORCED) ? 1 : 0;
                dst.rotation_deg = ExtractStreamRotationDeg(st);
                const char *codec_name =
                    par->codec_id != AV_CODEC_ID_NONE ? avcodec_get_name(par->codec_id) : "";
                CopyCStringSafe(dst.codec, codec_name);
                const AVDictionaryEntry *lang = av_dict_get(st->metadata, "language", nullptr, 0);
                CopyCStringSafe(dst.language, lang ? lang->value : nullptr);
                const AVDictionaryEntry *title = av_dict_get(st->metadata, "title", nullptr, 0);
                CopyCStringSafe(dst.title, title ? title->value : nullptr);
            }
            ++count;
        }
        return count;
    });
}

extern "C" int bs_video_open_with_partial_and_scene(const char *path_utf8, int track, int threads, int cache_mode,
                                                    const char *cache_path_utf8, bs_partial_index *partial,
                                                    bs_progress_cb progress, void *progress_user,
                                                    bs_scene_frame_cb scene_cb, void *scene_user,
                                                    bs_video **out, char *err, size_t err_len) {
    if (!out || !path_utf8) {
        SetErr(err, err_len, "null argument");
        return BS_ERR;
    }
    *out = nullptr;
    PartialIndexData *Sink = (partial && partial->Data) ? partial->Data.get() : nullptr;
    ProgressCtx Ctx{progress, progress_user};
    int R = Guard(err, err_len, [&]() -> int {
        if (Sink) {
            std::lock_guard<std::mutex> Lock(Sink->Mu);
            Sink->Pts.clear();
            Sink->Keyframes.clear();
            Sink->StrictlyIncreasing = true;
        }
        ScopedPartialHook Hook(Sink);
        ScopedSceneHook SceneHook(scene_cb, scene_user);
        ScopedQuickProbeMeta QuickMeta;
        auto V = std::make_unique<bs_video>();
        V->Src = std::make_unique<BestVideoSource>(CreateProbablyUTF8Path(path_utf8), false, std::nullopt, track, 0,
                                                   ThreadsOf(threads), cache_mode, CachePathOf(cache_path_utf8),
                                                   nullptr, MakeProgress(Ctx));
        V->InitStreamMeta(path_utf8);
        *out = V.release();
        return BS_OK;
    });
    if (R != BS_OK && Ctx.Cancelled) {
        SetErr(err, err_len, "indexing cancelled");
        return BS_CANCELLED;
    }
    return R;
}

extern "C" int bs_video_open_with_partial(const char *path_utf8, int track, int threads, int cache_mode,
                                          const char *cache_path_utf8, bs_partial_index *partial,
                                          bs_progress_cb progress, void *progress_user, bs_video **out,
                                          char *err, size_t err_len) {
    return bs_video_open_with_partial_and_scene(path_utf8, track, threads, cache_mode, cache_path_utf8, partial,
                                                progress, progress_user, nullptr, nullptr, out, err, err_len);
}

extern "C" int bs_video_open(const char *path_utf8, int track, int threads, int cache_mode,
                             const char *cache_path_utf8, bs_progress_cb progress, void *progress_user,
                             bs_video **out, char *err, size_t err_len) {
    return bs_video_open_with_partial(path_utf8, track, threads, cache_mode, cache_path_utf8, nullptr,
                                      progress, progress_user, out, err, err_len);
}

extern "C" void bs_d3d11_prewarm(void) {
    try {
        if (AVBufferRef *Ref = GetOrCreateSharedD3D11Device())
            av_buffer_unref(&Ref);
    } catch (...) {
    }
}

extern "C" int bs_video_open_cached(const char *path_utf8, int track, int threads, int cache_mode,
                                    const char *cache_path_utf8, bs_video **out, char *err, size_t err_len) {
    if (!out || !path_utf8) {
        SetErr(err, err_len, "null argument");
        return BS_ERR;
    }
    *out = nullptr;
    return Guard(err, err_len, [&]() -> int {
        ScopedCacheOnlyGuard CacheGuard(true);
        ScopedVideoCacheProbe VideoProbe;
        ScopedQuickProbeMeta QuickMeta;
        auto V = std::make_unique<bs_video>();
        if (HasSharedD3D11Device()) {
            V->D3D11 = GetOrCreateSharedD3D11Device();
            if (V->D3D11) {
                V->DisplayBudget.Open(V->D3D11);
                V->ActiveDecoderIsD3D11 = true;
                V->ResetDecoder = false;
            }
        }
        try {
            ScopedDisplayDecoder Scope(V->D3D11, V->ResetDecoder, -1, nullptr, AV_NOPTS_VALUE, false, V.get());
            V->Src = std::make_unique<BestVideoSource>(CreateProbablyUTF8Path(path_utf8), false, std::nullopt, track, 0,
                                                       ThreadsOf(threads), cache_mode, CachePathOf(cache_path_utf8),
                                                       nullptr, nullptr);
            if (V->ActiveDecoderIsD3D11)
                V->Src->SetSeekPreRoll(0);
        } catch (const BestSourceHWDecoderException &) {
            V->CloseDisplay();
            V->D3D11DeviceInitFailed = true;
            V->ResetDecoder = false;
            ScopedDisplayDecoder Scope(nullptr, V->ResetDecoder, -1, nullptr, AV_NOPTS_VALUE, false, V.get());
            V->Src = std::make_unique<BestVideoSource>(CreateProbablyUTF8Path(path_utf8), false, std::nullopt, track, 0,
                                                       ThreadsOf(threads), cache_mode, CachePathOf(cache_path_utf8),
                                                       nullptr, nullptr);
        }
        V->InitStreamMeta(path_utf8);
        *out = V.release();
        return BS_OK;
    });
}

extern "C" void bs_video_close(bs_video *v) {
    try {
        delete v;
    } catch (...) {
    }
}

extern "C" void bs_video_set_cancel(bs_video *v, bs_cancel_cb cb, void *user) {
    if (!v || !v->Src)
        return;
    try {
        v->CancelCb = cb;
        v->CancelUser = user;
        if (cb)
            v->Src->SetCancellationCallback([v]() { return v->CancelCb && v->CancelCb(v->CancelUser) != 0; });
        else
            v->Src->SetCancellationCallback(nullptr);
    } catch (...) {
    }
}

extern "C" void bs_video_set_limits(bs_video *v, size_t max_cache_bytes, int max_decoders) {
    if (!v || !v->Src)
        return;
    try {
        if (max_cache_bytes > 0)
            v->Src->SetMaxCacheSize(max_cache_bytes);
        if (max_decoders > 0)
            v->Src->SetMaxDecoderInstances(max_decoders);
    } catch (...) {
    }
}

static int64_t PositiveFileStartPts(int64_t FileStartTime, AVRational FileTb,
                                    AVRational DstTb) noexcept {
    if (FileStartTime == AV_NOPTS_VALUE || FileStartTime <= 0 || FileTb.num <= 0 || FileTb.den <= 0 ||
        DstTb.num <= 0 || DstTb.den <= 0)
        return 0;
    return av_rescale_q(FileStartTime, FileTb, DstTb);
}

static double PositiveFileStartSec(int64_t FileStartTime, BSRational FileTb) noexcept {
    if (FileStartTime == AV_NOPTS_VALUE || FileStartTime <= 0 || FileTb.Num <= 0 || FileTb.Den <= 0)
        return 0.0;
    return (static_cast<double>(FileStartTime) * static_cast<double>(FileTb.Num)) /
           static_cast<double>(FileTb.Den);
}

extern "C" void bs_video_get_props(const bs_video *v, bs_video_props *o) {
    if (!v || !v->Src || !o)
        return;
    try {
        const BSVideoProperties &P = v->Src->GetVideoProperties();
        o->track = v->Src->GetTrack();
        o->width = P.Width;
        o->height = P.Height;
        o->num_frames = P.NumFrames;
        o->fps_num = P.FPS.Num;
        o->fps_den = P.FPS.Den;
        o->time_base_num = P.TimeBase.Num;
        o->time_base_den = P.TimeBase.Den;
        o->duration = P.Duration;
        o->pts_origin = PositiveFileStartPts(
            P.FileStartTime, AVRational{static_cast<int>(P.FileTimeBase.Num), static_cast<int>(P.FileTimeBase.Den)},
            AVRational{static_cast<int>(P.TimeBase.Num), static_cast<int>(P.TimeBase.Den)});
        o->start_time = P.StartTime - PositiveFileStartSec(P.FileStartTime, P.FileTimeBase);
        o->pix_fmt = P.Format;
        o->color_family = P.VF.ColorFamily;
        o->bits = P.VF.Bits;
        o->sub_sampling_w = P.VF.SubSamplingW;
        o->sub_sampling_h = P.VF.SubSamplingH;
        o->sar_num = static_cast<int>(P.SAR.Num);
        o->sar_den = static_cast<int>(P.SAR.Den);
        o->interlaced_frame = v->StreamMeta.interlaced_frame;
        o->top_field_first = v->StreamMeta.top_field_first;
        o->colorspace = v->StreamMeta.colorspace;
        o->color_range = v->StreamMeta.color_range;
        o->primaries = v->StreamMeta.primaries;
        o->transfer = v->StreamMeta.transfer;
        o->max_cll = v->StreamMeta.max_cll;
        o->max_fall = v->StreamMeta.max_fall;
        o->mastering_max_nits = v->StreamMeta.mastering_max_nits;
        o->rotation_deg = v->StreamMeta.rotation_deg;
    } catch (...) {
        *o = {};
    }
}

extern "C" void bs_video_get_frame_props(const bs_video *v, bs_frame_props *o) {
    if (!v || !o)
        return;
    try {
        *o = v->LastFrameProps;
    } catch (...) {
        *o = {};
    }
}

extern "C" int bs_video_frame_table(const bs_video *v, int64_t *pts, uint8_t *keyframe, int64_t count) {
    if (!v || !v->Src || count < 0)
        return BS_ERR;
    try {
        int64_t N = v->Src->GetVideoProperties().NumFrames;
        if (count > N)
            count = N;
        for (int64_t i = 0; i < count; i++) {
            const BestVideoSource::FrameInfo &FI = v->Src->GetFrameInfo(i);
            if (pts)
                pts[i] = FI.PTS;
            if (keyframe)
                keyframe[i] = FI.KeyFrame ? 1 : 0;
        }
        return BS_OK;
    } catch (...) {
        return BS_ERR;
    }
}

extern "C" int bs_video_get_frame_rgba_opt(bs_video *v, int64_t n, uint8_t *dst, ptrdiff_t stride, int width,
                                           int height, int tone_map_hdr, int64_t *pts_out, char *err, size_t err_len) {
    if (!v || !v->Src || !dst) {
        SetErr(err, err_len, "null argument");
        return BS_ERR;
    }
    if (!ValidRgbaLayout(width, height, stride)) {
        SetErr(err, err_len, "invalid dimensions or stride");
        return BS_ERR;
    }
    return Guard(err, err_len, [&]() -> int {
        v->SwitchToSoftwareBackend();
        ScopedDisplayDecoder Scope(nullptr, v->ResetDecoder);
        std::unique_ptr<BestVideoFrame> Frame(v->Src->GetFrame(n));
        if (!Frame)
            throw BestSourceException("failed to decode frame " + std::to_string(n));
        const AVFrame *F = Frame->GetAVFrame();
        if (Frame->Width != width || Frame->Height != height)
            throw BestSourceException("frame " + std::to_string(n) + " is " + std::to_string(Frame->Width) + "x" +
                                      std::to_string(Frame->Height) + ", expected " + std::to_string(width) + "x" +
                                      std::to_string(height));
        const BSVideoProperties &P = v->Src->GetVideoProperties();
        v->LastFrameProps = PopulateFrameProps(F, &v->StreamMeta, &P);
        v->Conv.ConvertWithOptions(F, &v->StreamMeta, width, height, dst, stride, tone_map_hdr != 0);
        if (pts_out)
            *pts_out = Frame->PTS;
        return BS_OK;
    });
}

extern "C" int bs_video_get_frame_rgba(bs_video *v, int64_t n, uint8_t *dst, ptrdiff_t stride, int width, int height,
                                       int64_t *pts_out, char *err, size_t err_len) {
    return bs_video_get_frame_rgba_opt(v, n, dst, stride, width, height, 0, pts_out, err, err_len);
}

static bool CodecSupportsD3D11VA(int CodecId) noexcept {
#ifdef _WIN32
    const AVCodec *Codec = (CodecId == AV_CODEC_ID_AV1)
        ? avcodec_find_decoder_by_name("av1")
        : avcodec_find_decoder(static_cast<AVCodecID>(CodecId));
    if (!Codec)
        return false;
    for (int i = 0;; ++i) {
        const AVCodecHWConfig *Cfg = avcodec_get_hw_config(Codec, i);
        if (!Cfg)
            break;
        if ((Cfg->methods & AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX) &&
            Cfg->device_type == AV_HWDEVICE_TYPE_D3D11VA)
            return true;
    }
    return false;
#else
    switch (CodecId) {
        case AV_CODEC_ID_H264:
        case AV_CODEC_ID_HEVC:
        case AV_CODEC_ID_VP9:
        case AV_CODEC_ID_AV1:
        case AV_CODEC_ID_MPEG2VIDEO:
        case AV_CODEC_ID_VC1:
        case AV_CODEC_ID_WMV3:
            return true;
        default:
            return false;
    }
#endif
}

static void ThrowIfD3D11ProfileUnsupported(const BSVideoFormat &VF, int CodecId, int Width,
                                           int Height) {
    if (Width <= 0 || Height <= 0 || (Width & 1) != 0 || (Height & 1) != 0 ||
        (CodecId != AV_CODEC_ID_NONE && !CodecSupportsD3D11VA(CodecId)) ||
        (CodecId == AV_CODEC_ID_H264 && VF.Bits > 8) || VF.Bits > 10 ||
        VF.ColorFamily != 3 || VF.SubSamplingW != 1 || VF.SubSamplingH != 1) {
        throw BestSourceHWDecoderException("codec profile does not support device type d3d11va");
    }
}

struct bs_retained_display_frame {
    AVFrame *Frame = nullptr;
    ~bs_retained_display_frame() {
        av_frame_free(&Frame);
    }
};

extern "C" void bs_retained_display_frame_free(bs_retained_display_frame *f) {
    try {
        delete f;
    } catch (...) {
    }
}

static void WriteDisplayFrame(const AVFrame *F, const bs_frame_props &Props, uint64_t Budget, bs_display_frame *out) {
    *out = {{F->data[0], F->data[1]}, {F->linesize[0], F->linesize[1]},
            F->width, F->height, F->format == AV_PIX_FMT_P010LE ? 10 : 8,
            bs_rust_sws_colorspace(Props.colorspace, F->height),
            IsFullRange(F) ? 1 : 0, Props.primaries, Props.transfer, {}, Budget,
            Props.interlaced_frame, Props.top_field_first, Props.colorspace,
            Props.max_cll, Props.max_fall, Props.mastering_max_nits, Props.rotation_deg};
    std::copy_n(sws_getCoefficients(out->matrix), 4, out->coefficients);
}

struct AvFrameDeleter {
    void operator()(AVFrame *p) const noexcept {
        av_frame_free(&p);
    }
};

template <typename AllocFn>
static std::unique_ptr<bs_retained_display_frame> CloneRetainedDisplayFrameWith(
    const AVFrame *F, AllocFn &&alloc_fn) {
    if (!F)
        throw BestSourceException("cannot retain null frame");
    std::unique_ptr<AVFrame, AvFrameDeleter> Cloned(av_frame_clone(F));
    if (!Cloned)
        throw BestSourceException("failed to clone display frame");
    std::unique_ptr<bs_retained_display_frame> Retained = alloc_fn();
    if (!Retained)
        throw std::bad_alloc();
    Retained->Frame = Cloned.release();
    return Retained;
}

static std::unique_ptr<bs_retained_display_frame> CloneRetainedDisplayFrame(const AVFrame *F) {
    return CloneRetainedDisplayFrameWith(
        F, []() { return std::make_unique<bs_retained_display_frame>(); });
}

extern "C" int bs_video_get_frame_d3d11_retained(bs_video *v, int64_t n, int playback, bs_display_frame *out,
                                                   bs_retained_display_frame **retained_out,
                                                   char *err, size_t err_len) {
    if (retained_out)
        *retained_out = nullptr;
    if (!v || !v->Src || !out) {
        SetErr(err, err_len, "null D3D11VA argument");
        return BS_ERR;
    }
    const int rc = Guard(err, err_len, [&]() -> int {
        ScopedVideoCacheProbe VideoProbe;
        const BSVideoProperties &VP = v->Src->GetVideoProperties();
        if (n < 0 || n >= VP.NumFrames) {
            SetErr(err, err_len, "D3D11VA frame index out of range");
            return BS_ERR;
        }
        ThrowIfD3D11ProfileUnsupported(VP.VF, v->CodecId, VP.Width, VP.Height);
        if (v->D3D11 && !IsD3D11DeviceHealthy(v->D3D11)) {
            InvalidateSharedD3D11IfRemoved(v->D3D11);
            v->CloseDisplay();
        }
        const bool ActivatingD3D11 = !v->ActiveDecoderIsD3D11;
        if (!v->D3D11) {
            if (v->D3D11DeviceInitFailed)
                throw BestSourceHWDecoderException("D3D11VA is disabled for this file");
            v->D3D11 = GetOrCreateSharedD3D11Device();
            if (!v->D3D11) {
                v->D3D11DeviceInitFailed = true;
                throw BestSourceHWDecoderException("could not create a D3D11VA video device");
            }
            v->DisplayBudget.Open(v->D3D11);
            v->LastDisplayFrame = -1;
            v->ResetDecoder = true;
            v->ActiveDecoderIsD3D11 = true;
        } else if (!v->ActiveDecoderIsD3D11) {
            v->LastDisplayFrame = -1;
            v->ResetDecoder = true;
            v->ActiveDecoderIsD3D11 = true;
        }
        if (ActivatingD3D11) {
            // D3D11VA matches seek anchors by PTS and does not read back or hash PreRoll frames;
            // keeping PreRoll=0 prevents seeking past a keyframe in [n-20, n] back an extra GOP.
            v->Src->SetSeekPreRoll(0);
        }
        v->EnsurePtsMonotonicChecked();
        const auto &TargetInfo = v->Src->GetFrameInfo(n);
        const auto Previous = playback ? v->LastDisplayFrame : -1;
        v->LastDisplayFrame = -1;
        ScopedDisplayDecoder Scope(v->D3D11, v->ResetDecoder, Previous,
                                   nullptr, TargetInfo.PTS, v->AllPtsStrictlyIncreasing, v);
        v->DisplayFrame.reset();
        v->DisplayFrame.reset(v->Src->GetFrame(n));
        if (!v->DisplayFrame)
            throw BestSourceHWDecoderException("D3D11VA failed to decode the requested indexed frame");
        const AVFrame *F = v->DisplayFrame->GetAVFrame();
        if (!F || !F->data[0] || !F->data[1])
            throw BestSourceHWDecoderException("D3D11VA returned an empty frame");
        const auto &Indexed = v->Src->GetFrameInfo(n);
        if (!bs_rust_validate_d3d11_frame(F->pts, Indexed.PTS, F->width, F->height,
                                          Indexed.Width, Indexed.Height, F->format, Indexed.Format))
            throw BestSourceHWDecoderException("D3D11VA frame timing or format differs from the software index");
        const BSVideoProperties &P = v->Src->GetVideoProperties();
        v->LastFrameProps = PopulateFrameProps(F, &v->StreamMeta, &P);
        const uint64_t Budget = v->DisplayBudget.Query(F);
        if (retained_out) {
            auto Retained = CloneRetainedDisplayFrame(F);
            WriteDisplayFrame(Retained->Frame, v->LastFrameProps, Budget, out);
            *retained_out = Retained.release();
        } else {
            WriteDisplayFrame(F, v->LastFrameProps, Budget, out);
        }
        v->LastDisplayFrame = n;
        return BS_OK;
    });
    if (rc != BS_OK && rc != BS_CANCELLED && v && v->D3D11) {
        try {
            if (!IsD3D11DeviceHealthy(v->D3D11)) {
                InvalidateSharedD3D11IfRemoved(v->D3D11);
                v->CloseDisplay();
            } else {
                // Keep D3D11 device and staging texture alive so later seeks/playback stay on hardware.
                v->ResetHardwareRequestState();
            }
        } catch (...) {
        }
    }
    return rc;
}

extern "C" int bs_video_get_frame_d3d11(bs_video *v, int64_t n, int playback, bs_display_frame *out,
                                         char *err, size_t err_len) {
    return bs_video_get_frame_d3d11_retained(v, n, playback, out, nullptr, err, err_len);
}

static bool PlanarPropsMatch(int p_width, int p_height, int p_ss_w, int p_ss_h, const BSVideoFormat &p_vf,
                             int f_width, int f_height, int f_ss_w, int f_ss_h, const BSVideoFormat &f_vf) noexcept {
    return f_width == p_width && f_height == p_height && f_ss_w == p_ss_w && f_ss_h == p_ss_h &&
           f_vf.ColorFamily == p_vf.ColorFamily && f_vf.Bits == p_vf.Bits &&
           f_vf.Alpha == p_vf.Alpha && f_vf.Float == p_vf.Float &&
           f_vf.SubSamplingW == p_vf.SubSamplingW && f_vf.SubSamplingH == p_vf.SubSamplingH;
}

extern "C" int bs_video_get_frame_planar(bs_video *v, int64_t n, uint8_t *const dst[3], const ptrdiff_t stride[3],
                                         char *err, size_t err_len) {
    if (!v || !v->Src || !dst || !stride || !dst[0] || stride[0] < 0 || stride[1] < 0 || stride[2] < 0) {
        SetErr(err, err_len, "null argument");
        return BS_ERR;
    }
    return Guard(err, err_len, [&]() -> int {
        v->SwitchToSoftwareBackend();
        const BSVideoProperties &P = v->Src->GetVideoProperties();
        if (P.VF.Bits <= 0 || P.VF.Bits > 64)
            throw BestSourceException("unsupported planar bit depth");
        const int bps = (P.VF.Bits <= 8) ? 1 : (P.VF.Bits <= 16) ? 2 : (P.VF.Bits <= 32) ? 4 : 8;
        const ptrdiff_t need_y = static_cast<ptrdiff_t>(P.SSModWidth) * bps;
        if (stride[0] < need_y)
            throw BestSourceException("planar Y stride too small");
        if (P.VF.ColorFamily != 1) {
            const int cw = P.SSModWidth >> std::clamp(P.VF.SubSamplingW, 0, 4);
            const ptrdiff_t need_uv = static_cast<ptrdiff_t>(cw) * bps;
            if (!dst[1] || !dst[2] || stride[1] < need_uv || stride[2] < need_uv)
                throw BestSourceException("planar chroma buffer or stride invalid");
        }
        ScopedDisplayDecoder Scope(nullptr, v->ResetDecoder);
        std::unique_ptr<BestVideoFrame> Frame(v->Src->GetFrame(n));
        if (!Frame)
            throw BestSourceException("failed to decode frame " + std::to_string(n));
        if (!PlanarPropsMatch(P.Width, P.Height, P.SSModWidth, P.SSModHeight, P.VF,
                              Frame->Width, Frame->Height, Frame->SSModWidth, Frame->SSModHeight, Frame->VF)) {
            throw BestSourceException("frame " + std::to_string(n) + " dimensions or format differ from stream properties");
        }
        v->LastFrameProps = PopulateFrameProps(Frame->GetAVFrame(), &v->StreamMeta, &P);
        uint8_t *D[3] = {dst[0], dst[1] ? dst[1] : dst[0], dst[2] ? dst[2] : dst[0]};
        ptrdiff_t S[3] = {stride[0], stride[1], stride[2]};
        if (!Frame->ExportAsPlanar(D, S))
            throw BestSourceException("frame " + std::to_string(n) + " has an unsupported pixel format");
        return BS_OK;
    });
}

extern "C" int bs_audio_open(const char *path_utf8, int track, int threads, int cache_mode,
                             const char *cache_path_utf8, bs_progress_cb progress, void *progress_user,
                             bs_audio **out, char *err, size_t err_len) {
    if (!out || !path_utf8) {
        SetErr(err, err_len, "null argument");
        return BS_ERR;
    }
    *out = nullptr;
    ProgressCtx Ctx{progress, progress_user};
    int R = Guard(err, err_len, [&]() -> int {
        ScopedAudioProbe AudioProbe;
        auto A = std::make_unique<bs_audio>();
        A->Src = std::make_unique<BestAudioSource>(CreateProbablyUTF8Path(path_utf8), track, -1, ThreadsOf(threads),
                                                   cache_mode, CachePathOf(cache_path_utf8), nullptr, 0.0,
                                                   MakeProgress(Ctx));
        ProbeBestAudioDownmixInfo(A.get());
        *out = A.release();
        return BS_OK;
    });
    if (R != BS_OK && Ctx.Cancelled) {
        SetErr(err, err_len, "indexing cancelled");
        return BS_CANCELLED;
    }
    return R;
}

extern "C" int bs_audio_open_cached(const char *path_utf8, int track, int threads, int cache_mode,
                                    const char *cache_path_utf8, bs_audio **out, char *err, size_t err_len) {
    if (!out || !path_utf8) {
        SetErr(err, err_len, "null argument");
        return BS_ERR;
    }
    *out = nullptr;
    return Guard(err, err_len, [&]() -> int {
        ScopedCacheOnlyGuard CacheGuard(true);
        ScopedAudioProbe AudioProbe;
        auto A = std::make_unique<bs_audio>();
        A->Src = std::make_unique<BestAudioSource>(CreateProbablyUTF8Path(path_utf8), track, -1, ThreadsOf(threads),
                                                   cache_mode, CachePathOf(cache_path_utf8), nullptr, 0.0, nullptr);
        ProbeBestAudioDownmixInfo(A.get());
        *out = A.release();
        return BS_OK;
    });
}

extern "C" void bs_audio_close(bs_audio *a) {
    try {
        delete a;
    } catch (...) {
    }
}

extern "C" void bs_audio_set_cancel(bs_audio *a, bs_cancel_cb cb, void *user) {
    if (!a || !a->Src)
        return;
    try {
        a->CancelCb = cb;
        a->CancelUser = user;
        if (cb)
            a->Src->SetCancellationCallback([a]() { return a->CancelCb && a->CancelCb(a->CancelUser) != 0; });
        else
            a->Src->SetCancellationCallback(nullptr);
    } catch (...) {
    }
}

extern "C" void bs_audio_get_props(const bs_audio *a, bs_audio_props *o) {
    if (!a || !a->Src || !o)
        return;
    try {
        const BSAudioProperties &P = a->Src->GetAudioProperties();
        o->track = a->Src->GetTrack();
        o->sample_rate = P.SampleRate;
        o->channels = P.Channels;
        o->bits_per_sample = P.BitsPerSample;
        o->bytes_per_sample = P.AF.BytesPerSample;
        o->is_float = P.AF.Float ? 1 : 0;
        o->num_samples = P.NumSamples;
        o->num_frames = P.NumFrames;
        o->start_time = P.StartTime - PositiveFileStartSec(P.FileStartTime, P.FileTimeBase);
        o->channel_layout = P.ChannelLayout;
        o->has_downmix_info = a->HasDownmixInfo;
        o->center_mix_level = a->CenterMixLevel;
        o->surround_mix_level = a->SurroundMixLevel;
        o->lfe_mix_level = a->LfeMixLevel;
    } catch (...) {
        *o = {};
    }
}

extern "C" int bs_audio_get_packed(bs_audio *a, uint8_t *dst, int64_t start, int64_t count, char *err,
                                   size_t err_len) {
    if (!a || !a->Src || !dst) {
        SetErr(err, err_len, "null argument");
        return BS_ERR;
    }
    if (count < 0) {
        SetErr(err, err_len, "negative sample count");
        return BS_ERR;
    }
    return Guard(err, err_len, [&]() -> int {
        a->Src->GetPackedAudio(dst, start, count);
        return BS_OK;
    });
}

/* ---------------------------------------------------------------------------------------------- */
/* Quick, index-free video                                                                          */
/* ---------------------------------------------------------------------------------------------- */


extern "C" int bs_scan_packets(const char *path, int track, bs_packet_cb cb, void *user,
                               int *time_num, int *time_den, int64_t *duration_ns, int *trusted,
                               char *err, size_t err_len) {
    if (!path || !cb || !time_num || !time_den || !duration_ns || !trusted) {
        SetErr(err, err_len, "null argument");
        return BS_ERR;
    }
    return Guard(err, err_len, [&]() -> int {
        static constexpr int kScanIoBufferBytes = 512 * 1024;
        SequentialFileIo io;
        AVFormatContext *input = nullptr;
        if (io.TryOpenRegular(path, kScanIoBufferBytes)) {
            input = avformat_alloc_context();
            if (!input)
                throw BestSourceException("cannot allocate format context for packet indexing");
            input->pb = io.Pb;
            input->flags |= AVFMT_FLAG_CUSTOM_IO;
        }
        if (OpenInputWithMpegtsResync(&input, path) < 0)
            throw BestSourceException("cannot open the container for packet indexing");
        const auto close = [](AVFormatContext *ctx) { avformat_close_input(&ctx); };
        const std::unique_ptr<AVFormatContext, decltype(close)> context(input, close);
        if (input->nb_streams == 0 || track >= static_cast<int>(input->nb_streams) ||
            (track >= 0 && (!input->streams[track] || !input->streams[track]->codecpar ||
                            input->streams[track]->codecpar->width <= 0))) {
            ScopedVideoCacheProbe VideoProbe;
            bs_shim_hooks::ProbeStreamInfo(input);
        }
        if (track < 0 || static_cast<unsigned>(track) >= input->nb_streams)
            throw BestSourceException("no video stream for packet indexing");
        const AVStream *stream = input->streams[track];
        if (!stream || !stream->codecpar)
            throw BestSourceException("invalid video stream for packet indexing");
        for (unsigned s = 0; s < input->nb_streams; ++s) {
            if (s != static_cast<unsigned>(track) && input->streams[s])
                input->streams[s]->discard = AVDISCARD_ALL;
        }
        *time_num = stream->time_base.num;
        *time_den = stream->time_base.den;
        const char *fmt_name = (input->iformat && input->iformat->name) ? input->iformat->name : "";
        const auto container = std::string(fmt_name);
        const auto codec = stream->codecpar->codec_id;
        *trusted = (container == "matroska,webm" || container == "mov,mp4,m4a,3gp,3g2,mj2") &&
                   (codec == AV_CODEC_ID_H264 || codec == AV_CODEC_ID_HEVC ||
                    codec == AV_CODEC_ID_AV1 || codec == AV_CODEC_ID_VP9) &&
                   (stream->codecpar->field_order == AV_FIELD_UNKNOWN ||
                    stream->codecpar->field_order == AV_FIELD_PROGRESSIVE);
        *duration_ns = input->duration > 0 ?
            av_rescale_q(input->duration, AV_TIME_BASE_Q, AVRational{1, 1000000000}) : 0;
        const auto free_packet = [](AVPacket *p) { av_packet_free(&p); };
        const std::unique_ptr<AVPacket, decltype(free_packet)> packet(av_packet_alloc(), free_packet);
        if (!packet)
            throw BestSourceException("cannot allocate the packet index reader");
        int64_t first_video_pts = AV_NOPTS_VALUE;
        int64_t last_video_pts = AV_NOPTS_VALUE;
        int64_t last_video_duration = 0;
        int rc = 0;
        int read_errors = 0;
        for (;;) {
            const int64_t prev_pos = input->pb ? avio_tell(input->pb) : -1;
            rc = av_read_frame(input, packet.get());
            if (rc >= 0) {
                read_errors = 0;
                const bool video = packet->stream_index == track;
                if (video && packet->pts != AV_NOPTS_VALUE) {
                    if (first_video_pts == AV_NOPTS_VALUE || packet->pts < first_video_pts)
                        first_video_pts = packet->pts;
                    if (packet->pts >= last_video_pts) {
                        last_video_pts = packet->pts;
                        last_video_duration = packet->duration;
                    }
                }
                if (video && (packet->flags & (AV_PKT_FLAG_DISCARD | AV_PKT_FLAG_CORRUPT)))
                    *trusted = 0;
                if (cb(user, packet->pts, packet->dts, packet->pos,
                       video ? !!(packet->flags & AV_PKT_FLAG_KEY) : -1))
                    return BS_CANCELLED;
                av_packet_unref(packet.get());
                continue;
            }
            if (rc == AVERROR_EOF)
                break;
            if (!bs_shim_hooks::ShouldRetryReadPacket(input, rc, prev_pos, read_errors))
                break;
            *trusted = 0;
            av_packet_unref(packet.get());
        }
        if (stream->time_base.num > 0 && stream->time_base.den > 0) {
            int64_t origin_pts =
                PositiveFileStartPts(input->start_time, AV_TIME_BASE_Q, stream->time_base);
            if (first_video_pts != AV_NOPTS_VALUE && first_video_pts > origin_pts)
                origin_pts = first_video_pts;
            if (last_video_pts != AV_NOPTS_VALUE && last_video_duration > 0 &&
                last_video_pts <= INT64_MAX - last_video_duration) {
                const int64_t end_pts = last_video_pts + last_video_duration;
                const int64_t span_pts = end_pts > origin_pts ? (end_pts - origin_pts) : 0;
                *duration_ns = std::max<int64_t>(
                    0, av_rescale_q(span_pts, stream->time_base, AVRational{1, 1000000000}));
            }
        }
        if (*duration_ns < 0)
            *duration_ns = 0;
        if (rc != AVERROR_EOF)
            throw BestSourceException("container read failed during packet indexing");
        return BS_OK;
    });
}

static const AVCodecParameters *FindVideoStreamCodecPar(const AVFormatContext *input, int track) noexcept {
    if (!input || !input->streams)
        return nullptr;
    for (unsigned i = 0; i < input->nb_streams; ++i) {
        const AVStream *s = input->streams[i];
        const AVCodecParameters *p = s ? s->codecpar : nullptr;
        if (!p || p->codec_type != AVMEDIA_TYPE_VIDEO || (s->disposition & AV_DISPOSITION_ATTACHED_PIC))
            continue;
        if (track < 0 ? ++track != 0 : i != static_cast<unsigned>(track))
            continue;
        return p;
    }
    return nullptr;
}

extern "C" int bs_verify_video_meta(const char *path, int track, int *width, int *height,
                                    const char **codec, char *err, size_t err_len) {
    if (!path || !width || !height || !codec) {
        SetErr(err, err_len, "null argument");
        return BS_ERR;
    }
    return Guard(err, err_len, [&]() -> int {
        AVFormatContext *input = nullptr;
        if (OpenInputWithMpegtsResync(&input, path) < 0)
            throw BestSourceException("cannot open the container for video verification");
        const auto close = [](AVFormatContext *ctx) { avformat_close_input(&ctx); };
        const std::unique_ptr<AVFormatContext, decltype(close)> context(input, close);
        if (bs_shim_hooks::ProbeStreamInfo(input) < 0)
            throw BestSourceException("cannot inspect streams for video verification");
        if (const AVCodecParameters *p = FindVideoStreamCodecPar(input, track)) {
            *width = p->width;
            *height = p->height;
            *codec = avcodec_get_name(p->codec_id);
            return BS_OK;
        }
        throw BestSourceException("video track for verification was not found");
    });
}

extern "C" size_t bs_partial_index_read(const bs_partial_index *index, size_t start,
                                        int64_t *pts, uint8_t *keys, size_t capacity) {
    if (!index || !index->Data || !pts || !keys || capacity == 0)
        return 0;
    try {
        const auto &data = index->Data;
        std::lock_guard<std::mutex> lock(data->Mu);
        if (start >= data->Pts.size())
            return 0;
        const size_t count = std::min(capacity, data->Pts.size() - start);
        auto key = std::lower_bound(data->Keyframes.begin(), data->Keyframes.end(), static_cast<int64_t>(start));
        for (size_t i = 0; i < count; ++i) {
            pts[i] = data->Pts[start + i];
            keys[i] = key != data->Keyframes.end() && *key == static_cast<int64_t>(start + i);
            if (keys[i])
                ++key;
        }
        return count;
    } catch (...) {
        return 0;
    }
}

extern "C" int bs_partial_index_append(bs_partial_index *index, size_t start, const int64_t *pts,
                                       size_t count, const int64_t *keys, size_t key_count) {
    if (!index || !index->Data || (count > 0 && !pts) || (key_count > 0 && !keys))
        return BS_ERR;
    return Guard(nullptr, 0, [&]() -> int {
        const auto &data = index->Data;
        std::lock_guard<std::mutex> lock(data->Mu);
        if (data->Pts.size() != start)
            return BS_ERR;
        bool inc = data->StrictlyIncreasing;
        int64_t prev = data->Pts.empty() ? 0 : data->Pts.back();
        bool has_prev = !data->Pts.empty();
        for (size_t i = 0; i < count && inc; ++i) {
            const int64_t p = pts[i];
            inc = p != AV_NOPTS_VALUE && (!has_prev || p > prev);
            prev = p;
            has_prev = true;
        }
        data->StrictlyIncreasing = inc;
        data->Pts.insert(data->Pts.end(), pts, pts + count);
        data->Keyframes.insert(data->Keyframes.end(), keys, keys + key_count);
        return BS_OK;
    });
}

extern "C" int bs_partial_index_replace(bs_partial_index *index, const int64_t *pts, size_t count,
                                        const int64_t *keys, size_t key_count) {
    if (!index || !index->Data || (count > 0 && !pts) || (key_count > 0 && !keys))
        return BS_ERR;
    return Guard(nullptr, 0, [&]() -> int {
        std::vector<int64_t> timestamps(pts, pts + count);
        std::vector<int64_t> keyframes(keys, keys + key_count);
        const bool inc = IsPtsStrictlyIncreasing(timestamps);
        std::lock_guard<std::mutex> lock(index->Data->Mu);
        index->Data->Pts.swap(timestamps);
        index->Data->Keyframes.swap(keyframes);
        index->Data->StrictlyIncreasing = inc;
        return BS_OK;
    });
}

extern "C" int bs_partial_index_strictly_increasing(const bs_partial_index *index) {
    if (!index || !index->Data)
        return 0;
    try {
        std::lock_guard<std::mutex> lock(index->Data->Mu);
        return (!index->Data->Pts.empty() && index->Data->StrictlyIncreasing) ? 1 : 0;
    } catch (...) {
        return 0;
    }
}

struct bs_stream_audio {
    std::unique_ptr<LWAudioDecoder> decoder;
    std::filesystem::path source_path;
    int track_arg = -1;
    AVFrame *frame = nullptr;
    AVFrame *next_frame = nullptr;
    AVSampleFormat format = AV_SAMPLE_FMT_NONE;
    int channels = 0;
    int sample_rate = 0;
    int offset = 0;
    int64_t preroll = 0;
    AVRational time_base = {};
    int64_t pts_origin = 0;
    int64_t first_sample = 0;
    int64_t seek_floor = 0;
    int64_t packet_anchor = 0;
    int packet_samples = 0;
    int64_t packet_pts_offset = 0;
    int64_t cur_sample = 0;
    int64_t total_samples = 0;
    bool pos_known = false;
    bool seek_unsupported = false;
    bool eof_known = false;
    int64_t eof_sample = 0;
    bool video_anchor_probed = false;
    bool has_video_anchor = false;
    int64_t video_anchor_pts = 0;
    AVRational video_anchor_tb = {0, 1};

    void EnsureVideoAnchorProbed() noexcept {
        if (video_anchor_probed)
            return;
        video_anchor_probed = true;
        try {
            ScopedVideoCacheProbe VideoProbe;
            const std::map<std::string, std::string> opts;
            LWVideoDecoder vdec(source_path, false, std::nullopt, -1, 0, 0, opts);
            LWVideoProperties vp{};
            vdec.GetVideoProperties(vp);
            if (vp.TimeBase.Num > 0 && vp.TimeBase.Den > 0) {
                if (AVFrame *vf = vdec.GetNextFrame()) {
                    const int64_t vpts =
                        vf->pts != AV_NOPTS_VALUE ? vf->pts : vf->best_effort_timestamp;
                    av_frame_free(&vf);
                    if (vpts != AV_NOPTS_VALUE) {
                        has_video_anchor = true;
                        video_anchor_pts = vpts;
                        video_anchor_tb = AVRational{static_cast<int>(vp.TimeBase.Num),
                                                     static_cast<int>(vp.TimeBase.Den)};
                    }
                }
            }
        } catch (...) {
            has_video_anchor = false;
        }
    }

    LWAudioProperties OpenAndPrimeDecoder() {
        av_frame_free(&frame);
        av_frame_free(&next_frame);
        offset = 0;
        EnsureVideoAnchorProbed();
        const std::map<std::string, std::string> options;
        decoder = std::make_unique<LWAudioDecoder>(source_path, track_arg, 2, options, 0.0);
        LWAudioProperties stream = {};
        decoder->GetAudioProperties(stream);
        if (stream.TimeBase.Num <= 0 || stream.TimeBase.Den <= 0)
            throw BestSourceException("invalid audio time base");
        frame = NextFrameOrThrow();
        const AVFrame *f = frame;
        if (!f || f->sample_rate <= 0 || f->ch_layout.nb_channels <= 0)
            throw BestSourceException("audio stream has no usable first frame");
        if (stream.NumSamples <= 0 && stream.Duration > 0) {
            stream.NumSamples = av_rescale_q(stream.Duration,
                                             AVRational{stream.TimeBase.Num, stream.TimeBase.Den},
                                             AVRational{1, f->sample_rate});
        }
        format = static_cast<AVSampleFormat>(f->format);
        channels = f->ch_layout.nb_channels;
        sample_rate = f->sample_rate;
        const auto packed = av_get_packed_sample_fmt(format);
        if (packed != AV_SAMPLE_FMT_U8 && packed != AV_SAMPLE_FMT_S16 &&
            packed != AV_SAMPLE_FMT_S32 && packed != AV_SAMPLE_FMT_FLT && packed != AV_SAMPLE_FMT_DBL)
            throw BestSourceException("unsupported streaming audio sample format");
        time_base = AVRational{stream.TimeBase.Num, stream.TimeBase.Den};
        const int64_t file_origin = PositiveFileStartPts(
            stream.FileStartTime,
            AVRational{static_cast<int>(stream.FileTimeBase.Num),
                       static_cast<int>(stream.FileTimeBase.Den)},
            AVRational{1, sample_rate});
        pts_origin = has_video_anchor
                         ? av_rescale_q(video_anchor_pts, video_anchor_tb, AVRational{1, sample_rate})
                         : file_origin;
        const int64_t file_start_samples =
            (stream.FileStartTime != AV_NOPTS_VALUE && stream.FileTimeBase.Num > 0 &&
             stream.FileTimeBase.Den > 0)
                ? av_rescale_q(stream.FileStartTime,
                               AVRational{static_cast<int>(stream.FileTimeBase.Num),
                                          static_cast<int>(stream.FileTimeBase.Den)},
                               AVRational{1, sample_rate})
                : 0;
        int64_t raw_first = FrameSample(f);
        if (raw_first == AV_NOPTS_VALUE)
            throw BestSourceException("first audio presentation timestamp is unavailable");
        int64_t raw_rel_file = RawFrameSample(f) - file_start_samples;
        if (file_start_samples > 0 && raw_rel_file < 0 && raw_rel_file >= -4) {
            // Absorb sub-tick rounding between container start_time (AV_TIME_BASE) and stream time_base.
            if (!has_video_anchor)
                pts_origin += raw_rel_file;
            raw_first = FrameSample(f);
            raw_rel_file = 0;
        }
        first_sample = raw_first;
        seek_floor = raw_first;
        preroll = raw_first;
        packet_anchor = raw_first + f->nb_samples;
        while (AVFrame *peek = NextFrameOrThrow()) {
            if (MatchesStreamFormat(peek)) {
                next_frame = peek;
                break;
            }
            av_frame_free(&peek);
        }
        if (next_frame) {
            const auto second = FrameSample(next_frame);
            const auto tick = av_rescale_q(1, time_base, AVRational{1, sample_rate});
            if (raw_rel_file < 0 && f->nb_samples < next_frame->nb_samples &&
                -raw_rel_file <= (next_frame->nb_samples - f->nb_samples) + std::max<int64_t>(tick, 0)) {
                // Muxed Opus/AAC codec priming sets a negative initial PTS even though the decoder
                // already trimmed priming samples; anchor sample 0 at container origin while keeping A/V shift.
                first_sample = file_start_samples - pts_origin;
                seek_floor = std::min(raw_first, first_sample);
                preroll = first_sample;
                packet_anchor = first_sample + f->nb_samples;
            }
            if (second != AV_NOPTS_VALUE) {
                // Codec priming may shorten the first decoded frame while its
                // PTS still describes the full packet. Keep sample zero on the
                // sequential decoder's origin when seeking to later packets.
                packet_pts_offset = second - packet_anchor;
                packet_samples = next_frame->nb_samples;
            }
        }
        cur_sample = 0;
        total_samples = stream.NumSamples;
        pos_known = true;
        return stream;
    }

    void AdvanceSamplesTo(int64_t target) {
        if (target <= cur_sample) {
            pos_known = true;
            return;
        }
        int64_t delta = target - cur_sample;
        pos_known = false;
        if (preroll > 0) {
            const int64_t skip_zeros = std::min(delta, preroll);
            preroll -= skip_zeros;
            delta -= skip_zeros;
        }
        while (delta > 0 && frame) {
            const AVFrame *f = frame;
            if (!MatchesStreamFormat(f) || f->nb_samples <= offset) {
                AdvanceFrame();
                continue;
            }
            if (preroll < 0) {
                const auto skip_pre =
                    std::min<int64_t>(f->nb_samples - offset, -preroll);
                offset += static_cast<int>(skip_pre);
                preroll += skip_pre;
                if (offset >= f->nb_samples) {
                    AdvanceFrame();
                    continue;
                }
            }
            const int64_t avail = static_cast<int64_t>(f->nb_samples - offset);
            const int64_t take = std::min(delta, avail);
            offset += static_cast<int>(take);
            delta -= take;
            if (offset == f->nb_samples)
                AdvanceFrame();
        }
        if (frame || delta == 0) {
            cur_sample = target;
            pos_known = true;
        } else {
            cur_sample = target - delta;
            pos_known = true;
            eof_known = true;
            eof_sample = cur_sample;
        }
    }

    int64_t RawFrameSample(const AVFrame *f) const {
        const auto pts = f->pts == AV_NOPTS_VALUE ? f->best_effort_timestamp : f->pts;
        return pts == AV_NOPTS_VALUE ? pts : av_rescale_q(pts, time_base, AVRational{1, sample_rate});
    }

    int64_t FrameSample(const AVFrame *f) const {
        const int64_t raw = RawFrameSample(f);
        return raw == AV_NOPTS_VALUE ? raw : raw - pts_origin;
    }

    int64_t NormalizedSeekStart(const AVFrame *f) const {
        int64_t start = FrameSample(f);
        if (start == AV_NOPTS_VALUE)
            return AV_NOPTS_VALUE;
        if (start > seek_floor) {
            start -= packet_pts_offset;
            // Matroska can round both anchor and seeked PTS to milliseconds.
            // Recover the sample position when the packet size is consistent.
            const auto tick = av_rescale_q(1, time_base, AVRational{1, sample_rate});
            if (tick > 1 && packet_samples > 0 && f->nb_samples == packet_samples) {
                const int64_t from_anchor = std::max<int64_t>(0, start - packet_anchor);
                const int64_t snapped = ((from_anchor + packet_samples / 2) /
                                         packet_samples) * packet_samples + packet_anchor;
                if (std::abs(snapped - start) <= tick)
                    start = snapped;
            }
        }
        return start;
    }

    bool MatchesStreamFormat(const AVFrame *f) const {
        return f && f->format == format && f->ch_layout.nb_channels == channels &&
               f->sample_rate == sample_rate && f->nb_samples > 0;
    }

    AVFrame *NextFrameOrThrow() {
        if (!decoder)
            return nullptr;
        AVFrame *f = nullptr;
        try {
            f = decoder->GetNextFrame();
        } catch (const std::exception &ex) {
            throw BestSourceException(
                ex.what() && ex.what()[0] ? ex.what() : "audio frame decode failed");
        } catch (...) {
            throw BestSourceException("audio frame decode failed");
        }
        if (!f) {
            const int ec = decoder->LastErrorCode();
            if (ec != 0) {
                char errbuf[AV_ERROR_MAX_STRING_SIZE]{};
                av_strerror(ec, errbuf, sizeof(errbuf));
                const char *prefix = (ec == AVERROR_INVALIDDATA)
                                         ? "corrupt or truncated audio stream: "
                                         : "audio decode I/O error: ";
                throw BestSourceException(
                    errbuf[0] ? std::string(prefix) + errbuf
                              : std::string("audio decode failed"));
            }
        }
        return f;
    }

    void AdvanceFrame() {
        av_frame_free(&frame);
        while (true) {
            if (next_frame) {
                frame = next_frame;
                next_frame = nullptr;
            } else {
                frame = NextFrameOrThrow();
            }
            if (!frame)
                break;
            if (MatchesStreamFormat(frame))
                break;
            av_frame_free(&frame);
        }
        offset = 0;
    }

    ~bs_stream_audio() {
        av_frame_free(&frame);
        av_frame_free(&next_frame);
    }
};

extern "C" int bs_stream_audio_open_track(const char *path, int track, bs_stream_audio **out, bs_audio_props *props,
                                          char *err, size_t err_len) {
    if (!path || !out || !props) {
        SetErr(err, err_len, "null argument");
        return BS_ERR;
    }
    *out = nullptr;
    return Guard(err, err_len, [&]() -> int {
        ScopedAudioProbe probe;
        auto audio = std::make_unique<bs_stream_audio>();
        audio->source_path = CreateProbablyUTF8Path(path);
        audio->track_arg = track;
        const LWAudioProperties stream = audio->OpenAndPrimeDecoder();
        if (stream.NumSamples <= 0)
            throw BestSourceException("audio stream duration is unavailable");
        const AVFrame *f = audio->frame;
        const auto packed = av_get_packed_sample_fmt(audio->format);
        *props = {};
        props->track = audio->decoder->GetTrack();
        props->sample_rate = f->sample_rate;
        props->channels = audio->channels;
        props->bytes_per_sample = av_get_bytes_per_sample(packed);
        const int container_bits = props->bytes_per_sample * 8;
        props->is_float = packed == AV_SAMPLE_FMT_FLT || packed == AV_SAMPLE_FMT_DBL;
        if (props->is_float) {
            props->bits_per_sample = container_bits;
        } else {
            const int raw_bits = audio->decoder->GetCodecBitsPerSample();
            props->bits_per_sample =
                (raw_bits >= 8 && raw_bits <= container_bits) ? raw_bits : container_bits;
        }
        props->num_samples = stream.NumSamples;
        props->start_time =
            static_cast<double>(audio->first_sample) / static_cast<double>(audio->sample_rate);
        props->channel_layout = (f->ch_layout.order == AV_CHANNEL_ORDER_NATIVE) ? f->ch_layout.u.mask : 0;
        ExtractDownmixInfo(f, &props->has_downmix_info, &props->center_mix_level,
                           &props->surround_mix_level, &props->lfe_mix_level);
        *out = audio.release();
        return BS_OK;
    });
}

extern "C" void bs_stream_audio_close(bs_stream_audio *audio) {
    try {
        delete audio;
    } catch (...) {
    }
}

extern "C" int bs_stream_audio_seek(bs_stream_audio *audio, int64_t target, char *err, size_t err_len) {
    if (!audio || !audio->decoder || audio->sample_rate <= 0 ||
        audio->time_base.num <= 0 || audio->time_base.den <= 0) {
        SetErr(err, err_len, "null argument");
        return BS_ERR;
    }
    return Guard(err, err_len, [&]() -> int {
        if (target < 0)
            target = 0;
        if (audio->pos_known && target == audio->cur_sample)
            return BS_OK;

        if (audio->eof_known && target >= audio->eof_sample) {
            av_frame_free(&audio->frame);
            av_frame_free(&audio->next_frame);
            audio->offset = 0;
            audio->preroll = 0;
            audio->cur_sample = audio->eof_sample;
            audio->pos_known = true;
            return BS_OK;
        }

        const int64_t forward_limit = std::max<int64_t>(1, audio->sample_rate / 4);
        if (audio->pos_known && target > audio->cur_sample && audio->frame &&
            (audio->seek_unsupported || target - audio->cur_sample <= forward_limit)) {
            audio->AdvanceSamplesTo(target);
            return BS_OK;
        }

        auto reopen_and_advance = [&]() {
            ScopedAudioProbe probe;
            audio->OpenAndPrimeDecoder();
            audio->AdvanceSamplesTo(target);
        };

        if (audio->seek_unsupported) {
            reopen_and_advance();
            return BS_OK;
        }

        audio->pos_known = false;
        const AVRational samples = {1, audio->sample_rate};
        const int codec_preroll = audio->decoder->GetSeekPreroll();
        const int preroll =
            codec_preroll > 0 ? std::max(codec_preroll, audio->sample_rate / 12)
                              : audio->sample_rate / 16;
        const int64_t seek = std::max(audio->seek_floor, target - preroll);
        const int64_t seek_pts = av_rescale_q(seek + audio->pts_origin, samples, audio->time_base);

        enum class SeekOutcome { Ok, PastEnd, SeekFailed, MissingPts };
        auto seek_once = [&](bool use_video_anchors, int64_t &out_start) -> SeekOutcome {
            if (!audio->decoder->Seek(seek_pts, use_video_anchors))
                return SeekOutcome::SeekFailed;
            av_frame_free(&audio->frame);
            av_frame_free(&audio->next_frame);
            audio->offset = 0;
            audio->preroll = 0;
            audio->decoder->SetFrameNumber(0, 0);
            while (AVFrame *f = audio->NextFrameOrThrow()) {
                if (audio->MatchesStreamFormat(f)) {
                    audio->frame = f;
                    break;
                }
                av_frame_free(&f);
            }
            if (!audio->frame)
                return SeekOutcome::PastEnd;
            out_start = audio->NormalizedSeekStart(audio->frame);
            return out_start == AV_NOPTS_VALUE ? SeekOutcome::MissingPts : SeekOutcome::Ok;
        };

        auto is_overshoot = [&](SeekOutcome outcome, int64_t s) {
            return outcome == SeekOutcome::Ok && s > target && s > audio->seek_floor;
        };

        // Seek the audio track directly first to avoid multi-second video-GOP overshoot on Matroska;
        // fall back to video cues or linear decode from start when seek fails or overshoots.
        int64_t start = AV_NOPTS_VALUE;
        SeekOutcome res = seek_once(false, start);
        if (res == SeekOutcome::PastEnd && target >= audio->total_samples) {
            audio->cur_sample = target;
            audio->pos_known = true;
            return BS_OK;
        }
        if (res != SeekOutcome::Ok || is_overshoot(res, start)) {
            int64_t fallback_start = AV_NOPTS_VALUE;
            const SeekOutcome fb = seek_once(true, fallback_start);
            if (fb == SeekOutcome::Ok && !is_overshoot(fb, fallback_start)) {
                start = fallback_start;
                res = SeekOutcome::Ok;
            } else if (fb == SeekOutcome::PastEnd && target >= audio->total_samples) {
                audio->cur_sample = target;
                audio->pos_known = true;
                return BS_OK;
            } else if (res == SeekOutcome::SeekFailed || fb == SeekOutcome::SeekFailed ||
                       is_overshoot(res, start) || is_overshoot(fb, fallback_start) ||
                       res == SeekOutcome::MissingPts || fb == SeekOutcome::MissingPts ||
                       ((res == SeekOutcome::PastEnd || fb == SeekOutcome::PastEnd) &&
                        target < audio->total_samples)) {
                if (res == SeekOutcome::SeekFailed && fb == SeekOutcome::SeekFailed)
                    audio->seek_unsupported = true;
                reopen_and_advance();
                return BS_OK;
            } else {
                res = fb;
            }
        }
        if (res == SeekOutcome::PastEnd) {
            audio->cur_sample = target;
            audio->pos_known = true;
            return BS_OK;
        }
        if (res == SeekOutcome::MissingPts)
            throw BestSourceException("seeked audio presentation timestamp is unavailable");
        audio->preroll = start - target;
        audio->cur_sample = target;
        audio->pos_known = (target >= 0);
        return BS_OK;
    });
}

extern "C" int bs_stream_audio_read(bs_stream_audio *audio, uint8_t *dst, size_t frames,
                                    size_t *written, char *err, size_t err_len) {
    if (!audio || !written || (frames > 0 && !dst)) {
        SetErr(err, err_len, "null argument");
        return BS_ERR;
    }
    return Guard(err, err_len, [&]() -> int {
        *written = 0;
        const auto format = audio->format;
        const int bps = av_get_bytes_per_sample(format);
        if (bps <= 0 || audio->channels <= 0)
            throw BestSourceException("invalid streaming audio format");
        const auto bytes = static_cast<size_t>(bps);
        const auto channels = static_cast<size_t>(audio->channels);
        const auto stride = bytes * channels;
        if (audio->preroll > 0) {
            const size_t n = std::min(frames, static_cast<size_t>(audio->preroll));
            std::memset(dst, av_get_packed_sample_fmt(format) == AV_SAMPLE_FMT_U8 ? 128 : 0, n * stride);
            audio->preroll -= static_cast<int64_t>(n);
            *written += n;
        }
        while (*written < frames && audio->frame) {
            const AVFrame *f = audio->frame;
            if (!audio->MatchesStreamFormat(f) || f->nb_samples <= audio->offset) {
                audio->AdvanceFrame();
                continue;
            }
            if (audio->preroll < 0) {
                const auto skip = std::min<int64_t>(f->nb_samples - audio->offset, -audio->preroll);
                audio->offset += static_cast<int>(skip);
                audio->preroll += skip;
                if (audio->offset >= f->nb_samples) {
                    audio->AdvanceFrame();
                    continue;
                }
            }
            const size_t count = std::min(frames - *written, static_cast<size_t>(f->nb_samples - audio->offset));
            auto *out = dst + *written * stride;
            bs_rust_interleave_audio(const_cast<const uint8_t *const *>(f->extended_data),
                                     static_cast<size_t>(audio->offset), count, channels, bytes,
                                     av_sample_fmt_is_planar(format) ? 1 : 0, out);
            *written += count;
            audio->offset += static_cast<int>(count);
            if (audio->offset == f->nb_samples && *written < frames) {
                audio->AdvanceFrame();
            }
        }
        if (audio->pos_known)
            audio->cur_sample += static_cast<int64_t>(*written);
        return BS_OK;
    });
}

struct bs_quick {
    std::unique_ptr<LWVideoDecoder> Dec;
    std::filesystem::path SourcePath;
    int TrackArg = -1;
    int Threads = 0;
    LWVideoProperties VP = {};
    AVFrame *Last = nullptr; /* the frame returned for slot LastN */
    int64_t LastN = -1;
    bool LastExact = false;
    bool Linear = true;
    std::vector<int64_t> LinearPts;
    std::vector<int64_t> LinearKeys;
    bool LinearPtsOrdered = true;
    bool KeyframePreview = false;
    int64_t FirstPTS = 0;
    int Width = 0;
    int Height = 0;
    int Track = -1;
    std::shared_ptr<PartialIndexData> Partial;
    RgbaConverter Conv;
    AVBufferRef *D3D11 = nullptr;
    AVFrame *FallbackDisplayFrame = nullptr;
    std::unique_ptr<bs_quick> Display;
    DisplayMemoryBudget DisplayBudget;
    bs_frame_props StreamMeta{};
    bs_frame_props LastFrameProps{};
    int CodecId = AV_CODEC_ID_NONE;
    BSVideoFormat VF{};
    ~bs_quick() {
        Display.reset();
        av_buffer_unref(&D3D11);
        av_frame_free(&FallbackDisplayFrame);
        av_frame_free(&Last);
    }

    bool PrepareFallbackDisplayFrame(const AVFrame *Src) {
        if (!Src || Src->width <= 0 || Src->height <= 0 || !Src->data[0] || !Src->data[1] || !Src->data[2])
            return false;
        AVPixelFormat DstFmt = AV_PIX_FMT_NONE;
        if (Src->format == AV_PIX_FMT_YUV420P || Src->format == AV_PIX_FMT_YUVJ420P)
            DstFmt = AV_PIX_FMT_NV12;
        else if (Src->format == AV_PIX_FMT_YUV420P10LE)
            DstFmt = AV_PIX_FMT_P010LE;
        else
            return false;

        if (!FallbackDisplayFrame || FallbackDisplayFrame->format != DstFmt ||
            FallbackDisplayFrame->width != Src->width || FallbackDisplayFrame->height != Src->height) {
            av_frame_free(&FallbackDisplayFrame);
            AVFrame *F = av_frame_alloc();
            if (!F)
                return false;
            F->format = DstFmt;
            F->width = Src->width;
            F->height = Src->height;
            if (av_frame_get_buffer(F, 32) < 0) {
                av_frame_free(&F);
                return false;
            }
            FallbackDisplayFrame = F;
        }
        if (av_frame_make_writable(FallbackDisplayFrame) < 0)
            return false;

        const int W = Src->width;
        const int H = Src->height;
        const int CW = (W + 1) / 2;
        const int CH = (H + 1) / 2;
        if (DstFmt == AV_PIX_FMT_NV12) {
            for (int y = 0; y < H; ++y) {
                std::memcpy(FallbackDisplayFrame->data[0] +
                                static_cast<ptrdiff_t>(y) * FallbackDisplayFrame->linesize[0],
                            Src->data[0] + static_cast<ptrdiff_t>(y) * Src->linesize[0],
                            static_cast<size_t>(W));
            }
            for (int y = 0; y < CH; ++y) {
                const uint8_t *Su = Src->data[1] + static_cast<ptrdiff_t>(y) * Src->linesize[1];
                const uint8_t *Sv = Src->data[2] + static_cast<ptrdiff_t>(y) * Src->linesize[2];
                uint8_t *Duv = FallbackDisplayFrame->data[1] +
                               static_cast<ptrdiff_t>(y) * FallbackDisplayFrame->linesize[1];
                for (int x = 0; x < CW; ++x) {
                    Duv[2 * x] = Su[x];
                    Duv[2 * x + 1] = Sv[x];
                }
            }
        } else {
            auto read_u16 = [](const uint8_t *p) noexcept -> uint16_t {
                uint16_t v = 0;
                std::memcpy(&v, p, sizeof(v));
                return v;
            };
            auto write_u16 = [](uint8_t *p, uint16_t v) noexcept {
                std::memcpy(p, &v, sizeof(v));
            };
            for (int y = 0; y < H; ++y) {
                const uint8_t *Sy = Src->data[0] + static_cast<ptrdiff_t>(y) * Src->linesize[0];
                uint8_t *Dy = FallbackDisplayFrame->data[0] +
                              static_cast<ptrdiff_t>(y) * FallbackDisplayFrame->linesize[0];
                for (int x = 0; x < W; ++x) {
                    const uint16_t val = static_cast<uint16_t>((read_u16(Sy + static_cast<size_t>(x) * 2) & 0x3FFu) << 6);
                    write_u16(Dy + static_cast<size_t>(x) * 2, val);
                }
            }
            for (int y = 0; y < CH; ++y) {
                const uint8_t *Su = Src->data[1] + static_cast<ptrdiff_t>(y) * Src->linesize[1];
                const uint8_t *Sv = Src->data[2] + static_cast<ptrdiff_t>(y) * Src->linesize[2];
                uint8_t *Duv = FallbackDisplayFrame->data[1] +
                               static_cast<ptrdiff_t>(y) * FallbackDisplayFrame->linesize[1];
                for (int x = 0; x < CW; ++x) {
                    const uint16_t vu = static_cast<uint16_t>((read_u16(Su + static_cast<size_t>(x) * 2) & 0x3FFu) << 6);
                    const uint16_t vv = static_cast<uint16_t>((read_u16(Sv + static_cast<size_t>(x) * 2) & 0x3FFu) << 6);
                    write_u16(Duv + static_cast<size_t>(x) * 4, vu);
                    write_u16(Duv + static_cast<size_t>(x) * 4 + 2, vv);
                }
            }
        }
        while (FallbackDisplayFrame->nb_side_data > 0) {
            av_frame_remove_side_data(
                FallbackDisplayFrame,
                FallbackDisplayFrame->side_data[FallbackDisplayFrame->nb_side_data - 1]->type);
        }
        if (av_frame_copy_props(FallbackDisplayFrame, Src) < 0)
            return false;
        if (IsFullRange(Src))
            FallbackDisplayFrame->color_range = AVCOL_RANGE_JPEG;
        FallbackDisplayFrame->pts = Src->pts;
        FallbackDisplayFrame->best_effort_timestamp = Src->best_effort_timestamp;
        return true;
    }

    static int64_t PtsOf(const AVFrame *F) {
        if (F->pts != AV_NOPTS_VALUE)
            return F->pts;
        return F->best_effort_timestamp;
    }

    /* Slot (CFR frame number) of a timestamp, rounded to nearest. */
    int64_t SlotOf(int64_t Pts) const {
        if (Pts == AV_NOPTS_VALUE || VP.TimeBase.Den <= 0 || VP.FPS.Den <= 0)
            return LastN + 1;
        const long double Num = static_cast<long double>(Pts - FirstPTS) * VP.TimeBase.Num * VP.FPS.Num;
        const long double Den = static_cast<long double>(VP.TimeBase.Den) * VP.FPS.Den;
        return static_cast<int64_t>(Num / Den + (Num >= 0 ? 0.5L : -0.5L));
    }

    int64_t PtsDeltaForFrames(int64_t DeltaFrames) const {
        if (VP.FPS.Num <= 0 || VP.TimeBase.Num <= 0)
            return 0;
        const long double T = static_cast<long double>(DeltaFrames) * VP.FPS.Den * VP.TimeBase.Den /
                              (static_cast<long double>(VP.FPS.Num) * VP.TimeBase.Num);
        return static_cast<int64_t>(T + (T >= 0 ? 0.5L : -0.5L));
    }

    int64_t PtsOfSlot(int64_t N) const {
        return FirstPTS + PtsDeltaForFrames(N);
    }

    int64_t FrameDeltaForPts(int64_t DeltaPts) const {
        if (VP.TimeBase.Den <= 0 || VP.FPS.Den <= 0)
            return 0;
        const long double Num = static_cast<long double>(DeltaPts) * VP.TimeBase.Num * VP.FPS.Num;
        const long double Den = static_cast<long double>(VP.TimeBase.Den) * VP.FPS.Den;
        return static_cast<int64_t>(Num / Den + (Num >= 0 ? 0.5L : -0.5L));
    }

    void Keep(AVFrame *F, int64_t N, bool Exact) {
        av_frame_free(&Last);
        Last = F;
        LastN = N;
        LastExact = Exact;
    }

    struct PartialSnapshot {
        bool IsExact = false;
        bool StrictlyIncreasing = false;
        bool HasSkipMargin = false;
        int64_t TargetPts = AV_NOPTS_VALUE;
        int64_t MarginPts = AV_NOPTS_VALUE;
        int64_t PrevTargetPts = AV_NOPTS_VALUE;
        int64_t LastIndexedIdx = -1;
        int64_t LastIndexedPts = AV_NOPTS_VALUE;
        int64_t CandidateKfPts[8] = {};
        size_t NumCandidates = 0;
    };

    static PartialSnapshot Snapshot(int64_t N, const std::vector<int64_t> &pts, const std::vector<int64_t> &keys,
                                    bool strictly_increasing) {
        PartialSnapshot S;
        const size_t Count = pts.size();
        for (size_t Back = 0; Back < Count && Back < 16; Back++) {
            const size_t Idx = Count - 1 - Back;
            if (pts[Idx] != AV_NOPTS_VALUE) {
                S.LastIndexedIdx = static_cast<int64_t>(Idx);
                S.LastIndexedPts = pts[Idx];
                break;
            }
        }
        if (N >= 0 && static_cast<size_t>(N) < Count && pts[static_cast<size_t>(N)] != AV_NOPTS_VALUE) {
            S.IsExact = true;
            S.TargetPts = pts[static_cast<size_t>(N)];
            S.StrictlyIncreasing = strictly_increasing;
            if (strictly_increasing && N >= 10) {
                S.HasSkipMargin = true;
                S.MarginPts = pts[static_cast<size_t>(N - 8)];
                S.PrevTargetPts = pts[static_cast<size_t>(N - 1)];
            }
            auto It = std::upper_bound(keys.begin(), keys.end(), N);
            while (It != keys.begin() && S.NumCandidates < 7) {
                --It;
                const int64_t KfIdx = *It;
                if (KfIdx >= 0 && static_cast<size_t>(KfIdx) < Count) {
                    const int64_t KfPts = pts[static_cast<size_t>(KfIdx)];
                    if (KfPts != AV_NOPTS_VALUE)
                        S.CandidateKfPts[S.NumCandidates++] = KfPts;
                }
            }
            const int64_t ZeroPts = pts[0];
            if (ZeroPts != AV_NOPTS_VALUE && S.NumCandidates < 8) {
                bool HasZero = false;
                for (size_t i = 0; i < S.NumCandidates; i++) {
                    if (S.CandidateKfPts[i] == ZeroPts) {
                        HasZero = true;
                        break;
                    }
                }
                if (!HasZero)
                    S.CandidateKfPts[S.NumCandidates++] = ZeroPts;
            }
        }
        return S;
    }

    PartialSnapshot SnapshotPartial(int64_t N) const {
        if (Partial) {
            std::lock_guard<std::mutex> Lock(Partial->Mu);
            if (!Partial->Pts.empty())
                return Snapshot(N, Partial->Pts, Partial->Keyframes, Partial->StrictlyIncreasing);
        }
        return LinearPtsOrdered ? Snapshot(N, LinearPts, LinearKeys, LinearPtsOrdered && !LinearPts.empty())
                                : PartialSnapshot{};
    }

    void ReopenDecoder() {
        std::map<std::string, std::string> Opts;
        Dec = std::make_unique<LWVideoDecoder>(SourcePath, false, std::nullopt, TrackArg, 0,
                                               ThreadsOf(Threads), Opts, nullptr);
    }

    bool DecodeForwardExact(int64_t N, int64_t TargetPts) {
        while (true) {
            AVFrame *F = Dec->GetNextFrame();
            if (!F)
                return false;
            const int64_t P = PtsOf(F);
            if (P == TargetPts) {
                if (F->data[0] != nullptr) {
                    Keep(F, N, true);
                    return true;
                }
                av_frame_free(&F);
                return false;
            }
            if (P != AV_NOPTS_VALUE && P > TargetPts) {
                av_frame_free(&F);
                return false;
            }
            av_frame_free(&F);
        }
    }

    bool GetExact(int64_t N, const PartialSnapshot &S) {
        /* Sequential or short forward step from an already-exact decoder position needs no seek. */
        if (Last && Last->data[0] && LastExact && N > LastN && N - LastN <= 48) {
            // During hardware catch-up, decode skipped frames without transferring them to the CPU.
            // A packet-count mismatch is handled by the exact PTS check and the seek below.
            if (bs_shim_hooks::D3D11Device() && S.StrictlyIncreasing && S.HasSkipMargin && N - LastN >= 10 &&
                Dec->D3D11SkipMarginFrames() > 0) {
                if (Dec->SkipNonRefD3D11(S.MarginPts, S.PrevTargetPts, N)) {
                    if (DecodeForwardExact(N, S.TargetPts))
                        return true;
                } else {
                    ReopenDecoder();
                }
            } else if ((!bs_shim_hooks::D3D11Device() || Dec->SkipFrames(N - LastN - 1)) &&
                       DecodeForwardExact(N, S.TargetPts)) {
                return true;
            }
        }
        for (size_t i = 0; i < S.NumCandidates; i++) {
            if (!Dec->Seek(S.CandidateKfPts[i]))
                continue;
            AVFrame *F = Dec->GetNextFrame();
            if (!F)
                continue;
            int64_t P = PtsOf(F);
            if (P != AV_NOPTS_VALUE && P > S.TargetPts) {
                av_frame_free(&F);
                continue;
            }
            if (bs_shim_hooks::D3D11Device() && S.StrictlyIncreasing && S.HasSkipMargin &&
                P != AV_NOPTS_VALUE && P < S.MarginPts && Dec->D3D11SkipMarginFrames() > 0) {
                av_frame_free(&F);
                if (Dec->SkipNonRefD3D11(S.MarginPts, S.PrevTargetPts, N)) {
                    AVFrame *Target = Dec->GetNextFrame();
                    if (Target && PtsOf(Target) == S.TargetPts && Target->data[0] != nullptr) {
                        Keep(Target, N, true);
                        return true;
                    }
                    av_frame_free(&Target);
                }
                ReopenDecoder();
                if (!Dec->Seek(S.CandidateKfPts[i]))
                    continue;
                F = Dec->GetNextFrame();
                if (!F)
                    continue;
                P = PtsOf(F);
                if (P != AV_NOPTS_VALUE && P > S.TargetPts) {
                    av_frame_free(&F);
                    continue;
                }
            }
            while (true) {
                P = PtsOf(F);
                if (P == S.TargetPts) {
                    if (F->data[0] != nullptr) {
                        Keep(F, N, true);
                        return true;
                    }
                    av_frame_free(&F);
                    break;
                }
                if (P != AV_NOPTS_VALUE && P > S.TargetPts) {
                    if (i + 1 == S.NumCandidates && F->data[0] != nullptr) {
                        Keep(F, N, false);
                        return true;
                    }
                    av_frame_free(&F);
                    break;
                }
                AVFrame *Next = Dec->GetNextFrame();
                if (!Next) {
                    if (i + 1 == S.NumCandidates && F->data[0] != nullptr) {
                        Keep(F, N, false);
                        return true;
                    }
                    av_frame_free(&F);
                    break;
                }
                av_frame_free(&F);
                F = Next;
            }
        }
        // The instant preview remains usable on a packet mismatch while the verifier runs.
        if (KeyframePreview)
            return false;
        /* Fallback: reopen from frame 0 if seeking to start failed or overshot on this container. */
        ReopenDecoder();
        if (DecodeForwardExact(N, S.TargetPts))
            return true;
        return false;
    }

    /* Decodes forward until a frame at slot >= N; returns false at end of stream. */
    bool DecodeForwardTo(int64_t N, int64_t CurSlot) {
        while (true) {
            AVFrame *F = Dec->GetNextFrame();
            if (!F)
                return false;
            const int64_t P = PtsOf(F);
            CurSlot = (P == AV_NOPTS_VALUE) ? (CurSlot + 1) : SlotOf(P);
            if (CurSlot >= N) {
                Keep(F, CurSlot, false);
                return true;
            }
            av_frame_free(&F);
        }
    }

    void Get(int64_t N) {
        const PartialSnapshot S = SnapshotPartial(N);
        if (Last && Last->data[0] && LastN == N && (!S.IsExact || (LastExact && PtsOf(Last) == S.TargetPts)))
            return;
        if (S.IsExact) {
            Linear = false;
            if (GetExact(N, S))
                return;
        }

        if (KeyframePreview && Linear && Last && N > LastN && N - LastN <= 48) {
            while (LastN < N) {
                AVFrame *F = Dec->GetNextFrame();
                if (!F)
                    break;
                Keep(F, LastN + 1, true);
                if (static_cast<size_t>(LastN) == LinearPts.size()) {
                    const int64_t pts = PtsOf(F);
                    LinearPtsOrdered = LinearPtsOrdered && pts != AV_NOPTS_VALUE &&
                                       (LinearPts.empty() || pts > LinearPts.back());
                    LinearPts.push_back(pts);
                    if (F->flags & AV_FRAME_FLAG_KEY)
                        LinearKeys.push_back(LastN);
                }
            }
            return;
        }
        Linear = false;

        /* Forward within a short distance: just keep decoding. */
        if (Last && N > LastN && N - LastN <= 48) {
            DecodeForwardTo(N, LastN); /* at end of stream the last decoded frame is kept */
            return;
        }
        const int64_t BackStep = 10 * (VP.FPS.Num / std::max(1, VP.FPS.Den) + 1);
        int64_t Target = (S.LastIndexedPts != AV_NOPTS_VALUE && N >= S.LastIndexedIdx)
                             ? (S.LastIndexedPts + PtsDeltaForFrames(N - S.LastIndexedIdx))
                             : PtsOfSlot(N);
        for (int Attempt = 0; Attempt < 3; Attempt++) {
            if (!Dec->Seek(Target)) {
                if (N > 0 && Attempt < 2) {
                    Target = PtsOfSlot(std::max<int64_t>(0, N - (Attempt + 1) * BackStep));
                    continue;
                }
                break;
            }
            AVFrame *F = Dec->GetNextFrame();
            if (!F) {
                if (N > 0 && Attempt < 2) {
                    Target = PtsOfSlot(std::max<int64_t>(0, N - (Attempt + 1) * BackStep));
                    continue;
                }
                if (Last)
                    return;
                break;
            }
            const int64_t P = PtsOf(F);
            int64_t Slot = (S.LastIndexedPts != AV_NOPTS_VALUE && P != AV_NOPTS_VALUE && N >= S.LastIndexedIdx)
                               ? (S.LastIndexedIdx + FrameDeltaForPts(P - S.LastIndexedPts))
                               : SlotOf(P);
            if (Slot > N && N > 0 && Attempt < 2) {
                /* Landed after the target (sparse cues or open GOP): seek further back. */
                av_frame_free(&F);
                Target = PtsOfSlot(std::max<int64_t>(0, N - (Attempt + 1) * BackStep));
                continue;
            }
            Keep(F, Slot, false);
            if (Slot < N && !KeyframePreview)
                DecodeForwardTo(N, Slot);
            return;
        }
        throw BestSourceException("seek failed");
    }
};

extern "C" int bs_quick_open(const char *path_utf8, int track, int threads, bs_quick **out, char *err, size_t err_len) {
    if (!out || !path_utf8) {
        SetErr(err, err_len, "null argument");
        return BS_ERR;
    }
    *out = nullptr;
    return Guard(err, err_len, [&]() -> int {
        ScopedVideoCacheProbe VideoProbe;
        ScopedQuickProbeMeta QuickMeta;
        auto Q = std::make_unique<bs_quick>();
        Q->SourcePath = CreateProbablyUTF8Path(path_utf8);
        Q->TrackArg = track;
        Q->Threads = threads;
        std::map<std::string, std::string> Opts;
        Q->Dec = std::make_unique<LWVideoDecoder>(Q->SourcePath, false, std::nullopt, track, 0,
                                                  ThreadsOf(threads), Opts, nullptr);
        Q->Dec->GetVideoProperties(Q->VP);
        Q->Track = Q->Dec->GetTrack();
        if (Q->Track >= 0 && static_cast<size_t>(Q->Track) < g_quick_probe_meta.AvgFrameRate.size()) {
            const AVRational Avg = g_quick_probe_meta.AvgFrameRate[static_cast<size_t>(Q->Track)];
            const AVRational RRate = g_quick_probe_meta.RFrameRate[static_cast<size_t>(Q->Track)];
            const AVRational R = Avg.num > 0 && Avg.den > 0 ? Avg : RRate;
            if (R.num > 0 && R.den > 0) {
                Q->VP.FPS.Num = R.num;
                Q->VP.FPS.Den = R.den;
            }
            if (Q->VP.Duration <= 0 && g_quick_probe_meta.DurationUs > 0)
                Q->VP.Duration = av_rescale_q(g_quick_probe_meta.DurationUs, AV_TIME_BASE_Q,
                                              AVRational{Q->VP.TimeBase.Num, Q->VP.TimeBase.Den});
            if (static_cast<size_t>(Q->Track) < g_quick_probe_meta.StreamVideoMeta.size())
                Q->StreamMeta = g_quick_probe_meta.StreamVideoMeta[static_cast<size_t>(Q->Track)];
            if (static_cast<size_t>(Q->Track) < g_quick_probe_meta.StreamCodecId.size())
                Q->CodecId = g_quick_probe_meta.StreamCodecId[static_cast<size_t>(Q->Track)];
        } else {
            /* Fallback container header open only if LWVideoDecoder bypassed ProbeStreamInfo. */
            AVFormatContext *Ctx = nullptr;
            if (OpenInputWithMpegtsResync(&Ctx, path_utf8) == 0) {
                if (Q->Track >= 0 && Q->Track < static_cast<int>(Ctx->nb_streams)) {
                    const AVStream *St = Ctx->streams[Q->Track];
                    AVRational R = St->avg_frame_rate.num > 0 && St->avg_frame_rate.den > 0 ? St->avg_frame_rate
                                                                                            : St->r_frame_rate;
                    if (R.num > 0 && R.den > 0) {
                        Q->VP.FPS.Num = R.num;
                        Q->VP.FPS.Den = R.den;
                    }
                    Q->StreamMeta = ExtractStreamVideoMeta(St);
                    if (St->codecpar)
                        Q->CodecId = St->codecpar->codec_id;
                }
                if (Q->VP.Duration <= 0 && Ctx->duration > 0)
                    Q->VP.Duration = av_rescale_q(Ctx->duration, AV_TIME_BASE_Q,
                                                  AVRational{Q->VP.TimeBase.Num, Q->VP.TimeBase.Den});
                avformat_close_input(&Ctx);
            }
        }
        /* LWVideoDecoder's estimate ignores the time base (Duration * fps), so redo it. */
        if (Q->VP.Duration > 0 && Q->VP.TimeBase.Den > 0 && Q->VP.FPS.Den > 0)
            Q->VP.NumFrames = av_rescale(Q->VP.Duration, static_cast<int64_t>(Q->VP.TimeBase.Num) * Q->VP.FPS.Num,
                                         static_cast<int64_t>(Q->VP.TimeBase.Den) * Q->VP.FPS.Den);
        if (Q->VP.TimeBase.Num <= 0 || Q->VP.TimeBase.Den <= 0)
            throw BestSourceException("invalid time base");
        AVFrame *F = Q->Dec->GetNextFrame();
        if (!F)
            throw BestSourceException("could not decode the first frame");
        Q->Width = F->width;
        Q->Height = F->height;
        if (const AVPixFmtDescriptor *Desc = av_pix_fmt_desc_get(static_cast<AVPixelFormat>(F->format)))
            Q->VF.Set(Desc);
        Q->FirstPTS = bs_quick::PtsOf(F);
        if (Q->FirstPTS == AV_NOPTS_VALUE)
            Q->FirstPTS = 0;
        Q->StreamMeta = PopulateFrameProps(F, &Q->StreamMeta, &Q->VP);
        Q->LastFrameProps = Q->StreamMeta;
        Q->Keep(F, 0, bs_quick::PtsOf(F) != AV_NOPTS_VALUE);
        *out = Q.release();
        return BS_OK;
    });
}

extern "C" void bs_quick_set_partial_index(bs_quick *q, bs_partial_index *partial) {
    if (!q)
        return;
    try {
        q->Partial = partial ? partial->Data : nullptr;
        if (q->Display)
            q->Display->Partial = q->Partial;
    } catch (...) {
    }
}

extern "C" int bs_quick_last_exact(const bs_quick *q, int64_t frame) {
    return (q && q->LastExact && q->LastN == frame) ? 1 : 0;
}

extern "C" int bs_quick_enable_keyframe_preview(bs_quick *q, char *err, size_t err_len) {
    if (!q || !q->Last) {
        SetErr(err, err_len, "keyframe preview requires an open quick video at frame 0");
        return BS_ERR;
    }
    return Guard(err, err_len, [&]() -> int {
        if (q->KeyframePreview)
            return BS_OK;
        if (q->LastN != 0)
            throw BestSourceException(
                "keyframe preview can only be enabled before advancing past frame 0");
        q->LinearPts.push_back(bs_quick::PtsOf(q->Last));
        if (q->Last->flags & AV_FRAME_FLAG_KEY)
            q->LinearKeys.push_back(0);
        q->KeyframePreview = true;
        return BS_OK;
    });
}

extern "C" void bs_quick_close(bs_quick *q) {
    try {
        delete q;
    } catch (...) {
    }
}

extern "C" void bs_quick_get_props(const bs_quick *q, bs_quick_props *o) {
    if (!q || !o)
        return;
    try {
        o->track = q->Track;
        o->width = q->Width;
        o->height = q->Height;
        o->num_frames_estimate = q->VP.NumFrames;
        o->fps_num = q->VP.FPS.Num;
        o->fps_den = q->VP.FPS.Den;
        o->time_base_num = q->VP.TimeBase.Num;
        o->time_base_den = q->VP.TimeBase.Den;
        o->first_pts = q->FirstPTS;
        o->duration = q->VP.Duration > 0 ? q->VP.Duration : 0;
        o->sar_num = static_cast<int>(q->VP.SAR.Num);
        o->sar_den = static_cast<int>(q->VP.SAR.Den);
        o->interlaced_frame = q->StreamMeta.interlaced_frame;
        o->top_field_first = q->StreamMeta.top_field_first;
        o->colorspace = q->StreamMeta.colorspace;
        o->color_range = q->StreamMeta.color_range;
        o->primaries = q->StreamMeta.primaries;
        o->transfer = q->StreamMeta.transfer;
        o->max_cll = q->StreamMeta.max_cll;
        o->max_fall = q->StreamMeta.max_fall;
        o->mastering_max_nits = q->StreamMeta.mastering_max_nits;
        o->rotation_deg = q->StreamMeta.rotation_deg;
        o->pts_origin = PositiveFileStartPts(
            q->VP.FileStartTime,
            AVRational{static_cast<int>(q->VP.FileTimeBase.Num),
                       static_cast<int>(q->VP.FileTimeBase.Den)},
            AVRational{static_cast<int>(q->VP.TimeBase.Num),
                       static_cast<int>(q->VP.TimeBase.Den)});
    } catch (...) {
        *o = {};
    }
}

extern "C" void bs_quick_get_frame_props(const bs_quick *q, bs_frame_props *o) {
    if (!q || !o)
        return;
    try {
        *o = q->LastFrameProps;
    } catch (...) {
        *o = {};
    }
}

extern "C" int bs_quick_get_frame_rgba_opt(bs_quick *q, int64_t n, uint8_t *dst, ptrdiff_t stride, int width,
                                           int height, int tone_map_hdr, int64_t *pts_out, char *err, size_t err_len) {
    if (!q || !q->Dec || !dst) {
        SetErr(err, err_len, "null argument");
        return BS_ERR;
    }
    if (!ValidRgbaLayout(width, height, stride)) {
        SetErr(err, err_len, "invalid dimensions or stride");
        return BS_ERR;
    }
    return Guard(err, err_len, [&]() -> int {
        q->Get(n < 0 ? 0 : n);
        if (!q->Last)
            throw BestSourceException("no frame");
        if (q->Last->width != width || q->Last->height != height)
            throw BestSourceException("frame size changed");
        q->LastFrameProps = PopulateFrameProps(q->Last, &q->StreamMeta, &q->VP);
        q->Conv.ConvertWithOptions(q->Last, &q->StreamMeta, width, height, dst, stride, tone_map_hdr != 0);
        if (pts_out)
            *pts_out = bs_quick::PtsOf(q->Last);
        return BS_OK;
    });
}

extern "C" int bs_quick_get_frame_d3d11_retained(bs_quick *q, int64_t n, bs_display_frame *out,
                                                 bs_retained_display_frame **retained_out,
                                                 char *err, size_t err_len) {
    if (retained_out)
        *retained_out = nullptr;
    const int rc = Guard(err, err_len, [&]() -> int {
        if (!q || !out)
            throw BestSourceException("null D3D11VA argument");
        *out = {};
        ThrowIfD3D11ProfileUnsupported(q->VF, q->CodecId, q->Width, q->Height);
        if (q->D3D11 && !IsD3D11DeviceHealthy(q->D3D11)) {
            InvalidateSharedD3D11IfRemoved(q->D3D11);
            q->Display.reset();
            av_buffer_unref(&q->D3D11);
            q->DisplayBudget.Reset();
        }
        if (n == 0 && !q->Display && q->Last && q->Last->data[0] && q->LastN == 0 &&
            q->Last->width == q->Width && q->Last->height == q->Height) {
            const auto Timing = q->SnapshotPartial(0);
            if ((!Timing.IsExact || bs_quick::PtsOf(q->Last) == Timing.TargetPts) &&
                q->PrepareFallbackDisplayFrame(q->Last)) {
                q->LastFrameProps = PopulateFrameProps(q->FallbackDisplayFrame, &q->StreamMeta, &q->VP);
                if (retained_out) {
                    auto Retained = CloneRetainedDisplayFrame(q->FallbackDisplayFrame);
                    WriteDisplayFrame(Retained->Frame, q->LastFrameProps, 0, out);
                    *retained_out = Retained.release();
                } else {
                    WriteDisplayFrame(q->FallbackDisplayFrame, q->LastFrameProps, 0, out);
                }
                return BS_OK;
            }
        }
        if (!q->D3D11) {
            q->D3D11 = GetOrCreateSharedD3D11Device();
            if (!q->D3D11)
                throw BestSourceHWDecoderException("could not create a D3D11VA preview device");
        }
        bool Reset = false;
        if (!q->Display) {
            ScopedDisplayDecoder InitScope(q->D3D11, Reset);
            ScopedVideoCacheProbe VideoProbe;
            auto Display = std::make_unique<bs_quick>();
            Display->SourcePath = q->SourcePath;
            Display->TrackArg = q->Track;
            Display->VP = q->VP;
            Display->StreamMeta = q->StreamMeta;
            Display->CodecId = q->CodecId;
            Display->VF = q->VF;
            Display->KeyframePreview = true;
            Display->FirstPTS = q->FirstPTS;
            Display->Partial = q->Partial;
            Display->ReopenDecoder();
            AVFrame *First = Display->Dec->GetNextFrame();
            if (!First || !First->data[0]) {
                av_frame_free(&First);
                throw BestSourceHWDecoderException("could not decode the first D3D11VA preview frame");
            }
            Display->Keep(First, 0, bs_quick::PtsOf(First) == q->FirstPTS);
            q->DisplayBudget.Open(q->D3D11);
            q->Display = std::move(Display);
        }
        auto &Display = *q->Display;
        const auto Timing = Display.SnapshotPartial(n);
        if (!Timing.IsExact)
            return BS_OK;
        if (!(Display.Last && Display.LastN == n && Display.Last->data[0] &&
              bs_quick::PtsOf(Display.Last) == Timing.TargetPts)) {
            ScopedDisplayDecoder SeekScope(q->D3D11, Reset, -1, nullptr, Timing.TargetPts,
                                           Timing.StrictlyIncreasing);
            if (!Display.GetExact(n, Timing))
                return BS_OK;
        }
        const AVFrame *Frame = Display.Last;
        if (!Frame || !Frame->data[0] || bs_quick::PtsOf(Frame) != Timing.TargetPts)
            return BS_OK; // The packet target has no matching decoded frame.
        if (Frame->format != AV_PIX_FMT_NV12 && Frame->format != AV_PIX_FMT_P010LE)
            throw BestSourceHWDecoderException("Decoder does not support device type d3d11va");
        if (Frame->width != q->Width || Frame->height != q->Height)
            throw BestSourceHWDecoderException("unexpected D3D11VA preview frame format");
        q->LastFrameProps = PopulateFrameProps(Frame, &q->StreamMeta, &q->VP);
        const uint64_t Budget = q->DisplayBudget.Query(Frame);
        if (retained_out) {
            auto Retained = CloneRetainedDisplayFrame(Frame);
            WriteDisplayFrame(Retained->Frame, q->LastFrameProps, Budget, out);
            *retained_out = Retained.release();
        } else {
            WriteDisplayFrame(Frame, q->LastFrameProps, Budget, out);
        }
        return BS_OK;
    });
    if (rc != BS_OK && q) {
        try {
            if (q->D3D11)
                InvalidateSharedD3D11IfRemoved(q->D3D11);
            q->Display.reset();
            av_buffer_unref(&q->D3D11);
            q->DisplayBudget.Reset();
        } catch (...) {
        }
    }
    return rc;
}

extern "C" int bs_quick_get_frame_d3d11(bs_quick *q, int64_t n, bs_display_frame *out,
                                        char *err, size_t err_len) {
    return bs_quick_get_frame_d3d11_retained(q, n, out, nullptr, err, err_len);
}

extern "C" int bs_test_hdr_worker_fallback_check(void) {
    try {
        constexpr int kHeight = 256;
        std::array<std::atomic<int>, kHeight> seen{};
        std::atomic<int> spawn_calls{0};
        RgbaConverter::RunRowWorkersWithFallback(
            4, kHeight,
            [&spawn_calls](auto &&fn) {
                const int idx = spawn_calls.fetch_add(1, std::memory_order_relaxed);
                if (idx == 1)
                    throw std::system_error(EAGAIN, std::generic_category(), "simulated spawn limit");
                return std::thread(std::forward<decltype(fn)>(fn));
            },
            [&seen](int y0, int y1) {
                for (int y = y0; y < y1; ++y)
                    seen[static_cast<size_t>(y)].fetch_add(1, std::memory_order_relaxed);
            });
        for (int y = 0; y < kHeight; ++y) {
            if (seen[static_cast<size_t>(y)].load(std::memory_order_relaxed) != 1)
                return BS_ERR;
        }
        return BS_OK;
    } catch (...) {
        return BS_ERR;
    }
}

extern "C" int bs_test_w14_abi_and_converter_check(size_t frame_props_sz, size_t display_frame_sz,
                                                   size_t display_rot_off) {
    try {
        if (sizeof(bs_frame_props) != 48 || frame_props_sz != sizeof(bs_frame_props))
            return BS_ERR;
        if (sizeof(bs_display_frame) != 120 || display_frame_sz != sizeof(bs_display_frame))
            return BS_ERR;
        if (display_rot_off != offsetof(bs_display_frame, rotation_deg))
            return BS_ERR;

        // Verify RgbaConverter::ConvertWithOptions honors Meta->colorspace when F->colorspace is UNSPECIFIED.
        constexpr int kW = 16;
        constexpr int kH = 16;
        struct FrameGuard {
            AVFrame *f = av_frame_alloc();
            ~FrameGuard() { av_frame_free(&f); }
        } fg;
        if (!fg.f)
            return BS_ERR;
        fg.f->format = AV_PIX_FMT_YUV420P;
        fg.f->width = kW;
        fg.f->height = kH;
        fg.f->colorspace = AVCOL_SPC_UNSPECIFIED;
        fg.f->color_range = AVCOL_RANGE_MPEG;
        if (av_frame_get_buffer(fg.f, 32) < 0)
            return BS_ERR;
        for (int y = 0; y < kH; ++y)
            std::memset(fg.f->data[0] + y * fg.f->linesize[0], 180, kW);
        for (int y = 0; y < kH / 2; ++y) {
            std::memset(fg.f->data[1] + y * fg.f->linesize[1], 40, kW / 2);
            std::memset(fg.f->data[2] + y * fg.f->linesize[2], 220, kW / 2);
        }

        bs_frame_props meta709{};
        meta709.colorspace = AVCOL_SPC_BT709;
        meta709.primaries = AVCOL_PRI_BT709;
        meta709.transfer = AVCOL_TRC_BT709;

        bs_frame_props meta601{};
        meta601.colorspace = AVCOL_SPC_BT470BG;
        meta601.primaries = AVCOL_PRI_BT470BG;
        meta601.transfer = AVCOL_TRC_GAMMA28;

        std::array<uint8_t, kW * kH * 4> out709{};
        std::array<uint8_t, kW * kH * 4> out601{};
        RgbaConverter conv;
        conv.ConvertWithOptions(fg.f, &meta709, kW, kH, out709.data(), kW * 4, false);
        conv.ConvertWithOptions(fg.f, &meta601, kW, kH, out601.data(), kW * 4, false);
        if (out709 == out601)
            return BS_ERR;

        // Verify HDR unpack fallback on non-direct YUV422P10LE cleanly sets alpha=255.
        struct FrameGuard422 {
            AVFrame *f = av_frame_alloc();
            ~FrameGuard422() { av_frame_free(&f); }
        } fg422;
        if (!fg422.f)
            return BS_ERR;
        fg422.f->format = AV_PIX_FMT_YUV422P10LE;
        fg422.f->width = kW;
        fg422.f->height = kH;
        fg422.f->colorspace = AVCOL_SPC_BT2020_NCL;
        fg422.f->color_primaries = AVCOL_PRI_BT2020;
        fg422.f->color_trc = AVCOL_TRC_SMPTE2084;
        if (av_frame_get_buffer(fg422.f, 32) < 0)
            return BS_ERR;
        for (int y = 0; y < kH; ++y) {
            auto *row = reinterpret_cast<uint16_t *>(fg422.f->data[0] + y * fg422.f->linesize[0]);
            std::fill_n(row, kW, uint16_t(512));
            auto *u = reinterpret_cast<uint16_t *>(fg422.f->data[1] + y * fg422.f->linesize[1]);
            auto *v = reinterpret_cast<uint16_t *>(fg422.f->data[2] + y * fg422.f->linesize[2]);
            std::fill_n(u, kW / 2, uint16_t(512));
            std::fill_n(v, kW / 2, uint16_t(512));
        }
        std::array<uint8_t, kW * kH * 4> out_hdr{};
        conv.ConvertWithOptions(fg422.f, nullptr, kW, kH, out_hdr.data(), kW * 4, true);
        if (out_hdr[3] != 255)
            return BS_ERR;

        // #168: Verify YUVJ420P with AVCOL_RANGE_UNSPECIFIED converts as full-range JPEG and sets
        // FallbackDisplayFrame->color_range = AVCOL_RANGE_JPEG in PrepareFallbackDisplayFrame.
        fg.f->format = AV_PIX_FMT_YUVJ420P;
        fg.f->color_range = AVCOL_RANGE_UNSPECIFIED;
        std::array<uint8_t, kW * kH * 4> out_yuvj{};
        conv.ConvertWithOptions(fg.f, &meta709, kW, kH, out_yuvj.data(), kW * 4, false);

        fg.f->format = AV_PIX_FMT_YUV420P;
        fg.f->color_range = AVCOL_RANGE_JPEG;
        std::array<uint8_t, kW * kH * 4> out_jpeg{};
        conv.ConvertWithOptions(fg.f, &meta709, kW, kH, out_jpeg.data(), kW * 4, false);

        fg.f->color_range = AVCOL_RANGE_MPEG;
        std::array<uint8_t, kW * kH * 4> out_mpeg{};
        conv.ConvertWithOptions(fg.f, &meta709, kW, kH, out_mpeg.data(), kW * 4, false);
        if (out_yuvj != out_jpeg || out_yuvj == out_mpeg)
            return BS_ERR;

        fg.f->format = AV_PIX_FMT_YUVJ420P;
        fg.f->color_range = AVCOL_RANGE_UNSPECIFIED;
        bs_quick quick_probe{};
        if (!quick_probe.PrepareFallbackDisplayFrame(fg.f) || !quick_probe.FallbackDisplayFrame ||
            quick_probe.FallbackDisplayFrame->color_range != AVCOL_RANGE_JPEG)
            return BS_ERR;

        return BS_OK;
    } catch (...) {
        return BS_ERR;
    }
}

extern "C" int bs_test_w14_shard3_checks(const char *attached_mkv_path) {
    try {
        // #86: Verify ResetSharedD3D11Locked clears pooled staging objects.
        {
            std::lock_guard<std::mutex> SharedLock(g_shared_d3d11_mu);
            {
                auto &Pool = GetStagingPool();
                std::lock_guard<std::mutex> PoolLock(Pool.Mu);
                Pool.Free.push_back(new D3D11StagingReadback());
            }
            ResetSharedD3D11Locked();
            auto &Pool = GetStagingPool();
            std::lock_guard<std::mutex> PoolLock(Pool.Mu);
            if (!Pool.Free.empty())
                return BS_ERR;
        }

        // #175: Verify CpuReadbackPool allocates tight pooled buffers, supports av_frame_clone
        // retention, and recycles back into the pool once both refs drop.
        {
            const size_t before = CpuReadbackPool::Instance().CachedCount();
            AVFrame *f = av_frame_alloc();
            if (!f)
                return BS_ERR;
            if (!AllocPooledReadbackFrame(f, AV_PIX_FMT_P010LE, 64, 32, 2)) {
                av_frame_free(&f);
                return BS_ERR;
            }
            if (f->linesize[0] != 128 || f->linesize[1] != 128) {
                av_frame_free(&f);
                return BS_ERR;
            }
            std::memset(f->data[0], 0x5A, 64 * 2 * 32);
            auto retained = CloneRetainedDisplayFrame(f);
            av_frame_free(&f);
            if (retained->Frame->data[0][0] != 0x5A)
                return BS_ERR;
            retained.reset();
            if (CpuReadbackPool::Instance().CachedCount() < before + 1)
                return BS_ERR;
        }

        // #167: Verify RAII probe & discard guards restore TLS/stream state across exceptions.
        {
            AVStream st{};
            st.discard = AVDISCARD_DEFAULT;
            AVStream *streams[1] = {&st};
            AVFormatContext fake_fmt{};
            fake_fmt.nb_streams = 1;
            fake_fmt.streams = streams;
            const AVFormatContext *saved_probe = g_stream_probe;
            try {
                bs_shim_hooks::ScopedStreamProbe probe_guard(&fake_fmt);
                bs_shim_hooks::ScopedRestoreDiscard discard_guard(&fake_fmt);
                discard_guard.PrevDiscard.push_back(st.discard);
                st.discard = AVDISCARD_ALL;
                if (g_stream_probe != &fake_fmt)
                    return BS_ERR;
                throw std::runtime_error("simulated probe failure");
            } catch (const std::runtime_error &) {
            }
            if (g_stream_probe != saved_probe || st.discard != AVDISCARD_DEFAULT)
                return BS_ERR;
        }

        // #170: Verify scalar vs AVX2/pool ConvertHdrLut across supported pixel formats (<= 1 LSB).
        {
            constexpr int kW = 518;
            constexpr int kH = 132;
            const AVPixelFormat fmts[] = {AV_PIX_FMT_YUV420P, AV_PIX_FMT_NV12, AV_PIX_FMT_YUV420P10LE,
                                          AV_PIX_FMT_P010LE, AV_PIX_FMT_YUV444P16LE};
            for (AVPixelFormat fmt : fmts) {
                AVFrame *src = av_frame_alloc();
                if (!src)
                    return BS_ERR;
                src->format = fmt;
                src->width = kW;
                src->height = kH;
                src->colorspace = AVCOL_SPC_BT2020_NCL;
                src->color_primaries = AVCOL_PRI_BT2020;
                src->color_trc = AVCOL_TRC_SMPTE2084;
                if (av_frame_get_buffer(src, 32) < 0) {
                    av_frame_free(&src);
                    return BS_ERR;
                }
                for (int y = 0; y < kH; ++y) {
                    if (fmt == AV_PIX_FMT_YUV420P || fmt == AV_PIX_FMT_NV12) {
                        for (int x = 0; x < kW; ++x)
                            src->data[0][y * src->linesize[0] + x] =
                                static_cast<uint8_t>((x * 3 + y * 5) % 220 + 16);
                    } else {
                        auto *row = reinterpret_cast<uint16_t *>(src->data[0] + y * src->linesize[0]);
                        const int shift = (fmt == AV_PIX_FMT_P010LE) ? 6 : 0;
                        for (int x = 0; x < kW; ++x)
                            row[x] = static_cast<uint16_t>(((x * 7 + y * 11) % 900 + 64) << shift);
                    }
                }
                const int ch = (fmt == AV_PIX_FMT_YUV444P16LE) ? kH : (kH / 2);
                const int cw = (fmt == AV_PIX_FMT_YUV444P16LE) ? kW : (kW / 2);
                for (int y = 0; y < ch; ++y) {
                    if (fmt == AV_PIX_FMT_YUV420P) {
                        std::memset(src->data[1] + y * src->linesize[1], 112, cw);
                        std::memset(src->data[2] + y * src->linesize[2], 144, cw);
                    } else if (fmt == AV_PIX_FMT_NV12) {
                        for (int x = 0; x < cw; ++x) {
                            src->data[1][y * src->linesize[1] + x * 2] = 112;
                            src->data[1][y * src->linesize[1] + x * 2 + 1] = 144;
                        }
                    } else if (fmt == AV_PIX_FMT_P010LE) {
                        auto *uv = reinterpret_cast<uint16_t *>(src->data[1] + y * src->linesize[1]);
                        for (int x = 0; x < cw; ++x) {
                            uv[x * 2] = static_cast<uint16_t>(480u << 6);
                            uv[x * 2 + 1] = static_cast<uint16_t>(544u << 6);
                        }
                    } else {
                        auto *u = reinterpret_cast<uint16_t *>(src->data[1] + y * src->linesize[1]);
                        auto *v = reinterpret_cast<uint16_t *>(src->data[2] + y * src->linesize[2]);
                        std::fill_n(u, cw, uint16_t(fmt == AV_PIX_FMT_YUV444P16LE ? 30000 : 480));
                        std::fill_n(v, cw, uint16_t(fmt == AV_PIX_FMT_YUV444P16LE ? 35000 : 544));
                    }
                }
                const bool ok = RgbaConverter::VerifyScalarParityForTest(src, kW, kH);
                av_frame_free(&src);
                if (!ok)
                    return BS_ERR;
            }
        }

        // #85: Verify stream 0 = AV_DISPOSITION_ATTACHED_PIC (64x64) + stream 1 = real video (32x16)
        // skips attached picture in FindVideoStreamCodecPar AND on a real Matroska file in
        // bs_verify_video_meta, bs_video_open, bs_video_get_frame_planar (#166), and bs_scan_packets.
        {
            AVCodecParameters cp0{};
            cp0.codec_type = AVMEDIA_TYPE_VIDEO;
            cp0.width = 64;
            cp0.height = 64;
            AVStream st0{};
            st0.disposition = AV_DISPOSITION_ATTACHED_PIC;
            st0.codecpar = &cp0;

            AVCodecParameters cp1{};
            cp1.codec_type = AVMEDIA_TYPE_VIDEO;
            cp1.width = 32;
            cp1.height = 16;
            AVStream st1{};
            st1.codecpar = &cp1;

            AVStream *arr[2] = {&st0, &st1};
            AVFormatContext mock_fmt{};
            mock_fmt.nb_streams = 2;
            mock_fmt.streams = arr;
            const AVCodecParameters *picked = FindVideoStreamCodecPar(&mock_fmt, -1);
            if (!picked || picked->width != 32 || picked->height != 16)
                return -9;
            if (FindVideoStreamCodecPar(&mock_fmt, 0) != nullptr)
                return -9;
        }
        if (attached_mkv_path && *attached_mkv_path) {
            AVFormatContext *oc = nullptr;
            if (avformat_alloc_output_context2(&oc, nullptr, "matroska", attached_mkv_path) < 0 || !oc)
                return BS_ERR;
            const auto close_oc = [](AVFormatContext *c) {
                if (c) {
                    if (c->pb && !(c->oformat->flags & AVFMT_NOFILE))
                        avio_closep(&c->pb);
                    avformat_free_context(c);
                }
            };
            std::unique_ptr<AVFormatContext, decltype(close_oc)> oc_guard(oc, close_oc);

            AVStream *pic_st = avformat_new_stream(oc, nullptr);
            AVStream *vid_st = avformat_new_stream(oc, nullptr);
            if (!pic_st || !vid_st)
                return BS_ERR;
            // Matroska writes cover art via an attachment stream; on demux FFmpeg exposes it
            // as AVMEDIA_TYPE_VIDEO with AV_DISPOSITION_ATTACHED_PIC before real video tracks.
            static constexpr uint8_t kTinyJpeg[] = {
                0xFF, 0xD8,                         // SOI
                0xFF, 0xC0, 0x00, 0x0B, 0x08,       // SOF0, len=11, 8-bit
                0x00, 0x40, 0x00, 0x40,             // height=64, width=64
                0x01, 0x01, 0x11, 0x00,             // 1 component
                0xFF, 0xD9                          // EOI
            };
            pic_st->disposition |= AV_DISPOSITION_ATTACHED_PIC;
            pic_st->codecpar->codec_type = AVMEDIA_TYPE_ATTACHMENT;
            pic_st->codecpar->codec_id = AV_CODEC_ID_MJPEG;
            pic_st->codecpar->extradata = static_cast<uint8_t *>(
                av_mallocz(sizeof(kTinyJpeg) + AV_INPUT_BUFFER_PADDING_SIZE));
            if (!pic_st->codecpar->extradata)
                return BS_ERR;
            std::memcpy(pic_st->codecpar->extradata, kTinyJpeg, sizeof(kTinyJpeg));
            pic_st->codecpar->extradata_size = static_cast<int>(sizeof(kTinyJpeg));
            av_dict_set(&pic_st->metadata, "filename", "cover.jpg", 0);
            av_dict_set(&pic_st->metadata, "mimetype", "image/jpeg", 0);

            const AVCodec *enc_codec = avcodec_find_encoder(AV_CODEC_ID_RAWVIDEO);
            if (!enc_codec)
                return BS_ERR;
            AVCodecContext *enc = avcodec_alloc_context3(enc_codec);
            if (!enc)
                return BS_ERR;
            const auto free_enc = [](AVCodecContext *e) { avcodec_free_context(&e); };
            std::unique_ptr<AVCodecContext, decltype(free_enc)> enc_guard(enc, free_enc);
            enc->width = 32;
            enc->height = 16;
            enc->pix_fmt = AV_PIX_FMT_GRAY8;
            enc->time_base = AVRational{1, 24};
            if (avcodec_open2(enc, enc_codec, nullptr) < 0)
                return BS_ERR;
            vid_st->time_base = enc->time_base;
            if (avcodec_parameters_from_context(vid_st->codecpar, enc) < 0)
                return BS_ERR;
            if (!(oc->oformat->flags & AVFMT_NOFILE)) {
                if (avio_open(&oc->pb, attached_mkv_path, AVIO_FLAG_WRITE) < 0)
                    return BS_ERR;
            }
            if (avformat_write_header(oc, nullptr) < 0)
                return BS_ERR;
            AVFrame *vf = av_frame_alloc();
            AVPacket *vp = av_packet_alloc();
            if (!vf || !vp) {
                av_frame_free(&vf);
                av_packet_free(&vp);
                return BS_ERR;
            }
            vf->format = AV_PIX_FMT_GRAY8;
            vf->width = 32;
            vf->height = 16;
            vf->pts = 0;
            if (av_frame_get_buffer(vf, 32) < 0) {
                av_frame_free(&vf);
                av_packet_free(&vp);
                return BS_ERR;
            }
            std::memset(vf->data[0], 96, 32 * 16);
            int send_rc = avcodec_send_frame(enc, vf);
            if (send_rc >= 0 && avcodec_receive_packet(enc, vp) >= 0) {
                vp->stream_index = vid_st->index;
                av_packet_rescale_ts(vp, enc->time_base, vid_st->time_base);
                av_interleaved_write_frame(oc, vp);
                av_packet_unref(vp);
            }
            avcodec_send_frame(enc, nullptr);
            while (avcodec_receive_packet(enc, vp) >= 0) {
                vp->stream_index = vid_st->index;
                av_packet_rescale_ts(vp, enc->time_base, vid_st->time_base);
                av_interleaved_write_frame(oc, vp);
                av_packet_unref(vp);
            }
            av_frame_free(&vf);
            av_packet_free(&vp);
            av_write_trailer(oc);
            oc_guard.reset();

            int mw = 0, mh = 0;
            const char *mc = nullptr;
            char err[256]{};
            if (bs_verify_video_meta(attached_mkv_path, -1, &mw, &mh, &mc, err, sizeof(err)) != BS_OK) {
                std::fprintf(stderr, "verify_video_meta failed: %s\n", err);
                return -10;
            }
            if (mw != 32 || mh != 16) {
                std::fprintf(stderr, "verify_video_meta wrong dims: %dx%d\n", mw, mh);
                return -11;
            }

            bs_video *bv = nullptr;
            if (bs_video_open(attached_mkv_path, -1, 1, 0, nullptr, nullptr, nullptr, &bv, err, sizeof(err)) != BS_OK || !bv) {
                std::fprintf(stderr, "bs_video_open failed: %s\n", err);
                return -12;
            }
            bs_video_props bvp{};
            bs_video_get_props(bv, &bvp);
            if (bvp.width != 32 || bvp.height != 16 || bvp.track < 0) {
                std::fprintf(stderr, "bs_video_get_props wrong: %dx%d track=%d\n", bvp.width, bvp.height, bvp.track);
                bs_video_close(bv);
                return -13;
            }
            // #166: Test planar export with ColorFamily == 1 (GRAY8) where chroma pointers are nullptr,
            // plus mismatched frame dimensions/VF rejection.
            BSVideoFormat yuv_vf{3, false, false, 8, 1, 1};
            BSVideoFormat gray_vf{1, false, false, 8, 0, 0};
            if (!PlanarPropsMatch(32, 16, 32, 16, gray_vf, 32, 16, 32, 16, gray_vf) ||
                PlanarPropsMatch(32, 16, 32, 16, yuv_vf, 64, 16, 64, 16, yuv_vf) ||
                PlanarPropsMatch(32, 16, 32, 16, yuv_vf, 32, 16, 32, 16, gray_vf)) {
                bs_video_close(bv);
                return -14;
            }
            std::array<uint8_t, 32 * 16> gray_out{};
            uint8_t *dsts[3] = {gray_out.data(), nullptr, nullptr};
            ptrdiff_t strides[3] = {32, 0, 0};
            if (bs_video_get_frame_planar(bv, 0, dsts, strides, err, sizeof(err)) != BS_OK) {
                std::fprintf(stderr, "bs_video_get_frame_planar failed: %s\n", err);
                bs_video_close(bv);
                return -15;
            }
            bs_video_close(bv);

            int tn = 0, td = 0, tr = 0;
            int64_t dns = 0;
            auto on_pkt = [](void *, int64_t, int64_t, int64_t, int) -> int { return 0; };
            if (bs_scan_packets(attached_mkv_path, bvp.track, on_pkt, nullptr, &tn, &td, &dns, &tr, err, sizeof(err)) != BS_OK) {
                std::fprintf(stderr, "bs_scan_packets failed: %s\n", err);
                return -16;
            }
        }

        return BS_OK;
    } catch (...) {
        return BS_ERR;
    }
}

extern "C" int bs_test_w17_shard1b_checks(const char *s24_mkv_path, const char *seek_mkv_path) {
    try {
        // H13-09: Verify RgbaConverter::EnsureToneMapLuts caches peak_nits == 0.0f without rebuilding per frame.
        {
            constexpr int kW = 8;
            constexpr int kH = 8;
            struct FrameGuard {
                AVFrame *f = av_frame_alloc();
                ~FrameGuard() { av_frame_free(&f); }
            } fg;
            if (!fg.f)
                return -101;
            fg.f->format = AV_PIX_FMT_YUV420P10LE;
            fg.f->width = kW;
            fg.f->height = kH;
            fg.f->colorspace = AVCOL_SPC_BT2020_NCL;
            fg.f->color_primaries = AVCOL_PRI_BT2020;
            fg.f->color_trc = AVCOL_TRC_SMPTE2084;
            fg.f->color_range = AVCOL_RANGE_MPEG;
            if (av_frame_get_buffer(fg.f, 32) < 0)
                return -102;
            for (int y = 0; y < kH; ++y) {
                auto *row = reinterpret_cast<uint16_t *>(fg.f->data[0] + y * fg.f->linesize[0]);
                for (int x = 0; x < kW; ++x)
                    row[x] = 512;
            }
            for (int y = 0; y < kH / 2; ++y) {
                auto *u = reinterpret_cast<uint16_t *>(fg.f->data[1] + y * fg.f->linesize[1]);
                auto *v = reinterpret_cast<uint16_t *>(fg.f->data[2] + y * fg.f->linesize[2]);
                for (int x = 0; x < kW / 2; ++x) {
                    u[x] = 512;
                    v[x] = 512;
                }
            }
            bs_frame_props meta{};
            meta.colorspace = AVCOL_SPC_BT2020_NCL;
            meta.primaries = AVCOL_PRI_BT2020;
            meta.transfer = AVCOL_TRC_SMPTE2084;
            meta.mastering_max_nits = 0.0;
            std::array<uint8_t, kW * kH * 4> rgba{};
            RgbaConverter conv;
            for (int i = 0; i < 5; ++i)
                conv.ConvertWithOptions(fg.f, &meta, kW, kH, rgba.data(), kW * 4, true);
            if (conv.ToneMapLutRebuildsForTest() != 1)
                return -103;
            fg.f->color_trc = AVCOL_TRC_ARIB_STD_B67;
            meta.transfer = AVCOL_TRC_ARIB_STD_B67;
            for (int i = 0; i < 2; ++i)
                conv.ConvertWithOptions(fg.f, &meta, kW, kH, rgba.data(), kW * 4, true);
            if (conv.ToneMapLutRebuildsForTest() != 2)
                return -104;
        }

        // H13-04: Verify MPEG-TS containers with valid PAT/PMT stream params on the existing
        // media type do not trigger 64 MiB / 60s probe bumps for missing opposite media type,
        // while streams with AV_CODEC_ID_NONE or missing params still request probing.
        {
            struct FmtGuard {
                AVFormatContext *ctx = avformat_alloc_context();
                ~FmtGuard() {
                    if (ctx) {
                        ctx->iformat = nullptr;
                        avformat_free_context(ctx);
                    }
                }
            } fg;
            if (!fg.ctx)
                return -201;
            const AVInputFormat *ts = av_find_input_format("mpegts");
            if (!ts)
                return -202;
            fg.ctx->iformat = ts;
            if (!FormatNeedsMpegtsStreamProbe(fg.ctx, false, true) ||
                !bs_shim_hooks::AudioStreamNeedsCodecParams(fg.ctx, -1))
                return -203;

            AVStream *vs = avformat_new_stream(fg.ctx, nullptr);
            if (!vs || !vs->codecpar)
                return -204;
            vs->codecpar->codec_type = AVMEDIA_TYPE_VIDEO;
            vs->codecpar->codec_id = AV_CODEC_ID_H264;
            vs->codecpar->width = 1920;
            vs->codecpar->height = 1080;
            vs->time_base = AVRational{1, 90000};
            if (FormatNeedsMpegtsStreamProbe(fg.ctx, false, true) ||
                FormatNeedsMpegtsStreamProbe(fg.ctx, true, false) ||
                bs_shim_hooks::AudioStreamNeedsCodecParams(fg.ctx, -1))
                return -205;

            const int64_t orig_probe = fg.ctx->probesize;
            {
                ScopedMpegtsProbeBump bump(fg.ctx, FormatNeedsMpegtsStreamProbe(fg.ctx, false, true));
                if (bump.Bumped || fg.ctx->probesize != orig_probe)
                    return -206;
            }

            AVStream *as = avformat_new_stream(fg.ctx, nullptr);
            if (!as || !as->codecpar)
                return -207;
            as->codecpar->codec_type = AVMEDIA_TYPE_AUDIO;
            as->codecpar->codec_id = AV_CODEC_ID_NONE;
            as->codecpar->sample_rate = 48000;
            as->codecpar->ch_layout = AV_CHANNEL_LAYOUT_STEREO;
            if (!FormatNeedsMpegtsStreamProbe(fg.ctx, false, true) ||
                !bs_shim_hooks::AudioStreamNeedsCodecParams(fg.ctx, static_cast<int>(as->index)))
                return -208;

            as->codecpar->codec_id = AV_CODEC_ID_AAC;
            if (FormatNeedsMpegtsStreamProbe(fg.ctx, false, true) ||
                bs_shim_hooks::AudioStreamNeedsCodecParams(fg.ctx, -1))
                return -209;
        }

        // H13-04 audio-only MPEG-TS case.
        {
            struct FmtGuard {
                AVFormatContext *ctx = avformat_alloc_context();
                ~FmtGuard() {
                    if (ctx) {
                        ctx->iformat = nullptr;
                        avformat_free_context(ctx);
                    }
                }
            } fg;
            const AVInputFormat *ts = av_find_input_format("mpegts");
            if (!fg.ctx || !ts)
                return -210;
            fg.ctx->iformat = ts;
            AVStream *as = avformat_new_stream(fg.ctx, nullptr);
            if (!as || !as->codecpar)
                return -211;
            as->codecpar->codec_type = AVMEDIA_TYPE_AUDIO;
            as->codecpar->codec_id = AV_CODEC_ID_AAC;
            as->codecpar->sample_rate = 48000;
            as->codecpar->ch_layout = AV_CHANNEL_LAYOUT_STEREO;
            if (FormatNeedsMpegtsStreamProbe(fg.ctx, false, true) ||
                FormatNeedsMpegtsStreamProbe(fg.ctx, true, false))
                return -212;
        }

        // H13-02: Non-monotonic PTS lookup resolves unique anchors and rejects duplicates.
        {
            auto make_hash = [](uint8_t tag) {
                std::array<uint8_t, HashSize> h{};
                h[0] = tag;
                h[7] = static_cast<uint8_t>(tag ^ 0xA5);
                return h;
            };
            std::vector<bs_video::UniquePtsHash> all{
                {100, make_hash(0x11)},
                {300, make_hash(0x33)},
                {200, make_hash(0x21)},
                {200, make_hash(0x22)},
                {50, make_hash(0x05)},
            };
            bs_video video{};
            video.AllPtsNonDecreasing = false;
            bs_video::BuildUniquePtsHashTable(all, video.UniqueSortedPtsFallback);
            std::array<uint8_t, HashSize> out{};
            if (!video.LookupUniqueAnchorHash(50, out.data(), out.size()) || out != make_hash(0x05))
                return -301;
            if (!video.LookupUniqueAnchorHash(100, out.data(), out.size()) || out != make_hash(0x11))
                return -302;
            if (!video.LookupUniqueAnchorHash(300, out.data(), out.size()) || out != make_hash(0x33))
                return -303;
            if (video.LookupUniqueAnchorHash(200, out.data(), out.size()))
                return -304;
            if (video.LookupUniqueAnchorHash(250, out.data(), out.size()))
                return -305;
        }

        // H13-01: Hollow (Src == nullptr) and null handle calls never crash or throw across C ABI.
        {
            char err[128]{};
            bs_video hv{};
            bs_video_props vp{};
            bs_display_frame df{};
            bs_retained_display_frame *ret = nullptr;
            bs_video_set_cancel(&hv, nullptr, nullptr);
            bs_video_set_limits(&hv, 1024, 1);
            bs_video_get_props(&hv, &vp);
            if (bs_video_frame_table(&hv, nullptr, nullptr, 1) != BS_ERR)
                return -401;
            uint8_t px[4]{};
            if (bs_video_get_frame_rgba_opt(&hv, 0, px, 4, 1, 1, 0, nullptr, err, sizeof(err)) != BS_ERR)
                return -402;
            if (bs_video_get_frame_d3d11_retained(&hv, 0, 0, &df, &ret, err, sizeof(err)) != BS_ERR || ret != nullptr)
                return -403;
            uint8_t *planes[3]{px, nullptr, nullptr};
            ptrdiff_t strides[3]{4, 0, 0};
            if (bs_video_get_frame_planar(&hv, 0, planes, strides, err, sizeof(err)) != BS_ERR)
                return -404;

            bs_audio ha{};
            bs_audio_props ap{};
            bs_audio_set_cancel(&ha, nullptr, nullptr);
            bs_audio_get_props(&ha, &ap);
            if (bs_audio_get_packed(&ha, px, 0, 1, err, sizeof(err)) != BS_ERR)
                return -405;

            bs_stream_audio hsa{};
            if (bs_stream_audio_seek(&hsa, 0, err, sizeof(err)) != BS_ERR)
                return -407;
            bs_quick hq{};
            if (bs_quick_get_frame_rgba_opt(&hq, 0, px, 4, 1, 1, 0, nullptr, err, sizeof(err)) != BS_ERR)
                return -408;

            bs_partial_index empty_pi{};
            if (bs_partial_index_len(&empty_pi) != 0 ||
                bs_partial_index_is_exact_at(&empty_pi, 0) != 0 ||
                bs_partial_index_next_keyframe(&empty_pi, 0) != -1 ||
                bs_partial_index_prev_keyframe(&empty_pi, 0) != -1 ||
                bs_partial_index_strictly_increasing(&empty_pi) != 0 ||
                bs_partial_index_read(&empty_pi, 0, nullptr, nullptr, 0) != 0)
                return -406;
            bs_partial_index_free(nullptr);
            bs_video_close(nullptr);
            bs_audio_close(nullptr);
            bs_stream_audio_close(nullptr);
            bs_quick_close(nullptr);
            bs_retained_display_frame_free(nullptr);
        }

        // H15-10 & H13-03: 24-bit PCM in MKV bit depth + near-EOF non-silence seek check.
        if (s24_mkv_path && seek_mkv_path) {
            auto write_pcm_mkv = [](const char *path, AVCodecID codec_id, AVSampleFormat sample_fmt,
                                    int bits_raw, int total_samples, int32_t sample_pattern) -> int {
                AVFormatContext *oc = nullptr;
                if (avformat_alloc_output_context2(&oc, nullptr, "matroska", path) < 0 || !oc)
                    return -501;
                struct OcGuard {
                    AVFormatContext *c = nullptr;
                    AVCodecContext *enc = nullptr;
                    ~OcGuard() {
                        avcodec_free_context(&enc);
                        if (c) {
                            if (!(c->oformat->flags & AVFMT_NOFILE) && c->pb)
                                avio_closep(&c->pb);
                            avformat_free_context(c);
                        }
                    }
                } g{oc, nullptr};

                const AVCodec *codec = avcodec_find_encoder(codec_id);
                if (!codec)
                    return -502;
                AVStream *st = avformat_new_stream(oc, nullptr);
                if (!st)
                    return -503;
                g.enc = avcodec_alloc_context3(codec);
                if (!g.enc)
                    return -504;
                g.enc->sample_rate = 48000;
                g.enc->sample_fmt = sample_fmt;
                g.enc->ch_layout = AV_CHANNEL_LAYOUT_MONO;
                g.enc->time_base = AVRational{1, 48000};
                if (bits_raw > 0)
                    g.enc->bits_per_raw_sample = bits_raw;
                if (oc->oformat->flags & AVFMT_GLOBALHEADER)
                    g.enc->flags |= AV_CODEC_FLAG_GLOBAL_HEADER;
                if (avcodec_open2(g.enc, codec, nullptr) < 0)
                    return -505;
                if (avcodec_parameters_from_context(st->codecpar, g.enc) < 0)
                    return -506;
                st->time_base = AVRational{1, 1000};
                if (bits_raw > 0)
                    st->codecpar->bits_per_raw_sample = bits_raw;
                if (!(oc->oformat->flags & AVFMT_NOFILE)) {
                    if (avio_open(&oc->pb, path, AVIO_FLAG_WRITE) < 0)
                        return -507;
                }
                if (avformat_write_header(oc, nullptr) < 0)
                    return -508;

                const int chunk = 1024;
                AVFrame *af = av_frame_alloc();
                AVPacket *pkt = av_packet_alloc();
                if (!af || !pkt) {
                    av_frame_free(&af);
                    av_packet_free(&pkt);
                    return -509;
                }
                af->format = sample_fmt;
                af->sample_rate = 48000;
                af->ch_layout = AV_CHANNEL_LAYOUT_MONO;
                af->nb_samples = chunk;
                if (av_frame_get_buffer(af, 0) < 0) {
                    av_frame_free(&af);
                    av_packet_free(&pkt);
                    return -510;
                }
                int written = 0;
                while (written < total_samples) {
                    const int n = std::min(chunk, total_samples - written);
                    af->nb_samples = n;
                    af->pts = written;
                    if (sample_fmt == AV_SAMPLE_FMT_S32) {
                        auto *p = reinterpret_cast<int32_t *>(af->data[0]);
                        std::fill_n(p, n, sample_pattern);
                    } else {
                        auto *p = reinterpret_cast<int16_t *>(af->data[0]);
                        std::fill_n(p, n, static_cast<int16_t>(sample_pattern));
                    }
                    if (avcodec_send_frame(g.enc, af) >= 0) {
                        while (avcodec_receive_packet(g.enc, pkt) >= 0) {
                            pkt->stream_index = st->index;
                            av_packet_rescale_ts(pkt, g.enc->time_base, st->time_base);
                            av_interleaved_write_frame(oc, pkt);
                            av_packet_unref(pkt);
                        }
                    }
                    written += n;
                }
                avcodec_send_frame(g.enc, nullptr);
                while (avcodec_receive_packet(g.enc, pkt) >= 0) {
                    pkt->stream_index = st->index;
                    av_packet_rescale_ts(pkt, g.enc->time_base, st->time_base);
                    av_interleaved_write_frame(oc, pkt);
                    av_packet_unref(pkt);
                }
                av_frame_free(&af);
                av_packet_free(&pkt);
                av_write_trailer(oc);
                return BS_OK;
            };

            if (write_pcm_mkv(s24_mkv_path, AV_CODEC_ID_PCM_S24LE, AV_SAMPLE_FMT_S32, 24, 4800, 0x123400) != BS_OK)
                return -520;
            char err[256]{};
            bs_stream_audio *sa24 = nullptr;
            bs_audio_props props24{};
            if (bs_stream_audio_open_track(s24_mkv_path, -1, &sa24, &props24, err, sizeof(err)) != BS_OK || !sa24)
                return -521;
            const bool ok24 = (props24.bytes_per_sample == 4 && props24.bits_per_sample == 24 && props24.is_float == 0);
            bs_stream_audio_close(sa24);
            if (!ok24)
                return -522;

            // 6 seconds @ 48 kHz = 288,000 samples so seek_near_eof (< 4s before end) enters near_eof.
            constexpr int64_t kSeekTotal = 288000;
            constexpr int16_t kPattern = 0x2000;
            if (write_pcm_mkv(seek_mkv_path, AV_CODEC_ID_PCM_S16LE, AV_SAMPLE_FMT_S16, 16, kSeekTotal, kPattern) != BS_OK)
                return -530;
            bs_stream_audio *sa16 = nullptr;
            bs_audio_props props16{};
            if (bs_stream_audio_open_track(seek_mkv_path, -1, &sa16, &props16, err, sizeof(err)) != BS_OK || !sa16)
                return -531;
            if (bs_stream_audio_seek(sa16, kSeekTotal - 24000, err, sizeof(err)) != BS_OK) {
                bs_stream_audio_close(sa16);
                return -532;
            }
            std::vector<int16_t> read_buf(4096, 0);
            size_t got = 0;
            if (bs_stream_audio_read(sa16, reinterpret_cast<uint8_t *>(read_buf.data()), read_buf.size(), &got, err, sizeof(err)) != BS_OK) {
                bs_stream_audio_close(sa16);
                return -533;
            }
            bs_stream_audio_close(sa16);
            if (got != read_buf.size())
                return -534;
            for (int16_t v : read_buf) {
                if (v != kPattern)
                    return -535;
            }
        }

        return BS_OK;
    } catch (...) {
        return BS_ERR;
    }
}

// MEDIA-11 regression test: allocation failure in retained display frame wrapper after
// `av_frame_clone` must not leak the cloned `AVFrame` or hold onto its `AVBufferRef`.
extern "C" int bs_test_retained_frame_oom_no_leak_check(void) {
    struct FrameGuard {
        AVFrame *F = nullptr;
        ~FrameGuard() {
            av_frame_free(&F);
        }
    } guard{av_frame_alloc()};
    if (!guard.F)
        return BS_ERR;
    guard.F->format = AV_PIX_FMT_RGBA;
    guard.F->width = 4;
    guard.F->height = 4;
    if (av_frame_get_buffer(guard.F, 0) < 0 || !guard.F->buf[0])
        return BS_ERR;
    if (av_buffer_get_ref_count(guard.F->buf[0]) != 1)
        return -10;

    bool caught_bad_alloc = false;
    try {
        (void)CloneRetainedDisplayFrameWith(guard.F, []() -> std::unique_ptr<bs_retained_display_frame> {
            throw std::bad_alloc();
        });
    } catch (const std::bad_alloc &) {
        caught_bad_alloc = true;
    } catch (...) {
        return -11;
    }
    if (!caught_bad_alloc)
        return -12;
    if (av_buffer_get_ref_count(guard.F->buf[0]) != 1)
        return -13;

    try {
        auto ok_retained = CloneRetainedDisplayFrame(guard.F);
        if (!ok_retained || !ok_retained->Frame || av_buffer_get_ref_count(guard.F->buf[0]) != 2)
            return -14;
    } catch (...) {
        return -15;
    }
    if (av_buffer_get_ref_count(guard.F->buf[0]) != 1)
        return -16;
    return BS_OK;
}

namespace {

struct Media02MockWavReader {
    const uint8_t *Data = nullptr;
    size_t Len = 0;
    size_t Pos = 0;
    size_t FailAtByte = SIZE_MAX;

    static int Read(void *opaque, uint8_t *buf, int buf_size) {
        auto *r = static_cast<Media02MockWavReader *>(opaque);
        if (!r || buf_size <= 0)
            return AVERROR(EINVAL);
        if (r->Pos >= r->FailAtByte)
            return AVERROR(EIO);
        if (r->Pos >= r->Len)
            return AVERROR_EOF;
        const size_t avail = std::min(r->FailAtByte - r->Pos, r->Len - r->Pos);
        const size_t n = std::min(avail, static_cast<size_t>(buf_size));
        std::memcpy(buf, r->Data + r->Pos, n);
        r->Pos += n;
        return static_cast<int>(n);
    }

    static int64_t Seek(void *opaque, int64_t offset, int whence) {
        auto *r = static_cast<Media02MockWavReader *>(opaque);
        if (!r)
            return AVERROR(EINVAL);
        if (whence == AVSEEK_SIZE)
            return static_cast<int64_t>(r->Len);
        const int origin = whence & ~AVSEEK_FORCE;
        int64_t target = 0;
        if (origin == SEEK_SET)
            target = offset;
        else if (origin == SEEK_CUR)
            target = static_cast<int64_t>(r->Pos) + offset;
        else if (origin == SEEK_END)
            target = static_cast<int64_t>(r->Len) + offset;
        else
            return AVERROR(EINVAL);
        if (target < 0 || static_cast<size_t>(target) > r->Len)
            return AVERROR(EINVAL);
        r->Pos = static_cast<size_t>(target);
        return target;
    }
};

struct Media02MockSlot {
    Media02MockWavReader Reader;
    AVIOContext *Pb = nullptr;
    ~Media02MockSlot() {
        if (Pb) {
            av_freep(&Pb->buffer);
            avio_context_free(&Pb);
        }
    }
};

struct Media02ScopedMockOpen {
    const char *MockPath = nullptr;
    const std::vector<uint8_t> *Wav = nullptr;
    size_t *FailAtByte = nullptr;
    std::vector<std::unique_ptr<Media02MockSlot>> Slots;
    bs_shim_hooks::TestOpenInputFn PrevFn = nullptr;
    static inline thread_local Media02ScopedMockOpen *Active = nullptr;

    Media02ScopedMockOpen(const char *path, const std::vector<uint8_t> *wav, size_t *fail_at)
        : MockPath(path), Wav(wav), FailAtByte(fail_at), PrevFn(bs_shim_hooks::g_test_open_input) {
        Active = this;
        bs_shim_hooks::g_test_open_input = &OpenHook;
    }
    ~Media02ScopedMockOpen() {
        bs_shim_hooks::g_test_open_input = PrevFn;
        Active = nullptr;
    }

    static int OpenHook(AVFormatContext **ctx, const char *path_utf8, AVDictionary **opts) noexcept {
        Media02ScopedMockOpen *self = Active;
        if (!self || !path_utf8 || std::strcmp(path_utf8, self->MockPath) != 0)
            return avformat_open_input(ctx, path_utf8, nullptr, opts);
        auto slot = std::make_unique<Media02MockSlot>();
        slot->Reader = Media02MockWavReader{self->Wav->data(), self->Wav->size(), 0, *self->FailAtByte};
        auto *avio_buf = static_cast<uint8_t *>(av_malloc(4096));
        if (!avio_buf)
            return AVERROR(ENOMEM);
        slot->Pb = avio_alloc_context(avio_buf, 4096, 0, &slot->Reader, &Media02MockWavReader::Read,
                                      nullptr, &Media02MockWavReader::Seek);
        if (!slot->Pb) {
            av_free(avio_buf);
            return AVERROR(ENOMEM);
        }
        AVFormatContext *ic = avformat_alloc_context();
        if (!ic)
            return AVERROR(ENOMEM);
        ic->pb = slot->Pb;
        ic->flags |= AVFMT_FLAG_CUSTOM_IO;
        const int rc = avformat_open_input(&ic, path_utf8, nullptr, opts);
        if (rc < 0)
            return rc;
        *ctx = ic;
        self->Slots.push_back(std::move(slot));
        return 0;
    }
};

} // namespace

// MEDIA-02 regression test: genuine EOF succeeds with short read, while mid-stream `AVERROR(EIO)`
// in `bs_stream_audio_read` and `bs_stream_audio_seek` returns `BS_ERR` with explicit error text.
extern "C" int bs_test_audio_io_error_check(void) {

    struct StreamGuard {
        bs_stream_audio *Sa = nullptr;
        ~StreamGuard() {
            bs_stream_audio_close(Sa);
        }
    };

    try {
        constexpr int kSamples = 65536;
        constexpr uint32_t kDataBytes = static_cast<uint32_t>(kSamples * 2);
        std::vector<uint8_t> wav(44 + kDataBytes, 0);
        auto write_u16 = [&](size_t off, uint16_t v) {
            wav[off] = static_cast<uint8_t>(v & 0xFF);
            wav[off + 1] = static_cast<uint8_t>((v >> 8) & 0xFF);
        };
        auto write_u32 = [&](size_t off, uint32_t v) {
            wav[off] = static_cast<uint8_t>(v & 0xFF);
            wav[off + 1] = static_cast<uint8_t>((v >> 8) & 0xFF);
            wav[off + 2] = static_cast<uint8_t>((v >> 16) & 0xFF);
            wav[off + 3] = static_cast<uint8_t>((v >> 24) & 0xFF);
        };
        std::memcpy(&wav[0], "RIFF", 4);
        write_u32(4, 36 + kDataBytes);
        std::memcpy(&wav[8], "WAVEfmt ", 8);
        write_u32(16, 16);
        write_u16(20, 1);
        write_u16(22, 1);
        write_u32(24, 48000);
        write_u32(28, 96000);
        write_u16(32, 2);
        write_u16(34, 16);
        std::memcpy(&wav[36], "data", 4);
        write_u32(40, kDataBytes);
        for (int i = 0; i < kSamples; ++i)
            write_u16(44 + static_cast<size_t>(i) * 2, static_cast<uint16_t>(1000));

        const char *kMockPath = "__w23_mock_media02__.wav";
        char err[256]{};
        std::vector<uint8_t> pcm(4096 * 2, 0);

        // Control: genuine EOF must return BS_OK with total samples matching kSamples.
        size_t fail_at = SIZE_MAX;
        {
            Media02ScopedMockOpen mock(kMockPath, &wav, &fail_at);
            StreamGuard g;
            bs_audio_props props{};
            if (bs_stream_audio_open_track(kMockPath, -1, &g.Sa, &props, err, sizeof(err)) != BS_OK || !g.Sa)
                return -20;
            size_t total_got = 0;
            while (true) {
                size_t got = 0;
                if (bs_stream_audio_read(g.Sa, pcm.data(), 4096, &got, err, sizeof(err)) != BS_OK)
                    return -21;
                total_got += got;
                if (got == 0)
                    break;
            }
            if (total_got != kSamples)
                return -22;
        }

        // Regression A: mid-stream AVERROR(EIO) must NOT be disguised as short BS_OK EOF.
        fail_at = 44 + 32768 * 2;
        {
            Media02ScopedMockOpen mock(kMockPath, &wav, &fail_at);
            StreamGuard g;
            bs_audio_props props{};
            if (bs_stream_audio_open_track(kMockPath, -1, &g.Sa, &props, err, sizeof(err)) != BS_OK || !g.Sa)
                return -23;
            bool saw_err = false;
            for (int iter = 0; iter < 32; ++iter) {
                size_t got = 0;
                err[0] = '\0';
                const int rc = bs_stream_audio_read(g.Sa, pcm.data(), 4096, &got, err, sizeof(err));
                if (rc == BS_ERR) {
                    saw_err = (err[0] != '\0');
                    break;
                }
                if (got < 4096)
                    return -24;
            }
            if (!saw_err)
                return -25;
        }

        // Regression B: mid-seek AVERROR(EIO) must return BS_ERR instead of PastEnd BS_OK.
        {
            fail_at = 44 + 8192 * 2;
            Media02ScopedMockOpen mock(kMockPath, &wav, &fail_at);
            StreamGuard g;
            bs_audio_props props{};
            if (bs_stream_audio_open_track(kMockPath, -1, &g.Sa, &props, err, sizeof(err)) != BS_OK || !g.Sa)
                return -26;
            err[0] = '\0';
            const int rc = bs_stream_audio_seek(g.Sa, 48000, err, sizeof(err));
            if (rc != BS_ERR || err[0] == '\0')
                return -27;
        }

        return BS_OK;
    } catch (...) {
        return BS_ERR;
    }
}
