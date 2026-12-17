//! Persists and restores UI state (audio zoom/volume/mode, layout splitters, video zoom,
//! window geometry, and last-used dialog options) via [`settings::AppSettings::ui_state`].
//!
//! Writes are debounced (`500 ms`) and dispatched to a dedicated background thread so saving
//! settings never blocks the UI thread or adds measurable per-frame overhead.

use crate::EditorApp;
use audio_view::TimelineMarkerIndex;
use dialogs_model::DialogsState;
use edit_ops::SortKey;
use layout::ViewMode;
use settings::{AppSettings, SettingsError, merge_settings_file};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};
use ui_dialogs_extra::{ExportFormat, FramerateTransformMode};
use ui_video::ZoomMode;

const SETTINGS_SAVE_DEBOUNCE: Duration = Duration::from_millis(500);
const SETTINGS_SAVE_DEBOUNCE_NS: u64 = 500_000_000;
const SETTINGS_POLL_INTERVAL_NS: u64 = 200_000_000;

#[derive(Debug, Clone, Copy)]
enum DebounceStamp {
    ClockNs(u64),
    Wall(Instant),
}

impl DebounceStamp {
    fn now(clock_ns: u64) -> Self {
        if clock_ns > 0 {
            Self::ClockNs(clock_ns)
        } else {
            Self::Wall(Instant::now())
        }
    }

    fn expired(self, clock_ns: u64) -> bool {
        match self {
            Self::ClockNs(start) => clock_ns.saturating_sub(start) >= SETTINGS_SAVE_DEBOUNCE_NS,
            Self::Wall(start) => start.elapsed() >= SETTINGS_SAVE_DEBOUNCE,
        }
    }
}

/// Per-app bookkeeping for debounced, off-UI-thread settings persistence.
#[derive(Debug, Default)]
pub(crate) struct UiStatePersistence {
    last_fingerprint: Option<u64>,
    last_poll_ns: u64,
    dirty_since: Option<DebounceStamp>,
    baseline: Option<Box<AppSettings>>,
    writer: Option<SettingsWriter>,
}

struct SaveRequest {
    settings: Box<AppSettings>,
    finished: Option<mpsc::Sender<Result<(), SettingsError>>>,
}

#[derive(Debug)]
struct SettingsWriter {
    path: PathBuf,
    requests: Option<mpsc::Sender<SaveRequest>>,
    errors: mpsc::Receiver<SettingsError>,
    baseline: Arc<Mutex<AppSettings>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl Drop for SettingsWriter {
    fn drop(&mut self) {
        self.requests.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl UiStatePersistence {
    pub(crate) fn reset_baseline(&mut self, settings: &AppSettings) {
        // Join any in-flight writer before resetting baseline so stale saves cannot overwrite.
        self.writer = None;
        self.baseline = Some(Box::new(settings.clone()));
    }

    pub(crate) fn baseline_snapshot(&self) -> AppSettings {
        if let Some(writer) = self.writer.as_ref() {
            return writer
                .baseline
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
        }
        self.baseline.as_deref().cloned().unwrap_or_default()
    }

    pub(crate) fn record_external_save(&mut self, saved: &AppSettings) {
        self.baseline = Some(Box::new(saved.clone()));
        self.dirty_since = None;
        if let Some(writer) = self.writer.as_ref() {
            let mut guard = writer
                .baseline
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            *guard = saved.clone();
        }
    }

    /// Marks the persisted settings as dirty so the next [`EditorApp::poll_persist_ui_state`]
    /// schedules a debounced background save even when `restore_ui_state_from_settings` just ran.
    pub(crate) fn mark_dirty_for_persist(&mut self) {
        self.last_fingerprint = Some(self.last_fingerprint.unwrap_or(0).wrapping_add(1));
    }

    #[allow(clippy::too_many_lines)]
    pub(crate) fn save(
        &mut self,
        path: &Path,
        settings: &AppSettings,
        wait: bool,
    ) -> Result<(), SettingsError> {
        if self
            .writer
            .as_ref()
            .is_some_and(|writer| writer.path != path)
            && let Some(prev) = self.writer.take()
        {
            let latest = Arc::clone(&prev.baseline);
            drop(prev);
            let synced = latest
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            self.baseline = Some(Box::new(synced));
        }
        if self
            .writer
            .as_ref()
            .is_none_or(|writer| writer.path != path)
        {
            let (requests, rx) = mpsc::channel::<SaveRequest>();
            let (error_tx, errors) = mpsc::channel();
            let baseline = Arc::new(Mutex::new(
                self.baseline.as_deref().cloned().unwrap_or_default(),
            ));
            let worker_baseline = Arc::clone(&baseline);
            let dest = path.to_path_buf();
            let handle = thread::Builder::new()
                .name("hlouis-settings-save".to_owned())
                .spawn(move || {
                    while let Ok(mut request) = rx.recv() {
                        let mut waiters = Vec::new();
                        if let Some(tx) = request.finished.take() {
                            waiters.push(tx);
                        }
                        while let Ok(mut newer) = rx.try_recv() {
                            if let Some(tx) = newer.finished.take() {
                                waiters.push(tx);
                            }
                            request.settings = newer.settings;
                        }
                        let base_snapshot = worker_baseline
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .clone();
                        let result = merge_settings_file(&dest, &base_snapshot, &request.settings);
                        if result.is_ok() {
                            *worker_baseline
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner) = *request.settings;
                        }
                        if waiters.is_empty() {
                            if let Err(e) = result
                                && let Err(e) = error_tx.send(e)
                            {
                                eprintln!("could not save settings: {}", e.0);
                            }
                        } else {
                            let err_msg = result.as_ref().err().map(ToString::to_string);
                            for tx in waiters {
                                let res = match &err_msg {
                                    None => Ok(()),
                                    Some(msg) => Err(std::io::Error::other(msg.clone()).into()),
                                };
                                let _ = tx.send(res);
                            }
                        }
                    }
                })?;
            self.writer = Some(SettingsWriter {
                path: path.to_path_buf(),
                requests: Some(requests),
                errors,
                baseline,
                handle: Some(handle),
            });
        }
        let writer = self.writer.as_ref().ok_or_else(writer_disconnected)?;
        let (finished, result) = if wait {
            let (tx, rx) = mpsc::channel();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        let send_res = writer
            .requests
            .as_ref()
            .ok_or_else(writer_disconnected)
            .and_then(|tx| {
                tx.send(SaveRequest {
                    settings: Box::new(settings.clone()),
                    finished,
                })
                .map_err(|_| writer_disconnected())
            });
        if let Err(err) = send_res {
            self.writer = None;
            return Err(err);
        }
        if let Some(result) = result {
            let res = result.recv().map_err(|_| writer_disconnected());
            if res.is_err() {
                self.writer = None;
            }
            res??;
        }
        Ok(())
    }
}

fn writer_disconnected() -> SettingsError {
    std::io::Error::new(std::io::ErrorKind::BrokenPipe, "settings writer stopped").into()
}

#[inline]
fn hash_u64(mut h: u64, v: u64) -> u64 {
    h ^= v;
    h.wrapping_mul(0x0100_0000_01b3)
}

#[inline]
fn hash_f32(h: u64, v: f32) -> u64 {
    hash_u64(h, u64::from(v.to_bits()))
}

#[inline]
fn hash_opt_f32(h: u64, v: Option<f32>) -> u64 {
    match v {
        Some(x) => hash_f32(hash_u64(h, 1), x),
        None => hash_u64(h, 0),
    }
}

#[inline]
fn hash_str(mut h: u64, s: &str) -> u64 {
    for &b in s.as_bytes() {
        h = hash_u64(h, u64::from(b));
    }
    hash_u64(h, 0xFF)
}

#[inline]
fn hash_path_list(mut h: u64, paths: &[std::path::PathBuf]) -> u64 {
    h = hash_u64(h, paths.len() as u64);
    for p in paths {
        h = hash_str(h, &p.to_string_lossy());
    }
    h
}

fn hash_json_value(mut h: u64, val: &serde_json::Value) -> u64 {
    match val {
        serde_json::Value::Null => hash_u64(h, 0),
        serde_json::Value::Bool(b) => hash_u64(hash_u64(h, 1), u64::from(*b)),
        serde_json::Value::Number(n) => {
            h = hash_u64(h, 2);
            if let Some(u) = n.as_u64() {
                hash_u64(h, u)
            } else if let Some(i) = n.as_i64() {
                hash_u64(h, i.cast_unsigned())
            } else if let Some(f) = n.as_f64() {
                hash_u64(h, f.to_bits())
            } else {
                h
            }
        }
        serde_json::Value::String(s) => hash_str(hash_u64(h, 3), s),
        serde_json::Value::Array(arr) => {
            h = hash_u64(hash_u64(h, 4), arr.len() as u64);
            for item in arr {
                h = hash_json_value(h, item);
            }
            h
        }
        serde_json::Value::Object(map) => {
            h = hash_u64(hash_u64(h, 5), map.len() as u64);
            for (k, v) in map {
                h = hash_str(h, k);
                h = hash_json_value(h, v);
            }
            h
        }
    }
}

fn sort_key_to_str(k: SortKey) -> &'static str {
    match k {
        SortKey::Start => "Start",
        SortKey::End => "End",
        SortKey::Style => "Style",
        SortKey::Actor => "Actor",
        SortKey::Effect => "Effect",
        SortKey::Layer => "Layer",
        SortKey::Text => "Text",
    }
}

fn sort_key_from_str(s: &str) -> SortKey {
    match s {
        "End" => SortKey::End,
        "Style" => SortKey::Style,
        "Actor" => SortKey::Actor,
        "Effect" => SortKey::Effect,
        "Layer" => SortKey::Layer,
        "Text" => SortKey::Text,
        _ => SortKey::Start,
    }
}

fn view_mode_to_str(m: ViewMode) -> &'static str {
    match m {
        ViewMode::Full => "",
        ViewMode::VideoAndSubs => "VideoAndSubs",
        ViewMode::AudioAndSubs => "AudioAndSubs",
        ViewMode::SubsOnly => "SubsOnly",
    }
}

fn view_mode_from_str(s: &str) -> ViewMode {
    match s {
        "VideoAndSubs" => ViewMode::VideoAndSubs,
        "AudioAndSubs" => ViewMode::AudioAndSubs,
        "SubsOnly" => ViewMode::SubsOnly,
        _ => ViewMode::Full,
    }
}

#[allow(clippy::struct_excessive_bools)]
struct AudioViewPrefsSnapshot {
    ms_per_px: f64,
    h_zoom: f32,
    v_zoom: f32,
    volume: f32,
    link_zoom_volume: bool,
    spectrum_mode: bool,
    spectrum_scheme: ui_audio::SpectrumColorScheme,
    spectrum_freq_scale: ui_audio::SpectrumFreqScale,
    spectrum_cutoff_hz: f32,
    use_gpu_spectrum: bool,
    karaoke_mode: bool,
    auto_commit: bool,
    auto_next: bool,
    auto_scroll: bool,
    auto_snap_keyframes: bool,
    snap_to_lines: bool,
    snap_distance_px: f32,
    toolbar_height: f32,
    wheel_default_zoom: bool,
    lock_scroll_on_cursor: bool,
    left_drag_moves_end: bool,
    inactive_lines_mode: u8,
    include_commented_inactive: bool,
    draw_keyframes_dialogue: bool,
    draw_keyframes_karaoke: bool,
    draw_cursor_time: bool,
    draw_video_position: bool,
    vad_segments: Vec<timing_controller::SpeechSegment>,
}

impl AudioViewPrefsSnapshot {
    #[inline]
    fn capture(audio: &mut ui_audio::AudioPanelState) -> Self {
        Self {
            ms_per_px: audio.viewport.ms_per_px,
            h_zoom: audio.h_zoom,
            v_zoom: audio.v_zoom,
            volume: audio.volume,
            link_zoom_volume: audio.link_zoom_volume,
            spectrum_mode: audio.spectrum_mode,
            spectrum_scheme: audio.spectrum_scheme,
            spectrum_freq_scale: audio.spectrum_freq_scale,
            spectrum_cutoff_hz: audio.spectrum_cutoff_hz,
            use_gpu_spectrum: audio.use_gpu_spectrum,
            karaoke_mode: audio.karaoke_mode,
            auto_commit: audio.auto_commit,
            auto_next: audio.auto_next,
            auto_scroll: audio.auto_scroll,
            auto_snap_keyframes: audio.auto_snap_keyframes,
            snap_to_lines: audio.snap_to_lines,
            snap_distance_px: audio.snap_distance_px,
            toolbar_height: audio.toolbar_height,
            wheel_default_zoom: audio.wheel_default_zoom,
            lock_scroll_on_cursor: audio.lock_scroll_on_cursor,
            left_drag_moves_end: audio.left_drag_moves_end,
            inactive_lines_mode: audio.inactive_lines_mode,
            include_commented_inactive: audio.include_commented_inactive,
            draw_keyframes_dialogue: audio.draw_keyframes_dialogue,
            draw_keyframes_karaoke: audio.draw_keyframes_karaoke,
            draw_cursor_time: audio.draw_cursor_time,
            draw_video_position: audio.draw_video_position,
            vad_segments: std::mem::take(&mut audio.vad_segments),
        }
    }

    #[inline]
    fn restore(self, audio: &mut ui_audio::AudioPanelState) {
        audio.viewport.ms_per_px = self.ms_per_px;
        audio.h_zoom = self.h_zoom;
        audio.v_zoom = self.v_zoom;
        audio.volume = self.volume;
        audio.link_zoom_volume = self.link_zoom_volume;
        audio.spectrum_mode = self.spectrum_mode;
        audio.spectrum_scheme = self.spectrum_scheme;
        audio.spectrum_freq_scale = self.spectrum_freq_scale;
        audio.spectrum_cutoff_hz = self.spectrum_cutoff_hz;
        audio.use_gpu_spectrum = self.use_gpu_spectrum;
        audio.karaoke_mode = self.karaoke_mode;
        audio.auto_commit = self.auto_commit;
        audio.auto_next = self.auto_next;
        audio.auto_scroll = self.auto_scroll;
        audio.auto_snap_keyframes = self.auto_snap_keyframes;
        audio.snap_to_lines = self.snap_to_lines;
        audio.snap_distance_px = self.snap_distance_px;
        audio.toolbar_height = self.toolbar_height;
        audio.wheel_default_zoom = self.wheel_default_zoom;
        audio.lock_scroll_on_cursor = self.lock_scroll_on_cursor;
        audio.left_drag_moves_end = self.left_drag_moves_end;
        audio.inactive_lines_mode = self.inactive_lines_mode;
        audio.include_commented_inactive = self.include_commented_inactive;
        audio.draw_keyframes_dialogue = self.draw_keyframes_dialogue;
        audio.draw_keyframes_karaoke = self.draw_keyframes_karaoke;
        audio.draw_cursor_time = self.draw_cursor_time;
        audio.draw_video_position = self.draw_video_position;
        audio.vad_segments = self.vad_segments;
    }
}

impl EditorApp {
    /// Detaches the active audio source without resetting the user's audio zoom sliders,
    /// volume, spectrum/waveform mode, GPU spectrum flag, Wave 16 prefs, or VAD segments.
    pub(crate) fn detach_audio_preserving_view_prefs(&mut self) {
        let snap = AudioViewPrefsSnapshot::capture(&mut self.shell.audio);
        self.shell.detach_audio();
        snap.restore(&mut self.shell.audio);
    }

    /// Attaches an audio source without resetting the user's audio zoom sliders, volume,
    /// spectrum/waveform mode, GPU spectrum flag, Wave 16 prefs, or VAD segments.
    pub(crate) fn attach_audio_preserving_view_prefs(
        &mut self,
        duration_ms: i64,
        markers: TimelineMarkerIndex,
    ) {
        let snap = AudioViewPrefsSnapshot::capture(&mut self.shell.audio);
        self.shell.attach_audio(duration_ms, markers);
        snap.restore(&mut self.shell.audio);
    }

    /// Initializes the baseline UI-state fingerprint right after constructing [`EditorApp`].
    pub(crate) fn init_ui_state_fingerprint(&mut self) {
        self.ui_state_persist.last_fingerprint = Some(self.compute_ui_state_fingerprint());
    }

    fn hash_dialog_and_export_state(&self, mut h: u64) -> u64 {
        let d = &self.shell.dialogs.models;
        h = hash_u64(h, u64::from(d.shift_times.time_cs));
        h = hash_u64(h, u64::from(d.shift_times.frames));
        h = hash_u64(h, d.shift_times.mode as u64);
        h = hash_u64(h, d.shift_times.direction as u64);
        h = hash_u64(h, u64::from(d.tpp.enable_lead_in));
        h = hash_u64(h, u64::from(d.tpp.lead_in_ms));
        h = hash_u64(h, u64::from(d.tpp.enable_lead_out));
        h = hash_u64(h, u64::from(d.tpp.lead_out_ms));
        h = hash_u64(h, u64::from(d.tpp.enable_adjacent));
        h = hash_u64(h, u64::from(d.tpp.enable_keyframes));
        h = hash_u64(h, u64::from(d.resample.dest_x));
        h = hash_u64(h, u64::from(d.resample.dest_y));
        h = hash_u64(h, d.resample.ar_mode as u64);
        h = hash_str(h, &d.find_replace.query);
        h = hash_str(h, &d.find_replace.replacement);
        h = hash_u64(h, u64::from(d.find_replace.case_sensitive));
        h = hash_u64(h, u64::from(d.find_replace.use_regex));

        let s = &self.shell.sort_dialog;
        h = hash_str(h, sort_key_to_str(s.key));
        h = hash_u64(h, u64::from(s.reverse));
        h = hash_u64(h, u64::from(s.selected_only));

        let ex = &self.shell.export_dialog.options;
        h = hash_u64(h, ex.format as u64);
        h = hash_u64(h, u64::from(ex.framerate.enabled));
        h = hash_u64(h, ex.framerate.mode as u64);
        h = hash_u64(h, ex.framerate.input_fps.to_bits());
        h = hash_u64(h, ex.framerate.output_fps.to_bits());
        h = hash_u64(h, u64::from(ex.framerate.reverse));
        h = hash_u64(h, u64::from(ex.clean_info.enabled));
        h = hash_u64(h, u64::from(ex.clean_info.strip_project_garbage));
        h = hash_u64(h, u64::from(ex.clean_info.strip_extra_info_keys));
        h = hash_u64(h, u64::from(ex.clean_info.strip_unused_styles));
        h = hash_u64(h, u64::from(ex.clean_info.strip_comments));
        h
    }

    /// Computes a zero-allocation FNV-1a fingerprint of all persisted UI state fields.
    pub(crate) fn compute_ui_state_fingerprint(&self) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        h = self.hash_audio_video_layout_fingerprint(h);
        h = self.hash_preferences_fingerprint(h);
        h = self.hash_ui_and_paths_fingerprint(h);
        h = self.hash_dialog_and_export_state(h);
        h
    }

    fn hash_audio_video_layout_fingerprint(&self, mut h: u64) -> u64 {
        let aud = &self.shell.audio;
        h = hash_u64(h, aud.viewport.ms_per_px.to_bits());
        h = hash_f32(h, aud.h_zoom);
        h = hash_f32(h, aud.v_zoom);
        h = hash_f32(h, aud.volume);
        h = hash_u64(h, u64::from(aud.link_zoom_volume));
        h = hash_u64(h, u64::from(aud.spectrum_mode));
        h = hash_u64(h, u64::from(aud.spectrum_freq_scale.as_u8()));
        h = hash_u64(h, u64::from(aud.auto_commit));
        h = hash_u64(h, u64::from(aud.auto_snap_keyframes));
        h = hash_u64(h, u64::from(aud.snap_to_lines));
        h = hash_f32(h, aud.snap_distance_px);
        h = hash_u64(h, u64::from(aud.auto_scroll));
        h = hash_u64(h, u64::from(aud.auto_next));
        h = hash_u64(h, u64::from(self.shell.settings.general.save_on_close));

        let lay = &self.shell.layout_state;
        h = hash_f32(h, lay.top_height_ratio);
        h = hash_f32(h, lay.video_width_ratio);
        h = hash_f32(h, lay.audio_height_ratio);
        h = hash_str(h, view_mode_to_str(lay.mode));
        for &w in &self.shell.grid.column_widths {
            h = hash_f32(h, w);
        }

        let vid = &self.shell.video;
        h = hash_u64(h, u64::from(vid.zoom_mode == ZoomMode::Fit));
        h = hash_u64(h, u64::from(vid.zoom_tenths));
        h = hash_u64(h, vid.playback_speed.to_bits());
        h
    }

    fn hash_preferences_fingerprint(&self, mut h: u64) -> u64 {
        let app_s = &self.shell.settings;
        h = hash_u64(h, app_s.playback_speed.to_bits());
        h = hash_u64(h, app_s.appearance.theme_mode as u64);
        h = hash_u64(h, u64::from(app_s.appearance.eye_comfort_strength));
        h = hash_u64(h, u64::from(app_s.appearance.eye_comfort_schedule_enabled));
        h = hash_u64(h, u64::from(app_s.appearance.eye_comfort_from_min));
        h = hash_u64(h, u64::from(app_s.appearance.eye_comfort_to_min));
        h = hash_u64(h, u64::from(app_s.appearance.show_performance_overlay));
        h = hash_u64(h, u64::from(app_s.appearance.grid_font_size));
        h = hash_u64(h, u64::from(app_s.appearance.edit_box_font_size));
        h = hash_str(h, &app_s.appearance.grid_font_face);
        h = hash_str(h, &app_s.appearance.edit_box_font_face);
        h = hash_u64(h, u64::from(app_s.audio_eq_enabled));
        h = hash_str(h, &app_s.audio_eq_active_preset);
        for &band in &app_s.audio_eq_bands_db {
            h = hash_f32(h, band);
        }
        h = hash_u64(h, app_s.audio_eq_profiles.len() as u64);
        for prof in &app_s.audio_eq_profiles {
            h = hash_str(h, &prof.name);
            for &band in &prof.bands_db {
                h = hash_f32(h, band);
            }
        }
        h = hash_u64(h, app_s.audio.spatial_mode as u64);
        h = hash_u64(h, u64::from(app_s.audio.spatial_audio));
        h = hash_u64(h, u64::from(app_s.audio.auto_commit));
        h = hash_u64(h, u64::from(app_s.audio.auto_focus));
        h = hash_u64(h, u64::from(app_s.audio.smart_timing));
        h = hash_u64(h, u64::from(app_s.audio.spectrum_freq_scale));
        h = hash_u64(h, u64::from(app_s.audio.spectrum_quality));
        h = hash_u64(h, app_s.audio.spectrum_cutoff.cast_unsigned());
        h = hash_u64(h, u64::from(app_s.audio.auto_snap_keyframes));
        h = hash_u64(h, u64::from(app_s.audio.snap_to_lines));
        h = hash_u64(h, u64::from(app_s.audio.snap_distance_px));
        h = hash_u64(h, app_s.video.hdr_mode as u64);
        h = hash_u64(h, app_s.video.deinterlace_mode as u64);
        h = hash_u64(h, u64::from(app_s.video.default_zoom_idx));
        h = hash_u64(h, app_s.video.fast_jump_step.cast_unsigned());
        h = hash_u64(h, u64::from(app_s.video.check_script_res));
        h = hash_u64(h, u64::from(app_s.video.idle_preindex_siblings));
        h = hash_u64(h, app_s.video.index_cache_max_mb);
        h = hash_u64(h, app_s.video.frame_cache_max_mb);
        h = hash_u64(h, u64::from(app_s.video.detached_video));
        h = hash_u64(h, u64::from(app_s.video.detached_video_x.cast_unsigned()));
        h = hash_u64(h, u64::from(app_s.video.detached_video_y.cast_unsigned()));
        h = hash_u64(h, u64::from(app_s.video.detached_video_w));
        h = hash_u64(h, u64::from(app_s.video.detached_video_h));
        h = hash_u64(h, app_s.timing.default_duration_ms.cast_unsigned());
        h = hash_u64(h, u64::from(app_s.timing.enable_lead_in));
        h = hash_u64(h, u64::from(app_s.timing.enable_lead_out));
        h = hash_u64(h, u64::from(app_s.timing.enable_adjacent));
        h = hash_u64(h, u64::from(app_s.timing.enable_keyframe));
        h = hash_u64(h, app_s.timing.adjacent_threshold_ms.cast_unsigned());
        h = hash_u64(h, app_s.timing.adjacent_bias.to_bits());
        h = hash_u64(h, app_s.timing.key_start_before.cast_unsigned());
        h = hash_u64(h, app_s.timing.key_start_after.cast_unsigned());
        h = hash_u64(h, app_s.timing.key_end_before.cast_unsigned());
        h = hash_u64(h, app_s.timing.key_end_after.cast_unsigned());
        h = hash_u64(h, u64::from(app_s.general.max_recent_files));
        h = hash_u64(h, u64::from(app_s.general.save_on_close));
        h = hash_u64(h, u64::from(app_s.general.check_for_updates));
        h = hash_u64(h, u64::from(app_s.advanced.worker_threads));
        h = hash_u64(h, u64::from(app_s.advanced.hardware_decode));
        h = hash_u64(h, app_s.advanced.log_max_entries as u64);
        h
    }

    fn hash_ui_and_paths_fingerprint(&self, mut h: u64) -> u64 {
        let app_s = &self.shell.settings;
        let ui_st = &app_s.ui_state;
        h = hash_opt_f32(h, ui_st.window_width);
        h = hash_opt_f32(h, ui_st.window_height);
        h = hash_opt_f32(h, ui_st.window_x);
        h = hash_opt_f32(h, ui_st.window_y);
        h = hash_u64(h, u64::from(ui_st.window_maximized));
        h = hash_u64(h, ui_st.recent_video_for_sub.len() as u64);
        for (k, v) in &ui_st.recent_video_for_sub {
            h = hash_str(h, k);
            h = hash_str(h, v);
        }
        h = hash_u64(h, ui_st.recent_line_filter_for_sub.len() as u64);
        for (k, v) in &ui_st.recent_line_filter_for_sub {
            h = hash_str(h, k);
            h = hash_str(h, v);
        }
        h = hash_u64(h, self.shell.settings.unknown.len() as u64);
        for (k, v) in &self.shell.settings.unknown {
            h = hash_str(h, k);
            h = hash_json_value(h, v);
        }

        h = hash_u64(
            h,
            u64::from(self.shell.file_menu.suppress_non_ass_save_notice),
        );
        for p in &self.shell.file_menu.recent_files {
            h = hash_str(h, &p.to_string_lossy());
        }
        h = hash_path_list(h, &self.shell.file_menu.recent_videos);
        h = hash_path_list(h, &self.shell.file_menu.recent_timecodes);
        h = hash_path_list(h, &self.shell.file_menu.recent_keyframes);
        h = hash_path_list(h, &self.shell.file_menu.recent_audios);
        h = hash_str(h, &self.shell.settings.general.language);
        h = hash_u64(h, u64::from(app_s.general.undo_levels));
        h = hash_u64(h, u64::from(app_s.general.undo_memory_mb));
        h = hash_u64(h, app_s.audio.lead_in_ms.cast_unsigned());
        h = hash_u64(h, app_s.audio.lead_out_ms.cast_unsigned());
        h = hash_u64(h, u64::from(app_s.audio.medusa_hotkeys));
        h = hash_u64(h, u64::from(app_s.spellcheck.enabled));
        h = hash_str(h, &app_s.spellcheck.language);
        h = hash_str(h, &app_s.spellcheck.tone_style);
        if let Some(ref dd) = app_s.spellcheck.dict_dir {
            h = hash_u64(h, 1);
            h = hash_str(h, dd);
        } else {
            h = hash_u64(h, 0);
        }
        h = hash_u64(h, app_s.spellcheck.user_dictionary.len() as u64);
        for w in &app_s.spellcheck.user_dictionary {
            h = hash_str(h, w);
        }
        h = hash_u64(h, u64::from(app_s.video.scene_detection));
        h = hash_u64(h, u64::from(app_s.interface.show_toolbar));
        h = hash_u64(h, u64::from(app_s.interface.show_video));
        h = hash_u64(h, u64::from(app_s.interface.show_audio));
        h = hash_u64(h, u64::from(app_s.interface.show_col_actor));
        h = hash_u64(h, u64::from(app_s.interface.show_col_effect));
        h = hash_u64(h, u64::from(app_s.interface.show_col_cps));
        h = hash_u64(h, u64::from(app_s.interface.show_col_margins));
        h = hash_u64(h, u64::from(app_s.interface.show_col_layer));
        h = hash_u64(h, u64::from(app_s.interface.hide_overrides_mode));
        h = hash_u64(h, app_s.interface.hidden_tag_marker as u64);
        h = hash_u64(h, u64::from(app_s.interface.hide_karaoke_only_markers));
        h = hash_str(h, &app_s.paths.autosave_dir);
        h = hash_str(h, &app_s.paths.autobackup_dir);
        h = hash_str(h, &app_s.paths.styles_catalog_dir);
        h = hash_u64(h, u64::from(app_s.autosave.on_every_change));
        h = hash_u64(h, u64::from(app_s.autosave.backup_enabled));
        h = hash_u64(h, ui_st.layout_presets.len() as u64);
        for p in &ui_st.layout_presets {
            h = hash_str(h, &p.name);
            h = hash_str(h, &p.mode);
            h = hash_f32(h, p.top_height_ratio);
            h = hash_f32(h, p.video_width_ratio);
            h = hash_f32(h, p.audio_height_ratio);
            h = hash_u64(h, u64::from(p.detached_video));
        }
        h = hash_u64(h, self.shell.commands.custom_bindings_hash());
        let auto = &self.shell.settings.autosave;
        h = hash_u64(h, u64::from(auto.enabled));
        h = hash_u64(h, auto.interval_seconds);
        h = hash_u64(h, auto.keep_count as u64);
        h = hash_u64(h, u64::from(auto.max_age_days));
        h
    }

    fn export_format_from_str(s: &str) -> ExportFormat {
        match s {
            s if s.eq_ignore_ascii_case("Srt") => ExportFormat::Srt,
            s if s.eq_ignore_ascii_case("Ssa") => ExportFormat::Ssa,
            s if s.eq_ignore_ascii_case("MicroDvd") => ExportFormat::MicroDvd,
            s if s.eq_ignore_ascii_case("PlainText") => ExportFormat::PlainText,
            s if s.eq_ignore_ascii_case("Ttxt") => ExportFormat::Ttxt,
            s if s.eq_ignore_ascii_case("WebVtt") => ExportFormat::WebVtt,
            s if s.eq_ignore_ascii_case("EbuStl") => ExportFormat::EbuStl,
            s if s.eq_ignore_ascii_case("Encore") => ExportFormat::Encore,
            s if s.eq_ignore_ascii_case("TranStation") => ExportFormat::TranStation,
            _ => ExportFormat::Ass,
        }
    }

    fn restore_export_options(&mut self) {
        let u = &self.shell.settings.ui_state;
        let ex = &mut self.shell.export_dialog.options;
        ex.format = Self::export_format_from_str(&u.export_format);
        ex.framerate.enabled = u.export_fps_enabled;
        ex.framerate.mode = if u.export_fps_mode.eq_ignore_ascii_case("VfrToCfr") {
            FramerateTransformMode::VfrToCfr
        } else if u.export_fps_mode.eq_ignore_ascii_case("CfrToVfr") {
            FramerateTransformMode::CfrToVfr
        } else {
            FramerateTransformMode::CfrToCfr
        };
        if u.export_input_fps.is_finite() && u.export_input_fps > 0.0 {
            ex.framerate.input_fps = u.export_input_fps;
        }
        if u.export_output_fps.is_finite() && u.export_output_fps > 0.0 {
            ex.framerate.output_fps = u.export_output_fps;
        }
        ex.framerate.reverse = u.export_fps_reverse;
        ex.clean_info.enabled = u.export_clean_enabled;
        ex.clean_info.strip_project_garbage = u.export_strip_garbage;
        ex.clean_info.strip_extra_info_keys = u.export_strip_extra_info;
        ex.clean_info.strip_unused_styles = u.export_strip_unused_styles;
        ex.clean_info.strip_comments = u.export_strip_comments;
    }

    /// Restores all persisted UI state from `self.shell.settings.ui_state` onto the live shell.
    #[allow(clippy::too_many_lines)]
    pub fn restore_ui_state_from_settings(&mut self) {
        let show_video_pref = self.shell.settings.interface.show_video;
        let show_audio_pref = self.shell.settings.interface.show_audio;
        let u = &self.shell.settings.ui_state;
        let ms_per_px = u.audio_h_zoom_ms_per_px.clamp(
            ui_audio::AEGISUB_MIN_MS_PER_PX,
            ui_audio::AEGISUB_MAX_MS_PER_PX,
        );
        self.shell.audio.viewport.ms_per_px = ms_per_px;
        self.shell.audio.h_zoom = u.audio_h_zoom.map_or_else(
            || ui_audio::ms_per_px_to_h_zoom(ms_per_px),
            |hz| hz.clamp(0.1, 24.0),
        );
        self.shell.audio.v_zoom = u.audio_v_zoom.clamp(0.1, 8.0);
        self.shell.audio.volume = u.audio_volume.clamp(0.0, 2.0);
        self.shell.audio.link_zoom_volume = u.audio_link_zoom_volume;
        self.shell.audio.spectrum_mode = u.audio_spectrum_mode;
        self.shell
            .audio
            .set_spectrum_quality(self.shell.settings.audio.spectrum_quality);
        if let Some(mode) = self.shell.settings.unknown_bool("audio_karaoke_mode") {
            self.shell.audio.karaoke_mode = mode;
        }
        if let Some(auto_next) = self.shell.settings.unknown_bool("audio_auto_next") {
            self.shell.audio.auto_next = auto_next;
            self.shell.dialogue_timing.config.go_to_next_on_commit = auto_next;
        }
        self.shell.show_main_toolbar = self.shell.settings.interface.show_toolbar;

        self.shell.layout_state.top_height_ratio = u.top_height_ratio.clamp(0.15, 0.88);
        self.shell.layout_state.video_width_ratio = u.video_width_ratio.clamp(0.15, 0.88);
        self.shell.layout_state.audio_height_ratio = u.audio_height_ratio.clamp(0.15, 0.88);
        self.shell.layout_state.mode = if u.layout_view_mode.trim().is_empty() {
            match (show_video_pref, show_audio_pref) {
                (true, true) => ViewMode::Full,
                (true, false) => ViewMode::VideoAndSubs,
                (false, true) => ViewMode::AudioAndSubs,
                (false, false) => ViewMode::SubsOnly,
            }
        } else {
            view_mode_from_str(&u.layout_view_mode)
        };
        if let Some(widths) = u.grid_column_widths {
            let mut sanitized = widths.map(|w| {
                if w.is_finite() {
                    w.clamp(18.0, 2000.0)
                } else {
                    80.0
                }
            });
            // Migrate untouched legacy [Style, Actor, Effect] = [82.8, 84.0, 84.0] defaults
            // to [78.66, 78.66, 78.66] while leaving any user-customized column widths intact.
            if (sanitized[5] - 82.8).abs() < 0.05
                && (sanitized[6] - 84.0).abs() < 0.05
                && (sanitized[7] - 84.0).abs() < 0.05
            {
                sanitized[5] = 78.66;
                sanitized[6] = 78.66;
                sanitized[7] = 78.66;
            }
            // Migrate untouched legacy [MarginL, MarginR, MarginV] = [38.0, 38.0, 38.0] defaults
            // to [42.0, 42.0, 42.0] while leaving any user-customized margin column widths intact.
            if (sanitized[8] - 38.0).abs() < 0.05
                && (sanitized[9] - 38.0).abs() < 0.05
                && (sanitized[10] - 38.0).abs() < 0.05
            {
                sanitized[8] = 42.0;
                sanitized[9] = 42.0;
                sanitized[10] = 42.0;
            }
            self.shell.grid.column_widths = sanitized;
        }

        self.shell.video.zoom_mode = if u.video_zoom_fit {
            ZoomMode::Fit
        } else {
            ZoomMode::Fixed
        };
        self.shell.video.zoom_tenths = u.video_zoom_tenths.clamp(
            settings::MIN_VIDEO_ZOOM_TENTHS,
            settings::MAX_VIDEO_ZOOM_TENTHS,
        );

        if let Some(ref raw) = u.dialogs_json
            && let Ok(restored) = DialogsState::load_json(raw)
        {
            self.shell.dialogs.models = restored;
        }

        self.shell.sort_dialog.key = sort_key_from_str(&u.sort_key);
        self.shell.sort_dialog.reverse = u.sort_reverse;
        self.shell.sort_dialog.selected_only = u.sort_selected_only;
        self.shell.video.playback_speed = self.shell.settings.playback_speed;
        self.shell.apply_layout_presets_from_settings();

        {
            let v = &self.shell.settings.video;
            let dv = &mut self.shell.layout_state.detached_video;
            dv.detached = v.detached_video;
            let raw_x = v.detached_video_x as f32;
            let raw_y = v.detached_video_y as f32;
            if raw_x.is_finite() && raw_x > -30_000.0 {
                dv.x = raw_x;
            }
            if raw_y.is_finite() && raw_y > -30_000.0 {
                dv.y = raw_y;
            }
            dv.w = (v.detached_video_w as f32).max(240.0);
            dv.h = (v.detached_video_h as f32).max(180.0);
        }

        self.restore_recent_and_hotkey_overrides();
        self.restore_export_options();

        self.ui_state_persist.last_fingerprint = Some(self.compute_ui_state_fingerprint());
        self.ui_state_persist.dirty_since = None;
    }

    fn restore_recent_and_hotkey_overrides(&mut self) {
        let max_recent = self.shell.settings.general.clamped_max_recent_files();
        let u = &self.shell.settings.ui_state;
        self.shell.file_menu.recent_videos = u
            .recent_videos
            .iter()
            .filter(|s| !s.starts_with("?dummy:"))
            .take(max_recent)
            .map(PathBuf::from)
            .collect();
        self.shell.file_menu.recent_timecodes = u
            .recent_timecodes
            .iter()
            .take(max_recent)
            .map(PathBuf::from)
            .collect();
        self.shell.file_menu.recent_keyframes = u
            .recent_keyframes
            .iter()
            .take(max_recent)
            .map(PathBuf::from)
            .collect();
        self.shell.file_menu.recent_audios = u
            .recent_audios
            .iter()
            .take(max_recent)
            .map(PathBuf::from)
            .collect();
        if let Some(arr) = self
            .shell
            .settings
            .unknown
            .get("file_menu_recent_files")
            .and_then(|v| v.as_array())
        {
            self.shell.file_menu.recent_files = arr
                .iter()
                .filter_map(|v| v.as_str().map(PathBuf::from))
                .take(max_recent)
                .collect();
        }
        if let Some(sup) = self
            .shell
            .settings
            .unknown
            .get("suppress_non_ass_save_notice")
            .and_then(serde_json::Value::as_bool)
        {
            self.shell.file_menu.suppress_non_ass_save_notice = sup;
        }
        if let Some(hk_json) = self
            .shell
            .settings
            .unknown
            .get("custom_hotkeys_json")
            .and_then(serde_json::Value::as_str)
        {
            let _ = self
                .shell
                .commands
                .replace_from_aegisub_hotkey_json(hk_json);
        } else {
            self.shell.commands.reset_to_defaults();
        }
    }

    /// Flushes active custom hotkey overrides from `shell.commands` into
    /// `shell.settings.unknown["custom_hotkeys_json"]` (removing the key when all defaults).
    pub fn sync_custom_hotkeys_into_settings(&mut self) {
        if self.shell.commands.has_custom_bindings() {
            let hk_json = self.shell.commands.export_aegisub_hotkeys_json();
            self.shell.settings.unknown.insert(
                "custom_hotkeys_json".to_owned(),
                serde_json::Value::String(hk_json),
            );
        } else {
            self.shell.settings.unknown.remove("custom_hotkeys_json");
        }
    }

    /// Snapshots live UI state into `self.shell.settings.ui_state`.
    pub fn snapshot_ui_state_into_settings(&mut self) {
        self.shell.sync_layout_presets_to_settings();
        let dialogs_val = self.shell.dialogs.models.save_json().ok();
        if self.shell.settings.unknown_bool("audio_auto_next") != Some(self.shell.audio.auto_next) {
            self.shell
                .settings
                .set_unknown_bool("audio_auto_next", self.shell.audio.auto_next);
        }
        self.shell.settings.playback_speed = self.shell.video.playback_speed;
        let default_col_widths = ui_grid::SubtitleGridState::default().column_widths;
        let u = &mut self.shell.settings.ui_state;
        u.audio_h_zoom_ms_per_px = self.shell.audio.viewport.ms_per_px.clamp(0.5, 120.0);
        u.audio_h_zoom = Some(self.shell.audio.h_zoom.clamp(0.1, 24.0));
        u.audio_v_zoom = self.shell.audio.v_zoom;
        u.audio_volume = self.shell.audio.volume;
        u.audio_link_zoom_volume = self.shell.audio.link_zoom_volume;
        u.audio_spectrum_mode = self.shell.audio.spectrum_mode;
        self.shell.settings.audio.spectrum = self.shell.audio.spectrum_mode;
        self.shell.settings.audio.spectrum_freq_scale =
            self.shell.audio.spectrum_freq_scale.as_u8();
        self.shell.settings.audio.auto_commit = self.shell.audio.auto_commit;
        self.shell.settings.audio.auto_snap_keyframes = self.shell.audio.auto_snap_keyframes;
        self.shell.settings.audio.snap_to_lines = self.shell.audio.snap_to_lines;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        {
            self.shell.settings.audio.snap_distance_px =
                self.shell.audio.snap_distance_px.round().max(0.0) as u32;
        }
        let u = &mut self.shell.settings.ui_state;

        u.top_height_ratio = self.shell.layout_state.top_height_ratio;
        u.video_width_ratio = self.shell.layout_state.video_width_ratio;
        u.audio_height_ratio = self.shell.layout_state.audio_height_ratio;
        view_mode_to_str(self.shell.layout_state.mode).clone_into(&mut u.layout_view_mode);
        let cur_widths = self.shell.grid.column_widths;
        if u.grid_column_widths.is_some()
            || cur_widths.map(f32::to_bits) != default_col_widths.map(f32::to_bits)
        {
            u.grid_column_widths = Some(cur_widths);
        }

        u.video_zoom_fit = self.shell.video.zoom_mode == ZoomMode::Fit;
        u.video_zoom_tenths = self.shell.video.zoom_tenths.clamp(
            settings::MIN_VIDEO_ZOOM_TENTHS,
            settings::MAX_VIDEO_ZOOM_TENTHS,
        );

        let dv = self.shell.layout_state.detached_video;
        self.shell.settings.video.detached_video = dv.detached;
        if dv.x.is_finite() && dv.x > -30_000.0 {
            #[allow(clippy::cast_possible_truncation)]
            {
                self.shell.settings.video.detached_video_x = dv.x.round() as i32;
            }
        }
        if dv.y.is_finite() && dv.y > -30_000.0 {
            #[allow(clippy::cast_possible_truncation)]
            {
                self.shell.settings.video.detached_video_y = dv.y.round() as i32;
            }
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        {
            self.shell.settings.video.detached_video_w = dv.w.round().max(240.0) as u32;
            self.shell.settings.video.detached_video_h = dv.h.round().max(180.0) as u32;
        }
        let u = &mut self.shell.settings.ui_state;

        // Keep `dialogs_json` as `None` on fresh default instances that never changed dialog state,
        // so exiting without opening dialogs never clobbers another instance's saved dialog state.
        if u.dialogs_json.is_some() || dialogs_val != DialogsState::default().save_json().ok() {
            u.dialogs_json = dialogs_val;
        }

        sort_key_to_str(self.shell.sort_dialog.key).clone_into(&mut u.sort_key);
        u.sort_reverse = self.shell.sort_dialog.reverse;
        u.sort_selected_only = self.shell.sort_dialog.selected_only;

        let ex = &self.shell.export_dialog.options;
        u.export_format = match ex.format {
            ExportFormat::Ass => "Ass".to_owned(),
            ExportFormat::Srt => "Srt".to_owned(),
            ExportFormat::Ssa => "Ssa".to_owned(),
            ExportFormat::MicroDvd => "MicroDvd".to_owned(),
            ExportFormat::PlainText => "PlainText".to_owned(),
            ExportFormat::Ttxt => "Ttxt".to_owned(),
            ExportFormat::WebVtt => "WebVtt".to_owned(),
            ExportFormat::EbuStl => "EbuStl".to_owned(),
            ExportFormat::Encore => "Encore".to_owned(),
            ExportFormat::TranStation => "TranStation".to_owned(),
        };
        u.export_fps_enabled = ex.framerate.enabled;
        u.export_fps_mode = match ex.framerate.mode {
            FramerateTransformMode::CfrToCfr => "CfrToCfr".to_owned(),
            FramerateTransformMode::VfrToCfr => "VfrToCfr".to_owned(),
            FramerateTransformMode::CfrToVfr => "CfrToVfr".to_owned(),
        };
        u.export_input_fps = ex.framerate.input_fps;
        u.export_output_fps = ex.framerate.output_fps;
        u.export_fps_reverse = ex.framerate.reverse;
        u.export_clean_enabled = ex.clean_info.enabled;
        u.export_strip_garbage = ex.clean_info.strip_project_garbage;
        u.export_strip_extra_info = ex.clean_info.strip_extra_info_keys;
        u.export_strip_unused_styles = ex.clean_info.strip_unused_styles;
        u.export_strip_comments = ex.clean_info.strip_comments;
        self.snapshot_recent_and_hotkey_overrides();
    }

    fn snapshot_recent_and_hotkey_overrides(&mut self) {
        let max_recent = self.shell.settings.general.clamped_max_recent_files();
        self.shell.file_menu.max_recent_files = max_recent;
        let fm = &self.shell.file_menu;
        let u = &mut self.shell.settings.ui_state;
        u.recent_videos = fm
            .recent_videos
            .iter()
            .take(max_recent)
            .map(|p| p.to_string_lossy().into_owned())
            .filter(|s| !s.starts_with("?dummy:"))
            .collect();
        u.recent_timecodes = fm
            .recent_timecodes
            .iter()
            .take(max_recent)
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        u.recent_keyframes = fm
            .recent_keyframes
            .iter()
            .take(max_recent)
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        u.recent_audios = fm
            .recent_audios
            .iter()
            .take(max_recent)
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        if self.shell.file_menu.recent_files.is_empty() {
            self.shell.settings.unknown.remove("file_menu_recent_files");
        } else {
            let arr = self
                .shell
                .file_menu
                .recent_files
                .iter()
                .take(max_recent)
                .map(|p| serde_json::Value::String(p.to_string_lossy().into_owned()))
                .collect();
            self.shell.settings.unknown.insert(
                "file_menu_recent_files".to_owned(),
                serde_json::Value::Array(arr),
            );
        }
        if self.shell.file_menu.suppress_non_ass_save_notice {
            self.shell.settings.unknown.insert(
                "suppress_non_ass_save_notice".to_owned(),
                serde_json::Value::Bool(true),
            );
        } else {
            self.shell
                .settings
                .unknown
                .remove("suppress_non_ass_save_notice");
        }
        self.sync_custom_hotkeys_into_settings();
    }

    /// Records the OS window geometry into `settings.ui_state` (for host apps / `eframe`).
    pub fn capture_window_geometry(
        &mut self,
        width: f32,
        height: f32,
        x: Option<f32>,
        y: Option<f32>,
        maximized: bool,
    ) {
        if !width.is_finite() || !height.is_finite() || width < 200.0 || height < 150.0 {
            return;
        }
        if let Some(px) = x
            && (!px.is_finite() || px <= -30_000.0)
        {
            return;
        }
        if let Some(py) = y
            && (!py.is_finite() || py <= -30_000.0)
        {
            return;
        }
        let u = &mut self.shell.settings.ui_state;
        u.window_width = Some(width);
        u.window_height = Some(height);
        if let Some(px) = x {
            u.window_x = Some(px);
        }
        if let Some(py) = y {
            u.window_y = Some(py);
        }
        u.window_maximized = maximized;
    }

    /// Per-frame zero-allocation check: does nothing when no settings file is configured,
    /// throttles fingerprint checks to ~5 Hz on real clocks, and defers JSON snapshotting until
    /// the 500 ms debounce expires before writing on a background thread.
    pub(crate) fn poll_persist_ui_state(&mut self, now_ns: u64) {
        if self.settings_path.is_none() {
            return;
        }
        let mut errs = Vec::new();
        if let Some(writer) = &self.ui_state_persist.writer {
            while let Ok(e) = writer.errors.try_recv() {
                errs.push(e);
            }
        }
        for e in errs {
            self.notify_error(e.to_string());
        }
        if now_ns > 0
            && self.ui_state_persist.dirty_since.is_none()
            && self.ui_state_persist.last_fingerprint.is_some()
            && now_ns.saturating_sub(self.ui_state_persist.last_poll_ns) < SETTINGS_POLL_INTERVAL_NS
        {
            return;
        }
        self.ui_state_persist.last_poll_ns = now_ns;

        let fp = self.compute_ui_state_fingerprint();
        match self.ui_state_persist.last_fingerprint {
            None => {
                self.ui_state_persist.last_fingerprint = Some(fp);
            }
            Some(prev) if prev != fp => {
                self.ui_state_persist.last_fingerprint = Some(fp);
                self.ui_state_persist.dirty_since = Some(DebounceStamp::now(now_ns));
            }
            Some(_) => {}
        }

        if let Some(since) = self.ui_state_persist.dirty_since
            && since.expired(now_ns)
        {
            self.ui_state_persist.dirty_since = None;
            self.snapshot_ui_state_into_settings();
            if let Some(path) = &self.settings_path
                && let Err(e) = self
                    .ui_state_persist
                    .save(path, &self.shell.settings, false)
            {
                self.notify_error(e.to_string());
            }
        }
    }

    /// Captures a validated live [`AppSettings`] snapshot without advancing `ui_state_persist`
    /// baseline until disk persistence is actually confirmed (`CORE-09`).
    pub fn prepare_new_window_settings_snapshot(
        &mut self,
    ) -> (Option<PathBuf>, AppSettings, AppSettings) {
        self.snapshot_ui_state_into_settings();
        self.shell.settings.audio.auto_commit = self.shell.audio.auto_commit;
        let mut live = self.shell.settings.clone();
        live.validate_and_clamp();
        let base = self.ui_state_persist.baseline_snapshot();
        (self.settings_path.clone(), base, live)
    }

    /// Persists the settings that were JUST applied (Preferences Apply / OK, Hotkeys OK) without
    /// waiting for the debounced poll, which is paused while Preferences is open (`[UPGRADE]` W20;
    /// Aegisub 3.5.1 also flushes its config on Apply). Called in the same frame as the Apply /
    /// OK click, so `shell.settings` holds exactly the applied values, never a draft. The write is
    /// the existing merge + atomic temp-file / fsync / rename on the settings worker thread: the
    /// UI thread only clones the settings once per click.
    pub(crate) fn persist_applied_settings_now(&mut self) {
        if self.settings_path.is_none() {
            // No settings file (tests / headless): keep the old "save on next poll" behaviour.
            self.ui_state_persist.mark_dirty_for_persist();
            return;
        }
        self.snapshot_ui_state_into_settings();
        // Cancel after Apply must roll back to exactly what is persisted now.
        self.shell.rebase_open_preferences_session();
        self.ui_state_persist.last_fingerprint = Some(self.compute_ui_state_fingerprint());
        self.ui_state_persist.dirty_since = None;
        if let Some(path) = &self.settings_path
            && let Err(e) = self
                .ui_state_persist
                .save(path, &self.shell.settings, false)
        {
            self.notify_error(e.to_string());
        }
    }

    /// Synchronously flushes any pending UI-state changes to `self.settings_path` (call on close
    /// or in deterministic tests).
    pub fn flush_ui_state_save(&mut self) {
        // Wait for any in-flight New Window settings merge so we observe its actual outcome
        // (advancing baseline only on success and retrying on failure, `CORE-09`).
        self.drain_new_window_launchers_on_close();
        // Every caller is an app-close path: an unapplied Preferences draft is discarded like
        // Cancel so it is never persisted and cannot take effect on restart (`[UPGRADE]` W20).
        // The draft never reached `apply_prefs_to_shell`, so app-core runtime state is already
        // the applied state; only the shell's settings need the rollback.
        self.shell.discard_unapplied_preferences();
        self.snapshot_ui_state_into_settings();
        self.ui_state_persist.last_fingerprint = Some(self.compute_ui_state_fingerprint());
        self.ui_state_persist.dirty_since = None;
        if let Some(path) = &self.settings_path
            && let Err(e) = self.ui_state_persist.save(path, &self.shell.settings, true)
        {
            self.notify_error(e.to_string());
            eprintln!("could not save settings: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ass_core::ScriptFile;

    #[test]
    fn ui_state_fingerprint_tracks_language_and_autosave_settings() {
        let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
        let fp0 = app.compute_ui_state_fingerprint();

        app.shell.set_locale(i18n_catalog::Locale::Vi);
        let fp_vi = app.compute_ui_state_fingerprint();
        assert_ne!(
            fp0, fp_vi,
            "changing language must dirty ui_state fingerprint"
        );

        app.shell.settings.autosave.interval_seconds = 10;
        let fp_int = app.compute_ui_state_fingerprint();
        assert_ne!(
            fp_vi, fp_int,
            "changing autosave interval must dirty ui_state fingerprint"
        );

        app.shell.settings.autosave.keep_count = 15;
        let fp_keep = app.compute_ui_state_fingerprint();
        assert_ne!(fp_int, fp_keep);

        app.shell.settings.autosave.enabled = !app.shell.settings.autosave.enabled;
        let fp_en = app.compute_ui_state_fingerprint();
        assert_ne!(fp_keep, fp_en);
    }

    #[test]
    fn capture_window_geometry_ignores_minimized_sentinel_and_tiny_dims() {
        let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
        app.capture_window_geometry(1280.0, 720.0, Some(100.0), Some(80.0), false);
        assert_eq!(app.shell.settings.ui_state.window_width, Some(1280.0));
        assert_eq!(app.shell.settings.ui_state.window_height, Some(720.0));
        assert_eq!(app.shell.settings.ui_state.window_x, Some(100.0));
        assert_eq!(app.shell.settings.ui_state.window_y, Some(80.0));

        // Windows iconic / minimized sentinel coords (-32000) & tiny dims must be rejected.
        app.capture_window_geometry(160.0, 40.0, Some(-32000.0), Some(-32000.0), false);
        app.capture_window_geometry(1280.0, 720.0, Some(-32000.0), Some(80.0), false);
        assert_eq!(app.shell.settings.ui_state.window_width, Some(1280.0));
        assert_eq!(app.shell.settings.ui_state.window_height, Some(720.0));
        assert_eq!(app.shell.settings.ui_state.window_x, Some(100.0));
        assert_eq!(app.shell.settings.ui_state.window_y, Some(80.0));
    }

    #[test]
    fn ui_state_sync_migrates_legacy_style_actor_effect_widths_and_tracks_spatial_mode() {
        let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
        let fp0 = app.compute_ui_state_fingerprint();
        app.shell
            .settings
            .audio
            .set_spatial_mode(settings::SpatialSoundMode::HLouis);
        let fp_hlouis = app.compute_ui_state_fingerprint();
        assert_ne!(
            fp0, fp_hlouis,
            "changing spatial_mode must dirty ui_state fingerprint for settings persistence"
        );

        // Untouched legacy defaults [82.8, 84.0, 84.0] migrate cleanly to [78.66, 78.66, 78.66].
        let mut legacy = ui_grid::SubtitleGridState::default().column_widths;
        legacy[5] = 82.8;
        legacy[6] = 84.0;
        legacy[7] = 84.0;
        app.shell.settings.ui_state.grid_column_widths = Some(legacy);
        app.restore_ui_state_from_settings();
        assert!((app.shell.grid.column_widths[5] - 78.66).abs() < 1e-4);
        assert!((app.shell.grid.column_widths[6] - 78.66).abs() < 1e-4);
        assert!((app.shell.grid.column_widths[7] - 78.66).abs() < 1e-4);

        // User-customized widths (e.g. Style dragged to 112.0) stay strictly preserved.
        let mut custom = legacy;
        custom[5] = 112.0;
        app.shell.settings.ui_state.grid_column_widths = Some(custom);
        app.restore_ui_state_from_settings();
        assert!((app.shell.grid.column_widths[5] - 112.0).abs() < 1e-4);
        assert!((app.shell.grid.column_widths[6] - 84.0).abs() < 1e-4);
        assert!((app.shell.grid.column_widths[7] - 84.0).abs() < 1e-4);

        // Untouched legacy MarginL/R/V defaults [38.0, 38.0, 38.0] migrate cleanly to 42.0.
        let mut legacy_margins = ui_grid::SubtitleGridState::default().column_widths;
        legacy_margins[8] = 38.0;
        legacy_margins[9] = 38.0;
        legacy_margins[10] = 38.0;
        app.shell.settings.ui_state.grid_column_widths = Some(legacy_margins);
        app.restore_ui_state_from_settings();
        assert!((app.shell.grid.column_widths[8] - 42.0).abs() < 1e-4);
        assert!((app.shell.grid.column_widths[9] - 42.0).abs() < 1e-4);
        assert!((app.shell.grid.column_widths[10] - 42.0).abs() < 1e-4);

        // User-customized MarginL (e.g. 54.0) leaves all three margin widths intact.
        let mut custom_margins = legacy_margins;
        custom_margins[8] = 54.0;
        app.shell.settings.ui_state.grid_column_widths = Some(custom_margins);
        app.restore_ui_state_from_settings();
        assert!((app.shell.grid.column_widths[8] - 54.0).abs() < 1e-4);
        assert!((app.shell.grid.column_widths[9] - 38.0).abs() < 1e-4);
        assert!((app.shell.grid.column_widths[10] - 38.0).abs() < 1e-4);
    }

    #[test]
    fn w17_audio_view_prefs_snapshot_fingerprint_cfr_to_vfr_zoom_and_max_recent() {
        let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());

        // H00-11: toggling between CfrToCfr and CfrToVfr must alter the ui_state fingerprint.
        app.shell.export_dialog.options.framerate.mode = FramerateTransformMode::CfrToCfr;
        let const_fp = app.compute_ui_state_fingerprint();
        app.shell.export_dialog.options.framerate.mode = FramerateTransformMode::CfrToVfr;
        let var_fp = app.compute_ui_state_fingerprint();
        assert_ne!(const_fp, var_fp);

        // Opus-#7 / H00-09: attach/detach audio preserves all Wave 16 AudioPanelState flags & VAD.
        app.shell.audio.wheel_default_zoom = true;
        app.shell.audio.lock_scroll_on_cursor = true;
        app.shell.audio.left_drag_moves_end = true;
        app.shell.audio.inactive_lines_mode = 3;
        app.shell.audio.include_commented_inactive = true;
        app.shell.audio.draw_keyframes_dialogue = false;
        app.shell.audio.draw_keyframes_karaoke = false;
        app.shell.audio.draw_cursor_time = false;
        app.shell.audio.draw_video_position = false;
        app.shell.audio.auto_next = false;
        app.shell.audio.vad_segments = vec![timing_controller::SpeechSegment {
            start_ms: 100,
            end_ms: 900,
        }];
        let markers = TimelineMarkerIndex::new(Vec::new(), Vec::new());
        app.attach_audio_preserving_view_prefs(5_000, markers);
        assert!(app.shell.audio.wheel_default_zoom);
        assert!(app.shell.audio.lock_scroll_on_cursor);
        assert!(app.shell.audio.left_drag_moves_end);
        assert_eq!(app.shell.audio.inactive_lines_mode, 3);
        assert!(app.shell.audio.include_commented_inactive);
        assert!(!app.shell.audio.draw_keyframes_dialogue);
        assert!(!app.shell.audio.draw_keyframes_karaoke);
        assert!(!app.shell.audio.draw_cursor_time);
        assert!(!app.shell.audio.draw_video_position);
        assert!(!app.shell.audio.auto_next);
        assert_eq!(app.shell.audio.vad_segments.len(), 1);
        app.detach_audio_preserving_view_prefs();
        assert_eq!(app.shell.audio.inactive_lines_mode, 3);
        assert_eq!(app.shell.audio.vad_segments.len(), 1);

        // H08-04 & Opus-#10: video zoom floor 250 (25%), max_recent_files honors 64, h_zoom 0.1..=24.0.
        app.shell.settings.ui_state.video_zoom_tenths = 125;
        app.shell.settings.ui_state.audio_h_zoom = Some(20.0);
        app.shell.settings.general.max_recent_files = 64;
        app.shell.settings.ui_state.recent_videos = (0..64).map(|i| format!("v{i}.mkv")).collect();
        app.restore_ui_state_from_settings();
        assert_eq!(app.shell.video.zoom_tenths, settings::MIN_VIDEO_ZOOM_TENTHS);
        assert!((app.shell.audio.h_zoom - 20.0).abs() < 1e-4);
        assert_eq!(app.shell.file_menu.recent_videos.len(), 64);

        // H01-12: interface.show_video/show_audio drive ViewMode when layout_view_mode is empty.
        app.shell.settings.ui_state.layout_view_mode.clear();
        app.shell.settings.interface.show_video = false;
        app.shell.settings.interface.show_audio = true;
        app.restore_ui_state_from_settings();
        assert_eq!(app.shell.layout_state.mode, ViewMode::AudioAndSubs);
    }
}
