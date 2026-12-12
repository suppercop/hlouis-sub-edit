//! Native Windows providers behind the `app-core` media traits: `BestSource`/`FFMS2` video with
//! an instant first frame and background index, libass subtitle compositing, WASAPI audio output
//! with waveform/spectrum from the real decoded audio, DirectWrite fonts and `rfd` file dialogs.

mod audio;
mod audio_control;
mod factory;
mod ffi;
mod fonts;
mod gpu_preview;
pub mod hdr_surface;
pub mod monitor_hdr;
pub mod reaper;
mod video;
pub mod video_player;

pub use app_core::media::AudioTrackEntry;
pub use audio::NativeAudio;
pub use audio_control::{NativeAudioControl, spatial_mode_to_audio_out};
pub use audio_out::SpatialMode;
pub use factory::{
    NativeFactory, NativeFileDialogs, ProviderPreference, install_native_file_dialog_hook,
    pick_folder_with_owner, probe_audio_tracks, set_file_dialog_owner_hwnd,
    set_file_dialog_sibling_hwnd,
};
pub use fonts::{LibassRenderer, NativeFontProvider};
pub use reaper::shutdown_and_drain;
pub use video::{AudioGate, GateState, NativeVideo};

use app_core::EditorApp;
use ass_core::ScriptFile;
use std::time::Instant;

/// Monotonic wall clock for the playback controller.
pub struct InstantClock(pub Instant);

impl Default for InstantClock {
    fn default() -> Self {
        Self(Instant::now())
    }
}

impl playback::Clock for InstantClock {
    fn now_ns(&self) -> u64 {
        u64::try_from(self.0.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }
}

/// Creates an [`EditorApp`] for `script` with every native provider plugged in. A provider that
/// cannot start (for example no DirectWrite) keeps the pure-Rust fallback and the reason is
/// returned so the caller can show it.
#[must_use]
pub fn native_editor(script: ScriptFile) -> (EditorApp, Vec<String>) {
    native_editor_with_gpu(script, None)
}

/// Creates the native editor with the wgpu preview path when a render state is available.
#[must_use]
pub fn native_editor_with_gpu(
    script: ScriptFile,
    gpu: Option<egui_wgpu::RenderState>,
) -> (EditorApp, Vec<String>) {
    let (app, _ctrl, problems) = native_editor_with_gpu_and_control(script, gpu);
    (app, problems)
}

/// Creates the native editor with the wgpu preview path and returns a [`NativeAudioControl`]
/// handle for live playback speed, 10-band EQ, and volume synchronization with WASAPI output.
#[must_use]
pub fn native_editor_with_gpu_and_control(
    script: ScriptFile,
    gpu: Option<egui_wgpu::RenderState>,
) -> (EditorApp, NativeAudioControl, Vec<String>) {
    native_editor_with_gpu_control_and_error_flag(script, gpu, None)
}

/// Creates the native editor with the wgpu preview path, [`NativeAudioControl`], and an optional
/// shared `wgpu` uncaptured-error latch so `GpuPreview` checks device health without overwriting
/// the host's global `on_uncaptured_error` handler.
#[must_use]
pub fn native_editor_with_gpu_control_and_error_flag(
    script: ScriptFile,
    gpu: Option<egui_wgpu::RenderState>,
    gpu_error_flag: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
) -> (EditorApp, NativeAudioControl, Vec<String>) {
    let mut app = EditorApp::new_without_demo_media(script);
    let mut problems = Vec::new();
    let control = NativeAudioControl::new();
    let mut factory = NativeFactory::with_gpu_and_control(gpu, control.clone());
    factory.set_video_provider(&app.shell.settings.video.provider);
    factory.set_audio_provider(&app.shell.settings.audio.provider);
    if let Some(flag) = gpu_error_flag {
        factory.set_gpu_error_flag(flag);
    }
    app.factory = Some(Box::new(factory));
    app.file_dialogs = Some(Box::new(NativeFileDialogs));
    app.renderer = Box::new(LibassRenderer::default());
    match NativeFontProvider::new() {
        Ok(f) => app.fonts = Box::new(f),
        Err(e) => problems.push(e),
    }
    (app, control, problems)
}
