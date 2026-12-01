//! Factory + file dialogs wiring the native providers into `app_core::EditorApp`.

use crate::audio::NativeAudio;
use crate::audio_control::NativeAudioControl;
use crate::video::{AudioGate, NativeVideo};
use app_core::media::{AudioProvider, FileDialogs, MediaFactory, PickKind, VideoProvider};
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
}

/// Native Windows file dialogs via `rfd`.
#[derive(Debug, Default)]
pub struct NativeFileDialogs;

impl FileDialogs for NativeFileDialogs {
    fn pick_file(&mut self, kind: PickKind) -> Option<PathBuf> {
        let d = rfd::FileDialog::new();
        let d = match kind {
            PickKind::Subtitles => d
                .set_title("Open subtitles")
                .add_filter("Subtitles", &["ass", "ssa", "srt"]),
            PickKind::Video => d.set_title("Open video").add_filter(
                "Video",
                &[
                    "mkv", "mp4", "m4v", "avi", "mov", "webm", "ts", "m2ts", "vob", "wmv", "flv",
                    "mpg", "mpeg", "ogv",
                ],
            ),
            PickKind::Audio => d.set_title("Open audio").add_filter(
                "Audio / video",
                &[
                    "wav", "flac", "mp3", "aac", "m4a", "ogg", "opus", "mka", "ac3", "eac3", "dts",
                    "aiff", "mkv", "mp4",
                ],
            ),
            PickKind::Mkv => d
                .set_title("Open subtitles from video")
                .add_filter("Matroska", &["mkv", "mks"]),
        };
        d.pick_file()
    }

    fn pick_save(&mut self, suggested_name: &str) -> Option<PathBuf> {
        rfd::FileDialog::new()
            .set_title("Save subtitles")
            .set_file_name(suggested_name)
            .add_filter("Advanced SubStation Alpha", &["ass"])
            .save_file()
    }
}
