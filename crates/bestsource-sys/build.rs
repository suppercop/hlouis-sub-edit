//! Compiles `BestSource` (MIT) + `libp2p` (WTFPL) + the `extern "C"` shim with `cc` and links
//! the result statically. `FFmpeg` stays an LGPL DLL: only its import libraries are linked.
//!
//! The pinned sources are fetched and SHA-256 verified by `scripts/fetch-native.ps1` into
//! `.native/src/{bestsource,libp2p,xxhash}`; nothing here touches the network.

use std::env;
use std::path::{Path, PathBuf};

fn native_dir() -> PathBuf {
    if let Ok(dir) = env::var("HLOUIS_NATIVE_DIR") {
        return PathBuf::from(dir);
    }
    let manifest_dir =
        PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR is set"));
    manifest_dir
        .parent()
        .and_then(Path::parent)
        .expect("crate lives in workspace/crates/bestsource-sys")
        .join(".native")
}

fn require(path: &Path) {
    assert!(
        path.exists(),
        "{} is missing; run scripts/fetch-native.ps1 first",
        path.display()
    );
}

fn main() {
    println!("cargo:rerun-if-env-changed=HLOUIS_NATIVE_DIR");
    println!("cargo:rerun-if-changed=shim/bs_shim.cpp");
    println!("cargo:rerun-if-changed=shim/bs_shim.h");

    let native = native_dir();
    let src = native.join("src");
    let bs = src.join("bestsource").join("src");
    let p2p = src.join("libp2p");
    let xxh = src.join("xxhash");
    let include = native.join("include");
    let lib = native.join("lib");
    for p in [
        &bs.join("videosource.cpp"),
        &p2p.join("p2p_api.cpp"),
        &xxh.join("xxhash.h"),
        &include.join("libavcodec").join("avcodec.h"),
        &lib.join("avcodec.lib"),
    ] {
        require(p);
    }
    for stamp in ["bestsource.stamp", "libp2p.stamp", "xxhash.stamp"] {
        println!("cargo:rerun-if-changed={}", src.join(stamp).display());
    }
    println!(
        "cargo:rerun-if-changed={}",
        bs.join("videosource.cpp").display()
    );
    println!(
        "cargo:rerun-if-changed={}",
        bs.join("videosource.h").display()
    );
    println!(
        "cargo:rerun-if-changed={}",
        bs.join("audiosource.cpp").display()
    );

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR is set"));
    patch_video_header(&bs.join("videosource.h"), &out_dir);
    let patched_video = patch_videosource(&bs.join("videosource.cpp"), &out_dir);
    patch_audio_header(&bs.join("audiosource.h"), &out_dir);
    let patched_audio = patch_audiosource(&bs.join("audiosource.cpp"), &out_dir);

    let mut build = cc::Build::new();
    build
        .cpp(true)
        .std("c++17")
        .warnings(false)
        .flag_if_supported("/W0")
        .flag("/EHsc")
        .flag("/utf-8")
        .flag("/permissive-")
        .define("_CRT_SECURE_NO_WARNINGS", None)
        .define("NOMINMAX", None)
        .define("P2P_SIMD", None)
        .define("XXH_INLINE_ALL", None)
        .define("__STDC_CONSTANT_MACROS", None)
        .include(&out_dir)
        .include(&bs)
        .include(&p2p)
        .include(&xxh)
        .include(&include)
        .include("shim");
    for f in ["bsshared.cpp", "gpuhash.cpp"] {
        build.file(bs.join(f));
    }
    build.file(patch_tracklist(&bs.join("tracklist.cpp"), &out_dir));
    build.file(&patched_audio);
    build.file(&patched_video);
    for f in [
        "p2p_api.cpp",
        "v210.cpp",
        "simd/cpuinfo_x86.cpp",
        "simd/p2p_simd.cpp",
        "simd/p2p_sse41.cpp",
    ] {
        build.file(p2p.join(f));
    }
    build.file("shim/bs_shim.cpp");
    build.compile("bestsource_shim");

    println!("cargo:rustc-link-search=native={}", lib.display());
    for l in ["avformat", "avcodec", "avutil", "swscale"] {
        println!("cargo:rustc-link-lib=dylib={l}");
    }
    for l in ["shell32", "ole32", "uuid"] {
        println!("cargo:rustc-link-lib=dylib={l}");
    }
}

fn patch_once(src: &mut String, anchor: &str, replacement: &str, label: &str) {
    assert!(
        src.contains(anchor),
        "bestsource patch anchor missing for {label}: {anchor:?}"
    );
    *src = src.replacen(anchor, replacement, 1);
}

fn patch_stream_probe(text: &mut String, include: &str) {
    patch_once(
        text,
        include,
        &format!(
            "{include}\n\nstruct AVFormatContext;\nstruct AVDictionary;\n\nnamespace bs_shim_hooks {{\nint OpenInput(AVFormatContext **ctx, const char *path_utf8, AVDictionary **opts) noexcept;\nint ProbeStreamInfo(AVFormatContext *format);\n}}"
        ),
        "stream probe hook declaration",
    );
    patch_once(
        text,
        "avformat_find_stream_info(FormatContext, nullptr)",
        "bs_shim_hooks::ProbeStreamInfo(FormatContext)",
        "stream probe hook",
    );
}

fn patch_read_packet(text: &mut String, class_name: &str, track_last_error: bool, label: &str) {
    let old = format!(
        "bool {class_name}::ReadPacket() {{\n    while (av_read_frame(FormatContext, Packet) >= 0) {{\n        if (Packet->stream_index == TrackNumber)\n            return true;\n        av_packet_unref(Packet);\n    }}\n    return false;\n}}"
    );
    let (reset_err, track_corrupt, set_err) = if track_last_error {
        (
            "    LastErrorCodeValue = 0;\n",
            "\n                LastPacketCorrupt = (Packet->flags & AV_PKT_FLAG_CORRUPT) != 0;",
            "            if (FormatContext && FormatContext->pb && FormatContext->pb->error < 0)\n                LastErrorCodeValue = FormatContext->pb->error;\n            else if (Rc != AVERROR_EOF && (!FormatContext || !FormatContext->pb || !avio_feof(FormatContext->pb)))\n                LastErrorCodeValue = Rc;\n            else if (!Seeked && (LastPacketCorrupt || bs_shim_hooks::IsTruncatedContainerAtEof(FormatContext, TrackNumber, CurrentSample, CodecContext ? CodecContext->sample_rate : 0, Seeked, LastPacketCorrupt)))\n                LastErrorCodeValue = AVERROR_INVALIDDATA;\n",
        )
    } else {
        ("", "", "")
    };
    let new = format!(
        "bool {class_name}::ReadPacket() {{\n{reset_err}    int ReadErrors = 0;\n    for (;;) {{\n        const int64_t PrevPos = FormatContext->pb ? avio_tell(FormatContext->pb) : -1;\n        const int Rc = av_read_frame(FormatContext, Packet);\n        if (Rc >= 0) {{\n            if (Packet->stream_index == TrackNumber) {{{track_corrupt}\n                return true;\n            }}\n            ReadErrors = 0;\n            av_packet_unref(Packet);\n            continue;\n        }}\n        av_packet_unref(Packet);\n        if (!bs_shim_hooks::ShouldRetryReadPacket(FormatContext, Rc, PrevPos, ReadErrors)) {{\n{set_err}            return false;\n        }}\n    }}\n}}"
    );
    patch_once(text, &old, &new, label);
}

fn patch_mpegts_resync(text: &mut String, label: &str) {
    patch_once(
        text,
        "    AVDictionary *Dict = nullptr;\n    for (const auto &Iter : LAVFOpts)\n        av_dict_set(&Dict, Iter.first.c_str(), Iter.second.c_str(), 0);\n\n    if (avformat_open_input(&FormatContext, SourceFile.u8string().c_str(), nullptr, &Dict) != 0) {",
        "    AVDictionary *Dict = nullptr;\n    for (const auto &Iter : LAVFOpts)\n        av_dict_set(&Dict, Iter.first.c_str(), Iter.second.c_str(), 0);\n    av_dict_set(&Dict, \"resync_size\", \"67108864\", AV_DICT_DONT_OVERWRITE);\n\n    if (bs_shim_hooks::OpenInput(&FormatContext, SourceFile.u8string().c_str(), &Dict) != 0) {",
        label,
    );
}

fn patch_tracklist(src_path: &Path, out_dir: &Path) -> PathBuf {
    println!("cargo:rerun-if-changed={}", src_path.display());
    let mut text = std::fs::read_to_string(src_path).expect("read tracklist.cpp");
    patch_mpegts_resync(&mut text, "tracklist mpegts resync_size");
    patch_stream_probe(&mut text, "#include \"tracklist.h\"");
    let out = out_dir.join("tracklist.cpp");
    std::fs::write(&out, text).expect("write patched tracklist.cpp");
    out
}

fn patch_videosource(src_path: &Path, out_dir: &Path) -> PathBuf {
    let mut text = std::fs::read_to_string(src_path)
        .expect("read videosource.cpp")
        .replace("\r\n", "\n");

    patch_once(
        &mut text,
        "#include \"version.h\"",
        "#include \"version.h\"\n#include <algorithm>\n\nextern \"C\" {\nuint64_t bs_rust_hash_video_planes(const uint8_t *const *planes, const int *strides, const int *sample_sizes, int num_planes, int width, int height, int chroma_w, int chroma_h);\n}\n\nnamespace bs_shim_hooks {\nvoid OnFrameIndexed(int64_t pts, bool keyframe, const AVFrame *frame) noexcept;\nbool ShouldAbortOnCacheMiss() noexcept;\nbool ShouldRetryReadPacket(const AVFormatContext *format, int rc, int64_t prev_pos, int &read_errors) noexcept;\nAVBufferRef *D3D11Device() noexcept;\nbool ConsumeDecoderReset() noexcept;\nbool IsSequentialDisplayFrame(int64_t frame) noexcept;\nbool CanIdentifyAnchorByPts() noexcept;\nbool IsAllPtsNonDecreasing() noexcept;\nbool IsUniqueAnchorPts(int64_t frame_pts) noexcept;\nbool LookupD3D11AnchorHash(int64_t pts, uint8_t *out_hash, size_t out_len) noexcept;\nbool ShouldSkipD3D11Readback(int64_t frame_pts) noexcept;\nint TransferD3D11Frame(AVFrame *dst, const AVFrame *hw_frame) noexcept;\nuint64_t HashD3D11Readback(const AVFrame *frame);\n}\n\nnamespace bs_d3d11_anchor {\nusing LookupFn = bool (*)(const void *ctx, int64_t pts, uint8_t *out_hash, size_t out_len);\ninline thread_local LookupFn g_lookup_fn = nullptr;\ninline thread_local const void *g_lookup_ctx = nullptr;\nstruct ScopedLookup {\n    LookupFn PrevFn = g_lookup_fn;\n    const void *PrevCtx = g_lookup_ctx;\n    ScopedLookup(LookupFn Fn, const void *Ctx) noexcept {\n        g_lookup_fn = Fn;\n        g_lookup_ctx = Ctx;\n    }\n    ~ScopedLookup() {\n        g_lookup_fn = PrevFn;\n        g_lookup_ctx = PrevCtx;\n    }\n};\ninline thread_local bool g_allow_nonref_skip = true;\nstruct ScopedDisableNonRefSkip {\n    bool Prev = g_allow_nonref_skip;\n    ScopedDisableNonRefSkip() noexcept { g_allow_nonref_skip = false; }\n    ~ScopedDisableNonRefSkip() { g_allow_nonref_skip = Prev; }\n};\n}",
        "videosource hooks decl",
    );
    patch_once(
        &mut text,
        "    XXH3_state_t *hctx = XXH3_createState();",
        "    const uint64_t Hash = bs_rust_hash_video_planes(Frame->data, Frame->linesize, SampleSize, NumPlanes, Frame->width, Frame->height, desc->log2_chroma_w, desc->log2_chroma_h);\n    static_assert(sizeof(Result) == sizeof(Hash));\n    memcpy(Result.data(), &Hash, sizeof(Hash));\n    return Result;\n\n    XXH3_state_t *hctx = XXH3_createState();",
        "videosource Rust runtime-dispatched frame hashing",
    );
    patch_once(
        &mut text,
        "        const bool IndexFromCache = (CacheMode != bcmDisable) && ReadVideoTrackIndex(IsAbsolutePathCacheMode(CacheMode), CachePath);\n        if (!IndexFromCache) {",
        "        const bool IndexFromCache = (CacheMode != bcmDisable) && ReadVideoTrackIndex(IsAbsolutePathCacheMode(CacheMode), CachePath);\n        if (!IndexFromCache) {\n            if (bs_shim_hooks::ShouldAbortOnCacheMiss())\n                throw BestSourceException(\"cached video index unavailable or invalid\");",
        "videosource cache-only guard",
    );
    patch_once(
        &mut text,
        "        TrackIndex.Frames.push_back({ F->pts, F->repeat_pict, !!(F->flags & AV_FRAME_FLAG_KEY), !!(F->flags & AV_FRAME_FLAG_TOP_FIELD_FIRST), GetEffectivePixelFormat(F), VisibleWidth(F), VisibleHeight(F), HashDecodedFrame(Decoder.get(), F) });",
        "        TrackIndex.Frames.push_back({ F->pts, F->repeat_pict, !!(F->flags & AV_FRAME_FLAG_KEY), !!(F->flags & AV_FRAME_FLAG_TOP_FIELD_FIRST), GetEffectivePixelFormat(F), VisibleWidth(F), VisibleHeight(F), HashDecodedFrame(Decoder.get(), F) });\n        bs_shim_hooks::OnFrameIndexed(F->pts, !!(F->flags & AV_FRAME_FLAG_KEY), F);",
        "videosource progressive hook",
    );
    patch_once(
        &mut text,
        "        int DictSize = ReadInt(F);\n        if (DictSize > 0xFF)\n            return false;",
        "        int DictSize = ReadInt(F);\n        if (DictSize < 0 || DictSize > 0xFF)\n            return false;",
        "videosource dict size check",
    );
    patch_once(
        &mut text,
        "    for (const auto &FI : Index.Frames)\n        if (!av_pix_fmt_desc_get(static_cast<AVPixelFormat>(FI.Format)) || FI.Width <= 0 || FI.Height <= 0)\n            return false;",
        "    for (const auto &FI : Index.Frames)\n        if (!av_pix_fmt_desc_get(static_cast<AVPixelFormat>(FI.Format)) || FI.Width <= 0 || FI.Height <= 0 || FI.RepeatPict < 0)\n            return false;",
        "videosource repeat_pict check",
    );
    patch_once(
        &mut text,
        "BestVideoFrame::BestVideoFrame(AVFrame *F) {\n    assert(F);\n    Frame = av_frame_clone(F);\n    /* Resolved through the frames context for hardware frames, whose own format is a placeholder\n       with no components and would otherwise be reported as 0 bit gray. */\n    auto Desc = av_pix_fmt_desc_get(GetEffectivePixelFormat(Frame));\n    VF.Set(Desc);",
        "BestVideoFrame::BestVideoFrame(AVFrame *F) {\n    if (!F)\n        throw BestSourceException(\"Attempted to construct video frame from null AVFrame\");\n    if (!F->data[0] && !F->hw_frames_ctx)\n        throw BestSourceException(\"Attempted to construct video frame without pixel buffers\");\n    Frame = av_frame_clone(F);\n    if (!Frame)\n        throw BestSourceException(\"Failed to clone video frame\");\n    /* Resolved through the frames context for hardware frames, whose own format is a placeholder\n       with no components and would otherwise be reported as 0 bit gray. */\n    auto Desc = av_pix_fmt_desc_get(GetEffectivePixelFormat(Frame));\n    if (!Desc) {\n        av_frame_free(&Frame);\n        throw BestSourceException(\"Video frame has an unknown pixel format\");\n    }\n    VF.Set(Desc);",
        "videosource null/hollow frame guard in BestVideoFrame",
    );
    patch_once(
        &mut text,
        "void BestVideoSource::Cache::CacheFrame(int64_t FrameNumber, AVFrame *Frame) {\n    assert(Frame);\n    assert(FrameNumber >= 0);",
        "void BestVideoSource::Cache::CacheFrame(int64_t FrameNumber, AVFrame *Frame) {\n    if (!Frame)\n        return;\n    if ((!Frame->data[0] || !Frame->buf[0]) && !Frame->hw_frames_ctx) {\n        av_frame_free(&Frame);\n        return;\n    }\n    assert(FrameNumber >= 0);",
        "videosource reject null/hollow frames from FrameCache",
    );
    patch_once(
        &mut text,
        "    while (true) {\n        int Ret = avcodec_receive_frame(CodecContext, HWMode ? HWFrame : DecodeFrame);",
        "    bool SentEof = false;\n    int ConsecutiveErrors = 0;\n    while (true) {\n        int Ret = avcodec_receive_frame(CodecContext, HWMode ? HWFrame : DecodeFrame);\n        if (Ret == 0)\n            ConsecutiveErrors = 0;",
        "videosource DecodeNextFrame EOF/error state",
    );
    patch_once(
        &mut text,
        "        } else if (Ret == AVERROR(EAGAIN) || Ret == AVERROR_INPUT_CHANGED) { // AVERROR_INPUT_CHANGED is only used for two things inside FFmpeg and the other one can't happen, therefore we don't need to care about whether or not variable format is allowed\n            if (ReadPacket()) {\n                if (PacketDTSLog)\n                    PacketDTSLog->push_back(Packet->dts);\n                avcodec_send_packet(CodecContext, Packet);\n                av_packet_unref(Packet);\n            } else {\n                avcodec_send_packet(CodecContext, nullptr);\n            }\n        } else {\n            break; // Probably EOF or some unrecoverable error so stop here\n        }",
        "        } else if (Ret == AVERROR(EAGAIN) || Ret == AVERROR_INPUT_CHANGED) {\n            ConsecutiveErrors = 0;\n            if (!SentEof && ReadPacket()) {\n                if (PacketDTSLog)\n                    PacketDTSLog->push_back(Packet->dts);\n                const int SendRet = avcodec_send_packet(CodecContext, Packet);\n                av_packet_unref(Packet);\n                if (SendRet == AVERROR(ENOMEM) || SendRet == AVERROR(EINVAL))\n                    break;\n            } else if (!SentEof) {\n                SentEof = true;\n                const int SendRet = avcodec_send_packet(CodecContext, nullptr);\n                if (SendRet == AVERROR(ENOMEM) || SendRet == AVERROR(EINVAL))\n                    break;\n            } else {\n                break;\n            }\n        } else if (Ret == AVERROR_EOF || Ret == AVERROR(ENOMEM) || Ret == AVERROR(EINVAL)) {\n            break;\n        } else if (++ConsecutiveErrors > 64) {\n            break;\n        }",
        "videosource DecodeNextFrame tolerate transient decode errors",
    );
    patch_once(
        &mut text,
        "    if (TrackNumber < 0) {\n        for (int i = 0; i < static_cast<int>(FormatContext->nb_streams); i++) {\n            if (FormatContext->streams[i]->codecpar->codec_type == AVMEDIA_TYPE_VIDEO) {",
        "    if (TrackNumber < 0) {\n        for (int i = 0; i < static_cast<int>(FormatContext->nb_streams); i++) {\n            if (FormatContext->streams[i]->codecpar->codec_type == AVMEDIA_TYPE_VIDEO &&\n                !(FormatContext->streams[i]->disposition & AV_DISPOSITION_ATTACHED_PIC)) {",
        "videosource skip attached pictures when selecting video track",
    );
    patch_once(
        &mut text,
        "    if (FormatContext->streams[TrackNumber]->codecpar->codec_type != AVMEDIA_TYPE_VIDEO)\n        throw BestSourceException(\"Not a video track\");",
        "    if (FormatContext->streams[TrackNumber]->codecpar->codec_type != AVMEDIA_TYPE_VIDEO ||\n        (FormatContext->streams[TrackNumber]->disposition & AV_DISPOSITION_ATTACHED_PIC))\n        throw BestSourceException(\"Not a video track\");",
        "videosource reject attached picture track selection",
    );
    patch_d3d11(&mut text);
    patch_read_packet(
        &mut text,
        "LWVideoDecoder",
        false,
        "videosource ReadPacket retry",
    );
    patch_mpegts_resync(&mut text, "videosource mpegts resync_size");
    patch_stream_probe(&mut text, "#include \"version.h\"");

    let out = out_dir.join("videosource.cpp");
    std::fs::write(&out, text).expect("write patched videosource.cpp");
    out
}

// One ordered list of textual patches to upstream BestSource; splitting it would scatter the patch order.
#[allow(clippy::too_many_lines)]
fn patch_d3d11(text: &mut String) {
    patch_once(
        text,
        "    const AVHWDeviceType Type = GPU ?",
        "    if (auto *Device = bs_shim_hooks::D3D11Device()) {\n        SharedHWDevice = Device;\n        Threads = 1;\n        HWDeviceName = \"d3d11va\";\n    } else if (!GPU) {\n        SharedHWDevice = nullptr;\n    }\n    const AVHWDeviceType Type = (GPU || SharedHWDevice) ?",
        "D3D11VA display decoder",
    );
    patch_once(
        text,
        "const char *const HWDeviceName",
        "const char *HWDeviceName",
        "D3D11VA device name",
    );
    patch_once(
        text,
        "                    if (LastGpuHashValid) {",
        "                    if (bs_shim_hooks::D3D11Device()) {\n                        if (HWFrame->format != AV_PIX_FMT_D3D11)\n                            throw BestSourceHWDecoderException(\"D3D11VA frame readback failed\");\n                        if (bs_shim_hooks::ShouldSkipD3D11Readback(HWFrame->pts)) {\n                            av_frame_unref(DecodeFrame);\n                            DecodeFrame->format = AV_PIX_FMT_NV12;\n                            DecodeFrame->width = HWFrame->width;\n                            DecodeFrame->height = HWFrame->height;\n                            if (av_frame_copy_props(DecodeFrame, HWFrame) < 0)\n                                throw BestSourceHWDecoderException(\"D3D11VA anchor metadata copy failed\");\n                        } else if (bs_shim_hooks::TransferD3D11Frame(DecodeFrame, HWFrame) < 0 ||\n                            av_frame_copy_props(DecodeFrame, HWFrame) < 0 ||\n                            av_frame_apply_cropping(DecodeFrame, AV_FRAME_CROP_UNALIGNED) < 0 ||\n                            (DecodeFrame->format != AV_PIX_FMT_NV12 && DecodeFrame->format != AV_PIX_FMT_P010LE) ||\n                            (DecodeFrame->width & 1) || (DecodeFrame->height & 1)) {\n                            throw BestSourceHWDecoderException(\"D3D11VA frame readback failed\");\n                        }\n                    } else if (LastGpuHashValid) {",
        "D3D11VA semiplanar readback",
    );
    patch_once(
        text,
        "if (HWFrame->format != AV_PIX_FMT_D3D11)\n                            throw BestSourceHWDecoderException(\"D3D11VA frame readback failed\");",
        "if (HWFrame->format != AV_PIX_FMT_D3D11) {\n                            const AVPixFmtDescriptor *Desc = av_pix_fmt_desc_get(static_cast<AVPixelFormat>(HWFrame->format));\n                            if (Desc && !(Desc->flags & AV_PIX_FMT_FLAG_HWACCEL))\n                                throw BestSourceHWDecoderException(\"Decoder does not support device type d3d11va\");\n                            throw BestSourceHWDecoderException(\"D3D11VA frame readback failed\");\n                        }",
        "D3D11VA unsupported format silent fallback",
    );
    patch_once(
        text,
        "    return GetHash(Frame);",
        "    if (bs_shim_hooks::D3D11Device()) {\n        std::array<uint8_t, HashSize> Result{};\n        if (Frame && Frame->pts != AV_NOPTS_VALUE &&\n            bs_d3d11_anchor::g_lookup_fn &&\n            bs_d3d11_anchor::g_lookup_fn(bs_d3d11_anchor::g_lookup_ctx, Frame->pts, Result.data(), Result.size())) {\n            return Result;\n        }\n        const auto Hash = bs_shim_hooks::HashD3D11Readback(Frame);\n        static_assert(sizeof(Result) == sizeof(Hash));\n        memcpy(Result.data(), &Hash, sizeof(Hash));\n        return Result;\n    }\n    return GetHash(Frame);",
        "D3D11VA software-index hash",
    );
    patch_once(
        text,
        "    N = GetOriginalFrameNumber(N);\n\n    std::unique_ptr<BestVideoFrame>",
        "    if (bs_shim_hooks::ConsumeDecoderReset()) {\n        FrameCache.Clear();\n        for (auto &Decoder : Decoders)\n            Decoder.reset();\n        BadSeekLocations.clear();\n        LinearMode = false;\n    }\n\n    const auto D3D11AnchorLookup = [](const void *Ctx, int64_t Pts, uint8_t *OutHash, size_t OutLen) -> bool {\n        if (!Ctx || !OutHash || Pts == AV_NOPTS_VALUE)\n            return false;\n        if (!bs_shim_hooks::IsAllPtsNonDecreasing())\n            return bs_shim_hooks::LookupD3D11AnchorHash(Pts, OutHash, OutLen);\n        const auto &Frames = *static_cast<const decltype(TrackIndex.Frames) *>(Ctx);\n        if (Frames.empty())\n            return false;\n        auto It = std::lower_bound(Frames.begin(), Frames.end(), Pts,\n            [](const auto &FI, int64_t P) { return FI.PTS < P; });\n        if (It == Frames.end() || It->PTS != Pts)\n            return false;\n        if (It != Frames.begin() && (It - 1)->PTS == Pts)\n            return false;\n        if ((It + 1) != Frames.end() && (It + 1)->PTS == Pts)\n            return false;\n        if (It->Hash.size() != OutLen)\n            return false;\n        memcpy(OutHash, It->Hash.data(), OutLen);\n        return true;\n    };\n    bs_d3d11_anchor::ScopedLookup D3D11AnchorScope(\n        bs_shim_hooks::CanIdentifyAnchorByPts() ? static_cast<bs_d3d11_anchor::LookupFn>(D3D11AnchorLookup) : nullptr,\n        &TrackIndex.Frames);\n\n    N = GetOriginalFrameNumber(N);\n\n    std::unique_ptr<BestVideoFrame>",
        "reset decoder state on backend change",
    );
    patch_once(
        text,
        "        if (RecordBadLocation)\n",
        "        if (bs_shim_hooks::D3D11Device() && (!RecordBadLocation || Depth >= 2))\n            throw BestSourceHWDecoderException(\"D3D11VA could not identify the indexed seek position\");\n        if (RecordBadLocation)\n",
        "D3D11VA seek mismatch",
    );
    patch_once(
        text,
        "    assert(!LinearMode);",
        "    if (bs_shim_hooks::D3D11Device())\n        throw BestSourceHWDecoderException(\"D3D11VA seek failed\");\n    assert(!LinearMode);",
        "D3D11VA seek fallback",
    );
    patch_once(
        text,
        "                if (Decoder->HasSeeked()) {",
        "                if (bs_shim_hooks::D3D11Device())\n                    throw BestSourceHWDecoderException(\"D3D11VA decoded frame does not match the software index\");\n                if (Decoder->HasSeeked()) {",
        "D3D11VA linear mismatch",
    );
    // Only the requested frame needs readback after BestSource identifies the seek anchor.
    patch_once(
        text,
        "        if (FrameNumber >= N - PreRoll) {\n            AVFrame *Frame = Decoder->GetNextFrame();",
        "        const int64_t FirstOutput = N - (bs_shim_hooks::D3D11Device() ? 0 : PreRoll);\n        if (FrameNumber >= FirstOutput) {\n            AVFrame *Frame = Decoder->GetNextFrame();",
        "D3D11VA skip intermediate readbacks",
    );
    patch_once(
        text,
        "            Decoder->SkipFrames(N - PreRoll - FrameNumber);",
        "            const int64_t D3D11Margin = (bs_d3d11_anchor::g_allow_nonref_skip &&\n                bs_shim_hooks::D3D11Device() && bs_shim_hooks::CanIdentifyAnchorByPts())\n                ? Decoder->D3D11SkipMarginFrames() : -1;\n            bool UsedNonRefSkip = false;\n            if (D3D11Margin > 0 && FirstOutput - FrameNumber >= D3D11Margin + 2 &&\n                FrameNumber >= 0 && FirstOutput < static_cast<int64_t>(TrackIndex.Frames.size())) {\n                bool MonotonicRange = TrackIndex.Frames[FrameNumber].PTS != AV_NOPTS_VALUE;\n                for (int64_t k = FrameNumber + 1; MonotonicRange && k <= FirstOutput; ++k) {\n                    if (TrackIndex.Frames[k].PTS == AV_NOPTS_VALUE ||\n                        TrackIndex.Frames[k].PTS <= TrackIndex.Frames[k - 1].PTS)\n                        MonotonicRange = false;\n                }\n                if (MonotonicRange) {\n                    const int64_t MarginFrame = FirstOutput - D3D11Margin;\n                    if (!Decoder->SkipNonRefD3D11(\n                            TrackIndex.Frames[MarginFrame].PTS,\n                            TrackIndex.Frames[FirstOutput - 1].PTS,\n                            FirstOutput)) {\n                        Decoder.reset();\n                        bs_d3d11_anchor::ScopedDisableNonRefSkip DisableSkip;\n                        return (SeekFrame >= 0) ? GetFrameInternal(N)\n                                                : GetFrameLinearInternal(N, -1, Depth, true);\n                    }\n                    UsedNonRefSkip = true;\n                }\n            }\n            if (!UsedNonRefSkip)\n                Decoder->SkipFrames(FirstOutput - FrameNumber);",
        "D3D11VA skip to requested frame",
    );
    patch_once(
        text,
        "bool LWVideoDecoder::SkipFrames(int64_t Count) {\n    while (Count-- > 0) {\n        if (DecodeSuccess) {\n            DecodeSuccess = DecodeNextFrame(true);\n            if (DecodeSuccess)\n                CurrentFrame++;\n        } else {\n            break;\n        }\n    }\n    return DecodeSuccess;\n}",
        "bool LWVideoDecoder::SkipFrames(int64_t Count) {\n    while (Count-- > 0) {\n        if (DecodeSuccess) {\n            DecodeSuccess = DecodeNextFrame(true);\n            if (DecodeSuccess)\n                CurrentFrame++;\n        } else {\n            break;\n        }\n    }\n    return DecodeSuccess;\n}\n\nint64_t LWVideoDecoder::D3D11SkipMarginFrames() const noexcept {\n    if (!HWMode || !DecodeSuccess || !CodecContext || CodecContext->has_b_frames <= 0)\n        return -1;\n    if (CodecContext->codec_id != AV_CODEC_ID_H264 && CodecContext->codec_id != AV_CODEC_ID_HEVC)\n        return -1;\n    return std::clamp<int64_t>(static_cast<int64_t>(CodecContext->has_b_frames) * 2 + 2, 4, 10);\n}\n\nbool LWVideoDecoder::SkipNonRefD3D11(int64_t MarginPts, int64_t PrevTargetPts, int64_t TargetFrame) {\n    if (!HWMode || !DecodeSuccess || !CodecContext)\n        return false;\n    struct ScopedSkipDefault {\n        AVCodecContext *Ctx;\n        AVDiscard Prev;\n        ~ScopedSkipDefault() { Ctx->skip_frame = Prev; }\n    } Guard{ CodecContext, CodecContext->skip_frame };\n\n    CodecContext->skip_frame = AVDISCARD_NONREF;\n    int64_t LastPts = AV_NOPTS_VALUE;\n    while (DecodeSuccess) {\n        DecodeSuccess = DecodeNextFrame(true);\n        if (!DecodeSuccess || !HWFrame)\n            return false;\n        LastPts = HWFrame->pts;\n        if (LastPts != AV_NOPTS_VALUE && LastPts >= MarginPts)\n            break;\n    }\n    CodecContext->skip_frame = Guard.Prev;\n    if (LastPts == AV_NOPTS_VALUE || LastPts > PrevTargetPts)\n        return false;\n    while (LastPts < PrevTargetPts && DecodeSuccess) {\n        DecodeSuccess = DecodeNextFrame(true);\n        if (!DecodeSuccess || !HWFrame)\n            return false;\n        LastPts = HWFrame->pts;\n        if (LastPts == AV_NOPTS_VALUE || LastPts > PrevTargetPts)\n            return false;\n    }\n    if (LastPts != PrevTargetPts)\n        return false;\n    CurrentFrame = TargetFrame;\n    return true;\n}",
        "D3D11VA non-reference frame skip",
    );
    patch_once(
        text,
        "    for (int64_t i = N - PreRoll; i >= 100; i--) {",
        "    for (int64_t i = N - PreRoll; i >= (bs_shim_hooks::D3D11Device() ? 0 : 100); i--) {",
        "D3D11VA seek threshold in GetSeekFrame",
    );
    patch_once(
        text,
        "    if (!Decoder->Seek(TrackIndex.Frames[SeekFrame].PTS)) {\n        BSDebugPrint(\"Unseekable file\", N);\n        SetLinearMode();\n        return GetFrameLinearInternal(N);",
        "    if (!Decoder->Seek(TrackIndex.Frames[SeekFrame].PTS)) {\n        BSDebugPrint(\"Unseekable file\", N);\n        if (SeekFrame == 0 && bs_shim_hooks::D3D11Device()) {\n            Decoder.reset();\n            return GetFrameLinearInternal(N, -1, Depth, true);\n        }\n        SetLinearMode();\n        return GetFrameLinearInternal(N);",
        "D3D11VA frame-0 seek fallback without LinearMode",
    );
    patch_once(
        text,
        "            int64_t SeekFrameNext = GetSeekFrame(SeekFrame - 100);\n            BSDebugPrint(\"Retrying seeking with\", N, SeekFrameNext);\n            if (SeekFrameNext < 100) { // #2 again",
        "            int64_t SeekFrameNext = GetSeekFrame(SeekFrame - (bs_shim_hooks::D3D11Device() ? 1 : 100));\n            BSDebugPrint(\"Retrying seeking with\", N, SeekFrameNext);\n            if (SeekFrameNext < (bs_shim_hooks::D3D11Device() ? 0 : 100)) { // #2 again",
        "D3D11VA retry seek step in SeekAndDecode",
    );
    patch_once(
        text,
        "    if (SeekFrame < 100)\n        return GetFrameLinearInternal(N);\n\n    // # 1 A suitable linear decoder exists and seeking is out of the question\n    for (int i = 0; i < MaxUsedVideoDecoders; i++) {\n        if (Decoders[i] && Decoders[i]->GetFrameNumber() <= N && Decoders[i]->GetFrameNumber() >= SeekFrame)\n            return GetFrameLinearInternal(N);\n    }",
        "    if (SeekFrame < (bs_shim_hooks::D3D11Device() ? 0 : 100))\n        return GetFrameLinearInternal(N);\n\n    // # 1 A suitable linear decoder exists and seeking is out of the question\n    bool HasEmptySlot = false;\n    for (int i = 0; i < MaxUsedVideoDecoders; i++) {\n        if (!Decoders[i])\n            HasEmptySlot = true;\n        else if (Decoders[i]->GetFrameNumber() <= N && Decoders[i]->GetFrameNumber() >= SeekFrame)\n            return GetFrameLinearInternal(N);\n    }\n    if (SeekFrame == 0 && HasEmptySlot)\n        return GetFrameLinearInternal(N);",
        "D3D11VA seek threshold in GetFrameInternal",
    );
    patch_once(
        text,
        "                        int64_t SeekFrameNext = GetSeekFrame(SeekFrame - 100);\n                        BSDebugPrint(\"Retrying seeking with\", N, SeekFrameNext);\n                        if (SeekFrameNext < 100) { // #2 again",
        "                        int64_t SeekFrameNext = GetSeekFrame(SeekFrame - (bs_shim_hooks::D3D11Device() ? 1 : 100));\n                        BSDebugPrint(\"Retrying seeking with\", N, SeekFrameNext);\n                        if (SeekFrameNext < (bs_shim_hooks::D3D11Device() ? 0 : 100)) { // #2 again",
        "D3D11VA retry seek step in GetFrameLinearInternal",
    );
    patch_once(
        text,
        "    if (!F)\n        F.reset(Linear ? GetFrameLinearInternal(N) : GetFrameInternal(N));",
        r#"    if (!F) {
        F.reset(Linear ? GetFrameLinearInternal(N) : GetFrameInternal(N));
    } else if (bs_shim_hooks::D3D11Device() &&
               (!F->GetAVFrame()->data[0] ||
                (!bs_shim_hooks::IsSequentialDisplayFrame(N) &&
                 !(TrackIndex.Frames[N].PTS != AV_NOPTS_VALUE &&
                   F->GetAVFrame()->pts == TrackIndex.Frames[N].PTS &&
                   (bs_shim_hooks::IsAllPtsNonDecreasing()
                        ? ((N == 0 || TrackIndex.Frames[N - 1].PTS < TrackIndex.Frames[N].PTS) &&
                           (N + 1 == static_cast<int64_t>(TrackIndex.Frames.size()) ||
                            TrackIndex.Frames[N].PTS < TrackIndex.Frames[N + 1].PTS))
                        : bs_shim_hooks::IsUniqueAnchorPts(TrackIndex.Frames[N].PTS))) &&
                 TrackIndex.Frames[N].Hash != HashDecodedFrame(nullptr, F->GetAVFrame())))) {
        throw BestSourceHWDecoderException("D3D11VA cached frame does not match the software index");
    }"#,
        "D3D11VA verify cached seek targets",
    );
    patch_once(
        text,
        "    const bool SeekedDecoder = Decoder && Decoder->HasSeeked();",
        r"    const bool SeekedDecoder = Decoder && Decoder->HasSeeked();
    // Skip hashing only when continuing a positioned decoder at the very next
    // frame in the full software index. Ambiguous timestamps still need hashes.
    const bool SequentialDisplay = bs_shim_hooks::IsSequentialDisplayFrame(N) &&
        SeekFrame < 0 && Decoder && Decoder->GetFrameNumber() == N && N > 0 &&
        TrackIndex.Frames[N - 1].PTS != AV_NOPTS_VALUE &&
        (bs_shim_hooks::IsAllPtsNonDecreasing()
             ? (TrackIndex.Frames[N - 1].PTS < TrackIndex.Frames[N].PTS &&
                (N + 1 == static_cast<int64_t>(TrackIndex.Frames.size()) ||
                 TrackIndex.Frames[N].PTS < TrackIndex.Frames[N + 1].PTS))
             : bs_shim_hooks::IsUniqueAnchorPts(TrackIndex.Frames[N].PTS));",
        "D3D11VA recognize exact sequential playback",
    );
    patch_once(
        text,
        "            if (!Frame || TrackIndex.Frames[FrameNumber].Hash != HashDecodedFrame(Decoder.get(), Frame)) {",
        r"            const bool MissingTargetPixels = bs_shim_hooks::D3D11Device() && Frame && FrameNumber == N && !Frame->data[0];
            const bool UniqueIndexedPts = bs_shim_hooks::D3D11Device() && Frame && !MissingTargetPixels &&
                FrameNumber >= 0 && FrameNumber < static_cast<int64_t>(TrackIndex.Frames.size()) &&
                TrackIndex.Frames[FrameNumber].PTS != AV_NOPTS_VALUE &&
                Frame->pts == TrackIndex.Frames[FrameNumber].PTS &&
                (bs_shim_hooks::IsAllPtsNonDecreasing()
                     ? ((FrameNumber == 0 || TrackIndex.Frames[FrameNumber - 1].PTS < Frame->pts) &&
                        (FrameNumber + 1 == static_cast<int64_t>(TrackIndex.Frames.size()) ||
                         Frame->pts < TrackIndex.Frames[FrameNumber + 1].PTS))
                     : bs_shim_hooks::IsUniqueAnchorPts(Frame->pts));
            if (!Frame || MissingTargetPixels || (!((SequentialDisplay && Frame->pts == TrackIndex.Frames[FrameNumber].PTS) || UniqueIndexedPts) &&
                           TrackIndex.Frames[FrameNumber].Hash != HashDecodedFrame(Decoder.get(), Frame))) {",
        "D3D11VA skip the hash on timestamp-matched sequential playback",
    );
    patch_once(
        text,
        "            for (size_t FramesIdx = 0; FramesIdx < MatchFrames.size(); FramesIdx++) {\n                int64_t FrameNumber = MatchedN + FramesIdx;\n\n                if (FrameNumber >= N - PreRoll) {\n                    if (!MatchFrames.Materialize(FramesIdx)) {\n                        MaterializeFailed = true;\n                        break;\n                    }\n                    if (FrameNumber == N)\n                        RetFrame = new BestVideoFrame(MatchFrames.GetFrame(FramesIdx));\n\n                    FrameCache.CacheFrame(FrameNumber, MatchFrames.GetFrame(FramesIdx, true));\n                }\n            }",
        "            const int64_t FirstSeekOutput = N - (bs_shim_hooks::D3D11Device() ? 0 : PreRoll);\n            for (size_t FramesIdx = 0; FramesIdx < MatchFrames.size(); FramesIdx++) {\n                int64_t FrameNumber = MatchedN + FramesIdx;\n\n                if (FrameNumber >= FirstSeekOutput) {\n                    if (!MatchFrames.Materialize(FramesIdx)) {\n                        MaterializeFailed = true;\n                        break;\n                    }\n                    AVFrame *MatchedFrame = MatchFrames.GetFrame(FramesIdx);\n                    if (FrameNumber == N) {\n                        if (bs_shim_hooks::D3D11Device() && (!MatchedFrame || !MatchedFrame->data[0]))\n                            throw BestSourceHWDecoderException(\"D3D11VA target seek frame has no pixel data\");\n                        if (MatchedFrame && (MatchedFrame->data[0] || MatchedFrame->hw_frames_ctx))\n                            RetFrame = new BestVideoFrame(MatchedFrame);\n                    }\n\n                    AVFrame *Extracted = MatchFrames.GetFrame(FramesIdx, true);\n                    if (Extracted && (Extracted->data[0] || Extracted->hw_frames_ctx)) {\n                        FrameCache.CacheFrame(FrameNumber, Extracted);\n                    } else if (Extracted) {\n                        av_frame_free(&Extracted);\n                    }\n                }\n            }",
        "D3D11VA seek cache and null target guard",
    );
}

fn patch_video_header(video_header: &Path, out_dir: &Path) {
    let mut header = std::fs::read_to_string(video_header)
        .expect("read videosource.h")
        .replace("\r\n", "\n");
    patch_once(
        &mut header,
        "    [[nodiscard]] AVFrame *GetNextFrame();\n    bool SkipFrames(int64_t Count);",
        "    [[nodiscard]] AVFrame *GetNextFrame();\n    bool SkipFrames(int64_t Count);\n    [[nodiscard]] int64_t D3D11SkipMarginFrames() const noexcept;\n    bool SkipNonRefD3D11(int64_t MarginPts, int64_t PrevTargetPts, int64_t TargetFrame);",
        "videosource D3D11 skip declarations",
    );
    std::fs::write(out_dir.join("videosource.h"), header).expect("write patched videosource.h");
}

fn patch_audio_header(audio_header: &Path, out_dir: &Path) {
    println!("cargo:rerun-if-changed={}", audio_header.display());
    let mut header = std::fs::read_to_string(audio_header).expect("read audiosource.h");
    patch_once(
        &mut header,
        "    bool SkipFrames(int64_t Count);",
        "    int LastErrorCodeValue = 0;\n    bool LastPacketCorrupt = false;\n    int LastErrorCode() const noexcept { return LastErrorCodeValue; }\n    void ClearLastErrorCode() noexcept { LastErrorCodeValue = 0; }\n    int GetSeekPreroll() const;\n    int GetCodecBitsPerSample() const;\n    bool SkipFrames(int64_t Count);",
        "audiosource seek preroll",
    );
    patch_once(
        &mut header,
        "bool Seek(int64_t PTS);",
        "bool Seek(int64_t PTS, bool UseVideoAnchors = false);",
        "audiosource streaming seek",
    );
    std::fs::write(out_dir.join("audiosource.h"), header).expect("write patched audiosource.h");
}

fn patch_audiosource(src_path: &Path, out_dir: &Path) -> PathBuf {
    let mut text = std::fs::read_to_string(src_path)
        .expect("read audiosource.cpp")
        .replace("\r\n", "\n");

    patch_once(
        &mut text,
        "#include \"version.h\"",
        "#include \"version.h\"\n\nstruct AVFormatContext;\n\nnamespace bs_shim_hooks {\nbool ShouldAbortOnCacheMiss() noexcept;\nbool ShouldRetryReadPacket(const AVFormatContext *format, int rc, int64_t prev_pos, int &read_errors) noexcept;\nbool IsTruncatedContainerAtEof(AVFormatContext *format, int track, int64_t current_sample, int sample_rate, bool seeked, bool last_packet_corrupt) noexcept;\n}",
        "audiosource hooks decl",
    );
    patch_once(
        &mut text,
        "    if (CacheMode == bcmDisable || !ReadAudioTrackIndex(IsAbsolutePathCacheMode(CacheMode), CachePath)) {",
        "    if (CacheMode == bcmDisable || !ReadAudioTrackIndex(IsAbsolutePathCacheMode(CacheMode), CachePath)) {\n        if (bs_shim_hooks::ShouldAbortOnCacheMiss())\n            throw BestSourceException(\"cached audio index unavailable or invalid\");",
        "audiosource cache-only guard",
    );
    patch_once(
        &mut text,
        "        int DictSize = ReadInt(F);\n        if (DictSize > 0xFF)\n            return false;",
        "        int DictSize = ReadInt(F);\n        if (DictSize < 0 || DictSize > 0xFF)\n            return false;",
        "audiosource dict size check",
    );
    patch_mpegts_resync(&mut text, "audiosource mpegts resync_size");
    patch_read_packet(
        &mut text,
        "LWAudioDecoder",
        true,
        "audiosource ReadPacket retry",
    );
    patch_stream_probe(&mut text, "#include \"version.h\"");
    patch_once(
        &mut text,
        "int ProbeStreamInfo(AVFormatContext *format);",
        "int ProbeAudioStreamInfo(AVFormatContext *format, int track);",
        "audiosource fast probe declaration",
    );
    patch_once(
        &mut text,
        "bs_shim_hooks::ProbeStreamInfo(FormatContext)",
        "bs_shim_hooks::ProbeAudioStreamInfo(FormatContext, TrackNumber)",
        "audiosource fast probe call",
    );
    patch_once(
        &mut text,
        "bool LWAudioDecoder::Seek(int64_t PTS)",
        "bool LWAudioDecoder::Seek(int64_t PTS, bool UseVideoAnchors)",
        "audiosource streaming seek implementation",
    );
    patch_once(
        &mut text,
        "#include <libavutil/opt.h>",
        "#include <libavutil/opt.h>\n#include <libavutil/error.h>",
        "audiosource include error.h",
    );
    patch_once(
        &mut text,
        "    if (Progress)\n        Progress(AudioTrack, INT64_MAX, INT64_MAX);\n\n    return !TrackIndex.Frames.empty();",
        "    if (Decoder->LastErrorCode() != 0) {\n        char ErrBuf[AV_ERROR_MAX_STRING_SIZE]{};\n        av_strerror(Decoder->LastErrorCode(), ErrBuf, sizeof(ErrBuf));\n        throw BestSourceException(\n            ErrBuf[0] ? std::string(\"Audio indexing failed: \") + ErrBuf\n                      : std::string(\"Audio indexing failed\"));\n    }\n\n    if (Progress)\n        Progress(AudioTrack, INT64_MAX, INT64_MAX);\n\n    return !TrackIndex.Frames.empty();",
        "audiosource IndexTrack propagate decoder errors",
    );
    patch_once(
        &mut text,
        "    while (true) {\n        int Ret = avcodec_receive_frame(CodecContext, DecodeFrame);\n        if (Ret == 0) {\n            return true;\n        } else if (Ret == AVERROR(EAGAIN) || Ret == AVERROR_INPUT_CHANGED) { // AVERROR_INPUT_CHANGED is only used for two things inside FFmpeg and the other one can't happen, therefore we don't need to care about whether or not variable format is allowed\n            if (ReadPacket()) {\n                avcodec_send_packet(CodecContext, Packet);\n                av_packet_unref(Packet);\n            } else {\n                avcodec_send_packet(CodecContext, nullptr);\n            }\n        } else {\n            break; // Probably EOF or some unrecoverable error so stop here\n        }\n    }",
        "    LastErrorCodeValue = 0;\n    bool SentEof = false;\n    int ConsecutiveErrors = 0;\n    while (true) {\n        int Ret = avcodec_receive_frame(CodecContext, DecodeFrame);\n        if (Ret == 0) {\n            return true;\n        } else if (Ret == AVERROR(EAGAIN) || Ret == AVERROR_INPUT_CHANGED) {\n            ConsecutiveErrors = 0;\n            if (!SentEof && ReadPacket()) {\n                const int SendRet = avcodec_send_packet(CodecContext, Packet);\n                av_packet_unref(Packet);\n                if (SendRet == AVERROR(ENOMEM) || SendRet == AVERROR(EINVAL) || (!Seeked && SendRet < 0 && LastPacketCorrupt)) {\n                    LastErrorCodeValue = SendRet;\n                    break;\n                }\n            } else if (!SentEof) {\n                if (LastErrorCodeValue != 0)\n                    break;\n                SentEof = true;\n                const int SendRet = avcodec_send_packet(CodecContext, nullptr);\n                if (SendRet == AVERROR(ENOMEM) || SendRet == AVERROR(EINVAL)) {\n                    LastErrorCodeValue = SendRet;\n                    break;\n                }\n            } else {\n                break;\n            }\n        } else if (Ret == AVERROR_EOF) {\n            break;\n        } else if (Ret == AVERROR(ENOMEM) || Ret == AVERROR(EINVAL)) {\n            LastErrorCodeValue = Ret;\n            break;\n        } else if (++ConsecutiveErrors > 64) {\n            LastErrorCodeValue = Ret;\n            break;\n        }\n    }",
        "audiosource DecodeNextFrame tolerate transient decode errors",
    );
    patch_once(
        &mut text,
        "    DecodeSuccess = (av_seek_frame(FormatContext, TrackNumber, PTS, AVSEEK_FLAG_BACKWARD) >= 0);",
        r#"    LastErrorCodeValue = 0;
    LastPacketCorrupt = false;
    if (UseVideoAnchors && FormatContext->iformat && FormatContext->iformat->name && !strcmp(FormatContext->iformat->name, "matroska,webm")) {
        for (unsigned i = 0; i < FormatContext->nb_streams; ++i) {
            const AVStream *Video = FormatContext->streams[i];
            if (Video->codecpar->codec_type == AVMEDIA_TYPE_VIDEO && !(Video->disposition & AV_DISPOSITION_ATTACHED_PIC)) {
                const int64_t VideoPTS = av_rescale_q(PTS, FormatContext->streams[TrackNumber]->time_base, Video->time_base);
                if (av_seek_frame(FormatContext, i, VideoPTS, AVSEEK_FLAG_BACKWARD) >= 0) {
                    DecodeSuccess = true;
                    return true;
                }
                break;
            }
        }
    }
    DecodeSuccess = (av_seek_frame(FormatContext, TrackNumber, PTS, AVSEEK_FLAG_BACKWARD) >= 0);"#,
        "audiosource consult Matroska video cues",
    );

    // FFmpeg 9.1 (lavc 63.23.102): decoders such as AAC may raise AVCodecContext.seek_preroll
    // beyond codecpar->seek_preroll.
    text.push_str("\nint LWAudioDecoder::GetSeekPreroll() const {\n    const int StreamPreroll = FormatContext->streams[TrackNumber]->codecpar->seek_preroll;\n    const int CodecPreroll = CodecContext ? CodecContext->seek_preroll : 0;\n    return StreamPreroll > CodecPreroll ? StreamPreroll : CodecPreroll;\n}\n\nint LWAudioDecoder::GetCodecBitsPerSample() const {\n    if (!FormatContext || TrackNumber < 0 || TrackNumber >= static_cast<int>(FormatContext->nb_streams))\n        return 0;\n    const AVCodecParameters *Par = FormatContext->streams[TrackNumber]->codecpar;\n    const int Raw = (CodecContext && CodecContext->bits_per_raw_sample > 0)\n        ? CodecContext->bits_per_raw_sample\n        : (Par ? Par->bits_per_raw_sample : 0);\n    if (Raw > 0)\n        return Raw;\n    return (Par && Par->bits_per_coded_sample > 0) ? Par->bits_per_coded_sample : 0;\n}\n");
    let out = out_dir.join("audiosource.cpp");
    std::fs::write(&out, text).expect("write patched audiosource.cpp");
    out
}
