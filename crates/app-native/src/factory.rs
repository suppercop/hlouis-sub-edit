//! Factory + file dialogs wiring the native providers into `app_core::EditorApp`.

use crate::audio::NativeAudio;
use crate::audio_control::NativeAudioControl;
use crate::video::{AudioGate, NativeVideo};
use app_core::media::{
    AudioProvider, AudioTrackEntry, FileDialogs, MediaFactory, PickKind, VideoProvider,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Creates [`NativeVideo`] / [`NativeAudio`] providers.
#[derive(Default)]
pub struct NativeFactory {
    index_preferences: Option<(bool, u64)>,
    gpu: Option<egui_wgpu::RenderState>,
    audio_control: NativeAudioControl,
}

impl NativeFactory {
    /// New factory.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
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

impl MediaFactory for NativeFactory {
    fn set_video_index_preferences(&mut self, preindex: bool, max_mb: u64) {
        self.index_preferences = Some((preindex, max_mb));
    }

    fn open_video(
        &mut self,
        path: &Path,
        ctx: &egui::Context,
        ass_text: String,
    ) -> Result<Box<dyn VideoProvider>, String> {
        let gate = Arc::new(AudioGate::default());
        let video = NativeVideo::open_with_gpu(
            path,
            ctx,
            ass_text,
            Arc::clone(&gate),
            self.gpu.clone(),
            true,
            self.index_preferences.unwrap_or((false, 2_048)),
        )?;
        Ok(Box::new(video))
    }

    fn open_audio(
        &mut self,
        path: &Path,
        ctx: &egui::Context,
    ) -> Result<Box<dyn AudioProvider>, String> {
        Ok(Box::new(NativeAudio::stream_with_control(
            path,
            ctx,
            self.audio_control.clone(),
        )?))
    }

    fn list_audio_tracks(&self, path: &Path) -> Result<Vec<AudioTrackEntry>, String> {
        let tracks = media::list_audio_tracks(path).map_err(|e| e.to_string())?;
        Ok(to_audio_track_entries(tracks))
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
        Ok(Box::new(NativeAudio::stream_track_with_control(
            path,
            track,
            ctx,
            self.audio_control.clone(),
        )?))
    }
}

/// Native Windows file dialogs via `rfd`.
#[derive(Debug, Default)]
pub struct NativeFileDialogs;

impl NativeFileDialogs {
    fn apply_open_filters(d: rfd::FileDialog, kind: PickKind) -> rfd::FileDialog {
        match kind {
            PickKind::Subtitles => d
                .add_filter(
                    "All Supported Types",
                    &[
                        "ass", "ssa", "srt", "sub", "txt", "ttxt", "vtt", "mkv", "mks", "mka",
                    ],
                )
                .add_filter("Advanced Substation Alpha", &["ass"])
                .add_filter("SubStation Alpha", &["ssa"])
                .add_filter("SubRip", &["srt"])
                .add_filter("MicroDVD", &["sub"])
                .add_filter("Plaintext", &["txt"])
                .add_filter("MPEG-4 Timed Text", &["ttxt"])
                .add_filter("WebVTT", &["vtt"])
                .add_filter("Matroska", &["mkv", "mks", "mka"]),
            PickKind::Video => d.add_filter(
                "Video",
                &[
                    "mkv", "mp4", "m4v", "avi", "mov", "webm", "ts", "m2ts", "vob", "wmv", "flv",
                    "mpg", "mpeg", "ogv",
                ],
            ),
            PickKind::Audio => d.add_filter(
                "Audio / video",
                &[
                    "wav", "flac", "mp3", "aac", "m4a", "ogg", "opus", "mka", "ac3", "eac3", "dts",
                    "aiff", "mkv", "mp4",
                ],
            ),
            PickKind::Mkv => d.add_filter("Matroska", &["mkv", "mks", "mka"]),
        }
    }

    fn default_open_title(kind: PickKind) -> &'static str {
        match kind {
            PickKind::Subtitles => "Open subtitles",
            PickKind::Video => "Open video",
            PickKind::Audio => "Open audio",
            PickKind::Mkv => "Open subtitles from video",
        }
    }
}

impl FileDialogs for NativeFileDialogs {
    fn pick_file(&mut self, kind: PickKind) -> Option<PathBuf> {
        let title = Self::default_open_title(kind);
        self.pick_file_localized(kind, title)
    }

    fn pick_file_localized(&mut self, kind: PickKind, title: &str) -> Option<PathBuf> {
        let d = rfd::FileDialog::new().set_title(title);
        Self::apply_open_filters(d, kind).pick_file()
    }

    fn pick_file_with_filters(
        &mut self,
        _kind: PickKind,
        title: &str,
        filters: &[(&str, &[&str])],
    ) -> Option<PathBuf> {
        let mut d = rfd::FileDialog::new().set_title(title);
        for &(label, exts) in filters {
            d = d.add_filter(label, exts);
        }
        d.pick_file()
    }

    fn pick_save(&mut self, suggested_name: &str) -> Option<PathBuf> {
        rfd::FileDialog::new()
            .set_title("Save subtitles")
            .set_file_name(suggested_name)
            .add_filter("Advanced Substation Alpha (*.ass)", &["ass"])
            .add_filter("SubStation Alpha (*.ssa)", &["ssa"])
            .add_filter("SubRip (*.srt)", &["srt"])
            .add_filter("MicroDVD (*.sub)", &["sub"])
            .add_filter("Plaintext (*.txt)", &["txt"])
            .add_filter("MPEG-4 Timed Text (*.ttxt)", &["ttxt"])
            .add_filter("WebVTT (*.vtt)", &["vtt"])
            .add_filter("EBU STL (*.stl)", &["stl"])
            .add_filter("Adobe Encore (*.encore.txt)", &["encore.txt"])
            .add_filter("TranStation (*.transtation.txt)", &["transtation.txt"])
            .save_file()
    }

    fn pick_save_filtered(
        &mut self,
        title: &str,
        suggested_name: &str,
        filters: &[(&str, &[&str])],
    ) -> Option<PathBuf> {
        let mut d = rfd::FileDialog::new()
            .set_title(title)
            .set_file_name(suggested_name);
        for &(label, exts) in filters {
            d = d.add_filter(label, exts);
        }
        d.save_file()
    }

    fn pick_folder(&mut self) -> Option<PathBuf> {
        rfd::FileDialog::new()
            .set_title("Select folder")
            .pick_folder()
    }

    fn pick_folder_localized(&mut self, title: &str) -> Option<PathBuf> {
        rfd::FileDialog::new().set_title(title).pick_folder()
    }
}
