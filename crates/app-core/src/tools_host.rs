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
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;
use ui_dialogs::FrameCheckRow;
use version_check::{ReleaseTransport, SemVerWithPre, UpdateError, UpdateStatus};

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
    if (tf.use_video_vfr_input || tf.use_video_vfr_output)
        && app.shell.playback.is_none()
        && app.shell.loaded_timecodes.is_none()
    {
        return Err(app.no_video_error());
    }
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
    app.commit_and_sync_tracked(
        "transform framerate",
        cmd,
        CommitType::TIMES.union(CommitType::TEXT),
        &tracked,
    )?;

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
    app.attach_audio_preserving_view_prefs(dur_ms, markers);
    app.audio = Some(Box::new(provider));
    app.audio_path = None;
    app.shell.audio_tracks.clear();
    app.shell.active_audio_track = None;
    app.reset_source_vad();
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
    let mut png_bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png_bytes, width, height);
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
    }
    autosave::write_atomic(path, &png_bytes).map_err(|e| AppError::Autosave(e.to_string()))?;
    Ok(())
}

fn create_unique_temp_wav(path: &Path) -> Result<(std::path::PathBuf, File), AppError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let stem = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("audio_clip");
    let pid = std::process::id();
    for attempt in 0u32..64 {
        let candidate = parent.join(format!(".{stem}.tmp.{pid}.{attempt}"));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(f) => return Ok((candidate, f)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
    }
    Err(AppError::Io(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "failed to create unique temporary WAV file",
    )))
}

/// Writes a WAV file atomically using a unique sibling temporary file, `sync_all`, and rename.
pub(crate) fn write_wav_atomic<F>(
    path: &Path,
    spec: hound::WavSpec,
    cancel: &AtomicBool,
    write_body: F,
) -> Result<(), AppError>
where
    F: FnOnce(&mut hound::WavWriter<&mut BufWriter<File>>) -> Result<(), String>,
{
    // A new job cancels its predecessor *before* starting. Serializing the
    // final cancellation check + rename prevents the retired job from racing
    // past that check and overwriting an already-published newer result.
    // No decoder work, flush, fsync, cleanup or UI-side cancellation under lock.
    static PUBLISH: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let (tmp_path, tmp_file) = create_unique_temp_wav(path)?;
    let write_res = (|| -> Result<(), AppError> {
        let mut bw = BufWriter::new(tmp_file);
        {
            let mut writer = hound::WavWriter::new(&mut bw, spec)
                .map_err(|e| AppError::Audio(format!("WAV create error: {e}")))?;
            write_body(&mut writer).map_err(AppError::Audio)?;
            writer
                .finalize()
                .map_err(|e| AppError::Audio(format!("WAV finalize error: {e}")))?;
        }
        let file = bw
            .into_inner()
            .map_err(|e| AppError::Io(std::io::Error::other(e.to_string())))?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    let publish = {
        let _guard = PUBLISH
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if cancel.load(Ordering::Acquire) {
            Err(AppError::Audio("WAV export cancelled.".to_owned()))
        } else {
            std::fs::rename(&tmp_path, path).map_err(AppError::Io)
        }
    };
    if publish.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    publish
}

/// Maximum PCM payload bytes representable inside a standard 4 GiB RIFF WAV chunk.
pub const MAX_WAV_PAYLOAD_BYTES: u64 = (u32::MAX - 68) as u64;

/// Rejects audio payloads exceeding `MAX_WAV_PAYLOAD_BYTES` before creating temporary files (`#35`).
pub fn check_wav_payload_limit(payload_bytes: u64) -> Result<(), String> {
    if payload_bytes > MAX_WAV_PAYLOAD_BYTES {
        return Err(format!(
            "WAV audio clip payload ({payload_bytes} bytes) exceeds 4 GiB RIFF WAV limit ({MAX_WAV_PAYLOAD_BYTES} bytes)"
        ));
    }
    Ok(())
}

/// Active background audio-clip WAV export job handle owned by `TransportState` (`#35`).
pub(crate) struct WavExportJob {
    pub(crate) cancel: Arc<AtomicBool>,
    pub(crate) rx: mpsc::Receiver<Result<PathBuf, AppError>>,
    pub(crate) join_handle: Option<JoinHandle<()>>,
}

/// Writes `[start_ms..end_ms]` mono PCM samples from `audio` into a 16-bit WAV file atomically.
pub fn write_audio_clip_wav(
    path: &Path,
    audio: &dyn AudioProvider,
    start_ms: i64,
    end_ms: i64,
) -> Result<(), AppError> {
    let sr = audio.sample_rate().max(1);
    let dur_ms = audio.duration_ms().max(0);
    if dur_ms <= 0 || start_ms >= dur_ms {
        return Err(AppError::Audio(format!(
            "audio clip start ({start_ms} ms) is outside audio duration ({dur_ms} ms)"
        )));
    }
    let clamped_start = start_ms.clamp(0, dur_ms - 1);
    let clamped_end = end_ms.clamp(clamped_start.saturating_add(1), dur_ms);
    let start_sample =
        u64::try_from((u128::try_from(clamped_start).unwrap_or(0) * u128::from(sr)) / 1_000)
            .unwrap_or(0);
    let end_sample =
        u64::try_from((u128::try_from(clamped_end).unwrap_or(0) * u128::from(sr)) / 1_000)
            .unwrap_or(0);
    let total_u64 = end_sample.saturating_sub(start_sample).max(1);
    check_wav_payload_limit(total_u64.saturating_mul(2)).map_err(AppError::Audio)?;
    let total = usize::try_from(total_u64)
        .map_err(|_| AppError::Audio("audio clip length overflows address space".to_owned()))?;
    let start_idx = usize::try_from(start_sample)
        .map_err(|_| AppError::Audio("audio clip start overflows address space".to_owned()))?;

    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: sr,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    write_wav_atomic(path, spec, &AtomicBool::new(false), |writer| {
        let mut buf = Vec::with_capacity(16_384);
        let mut offset = 0usize;
        while offset < total {
            let chunk = (total - offset).min(16_384);
            read_mono_chunk(audio, start_idx.saturating_add(offset), chunk, &mut buf)?;
            for &sample in &buf {
                writer
                    .write_sample(sample)
                    .map_err(|e| format!("WAV write error: {e}"))?;
            }
            offset += buf.len();
        }
        Ok(())
    })
}

// Never turn a short decode into a successful export padded with silence.
// A provider may yield less than requested, but it must make forward progress.
fn read_mono_chunk(
    audio: &dyn AudioProvider,
    start: usize,
    requested: usize,
    out: &mut Vec<i16>,
) -> Result<(), String> {
    out.clear();
    audio.read_mono_i16(start, requested, out);
    if out.is_empty() || out.len() > requested {
        return Err(format!(
            "WAV export: got {} samples at frame {start}, expected 1..={requested}",
            out.len()
        ));
    }
    Ok(())
}

fn write_mono_samples_wav(
    path: &Path,
    sample_rate: u32,
    samples: &[i16],
    cancel: &AtomicBool,
) -> Result<(), AppError> {
    let payload_bytes = u64::try_from(samples.len())
        .unwrap_or(u64::MAX)
        .saturating_mul(2);
    check_wav_payload_limit(payload_bytes).map_err(AppError::Audio)?;
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: sample_rate.max(1),
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    write_wav_atomic(path, spec, cancel, |writer| {
        for (i, &s) in samples.iter().enumerate() {
            if i.trailing_zeros() >= 14 && cancel.load(Ordering::Relaxed) {
                return Err("WAV export cancelled.".to_owned());
            }
            writer
                .write_sample(s)
                .map_err(|e| format!("WAV write error: {e}"))?;
        }
        Ok(())
    })
}

fn write_native_samples_to_wav(
    writer: &mut hound::WavWriter<&mut BufWriter<File>>,
    bytes: &[u8],
    spec: crate::media::ClipSourceSpec,
) -> Result<(), String> {
    let bps = spec.bytes_per_sample as usize;
    if bps == 0 || !bytes.len().is_multiple_of(bps) {
        return Err(format!(
            "invalid native sample buffer length {} for sample width {bps}",
            bytes.len()
        ));
    }
    if spec.is_float || bps == 8 {
        match bps {
            4 => {
                for &c in bytes.as_chunks::<4>().0 {
                    let f = f32::from_le_bytes(c);
                    let safe = if f.is_finite() { f } else { 0.0 };
                    writer
                        .write_sample(safe)
                        .map_err(|e| format!("WAV write error: {e}"))?;
                }
            }
            8 => {
                for &c in bytes.as_chunks::<8>().0 {
                    #[allow(clippy::cast_possible_truncation)]
                    let f = if spec.is_float {
                        f64::from_le_bytes(c) as f32
                    } else {
                        (i64::from_le_bytes(c) as f64 / (i64::MAX as f64)) as f32
                    };
                    let safe = if f.is_finite() { f } else { 0.0 };
                    writer
                        .write_sample(safe)
                        .map_err(|e| format!("WAV write error: {e}"))?;
                }
            }
            _ => return Err(format!("unsupported float sample byte width: {bps}")),
        }
        return Ok(());
    }
    if spec.bits_per_sample <= 16 {
        match bps {
            1 => {
                for &b in bytes {
                    let v = (i16::from(b) - 128) << 8;
                    writer
                        .write_sample(v)
                        .map_err(|e| format!("WAV write error: {e}"))?;
                }
            }
            2 => {
                for &c in bytes.as_chunks::<2>().0 {
                    writer
                        .write_sample(i16::from_le_bytes(c))
                        .map_err(|e| format!("WAV write error: {e}"))?;
                }
            }
            _ => return Err(format!("unsupported 16-bit integer byte width: {bps}")),
        }
    } else if spec.bits_per_sample <= 24 {
        match bps {
            3 => {
                for &c in bytes.as_chunks::<3>().0 {
                    let v = i32::from_le_bytes([0, c[0], c[1], c[2]]) >> 8;
                    writer
                        .write_sample(v)
                        .map_err(|e| format!("WAV write error: {e}"))?;
                }
            }
            4 => {
                for &c in bytes.as_chunks::<4>().0 {
                    let v = i32::from_le_bytes(c) >> 8;
                    writer
                        .write_sample(v)
                        .map_err(|e| format!("WAV write error: {e}"))?;
                }
            }
            _ => return Err(format!("unsupported 24-bit integer byte width: {bps}")),
        }
    } else {
        match bps {
            4 => {
                for &c in bytes.as_chunks::<4>().0 {
                    writer
                        .write_sample(i32::from_le_bytes(c))
                        .map_err(|e| format!("WAV write error: {e}"))?;
                }
            }
            _ => return Err(format!("unsupported 32-bit integer byte width: {bps}")),
        }
    }
    Ok(())
}

fn write_clip_reader_wav_cancellable(
    path: &Path,
    reader: &mut dyn crate::media::ClipFrameReader,
    start_ms: i64,
    end_ms: i64,
    cancel: &AtomicBool,
) -> Result<(), AppError> {
    let src = reader.spec();
    let sr = src.sample_rate.max(1);
    let ch = src.channels.max(1);
    let total_src = src.num_samples;
    if total_src == 0 {
        return Err(AppError::Audio("audio source has zero samples".to_owned()));
    }
    let dur_ms = i64::try_from(total_src.saturating_mul(1_000) / u64::from(sr)).unwrap_or(i64::MAX);
    if dur_ms <= 0 || start_ms >= dur_ms {
        return Err(AppError::Audio(format!(
            "audio clip start ({start_ms} ms) is outside audio duration ({dur_ms} ms)"
        )));
    }
    let clamped_start = start_ms.clamp(0, dur_ms - 1);
    let clamped_end = end_ms.clamp(clamped_start.saturating_add(1), dur_ms);
    let start_sample =
        u64::try_from((u128::try_from(clamped_start).unwrap_or(0) * u128::from(sr)) / 1_000)
            .unwrap_or(0)
            .min(total_src.saturating_sub(1));
    let end_sample =
        u64::try_from((u128::try_from(clamped_end).unwrap_or(0) * u128::from(sr)) / 1_000)
            .unwrap_or(total_src)
            .clamp(start_sample.saturating_add(1), total_src);
    let total = end_sample.saturating_sub(start_sample).max(1);

    let (bits_per_sample, sample_format) = if src.is_float || src.bytes_per_sample == 8 {
        (32, hound::SampleFormat::Float)
    } else if src.bits_per_sample <= 16 {
        (16, hound::SampleFormat::Int)
    } else if src.bits_per_sample <= 24 {
        (24, hound::SampleFormat::Int)
    } else {
        (32, hound::SampleFormat::Int)
    };
    let payload_bytes = total
        .saturating_mul(u64::from(ch))
        .saturating_mul(u64::from(bits_per_sample / 8));
    check_wav_payload_limit(payload_bytes).map_err(AppError::Audio)?;
    let wav_spec = hound::WavSpec {
        channels: ch,
        sample_rate: sr,
        bits_per_sample,
        sample_format,
    };
    reader.seek(start_sample).map_err(AppError::Audio)?;
    write_wav_atomic(path, wav_spec, cancel, |writer| {
        let mut raw = Vec::new();
        let mut remaining = total;
        while remaining > 0 {
            if cancel.load(Ordering::Relaxed) {
                return Err("WAV export cancelled.".to_owned());
            }
            let chunk = usize::try_from(remaining.min(16_384)).unwrap_or(16_384);
            raw.clear();
            let got = reader.read_frames(chunk, &mut raw)?;
            if got == 0 || got > chunk {
                return Err(format!(
                    "WAV export: got {got} frames, expected 1..={chunk} ({remaining} remaining)"
                ));
            }
            let frame_bytes = usize::from(ch) * src.bytes_per_sample as usize;
            if frame_bytes == 0 || got.checked_mul(frame_bytes) != Some(raw.len()) {
                return Err(format!(
                    "WAV export: got {} bytes for {got} frames of {frame_bytes} bytes",
                    raw.len()
                ));
            }
            write_native_samples_to_wav(writer, &raw, src)?;
            remaining -= got as u64;
        }
        Ok(())
    })
}

fn write_clip_reader_wav(
    path: &Path,
    reader: &mut dyn crate::media::ClipFrameReader,
    start_ms: i64,
    end_ms: i64,
) -> Result<(), AppError> {
    let cancel = AtomicBool::new(false);
    write_clip_reader_wav_cancellable(path, reader, start_ms, end_ms, &cancel)
}

/// Exports `[start_ms..end_ms]` from `audio` to `dest` with full source fidelity when available,
/// falling back to mono 16-bit PCM WAV for procedural audio providers.
pub fn export_audio_clip_to_wav(
    dest: &Path,
    audio: &dyn AudioProvider,
    start_ms: i64,
    end_ms: i64,
) -> Result<(), AppError> {
    if let Some(res) = audio.export_wav_clip(dest, start_ms, end_ms) {
        return res.map_err(AppError::Audio);
    }
    if let Some(res) = audio.open_clip_reader() {
        let mut reader = res.map_err(AppError::Audio)?;
        return write_clip_reader_wav(dest, &mut *reader, start_ms, end_ms);
    }
    write_audio_clip_wav(dest, audio, start_ms, end_ms)
}

fn color_image_to_rgba(img: &egui::ColorImage) -> Vec<u8> {
    let mut out = Vec::with_capacity(img.pixels().len() * 4);
    for px in img.pixels() {
        out.extend_from_slice(&px.to_array());
    }
    out
}

fn read_raw_source_rgba(app: &EditorApp, frame: u32, expected_bytes: usize) -> Option<Vec<u8>> {
    let mut src = app.video.raw_frame_source()?;
    let mut buf = Vec::new();
    (src.read_raw_rgba_frame(frame, &mut buf) && buf.len() == expected_bytes).then_some(buf)
}

fn read_fallback_frame_rgba(
    app: &mut EditorApp,
    frame: u32,
    w: u32,
    h: u32,
    expected_bytes: usize,
    raw: bool,
) -> Option<(Vec<u8>, bool)> {
    let expected_size = [w as usize, h as usize];
    // A previous composited preview may still have the requested frame number
    // while rotation, HDR or deinterlacing awaits recomposition.
    let frame_matches = app
        .video
        .presented_frame()
        .is_none_or(|p| p == frame && app.video.presented_frame_exact(frame));
    let overlay_matches = frame_matches && !raw && app.video.snapshot_overlay_current();
    let exact_rgba = |slice: Option<&[u8]>| -> Option<Vec<u8>> {
        slice
            .filter(|b| b.len() == expected_bytes)
            .map(<[u8]>::to_vec)
    };
    let exact_image = |video: &dyn crate::media::VideoProvider| -> Option<Vec<u8>> {
        overlay_matches
            .then(|| {
                video
                    .frame_image(frame)
                    .filter(|im| im.resolution() == expected_size)
                    .map(|im| color_image_to_rgba(im))
            })
            .flatten()
    };
    if raw {
        let px = frame_matches
            .then(|| exact_rgba(app.video.raw_frame_rgba(frame)))
            .flatten()
            // Even an exact preview may already have subtitles burned into it.
            .or_else(|| read_raw_source_rgba(app, frame, expected_bytes))?;
        return Some((px, false));
    }

    let _ = app.composite_dummy_video_if_needed();
    if let Some(px) = overlay_matches
        .then(|| exact_rgba(app.video.frame_rgba(frame)))
        .flatten()
    {
        return Some((px, false));
    }
    if let Some(px) = frame_matches
        .then(|| exact_rgba(app.video.raw_frame_rgba(frame)))
        .flatten()
        .or_else(|| read_raw_source_rgba(app, frame, expected_bytes))
    {
        return Some((px, true));
    }
    exact_image(&*app.video).map(|px| (px, false))
}

pub(crate) fn capture_video_frame_rgba(
    app: &mut EditorApp,
    raw: bool,
) -> Result<(u32, u32, Vec<u8>), AppError> {
    if app.shell.playback.is_none() {
        return Err(AppError::Media("no video is loaded".to_owned()));
    }
    let frame = app
        .shell
        .playback
        .as_ref()
        .map_or(0, playback::PlaybackController::current_frame);
    if !raw {
        // A capture command can run before this UI frame's normal subtitle push.
        app.sync_video_subtitles();
    }
    if let Some(snap) = app.video.capture_snapshot_rgba(frame, raw) {
        return Ok(snap);
    }
    // The fallback pixels are in the video's coded orientation, like the buffer length below; the
    // provider snapshot above is already upright. Rotate to upright, then draw the subtitles and
    // report the size at that same upright size.
    let w = app.video.width();
    let h = app.video.height();
    let expected_bytes = usize::try_from(w)
        .ok()
        .and_then(|wu| usize::try_from(h).ok().and_then(|hu| wu.checked_mul(hu)))
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| AppError::Media("video frame dimensions overflow".to_owned()))?;
    let (coded_rgba, needs_compositing) =
        read_fallback_frame_rgba(app, frame, w, h, expected_bytes, raw).ok_or_else(|| {
            let message = if raw {
                app.shell
                    .catalog
                    .get("error-raw-frame-unavailable")
                    .unwrap_or("No frame without subtitles is available.")
            } else {
                "current video frame RGBA pixels are unavailable"
            };
            AppError::Media(message.to_owned())
        })?;
    let rot_deg = app.effective_display_rotation_deg();
    let (w, h, mut rgba) = if rot_deg == 0 {
        (w, h, coded_rgba)
    } else {
        crate::sign_tracker_host::rotate_rgba_cw_u8(w, h, coded_rgba, rot_deg)
    };
    if needs_compositing {
        let tc = app.active_video_timecodes();
        let time_ms = tc.frame_to_time_ms(frame, TimeType::Exact);
        // Include text still being typed in the edit box, like the live preview does.
        let script = if crate::second_sub_bridge::video_target_is_second(app)
            && let Some(sec) = app.second_sub.as_ref()
        {
            sec.doc.snapshot_script_with_pending_amend()
        } else {
            app.shell.doc.snapshot_script_with_pending_amend()
        };
        app.renderer
            .try_render_over_frame(&script, time_ms, w, h, &mut rgba)
            .map_err(AppError::Media)?;
    }
    Ok((w, h, rgba))
}

/// Captures the current displayed video frame (`raw = false` with subtitles, `raw = true` raw)
/// and writes it as a PNG via the save-file picker.
pub(crate) fn save_video_frame_dialog(app: &mut EditorApp, raw: bool) -> Result<(), AppError> {
    let (w, h, rgba) = capture_video_frame_rgba(app, raw)?;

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
    let initial_dir = resolve_screenshot_dir_with_known(
        &app.shell.settings.video.screenshot_path,
        app.video_path.as_deref(),
        app.current_path.as_deref(),
        app.known_folder_resolver,
    );
    let Some(dest) = app.file_dialogs.as_mut().and_then(|d| {
        d.pick_save_in_dir(
            &title,
            initial_dir.as_deref(),
            default_name,
            &[("PNG Image (*.png)", &["png"])],
        )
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

/// Resolves `VideoPrefs::screenshot_path` (`?video`, `?script`, `Desktop`, `Pictures`, or explicit path)
/// to a concrete initial directory for screenshot save dialogs.
#[cfg(test)]
pub(crate) fn resolve_screenshot_dir(
    template: &str,
    video_path: Option<&std::path::Path>,
    script_path: Option<&std::path::Path>,
) -> Option<std::path::PathBuf> {
    resolve_screenshot_dir_with_known(template, video_path, script_path, None)
}

pub(crate) fn resolve_screenshot_dir_with_known(
    template: &str,
    video_path: Option<&std::path::Path>,
    script_path: Option<&std::path::Path>,
    known_folder_resolver: Option<fn(&str) -> Option<std::path::PathBuf>>,
) -> Option<std::path::PathBuf> {
    let trimmed = template.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("?video") {
        return video_path
            .and_then(std::path::Path::parent)
            .filter(|p| !p.as_os_str().is_empty())
            .map(std::path::Path::to_path_buf)
            .or_else(|| {
                script_path
                    .and_then(std::path::Path::parent)
                    .filter(|p| !p.as_os_str().is_empty())
                    .map(std::path::Path::to_path_buf)
            });
    }
    if trimmed.eq_ignore_ascii_case("?script") {
        return script_path
            .and_then(std::path::Path::parent)
            .filter(|p| !p.as_os_str().is_empty())
            .map(std::path::Path::to_path_buf);
    }
    let known_name = if trimmed.eq_ignore_ascii_case("Desktop") {
        Some("Desktop")
    } else if trimmed.eq_ignore_ascii_case("Pictures") {
        Some("Pictures")
    } else {
        None
    };
    if let Some(canon) = known_name {
        if let Some(dir) = known_folder_resolver.and_then(|f| f(canon)) {
            return Some(dir);
        }
        if let Some(home) = user_dirs::var_dir("USERPROFILE").or_else(|| user_dirs::var_dir("HOME"))
        {
            return Some(home.join(canon));
        }
        return None;
    }
    let p = std::path::PathBuf::from(trimmed);
    if p.is_absolute() {
        Some(p)
    } else if let Some(base) = video_path
        .and_then(std::path::Path::parent)
        .or_else(|| script_path.and_then(std::path::Path::parent))
    {
        Some(base.join(p))
    } else {
        Some(p)
    }
}

pub(crate) fn save_audio_clip_dialog(
    app: &mut EditorApp,
    ctx: Option<&egui::Context>,
) -> Result<(), AppError> {
    if app.audio.is_none() {
        return Err(AppError::Audio("no audio source is loaded".to_owned()));
    }
    let selected = app.shell.grid.model.selected_indices();
    let (start_ms, end_ms) = if selected.len() >= 2
        && let Some(sec) = app.shell.doc.script().events_section()
    {
        let mut min_start = i64::MAX;
        let mut max_end = i64::MIN;
        for idx in selected {
            if let Some(ev) = sec.get_event(idx) {
                min_start = min_start.min(i64::from(ev.start().as_cs()) * 10);
                max_end = max_end.max(i64::from(ev.end().as_cs()) * 10);
            }
        }
        if min_start <= max_end {
            let s = min_start.max(0);
            (s, max_end.max(s.saturating_add(1)))
        } else {
            let sel = app.shell.audio.active_selection;
            let s = sel.start_ms.max(0);
            (s, sel.end_ms.max(s.saturating_add(1)))
        }
    } else {
        let sel = app.shell.audio.active_selection;
        let s = sel.start_ms.max(0);
        (s, sel.end_ms.max(s.saturating_add(1)))
    };
    let title = app
        .shell
        .catalog
        .get("grid-ctx-create-audio-clip")
        .unwrap_or("Create audio clip")
        .trim_end_matches("...")
        .to_owned();
    let Some(dest) = app
        .file_dialogs
        .as_mut()
        .and_then(|d| d.pick_save_filtered(&title, "clip.wav", &[("WAV Audio (*.wav)", &["wav"])]))
    else {
        return Ok(());
    };
    start_background_wav_export(app, &dest, start_ms, end_ms, ctx.cloned())
}

enum ExportJobWork {
    Prepared(crate::media::DirectWavClipWriter),
    ClipFactory(crate::media::ClipReaderFactory),
    MonoPcm { sr: u32, samples: Vec<i16> },
}

fn prepare_export_job_work(
    audio: &dyn AudioProvider,
    dest: &Path,
    start_ms: i64,
    end_ms: i64,
    cancel: &Arc<AtomicBool>,
) -> Result<Option<ExportJobWork>, AppError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(AppError::Audio("WAV export cancelled.".to_owned()));
    }
    if let Some(prepared) = audio.prepare_wav_export(dest, start_ms, end_ms) {
        return Ok(Some(ExportJobWork::Prepared(prepared)));
    }
    if let Some(clip_factory) = audio.prepare_clip_reader_with_cancel(Arc::clone(cancel)) {
        let sr = audio.sample_rate().max(1);
        let ch = audio.channels().max(1);
        let dur_ms = audio.duration_ms().max(0);
        if dur_ms <= 0 || start_ms >= dur_ms {
            return Err(AppError::Audio(format!(
                "audio clip start ({start_ms} ms) is outside audio duration ({dur_ms} ms)"
            )));
        }
        let cs = start_ms.clamp(0, dur_ms - 1);
        let ce = end_ms.clamp(cs.saturating_add(1), dur_ms);
        let start_sample =
            u64::try_from((u128::try_from(cs).unwrap_or(0) * u128::from(sr)) / 1_000).unwrap_or(0);
        let end_sample =
            u64::try_from((u128::try_from(ce).unwrap_or(0) * u128::from(sr)) / 1_000).unwrap_or(0);
        let total_u64 = end_sample.saturating_sub(start_sample).max(1);
        // Fast lower-bound precheck (16-bit minimum output depth); exact `bits_per_sample / 8`
        // enforcement for 24-bit/32-bit sources executes in `write_clip_reader_wav_cancellable`.
        check_wav_payload_limit(total_u64.saturating_mul(u64::from(ch)).saturating_mul(2))
            .map_err(AppError::Audio)?;
        return Ok(Some(ExportJobWork::ClipFactory(clip_factory)));
    }
    if let Some(res) = audio.open_clip_reader_with_cancel(cancel) {
        res.map_err(AppError::Audio)?;
        return Ok(None);
    }
    let sr = audio.sample_rate().max(1);
    let dur_ms = audio.duration_ms().max(0);
    if dur_ms <= 0 || start_ms >= dur_ms {
        return Err(AppError::Audio(format!(
            "audio clip start ({start_ms} ms) is outside audio duration ({dur_ms} ms)"
        )));
    }
    let clamped_start = start_ms.clamp(0, dur_ms - 1);
    let clamped_end = end_ms.clamp(clamped_start.saturating_add(1), dur_ms);
    let start_sample =
        u64::try_from((u128::try_from(clamped_start).unwrap_or(0) * u128::from(sr)) / 1_000)
            .unwrap_or(0);
    let end_sample =
        u64::try_from((u128::try_from(clamped_end).unwrap_or(0) * u128::from(sr)) / 1_000)
            .unwrap_or(0);
    let total_u64 = end_sample.saturating_sub(start_sample).max(1);
    check_wav_payload_limit(total_u64.saturating_mul(2)).map_err(AppError::Audio)?;
    let total = usize::try_from(total_u64)
        .map_err(|_| AppError::Audio("audio clip length overflows address space".to_owned()))?;
    let start_idx = usize::try_from(start_sample)
        .map_err(|_| AppError::Audio("audio clip start overflows address space".to_owned()))?;
    let mut samples = Vec::with_capacity(total);
    let mut chunk_buf = Vec::with_capacity(16_384);
    let mut offset = 0usize;
    while offset < total {
        let chunk = (total - offset).min(16_384);
        read_mono_chunk(
            audio,
            start_idx.saturating_add(offset),
            chunk,
            &mut chunk_buf,
        )
        .map_err(AppError::Audio)?;
        samples.extend_from_slice(&chunk_buf);
        offset += chunk_buf.len();
    }
    Ok(Some(ExportJobWork::MonoPcm { sr, samples }))
}

pub(crate) fn start_background_wav_export(
    app: &mut EditorApp,
    dest: &Path,
    start_ms: i64,
    end_ms: i64,
    wake: Option<egui::Context>,
) -> Result<(), AppError> {
    if let Some(mut prev) = app.transport.wav_export_job.take() {
        prev.cancel.store(true, Ordering::Release);
        if let Some(h) = prev.join_handle.take() {
            app.transport
                .retired_wav_handles
                .retain(|j| !j.is_finished());
            app.transport.retired_wav_handles.push(h);
        }
    }
    let audio = app
        .audio
        .as_deref()
        .ok_or_else(|| AppError::Audio("no audio source is loaded".to_owned()))?;
    let cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = Arc::clone(&cancel);
    let Some(work) = prepare_export_job_work(audio, dest, start_ms, end_ms, &worker_cancel)? else {
        let dur_ms = audio.duration_ms().max(0);
        if dur_ms <= 0 || start_ms >= dur_ms {
            return Err(AppError::Audio(format!(
                "audio clip start ({start_ms} ms) is outside audio duration ({dur_ms} ms)"
            )));
        }
        export_audio_clip_to_wav(dest, audio, start_ms, end_ms)?;
        let path_str = dest.display().to_string();
        let msg = app.fmt_msg(
            "status-audio-clip-saved",
            &[("path", &path_str)],
            &format!("Saved audio clip to {path_str}"),
        );
        app.notify_status(msg);
        return Ok(());
    };
    let (tx, rx) = mpsc::channel();
    let dest_job = dest.to_path_buf();
    let handle = std::thread::Builder::new()
        .name("hlouis-wav-export".to_owned())
        .spawn(move || {
            let res = if worker_cancel.load(Ordering::Relaxed) {
                Err(AppError::Audio("WAV export cancelled.".to_owned()))
            } else {
                match work {
                    ExportJobWork::Prepared(f) => f(&worker_cancel).map_err(AppError::Audio),
                    ExportJobWork::ClipFactory(factory) => {
                        factory().map_err(AppError::Audio).and_then(|mut r| {
                            if worker_cancel.load(Ordering::Relaxed) {
                                return Err(AppError::Audio("WAV export cancelled.".to_owned()));
                            }
                            write_clip_reader_wav_cancellable(
                                &dest_job,
                                &mut *r,
                                start_ms,
                                end_ms,
                                &worker_cancel,
                            )
                        })
                    }
                    ExportJobWork::MonoPcm { sr, samples } => {
                        write_mono_samples_wav(&dest_job, sr, &samples, &worker_cancel)
                    }
                }
            };
            let _ = tx.send(res.map(|()| dest_job));
            if let Some(ctx) = wake {
                ctx.request_repaint();
            }
        })
        .map_err(AppError::Io)?;

    let path_str = dest.display().to_string();
    let msg = app.fmt_msg(
        "status-audio-clip-exporting",
        &[("path", &path_str)],
        &format!("Exporting audio clip to {path_str}..."),
    );
    app.notify_status(msg);
    app.transport.wav_export_job = Some(WavExportJob {
        cancel,
        rx,
        join_handle: Some(handle),
    });
    Ok(())
}

pub(crate) fn poll_wav_export(app: &mut EditorApp) {
    let Some(mut job) = app.transport.wav_export_job.take() else {
        return;
    };
    match job.rx.try_recv() {
        Ok(res) => {
            let cancelled = job.cancel.load(Ordering::Relaxed);
            if let Some(h) = job.join_handle.take() {
                app.transport
                    .retired_wav_handles
                    .retain(|j| !j.is_finished());
                app.transport.retired_wav_handles.push(h);
            }
            if !cancelled {
                match res {
                    Ok(dest) => {
                        let path_str = dest.display().to_string();
                        let msg = app.fmt_msg(
                            "status-audio-clip-saved",
                            &[("path", &path_str)],
                            &format!("Saved audio clip to {path_str}"),
                        );
                        app.notify_status(msg);
                    }
                    Err(e) => {
                        let err_s = e.to_string();
                        let msg = app.fmt_msg(
                            "err-audio-clip-save-failed",
                            &[("error", &err_s)],
                            &format!("Save audio clip failed: {err_s}"),
                        );
                        app.notify_error(msg);
                    }
                }
            }
        }
        Err(mpsc::TryRecvError::Empty) => {
            app.transport.wav_export_job = Some(job);
        }
        Err(mpsc::TryRecvError::Disconnected) => {
            if let Some(h) = job.join_handle.take() {
                app.transport
                    .retired_wav_handles
                    .retain(|j| !j.is_finished());
                app.transport.retired_wav_handles.push(h);
            }
        }
    }
}

/// Blocks until any active background WAV export job finishes (for deterministic tests).
pub fn wait_for_wav_export(app: &mut EditorApp) {
    let Some(mut job) = app.transport.wav_export_job.take() else {
        return;
    };
    if let Some(h) = job.join_handle.take() {
        let _ = h.join();
    }
    if let Ok(res) = job.rx.try_recv()
        && !job.cancel.load(Ordering::Relaxed)
    {
        match res {
            Ok(dest) => {
                let path_str = dest.display().to_string();
                let msg = app.fmt_msg(
                    "status-audio-clip-saved",
                    &[("path", &path_str)],
                    &format!("Saved audio clip to {path_str}"),
                );
                app.notify_status(msg);
            }
            Err(e) => {
                let err_s = e.to_string();
                let msg = app.fmt_msg(
                    "err-audio-clip-save-failed",
                    &[("error", &err_s)],
                    &format!("Save audio clip failed: {err_s}"),
                );
                app.notify_error(msg);
            }
        }
    }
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

/// Canvas size and script the frame check runs on: the upright video size (what the viewer sees and
/// the renderer lays out against) and the main script including text still being typed.
pub(crate) fn frame_check_inputs(app: &EditorApp) -> (u32, u32, ass_core::ScriptFile) {
    let (uw, uh) = app.upright_video_dimensions();
    (
        uw.max(1),
        uh.max(1),
        app.shell.doc.snapshot_script_with_pending_amend(),
    )
}

pub(crate) fn start_background_frame_check(app: &mut EditorApp, wake: Option<egui::Context>) {
    if app.shell.playback.is_none() {
        app.shell.dialogs.frame_check.video_loaded = false;
        app.shell.dialogs.frame_check.checking = false;
        return;
    }
    let tc = app.active_video_timecodes();
    let fc = app.video.frame_count().max(1);
    let (w, h, script) = frame_check_inputs(app);
    let pts_ms: Vec<i64> = (0..fc)
        .map(|f| tc.frame_to_time_ms(f, TimeType::Exact))
        .collect();
    let doc_inst = app.shell.doc.instance_id();
    let doc_rev = app.shell.doc.revision();
    let video_gen = app.transport.video_gen;
    app.shell.dialogs.frame_check.video_loaded = true;
    app.shell.dialogs.frame_check.checking = true;
    app.shell.dialogs.frame_check.error = None;
    let (tx, rx) = mpsc::channel();
    app.transport.frame_check_rx = Some((doc_inst, doc_rev, video_gen, rx));
    std::thread::spawn(move || {
        let res = check_script(&script, &pts_ms, &tc, w, h).map_err(|e| e.to_string());
        let _ = tx.send(res);
        if let Some(ctx) = wake {
            ctx.request_repaint();
        }
    });
}

pub(crate) fn poll_background_frame_check(app: &mut EditorApp) {
    let Some((inst, rev, vgen, rx)) = app.transport.frame_check_rx.take() else {
        return;
    };
    let still_current = inst == app.shell.doc.instance_id()
        && rev == app.shell.doc.revision()
        && vgen == app.transport.video_gen;
    if !still_current {
        app.shell.dialogs.frame_check.checking = false;
        return;
    }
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
            let msg = app.fmt_msg(
                "err-frame-check-failed",
                &[("error", &err)],
                &format!("Frame check failed: {err}"),
            );
            app.notify_error(msg);
        }
        Err(mpsc::TryRecvError::Empty) => {
            app.transport.frame_check_rx = Some((inst, rev, vgen, rx));
        }
        Err(mpsc::TryRecvError::Disconnected) => {
            app.shell.dialogs.frame_check.checking = false;
        }
    }
}

fn resolve_system_curl_path() -> Result<std::path::PathBuf, UpdateError> {
    #[cfg(windows)]
    {
        let root = std::env::var_os("SystemRoot")
            .or_else(|| std::env::var_os("WINDIR"))
            .ok_or_else(|| {
                UpdateError::Transport("SystemRoot is not set for system curl lookup".to_owned())
            })?;
        let candidate = std::path::PathBuf::from(root)
            .join("System32")
            .join("curl.exe");
        if candidate.is_file() {
            return Ok(candidate);
        }
        Err(UpdateError::Transport(format!(
            "system curl executable not found at {}",
            candidate.display()
        )))
    }
    #[cfg(not(windows))]
    {
        for p in ["/usr/bin/curl", "/bin/curl"] {
            let candidate = std::path::Path::new(p);
            if candidate.is_file() {
                return Ok(candidate.to_path_buf());
            }
        }
        Err(UpdateError::Transport(
            "system curl executable not found in /usr/bin/curl or /bin/curl".to_owned(),
        ))
    }
}

fn build_curl_args<'a>(secs: &'a str, url: &'a str) -> [&'a str; 13] {
    [
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "-fsSL",
        "--max-time",
        secs,
        "-H",
        "Accept: application/vnd.github+json",
        "-H",
        "User-Agent: hlouis-sub-edit",
        "--",
        url,
    ]
}

struct CurlReleaseTransport;

impl ReleaseTransport for CurlReleaseTransport {
    fn fetch_latest_json(&self, url: &str, timeout: Duration) -> Result<String, UpdateError> {
        if !url.starts_with("https://") {
            return Err(UpdateError::Transport(
                "update check requires an explicit https:// URL".to_owned(),
            ));
        }
        let curl_exe = resolve_system_curl_path()?;
        let secs = timeout.as_secs().max(2).to_string();
        let mut cmd = std::process::Command::new(curl_exe);
        cmd.args(build_curl_args(&secs, url));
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

fn check_updates_with_transport(
    current: SemVerWithPre,
    transport: &dyn ReleaseTransport,
) -> Result<UpdateStatus, String> {
    version_check::check_for_updates_from_releases(
        current,
        true,
        version_check::DEFAULT_TIMEOUT,
        transport,
    )
    .map_err(|e| e.to_string())
}

pub(crate) fn start_background_update_check(app: &mut EditorApp, wake: Option<egui::Context>) {
    let uc = &mut app.shell.dialogs.update_checker;
    if !uc.dialog.opt_in || !app.shell.settings.general.check_for_updates {
        uc.checking = false;
        uc.dialog.status = Some(Err(UpdateError::OptInDisabled.to_string()));
        return;
    }
    let current: SemVerWithPre = uc.current;
    uc.checking = true;
    uc.dialog.status = None;
    let (tx, rx) = mpsc::channel();
    app.transport.update_check_rx = Some(rx);
    std::thread::spawn(move || {
        let res = check_updates_with_transport(current, &CurlReleaseTransport);
        let _ = tx.send(res);
        if let Some(ctx) = wake {
            ctx.request_repaint();
        }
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

#[cfg(test)]
mod wav_tests;

#[cfg(test)]
mod tests {
    use super::*;

    struct MockReleaseTransport(&'static str);

    impl ReleaseTransport for MockReleaseTransport {
        fn fetch_latest_json(&self, _url: &str, _timeout: Duration) -> Result<String, UpdateError> {
            Ok(self.0.to_owned())
        }
    }

    #[test]
    fn host_update_check_uses_semver_with_pre_to_detect_matching_stable_release() {
        let pre = SemVerWithPre::parse("1.2.0-rc.1").expect("prerelease");
        let transport = MockReleaseTransport(
            r#"{"tag_name":"v1.2.0","name":"v1.2.0","html_url":"https://example.invalid/r","body":"notes","published_at":"2026-01-01T00:00:00Z","draft":false,"prerelease":false}"#,
        );
        let status = check_updates_with_transport(pre, &transport).expect("update status");
        assert!(matches!(status, UpdateStatus::UpdateAvailable { .. }));

        let helper_only = MockReleaseTransport(
            r#"[{"tag_name":"native-deps-v2","name":"Native Deps","draft":false,"prerelease":false}]"#,
        );
        let cur = SemVerWithPre::stable(version_check::SemVer {
            major: 0,
            minor: 1,
            patch: 0,
        });
        let floor = ui_dialogs::UpdateCheckerUiState::default().current;
        assert_eq!(
            floor, cur,
            "branding must not change stable tag eligibility"
        );
        assert!(matches!(
            check_updates_with_transport(floor, &transport),
            Ok(UpdateStatus::UpdateAvailable { .. })
        ));
        assert_eq!(
            check_updates_with_transport(cur, &helper_only).expect("skip non-semver release tag"),
            UpdateStatus::UpToDate { current: cur.core }
        );
    }

    #[test]
    fn w14_wav_export_limits_odd_bytes_and_frame_check_stale_video_gen() {
        // #35: reject oversize RIFF WAV payloads and odd trailing sample bytes cleanly.
        assert!(check_wav_payload_limit(MAX_WAV_PAYLOAD_BYTES).is_ok());
        assert!(check_wav_payload_limit(MAX_WAV_PAYLOAD_BYTES + 1).is_err());

        let tmp = tempfile::NamedTempFile::new().expect("tmp");
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 48_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut bw = BufWriter::new(File::create(tmp.path()).expect("create"));
        let mut writer = hound::WavWriter::new(&mut bw, spec).expect("wav writer");
        let err = write_native_samples_to_wav(
            &mut writer,
            &[1u8, 2, 3], // 3 bytes for 2-byte PCM16 sample width
            crate::media::ClipSourceSpec {
                sample_rate: 48_000,
                channels: 1,
                bytes_per_sample: 2,
                bits_per_sample: 16,
                num_samples: 100,
                is_float: false,
            },
        )
        .expect_err("odd trailing byte must error cleanly");
        assert!(err.contains("invalid native sample buffer length"));

        // #122: frame_check ignores stale video_gen reports after transport.invalidate().
        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        let (tx, rx) = mpsc::channel();
        app.shell.dialogs.frame_check.checking = true;
        let stale_gen = app.transport.video_gen;
        app.transport.frame_check_rx = Some((
            app.shell.doc.instance_id(),
            app.shell.doc.revision(),
            stale_gen,
            rx,
        ));
        app.transport.invalidate();
        assert_ne!(app.transport.video_gen, stale_gen);
        let _ = tx.send(Ok(frame_check::FrameCheckReport {
            results: Vec::new(),
            frames: 0,
        }));
        poll_background_frame_check(&mut app);
        assert!(!app.shell.dialogs.frame_check.has_run);
        assert_eq!(app.shell.dialogs.frame_check.mismatches.len(), 0);
        assert!(!app.shell.dialogs.frame_check.checking);

        // #136-app: start_background_update_check honours check_for_updates=false.
        app.shell.dialogs.update_checker.dialog.opt_in = true;
        app.shell.settings.general.check_for_updates = false;
        start_background_update_check(&mut app, None);
        assert!(!app.shell.dialogs.update_checker.checking);
        assert!(matches!(
            app.shell.dialogs.update_checker.dialog.status,
            Some(Err(_))
        ));
    }

    #[test]
    fn w16_schema_v4_resolve_screenshot_dir() {
        let vid = Path::new(r"C:\media\ep01.mkv");
        let sub = Path::new(r"C:\subs\ep01.ass");

        assert_eq!(
            resolve_screenshot_dir("?video", Some(vid), Some(sub)),
            Some(PathBuf::from(r"C:\media"))
        );
        assert_eq!(
            resolve_screenshot_dir("?video", None, Some(sub)),
            Some(PathBuf::from(r"C:\subs"))
        );
        assert_eq!(
            resolve_screenshot_dir("?script", Some(vid), Some(sub)),
            Some(PathBuf::from(r"C:\subs"))
        );
        assert_eq!(
            resolve_screenshot_dir("snaps", Some(vid), Some(sub)),
            Some(PathBuf::from(r"C:\media").join("snaps"))
        );
        assert_eq!(
            resolve_screenshot_dir(r"D:\shots", Some(vid), Some(sub)),
            Some(PathBuf::from(r"D:\shots"))
        );
    }

    #[test]
    fn w19_snapshot_fallback_never_exports_pre_change_preview() {
        struct PendingRedraw {
            tc: keyframes::Timecodes,
            exact: bool,
            overlay_current: bool,
            image: Option<Arc<egui::ColorImage>>,
        }
        impl crate::media::VideoProvider for PendingRedraw {
            fn width(&self) -> u32 {
                4
            }
            fn height(&self) -> u32 {
                2
            }
            fn frame_count(&self) -> u32 {
                1
            }
            fn timecodes(&self) -> &keyframes::Timecodes {
                &self.tc
            }
            fn keyframes(&self) -> &[u32] {
                &[0]
            }
            fn frame_rgba(&self, _: u32) -> Option<&[u8]> {
                self.image.is_none().then_some(&[0xDD; 32])
            }
            fn frame_image(&self, _: u32) -> Option<&Arc<egui::ColorImage>> {
                self.image.as_ref()
            }
            fn presented_frame(&self) -> Option<u32> {
                Some(0)
            }
            fn presented_frame_exact(&self, _: u32) -> bool {
                self.exact
            }
            fn snapshot_overlay_current(&self) -> bool {
                self.overlay_current
            }
        }

        let tc = keyframes::Timecodes::from_cfr(24_000, 1_001).unwrap();
        let mut app = EditorApp::new_without_demo_media(ass_core::ScriptFile::new_default());
        app.shell.attach_video(tc.clone(), 1, vec![0], 4, 2);
        for image in [
            None,
            Some(Arc::new(egui::ColorImage::filled(
                [4, 2],
                egui::Color32::WHITE,
            ))),
        ] {
            for (exact, overlay_current) in [(false, true), (true, false), (true, true)] {
                app.video = Box::new(PendingRedraw {
                    tc: tc.clone(),
                    exact,
                    overlay_current,
                    image: image.clone(),
                });
                assert!(capture_video_frame_rgba(&mut app, true).is_err());
                let snapshot = capture_video_frame_rgba(&mut app, false);
                if exact && overlay_current {
                    let expected = if image.is_some() { 0xFF } else { 0xDD };
                    assert_eq!(snapshot.expect("exact preview").2, vec![expected; 32]);
                } else {
                    assert!(snapshot.is_err());
                }
            }
        }
    }

    #[test]
    fn task_a_capture_video_frame_rgba_prefers_provider_capture_snapshot() {
        use crate::media::VideoProvider;
        use keyframes::Timecodes;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        struct SnapshotMockVideo {
            tc: Timecodes,
            called_raw: Arc<AtomicBool>,
            called_sub: Arc<AtomicBool>,
        }

        impl VideoProvider for SnapshotMockVideo {
            fn width(&self) -> u32 {
                1920
            }
            fn height(&self) -> u32 {
                1080
            }
            fn frame_count(&self) -> u32 {
                10
            }
            fn timecodes(&self) -> &Timecodes {
                &self.tc
            }
            fn keyframes(&self) -> &[u32] {
                &[0]
            }
            fn frame_rgba(&self, _frame: u32) -> Option<&[u8]> {
                None
            }
            fn capture_snapshot_rgba(
                &mut self,
                frame: u32,
                raw: bool,
            ) -> Option<(u32, u32, Vec<u8>)> {
                assert_eq!(frame, 0);
                if raw {
                    self.called_raw.store(true, Ordering::SeqCst);
                    Some((4, 2, vec![10u8; 4 * 2 * 4]))
                } else {
                    self.called_sub.store(true, Ordering::SeqCst);
                    Some((4, 2, vec![20u8; 4 * 2 * 4]))
                }
            }
        }

        let called_raw = Arc::new(AtomicBool::new(false));
        let called_sub = Arc::new(AtomicBool::new(false));
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("tc");
        let mut app = EditorApp::new_without_demo_media(ass_core::ScriptFile::new_default());
        app.shell.attach_video(tc.clone(), 10, vec![0], 1920, 1080);
        app.video = Box::new(SnapshotMockVideo {
            tc,
            called_raw: Arc::clone(&called_raw),
            called_sub: Arc::clone(&called_sub),
        });

        let (sw, sh, sub_px) = capture_video_frame_rgba(&mut app, false).expect("sub snapshot");
        assert!(called_sub.load(Ordering::SeqCst));
        assert_eq!((sw, sh), (4, 2));
        assert_eq!(&sub_px[..4], &[20, 20, 20, 20]);

        let (rw, rh, raw_px) = capture_video_frame_rgba(&mut app, true).expect("raw snapshot");
        assert!(called_raw.load(Ordering::SeqCst));
        assert_eq!((rw, rh), (4, 2));
        assert_eq!(&raw_px[..4], &[10, 10, 10, 10]);
    }

    #[test]
    fn opus12_h15_10_h15_12_known_folders_curl_https_and_24bit_wav_limit() {
        fn fake_known(name: &str) -> Option<PathBuf> {
            match name {
                "Desktop" => Some(PathBuf::from(r"C:\Users\aegisub\Desktop")),
                "Pictures" => Some(PathBuf::from(r"C:\Users\aegisub\Pictures")),
                _ => None,
            }
        }
        let vid = Path::new(r"C:\media\ep01.mkv");
        let sub = Path::new(r"C:\subs\ep01.ass");
        assert_eq!(
            resolve_screenshot_dir_with_known("Desktop", Some(vid), Some(sub), Some(fake_known)),
            Some(PathBuf::from(r"C:\Users\aegisub\Desktop"))
        );
        assert_eq!(
            resolve_screenshot_dir_with_known("Pictures", Some(vid), Some(sub), Some(fake_known)),
            Some(PathBuf::from(r"C:\Users\aegisub\Pictures"))
        );

        let args = build_curl_args("10", "https://api.github.com/repos/x/y/releases/latest");
        assert!(args.windows(2).any(|w| w == ["--proto", "=https"]));
        assert!(args.windows(2).any(|w| w == ["--proto-redir", "=https"]));

        // H15-10: 24-bit 2ch reader exceeding 4GB payload rejects before writing disk; cancel aborts.
        #[allow(clippy::items_after_statements)]
        struct Giant24BitReader;
        #[allow(clippy::items_after_statements)]
        impl crate::media::ClipFrameReader for Giant24BitReader {
            fn spec(&self) -> crate::media::ClipSourceSpec {
                crate::media::ClipSourceSpec {
                    sample_rate: 192_000,
                    channels: 2,
                    bits_per_sample: 24,
                    bytes_per_sample: 3,
                    is_float: false,
                    num_samples: 1_000_000_000,
                }
            }
            fn seek(&mut self, _sample_offset: u64) -> Result<(), String> {
                Ok(())
            }
            fn read_frames(
                &mut self,
                _max_frames: usize,
                _out: &mut Vec<u8>,
            ) -> Result<usize, String> {
                Ok(0)
            }
        }
        let tmp = tempfile::tempdir().expect("tempdir");
        let out_wav = tmp.path().join("too_big.wav");
        let mut reader = Giant24BitReader;
        let cancel = AtomicBool::new(false);
        let res = write_clip_reader_wav_cancellable(&out_wav, &mut reader, 0, 5_000_000, &cancel);
        assert!(res.is_err());
        assert!(!out_wav.exists());
    }

    #[test]
    fn opus21_try_render_over_frame_error_propagates() {
        use keyframes::Timecodes;

        struct FailingSubRenderer;
        impl crate::media::SubtitleRenderer for FailingSubRenderer {
            fn render_over_frame(
                &self,
                _script: &ass_core::ScriptFile,
                _time_ms: i64,
                _width: u32,
                _height: u32,
                _frame_rgba: &mut [u8],
            ) -> Vec<crate::media::SubtitleBBox> {
                Vec::new()
            }
            fn try_render_over_frame(
                &self,
                _script: &ass_core::ScriptFile,
                _time_ms: i64,
                _width: u32,
                _height: u32,
                _frame_rgba: &mut [u8],
            ) -> Result<Vec<crate::media::SubtitleBBox>, String> {
                Err("simulated libass render failure".to_owned())
            }
        }

        struct RawFallbackVideo(Timecodes);
        impl crate::media::VideoProvider for RawFallbackVideo {
            fn width(&self) -> u32 {
                4
            }
            fn height(&self) -> u32 {
                2
            }
            fn frame_count(&self) -> u32 {
                4
            }
            fn timecodes(&self) -> &Timecodes {
                &self.0
            }
            fn keyframes(&self) -> &[u32] {
                &[0]
            }
            fn frame_rgba(&self, _frame: u32) -> Option<&[u8]> {
                None
            }
            fn raw_frame_rgba(&self, _frame: u32) -> Option<&[u8]> {
                static RAW: [u8; 4 * 2 * 4] = [0xAA; 4 * 2 * 4];
                Some(&RAW)
            }
        }

        let tc = Timecodes::from_cfr(24_000, 1_001).expect("tc");
        let mut app = EditorApp::new_without_demo_media(ass_core::ScriptFile::new_default());
        app.shell.attach_video(tc.clone(), 4, vec![0], 4, 2);
        app.video = Box::new(RawFallbackVideo(tc));
        app.renderer = Box::new(FailingSubRenderer);
        assert_eq!(
            capture_video_frame_rgba(&mut app, true)
                .expect("clean raw")
                .2,
            vec![0xAA; 32]
        );
        let err = capture_video_frame_rgba(&mut app, false)
            .expect_err("Opus #21: render error must propagate instead of saving raw frame");
        assert!(err.to_string().contains("simulated libass render failure"));
    }

    #[test]
    fn opus30_wav_prepare_cancel_uses_job_cancel_flag() {
        use audio_peaks::PeakBucket;

        struct CancelSpyAudio(Arc<AtomicBool>);
        impl crate::media::AudioProvider for CancelSpyAudio {
            fn sample_rate(&self) -> u32 {
                48_000
            }
            fn channels(&self) -> u16 {
                2
            }
            fn duration_ms(&self) -> i64 {
                5_000
            }
            fn read_mono_i16(&self, _start_sample: usize, _count: usize, _out: &mut Vec<i16>) {}
            fn query_peaks_into(
                &self,
                _start_ms: i64,
                _end_ms: i64,
                _width_px: usize,
                _out: &mut Vec<PeakBucket>,
            ) {
            }
            fn prepare_clip_reader_with_cancel(
                &self,
                job_cancel: Arc<AtomicBool>,
            ) -> Option<crate::media::ClipReaderFactory> {
                self.0.store(true, Ordering::SeqCst);
                Some(Box::new(move || {
                    if job_cancel.load(Ordering::Acquire) {
                        Err("cancelled via WavExportJob".to_owned())
                    } else {
                        Err("unexpected non-cancelled call".to_owned())
                    }
                }))
            }
        }

        let saw_flag = Arc::new(AtomicBool::new(false));
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let aud = CancelSpyAudio(Arc::clone(&saw_flag));
        let work = prepare_export_job_work(&aud, Path::new("out.wav"), 0, 1_000, &cancel_flag)
            .expect("work")
            .expect("clip factory");
        assert!(saw_flag.load(Ordering::SeqCst));
        cancel_flag.store(true, Ordering::SeqCst);
        match work {
            ExportJobWork::ClipFactory(f) => {
                let err = f().err().expect("cancelled job error");
                assert!(err.contains("cancelled via WavExportJob"));
            }
            _ => panic!("expected ClipFactory work"),
        }
    }
}
