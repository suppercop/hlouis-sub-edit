//! Factory + file dialogs wiring the native providers into `app_core::EditorApp`.

use crate::audio::NativeAudio;
use crate::audio_control::NativeAudioControl;
use crate::video::{AudioGate, NativeVideo};
use app_core::media::{
    AudioProvider, AudioTrackEntry, FileDialogs, MediaFactory, PickKind, VideoProvider,
    VideoTrackInfo,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

/// Preferred media decoder backend parsed from `settings.video.provider` / `settings.audio.provider`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProviderPreference {
    /// Prioritize `BestSource` (default: instant `QuickVideo` + cached/background `BestSource`
    /// for video; cached `BestSourceAudio` -> `StreamingAudio` -> `BestSourceAudio` for audio).
    #[default]
    BestSource,
    /// Prioritize `FFmpegSource` / `FFMS2` (`FastOpen::Ffms2` first for video; `StreamingAudio`
    /// direct `FFmpeg` decode first for audio before falling back to `BestSourceAudio`).
    FfmpegSource,
}

impl ProviderPreference {
    /// Parses a settings provider name (`"BestSource"`, `"FFmpegSource"`, `"FFMS2"`, etc.),
    /// defaulting to [`Self::BestSource`] for empty or unrecognized values.
    #[must_use]
    pub fn from_setting(name: &str) -> Self {
        let trimmed = name.trim();
        if trimmed.eq_ignore_ascii_case("ffmpegsource")
            || trimmed.eq_ignore_ascii_case("ffms2")
            || trimmed.eq_ignore_ascii_case("ffms")
        {
            Self::FfmpegSource
        } else {
            Self::BestSource
        }
    }

    /// Canonical provider name matching `settings.video.provider` / `settings.audio.provider`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BestSource => "BestSource",
            Self::FfmpegSource => "FFmpegSource",
        }
    }
}

/// Creates [`NativeVideo`] / [`NativeAudio`] providers.
pub struct NativeFactory {
    index_preferences: Option<(bool, u64)>,
    audio_cache_ram_mb: Option<u32>,
    worker_threads: u32,
    hw_accel_d3d11va: bool,
    spectrum_quality: u8,
    video_provider: ProviderPreference,
    audio_provider: ProviderPreference,
    gpu: Option<egui_wgpu::RenderState>,
    gpu_error_flag: Option<Arc<AtomicBool>>,
    audio_control: NativeAudioControl,
}

impl Default for NativeFactory {
    fn default() -> Self {
        Self {
            index_preferences: None,
            audio_cache_ram_mb: None,
            worker_threads: 0,
            hw_accel_d3d11va: true,
            spectrum_quality: 1,
            video_provider: ProviderPreference::BestSource,
            audio_provider: ProviderPreference::BestSource,
            gpu: None,
            gpu_error_flag: None,
            audio_control: NativeAudioControl::default(),
        }
    }
}

impl NativeFactory {
    /// New factory.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets explicit decoder worker thread count (`0` = automatic).
    pub fn set_worker_threads(&mut self, threads: u32) {
        self.worker_threads = threads;
    }

    /// Returns the configured decoder worker thread count (`0` = automatic).
    #[must_use]
    pub const fn worker_threads(&self) -> u32 {
        self.worker_threads
    }

    /// Sets whether D3D11VA hardware-accelerated video decoding is enabled (`true` by default).
    pub fn set_hw_accel_d3d11va(&mut self, enabled: bool) {
        self.hw_accel_d3d11va = enabled;
    }

    /// Returns whether D3D11VA hardware-accelerated video decoding is enabled.
    #[must_use]
    pub const fn hw_accel_d3d11va(&self) -> bool {
        self.hw_accel_d3d11va
    }

    /// Configures preferred video decoder backend from `settings.video.provider`.
    pub fn set_video_provider(&mut self, provider: &str) {
        self.video_provider = ProviderPreference::from_setting(provider);
    }

    /// Returns the preferred video decoder backend.
    #[must_use]
    pub const fn video_provider(&self) -> ProviderPreference {
        self.video_provider
    }

    /// Configures preferred audio decoder backend from `settings.audio.provider`.
    pub fn set_audio_provider(&mut self, provider: &str) {
        self.audio_provider = ProviderPreference::from_setting(provider);
    }

    /// Returns the preferred audio decoder backend.
    #[must_use]
    pub const fn audio_provider(&self) -> ProviderPreference {
        self.audio_provider
    }

    /// Shares an external `wgpu` uncaptured-error latch so `GpuPreview` checks device health
    /// without overwriting `main.rs`'s global `on_uncaptured_error` handler (`H14-07`).
    pub fn set_gpu_error_flag(&mut self, flag: Arc<AtomicBool>) {
        self.gpu_error_flag = Some(flag);
    }

    /// Builder helper attaching an external `wgpu` uncaptured-error latch (`H14-07`).
    #[must_use]
    pub fn with_gpu_error_flag(mut self, flag: Arc<AtomicBool>) -> Self {
        self.gpu_error_flag = Some(flag);
        self
    }

    pub(crate) fn with_gpu_and_control(
        gpu: Option<egui_wgpu::RenderState>,
        audio_control: NativeAudioControl,
    ) -> Self {
        let gpu = gpu.filter(|state| {
            state
                .adapter
                .get_downlevel_capabilities()
                .flags
                .contains(egui_wgpu::wgpu::DownlevelFlags::COMPUTE_SHADERS)
        });
        Self {
            gpu,
            audio_control,
            ..Self::default()
        }
    }
}

/// Probes container audio track headers without decoding PCM samples, initializing WASAPI,
/// or building a frame index (`< 2 ms` on self-describing containers such as MKV/MP4/WAV/FLAC).
///
/// Reuses [`AudioTrackEntry`] consumed by `ChooseAudioTrack`.
///
/// # Errors
/// Returns a human-readable error if the container cannot be opened or inspected.
pub fn probe_audio_tracks(path: &Path) -> Result<Vec<AudioTrackEntry>, String> {
    let tracks = media::list_audio_tracks(path).map_err(|e| e.to_string())?;
    Ok(to_audio_track_entries(tracks))
}

pub(crate) fn to_audio_track_entries(tracks: Vec<media::AudioTrackDesc>) -> Vec<AudioTrackEntry> {
    tracks
        .into_iter()
        .enumerate()
        .map(|(idx, track)| AudioTrackEntry {
            label: track.display_label(idx + 1),
            stream_index: track.stream_index,
            channels: track.channels,
            sample_rate: track.sample_rate,
            codec: track.codec,
            language: track.language,
            title: track.title,
            is_default: track.is_default,
        })
        .collect()
}

pub(crate) fn to_video_track_entries(tracks: Vec<media::VideoTrackEntry>) -> Vec<VideoTrackInfo> {
    tracks
        .into_iter()
        .enumerate()
        .map(|(idx, track)| VideoTrackInfo {
            stream_index: track.stream_index,
            label: track.display_label(idx + 1),
            codec: track.codec,
            width: track.width,
            height: track.height,
            is_default: track.is_default,
        })
        .collect()
}

const VIDEO_FILTER_EXTENSIONS: &[&str] = &[
    "mkv", "mp4", "m4v", "avi", "mov", "webm", "ts", "m2ts", "mts", "m2t", "wmv", "flv", "ogv",
    "mpg", "mpeg", "vob", "rmvb", "rm", "mxf", "3gp", "3g2", "f4v", "asf", "divx", "ivf", "y4m",
    "nut", "dv", "264", "h264", "265", "hevc", "av1", "obu",
];

const AUDIO_FILTER_EXTENSIONS: &[&str] = &[
    "wav", "flac", "mp3", "aac", "m4a", "ogg", "opus", "wma", "mka", "ac3", "dts", "eac3", "aif",
    "aiff", "ape", "wv", "tta", "amr", "caf", "mp2", "mpa", "thd", "truehd", "mlp", "dtshd", "oga",
    "w64", "mkv", "mp4", "m4v", "mov", "webm", "avi", "ts", "m2ts", "mts", "wmv", "flv", "ogv",
];

impl MediaFactory for NativeFactory {
    fn set_video_index_preferences(&mut self, preindex: bool, max_mb: u64) {
        self.index_preferences = Some((preindex, max_mb));
    }

    fn set_audio_cache_ram_mb(&mut self, ram_mb: u32) {
        self.audio_cache_ram_mb = Some(ram_mb);
    }

    fn set_worker_threads(&mut self, threads: u32) {
        NativeFactory::set_worker_threads(self, threads);
    }

    fn set_hw_accel_d3d11va(&mut self, enabled: bool) {
        NativeFactory::set_hw_accel_d3d11va(self, enabled);
    }

    fn set_spectrum_quality(&mut self, quality: u8) {
        self.spectrum_quality = quality;
    }

    fn list_video_tracks(&self, path: &Path) -> Result<Vec<VideoTrackInfo>, String> {
        let tracks = media::list_video_tracks(path).map_err(|e| e.to_string())?;
        Ok(to_video_track_entries(tracks))
    }

    fn populates_video_tracks_async(&self) -> bool {
        true
    }

    fn open_video(
        &mut self,
        path: &Path,
        ctx: &egui::Context,
        ass_text: String,
    ) -> Result<Box<dyn VideoProvider>, String> {
        self.open_video_track(path, -1, ctx, ass_text)
    }

    fn set_video_provider(&mut self, provider: &str) {
        Self::set_video_provider(self, provider);
    }

    fn set_audio_provider(&mut self, provider: &str) {
        Self::set_audio_provider(self, provider);
    }

    fn open_video_track(
        &mut self,
        path: &Path,
        track: i32,
        ctx: &egui::Context,
        ass_text: String,
    ) -> Result<Box<dyn VideoProvider>, String> {
        let gate = Arc::new(AudioGate::default());
        let video = NativeVideo::open_track_with_gpu_error_flag_and_provider(
            path,
            track,
            ctx,
            ass_text,
            Arc::clone(&gate),
            self.gpu.clone(),
            self.gpu_error_flag.clone(),
            true,
            self.index_preferences.unwrap_or((false, 2_048)),
            self.worker_threads,
            self.hw_accel_d3d11va,
            self.video_provider,
        )?;
        Ok(Box::new(video))
    }

    fn open_audio(
        &mut self,
        path: &Path,
        ctx: &egui::Context,
    ) -> Result<Box<dyn AudioProvider>, String> {
        let mut audio = NativeAudio::stream_track_with_options_and_provider(
            path,
            -1,
            ctx,
            self.audio_control.clone(),
            self.audio_cache_ram_mb.unwrap_or(160),
            self.worker_threads,
            self.audio_provider,
        )?;
        audio.set_spectrum_quality(self.spectrum_quality);
        Ok(Box::new(audio))
    }

    fn list_audio_tracks(&self, path: &Path) -> Result<Vec<AudioTrackEntry>, String> {
        probe_audio_tracks(path)
    }

    fn supports_fast_header_audio_probe(&self) -> bool {
        true
    }

    fn populates_audio_tracks_async(&self) -> bool {
        true
    }

    fn open_audio_track(
        &mut self,
        path: &Path,
        track: i32,
        ctx: &egui::Context,
    ) -> Result<Box<dyn AudioProvider>, String> {
        let mut audio = NativeAudio::stream_track_with_options_and_provider(
            path,
            track,
            ctx,
            self.audio_control.clone(),
            self.audio_cache_ram_mb.unwrap_or(160),
            self.worker_threads,
            self.audio_provider,
        )?;
        audio.set_spectrum_quality(self.spectrum_quality);
        Ok(Box::new(audio))
    }
}

static FILE_DIALOG_OWNER_HWND: AtomicIsize = AtomicIsize::new(0);
static FILE_DIALOG_SIBLING_HWND: AtomicIsize = AtomicIsize::new(0);
static FILE_DIALOG_LOCALE_VI: AtomicBool = AtomicBool::new(false);

/// Registers the detached video viewport for native file-dialog modality (0 on reattach).
pub fn set_file_dialog_sibling_hwnd(hwnd: isize) {
    FILE_DIALOG_SIBLING_HWND.store(hwnd, Ordering::Release);
}

/// Sets (or clears with `0`) the Win32 owner `HWND` used to parent native modal file dialogs.
pub fn set_file_dialog_owner_hwnd(hwnd: isize) {
    FILE_DIALOG_OWNER_HWND.store(hwnd, Ordering::Release);
}

#[cfg(test)]
pub(crate) fn file_dialog_owner_hwnd() -> isize {
    FILE_DIALOG_OWNER_HWND.load(Ordering::Acquire)
}

#[cfg(windows)]
fn modal_owner(explicit: isize) -> crate::ffi::FileModal {
    let main = if explicit != 0 {
        explicit
    } else {
        FILE_DIALOG_OWNER_HWND.load(Ordering::Acquire)
    };
    crate::ffi::FileModal::begin(main, FILE_DIALOG_SIBLING_HWND.load(Ordering::Acquire))
}

/// Registers the owner-`HWND`-parented native file dialog hook with `ui-dialogs-extra`
/// so all dialog file pickers stay modal over the main window and support multi-file attach (`Opus #20`).
pub fn install_native_file_dialog_hook() {
    ui_dialogs_extra::set_native_file_dialog_hook(Some(Arc::new(NativeDialogBridge)));
}

/// Opens a native OS folder picker parented to `owner_hwnd` when non-zero (`Opus #20`).
#[must_use]
pub fn pick_folder_with_owner(owner_hwnd: isize, title: &str) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let modal = modal_owner(owner_hwnd);
        crate::ffi::pick_folder(modal.owner, title, None)
            .ok()
            .flatten()
    }
    #[cfg(not(windows))]
    {
        with_dialog_owner(owner_hwnd, title, rfd::FileDialog::pick_folder)
    }
}

struct NativeDialogBridge;

impl ui_dialogs_extra::NativeFileDialogHook for NativeDialogBridge {
    fn pick_files(&self, title: &str, filters: &[(&str, &[&str])]) -> Vec<PathBuf> {
        #[cfg(windows)]
        {
            let modal = modal_owner(0);
            crate::ffi::pick_open_files(modal.owner, title, None, filters).unwrap_or_default()
        }
        #[cfg(not(windows))]
        {
            with_parent_dialog(title, |mut d| {
                for &(label, exts) in filters {
                    d = d.add_filter(label, exts);
                }
                d.pick_files().unwrap_or_default()
            })
        }
    }

    fn save_file(
        &self,
        title: &str,
        suggested_name: Option<&str>,
        filters: &[(&str, &[&str])],
    ) -> Option<PathBuf> {
        #[cfg(windows)]
        {
            let modal = modal_owner(0);
            crate::ffi::pick_save_file(modal.owner, title, None, suggested_name, filters, true)
                .ok()
                .flatten()
        }
        #[cfg(not(windows))]
        {
            with_parent_dialog(title, |mut d| {
                if let Some(name) = suggested_name {
                    d = d.set_file_name(name);
                }
                for &(label, exts) in filters {
                    d = d.add_filter(label, exts);
                }
                d.save_file()
            })
        }
    }

    #[cfg(windows)]
    fn pick_export_destination(
        &self,
        title: &str,
        suggested_name: Option<&str>,
        filters: &[(&str, &[&str])],
    ) -> Result<Option<PathBuf>, String> {
        let modal = modal_owner(0);
        crate::ffi::pick_save_path_only(modal.owner, title, suggested_name, filters)
            .map_err(|err| err.to_string())
    }
}

#[cfg(not(windows))]
fn with_parent_dialog<T>(title: &str, f: impl FnOnce(rfd::FileDialog) -> T) -> T {
    with_dialog_owner(0, title, f)
}

#[cfg(not(windows))]
fn with_dialog_owner<T>(explicit: isize, title: &str, f: impl FnOnce(rfd::FileDialog) -> T) -> T {
    let main = if explicit != 0 {
        explicit
    } else {
        FILE_DIALOG_OWNER_HWND.load(Ordering::Acquire)
    };
    let owner = crate::ffi::OwnerHwnd::new(main);
    let mut dialog = rfd::FileDialog::new().set_title(title);
    if let Some(ref owner) = owner {
        dialog = dialog.set_parent(owner);
    }
    f(dialog)
}

/// Native Windows file dialogs (direct COM `IFileOpenDialog` / `IFileSaveDialog` on Windows;
/// `rfd` fallback on non-Windows hosts).
#[derive(Debug, Default)]
pub struct NativeFileDialogs;

const SUBTITLE_OPEN_FILTERS_EN: &[(&str, &[&str])] = &[
    (
        "All Supported Types",
        &[
            "ass", "ssa", "srt", "sub", "txt", "ttxt", "vtt", "mkv", "mks", "mka",
        ],
    ),
    ("Advanced Substation Alpha", &["ass"]),
    ("SubStation Alpha", &["ssa"]),
    ("SubRip", &["srt"]),
    ("MicroDVD", &["sub"]),
    ("Plaintext", &["txt"]),
    ("MPEG-4 Timed Text", &["ttxt"]),
    ("WebVTT", &["vtt"]),
    ("Matroska", &["mkv", "mks", "mka"]),
];

const SUBTITLE_OPEN_FILTERS_VI: &[(&str, &[&str])] = &[
    (
        "Tất cả định dạng được hỗ trợ",
        &[
            "ass", "ssa", "srt", "sub", "txt", "ttxt", "vtt", "mkv", "mks", "mka",
        ],
    ),
    ("Advanced Substation Alpha", &["ass"]),
    ("SubStation Alpha", &["ssa"]),
    ("SubRip", &["srt"]),
    ("MicroDVD", &["sub"]),
    ("Văn bản thuần", &["txt"]),
    ("MPEG-4 Timed Text", &["ttxt"]),
    ("WebVTT", &["vtt"]),
    ("Matroska", &["mkv", "mks", "mka"]),
];

const VIDEO_OPEN_FILTERS_EN: &[(&str, &[&str])] = &[
    ("All Supported Video", VIDEO_FILTER_EXTENSIONS),
    ("Matroska / WebM", &["mkv", "webm"]),
    (
        "MPEG-4 / QuickTime",
        &["mp4", "m4v", "mov", "3gp", "3g2", "f4v"],
    ),
    (
        "MPEG Transport / Program",
        &["ts", "m2ts", "mts", "m2t", "mpg", "mpeg", "vob"],
    ),
    (
        "AVI / DivX / WMV / FLV",
        &[
            "avi", "divx", "wmv", "asf", "flv", "rmvb", "rm", "ogv", "mxf", "ivf", "y4m", "nut",
            "dv",
        ],
    ),
    (
        "Elementary Video Bitstreams",
        &["264", "h264", "265", "hevc", "av1", "obu"],
    ),
];

const VIDEO_OPEN_FILTERS_VI: &[(&str, &[&str])] = &[
    ("Mọi định dạng video hỗ trợ", VIDEO_FILTER_EXTENSIONS),
    ("Matroska / WebM", &["mkv", "webm"]),
    (
        "MPEG-4 / QuickTime",
        &["mp4", "m4v", "mov", "3gp", "3g2", "f4v"],
    ),
    (
        "MPEG Transport / Program",
        &["ts", "m2ts", "mts", "m2t", "mpg", "mpeg", "vob"],
    ),
    (
        "AVI / DivX / WMV / FLV",
        &[
            "avi", "divx", "wmv", "asf", "flv", "rmvb", "rm", "ogv", "mxf", "ivf", "y4m", "nut",
            "dv",
        ],
    ),
    (
        "Luồng video thô (bitstream)",
        &["264", "h264", "265", "hevc", "av1", "obu"],
    ),
];

const AUDIO_OPEN_FILTERS_EN: &[(&str, &[&str])] = &[
    ("All Supported Audio / Video", AUDIO_FILTER_EXTENSIONS),
    (
        "Lossless & Multichannel Audio",
        &[
            "wav", "w64", "flac", "aif", "aiff", "ape", "wv", "tta", "mka", "ac3", "eac3", "dts",
            "dtshd", "thd", "truehd", "mlp",
        ],
    ),
    (
        "Lossy Audio",
        &[
            "mp3", "mp2", "mpa", "aac", "m4a", "ogg", "oga", "opus", "wma", "amr", "caf",
        ],
    ),
];

const AUDIO_OPEN_FILTERS_VI: &[(&str, &[&str])] = &[
    (
        "Mọi định dạng âm thanh / video hỗ trợ",
        AUDIO_FILTER_EXTENSIONS,
    ),
    (
        "Âm thanh không nén & đa kênh",
        &[
            "wav", "w64", "flac", "aif", "aiff", "ape", "wv", "tta", "mka", "ac3", "eac3", "dts",
            "dtshd", "thd", "truehd", "mlp",
        ],
    ),
    (
        "Âm thanh nén",
        &[
            "mp3", "mp2", "mpa", "aac", "m4a", "ogg", "oga", "opus", "wma", "amr", "caf",
        ],
    ),
];

const MKV_OPEN_FILTERS: &[(&str, &[&str])] = &[("Matroska", &["mkv", "mks", "mka"])];

const SUBTITLE_SAVE_FILTERS_EN: &[(&str, &[&str])] = &[
    ("Advanced Substation Alpha (*.ass)", &["ass"]),
    ("SubStation Alpha (*.ssa)", &["ssa"]),
    ("SubRip (*.srt)", &["srt"]),
    ("MicroDVD (*.sub)", &["sub"]),
    ("Plaintext (*.txt)", &["txt"]),
    ("MPEG-4 Timed Text (*.ttxt)", &["ttxt"]),
    ("WebVTT (*.vtt)", &["vtt"]),
    ("EBU STL (*.stl)", &["stl"]),
    ("Adobe Encore (*.encore.txt)", &["encore.txt"]),
    ("TranStation (*.transtation.txt)", &["transtation.txt"]),
];

const SUBTITLE_SAVE_FILTERS_VI: &[(&str, &[&str])] = &[
    ("Advanced Substation Alpha (*.ass)", &["ass"]),
    ("SubStation Alpha (*.ssa)", &["ssa"]),
    ("SubRip (*.srt)", &["srt"]),
    ("MicroDVD (*.sub)", &["sub"]),
    ("Văn bản thuần (*.txt)", &["txt"]),
    ("MPEG-4 Timed Text (*.ttxt)", &["ttxt"]),
    ("WebVTT (*.vtt)", &["vtt"]),
    ("EBU STL (*.stl)", &["stl"]),
    ("Adobe Encore (*.encore.txt)", &["encore.txt"]),
    ("TranStation (*.transtation.txt)", &["transtation.txt"]),
];

impl NativeFileDialogs {
    /// Updates the fallback UI language used by [`FileDialogs::pick_file`],
    /// [`FileDialogs::pick_save`], and [`FileDialogs::pick_folder`] when callers do not pass
    /// explicit catalog strings.
    pub fn set_locale_vi(vi: bool) {
        FILE_DIALOG_LOCALE_VI.store(vi, Ordering::Release);
    }

    /// Updates the fallback UI language from a BCP-47 tag (e.g. `"vi"`, `"vi-VN"`, `"en"`).
    pub fn set_locale_tag(tag: &str) {
        let b = tag.trim().as_bytes();
        let is_vi = b.len() >= 2
            && b[0].eq_ignore_ascii_case(&b'v')
            && b[1].eq_ignore_ascii_case(&b'i')
            && (b.len() == 2 || b[2] == b'-' || b[2] == b'_');
        Self::set_locale_vi(is_vi);
    }

    /// Returns whether native fallback dialog titles and filters currently target Vietnamese.
    #[must_use]
    pub fn is_locale_vi() -> bool {
        FILE_DIALOG_LOCALE_VI.load(Ordering::Acquire)
    }

    /// Returns all supported file extensions exposed for `PickKind::Video`.
    #[must_use]
    pub const fn video_filter_extensions() -> &'static [&'static str] {
        VIDEO_FILTER_EXTENSIONS
    }

    /// Returns all supported file extensions exposed for `PickKind::Audio`.
    #[must_use]
    pub const fn audio_filter_extensions() -> &'static [&'static str] {
        AUDIO_FILTER_EXTENSIONS
    }

    #[must_use]
    const fn default_open_filters_for(
        kind: PickKind,
        vi: bool,
    ) -> &'static [(&'static str, &'static [&'static str])] {
        match (kind, vi) {
            (PickKind::Subtitles, false) => SUBTITLE_OPEN_FILTERS_EN,
            (PickKind::Subtitles, true) => SUBTITLE_OPEN_FILTERS_VI,
            (PickKind::Video, false) => VIDEO_OPEN_FILTERS_EN,
            (PickKind::Video, true) => VIDEO_OPEN_FILTERS_VI,
            (PickKind::Audio, false) => AUDIO_OPEN_FILTERS_EN,
            (PickKind::Audio, true) => AUDIO_OPEN_FILTERS_VI,
            (PickKind::Mkv, _) => MKV_OPEN_FILTERS,
        }
    }

    #[must_use]
    const fn default_open_title_for(kind: PickKind, vi: bool) -> &'static str {
        match (kind, vi) {
            (PickKind::Subtitles, false) => "Open subtitles",
            (PickKind::Subtitles, true) => "Mở phụ đề",
            (PickKind::Video, false) => "Open video",
            (PickKind::Video, true) => "Mở video",
            (PickKind::Audio, false) => "Open audio",
            (PickKind::Audio, true) => "Mở âm thanh",
            (PickKind::Mkv, false) => "Open subtitles from video",
            (PickKind::Mkv, true) => "Mở phụ đề từ video",
        }
    }

    #[must_use]
    const fn default_save_title_for(vi: bool) -> &'static str {
        if vi {
            "Lưu phụ đề"
        } else {
            "Save subtitles"
        }
    }

    #[must_use]
    const fn default_save_filters_for(
        vi: bool,
    ) -> &'static [(&'static str, &'static [&'static str])] {
        if vi {
            SUBTITLE_SAVE_FILTERS_VI
        } else {
            SUBTITLE_SAVE_FILTERS_EN
        }
    }

    #[must_use]
    const fn default_folder_title_for(vi: bool) -> &'static str {
        if vi {
            "Chọn thư mục"
        } else {
            "Select folder"
        }
    }
}

impl FileDialogs for NativeFileDialogs {
    fn pick_file(&mut self, kind: PickKind) -> Option<PathBuf> {
        let title = Self::default_open_title_for(kind, Self::is_locale_vi());
        self.pick_file_localized(kind, title)
    }

    fn pick_file_localized(&mut self, kind: PickKind, title: &str) -> Option<PathBuf> {
        let filters = Self::default_open_filters_for(kind, Self::is_locale_vi());
        self.pick_file_with_filters(kind, title, filters)
    }

    fn pick_file_with_filters(
        &mut self,
        _kind: PickKind,
        title: &str,
        filters: &[(&str, &[&str])],
    ) -> Option<PathBuf> {
        #[cfg(windows)]
        {
            let modal = modal_owner(0);
            crate::ffi::pick_open_file(modal.owner, title, None, filters)
                .ok()
                .flatten()
        }
        #[cfg(not(windows))]
        {
            with_parent_dialog(title, |mut d| {
                for &(label, exts) in filters {
                    d = d.add_filter(label, exts);
                }
                d.pick_file()
            })
        }
    }

    fn pick_save(&mut self, suggested_name: &str) -> Option<PathBuf> {
        let vi = Self::is_locale_vi();
        let title = Self::default_save_title_for(vi);
        let filters = Self::default_save_filters_for(vi);
        self.pick_save_in_dir(title, None, suggested_name, filters)
    }

    fn pick_save_filtered(
        &mut self,
        title: &str,
        suggested_name: &str,
        filters: &[(&str, &[&str])],
    ) -> Option<PathBuf> {
        self.pick_save_in_dir(title, None, suggested_name, filters)
    }

    #[cfg(windows)]
    fn pick_fonts_zip_destination(
        &mut self,
        title: &str,
        suggested_name: &str,
        filter_label: &str,
    ) -> Result<Option<PathBuf>, String> {
        let modal = modal_owner(0);
        crate::ffi::pick_fonts_zip_destination(modal.owner, title, suggested_name, filter_label)
            .map_err(|err| err.to_string())
    }

    fn pick_save_in_dir(
        &mut self,
        title: &str,
        dir: Option<&Path>,
        suggested_name: &str,
        filters: &[(&str, &[&str])],
    ) -> Option<PathBuf> {
        #[cfg(windows)]
        {
            let modal = modal_owner(0);
            crate::ffi::pick_save_file(modal.owner, title, dir, Some(suggested_name), filters, true)
                .ok()
                .flatten()
        }
        #[cfg(not(windows))]
        {
            with_parent_dialog(title, |mut d| {
                if let Some(dir_path) = dir {
                    d = d.set_directory(dir_path);
                }
                d = d.set_file_name(suggested_name);
                for &(label, exts) in filters {
                    d = d.add_filter(label, exts);
                }
                d.save_file()
            })
        }
    }

    fn pick_folder(&mut self) -> Option<PathBuf> {
        self.pick_folder_localized(Self::default_folder_title_for(Self::is_locale_vi()))
    }

    fn pick_folder_localized(&mut self, title: &str) -> Option<PathBuf> {
        #[cfg(windows)]
        {
            let modal = modal_owner(0);
            crate::ffi::pick_folder(modal.owner, title, None)
                .ok()
                .flatten()
        }
        #[cfg(not(windows))]
        {
            with_parent_dialog(title, rfd::FileDialog::pick_folder)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_wgpu::wgpu::rwh::{HasWindowHandle, RawWindowHandle};

    #[test]
    fn w14_p1_file_dialog_owner_hwnd_wrapper_sets_and_clears_win32_parent() {
        assert!(crate::ffi::OwnerHwnd::new(0).is_none());
        let owner = crate::ffi::OwnerHwnd::new(0x1234).expect("nonzero hwnd");
        let handle = owner.window_handle().expect("window handle");
        match handle.as_raw() {
            RawWindowHandle::Win32(win) => assert_eq!(win.hwnd.get(), 0x1234),
            other => panic!("expected Win32 handle, got {other:?}"),
        }
        let prev = file_dialog_owner_hwnd();
        set_file_dialog_owner_hwnd(0x5678);
        assert_eq!(file_dialog_owner_hwnd(), 0x5678);
        set_file_dialog_owner_hwnd(prev);
    }

    #[test]
    fn w16_10_factory_engine_prefs_default_and_propagate_to_native_video() {
        let mut factory = NativeFactory::new();
        assert_eq!(factory.worker_threads(), 0);
        assert!(factory.hw_accel_d3d11va());

        factory.set_worker_threads(6);
        factory.set_hw_accel_d3d11va(false);
        assert_eq!(factory.worker_threads(), 6);
        assert!(!factory.hw_accel_d3d11va());

        let dir = tempfile::tempdir().expect("tempdir");
        let video = NativeVideo::open_track_with_gpu_and_prefs(
            &dir.path().join("missing.mkv"),
            -1,
            &egui::Context::default(),
            String::new(),
            Arc::default(),
            None,
            true,
            (false, 2_048),
            factory.worker_threads(),
            factory.hw_accel_d3d11va(),
        )
        .expect("open video with prefs");
        assert_eq!(video.worker_threads(), 6);
        assert!(!video.hw_accel_d3d11va());
    }

    #[test]
    fn w18_ui_03_probe_audio_tracks_reads_header_without_indexing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let wav_path = dir.path().join("header_probe.wav");
        // Write a valid 48 kHz stereo PCM WAV header + 16 frames cleanly in pure Rust.
        let sample_rate: u32 = 48_000;
        let channels: u16 = 2;
        let bits_per_sample: u16 = 16;
        let num_frames: u32 = 16;
        let data_bytes: u32 = num_frames * u32::from(channels) * u32::from(bits_per_sample / 8);
        let riff_size: u32 = 36 + data_bytes;
        let byte_rate: u32 = sample_rate * u32::from(channels) * u32::from(bits_per_sample / 8);
        let block_align: u16 = channels * (bits_per_sample / 8);
        let mut wav = Vec::with_capacity(44 + data_bytes as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&riff_size.to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&channels.to_le_bytes());
        wav.extend_from_slice(&sample_rate.to_le_bytes());
        wav.extend_from_slice(&byte_rate.to_le_bytes());
        wav.extend_from_slice(&block_align.to_le_bytes());
        wav.extend_from_slice(&bits_per_sample.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_bytes.to_le_bytes());
        wav.resize(44 + data_bytes as usize, 0);
        std::fs::write(&wav_path, &wav).expect("write wav");

        let tracks = probe_audio_tracks(&wav_path).expect("probe_audio_tracks on wav");
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].sample_rate, 48_000);
        assert_eq!(tracks[0].channels, 2);

        let missing = probe_audio_tracks(&dir.path().join("does_not_exist.mkv"));
        assert!(missing.is_err());
    }

    #[test]
    fn opus20_install_native_file_dialog_hook_registers_global_bridge() {
        let prev = ui_dialogs_extra::native_file_dialog_hook();
        install_native_file_dialog_hook();
        assert!(ui_dialogs_extra::native_file_dialog_hook().is_some());
        ui_dialogs_extra::set_native_file_dialog_hook(prev);
    }

    #[test]
    fn w19_t23_native_factory_wires_video_and_audio_provider_preferences() {
        assert_eq!(
            ProviderPreference::from_setting("BestSource"),
            ProviderPreference::BestSource
        );
        assert_eq!(
            ProviderPreference::from_setting("FFmpegSource"),
            ProviderPreference::FfmpegSource
        );
        assert_eq!(
            ProviderPreference::from_setting("ffms2"),
            ProviderPreference::FfmpegSource
        );
        assert_eq!(
            ProviderPreference::from_setting(""),
            ProviderPreference::BestSource
        );

        let mut factory = NativeFactory::new();
        assert_eq!(factory.video_provider(), ProviderPreference::BestSource);
        assert_eq!(factory.audio_provider(), ProviderPreference::BestSource);
        assert_eq!(
            crate::video_player::fast_open_for_video_provider(ProviderPreference::BestSource),
            media::FastOpen::Quick
        );
        assert_eq!(
            crate::video_player::fast_open_for_video_provider(ProviderPreference::FfmpegSource),
            media::FastOpen::Ffms2
        );

        factory.set_video_provider("FFmpegSource");
        factory.set_audio_provider("FFmpegSource");
        assert_eq!(factory.video_provider(), ProviderPreference::FfmpegSource);
        assert_eq!(factory.audio_provider(), ProviderPreference::FfmpegSource);

        let dir = tempfile::tempdir().expect("tempdir");
        let ctx = egui::Context::default();
        let video = NativeVideo::open_track_with_gpu_error_flag_and_provider(
            &dir.path().join("missing.mkv"),
            -1,
            &ctx,
            String::new(),
            Arc::default(),
            None,
            None,
            true,
            (false, 2_048),
            factory.worker_threads(),
            factory.hw_accel_d3d11va(),
            factory.video_provider(),
        )
        .expect("open video with provider");
        assert_eq!(video.video_provider(), ProviderPreference::FfmpegSource);

        let audio = NativeAudio::stream_track_with_options_and_provider(
            &dir.path().join("missing.mkv"),
            -1,
            &ctx,
            NativeAudioControl::new(),
            160,
            0,
            factory.audio_provider(),
        )
        .expect("open audio with provider");
        assert_eq!(audio.audio_provider(), ProviderPreference::FfmpegSource);
    }

    #[test]
    fn w19_p2_glue_media_factory_trait_delegates_video_and_audio_providers() {
        let mut factory = NativeFactory::new();
        {
            let mf: &mut dyn MediaFactory = &mut factory;
            mf.set_video_provider("FFmpegSource");
            mf.set_audio_provider("FFmpegSource");
        }
        assert_eq!(factory.video_provider(), ProviderPreference::FfmpegSource);
        assert_eq!(factory.audio_provider(), ProviderPreference::FfmpegSource);

        {
            let mf: &mut dyn MediaFactory = &mut factory;
            mf.set_video_provider("BestSource");
            mf.set_audio_provider("BestSource");
        }
        assert_eq!(factory.video_provider(), ProviderPreference::BestSource);
        assert_eq!(factory.audio_provider(), ProviderPreference::BestSource);
    }

    #[test]
    fn file_new09_native_file_dialogs_localize_titles_and_filters_for_en_and_vi() {
        for kind in [
            PickKind::Subtitles,
            PickKind::Video,
            PickKind::Audio,
            PickKind::Mkv,
        ] {
            let en_title = NativeFileDialogs::default_open_title_for(kind, false);
            let vi_title = NativeFileDialogs::default_open_title_for(kind, true);
            assert_ne!(en_title, vi_title, "{kind:?} title must differ in VI");
            assert_ne!(NativeFileDialogs::default_open_filters_for(kind, true), []);
        }
        assert_eq!(
            NativeFileDialogs::default_open_filters_for(PickKind::Subtitles, true)[0].0,
            "Tất cả định dạng được hỗ trợ"
        );
        assert_eq!(
            NativeFileDialogs::default_open_filters_for(PickKind::Video, true)[0].0,
            "Mọi định dạng video hỗ trợ"
        );
        assert_eq!(
            NativeFileDialogs::default_open_filters_for(PickKind::Audio, true)[0].0,
            "Mọi định dạng âm thanh / video hỗ trợ"
        );
        assert_eq!(
            NativeFileDialogs::default_save_title_for(true),
            "Lưu phụ đề"
        );
        assert_eq!(
            NativeFileDialogs::default_folder_title_for(true),
            "Chọn thư mục"
        );
        assert!(
            NativeFileDialogs::default_save_filters_for(true)
                .iter()
                .any(|(label, _)| label.contains("Văn bản thuần"))
        );

        let prev = NativeFileDialogs::is_locale_vi();
        NativeFileDialogs::set_locale_tag("vi-VN");
        assert!(NativeFileDialogs::is_locale_vi());
        NativeFileDialogs::set_locale_tag("en-US");
        assert!(!NativeFileDialogs::is_locale_vi());
        NativeFileDialogs::set_locale_vi(prev);
    }
}
