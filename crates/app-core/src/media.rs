//! Media provider traits (`VideoProvider`, `AudioProvider`, `SubtitleRenderer`, `FontProvider`)
//! and pure-Rust built-in implementations (`DummyVideoProvider`, `WavAudioProvider` via `hound`,
//! `PlainTextBoxRenderer`, `BasicFontProvider`) so `app-core` builds and runs cleanly on Linux
//! and Windows while native FFMS2/libass providers plug into the exact same traits.

use ass_core::{EventKind, ScriptFile};
use audio_peaks::PeakBucket;
use keyframes::{TimeType, Timecodes};
use std::io::Cursor;
use std::path::Path;
use ui_audio::AudioColumnProvider;
use ui_video::{RgbaFrameRef, VideoFrameSupplier};

/// Axis-aligned subtitle bounding box returned by [`SubtitleRenderer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubtitleBBox {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub line_index: usize,
}

/// Timing metadata of an opened video, reported once the source is ready (and again when a
/// frame-exact index replaces an approximate fast-open source).
#[derive(Debug, Clone)]
pub struct VideoMeta {
    pub width: u32,
    pub height: u32,
    pub frame_count: u32,
    pub timecodes: Timecodes,
    pub keyframes: Vec<u32>,
    /// Sample aspect ratio `(num, den)` of the stream (`(1, 1)` when unspecified).
    pub sar: (u32, u32),
}

/// Event produced by a background media provider; always surfaced to the user (never silent).
#[derive(Debug, Clone)]
pub enum MediaEvent {
    /// The video source is ready: attach it to the playback controller.
    VideoReady(VideoMeta),
    /// A frame-exact index replaced the fast-open source: refresh timing metadata in place.
    VideoRefined {
        meta: VideoMeta,
        position: Option<(i64, u32)>,
        verified: bool,
    },
    /// The decoded pass verified the existing timeline.
    VideoVerified,
    /// The decoded pass failed, leaving the current preview usable.
    VideoVerificationFailed(String),
    /// The decoded timeline changed the packet-derived frame numbering.
    VideoFrameNumbersChanged,
    /// Container video track list discovered during open.
    VideoTracks {
        entries: Vec<VideoTrackInfo>,
        active_stream_index: Option<i32>,
    },
    /// Container Display Matrix rotation in clockwise degrees (`0`, `90`, `180`, `270`).
    VideoDisplayRotation(i32),
    /// Decoded audio is available with this total duration.
    AudioReady { duration_ms: i64 },
    /// Container audio tracks discovered asynchronously off the UI thread.
    AudioTracks {
        entries: Vec<AudioTrackEntry>,
        active_stream_index: Option<i32>,
    },
    /// More decoded audio became available: redraw waveform/spectrum.
    AudioDataChanged { start_ms: i64, end_ms: i64 },
    /// Informational progress (indexing %, ETA, provider fallback notices, ...).
    Status(String),
    /// The exact provider switched from D3D11VA to software for this file.
    HardwareFallback(String),
    /// A failure that must be shown to the user; the provider fell back or stopped.
    Error(String),
}

/// Trait supplying decoded video frames, timecodes, and keyframes.
/// Metadata for a single selectable video stream in a container (`list_video_tracks` /
/// [`MediaEvent::VideoTracks`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoTrackInfo {
    pub stream_index: i32,
    pub label: String,
    pub codec: String,
    pub width: u32,
    pub height: u32,
    pub is_default: bool,
}

/// Optional technical metadata surfaced to `Video -> Show Video Details`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VideoTechDetails {
    pub decoder_name: &'static str,
    pub codec_name: String,
    pub pixel_format: String,
    pub actual_color_matrix: String,
    pub actual_color_range: String,
    pub color_primaries_transfer: String,
}

/// Background-thread raw unsubtitled RGBA8 frame decoder for tracking & blur sampling.
pub trait RawFrameSource: Send {
    fn width(&self) -> u32;
    fn height(&self) -> u32;
    fn frame_count(&self) -> u32;
    fn read_raw_rgba_frame(&mut self, frame: u32, out_rgba: &mut Vec<u8>) -> bool;
}

pub trait VideoProvider {
    fn width(&self) -> u32;
    fn height(&self) -> u32;
    fn frame_count(&self) -> u32;
    fn timecodes(&self) -> &Timecodes;
    /// Exact configured CFR. Native providers must override this to distinguish
    /// indexed evidence from approximate playback defaults.
    fn verified_cfr(&self) -> Option<(u64, u64)> {
        self.timecodes().cfr_rational()
    }
    fn keyframes(&self) -> &[u32];
    fn is_keyframe(&self, frame: u32) -> bool {
        self.keyframes().binary_search(&frame).is_ok()
    }
    /// Returns tightly packed RGBA8 pixels (`width * height * 4`) for `frame`.
    fn frame_rgba(&self, frame: u32) -> Option<&[u8]>;
    /// Captures an exact native source-resolution (`width × height`) RGBA8 snapshot of `frame`.
    /// When `raw == true`, returns the raw decoded video frame without subtitles.
    /// When `raw == false`, returns the decoded video frame with native full-resolution subtitles
    /// composited when handled by the provider, or `None` to fall back to `raw_frame_rgba` /
    /// `frame_rgba` + host `SubtitleRenderer`.
    fn capture_snapshot_rgba(&mut self, _frame: u32, _raw: bool) -> Option<(u32, u32, Vec<u8>)> {
        None
    }
    /// Returns raw (uncomposited) RGBA8 pixels (`width * height * 4`) for `frame` when available.
    fn raw_frame_rgba(&self, _frame: u32) -> Option<&[u8]> {
        None
    }
    /// Index of the last frame delivered by an asynchronous provider.
    fn presented_frame(&self) -> Option<u32> {
        None
    }
    /// Whether the requested frame is currently presented with an exact number.
    fn presented_frame_exact(&self, _frame: u32) -> bool {
        true
    }

    /// A preview can be at the correct timestamp but still carry old subtitles.
    /// Async providers must reject that overlay for export, not for playback.
    fn snapshot_overlay_current(&self) -> bool {
        true
    }
    /// Reports foreground interaction to the background verifier.
    fn note_activity(&mut self) {}
    /// Reports whether the transport is playing video.
    fn set_playing(&mut self, _playing: bool) {}
    /// Integer-nanosecond presentation timeline when available (stage-1 packet or stage-2 verified).
    fn time_map(&self) -> Option<&keyframes::FrameTimeMap> {
        None
    }
    /// Native texture of the composited video frame, when the provider renders on the GPU.
    fn frame_texture(&self, _frame: u32) -> Option<egui::TextureId> {
        None
    }
    /// Prepared egui image for software video preview, when available.
    fn frame_image(&self, _frame: u32) -> Option<&std::sync::Arc<egui::ColorImage>> {
        None
    }
    /// Content revision of the pixels returned by [`Self::frame_rgba`] (bump on any change).
    fn revision(&self, frame: u32) -> u64 {
        u64::from(frame) + 1
    }
    /// Hints that the UI now shows `frame` (asynchronous providers start decoding it).
    fn request_frame(&mut self, _frame: u32) {}
    /// Hints that `frame` (e.g. a neighboring line's start frame) should be decoded ahead into
    /// the provider's frame cache so switching to it is instant.
    fn prefetch_frame(&mut self, _frame: u32) {}
    /// Seeks and presents `frame` immediately before playback starts (frame-exact on keyframes).
    fn seek_and_present_frame(&mut self, frame: u32) {
        self.request_frame(frame);
    }
    /// Requests a frame selected by the playback clock and allows decoding ahead.
    fn request_playback_frame(&mut self, frame: u32) {
        self.request_frame(frame);
    }
    /// Supplies the current subtitle script (full `.ass` text) for compositing on frames.
    fn set_subtitles(&mut self, _ass_text: String) {}
    /// Supplies a current-frame `.ass` subtitle snippet with a monotonic `epoch` so stale async
    /// renders can be cancelled immediately.
    fn set_subtitles_with_epoch(&mut self, ass_text: String, _epoch: u64) {
        self.set_subtitles(ass_text);
    }
    /// Replaces only the `[Events]` section on the loaded subtitle track with a monotonic `epoch`,
    /// avoiding re-copying `[Fonts]`/`[Graphics]` or destroying the `ASS_Track` when static
    /// headers are unchanged. Returns `true` when accepted; `false` triggers full-snippet fallback.
    fn set_subtitles_events_raw_with_epoch(&mut self, _events_text: String, _epoch: u64) -> bool {
        false
    }
    /// Hands off playback subtitles to a worker. The previous full snapshot can be reused
    /// for an edit-box text amend when `reuse_snapshot` is true.
    fn set_playback_subtitles(
        &mut self,
        _script: &ass_core::ScriptFile,
        _edit: Option<(usize, &str)>,
        _reuse_snapshot: bool,
    ) -> bool {
        false
    }
    /// Supplies playback subtitles with the same monotonic epoch as paused subtitle updates.
    fn set_playback_subtitles_with_epoch(
        &mut self,
        script: &ass_core::ScriptFile,
        edit: Option<(usize, &str)>,
        reuse_snapshot: bool,
        _epoch: u64,
    ) -> bool {
        self.set_playback_subtitles(script, edit, reuse_snapshot)
    }
    /// Invalidates cached static header state so the next subtitle push reloads `[Script Info]`,
    /// `[V4+ Styles]`, `[Fonts]`, and `[Graphics]`.
    fn invalidate_static_subtitle_header(&mut self) {}
    /// Pushes only `[Events]` during playback when static headers on the renderer are unchanged.
    /// Returns `true` when accepted; `false` triggers full-script reload.
    fn set_playback_events_raw_with_epoch(&mut self, _events_raw: String, _epoch: u64) -> bool {
        false
    }
    /// Zero-clone `Arc<ScriptFile>` playback push with monotonic epoch guard.
    fn set_playback_subtitles_arc_with_epoch(
        &mut self,
        script: std::sync::Arc<ass_core::ScriptFile>,
        edit: Option<(usize, &str)>,
        reuse_snapshot: bool,
        epoch: u64,
    ) -> bool {
        self.set_playback_subtitles_with_epoch(&script, edit, reuse_snapshot, epoch)
    }
    /// Returns the latest subtitle epoch applied by this provider (0 if untracked).
    fn last_subtitle_epoch(&self) -> u64 {
        0
    }
    /// Drains background events (open progress, ready, errors) into `out`.
    fn poll(&mut self, _out: &mut Vec<MediaEvent>) {}
    /// Attaches a [`crate::scene_detection::SceneFrameConsumer`] to piggy-back on the provider's
    /// background index-verifier sequential decode pass (implemented on Windows `media`/`app-native`).
    /// Returns `true` when the verifier accepted the consumer; `false` triggers the fallback pass.
    fn attach_scene_consumer(
        &mut self,
        _consumer: Box<dyn crate::scene_detection::SceneFrameConsumer>,
    ) -> bool {
        false
    }
    /// Optional fallback frame source for low-priority background scene detection.
    fn scene_detect_source(&self) -> Option<Box<dyn crate::scene_detection::SceneFrameSource>> {
        None
    }
    /// Optional raw unsubtitled RGBA8 frame source for sign tracking and video blur sampling
    /// (works even when live preview uses GPU YUV upload).
    fn raw_frame_source(&self) -> Option<Box<dyn RawFrameSource>> {
        None
    }
    /// Optional raw unsubtitled RGBA8 frame source with cooperative cancellation wired in (`#80`).
    fn raw_frame_source_with_cancel(
        &self,
        _cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Option<Box<dyn RawFrameSource>> {
        self.raw_frame_source()
    }
    /// Optional content-addressed cache key for scene detection (overrides file hashing for synthetic videos).
    fn scene_cache_key(&self) -> Option<String> {
        None
    }

    /// Native stream SAR for synchronous provider attachment. Async opens carry
    /// the same data in `VideoMeta`.
    fn sample_aspect_ratio(&self) -> (u32, u32) {
        (1, 1)
    }

    /// Source `FFmpeg` (`AVColorSpace`, `AVColorRange`) before RGB conversion.
    /// Missing tags are never permission to change the ASS color matrix.
    fn source_color_tags(&self) -> Option<(i32, i32)> {
        None
    }

    /// Container Display Matrix rotation in clockwise degrees (`0`, `90`, `180`, `270`).
    fn display_rotation_deg(&self) -> i32 {
        0
    }

    /// Returns `true` when the host app should composite active subtitles over returned RGBA
    /// frames using its configured [`SubtitleRenderer`] (used by [`ConfiguredDummyVideoProvider`]).
    fn needs_host_subtitle_compositing(&self) -> bool {
        false
    }

    /// Composites `script` at `frame`'s timestamp onto the provider's output frame buffer using
    /// `renderer`. Providers that burn subtitles natively (`app-native` / `LibassRenderer`) can
    /// ignore this call.
    fn composite_subtitles_with(
        &mut self,
        _frame: u32,
        _script: &ScriptFile,
        _renderer: &dyn SubtitleRenderer,
    ) {
    }

    /// Samples a pixel `[r, g, b, a]` at normalized video UV `(u, v)` on the currently presented
    /// frame (used by `VideoSupplierAdapter::sample_uv_rgba` for GPU/HDR/YUV frames, `#93`).
    fn sample_current_uv_rgba(&self, _u: f32, _v: f32) -> Option<[u8; 4]> {
        None
    }

    /// Samples a 9x9 RGBA pixel neighborhood centered at normalized video UV `(u, v)` on the
    /// currently presented frame (used by `VideoSupplierAdapter::sample_uv_patch_9x9`, `#93`).
    fn sample_current_uv_patch_9x9(&self, _u: f32, _v: f32) -> Option<[[u8; 4]; 81]> {
        None
    }

    /// Samples a pixel `[r, g, b, a]` at normalized video UV `(u, v)` in `[0.0, 1.0)` on `frame`,
    /// allowing GPU-backed providers to read back without exposing full-frame CPU buffers.
    fn sample_pixel_uv_rgba(&self, frame: u32, u: f64, v: f64) -> Option<[u8; 4]> {
        if !u.is_finite() || !v.is_finite() {
            return None;
        }
        let w = usize::try_from(self.width()).ok()?;
        let h = usize::try_from(self.height()).ok()?;
        if w == 0 || h == 0 {
            return None;
        }
        #[allow(clippy::cast_possible_truncation)]
        let px = usize::try_from((u.clamp(0.0, 0.999_999) * w as f64).floor() as i64)
            .unwrap_or(w - 1)
            .min(w - 1);
        #[allow(clippy::cast_possible_truncation)]
        let py = usize::try_from((v.clamp(0.0, 0.999_999) * h as f64).floor() as i64)
            .unwrap_or(h - 1)
            .min(h - 1);
        if let Some(rgba) = self.frame_rgba(frame) {
            let off = py.checked_mul(w)?.checked_add(px)?.checked_mul(4)?;
            let slice = rgba.get(off..off + 4)?;
            return Some([slice[0], slice[1], slice[2], slice[3]]);
        }
        if let Some(img) = self.frame_image(frame) {
            let [iw, ih] = img.resolution();
            if iw > 0 && ih > 0 && img.pixels().len() == iw.saturating_mul(ih) {
                #[allow(clippy::cast_possible_truncation)]
                let ipx = usize::try_from((u.clamp(0.0, 0.999_999) * iw as f64).floor() as i64)
                    .unwrap_or(iw - 1)
                    .min(iw - 1);
                #[allow(clippy::cast_possible_truncation)]
                let ipy = usize::try_from((v.clamp(0.0, 0.999_999) * ih as f64).floor() as i64)
                    .unwrap_or(ih - 1)
                    .min(ih - 1);
                return img
                    .pixels()
                    .get(ipy * iw + ipx)
                    .map(egui::Color32::to_array);
            }
        }
        let raw = self.raw_frame_rgba(frame)?;
        let off = py.checked_mul(w)?.checked_add(px)?.checked_mul(4)?;
        let slice = raw.get(off..off + 4)?;
        Some([slice[0], slice[1], slice[2], slice[3]])
    }

    /// Configures the decoded video frame cache RAM limit (`#91`).
    fn set_frame_cache_max_mb(&mut self, _max_mb: u64) {}

    /// Updates live HDR presentation mode (`Auto` / `HdrPassthrough` / `ToneMapSdr`).
    fn set_hdr_display_mode(&mut self, _mode: settings::HdrDisplayMode) {}

    /// Updates live deinterlacing mode (`Auto` / `TopFieldFirst` / `BottomFieldFirst` / `Off`).
    fn set_deinterlace_mode(&mut self, _mode: settings::DeinterlaceMode) {}

    /// Optional stream technical metadata for `Video -> Show Video Details`.
    fn technical_details(&self) -> Option<VideoTechDetails> {
        None
    }

    /// Synchronizes an optional native Windows HDR child surface overlay with the current layout
    /// and visibility blockers (menus, modals, popups, visual tools, minimized, or `ToneMapSdr`).
    fn sync_hdr_surface(
        &mut self,
        _parent_hwnd: isize,
        _video_rect_px: Option<[i32; 4]>,
        _uv_subrect: [f32; 4],
        _rotation_flags: u8,
        _overlay_blocked: bool,
        _hdr_mode: settings::HdrDisplayMode,
    ) {
    }

    /// Notifies an attached HDR / GPU display surface that monitor color spaces or display
    /// topology changed (`WM_DISPLAYCHANGE`, `H14-08`).
    fn notify_display_change(&mut self) {}
    /// Sets or clears a manual clockwise display rotation override (`0/90/180/270`, `Opus #27`).
    fn set_manual_rotation_override(&mut self, _rotation_deg: Option<i32>) {}
    /// Clockwise rotation in degrees already baked into [`Self::capture_snapshot_rgba`] images (`Opus #27`).
    fn snapshot_applied_rotation_deg(&self) -> i32 {
        0
    }
}

/// Native-format audio stream specification for lossless WAV export.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipSourceSpec {
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: u32,
    pub bytes_per_sample: u32,
    pub is_float: bool,
    pub num_samples: u64,
}

/// Streaming raw-frame reader for lossless source-fidelity WAV export.
pub trait ClipFrameReader {
    fn spec(&self) -> ClipSourceSpec;
    /// Seeks to sample frame `start_frame` on the source timeline.
    fn seek(&mut self, start_frame: u64) -> Result<(), String>;
    /// Reads up to `frames` interleaved native sample frames into `out`, returning frames read.
    fn read_frames(&mut self, frames: usize, out: &mut Vec<u8>) -> Result<usize, String>;
}

/// Trait supplying PCM audio samples and waveform peak columns.
/// Deferred clip reader constructor sent to the WAV export worker thread (`#35`).
pub type ClipReaderFactory = Box<dyn FnOnce() -> Result<Box<dyn ClipFrameReader>, String> + Send>;
/// Deferred atomic WAV export writer invoked on a worker thread (`#35`).
pub type DirectWavClipWriter =
    Box<dyn FnOnce(&std::sync::atomic::AtomicBool) -> Result<(), String> + Send>;
/// Deferred worker-thread [`FontProvider`] constructor (`#152`).
pub type FontProviderFactory = Box<dyn FnOnce() -> Option<Box<dyn FontProvider>> + Send>;

pub trait AudioProvider {
    fn sample_rate(&self) -> u32;
    fn channels(&self) -> u16;
    fn duration_ms(&self) -> i64;
    fn read_mono_i16(&self, start_sample: usize, count: usize, out: &mut Vec<i16>);
    fn query_peaks_into(
        &self,
        start_ms: i64,
        end_ms: i64,
        width_px: usize,
        out: &mut Vec<PeakBucket>,
    );
    /// Drains background events (decode progress, ready, errors) into `out`.
    fn poll(&mut self, _out: &mut Vec<MediaEvent>) {}
    /// Starts audible playback of `[start_ms, end_ms]` (no-op for silent providers).
    fn play(&mut self, _start_ms: i64, _end_ms: i64) {}
    /// Stops audible playback.
    fn stop(&mut self) {}
    /// Updates the end timestamp (in ms) of active playback without restarting (no-op for silent providers).
    fn set_end_ms(&mut self, _end_ms: i64) {}
    /// Whether playback is waiting for the first decoded audio block.
    fn play_pending(&self) -> bool {
        false
    }
    /// Current playback position in ms while audible playback is running, else `None`.
    fn position_ms(&self) -> Option<i64> {
        None
    }
    /// Sets the output gain (`0.0 ..= 1.0`).
    fn set_volume(&mut self, _volume: f32) {}
    /// Renders STFT spectrum pixels for `[start_ms, end_ms]` (`width_px * height_px`, row-major)
    /// into `out`; returns `false` when unsupported so the caller falls back to peaks.
    fn render_spectrum_into(
        &self,
        _start_ms: i64,
        _end_ms: i64,
        _width_px: usize,
        _height_px: usize,
        _palette: &theme::Palette,
        _out: &mut Vec<egui::Color32>,
    ) -> bool {
        false
    }
    /// Optional PCM source for background viewport spectrum rendering.
    fn background_spectrum(&self) -> Option<&ui_audio::TilePcmReader> {
        None
    }
    /// Requests sparse PCM near the center of the visible spectrum.
    fn request_spectrum_audio(&self, _center_ms: i64) {}
    /// Configures STFT spectrum quality (`0 = Regular ..= 3 = Ultra`, `H00-12`).
    fn set_spectrum_quality(&mut self, _quality: u8) {}
    /// Optional thread-safe PCM reader for background GPU spectrum tile precomputation.
    fn tile_pcm_reader(&self) -> Option<ui_audio::TilePcmReader> {
        None
    }
    /// Returns `true` while background decoding is still streaming samples (if `true`,
    /// full-track VAD scans defer until decoding completes).
    fn is_decoding(&self) -> bool {
        false
    }
    /// Streaming decode fraction in `(0.0..=1.0)` while [`Self::is_decoding`] is `true`, else `None`.
    fn decoding_progress(&self) -> Option<f32> {
        None
    }
    /// Exports `[start_ms..end_ms]` directly as a lossless WAV preserving source channels,
    /// sample rate, and bit depth/format when supported (`None` delegates to clip reader / fallback).
    fn export_wav_clip(
        &self,
        _path: &Path,
        _start_ms: i64,
        _end_ms: i64,
    ) -> Option<Result<(), String>> {
        None
    }
    /// Opens a streaming native-format sample reader for lossless WAV clip export (`None` if unsupported).
    fn open_clip_reader(&self) -> Option<Result<Box<dyn ClipFrameReader>, String>> {
        None
    }
    /// Prepares a `Send` closure returning a streaming clip reader opened on the worker thread.
    fn prepare_clip_reader(&self) -> Option<ClipReaderFactory> {
        None
    }
    /// Effective container audio stream index (`>= 0` once resolved, or `-1` if default/unknown).
    fn resolved_source_track(&self) -> i32 {
        -1
    }
    /// Opens a streaming native-format clip reader bound to an external job cancellation flag (`Opus #30`).
    fn open_clip_reader_with_cancel(
        &self,
        job_cancel: &std::sync::atomic::AtomicBool,
    ) -> Option<Result<Box<dyn ClipFrameReader>, String>> {
        if job_cancel.load(std::sync::atomic::Ordering::Acquire) {
            return Some(Err("WAV export cancelled.".to_owned()));
        }
        self.open_clip_reader()
    }
    /// Prepares a worker-thread [`ClipReaderFactory`] wired to `job_cancel` (`Opus #30`).
    fn prepare_clip_reader_with_cancel(
        &self,
        _job_cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Option<ClipReaderFactory> {
        self.prepare_clip_reader()
    }
    /// Prepares a `Send` closure exporting `[start_ms..end_ms]` to `path` on a background thread
    /// (`None` falls back to `open_clip_reader` or chunked mono PCM export).
    fn prepare_wav_export(
        &self,
        _path: &Path,
        _start_ms: i64,
        _end_ms: i64,
    ) -> Option<DirectWavClipWriter> {
        None
    }
}

/// Track metadata entry surfaced to UI track-selection menus without exposing native types.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioTrackEntry {
    pub stream_index: i32,
    pub label: String,
    pub channels: u32,
    pub sample_rate: u32,
    pub codec: String,
    pub language: String,
    pub title: String,
    pub is_default: bool,
}

/// Creates native (or any other) media providers on demand; implemented by the platform layer.
pub trait MediaFactory {
    /// Applies the video cache preferences before opening a source.
    fn set_video_index_preferences(&mut self, _preindex: bool, _max_mb: u64) {}
    /// Configures the audio PCM RAM spill cache budget in MiB (`#136`).
    fn set_audio_cache_ram_mb(&mut self, _ram_mb: u32) {}
    /// Configures explicit background decoder worker thread count (`0` = automatic).
    fn set_worker_threads(&mut self, _threads: u32) {}
    /// Enables or disables D3D11VA hardware-accelerated video decoding.
    fn set_hw_accel_d3d11va(&mut self, _enabled: bool) {}
    /// Configures default STFT spectrum quality (`0 = Regular ..= 3 = Ultra`, `H00-12`).
    fn set_spectrum_quality(&mut self, _quality: u8) {}
    /// Selects the preferred video decoder backend provider (e.g. `"FFmpeg"` or `"FFMS2"`).
    fn set_video_provider(&mut self, _provider: &str) {}
    /// Selects the preferred audio decoder backend provider (e.g. `"FFmpeg"` or `"FFMS2"`).
    fn set_audio_provider(&mut self, _provider: &str) {}
    /// Starts opening `path` as a video (returns immediately; readiness arrives as events).
    fn open_video(
        &mut self,
        path: &Path,
        ctx: &egui::Context,
        ass_text: String,
    ) -> Result<Box<dyn VideoProvider>, String>;
    /// Starts decoding the audio of `path` (a video container or a pure audio file).
    fn open_audio(
        &mut self,
        path: &Path,
        ctx: &egui::Context,
    ) -> Result<Box<dyn AudioProvider>, String>;
    /// Lists audio tracks available in `path` from container headers.
    fn list_audio_tracks(&self, _path: &Path) -> Result<Vec<AudioTrackEntry>, String> {
        Ok(Vec::new())
    }
    /// Returns `true` when [`Self::list_audio_tracks`] uses a fast header-only probe (`< 2 ms`)
    /// so `open_video` can open `ChooseAudioTrack` immediately before spawning audio decode
    /// (`W18-UI-03`), even if full background track discovery also runs asynchronously.
    fn supports_fast_header_audio_probe(&self) -> bool {
        false
    }
    /// Starts decoding audio track `track` (`-1` = first/default track) of `path`.
    fn open_audio_track(
        &mut self,
        path: &Path,
        _track: i32,
        ctx: &egui::Context,
    ) -> Result<Box<dyn AudioProvider>, String> {
        self.open_audio(path, ctx)
    }
    /// Returns `true` when `open_audio` emits [`MediaEvent::AudioTracks`] asynchronously from its
    /// background worker instead of requiring synchronous [`Self::list_audio_tracks`] during open.
    fn populates_audio_tracks_async(&self) -> bool {
        false
    }

    /// Enumerates selectable video streams inside `path` (empty if single-stream or unsupported).
    ///
    /// # Errors
    /// Returns a human-readable error if the container cannot be probed.
    fn list_video_tracks(&self, _path: &Path) -> Result<Vec<VideoTrackInfo>, String> {
        Ok(Vec::new())
    }

    /// Opens a specific `stream_index` video track from `path` (defaults to `open_video` if the
    /// factory does not override track selection).
    ///
    /// # Errors
    /// Returns a human-readable error if opening the selected track fails.
    fn open_video_track(
        &mut self,
        path: &Path,
        _track: i32,
        ctx: &egui::Context,
        ass_text: String,
    ) -> Result<Box<dyn VideoProvider>, String> {
        self.open_video(path, ctx, ass_text)
    }

    /// Returns `true` when `open_video` emits [`MediaEvent::VideoTracks`] asynchronously.
    fn populates_video_tracks_async(&self) -> bool {
        false
    }
}

/// What a native file dialog should pick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickKind {
    Subtitles,
    Video,
    Audio,
    Mkv,
}

/// Native file dialogs (implemented with `rfd` by the platform layer).
pub trait FileDialogs {
    fn pick_file(&mut self, kind: PickKind) -> Option<std::path::PathBuf>;
    fn pick_save(&mut self, suggested_name: &str) -> Option<std::path::PathBuf>;
    /// Picks a destination directory (e.g. for Fonts Collector).
    fn pick_folder(&mut self) -> Option<std::path::PathBuf> {
        None
    }
    /// Picks a save destination with a custom dialog title and `(label, extensions)` filter list.
    fn pick_save_filtered(
        &mut self,
        _title: &str,
        suggested_name: &str,
        _filters: &[(&str, &[&str])],
    ) -> Option<std::path::PathBuf> {
        self.pick_save(suggested_name)
    }
    /// Picks a filename for a Fonts Collector ZIP. A chosen path is only a naming request:
    /// the collector keeps existing archives and writes a numbered sibling on collision.
    fn pick_fonts_zip_destination(
        &mut self,
        title: &str,
        suggested_name: &str,
        filter_label: &str,
    ) -> Result<Option<std::path::PathBuf>, String> {
        Ok(self.pick_save_filtered(title, suggested_name, &[(filter_label, &["zip"])]))
    }
    /// Picks a save destination starting inside an optional initial directory `dir`.
    fn pick_save_in_dir(
        &mut self,
        title: &str,
        _dir: Option<&Path>,
        suggested_name: &str,
        filters: &[(&str, &[&str])],
    ) -> Option<std::path::PathBuf> {
        self.pick_save_filtered(title, suggested_name, filters)
    }
    /// Picks a file to open with a localized title (falls back to `pick_file`).
    fn pick_file_localized(&mut self, kind: PickKind, _title: &str) -> Option<std::path::PathBuf> {
        self.pick_file(kind)
    }
    /// Picks a file to open with a localized title and `(label, extensions)` filters.
    fn pick_file_with_filters(
        &mut self,
        kind: PickKind,
        title: &str,
        _filters: &[(&str, &[&str])],
    ) -> Option<std::path::PathBuf> {
        self.pick_file_localized(kind, title)
    }
    /// Picks a folder with a localized title (falls back to `pick_folder`).
    fn pick_folder_localized(&mut self, _title: &str) -> Option<std::path::PathBuf> {
        self.pick_folder()
    }
}

/// Trait compositing subtitles over an RGBA8 video frame at `time_ms`.
pub trait SubtitleRenderer {
    fn render_over_frame(
        &self,
        script: &ScriptFile,
        time_ms: i64,
        width: u32,
        height: u32,
        frame_rgba: &mut [u8],
    ) -> Vec<SubtitleBBox>;

    /// Composites subtitles over `frame_rgba`, returning any renderer error instead of
    /// discarding it (`Opus #21`).
    fn try_render_over_frame(
        &self,
        script: &ScriptFile,
        time_ms: i64,
        width: u32,
        height: u32,
        frame_rgba: &mut [u8],
    ) -> Result<Vec<SubtitleBBox>, String> {
        Ok(self.render_over_frame(script, time_ms, width, height, frame_rgba))
    }
}

/// Trait querying installed font families, glyph coverage, and backing font files.
pub trait FontProvider {
    fn has_font(&self, family: &str) -> bool;
    /// Queries exact-style font availability `(family, weight, italic)` (`#152`).
    fn has_font_styled(&self, family: &str, _weight: u16, _italic: bool) -> bool {
        self.has_font(family)
    }
    /// Optional factory constructing a fresh worker-thread [`FontProvider`] so heavy system font
    /// enumeration (such as DirectWrite) never runs on the UI thread (`#152`).
    fn worker_factory(&self) -> Option<FontProviderFactory> {
        None
    }
    fn available_fonts(&self) -> Vec<String>;
    /// Clears any cached font enumeration and forces a fresh live check against installed fonts.
    fn refresh_fonts(&self) {}
    /// Returns any characters from `glyphs` not covered by the face matching `(family, weight, italic)`.
    fn missing_glyphs(
        &self,
        _family: &str,
        _weight: u16,
        _italic: bool,
        _glyphs: &std::collections::BTreeSet<char>,
    ) -> Vec<char> {
        Vec::new()
    }
    /// Returns the primary on-disk font file path for `(family, weight, italic)` if known.
    fn font_file(&self, _family: &str, _weight: u16, _italic: bool) -> Option<std::path::PathBuf> {
        None
    }
    /// Like [`Self::font_file`], retaining the selected face within a font collection.
    fn font_file_with_index(
        &self,
        family: &str,
        weight: u16,
        italic: bool,
    ) -> Option<(std::path::PathBuf, u32)> {
        self.font_file(family, weight, italic).map(|path| (path, 0))
    }
}

/// Built-in procedural dummy video provider (solid slate-blue backdrop + crisp 5×7 frame counter)
/// with a small neighboring-frame prefetch cache and subtitle epoch tracking.
pub struct DummyVideoProvider {
    width: u32,
    height: u32,
    frame_count: u32,
    timecodes: Timecodes,
    keyframes: Vec<u32>,
    ring: Vec<Vec<u8>>,
    prefetch_cache: std::collections::VecDeque<(u32, usize)>,
    presented_frame: Option<u32>,
    subtitle_epoch: u64,
    last_subtitles: String,
    scene_cuts: Vec<u32>,
    custom_cache_key: Option<String>,
}

impl DummyVideoProvider {
    /// Creates a dummy video provider with pre-baked numbered frames (`ring_len` frames cached).
    #[must_use]
    pub fn new(width: u32, height: u32, frame_count: u32, ring_len: usize) -> Self {
        let Ok(tc) = Timecodes::from_cfr(24_000, 1_001) else {
            unreachable!();
        };
        let keyframes: Vec<u32> = (0..frame_count).step_by(24).collect();
        let count = ring_len.max(1);
        let mut ring = Vec::with_capacity(count);
        for f in 0..count {
            #[allow(clippy::cast_possible_truncation)]
            ring.push(render_dummy_frame(width, height, f as u32));
        }
        Self {
            width,
            height,
            frame_count: frame_count.max(1),
            timecodes: tc,
            keyframes,
            ring,
            prefetch_cache: std::collections::VecDeque::with_capacity(8),
            presented_frame: None,
            subtitle_epoch: 0,
            last_subtitles: String::new(),
            scene_cuts: Vec::new(),
            custom_cache_key: None,
        }
    }

    /// Creates a dummy video provider with distinct luminance scenes at `cut_frames` for
    /// end-to-end scene detection and cache-hit testing.
    #[must_use]
    pub fn new_with_scene_cuts(
        width: u32,
        height: u32,
        frame_count: u32,
        cut_frames: &[u32],
        cache_key: Option<String>,
    ) -> Self {
        let mut cuts: Vec<u32> = cut_frames
            .iter()
            .copied()
            .filter(|&f| f > 0 && f < frame_count)
            .collect();
        cuts.sort_unstable();
        cuts.dedup();
        let mut prov = Self::new(width, height, frame_count, 8);
        prov.keyframes = vec![0];
        prov.scene_cuts = cuts;
        prov.custom_cache_key = cache_key;
        prov
    }

    /// Creates a dummy video provider with explicit timecodes (CFR or VFR) and keyframe list.
    #[must_use]
    pub fn with_timecodes(
        width: u32,
        height: u32,
        timecodes: Timecodes,
        keyframes: Vec<u32>,
    ) -> Self {
        let frame_count = timecodes
            .vfr_len()
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(120)
            .max(1);
        let mut prov = Self::new(width, height, frame_count, 4);
        prov.timecodes = timecodes;
        prov.keyframes = keyframes;
        prov
    }

    /// Replaces the provider's RGBA frames with a single solid colour (useful for align-to-video tests).
    pub fn fill_solid_rgba(&mut self, rgba: [u8; 4]) {
        for buf in &mut self.ring {
            for px in buf.as_chunks_mut::<4>().0 {
                *px = rgba;
            }
        }
    }

    /// Returns the last frame explicitly presented via [`VideoProvider::seek_and_present_frame`].
    #[must_use]
    pub const fn presented_frame(&self) -> Option<u32> {
        self.presented_frame
    }

    /// Returns whether `frame` is currently warm in the neighboring-frame prefetch cache.
    #[must_use]
    pub fn is_prefetched(&self, frame: u32) -> bool {
        self.prefetch_cache.iter().any(|(f, _)| *f == frame)
    }

    /// Returns the latest `.ass` subtitle text pushed to this provider.
    #[must_use]
    pub fn last_subtitles(&self) -> &str {
        &self.last_subtitles
    }
}

impl VideoProvider for DummyVideoProvider {
    fn source_color_tags(&self) -> Option<(i32, i32)> {
        // The synthetic provider explicitly advertises BT.709 limited.
        Some((1, 1))
    }
    fn width(&self) -> u32 {
        self.width
    }
    fn height(&self) -> u32 {
        self.height
    }
    fn frame_count(&self) -> u32 {
        self.frame_count
    }
    fn timecodes(&self) -> &Timecodes {
        &self.timecodes
    }
    fn keyframes(&self) -> &[u32] {
        &self.keyframes
    }
    fn frame_rgba(&self, frame: u32) -> Option<&[u8]> {
        if let Some(&(_, ring_idx)) = self.prefetch_cache.iter().find(|(f, _)| *f == frame) {
            return Some(self.ring[ring_idx].as_slice());
        }
        let idx = (frame as usize) % self.ring.len();
        Some(&self.ring[idx])
    }
    fn raw_frame_rgba(&self, frame: u32) -> Option<&[u8]> {
        self.frame_rgba(frame)
    }
    fn revision(&self, frame: u32) -> u64 {
        (u64::from(frame) + 1) ^ self.subtitle_epoch.rotate_left(17)
    }
    fn prefetch_frame(&mut self, frame: u32) {
        let clamped = frame.min(self.frame_count.saturating_sub(1));
        if self.prefetch_cache.iter().any(|(f, _)| *f == clamped) {
            return;
        }
        if self.prefetch_cache.len() >= 8 {
            self.prefetch_cache.pop_front();
        }
        let idx = (clamped as usize) % self.ring.len();
        self.prefetch_cache.push_back((clamped, idx));
    }
    fn seek_and_present_frame(&mut self, frame: u32) {
        let clamped = frame.min(self.frame_count.saturating_sub(1));
        self.prefetch_frame(clamped);
        self.presented_frame = Some(clamped);
    }
    fn technical_details(&self) -> Option<VideoTechDetails> {
        Some(VideoTechDetails {
            decoder_name: "Dummy Video",
            codec_name: "RGBA8".to_owned(),
            pixel_format: "rgba".to_owned(),
            actual_color_matrix: "BT.709".to_owned(),
            actual_color_range: "Limited".to_owned(),
            color_primaries_transfer: "sRGB".to_owned(),
        })
    }
    fn set_subtitles(&mut self, ass_text: String) {
        self.last_subtitles = ass_text;
        self.subtitle_epoch = self.subtitle_epoch.wrapping_add(1);
    }
    fn set_subtitles_with_epoch(&mut self, ass_text: String, epoch: u64) {
        if epoch > self.subtitle_epoch {
            self.last_subtitles = ass_text;
            self.subtitle_epoch = epoch;
        }
    }
    fn last_subtitle_epoch(&self) -> u64 {
        self.subtitle_epoch
    }
    fn scene_detect_source(&self) -> Option<Box<dyn crate::scene_detection::SceneFrameSource>> {
        Some(Box::new(DummySceneSource {
            width: self.width as usize,
            height: self.height as usize,
            frame_count: self.frame_count,
            scene_cuts: self.scene_cuts.clone(),
        }))
    }
    fn scene_cache_key(&self) -> Option<String> {
        self.custom_cache_key.clone()
    }
    fn raw_frame_source(&self) -> Option<Box<dyn RawFrameSource>> {
        Some(Box::new(DummyRawRgbaSource {
            width: self.width,
            height: self.height,
            frame_count: self.frame_count,
            ring: self.ring.clone(),
        }))
    }
}

struct DummyRawRgbaSource {
    width: u32,
    height: u32,
    frame_count: u32,
    ring: Vec<Vec<u8>>,
}

impl RawFrameSource for DummyRawRgbaSource {
    fn width(&self) -> u32 {
        self.width
    }
    fn height(&self) -> u32 {
        self.height
    }
    fn frame_count(&self) -> u32 {
        self.frame_count
    }
    fn read_raw_rgba_frame(&mut self, frame: u32, out_rgba: &mut Vec<u8>) -> bool {
        if frame >= self.frame_count || self.ring.is_empty() {
            return false;
        }
        let idx = (frame as usize) % self.ring.len();
        out_rgba.clear();
        out_rgba.extend_from_slice(&self.ring[idx]);
        true
    }
}

struct DummySceneSource {
    width: usize,
    height: usize,
    frame_count: u32,
    scene_cuts: Vec<u32>,
}

impl crate::scene_detection::SceneFrameSource for DummySceneSource {
    fn frame_count(&self) -> u32 {
        self.frame_count
    }
    fn width(&self) -> usize {
        self.width
    }
    fn height(&self) -> usize {
        self.height
    }
    fn read_luma_frame(&mut self, frame: u32, out_y8: &mut Vec<u8>) -> bool {
        const LUMA_LEVELS: [u8; 4] = [28, 224, 96, 240];
        if frame >= self.frame_count {
            return false;
        }
        let scene_idx = self.scene_cuts.partition_point(|&cut| cut <= frame);
        // Alternate strongly contrasting luma levels across scenes so WWXD detects every cut cleanly.
        let luma = LUMA_LEVELS[scene_idx % LUMA_LEVELS.len()];
        let len = self.width.saturating_mul(self.height);
        out_y8.resize(len, 0);
        out_y8.fill(luma);
        true
    }
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn fps_to_rational(fps: f64) -> (u64, u64) {
    if !fps.is_finite() || fps <= 0.0 {
        return (24_000, 1_001);
    }
    for (num, den) in [
        (24_000u64, 1_001u64),
        (30_000, 1_001),
        (60_000, 1_001),
        (120_000, 1_001),
    ] {
        if (fps - (num as f64 / den as f64)).abs() < 0.01 {
            return (num, den);
        }
    }
    let rounded = fps.round();
    if (fps - rounded).abs() < 1e-4 && rounded >= 1.0 {
        return (rounded.clamp(1.0, 1_000.0) as u64, 1);
    }
    let scaled = (fps * 1_000.0).round().clamp(1.0, 1_000_000.0) as u64;
    (scaled, 1_000)
}

/// Configurable Dummy Video provider matching Aegisub's solid / checkerboard color canvas with
/// cached host-composited ASS subtitles (`needs_host_subtitle_compositing() == true`).
pub struct ConfiguredDummyVideoProvider {
    config: ui_dialogs_extra::DummyVideoConfig,
    timecodes: Timecodes,
    keyframes: Vec<u32>,
    base_rgba: Vec<u8>,
    composited_rgba: Vec<u8>,
    presented_frame: Option<u32>,
    subtitle_epoch: u64,
    composite_epoch: u64,
    composited_key: Option<(u32, u64)>,
    last_subtitles: String,
}

impl ConfiguredDummyVideoProvider {
    /// Creates a new Dummy Video provider from `config`, clamping dimensions, FPS, and length.
    #[must_use]
    pub fn new(config: ui_dialogs_extra::DummyVideoConfig) -> Self {
        let cfg = config.clamped();
        let (num, den) = fps_to_rational(cfg.fps);
        let Ok(timecodes) =
            Timecodes::from_cfr(num, den).or_else(|_| Timecodes::from_cfr(24_000, 1_001))
        else {
            unreachable!();
        };
        let geom_cfg = video_geometry::DummyVideoConfig {
            fps: cfg.fps,
            frames: cfg.frame_count,
            width: cfg.width,
            height: cfg.height,
            red: cfg.color_rgb[0],
            green: cfg.color_rgb[1],
            blue: cfg.color_rgb[2],
            checkerboard: cfg.checkerboard,
        };
        let byte_len = geom_cfg.rgba_byte_len();
        let mut base_rgba = vec![0u8; byte_len];
        let _ = video_geometry::render_dummy_frame_rgba(&geom_cfg, 0, &mut base_rgba);
        Self {
            config: cfg,
            timecodes,
            keyframes: Vec::new(),
            base_rgba,
            composited_rgba: Vec::new(),
            presented_frame: Some(0),
            subtitle_epoch: 0,
            composite_epoch: 0,
            composited_key: None,
            last_subtitles: String::new(),
        }
    }

    /// Returns the clamped dummy configuration.
    #[must_use]
    pub const fn config(&self) -> ui_dialogs_extra::DummyVideoConfig {
        self.config
    }
}

impl VideoProvider for ConfiguredDummyVideoProvider {
    fn source_color_tags(&self) -> Option<(i32, i32)> {
        // The synthetic provider explicitly advertises BT.709 limited.
        Some((1, 1))
    }
    fn width(&self) -> u32 {
        self.config.width
    }

    fn height(&self) -> u32 {
        self.config.height
    }

    fn frame_count(&self) -> u32 {
        self.config.frame_count
    }

    fn timecodes(&self) -> &Timecodes {
        &self.timecodes
    }

    fn keyframes(&self) -> &[u32] {
        &self.keyframes
    }

    fn frame_rgba(&self, frame: u32) -> Option<&[u8]> {
        if frame >= self.config.frame_count {
            return None;
        }
        if self.composited_key == Some((frame, self.subtitle_epoch))
            && self.composited_rgba.len() == self.base_rgba.len()
        {
            Some(&self.composited_rgba)
        } else {
            Some(&self.base_rgba)
        }
    }

    fn raw_frame_rgba(&self, frame: u32) -> Option<&[u8]> {
        (frame < self.config.frame_count).then_some(self.base_rgba.as_slice())
    }

    fn presented_frame(&self) -> Option<u32> {
        self.presented_frame
    }

    fn presented_frame_exact(&self, frame: u32) -> bool {
        self.presented_frame == Some(frame)
    }

    fn technical_details(&self) -> Option<VideoTechDetails> {
        Some(VideoTechDetails {
            decoder_name: "Dummy Video",
            codec_name: "RGBA8".to_owned(),
            pixel_format: "rgba".to_owned(),
            actual_color_matrix: "BT.709".to_owned(),
            actual_color_range: "Limited".to_owned(),
            color_primaries_transfer: "sRGB".to_owned(),
        })
    }

    fn revision(&self, frame: u32) -> u64 {
        let comp = if self.composited_key == Some((frame, self.subtitle_epoch)) {
            self.composite_epoch
        } else {
            0
        };
        (u64::from(frame) + 1) ^ self.subtitle_epoch.rotate_left(17) ^ comp.rotate_left(33)
    }

    fn prefetch_frame(&mut self, frame: u32) {
        self.presented_frame = Some(frame.min(self.config.frame_count.saturating_sub(1)));
    }

    fn seek_and_present_frame(&mut self, frame: u32) {
        self.presented_frame = Some(frame.min(self.config.frame_count.saturating_sub(1)));
    }

    fn set_subtitles(&mut self, ass_text: String) {
        self.last_subtitles = ass_text;
        self.subtitle_epoch = self.subtitle_epoch.wrapping_add(1);
    }

    fn set_subtitles_with_epoch(&mut self, ass_text: String, epoch: u64) {
        self.last_subtitles = ass_text;
        self.subtitle_epoch = epoch;
    }

    fn set_playback_subtitles_with_epoch(
        &mut self,
        _script: &ass_core::ScriptFile,
        _edit: Option<(usize, &str)>,
        _reuse_snapshot: bool,
        epoch: u64,
    ) -> bool {
        self.subtitle_epoch = epoch;
        true
    }

    fn last_subtitle_epoch(&self) -> u64 {
        self.subtitle_epoch
    }

    fn needs_host_subtitle_compositing(&self) -> bool {
        true
    }

    fn raw_frame_source(&self) -> Option<Box<dyn RawFrameSource>> {
        Some(Box::new(DummyRawRgbaSource {
            width: self.config.width,
            height: self.config.height,
            frame_count: self.config.frame_count,
            ring: vec![self.base_rgba.clone()],
        }))
    }

    fn composite_subtitles_with(
        &mut self,
        frame: u32,
        script: &ScriptFile,
        renderer: &dyn SubtitleRenderer,
    ) {
        let clamped = frame.min(self.config.frame_count.saturating_sub(1));
        if self.composited_key == Some((clamped, self.subtitle_epoch))
            && self.composited_rgba.len() == self.base_rgba.len()
        {
            return;
        }
        if self.composited_rgba.len() != self.base_rgba.len() {
            self.composited_rgba.resize(self.base_rgba.len(), 0);
        }
        self.composited_rgba.copy_from_slice(&self.base_rgba);
        let time_ms = self.timecodes.frame_to_time_ms(clamped, TimeType::Exact);
        let _ = renderer.render_over_frame(
            script,
            time_ms,
            self.config.width,
            self.config.height,
            &mut self.composited_rgba,
        );
        self.composite_epoch = self.composite_epoch.wrapping_add(1);
        self.composited_key = Some((clamped, self.subtitle_epoch));
    }
}

/// Adapter exposing any [`VideoProvider`] as a [`ui_video::VideoFrameSupplier`].
pub struct VideoSupplierAdapter<'a>(pub &'a dyn VideoProvider);

impl VideoFrameSupplier for VideoSupplierAdapter<'_> {
    fn total_frames(&self) -> u32 {
        self.0.frame_count()
    }
    fn is_keyframe(&self, frame: u32) -> bool {
        self.0.is_keyframe(frame)
    }
    fn frame_revision(&self, frame: u32) -> u64 {
        self.0.revision(frame)
    }
    fn keyframes(&self) -> Option<&[u32]> {
        Some(self.0.keyframes())
    }
    fn frame_texture(&self, frame: u32) -> Option<egui::TextureId> {
        self.0.frame_texture(frame)
    }
    fn frame_image(&self, frame: u32) -> Option<&std::sync::Arc<egui::ColorImage>> {
        self.0.frame_image(frame)
    }
    fn frame_rgba(&self, frame: u32) -> Option<RgbaFrameRef<'_>> {
        let rgba = self.0.frame_rgba(frame)?;
        Some(RgbaFrameRef {
            width: self.0.width(),
            height: self.0.height(),
            rgba,
        })
    }
    fn sample_uv_rgba(&self, u: f32, v: f32) -> Option<[u8; 4]> {
        self.0.sample_current_uv_rgba(u, v)
    }
    fn sample_uv_patch_9x9(&self, u: f32, v: f32) -> Option<[[u8; 4]; 81]> {
        self.0.sample_current_uv_patch_9x9(u, v)
    }
    fn sample_pixel_uv_rgba(&self, frame: u32, u: f64, v: f64) -> Option<[u8; 4]> {
        self.0.sample_pixel_uv_rgba(frame, u, v)
    }
}

enum WavSourceSamples {
    Int16(Vec<i16>),
    Int24(Vec<i32>),
    Int32(Vec<i32>),
    Float32(Vec<f32>),
}

struct WavSourcePcm {
    channels: u16,
    sample_rate: u32,
    samples: WavSourceSamples,
}

impl WavSourcePcm {
    fn total_frames(&self) -> usize {
        let ch = usize::from(self.channels.max(1));
        match &self.samples {
            WavSourceSamples::Int16(v) => v.len() / ch,
            WavSourceSamples::Int24(v) | WavSourceSamples::Int32(v) => v.len() / ch,
            WavSourceSamples::Float32(v) => v.len() / ch,
        }
    }

    fn export_wav(&self, path: &Path, start_ms: i64, end_ms: i64) -> Result<(), String> {
        let cancel = std::sync::atomic::AtomicBool::new(false);
        self.export_wav_cancellable(path, start_ms, end_ms, &cancel)
    }

    fn export_wav_cancellable(
        &self,
        path: &Path,
        start_ms: i64,
        end_ms: i64,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<(), String> {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Err("WAV export cancelled.".to_owned());
        }
        let sr = self.sample_rate.max(1);
        let total_frames = self.total_frames();
        let dur_ms =
            i64::try_from(total_frames as u128 * 1_000 / u128::from(sr)).unwrap_or(i64::MAX);
        if total_frames == 0 || dur_ms <= 0 || start_ms >= dur_ms {
            return Err(format!(
                "audio clip start ({start_ms} ms) is outside audio duration ({dur_ms} ms)"
            ));
        }
        let clamped_start = start_ms.clamp(0, dur_ms - 1);
        let clamped_end = end_ms.clamp(clamped_start.saturating_add(1), dur_ms);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let start_frame =
            ((u128::try_from(clamped_start).unwrap_or(0) * u128::from(sr)) / 1_000) as usize;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let end_frame =
            ((u128::try_from(clamped_end).unwrap_or(0) * u128::from(sr)) / 1_000) as usize;
        let start_f = start_frame.min(total_frames.saturating_sub(1));
        let end_f = end_frame.clamp(start_f.saturating_add(1), total_frames);
        let ch = usize::from(self.channels.max(1));
        let s_idx = start_f.saturating_mul(ch);
        let e_idx = end_f.saturating_mul(ch);
        let (bits_per_sample, sample_format) = match &self.samples {
            WavSourceSamples::Int16(_) => (16, hound::SampleFormat::Int),
            WavSourceSamples::Int24(_) => (24, hound::SampleFormat::Int),
            WavSourceSamples::Int32(_) => (32, hound::SampleFormat::Int),
            WavSourceSamples::Float32(_) => (32, hound::SampleFormat::Float),
        };
        let frame_count = u64::try_from(end_f.saturating_sub(start_f)).unwrap_or(u64::MAX);
        let payload_bytes = frame_count
            .saturating_mul(u64::from(self.channels.max(1)))
            .saturating_mul(u64::from(bits_per_sample / 8));
        crate::tools_host::check_wav_payload_limit(payload_bytes)?;
        let spec = hound::WavSpec {
            channels: self.channels.max(1),
            sample_rate: sr,
            bits_per_sample,
            sample_format,
        };
        crate::tools_host::write_wav_atomic(path, spec, cancel, |writer| {
            let check_cancel = || -> Result<(), String> {
                if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                    Err("WAV export cancelled.".to_owned())
                } else {
                    Ok(())
                }
            };
            match &self.samples {
                WavSourceSamples::Int16(v) => {
                    for (i, &s) in v[s_idx..e_idx.min(v.len())].iter().enumerate() {
                        if i.trailing_zeros() >= 14 {
                            check_cancel()?;
                        }
                        writer
                            .write_sample(s)
                            .map_err(|e| format!("WAV write error: {e}"))?;
                    }
                }
                WavSourceSamples::Int24(v) | WavSourceSamples::Int32(v) => {
                    for (i, &s) in v[s_idx..e_idx.min(v.len())].iter().enumerate() {
                        if i.trailing_zeros() >= 14 {
                            check_cancel()?;
                        }
                        writer
                            .write_sample(s)
                            .map_err(|e| format!("WAV write error: {e}"))?;
                    }
                }
                WavSourceSamples::Float32(v) => {
                    for (i, &s) in v[s_idx..e_idx.min(v.len())].iter().enumerate() {
                        if i.trailing_zeros() >= 14 {
                            check_cancel()?;
                        }
                        let safe = if s.is_finite() { s } else { 0.0 };
                        writer
                            .write_sample(safe)
                            .map_err(|e| format!("WAV write error: {e}"))?;
                    }
                }
            }
            Ok(())
        })
        .map_err(|e| e.to_string())
    }
}

/// Pure-Rust WAV audio provider backed by [`hound::WavReader`].
pub struct WavAudioProvider {
    sample_rate: u32,
    channels: u16,
    mono_samples: std::sync::Arc<Vec<i16>>,
    bg_pcm_reader: Option<ui_audio::TilePcmReader>,
    source_pcm: Option<std::sync::Arc<WavSourcePcm>>,
}

fn make_mono_tile_reader(pcm: std::sync::Arc<Vec<i16>>) -> ui_audio::TilePcmReader {
    std::sync::Arc::new(move |start, count, out| {
        out.clear();
        if start >= pcm.len() || count == 0 {
            return;
        }
        let end = start.saturating_add(count).min(pcm.len());
        out.extend_from_slice(&pcm[start..end]);
    })
}

fn parse_wav_int_samples<R: std::io::Read>(
    reader: &mut hound::WavReader<R>,
    spec: hound::WavSpec,
) -> Result<(Vec<i16>, WavSourceSamples), String> {
    if spec.bits_per_sample == 0 || spec.bits_per_sample > 32 {
        return Err(format!(
            "unsupported WAV integer bit depth: {}",
            spec.bits_per_sample
        ));
    }
    let ch = spec.channels.max(1) as usize;
    let mut mono = Vec::new();
    let mut acc = 0i64;
    let mut cnt = 0usize;
    let mut push_mono = |scaled: i64| {
        acc = acc.saturating_add(scaled);
        cnt += 1;
        if cnt == ch {
            #[allow(clippy::cast_possible_truncation)]
            let avg = (acc / i64::from(spec.channels.max(1)))
                .clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16;
            mono.push(avg);
            acc = 0;
            cnt = 0;
        }
    };
    let samples = if spec.bits_per_sample <= 16 {
        let mut raw = Vec::new();
        for s in reader.samples::<i32>() {
            let v = s.map_err(|e| format!("WAV sample error: {e}"))?;
            let scaled = i64::from(v) << (16 - spec.bits_per_sample);
            #[allow(clippy::cast_possible_truncation)]
            raw.push(scaled.clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16);
            push_mono(scaled);
        }
        WavSourceSamples::Int16(raw)
    } else if spec.bits_per_sample <= 24 {
        let mut raw = Vec::new();
        for s in reader.samples::<i32>() {
            let v = s.map_err(|e| format!("WAV sample error: {e}"))?;
            raw.push(v << (24 - spec.bits_per_sample));
            push_mono(i64::from(v) >> (spec.bits_per_sample - 16));
        }
        WavSourceSamples::Int24(raw)
    } else {
        let mut raw = Vec::new();
        for s in reader.samples::<i32>() {
            let v = s.map_err(|e| format!("WAV sample error: {e}"))?;
            raw.push(v);
            push_mono(i64::from(v) >> (spec.bits_per_sample - 16));
        }
        WavSourceSamples::Int32(raw)
    };
    Ok((mono, samples))
}

impl WavAudioProvider {
    /// Loads a PCM WAV file from `path`.
    pub fn from_path(path: &Path) -> Result<Self, String> {
        let bytes = std::fs::read(path).map_err(|e| format!("failed to read WAV: {e}"))?;
        Self::from_wav_bytes(&bytes)
    }

    /// Parses a PCM WAV buffer in memory via `hound`.
    pub fn from_wav_bytes(bytes: &[u8]) -> Result<Self, String> {
        let mut reader = hound::WavReader::new(Cursor::new(bytes))
            .map_err(|e| format!("invalid WAV header: {e}"))?;
        let spec = reader.spec();
        let ch = spec.channels.max(1) as usize;
        let (mono, src_samples) = match spec.sample_format {
            hound::SampleFormat::Int => parse_wav_int_samples(&mut reader, spec)?,
            hound::SampleFormat::Float => {
                let mut mono = Vec::new();
                let mut raw = Vec::new();
                let mut acc = 0.0f32;
                let mut cnt = 0usize;
                for s in reader.samples::<f32>() {
                    let v = s.map_err(|e| format!("WAV float sample error: {e}"))?;
                    raw.push(v);
                    acc += v;
                    cnt += 1;
                    if cnt == ch {
                        #[allow(clippy::cast_possible_truncation)]
                        let avg = ((acc / ch as f32).clamp(-1.0, 1.0) * 32_767.0) as i16;
                        mono.push(avg);
                        acc = 0.0;
                        cnt = 0;
                    }
                }
                (mono, WavSourceSamples::Float32(raw))
            }
        };
        let sr = spec.sample_rate.max(1);
        let channels = spec.channels.max(1);
        let mono_arc = std::sync::Arc::new(mono);
        let bg_pcm_reader = Some(make_mono_tile_reader(std::sync::Arc::clone(&mono_arc)));
        Ok(Self {
            sample_rate: sr,
            channels,
            mono_samples: mono_arc,
            bg_pcm_reader,
            source_pcm: Some(std::sync::Arc::new(WavSourcePcm {
                channels,
                sample_rate: sr,
                samples: src_samples,
            })),
        })
    }

    /// Generates a realistic speech-like + music test signal (syllable bursts with pauses,
    /// formant harmonics, consonant transients, subtle musical backing, and a quiet noise floor)
    /// for demo/headless mode without a WAV file.
    #[must_use]
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::too_many_lines
    )]
    pub fn synthetic(duration_ms: i64, sample_rate: u32) -> Self {
        let sr = sample_rate.max(1);
        let cap_u64 = u64::from(sr).saturating_mul(30);
        let dur_u64 = u64::try_from(duration_ms.max(100)).unwrap_or(100);
        let len_u64 = dur_u64.saturating_mul(u64::from(sr)) / 1_000;
        let capped = usize::try_from(len_u64.min(cap_u64)).unwrap_or(usize::MAX);
        let mut mono = Vec::with_capacity(capped);
        let mut rng: u32 = 0x5EED_C0DE;
        let mut lp_noise: f32 = 0.0;
        let mut prev_noise: f32 = 0.0;
        let tau = std::f32::consts::TAU;
        let sr_f = sr as f32;

        // Speech-like phrase cadence: (phrase_len_s, pause_len_s) alternating with syllable modulation.
        for i in 0..capped {
            let t = i as f32 / sr_f;
            rng = rng.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let white = ((rng >> 16) as f32 / 32_768.0) - 1.0;
            lp_noise = lp_noise * 0.88 + white * 0.12;
            let hp_noise = white - prev_noise;
            prev_noise = white;

            // Quiet room-tone noise floor (~ -54 dBFS).
            let floor = lp_noise * 0.004 + white * 0.0015;

            // Phrase envelope: active speech for ~1.6 s, pause for ~0.55 s, varying per phrase.
            let phrase_cycle = t % 2.15;
            let phrase_idx = (t / 2.15) as u32;
            let phrase_env = if phrase_cycle < 1.55 {
                let attack = (phrase_cycle / 0.03).clamp(0.0, 1.0);
                let release = ((1.55 - phrase_cycle) / 0.06).clamp(0.0, 1.0);
                attack * release
            } else {
                0.0
            };

            // Syllable bursts (~4.2 syllables/sec) with sharp consonant onset transients.
            let syl_period = 0.21 + ((phrase_idx % 3) as f32) * 0.025;
            let syl_phase = (t % syl_period) / syl_period;
            let syl_idx = (t / syl_period) as u32;
            let voiced_env = if syl_phase > 0.14 && syl_phase < 0.86 {
                let a = ((syl_phase - 0.14) / 0.08).clamp(0.0, 1.0);
                let r = ((0.86 - syl_phase) / 0.14).clamp(0.0, 1.0);
                a * r
            } else {
                0.0
            };
            let consonant_env = if syl_phase < 0.12 && syl_idx.is_multiple_of(2) {
                (1.0 - syl_phase / 0.12) * 0.32
            } else {
                0.0
            };

            // Pitch contour + vowel formants (F0 ~145..205 Hz, F1 ~680 Hz, F2 ~1750 Hz, F3 ~2750 Hz).
            let f0 = 152.0 + 28.0 * (tau * 0.45 * t).sin() + ((syl_idx % 5) as f32) * 7.0;
            let f1 = 640.0 + ((syl_idx % 4) as f32) * 110.0;
            let f2 = 1_650.0 + ((syl_idx % 5) as f32) * 180.0;
            let f3 = 2_650.0 + ((syl_idx % 3) as f32) * 210.0;

            let voice = voiced_env
                * (0.42 * (tau * f0 * t).sin()
                    + 0.24 * (tau * (f0 * 2.0) * t).sin()
                    + 0.18 * (tau * f1 * t).sin()
                    + 0.11 * (tau * f2 * t).sin()
                    + 0.06 * (tau * f3 * t).sin());
            let sibilant = consonant_env * hp_noise * 0.45;
            let speech = phrase_env * (voice * 0.62 + sibilant);

            // Subtle musical backing: warm chord pad + crisp 0.5 s percussive transient.
            let beat_phase = t % 0.5;
            let kick_env = (-beat_phase * 28.0).exp();
            let kick =
                kick_env * (tau * (58.0 + 70.0 * (-beat_phase * 35.0).exp()) * t).sin() * 0.14;
            let hat_env = if (t % 0.25) < 0.025 {
                (-((t % 0.25) * 140.0)).exp()
            } else {
                0.0
            };
            let hat = hat_env * hp_noise * 0.08;
            let chord_root = if ((t / 4.0) as u32).is_multiple_of(2) {
                220.0
            } else {
                196.0
            };
            let pad = (0.045 * (tau * chord_root * t).sin()
                + 0.035 * (tau * (chord_root * 1.25) * t).sin()
                + 0.030 * (tau * (chord_root * 1.5) * t).sin())
                * (0.75 + 0.25 * (tau * 0.25 * t).sin());

            let mixed = (floor + speech + kick + hat + pad).clamp(-0.98, 0.98);
            let v = (mixed * 32_767.0) as i16;
            mono.push(v);
        }
        let mono_arc = std::sync::Arc::new(mono);
        let bg_pcm_reader = Some(make_mono_tile_reader(std::sync::Arc::clone(&mono_arc)));
        Self {
            sample_rate: sr,
            channels: 1,
            mono_samples: mono_arc,
            bg_pcm_reader,
            source_pcm: None,
        }
    }
}

impl AudioProvider for WavAudioProvider {
    fn background_spectrum(&self) -> Option<&ui_audio::TilePcmReader> {
        self.bg_pcm_reader.as_ref()
    }
    fn tile_pcm_reader(&self) -> Option<ui_audio::TilePcmReader> {
        Some(make_mono_tile_reader(std::sync::Arc::clone(
            &self.mono_samples,
        )))
    }
    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }
    fn channels(&self) -> u16 {
        self.channels
    }
    fn duration_ms(&self) -> i64 {
        let sr = i64::from(self.sample_rate.max(1));
        #[allow(clippy::cast_possible_wrap)]
        let samples = self.mono_samples.len() as i64;
        samples.saturating_mul(1_000) / sr
    }
    fn read_mono_i16(&self, start_sample: usize, count: usize, out: &mut Vec<i16>) {
        out.clear();
        if start_sample >= self.mono_samples.len() {
            return;
        }
        let end = start_sample
            .saturating_add(count)
            .min(self.mono_samples.len());
        out.extend_from_slice(&self.mono_samples[start_sample..end]);
    }
    fn export_wav_clip(
        &self,
        path: &Path,
        start_ms: i64,
        end_ms: i64,
    ) -> Option<Result<(), String>> {
        self.source_pcm
            .as_ref()
            .map(|src| src.export_wav(path, start_ms, end_ms))
    }
    fn prepare_wav_export(
        &self,
        path: &Path,
        start_ms: i64,
        end_ms: i64,
    ) -> Option<Box<dyn FnOnce(&std::sync::atomic::AtomicBool) -> Result<(), String> + Send>> {
        let src = self.source_pcm.as_ref().map(std::sync::Arc::clone)?;
        let dest = path.to_path_buf();
        Some(Box::new(move |cancel| {
            src.export_wav_cancellable(&dest, start_ms, end_ms, cancel)
        }))
    }
    fn query_peaks_into(
        &self,
        start_ms: i64,
        end_ms: i64,
        width_px: usize,
        out: &mut Vec<PeakBucket>,
    ) {
        out.clear();
        if width_px == 0 {
            return;
        }
        let n = self.mono_samples.len();
        if n == 0 {
            out.resize(
                width_px,
                PeakBucket {
                    min: 0,
                    max: 0,
                    rms: 0,
                },
            );
            return;
        }
        let sr = f64::from(self.sample_rate);
        let span_ms = end_ms.saturating_sub(start_ms).max(1) as f64;
        for col in 0..width_px {
            let t0 = start_ms as f64 + (col as f64 / width_px as f64) * span_ms;
            let t1 = start_ms as f64 + ((col + 1) as f64 / width_px as f64) * span_ms;
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let s0 = ((t0.max(0.0) * sr) / 1_000.0) as usize;
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let s1 = (((t1.max(0.0) * sr) / 1_000.0) as usize).max(s0.saturating_add(1));
            if s0 >= n {
                out.push(PeakBucket {
                    min: 0,
                    max: 0,
                    rms: 0,
                });
                continue;
            }
            let slice = &self.mono_samples[s0..s1.min(n)];
            let mut mn = i16::MAX;
            let mut mx = i16::MIN;
            let mut sq = 0u64;
            for &sample in slice {
                mn = mn.min(sample);
                mx = mx.max(sample);
                let v = i64::from(sample);
                sq = sq.saturating_add((v * v).unsigned_abs());
            }
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let rms = ((sq as f64 / slice.len().max(1) as f64).sqrt()) as u16;
            out.push(PeakBucket {
                min: mn,
                max: mx,
                rms,
            });
        }
    }
}

/// Synthesis kind for [`ProceduralAudioProvider`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProceduralAudioKind {
    Blank,
    Noise,
}

#[inline]
const fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

#[inline]
#[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
const fn procedural_noise_sample(sample_idx: u64) -> i16 {
    let h0 = splitmix64(sample_idx);
    let h1 = splitmix64(sample_idx.saturating_add(1));
    let v0 = ((h0 >> 48) as i32) - 32_768;
    let v1 = ((h1 >> 48) as i32) - 32_768;
    (((v0 + v1) >> 1) / 20) as i16
}

/// O(1)-memory synthetic audio provider supporting 2h30m (`9_000_000 ms`) Blank / Noise timing
/// tracks without multi-hundred-megabyte PCM buffers.
#[derive(Clone)]
pub struct ProceduralAudioProvider {
    sample_rate: u32,
    duration_ms: i64,
    kind: ProceduralAudioKind,
    bg_pcm_reader: ui_audio::TilePcmReader,
}

impl std::fmt::Debug for ProceduralAudioProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProceduralAudioProvider")
            .field("sample_rate", &self.sample_rate)
            .field("duration_ms", &self.duration_ms)
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

impl ProceduralAudioProvider {
    /// Default Aegisub synthetic track duration: 2 hours 30 minutes (`9_000_000 ms`) at 48 kHz.
    pub const DEFAULT_DURATION_MS: i64 = 150 * 60 * 1_000;
    pub const DEFAULT_SAMPLE_RATE: u32 = 48_000;

    fn new_with_params(sample_rate: u32, duration_ms: i64, kind: ProceduralAudioKind) -> Self {
        let total = Self::compute_total_samples(sample_rate, duration_ms);
        let bg_pcm_reader: ui_audio::TilePcmReader =
            std::sync::Arc::new(move |start, count, out| {
                out.clear();
                if start >= total || count == 0 {
                    return;
                }
                let end = start.saturating_add(count).min(total);
                match kind {
                    ProceduralAudioKind::Blank => out.resize(end - start, 0),
                    ProceduralAudioKind::Noise => {
                        out.reserve(end - start);
                        for i in start..end {
                            out.push(procedural_noise_sample(i as u64));
                        }
                    }
                }
            });
        Self {
            sample_rate,
            duration_ms,
            kind,
            bg_pcm_reader,
        }
    }

    #[must_use]
    pub fn blank_2h30m() -> Self {
        Self::new_with_params(
            Self::DEFAULT_SAMPLE_RATE,
            Self::DEFAULT_DURATION_MS,
            ProceduralAudioKind::Blank,
        )
    }

    #[must_use]
    pub fn noise_2h30m() -> Self {
        Self::new_with_params(
            Self::DEFAULT_SAMPLE_RATE,
            Self::DEFAULT_DURATION_MS,
            ProceduralAudioKind::Noise,
        )
    }

    #[inline]
    #[must_use]
    const fn compute_total_samples(sample_rate: u32, duration_ms: i64) -> usize {
        if duration_ms <= 0 {
            return 0;
        }
        let total =
            (duration_ms.cast_unsigned() as u128).saturating_mul(sample_rate as u128) / 1_000;
        if total > usize::MAX as u128 {
            usize::MAX
        } else {
            total as usize
        }
    }

    #[inline]
    #[must_use]
    const fn total_samples(&self) -> usize {
        Self::compute_total_samples(self.sample_rate, self.duration_ms)
    }
}

impl AudioProvider for ProceduralAudioProvider {
    fn background_spectrum(&self) -> Option<&ui_audio::TilePcmReader> {
        Some(&self.bg_pcm_reader)
    }
    fn tile_pcm_reader(&self) -> Option<ui_audio::TilePcmReader> {
        Some(std::sync::Arc::clone(&self.bg_pcm_reader))
    }
    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }
    fn channels(&self) -> u16 {
        1
    }
    fn duration_ms(&self) -> i64 {
        self.duration_ms
    }
    fn read_mono_i16(&self, start_sample: usize, count: usize, out: &mut Vec<i16>) {
        out.clear();
        let total = self.total_samples();
        if start_sample >= total || count == 0 {
            return;
        }
        let end = start_sample.saturating_add(count).min(total);
        match self.kind {
            ProceduralAudioKind::Blank => out.resize(end - start_sample, 0),
            ProceduralAudioKind::Noise => {
                out.reserve(end - start_sample);
                for i in start_sample..end {
                    out.push(procedural_noise_sample(i as u64));
                }
            }
        }
    }
    fn query_peaks_into(
        &self,
        start_ms: i64,
        end_ms: i64,
        width_px: usize,
        out: &mut Vec<PeakBucket>,
    ) {
        out.clear();
        if width_px == 0 {
            return;
        }
        if self.kind == ProceduralAudioKind::Blank {
            out.resize(
                width_px,
                PeakBucket {
                    min: 0,
                    max: 0,
                    rms: 0,
                },
            );
            return;
        }
        let total = self.total_samples();
        let sr = f64::from(self.sample_rate.max(1));
        let span_ms = end_ms.saturating_sub(start_ms).max(1) as f64;
        for col in 0..width_px {
            let t0 = start_ms as f64 + (col as f64 / width_px as f64) * span_ms;
            let t1 = start_ms as f64 + ((col + 1) as f64 / width_px as f64) * span_ms;
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let s0 = ((t0.max(0.0) * sr) / 1_000.0) as usize;
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let s1 = (((t1.max(0.0) * sr) / 1_000.0) as usize)
                .max(s0.saturating_add(1))
                .min(total);
            if s0 >= s1 {
                out.push(PeakBucket {
                    min: 0,
                    max: 0,
                    rms: 0,
                });
                continue;
            }
            let step = ((s1 - s0) / 32).max(1);
            let mut mn = i16::MAX;
            let mut mx = i16::MIN;
            let mut sq = 0u64;
            let mut samples_seen = 0u64;
            let mut idx = s0;
            while idx < s1 {
                let smp = procedural_noise_sample(idx as u64);
                mn = mn.min(smp);
                mx = mx.max(smp);
                let v = i64::from(smp);
                sq = sq.saturating_add((v * v).unsigned_abs());
                samples_seen += 1;
                idx = idx.saturating_add(step);
            }
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let rms = ((sq as f64 / samples_seen.max(1) as f64).sqrt()) as u16;
            out.push(PeakBucket {
                min: mn,
                max: mx,
                rms,
            });
        }
    }
}

/// Adapter exposing any [`AudioProvider`] as a [`ui_audio::AudioColumnProvider`].
pub struct AudioColumnAdapter<'a>(pub &'a dyn AudioProvider);

impl AudioColumnProvider for AudioColumnAdapter<'_> {
    fn duration_ms(&self) -> i64 {
        self.0.duration_ms()
    }
    fn query_columns_into(
        &self,
        start_ms: i64,
        end_ms: i64,
        width_px: usize,
        out: &mut Vec<PeakBucket>,
    ) {
        self.0.query_peaks_into(start_ms, end_ms, width_px, out);
    }
    fn render_spectrum_into(
        &self,
        start_ms: i64,
        end_ms: i64,
        width_px: usize,
        height_px: usize,
        palette: &theme::Palette,
        out: &mut Vec<egui::Color32>,
    ) -> bool {
        self.0
            .render_spectrum_into(start_ms, end_ms, width_px, height_px, palette, out)
    }
    fn sample_rate(&self) -> u32 {
        self.0.sample_rate()
    }
    fn background_spectrum(&self) -> Option<&ui_audio::TilePcmReader> {
        self.0.background_spectrum()
    }
    fn request_spectrum_audio(&self, center_ms: i64) {
        self.0.request_spectrum_audio(center_ms);
    }
    fn read_mono_i16(&self, start_sample: usize, count: usize, out: &mut Vec<i16>) {
        self.0.read_mono_i16(start_sample, count, out);
    }
}

/// Pure-Rust fallback subtitle renderer that composites translucent bottom-centered text bars
/// for every active Dialogue event at `time_ms`.
#[derive(Debug, Default)]
pub struct PlainTextBoxRenderer;

impl SubtitleRenderer for PlainTextBoxRenderer {
    fn render_over_frame(
        &self,
        script: &ScriptFile,
        time_ms: i64,
        width: u32,
        height: u32,
        frame_rgba: &mut [u8],
    ) -> Vec<SubtitleBBox> {
        let mut boxes = Vec::new();
        // ASS timestamps are non-negative integer centiseconds (`start_cs * 10 <= time_ms < end_cs * 10`).
        // For integer `time_ms >= 0`, truncating `time_ms / 10` (floor division) is exact:
        // `start_cs <= time_ms / 10 < end_cs` iff `start_cs * 10 <= time_ms < end_cs * 10`
        // (rounding would wrongly activate at `start*10 - 1` and hide at `end*10 - 1`).
        if time_ms < 0 {
            return boxes;
        }
        let Ok(t_cs) = u32::try_from(time_ms / 10) else {
            return boxes;
        };
        let mut stack = 0u32;
        for (idx, ev) in script.events().enumerate() {
            if ev.kind() == EventKind::Comment {
                continue;
            }
            if ev.start().as_cs() <= t_cs && t_cs < ev.end().as_cs() {
                let bh = (height / 10).max(12);
                let bw = (width.saturating_mul(3) / 4).max(40);
                let bx = (width.saturating_sub(bw)) / 2;
                let by = height.saturating_sub((stack + 1).saturating_mul(bh.saturating_add(4)));
                boxes.push(SubtitleBBox {
                    x: bx,
                    y: by,
                    w: bw,
                    h: bh,
                    line_index: idx,
                });
                let fg_rgb = resolve_style_primary_rgb(script, ev.style());
                let y_end = by.saturating_add(bh).min(height);
                let x_end = bx.saturating_add(bw).min(width);
                // Blend translucent dark bar with border into RGBA buffer.
                for y in by..y_end {
                    for x in bx..x_end {
                        let off = ((y as usize) * (width as usize) + (x as usize)) * 4;
                        if off + 3 < frame_rgba.len() {
                            let is_edge = y == by || y + 1 == y_end || x == bx || x + 1 == x_end;
                            if is_edge {
                                frame_rgba[off] = 18;
                                frame_rgba[off + 1] = 20;
                                frame_rgba[off + 2] = 28;
                            } else {
                                frame_rgba[off] /= 3;
                                frame_rgba[off + 1] /= 3;
                                frame_rgba[off + 2] /= 3;
                            }
                            frame_rgba[off + 3] = 255;
                        }
                    }
                }
                draw_preview_text_5x7(frame_rgba, width, height, bx, by, bw, bh, ev.text(), fg_rgb);
                stack += 1;
                if stack >= 4 {
                    break;
                }
            }
        }
        boxes
    }
}

/// Built-in cross-platform [`FontProvider`] listing standard subtitle fallback families.
#[derive(Debug, Clone)]
pub struct BasicFontProvider {
    families: Vec<String>,
}

impl Default for BasicFontProvider {
    fn default() -> Self {
        Self {
            families: vec![
                "Arial".to_owned(),
                "Segoe UI".to_owned(),
                "Tahoma".to_owned(),
                "Consolas".to_owned(),
                "DejaVu Sans".to_owned(),
                "Noto Sans".to_owned(),
            ],
        }
    }
}

impl FontProvider for BasicFontProvider {
    fn has_font(&self, family: &str) -> bool {
        self.families.iter().any(|f| f.eq_ignore_ascii_case(family))
    }
    fn available_fonts(&self) -> Vec<String> {
        self.families.clone()
    }
}

fn render_dummy_frame(width: u32, height: u32, frame: u32) -> Vec<u8> {
    let w = width as usize;
    let h = height as usize;
    let total = w.checked_mul(h).and_then(|n| n.checked_mul(4)).unwrap_or(0);
    let mut buf = vec![0u8; total];
    #[allow(clippy::cast_possible_truncation)]
    let r_bg = 28u8.wrapping_add(((frame / 12) % 24) as u8);
    for px in buf.as_chunks_mut::<4>().0 {
        px[0] = r_bg;
        px[1] = 36;
        px[2] = 52;
        px[3] = 255;
    }
    let label = format!("F {frame:05}");
    let scale = (w / 96).max(1);
    let char_w = 6 * scale;
    let total_w = label.len() * char_w;
    let start_x = w.saturating_sub(total_w) / 2;
    let start_y = h.saturating_sub(7 * scale) / 2;
    for (ci, ch) in label.chars().enumerate() {
        let glyph = bitmap_5x7(ch);
        for (row, bits) in glyph.iter().enumerate() {
            for col in 0..5usize {
                if (bits >> (4 - col)) & 1 == 1 {
                    for sy in 0..scale {
                        for sx in 0..scale {
                            let px = start_x + ci * char_w + col * scale + sx;
                            let py = start_y + row * scale + sy;
                            if px < w && py < h {
                                let idx = (py * w + px) * 4;
                                buf[idx] = 240;
                                buf[idx + 1] = 244;
                                buf[idx + 2] = 250;
                                buf[idx + 3] = 255;
                            }
                        }
                    }
                }
            }
        }
    }
    buf
}

#[allow(clippy::cast_possible_truncation)]
fn resolve_style_primary_rgb(script: &ScriptFile, style_name: &str) -> [u8; 3] {
    let raw = script
        .styles()
        .find(|s| s.name() == style_name)
        .or_else(|| script.styles().next())
        .map(ass_core::AssStyle::primary_colour);
    if let Some(hex_str) = raw
        && let Some(stripped) = hex_str
            .trim()
            .strip_prefix("&H")
            .or_else(|| hex_str.trim().strip_prefix("&h"))
        && let Ok(val) = u32::from_str_radix(stripped.trim_end_matches('&'), 16)
    {
        return [
            (val & 0xFF) as u8,
            ((val >> 8) & 0xFF) as u8,
            ((val >> 16) & 0xFF) as u8,
        ];
    }
    [245, 245, 250]
}

#[allow(clippy::too_many_arguments)]
fn draw_preview_text_5x7(
    buf: &mut [u8],
    fw: u32,
    fh: u32,
    bx: u32,
    by: u32,
    bw: u32,
    bh: u32,
    raw_text: &str,
    rgb: [u8; 3],
) {
    let clean = strip_override_tags_ascii(raw_text);
    if clean.is_empty() {
        return;
    }
    let scale = (bh / 10).clamp(1, 3) as usize;
    let char_w = 6 * scale;
    let max_chars = ((bw as usize).saturating_sub(8) / char_w).max(1);
    let shown: Vec<char> = clean.chars().take(max_chars).collect();
    let total_w = shown.len() * char_w;
    let start_x = (bx as usize) + (bw as usize).saturating_sub(total_w) / 2;
    let start_y = (by as usize) + (bh as usize).saturating_sub(7 * scale) / 2;
    let w = fw as usize;
    let h = fh as usize;
    for (ci, ch) in shown.into_iter().enumerate() {
        let glyph = bitmap_5x7_ascii(ch);
        for (row, bits) in glyph.iter().enumerate() {
            for col in 0..5usize {
                if (bits >> (4 - col)) & 1 == 1 {
                    for sy in 0..scale {
                        for sx in 0..scale {
                            let px = start_x + ci * char_w + col * scale + sx;
                            let py = start_y + row * scale + sy;
                            if px < w && py < h {
                                let idx = (py * w + px) * 4;
                                if idx + 3 < buf.len() {
                                    buf[idx] = rgb[0];
                                    buf[idx + 1] = rgb[1];
                                    buf[idx + 2] = rgb[2];
                                    buf[idx + 3] = 255;
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn strip_override_tags_ascii(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_brace = false;
    for ch in s.chars() {
        match ch {
            '{' => in_brace = true,
            '}' => in_brace = false,
            _ if !in_brace => out.push(ch),
            _ => {}
        }
    }
    out
}

fn bitmap_5x7_ascii(ch: char) -> [u8; 7] {
    match ch.to_ascii_uppercase() {
        '0'..='9' | 'F' => bitmap_5x7(ch.to_ascii_uppercase()),
        'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1C, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1C],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0E],
        'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x12, 0x12, 0x0C],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'M' => [0x11, 0x1B, 0x15, 0x11, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        '!' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x00, 0x04],
        ' ' => [0; 7],
        _ => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x0E],
    }
}

const fn bitmap_5x7(ch: char) -> [u8; 7] {
    match ch {
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
        '3' => [0x1F, 0x02, 0x04, 0x02, 0x01, 0x11, 0x0E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        _ => [0; 7],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_8bit_scaling_and_saturating_reads() {
        let mut cursor = Cursor::new(Vec::new());
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 8_000,
            bits_per_sample: 8,
            sample_format: hound::SampleFormat::Int,
        };
        {
            let mut writer = hound::WavWriter::new(&mut cursor, spec).expect("writer");
            writer.write_sample(127i8).expect("s0");
            writer.write_sample(-128i8).expect("s1");
            writer.finalize().expect("fin");
        }
        let wav = WavAudioProvider::from_wav_bytes(&cursor.into_inner()).expect("decode 8-bit");
        let mut out = Vec::new();
        wav.read_mono_i16(0, usize::MAX, &mut out);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0], 127 << 8);
        assert_eq!(out[1], i16::MIN);

        let mut peaks = Vec::new();
        wav.query_peaks_into(i64::MIN, i64::MAX, 4, &mut peaks);
        assert_eq!(peaks.len(), 4);
    }

    #[test]
    fn plain_text_box_renderer_active_boundaries_match_libass_half_open_rule() {
        let mut script = ScriptFile::new_default();
        {
            let sec = script.ensure_events_section_mut();
            // Line 0: [100 cs, 200 cs) => active for 1000 ms <= time_ms < 2000 ms.
            sec.push_event(ass_core::AssEvent::dialogue(
                ass_core::AssTime::from_cs(100),
                ass_core::AssTime::from_cs(200),
                "Window",
            ));
            // Line 1: [0 cs, 50 cs) => active for 0 ms <= time_ms < 500 ms (never at -1 ms).
            sec.push_event(ass_core::AssEvent::dialogue(
                ass_core::AssTime::from_cs(0),
                ass_core::AssTime::from_cs(50),
                "AtZero",
            ));
        }
        let r = PlainTextBoxRenderer;
        let mut frame = vec![0u8; 320 * 180 * 4];

        // Line 0 boundaries: start*10-1, start*10, end*10-1, end*10.
        assert_eq!(
            r.render_over_frame(&script, 999, 320, 180, &mut frame)
                .len(),
            0
        );
        let at_start = r.render_over_frame(&script, 1_000, 320, 180, &mut frame);
        assert_eq!(at_start.len(), 1);
        assert_eq!(at_start[0].line_index, 0);
        let before_end = r.render_over_frame(&script, 1_999, 320, 180, &mut frame);
        assert_eq!(before_end.len(), 1);
        assert_eq!(before_end[0].line_index, 0);
        assert_eq!(
            r.render_over_frame(&script, 2_000, 320, 180, &mut frame)
                .len(),
            0
        );

        // Line 1 boundaries at start == 0: negative time_ms must not clamp to 0.
        assert_eq!(
            r.render_over_frame(&script, -1, 320, 180, &mut frame).len(),
            0
        );
        let at_zero = r.render_over_frame(&script, 0, 320, 180, &mut frame);
        assert_eq!(at_zero.len(), 1);
        assert_eq!(at_zero[0].line_index, 1);
        let before_zero_end = r.render_over_frame(&script, 499, 320, 180, &mut frame);
        assert_eq!(before_zero_end.len(), 1);
        assert_eq!(
            r.render_over_frame(&script, 500, 320, 180, &mut frame)
                .len(),
            0
        );
    }
}
