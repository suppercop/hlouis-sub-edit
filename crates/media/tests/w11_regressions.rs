//! Wave 11 Track W11-A regression tests for `media`:
//! - B-01: Unify positive `FileStartTime` (e.g. BDAV `.m2ts` `PTS = 600 s`) to 0-based timeline
//!   across `BestSourceProvider`, `QuickVideo`, `HybridVideo`, `BestSourceAudio`, and `StreamingAudio`
//! - B-07 / B-16: Align `StreamingAudio` video-relative anchor with `BestAudioSource` (`AdjustDelay = -1`)
//!   and expose `start_time_s` on `StreamingAudio`

#![allow(clippy::expect_used, clippy::unwrap_used)]

use media::{
    AudioProvider, BestSourceAudio, BestSourceOptions, BestSourceProvider, FastOpen, HybridOptions,
    HybridVideo, IndexCache, ProviderKind, QuickVideo, StreamingAudio, UpgradeStatus,
    VideoProvider,
};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

struct TempScratch {
    dir: PathBuf,
}

impl TempScratch {
    fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("{prefix}_{}_{}", std::process::id(), nanos));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self { dir }
    }
}

impl Drop for TempScratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn find_ffmpeg() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("HLOUIS_FFMPEG") {
        let path = PathBuf::from(p);
        if path.exists() {
            return Some(path);
        }
    }
    let native = std::env::var("HLOUIS_NATIVE_DIR").map_or_else(
        |_| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.native"),
        PathBuf::from,
    );
    let exe = native.join("tools").join("ffmpeg.exe");
    exe.exists().then_some(exe)
}

fn assert_600s_mkv_quick_agreement(
    ffmpeg: &std::path::Path,
    dir: &std::path::Path,
    opts: &BestSourceOptions,
    h_opts: &HybridOptions,
    cancel: &AtomicBool,
) {
    let offset_mkv = dir.join("offset_600s.mkv");
    let st_mkv = Command::new(ffmpeg)
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=64x64:rate=24:duration=1",
            "-c:v",
            "libopenh264",
            "-g",
            "12",
            "-output_ts_offset",
            "600",
        ])
        .arg(&offset_mkv)
        .status()
        .expect("run ffmpeg offset mkv");
    assert!(st_mkv.success());
    let mkv_bs = BestSourceProvider::open(&offset_mkv, opts).expect("open mkv bs");
    assert_eq!(mkv_bs.info().frame_pts_ms[0], 0);
    let mut mkv_hyb =
        HybridVideo::open(&offset_mkv, h_opts, cancel, |_, _| {}).expect("open mkv hybrid");
    assert_eq!(mkv_hyb.info().frame_pts_ms[0], 0);
    let mkv_deadline = Instant::now();
    while !mkv_hyb.poll_packet_map().expect("mkv packet map") {
        assert!(mkv_deadline.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(5));
    }
    let quick_map = mkv_hyb.time_map().expect("quick packet map").clone();
    assert_eq!(quick_map.pts_ns[0], 0);
    assert!(
        quick_map.agrees_with(mkv_bs.time_map().expect("mkv bs map")),
        "Quick packet map must agree with BestSourceProvider on normalized 600s MKV"
    );
}

fn assert_m2ts_zero_origin_decode_and_audio(
    m2ts: &std::path::Path,
    opts: &BestSourceOptions,
    bs: &mut BestSourceProvider,
    cancel: &AtomicBool,
) {
    let mut rgba = Vec::new();
    let p0 = bs.decode_frame_into(0, &mut rgba).expect("bs frame 0");
    assert_eq!(p0, 0);

    let mut quick_direct = QuickVideo::open(m2ts, -1, 1).expect("quick direct");
    assert_eq!(quick_direct.info().frame_pts_ms[0], 0);
    let q0 = quick_direct
        .decode_frame_into(0, &mut rgba)
        .expect("quick frame 0");
    assert_eq!(q0, 0);

    let bs_audio =
        BestSourceAudio::open_with_progress(m2ts, opts, cancel, |_, _| {}).expect("bs audio");
    assert!(
        bs_audio.audio_info().start_time_s.abs() < 0.1,
        "BestSourceAudio start_time_s should be normalized near 0, got {}",
        bs_audio.audio_info().start_time_s
    );
    let stream_audio = StreamingAudio::open(m2ts).expect("stream audio");
    assert!(
        stream_audio.info().start_time_s.abs() < 0.1,
        "StreamingAudio start_time_s should be normalized near 0, got {}",
        stream_audio.info().start_time_s
    );
}

#[test]
fn m2ts_600s_start_offset_normalizes_video_quick_and_audio_to_zero_origin() {
    let Some(ffmpeg) = find_ffmpeg() else {
        return;
    };
    let scratch = TempScratch::new("media_w11_600s");
    let m2ts = scratch.dir.join("bdav_600s.m2ts");
    let st = Command::new(&ffmpeg)
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=64x64:rate=24:duration=2",
            "-f",
            "lavfi",
            "-i",
            "sine=f=440:r=48000:d=2",
            "-c:v",
            "libopenh264",
            "-g",
            "12",
            "-c:a",
            "pcm_bluray",
            "-ar",
            "48000",
            "-ac",
            "2",
            "-output_ts_offset",
            "600",
            "-f",
            "mpegts",
            "-mpegts_m2ts_mode",
            "1",
        ])
        .arg(&m2ts)
        .status()
        .expect("run ffmpeg m2ts");
    assert!(st.success(), "ffmpeg failed creating 600s M2TS");

    let opts = BestSourceOptions {
        cache: IndexCache::Disabled,
        threads: 1,
        ..BestSourceOptions::default()
    };
    let mut bs = BestSourceProvider::open(&m2ts, &opts).expect("open bs");
    assert_eq!(
        bs.info().frame_pts_ms[0],
        0,
        "B-01: frame 0 PTS must be normalized to 0 ms, got {}",
        bs.info().frame_pts_ms[0]
    );
    assert!(
        bs.info().duration_ms < 5_000.0,
        "B-01: duration_ms must not include 600s FileStartTime, got {}",
        bs.info().duration_ms
    );

    let cancel = AtomicBool::new(false);
    let h_opts = HybridOptions {
        fast: FastOpen::Quick,
        instant_open: true,
        store: None,
        index_audio: false,
        bestsource: opts.clone(),
        ..HybridOptions::default()
    };
    let mut hybrid = HybridVideo::open(&m2ts, &h_opts, &cancel, |_, _| {}).expect("hybrid m2ts");
    assert_eq!(hybrid.kind(), ProviderKind::Quick);
    assert_eq!(hybrid.info().frame_pts_ms[0], 0);
    let deadline = Instant::now();
    while hybrid.kind() != ProviderKind::BestSource {
        let _ = hybrid.poll_packet_map().expect("packet map poll");
        if let UpgradeStatus::Failed(err) = hybrid.poll_upgrade() {
            panic!("hybrid upgrade failed: {err}");
        }
        assert!(deadline.elapsed() < Duration::from_secs(15));
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(hybrid.info().frame_pts_ms[0], 0);
    assert!(
        hybrid
            .time_map()
            .expect("upgraded map")
            .agrees_with(bs.time_map().expect("bs map")),
        "Upgraded M2TS map must agree with BestSourceProvider on normalized 600s M2TS"
    );

    // Also exercise trusted Quick packet-map normalization on a positive-start MKV.
    assert_600s_mkv_quick_agreement(&ffmpeg, &scratch.dir, &opts, &h_opts, &cancel);
    assert_m2ts_zero_origin_decode_and_audio(&m2ts, &opts, &mut bs, &cancel);
}

fn s16le_to_i16(bytes: &[u8]) -> Vec<i16> {
    bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| i16::from_le_bytes(*pair))
        .collect()
}

#[test]
fn streaming_audio_and_best_audio_align_zero_lag_when_video_starts_after_audio() {
    let Some(ffmpeg) = find_ffmpeg() else {
        return;
    };
    let scratch = TempScratch::new("media_w11_b07");
    let mkv = scratch.dir.join("av_delay.mkv");
    // Video delayed +0.500s while audio starts at 0.000s (so FormatContext->start_time = 0
    // differs from VideoFirstPTS = +0.500s). Encode audio as stereo PCM s16le inside MKV
    // with frequency-chirp / click after 0.5s so sample alignment is exact.
    let st = Command::new(&ffmpeg)
        .args([
            "-y",
            "-v",
            "error",
            "-itsoffset",
            "0.5",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=64x64:rate=24:duration=1.5",
            "-f",
            "lavfi",
            "-i",
            "aevalsrc='if(lt(t,0.5),0.1*sin(2*PI*220*t),0.7*sin(2*PI*880*t))':s=48000:d=2.0",
            "-c:v",
            "libopenh264",
            "-c:a",
            "pcm_s16le",
        ])
        .arg(&mkv)
        .status()
        .expect("run ffmpeg av_delay");
    assert!(st.success(), "ffmpeg failed creating A/V delay MKV");

    let cancel = AtomicBool::new(false);
    let bs_opts = BestSourceOptions {
        cache: IndexCache::Disabled,
        threads: 1,
        ..BestSourceOptions::default()
    };
    let mut bs_audio =
        BestSourceAudio::open_with_progress(&mkv, &bs_opts, &cancel, |_, _| {}).expect("bs audio");
    let mut stream_audio = StreamingAudio::open(&mkv).expect("stream audio");

    assert!(
        (stream_audio.info().start_time_s - (-0.5)).abs() < 0.05,
        "B-07/B-16: expected StreamingAudio start_time_s ~= -0.5 relative to video start, got {}",
        stream_audio.info().start_time_s
    );

    let frames = 4_096usize;
    let mut bs_buf = vec![0u8; frames * bs_audio.audio_info().frame_bytes()];
    bs_audio
        .samples_into(0, frames, &mut bs_buf)
        .expect("bs samples");
    let mut st_buf = Vec::new();
    let got = stream_audio.read(frames, &mut st_buf).expect("stream read");
    assert_eq!(got, frames);

    let bs_samples = s16le_to_i16(&bs_buf);
    let st_samples = s16le_to_i16(&st_buf);
    assert_eq!(
        bs_samples, st_samples,
        "B-07: StreamingAudio sample 0 must match BestAudioSource sample 0 without 500ms offset"
    );
}
