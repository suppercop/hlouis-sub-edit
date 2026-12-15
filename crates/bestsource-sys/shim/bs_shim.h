/* Minimal C ABI over BestSource (C++). Part of hlouis-sub-edit, BSD-3-Clause.
 *
 * Every function that can fail returns BS_OK, BS_ERR or BS_CANCELLED and writes a NUL-terminated
 * message into `err` (when non-null) on failure. No C++ exception ever crosses this boundary.
 * Handles are not thread-safe: use one handle from one thread at a time. */
#ifndef HLOUIS_BS_SHIM_H
#define HLOUIS_BS_SHIM_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define BS_OK 0
#define BS_ERR (-1)
#define BS_CANCELLED (-2)

/* Cache modes, identical to BestSource's BestCacheMode. */
#define BS_CACHE_DISABLE 0
#define BS_CACHE_AUTO_SUBTREE 1
#define BS_CACHE_ALWAYS_SUBTREE 2
#define BS_CACHE_AUTO_ABSOLUTE 3
#define BS_CACHE_ALWAYS_ABSOLUTE 4

/* Indexing progress; return non-zero to cancel. `total` is the file size in bytes. */
typedef int (*bs_progress_cb)(void *user, int track, int64_t current, int64_t total);
/* Polled while seeking/decoding; return non-zero to abandon the request. */
typedef int (*bs_cancel_cb)(void *user);
/* Receives a tightly-packed 4x4 downscaled Y8 luma plane for each sequentially indexed frame;
   return non-zero to detach the scene tap without cancelling indexing. */
typedef int (*bs_scene_frame_cb)(void *user, uint32_t frame_index, const uint8_t *y_downscaled,
                                 int width, int height);

typedef struct bs_video bs_video;
typedef struct bs_audio bs_audio;
typedef struct bs_partial_index bs_partial_index;

bs_partial_index *bs_partial_index_create(void);
void bs_partial_index_free(bs_partial_index *p);
int64_t bs_partial_index_len(const bs_partial_index *p);
int bs_partial_index_is_exact_at(const bs_partial_index *p, int64_t n);
int64_t bs_partial_index_next_keyframe(const bs_partial_index *p, int64_t current);
int64_t bs_partial_index_prev_keyframe(const bs_partial_index *p, int64_t current);

typedef struct bs_video_props {
    int track;
    int width;
    int height;
    int64_t num_frames;
    int fps_num;
    int fps_den;
    int time_base_num;
    int time_base_den;
    int64_t duration;   /* in time base units */
    double start_time;  /* seconds */
    int pix_fmt;        /* AVPixelFormat of the default format set */
    int color_family;   /* 0 unknown, 1 gray, 2 RGB, 3 YUV */
    int bits;
    int sub_sampling_w;
    int sub_sampling_h;
    int sar_num;        /* sample aspect ratio, 0/0 when unknown */
    int sar_den;
    int interlaced_frame;
    int top_field_first;
    int colorspace;     /* AVCOL_SPC_* (15 = AVCOL_SPC_IPT_C2) */
    int primaries;      /* AVCOL_PRI_* */
    int transfer;       /* AVCOL_TRC_* */
    uint32_t max_cll;
    uint32_t max_fall;
    double mastering_max_nits;
    int rotation_deg;   /* clockwise normalized to 0, 90, 180, 270 */
    int color_range;   /* AVCOL_RANGE_* before output conversion */
    int64_t pts_origin; /* positive container start origin in time base ticks (0 when <= 0) */
} bs_video_props;

typedef struct bs_frame_props {
    int interlaced_frame;
    int top_field_first;
    int colorspace;
    int primaries;
    int transfer;
    uint32_t max_cll;
    uint32_t max_fall;
    double mastering_max_nits;
    int rotation_deg;
    int color_range;   /* AVCOL_RANGE_* before output conversion */
} bs_frame_props;

typedef struct bs_audio_props {
    int track;
    int sample_rate;
    int channels;
    int bits_per_sample;
    int bytes_per_sample;
    int is_float;
    int64_t num_samples;
    int64_t num_frames;
    double start_time; /* seconds */
    uint64_t channel_layout;
    int has_downmix_info;
    double center_mix_level;
    double surround_mix_level;
    double lfe_mix_level;
} bs_audio_props;

int bs_version(void);
void bs_set_ffmpeg_log_level(int level);

typedef struct bs_audio_track_info {
    int stream_index;
    int channels;
    int sample_rate;
    int is_default;
    char codec[32];
    char language[16];
    char title[128];
} bs_audio_track_info;

typedef struct bs_video_track_info {
    int stream_index;
    int width;
    int height;
    int is_default;
    int is_forced;
    int rotation_deg; /* clockwise normalized to 0, 90, 180, 270 */
    char codec[32];
    char language[16];
    char title[128];
} bs_video_track_info;

/* Tracks in the file: returns the count (>= 0) or BS_ERR. `media_types` (AVMediaType per track)
   is filled up to `cap` entries when non-null. */
int bs_track_list(const char *path_utf8, int *media_types, int cap, char *err, size_t err_len);
int bs_audio_track_list(const char *path_utf8, bs_audio_track_info *out, int cap, char *err, size_t err_len);
int bs_video_track_list(const char *path_utf8, bs_video_track_info *out, int cap, char *err, size_t err_len);

/* track < 0 means "the n-th video track" (-1 = first). cache_path may be NULL or "" for the
   default per-user cache. threads <= 0 means automatic. */
int bs_video_open(const char *path_utf8, int track, int threads, int cache_mode,
                  const char *cache_path_utf8, bs_progress_cb progress, void *progress_user,
                  bs_video **out, char *err, size_t err_len);
int bs_video_open_with_partial(const char *path_utf8, int track, int threads, int cache_mode,
                               const char *cache_path_utf8, bs_partial_index *partial,
                               bs_progress_cb progress, void *progress_user, bs_video **out,
                               char *err, size_t err_len);
int bs_video_open_with_partial_and_scene(const char *path_utf8, int track, int threads, int cache_mode,
                                         const char *cache_path_utf8, bs_partial_index *partial,
                                         bs_progress_cb progress, void *progress_user,
                                         bs_scene_frame_cb scene_cb, void *scene_user,
                                         bs_video **out, char *err, size_t err_len);
/* Opens only if a valid cached index exists (fails immediately without indexing otherwise). */
int bs_video_open_cached(const char *path_utf8, int track, int threads, int cache_mode,
                         const char *cache_path_utf8, bs_video **out, char *err, size_t err_len);
void bs_video_close(bs_video *v);
void bs_video_set_cancel(bs_video *v, bs_cancel_cb cb, void *user);
void bs_video_set_limits(bs_video *v, size_t max_cache_bytes, int max_decoders);
void bs_video_get_props(const bs_video *v, bs_video_props *out);
void bs_video_get_frame_props(const bs_video *v, bs_frame_props *out);
/* Fills `count` frames starting at 0: pts in time base units, keyframe flag 0/1. */
int bs_video_frame_table(const bs_video *v, int64_t *pts, uint8_t *keyframe, int64_t count);
/* Decodes frame n and converts it to tightly or `stride`-packed RGBA8 of width x height. */
typedef struct bs_display_frame {
    const uint8_t *planes[2];
    int strides[2];
    int width, height, depth, matrix, full_range, primaries, transfer;
    int coefficients[4];
    uint64_t lookahead_budget;
    int interlaced_frame;
    int top_field_first;
    int colorspace;
    uint32_t max_cll;
    uint32_t max_fall;
    double mastering_max_nits;
    int rotation_deg;
} bs_display_frame;

/* Pre-warms the shared D3D11VA hardware device on any thread (idempotent). */
void bs_d3d11_prewarm(void);

typedef struct bs_retained_display_frame bs_retained_display_frame;

/* Plane pointers are valid until the next video decode call or close. */
int bs_video_get_frame_d3d11(bs_video *v, int64_t n, int playback, bs_display_frame *out, char *err, size_t err_len);
/* Same as `bs_video_get_frame_d3d11`, but also retains the underlying refcounted frame buffers
   so callers can upload/reuse planes directly without an intermediate AVFrame -> Vec<u8> copy. */
int bs_video_get_frame_d3d11_retained(bs_video *v, int64_t n, int playback, bs_display_frame *out,
                                      bs_retained_display_frame **retained_out, char *err, size_t err_len);
void bs_retained_display_frame_free(bs_retained_display_frame *f);

int bs_video_get_frame_rgba(bs_video *v, int64_t n, uint8_t *dst, ptrdiff_t stride, int width,
                            int height, int64_t *pts_out, char *err, size_t err_len);
int bs_video_get_frame_rgba_opt(bs_video *v, int64_t n, uint8_t *dst, ptrdiff_t stride, int width,
                                int height, int tone_map_hdr, int64_t *pts_out, char *err, size_t err_len);
/* Decodes frame n as planar data in its native format (1 byte per sample for <= 8 bits,
   2 for <= 16, 4 for <= 32, 8 for <= 64). Plane 0 is luma/G, 1 and 2 chroma/B,R.
   For gray, planes 1 and 2 are ignored. */
int bs_video_get_frame_planar(bs_video *v, int64_t n, uint8_t *const dst[3],
                              const ptrdiff_t stride[3], char *err, size_t err_len);

int bs_audio_open(const char *path_utf8, int track, int threads, int cache_mode,
                  const char *cache_path_utf8, bs_progress_cb progress, void *progress_user,
                  bs_audio **out, char *err, size_t err_len);
int bs_audio_open_cached(const char *path_utf8, int track, int threads, int cache_mode,
                         const char *cache_path_utf8, bs_audio **out, char *err, size_t err_len);
void bs_audio_close(bs_audio *a);
void bs_audio_set_cancel(bs_audio *a, bs_cancel_cb cb, void *user);
void bs_audio_get_props(const bs_audio *a, bs_audio_props *out);
/* Interleaved samples [start, start + count) in the native sample format. Out-of-range parts
   are filled with silence. `dst` must hold count * channels * bytes_per_sample bytes. */
int bs_audio_get_packed(bs_audio *a, uint8_t *dst, int64_t start, int64_t count, char *err,
                        size_t err_len);

/* ---- Quick (index-free) video: plain libavformat/libavcodec through BestSource's decoder ----
   For an instant first frame while the real index is built. Frame numbers are derived from
   timestamps assuming constant frame rate, so seeks are approximate (to the nearest frame at or
   after the computed time). */
typedef struct bs_quick bs_quick;

typedef struct bs_quick_props {
    int track;
    int width;
    int height;
    int64_t num_frames_estimate; /* -1 when unknown */
    int fps_num;
    int fps_den;
    int time_base_num;
    int time_base_den;
    int64_t first_pts; /* time base units */
    int64_t duration;  /* time base units, 0 when unknown */
    int sar_num;       /* sample aspect ratio, 0/0 when unknown */
    int sar_den;
    int interlaced_frame;
    int top_field_first;
    int colorspace;
    int primaries;
    int transfer;
    uint32_t max_cll;
    uint32_t max_fall;
    double mastering_max_nits;
    int rotation_deg;
    int color_range;   /* AVCOL_RANGE_* before output conversion */
    int64_t pts_origin; /* positive container start origin in time base ticks (0 when <= 0) */
} bs_quick_props;

int bs_quick_open(const char *path_utf8, int track, int threads, bs_quick **out, char *err, size_t err_len);
void bs_quick_set_partial_index(bs_quick *q, bs_partial_index *partial);
void bs_quick_close(bs_quick *q);
/* An empty output means the packet target did not match a decoded frame. */
int bs_quick_get_frame_d3d11(bs_quick *q, int64_t n, bs_display_frame *out, char *err, size_t err_len);
int bs_quick_get_frame_d3d11_retained(bs_quick *q, int64_t n, bs_display_frame *out,
                                      bs_retained_display_frame **retained_out, char *err, size_t err_len);
void bs_quick_get_props(const bs_quick *q, bs_quick_props *out);
void bs_quick_get_frame_props(const bs_quick *q, bs_frame_props *out);
/* Decodes the frame displayed at frame slot n (CFR estimate) into RGBA8. Sequential n is cheap;
   anything else seeks to the previous keyframe and decodes forward. */
int bs_quick_get_frame_rgba_opt(bs_quick *q, int64_t n, uint8_t *dst, ptrdiff_t stride, int width, int height,
                                int tone_map_hdr, int64_t *pts_out, char *err, size_t err_len);

typedef int (*bs_packet_cb)(void *user, int64_t pts, int64_t dts, int64_t pos, int key);
int bs_scan_packets(const char *path, int track, bs_packet_cb cb, void *user,
                    int *time_num, int *time_den, int64_t *duration_ns, int *trusted,
                    char *err, size_t err_len);
int bs_verify_video_meta(const char *path, int track, int *width, int *height,
                         const char **codec, char *err, size_t err_len);
size_t bs_partial_index_read(const bs_partial_index *index, size_t start,
                             int64_t *pts, uint8_t *keys, size_t capacity);
int bs_partial_index_append(bs_partial_index *index, size_t start, const int64_t *pts,
                            size_t count, const int64_t *keys, size_t key_count);
int bs_partial_index_replace(bs_partial_index *index, const int64_t *pts, size_t count,
                             const int64_t *keys, size_t key_count);
int bs_partial_index_strictly_increasing(const bs_partial_index *index);
int bs_quick_last_exact(const bs_quick *q, int64_t frame);

int bs_quick_enable_keyframe_preview(bs_quick *q, char *err, size_t err_len);
typedef struct bs_stream_audio bs_stream_audio;
int bs_stream_audio_open_track(const char *path, int track, bs_stream_audio **out, bs_audio_props *props,
                               char *err, size_t err_len);
void bs_stream_audio_close(bs_stream_audio *audio);
int bs_stream_audio_seek(bs_stream_audio *audio, int64_t target, char *err, size_t err_len);
int bs_stream_audio_read(bs_stream_audio *audio, uint8_t *dst, size_t frames, size_t *written, char *err, size_t err_len);

#ifdef __cplusplus
}
#endif

#endif
