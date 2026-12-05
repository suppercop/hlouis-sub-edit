//! Host-layer integrations for Wave 9 UI Part 3:
//! - `Timing -> Transform Framerate...` (`frame_tools::transform_framerate`)
//! - `Audio -> Open 2h30m Blank/Noise Audio` & `Audio -> Save Audio Clip...` (`hound` WAV)
//! - `Video -> Save Snapshot...` / `Save Raw Frame...` (`png`)
//! - Async background `Video -> Check Frame Accuracy...` (`frame-check`)
//! - Async opt-in `Help -> Check for Updates...` (`version-check`)

use crate::media::{AudioProvider, ProceduralAudioKind, ProceduralAudioProvider};
use crate::{AppError, EditorApp};
use audio_view::TimelineMarkerIndex;
use document::CommitType;
use frame_check::{FrameCheckReport, Mismatch, check_script};
use frame_tools::transform_framerate;
use keyframes::{TimeType, Timecodes};
use std::fs::File;
use std::io::BufWriter;
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;
use ui_dialogs::FrameCheckRow;
use version_check::{ReleaseTransport, SemVer, UpdateError, check_for_updates};

#[inline]
#[must_use]
fn gcd_u64(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a.max(1)
}

const NTSC_FRAMERATES: [(u64, u64); 4] = [
    (24_000, 1_001),
    (30_000, 1_001),
    (60_000, 1_001),
    (120_000, 1_001),
];

/// Converts a positive floating-point framerate to exact [`Timecodes`] (preserving NTSC
/// `1001`-denominator rates cleanly).
pub fn fps_to_timecodes(fps: f64) -> Result<Timecodes, AppError> {
    if !fps.is_finite() || fps <= 0.0 {
        return Err(AppError::Edit(format!("invalid framerate: {fps}")));
    }
    for (num, den) in NTSC_FRAMERATES {
        let ratio = (num as f64) / (den as f64);
        if (fps - ratio).abs() < 0.002 {
            return Timecodes::from_cfr(num, den).map_err(|e| AppError::Edit(e.to_string()));
        }
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let scaled = (fps * 1_000.0).round().clamp(1.0, 1_000_000_000.0) as u64;
    let g = gcd_u64(scaled, 1_000);
    Timecodes::from_cfr(scaled / g, 1_000 / g).map_err(|e| AppError::Edit(e.to_string()))
}

pub(crate) fn apply_transform_framerate_dialog(app: &mut EditorApp) -> Result<(), AppError> {
    let tf = app.shell.dialogs.transform_fps.clone();
    let video_tc = app.active_video_timecodes();
    let src_tc = if tf.use_video_vfr_input {
        video_tc.clone()
    } else {
        fps_to_timecodes(tf.input_fps)?
    };
    let dst_tc = if tf.use_video_vfr_output {
        video_tc
    } else {
        fps_to_timecodes(tf.output_fps)?
    };
    let cmd = transform_framerate(app.shell.doc.script(), &src_tc, &dst_tc)
        .map_err(|e| AppError::Edit(e.to_string()))?;
    if matches!(&cmd, ass_core::EditCommand::Batch(v) if v.is_empty()) {
        app.shell.status_message = app
            .shell
            .catalog
            .get("status-tfps-unchanged")
            .unwrap_or("Transform Framerate: no timestamp changes needed")
            .to_owned();
        return Ok(());
    }
    let tracked = app.collect_time_edits_for_cmd(&cmd, |_, _, _| {
        crate::reconcile::TimingProvenance::AudioOrTyped
    });
    app.commit_and_sync_tracked("transform framerate", cmd, CommitType::TIMES, &tracked)?;

    let src_str = format!("{:.3}", tf.input_fps);
    let dst_str = format!("{:.3}", tf.output_fps);
    let mut msg = String::new();
    if !app.shell.catalog.format_into(
        "status-tfps-applied",
        &[("src", &src_str), ("dst", &dst_str)],
        &mut msg,
    ) {
        msg = format!("Transformed framerate ({src_str} -> {dst_str} fps)");
    }
    app.shell.status_message = msg;
    Ok(())
}

pub(crate) fn open_procedural_audio(app: &mut EditorApp, kind: ProceduralAudioKind) {
    let provider = match kind {
        ProceduralAudioKind::Blank => ProceduralAudioProvider::blank_2h30m(),
        ProceduralAudioKind::Noise => ProceduralAudioProvider::noise_2h30m(),
    };
    let dur_ms = provider.duration_ms();
    app.stop_audio_only();
    let markers = TimelineMarkerIndex::new(Vec::new(), Vec::new());
    app.shell.attach_audio(dur_ms, markers);
    app.audio = Some(Box::new(provider));
    app.audio_path = None;
    app.shell.audio_tracks.clear();
    app.shell.active_audio_track = None;
    app.vad_cache.clear();
    app.rebuild_markers();
    app.sync_audio_selection_after_attach();
    let (key, fallback) = match kind {
        ProceduralAudioKind::Blank => (
            "status-blank-audio-opened",
            "Opened 2h30m blank audio (48 kHz)",
        ),
        ProceduralAudioKind::Noise => (
            "status-noise-audio-opened",
            "Opened 2h30m noise audio (48 kHz)",
        ),
    };
    let msg = app.shell.catalog.get(key).unwrap_or(fallback).to_owned();
    app.notify_status(msg);
}

/// Writes tightly-packed RGBA8 pixels (`width * height * 4`) to a lossless PNG file atomically.
pub fn write_rgba_png(path: &Path, width: u32, height: u32, rgba: &[u8]) -> Result<(), AppError> {
    let expected = usize::try_from(width)
        .ok()
        .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| AppError::Media("image dimensions overflow".to_owned()))?;
    if width == 0 || height == 0 || rgba.len() != expected {
        return Err(AppError::Media(format!(
            "invalid RGBA buffer for {width}x{height} PNG (got {} bytes, expected {expected})",
            rgba.len()
        )));
    }
    let tmp = path.with_extension("png.tmp");
    let res = (|| -> Result<(), AppError> {
        let file = File::create(&tmp)?;
        let bw = BufWriter::new(file);
        let mut encoder = png::Encoder::new(bw, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .map_err(|e| AppError::Media(format!("PNG header error: {e}")))?;
        writer
            .write_image_data(rgba)
            .map_err(|e| AppError::Media(format!("PNG write error: {e}")))?;
        writer
            .finish()
            .map_err(|e| AppError::Media(format!("PNG finalize error: {e}")))?;
        Ok(())
    })();
    if let Err(e) = res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if path.exists() {
        let _ = std::fs::remove_file(path);
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Writes `[start_ms..end_ms]` mono PCM samples from `audio` into a 16-bit WAV file.
pub fn write_audio_clip_wav(
    path: &Path,
    audio: &dyn AudioProvider,
    start_ms: i64,
    end_ms: i64,
) -> Result<(), AppError> {
    let sr = audio.sample_rate().max(1);
    let dur_ms = audio.duration_ms().max(0);
    let clamped_start = start_ms.clamp(0, dur_ms);
    let clamped_end = end_ms.clamp(clamped_start.saturating_add(1), dur_ms.max(1));
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let start_sample =
        ((u128::try_from(clamped_start).unwrap_or(0) * u128::from(sr)) / 1_000) as usize;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let end_sample = ((u128::try_from(clamped_end).unwrap_or(0) * u128::from(sr)) / 1_000) as usize;
    let total = end_sample.saturating_sub(start_sample).max(1);

    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: sr,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(path, spec)
        .map_err(|e| AppError::Audio(format!("WAV create error: {e}")))?;
    let mut buf = Vec::with_capacity(16_384);
    let mut offset = 0usize;
    while offset < total {
        let chunk = (total - offset).min(16_384);
        audio.read_mono_i16(start_sample.saturating_add(offset), chunk, &mut buf);
        if buf.is_empty() {
            for _ in 0..chunk {
                writer
                    .write_sample(0i16)
                    .map_err(|e| AppError::Audio(format!("WAV write error: {e}")))?;
            }
        } else {
            for &s in &buf {
                writer
                    .write_sample(s)
                    .map_err(|e| AppError::Audio(format!("WAV write error: {e}")))?;
            }
            if buf.len() < chunk {
                for _ in buf.len()..chunk {
                    writer
                        .write_sample(0i16)
                        .map_err(|e| AppError::Audio(format!("WAV write error: {e}")))?;
                }
            }
        }
        offset = offset.saturating_add(chunk);
    }
    writer
        .finalize()
        .map_err(|e| AppError::Audio(format!("WAV finalize error: {e}")))?;
    Ok(())
}

fn color_image_to_rgba(img: &egui::ColorImage) -> Vec<u8> {
    let mut out = Vec::with_capacity(img.pixels.len() * 4);
    for px in &img.pixels {
        out.extend_from_slice(&px.to_array());
    }
    out
}

/// Captures the current displayed video frame (`raw = false` with subtitles, `raw = true` raw)
/// and writes it as a PNG via the save-file picker.
pub(crate) fn save_video_frame_dialog(app: &mut EditorApp, raw: bool) -> Result<(), AppError> {
    if app.shell.playback.is_none() {
        return Err(AppError::Media("no video is loaded".to_owned()));
    }
    let frame = app
        .shell
        .playback
        .as_ref()
        .map_or(0, playback::PlaybackController::current_frame);
    let w = app.video.width();
    let h = app.video.height();
    let rgba = if raw {
        app.video
            .raw_frame_rgba(frame)
            .map(<[u8]>::to_vec)
            .or_else(|| app.video.frame_rgba(frame).map(<[u8]>::to_vec))
            .or_else(|| {
                app.video
                    .frame_image(frame)
                    .map(|im| color_image_to_rgba(im))
            })
    } else {
        let _ = app.composite_dummy_video_if_needed();
        let mut buf = app.video.frame_rgba(frame).map(<[u8]>::to_vec).or_else(|| {
            app.video
                .frame_image(frame)
                .map(|im| color_image_to_rgba(im))
        });
        if let Some(ref mut pixels) = buf
            && app.factory.is_none()
            && !app.video.needs_host_subtitle_compositing()
        {
            let tc = app.active_video_timecodes();
            let time_ms = tc.frame_to_time_ms(frame, TimeType::Exact);
            let script = app.shell.doc.script();
            let _ = app
                .renderer
                .render_over_frame(script, time_ms, w, h, pixels);
        }
        buf
    }
    .ok_or_else(|| AppError::Media("current video frame RGBA pixels are unavailable".to_owned()))?;

    let (title_key, title_fb, default_name) = if raw {
        ("menu-vid-save-raw", "Save Raw Frame", "raw_frame.png")
    } else {
        ("menu-vid-save-snapshot", "Save Snapshot", "snapshot.png")
    };
    let title = app
        .shell
        .catalog
        .get(title_key)
        .unwrap_or(title_fb)
        .trim_end_matches("...")
        .to_owned();
    let Some(dest) = app.file_dialogs.as_mut().and_then(|d| {
        d.pick_save_filtered(&title, default_name, &[("PNG Image (*.png)", &["png"])])
    }) else {
        return Ok(());
    };
    write_rgba_png(&dest, w, h, &rgba)?;
    let path_str = dest.display().to_string();
    let status_key = if raw {
        "status-raw-frame-saved"
    } else {
        "status-snapshot-saved"
    };
    let mut msg = String::new();
    if !app
        .shell
        .catalog
        .format_into(status_key, &[("path", &path_str)], &mut msg)
    {
        msg = format!("Saved PNG to {path_str}");
    }
    app.notify_status(msg);
    Ok(())
}

pub(crate) fn save_audio_clip_dialog(app: &mut EditorApp) -> Result<(), AppError> {
    if app.audio.is_none() {
        return Err(AppError::Audio("no audio source is loaded".to_owned()));
    }
    let sel = app.shell.audio.active_selection;
    let start_ms = sel.start_ms.max(0);
    let end_ms = sel.end_ms.max(start_ms.saturating_add(1));
    let title = app
        .shell
        .catalog
        .get("menu-aud-save-clip")
        .unwrap_or("Save Audio Clip")
        .trim_end_matches("...")
        .to_owned();
    let Some(dest) = app
        .file_dialogs
        .as_mut()
        .and_then(|d| d.pick_save_filtered(&title, "clip.wav", &[("WAV Audio (*.wav)", &["wav"])]))
    else {
        return Ok(());
    };
    let audio = app
        .audio
        .as_deref()
        .ok_or_else(|| AppError::Audio("no audio source is loaded".to_owned()))?;
    write_audio_clip_wav(&dest, audio, start_ms, end_ms)?;
    let path_str = dest.display().to_string();
    let mut msg = String::new();
    if !app
        .shell
        .catalog
        .format_into("status-audio-clip-saved", &[("path", &path_str)], &mut msg)
    {
        msg = format!("Saved audio clip to {path_str}");
    }
    app.notify_status(msg);
    Ok(())
}

/// Converts a [`FrameCheckReport`] into UI mismatch rows for [`ActiveDialog::FrameCheck`].
#[must_use]
pub fn report_to_frame_check_rows(report: &FrameCheckReport) -> Vec<FrameCheckRow> {
    let mut rows = Vec::new();
    for ev in report.mismatches() {
        if let frame_check::Verdict::Mismatch(ref ms) = ev.verdict {
            for &m in ms {
                let (boundary, frame) = match m {
                    Mismatch::MissingOnFirst | Mismatch::PresentBeforeFirst => {
                        ("Start".to_owned(), ev.first_frame)
                    }
                    Mismatch::MissingOnLast | Mismatch::PresentAfterLast => {
                        ("End".to_owned(), ev.last_frame.unwrap_or(ev.first_frame))
                    }
                };
                rows.push(FrameCheckRow {
                    line_num: ev.index + 1,
                    boundary,
                    frame,
                    verdict: m.to_string(),
                });
            }
        }
    }
    rows
}

pub(crate) fn start_background_frame_check(app: &mut EditorApp) {
    if app.shell.playback.is_none() {
        app.shell.dialogs.frame_check.video_loaded = false;
        app.shell.dialogs.frame_check.checking = false;
        return;
    }
    let tc = app.active_video_timecodes();
    let fc = app.video.frame_count().max(1);
    let w = app.video.width().max(1);
    let h = app.video.height().max(1);
    let pts_ms: Vec<i64> = (0..fc)
        .map(|f| tc.frame_to_time_ms(f, TimeType::Exact))
        .collect();
    let script = app.shell.doc.script().clone();
    app.shell.dialogs.frame_check.video_loaded = true;
    app.shell.dialogs.frame_check.checking = true;
    app.shell.dialogs.frame_check.error = None;
    let (tx, rx) = mpsc::channel();
    app.transport.frame_check_rx = Some(rx);
    std::thread::spawn(move || {
        let res = check_script(&script, &pts_ms, &tc, w, h).map_err(|e| e.to_string());
        let _ = tx.send(res);
    });
}

pub(crate) fn poll_background_frame_check(app: &mut EditorApp) {
    let Some(rx) = app.transport.frame_check_rx.take() else {
        return;
    };
    match rx.try_recv() {
        Ok(Ok(report)) => {
            let fc = &mut app.shell.dialogs.frame_check;
            fc.checking = false;
            fc.has_run = true;
            fc.error = None;
            fc.checked_events = report.results.len();
            fc.checked_boundaries = report.results.len().saturating_mul(2);
            fc.mismatches = report_to_frame_check_rows(&report);
            app.notify_status(report.summary(5));
        }
        Ok(Err(err)) => {
            let fc = &mut app.shell.dialogs.frame_check;
            fc.checking = false;
            fc.has_run = true;
            fc.error = Some(err.clone());
            app.notify_error(format!("Frame check failed: {err}"));
        }
        Err(mpsc::TryRecvError::Empty) => {
            app.transport.frame_check_rx = Some(rx);
        }
        Err(mpsc::TryRecvError::Disconnected) => {
            app.shell.dialogs.frame_check.checking = false;
        }
    }
}

struct CurlReleaseTransport;

impl ReleaseTransport for CurlReleaseTransport {
    fn fetch_latest_json(&self, url: &str, timeout: Duration) -> Result<String, UpdateError> {
        let secs = timeout.as_secs().max(2).to_string();
        let mut cmd = std::process::Command::new("curl");
        cmd.args([
            "-fsSL",
            "--max-time",
            &secs,
            "-H",
            "Accept: application/vnd.github+json",
            "-H",
            "User-Agent: hlouis-sub-edit",
            url,
        ]);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let out = cmd
            .output()
            .map_err(|e| UpdateError::Transport(e.to_string()))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            return Err(UpdateError::Transport(if err.is_empty() {
                format!("HTTP request exited with {}", out.status)
            } else {
                err
            }));
        }
        String::from_utf8(out.stdout).map_err(|e| UpdateError::InvalidPayload(e.to_string()))
    }
}

pub(crate) fn start_background_update_check(app: &mut EditorApp) {
    let uc = &mut app.shell.dialogs.update_checker;
    if !uc.dialog.opt_in {
        uc.checking = false;
        uc.dialog.status = Some(Err(UpdateError::OptInDisabled.to_string()));
        return;
    }
    let current: SemVer = uc.current;
    uc.checking = true;
    uc.dialog.status = None;
    let (tx, rx) = mpsc::channel();
    app.transport.update_check_rx = Some(rx);
    std::thread::spawn(move || {
        let res = check_for_updates(
            current,
            true,
            version_check::DEFAULT_TIMEOUT,
            &CurlReleaseTransport,
        )
        .map_err(|e| e.to_string());
        let _ = tx.send(res);
    });
}

pub(crate) fn poll_background_update_check(app: &mut EditorApp) {
    let Some(rx) = app.transport.update_check_rx.take() else {
        return;
    };
    match rx.try_recv() {
        Ok(res) => {
            let uc = &mut app.shell.dialogs.update_checker;
            uc.checking = false;
            uc.dialog.status = Some(res);
        }
        Err(mpsc::TryRecvError::Empty) => {
            app.transport.update_check_rx = Some(rx);
        }
        Err(mpsc::TryRecvError::Disconnected) => {
            app.shell.dialogs.update_checker.checking = false;
        }
    }
}
