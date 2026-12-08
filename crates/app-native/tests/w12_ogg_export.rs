//! End-to-end native OGG Vorbis / OGG Opus & 24-bit WAV integration tests:
//! - Deterministic embedded `vorbis_stereo_48k.ogg` (440 Hz L / 880 Hz R) & `opus_stereo_48k.ogg`
//! - `NativeFactory::open_audio` -> PCM decode -> waveform peaks -> STFT spectrum
//! - Multi-line `Save Selected Line Audio...` -> lossless Stereo 48 kHz 32-bit IEEE Float WAV
//! - Native 24-bit Stereo WAV decode + lossless 24-bit Stereo WAV clip preservation

#![allow(clippy::expect_used, clippy::unwrap_used)]

use app_core::EditorApp;
use app_core::media::{FileDialogs, PickKind};
use app_native::NativeFactory;
use ass_core::{AssEvent, AssTime, ScriptFile};
use playback::Clock;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tempfile::TempDir;
use theme::ThemeSpec;

const OGG_VORBIS_FIXTURE: &[u8] = include_bytes!("fixtures/vorbis_stereo_48k.ogg");
const OGG_OPUS_FIXTURE: &[u8] = include_bytes!("fixtures/opus_stereo_48k.ogg");

struct ZeroClock;
impl Clock for ZeroClock {
    fn now_ns(&self) -> u64 {
        0
    }
}

struct MockSaveDialogs(Option<PathBuf>);
impl FileDialogs for MockSaveDialogs {
    fn pick_file(&mut self, _kind: PickKind) -> Option<PathBuf> {
        None
    }
    fn pick_save(&mut self, _suggested_name: &str) -> Option<PathBuf> {
        self.0.take()
    }
}

struct ParsedWav {
    is_float: bool,
    channels: u16,
    sample_rate: u32,
    bits_per_sample: u16,
    data_bytes: Vec<u8>,
}

fn parse_wav_file(bytes: &[u8]) -> ParsedWav {
    assert!(bytes.len() >= 44, "WAV file too short: {}", bytes.len());
    assert_eq!(&bytes[0..4], b"RIFF");
    assert_eq!(&bytes[8..12], b"WAVE");
    let mut pos = 12usize;
    let mut fmt_tag = 0u16;
    let mut subfmt_tag = 0u16;
    let mut channels = 0u16;
    let mut sample_rate = 0u32;
    let mut bits_per_sample = 0u16;
    let mut data_bytes = Vec::new();
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let sz = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
        pos += 8;
        let end = pos.saturating_add(sz).min(bytes.len());
        let chunk = &bytes[pos..end];
        if id == b"fmt " && chunk.len() >= 16 {
            fmt_tag = u16::from_le_bytes(chunk[0..2].try_into().unwrap());
            channels = u16::from_le_bytes(chunk[2..4].try_into().unwrap());
            sample_rate = u32::from_le_bytes(chunk[4..8].try_into().unwrap());
            bits_per_sample = u16::from_le_bytes(chunk[14..16].try_into().unwrap());
            if fmt_tag == 0xFFFE && chunk.len() >= 26 {
                subfmt_tag = u16::from_le_bytes(chunk[24..26].try_into().unwrap());
            }
        } else if id == b"data" {
            data_bytes = chunk.to_vec();
        }
        pos = end + (sz & 1);
    }
    let effective_tag = if fmt_tag == 0xFFFE {
        subfmt_tag
    } else {
        fmt_tag
    };
    assert!(
        effective_tag == 1 || effective_tag == 3,
        "unexpected WAV format tag {fmt_tag:#x} / sub {subfmt_tag:#x}"
    );
    ParsedWav {
        is_float: effective_tag == 3,
        channels,
        sample_rate,
        bits_per_sample,
        data_bytes,
    }
}

fn make_stereo_24bit_wav_bytes() -> Vec<u8> {
    let sr = 48_000u32;
    let frames = 16_800u32; // 350 ms
    let data_len = frames * 2 * 3;
    let mut out = Vec::with_capacity(44 + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&sr.to_le_bytes());
    out.extend_from_slice(&(sr * 6).to_le_bytes());
    out.extend_from_slice(&6u16.to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    // Write distinct L (+4_000_000) and R (-2_000_000) 24-bit signed LE values.
    let l = 4_000_000i32.to_le_bytes();
    let r = (-2_000_000i32).to_le_bytes();
    for _ in 0..frames {
        out.extend_from_slice(&l[0..3]);
        out.extend_from_slice(&r[0..3]);
    }
    out
}

fn wait_audio_ready(app: &mut EditorApp, ctx: &egui::Context, min_dur_ms: i64, label: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        app.media_pre_show(&ZeroClock);
        app.media_post_show(ctx, &ZeroClock);
        if let Some(ref a) = app.audio
            && a.duration_ms() >= min_dur_ms
            && !a.is_decoding()
        {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("{label}: timed out waiting for decode");
}

fn wait_wav_export(app: &mut EditorApp, label: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        app.media_pre_show(&ZeroClock);
        if !app.is_wav_export_in_progress() {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("{label}: timed out waiting for WAV export");
}

fn verify_ogg_decode_peaks_spectrum_and_float_export(name: &str, bytes: &[u8]) {
    let dir = TempDir::new().expect("tempdir");
    let ogg_path = dir.path().join(name);
    let out_wav = dir.path().join("exported.wav");
    std::fs::write(&ogg_path, bytes).expect("write ogg fixture");

    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    sec.push_event(AssEvent::dialogue(
        AssTime::from_cs(4),
        AssTime::from_cs(12),
        "First".to_owned(),
    ));
    sec.push_event(AssEvent::dialogue(
        AssTime::from_cs(14),
        AssTime::from_cs(28),
        "Second".to_owned(),
    ));

    let mut app = EditorApp::new_without_demo_media(script);
    app.factory = Some(Box::new(NativeFactory::new()));
    app.file_dialogs = Some(Box::new(MockSaveDialogs(Some(out_wav.clone()))));
    let ctx = egui::Context::default();
    app.open_audio(&ogg_path, &ctx).expect("open ogg audio");
    wait_audio_ready(&mut app, &ctx, 250, name);

    {
        let a = app.audio.as_ref().expect("loaded audio");
        assert_eq!(a.channels(), 2);
        assert_eq!(a.sample_rate(), 48_000);
        let mut peaks = Vec::new();
        a.query_peaks_into(0, 300, 48, &mut peaks);
        assert_eq!(peaks.len(), 48);
        assert!(
            peaks.iter().any(|p| p.max > 500 || p.min < -500),
            "{name}: expected non-zero waveform peaks"
        );
    }

    // Exercise STFT spectrum computation & wait for non-uniform spectrogram pixels.
    let pal = theme::palette(ThemeSpec::Dark);
    let mut pixels = Vec::new();
    let spec_deadline = Instant::now() + Duration::from_secs(6);
    let mut spec_non_uniform = false;
    while Instant::now() < spec_deadline {
        app.media_pre_show(&ZeroClock);
        app.media_post_show(&ctx, &ZeroClock);
        let a = app.audio.as_ref().expect("audio");
        if a.render_spectrum_into(0, 300, 48, 32, &pal, &mut pixels)
            && pixels.len() == 48 * 32
            && pixels.iter().any(|&px| px != pixels[0])
        {
            spec_non_uniform = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        spec_non_uniform,
        "{name}: expected non-uniform STFT spectrum output"
    );

    // Select both lines ([40ms..280ms]) and export via Save Selected Line Audio...
    app.shell.doc.set_selection(Some(0), &[0, 1]);
    app.shell.grid.model.set_selection(Some(0), &[0, 1]);
    app.execute_command("audio/save/clip")
        .expect("export ogg clip");
    wait_wav_export(&mut app, name);

    let wav_bytes = std::fs::read(&out_wav).expect("read exported wav");
    let parsed = parse_wav_file(&wav_bytes);
    assert!(parsed.is_float, "{name}: expected 32-bit IEEE Float WAV");
    assert_eq!(parsed.channels, 2);
    assert_eq!(parsed.sample_rate, 48_000);
    assert_eq!(parsed.bits_per_sample, 32);

    let frames = parsed.data_bytes.len() / 8;
    assert!(
        (9_000..=12_500).contains(&frames),
        "{name}: unexpected exported frame count {frames} for 240ms @ 48kHz"
    );
    let mut sum_sq_l = 0.0f64;
    let mut sum_sq_r = 0.0f64;
    let mut max_diff = 0.0f32;
    for chunk in parsed.data_bytes.as_chunks::<8>().0 {
        let l = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        let r = f32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
        sum_sq_l += f64::from(l) * f64::from(l);
        sum_sq_r += f64::from(r) * f64::from(r);
        max_diff = max_diff.max((l - r).abs());
    }
    let rms_l = (sum_sq_l / frames as f64).sqrt();
    let rms_r = (sum_sq_r / frames as f64).sqrt();
    assert!(rms_l > 0.05, "{name}: quiet L channel rms={rms_l}");
    assert!(rms_r > 0.05, "{name}: quiet R channel rms={rms_r}");
    assert!(
        max_diff > 0.05,
        "{name}: L/R channels appear mono-mixed (max_diff={max_diff})"
    );
}

#[test]
fn w12_native_ogg_vorbis_e2e_peaks_spectrum_and_lossless_32f_export() {
    verify_ogg_decode_peaks_spectrum_and_float_export("vorbis_stereo_48k.ogg", OGG_VORBIS_FIXTURE);
}

#[test]
fn w12_native_ogg_opus_e2e_peaks_spectrum_and_lossless_32f_export() {
    verify_ogg_decode_peaks_spectrum_and_float_export("opus_stereo_48k.ogg", OGG_OPUS_FIXTURE);
}

#[test]
fn w12_native_stereo_24bit_wav_exports_as_lossless_stereo_24bit() {
    let dir = TempDir::new().expect("tempdir");
    let src_wav = dir.path().join("src_24bit.wav");
    let out_wav = dir.path().join("clip_24bit.wav");
    std::fs::write(&src_wav, make_stereo_24bit_wav_bytes()).expect("write 24bit wav");

    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(5),
            AssTime::from_cs(20),
            "Line".to_owned(),
        ));
    let mut app = EditorApp::new_without_demo_media(script);
    app.factory = Some(Box::new(NativeFactory::new()));
    app.file_dialogs = Some(Box::new(MockSaveDialogs(Some(out_wav.clone()))));
    let ctx = egui::Context::default();
    app.open_audio(&src_wav, &ctx).expect("open 24bit wav");
    wait_audio_ready(&mut app, &ctx, 300, "24-bit WAV decode");

    app.shell.audio.active_selection.start_ms = 50;
    app.shell.audio.active_selection.end_ms = 200;
    app.execute_command("audio/save/clip")
        .expect("export 24bit clip");
    wait_wav_export(&mut app, "24-bit WAV export");

    let wav_bytes = std::fs::read(&out_wav).expect("read exported 24bit wav");
    let parsed = parse_wav_file(&wav_bytes);
    assert!(!parsed.is_float);
    assert_eq!(parsed.channels, 2);
    assert_eq!(parsed.sample_rate, 48_000);
    assert_eq!(parsed.bits_per_sample, 24);
    assert_eq!(parsed.data_bytes.len(), 7_200 * 2 * 3);
    let first_l = i32::from_le_bytes([
        0,
        parsed.data_bytes[0],
        parsed.data_bytes[1],
        parsed.data_bytes[2],
    ]) >> 8;
    let first_r = i32::from_le_bytes([
        0,
        parsed.data_bytes[3],
        parsed.data_bytes[4],
        parsed.data_bytes[5],
    ]) >> 8;
    assert_eq!(first_l, 4_000_000);
    assert_eq!(first_r, -2_000_000);
}
